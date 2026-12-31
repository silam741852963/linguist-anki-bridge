//! Generation providers besides local Ollama: command-line agents (Claude Code
//! `claude -p`, Codex `codex exec`) and an OpenAI-compatible chat API.
//!
//! Each provider receives the same system prompt, input JSON and output schema
//! as the Ollama path and returns the supplement JSON; validation, archival and
//! review are unchanged. Settings: `llm.provider` picks the first provider and
//! `llm.fallback` the ones tried, in order, when it fails. An agent that is not
//! installed (looked up only on the `PATH` of the environment the pipeline was
//! given) or an API without `llm.api.endpoint` is skipped, not failed. A
//! provider that reports its usage limit is skipped for
//! `llm.quota_cooldown_seconds`, so the rest of the chain drafts at once.
//!
//! Agents run with the user's environment (they need their own sign-in), no
//! tools (`claude --tools ""`, `codex --sandbox read-only`), no saved session,
//! in an empty private working directory, under `llm.agents.timeout_seconds`.
use crate::generation::GenerationRequest;
use linguist_config::Effective;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Ollama,
    ClaudeCode,
    Codex,
    OpenAiCompatible,
}

impl Provider {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "ollama" => Self::Ollama,
            "claude_code" => Self::ClaudeCode,
            "codex" => Self::Codex,
            "openai_compatible" => Self::OpenAiCompatible,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
            Self::OpenAiCompatible => "openai_compatible",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenAiCompatible => "OpenAI-compatible API",
        }
    }
}

/// `llm.provider`, then each `llm.fallback` entry not already listed.
pub fn chain(settings: &Effective) -> Result<Vec<Provider>, String> {
    let first = settings
        .values
        .get("llm.provider")
        .and_then(Value::as_str)
        .and_then(Provider::parse)
        .ok_or("GENERATION_PROVIDER_INVALID")?;
    let mut providers = vec![first];
    for name in settings
        .values
        .get("llm.fallback")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let provider = name
            .as_str()
            .and_then(Provider::parse)
            .ok_or("GENERATION_PROVIDER_INVALID")?;
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    // Which provider drafts first is chosen from the usage windows each one
    // last reported (see `usage_order`); local providers keep their place.
    let environment: BTreeMap<String, String> = std::env::vars().collect();
    usage_order(&mut providers, settings, &environment);
    Ok(providers)
}

/// How many five-hour windows of work a weekly window is worth.
const WINDOWS_PER_WEEK: f64 = 10.0;

/// Orders the external providers (Codex, Claude Code) of a chain so that
/// capacity about to expire is used first:
///
/// 1. A provider close to its weekly limit (`llm.agents.weekly_guard_percent`)
///    goes last until its week resets.
/// 2. Of the others, the one with the most unused share per hour before a
///    window resets drafts first: its five-hour window (up to its
///    `max_window_percent`) and its weekly window (up to the guard) both
///    count, so a week ending soon with room left beats a fresh week.
///
/// A window that already reset counts as empty. Without any report the
/// configured order stays (the sort is stable). `llm.agents.auto_order =
/// false` keeps the configured order. Local providers keep their position.
fn usage_order(
    providers: &mut [Provider],
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) {
    if settings
        .values
        .get("llm.agents.auto_order")
        .and_then(Value::as_bool)
        == Some(false)
    {
        return;
    }
    let slots: Vec<usize> = (0..providers.len())
        .filter(|i| matches!(providers[*i], Provider::Codex | Provider::ClaudeCode))
        .collect();
    let mut external: Vec<Provider> = slots.iter().map(|i| providers[*i]).collect();
    external.sort_by(|a, b| {
        let key = |p: &Provider| {
            (
                weekly_near_limit(*p, settings, environment),
                unused_per_hour(*p, settings, environment),
            )
        };
        let (ka, kb) = (key(a), key(b));
        ka.0.cmp(&kb.0).then(kb.1.total_cmp(&ka.1))
    });
    for (slot, provider) in slots.into_iter().zip(external) {
        providers[slot] = provider;
    }
}

/// The unused share per hour of the provider's windows added up, in
/// five-hour windows (a weekly window counts `WINDOWS_PER_WEEK` of them):
/// what would be lost if it were not drafted with now.
fn unused_per_hour(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> f64 {
    let Some(path) = window_path(provider, settings, environment) else {
        return 0.0;
    };
    let window: Value = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    let at = now();
    let hours = |resets: Option<u64>, whole: f64| match resets {
        Some(r) if r > at => ((r - at) as f64 / 3600.0).max(0.25),
        _ => whole,
    };
    let five_cap = window_limit(provider, settings).unwrap_or(100.0);
    let five_used = match window["resets_at"].as_u64() {
        Some(r) if r > at => window["used_percent"].as_f64().unwrap_or(0.0),
        _ => 0.0,
    };
    let five = (five_cap - five_used).max(0.0) / 100.0 / hours(window["resets_at"].as_u64(), 5.0);
    let week_cap = match weekly_guard(settings) {
        guard if guard > 0.0 => guard,
        _ => 100.0,
    };
    let week_used = match window["weekly_resets_at"].as_u64() {
        Some(r) if r > at => window["weekly_percent"].as_f64().unwrap_or(0.0),
        _ => 0.0,
    };
    // A weekly point is worth about ten five-hour points: a week holds many
    // windows, and a lost week is lost for good.
    let week = (week_cap - week_used).max(0.0) / 100.0 * WINDOWS_PER_WEEK
        / hours(window["weekly_resets_at"].as_u64(), 168.0);
    five + week
}

/// The supplement JSON one external provider produced, with what identifies it.
#[derive(Debug)]
pub struct External {
    pub provider: Provider,
    /// Provider, executable or endpoint, version and model, as recorded.
    pub identity: Value,
    /// The supplement JSON text, validated by the generation path.
    pub content: String,
    /// The provider's exact response bytes, archived with the draft.
    pub raw: Vec<u8>,
}

impl External {
    /// One line for the review issue and the plan result.
    pub fn describe(&self) -> String {
        let version = self.identity["version"]
            .as_str()
            .unwrap_or("unknown version");
        let model = self.identity["model"].as_str().unwrap_or("default model");
        format!("{} ({version}, {model})", self.provider.label())
    }
}

/// `Ok(None)` when the provider is not available here (not installed, or the
/// API is not configured): the chain skips it.
pub fn generate(
    provider: Provider,
    request: &GenerationRequest,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Result<Option<External>, String> {
    let timeout = Duration::from_secs(
        settings
            .values
            .get("llm.agents.timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(600),
    );
    let limit = settings
        .values
        .get("network.max_response_mb")
        .and_then(Value::as_u64)
        .unwrap_or(16)
        * 1024
        * 1024;
    if let Some(cooldown) = cooling(provider, settings, environment) {
        return Err(cooldown.error(provider));
    }
    count_call(provider, settings, environment);
    let call = || match provider {
        Provider::Ollama => Err("GENERATION_PROVIDER_INVALID".into()),
        Provider::ClaudeCode => claude_code(request, settings, environment, timeout, limit),
        Provider::Codex => codex(request, settings, environment, timeout, limit),
        Provider::OpenAiCompatible => api(request, settings, environment, timeout, limit),
    };
    let mut result = call();
    // A call that hung is asked once more: the median draft takes 12 s, so a
    // call at the deadline is a stuck process, not a slow answer (WP-24: 71
    // calls past 170 s). Only the first hang is retried.
    if matches!(&result, Err(e) if e == "AGENT_TIMEOUT") {
        count_call(provider, settings, environment);
        result = call();
    }
    if let Err(error) = &result
        && usage_limited(error)
    {
        cool_down(provider, error, settings, environment);
    }
    result
}

/// Notes drafted in one Codex call. Every `codex exec` carries ~7.8k tokens
/// of its own (tools, persona), and the prompt and the schema repeat on
/// every note: four notes in one call cost about half the tokens each.
pub const NOTES_PER_CALL: usize = 4;

/// Several independent requests with one system prompt answered by one call:
/// the task of each is a key (`d0`, `d1`, ...) of the input and of the
/// answer, and each key has its own output schema. `Ok(None)`: the provider
/// does not batch (only Codex does) or is not installed. The answers come
/// back in the order of the requests; a task the answer lacks is `None`, to
/// be drafted on its own.
pub fn generate_many(
    provider: Provider,
    requests: &[&GenerationRequest],
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Result<Option<Vec<Option<External>>>, String> {
    let Some(first) = requests.first() else {
        return Ok(Some(Vec::new()));
    };
    if provider != Provider::Codex
        || requests.len() < 2
        || requests
            .iter()
            .any(|r| r.system_prompt != first.system_prompt)
    {
        return Ok(None);
    }
    let mut tasks = serde_json::Map::new();
    let mut properties = serde_json::Map::new();
    let mut definitions = serde_json::Map::new();
    for (index, request) in requests.iter().enumerate() {
        let key = format!("d{index}");
        let input: Value = serde_json::from_str(&request.user_json).map_err(|e| e.to_string())?;
        tasks.insert(key.clone(), input);
        let mut schema = agent_schema(&request.output_schema);
        let defs = schema
            .as_object_mut()
            .and_then(|object| object.remove("$defs"));
        let prefix = format!("t{index}_");
        rename_refs(&mut schema, &prefix);
        for (name, mut definition) in defs
            .and_then(|d| d.as_object().cloned())
            .into_iter()
            .flatten()
        {
            rename_refs(&mut definition, &prefix);
            definitions.insert(format!("{prefix}{name}"), definition);
        }
        properties.insert(key, schema);
    }
    let keys: Vec<Value> = properties.keys().map(|k| json!(k)).collect();
    let combined = GenerationRequest {
        system_prompt: format!(
            "{}\n\nThe input holds {} independent tasks, d0 to d{}. Do each one exactly as described above, and answer with one JSON object that holds each task's answer under its key.",
            first.system_prompt,
            requests.len(),
            requests.len() - 1
        ),
        user_json: Value::Object(tasks).to_string(),
        output_schema: json!({
            "type": "object",
            "properties": properties,
            "required": keys,
            "additionalProperties": false,
            "$defs": definitions,
        }),
        prompt_digest: first.prompt_digest.clone(),
        schema_digest: first.schema_digest.clone(),
        input_digest: first.input_digest.clone(),
        allowed_fields: first.allowed_fields.clone(),
        examples_requested: first.examples_requested,
    };
    let Some(whole) = generate(provider, &combined, settings, environment)? else {
        return Ok(None);
    };
    let answer: Value = serde_json::from_str(&whole.content).map_err(|e| e.to_string())?;
    Ok(Some(
        (0..requests.len())
            .map(|index| {
                let part = answer.get(format!("d{index}"))?;
                part.is_object().then(|| External {
                    provider: whole.provider,
                    identity: whole.identity.clone(),
                    content: part.to_string(),
                    raw: whole.raw.clone(),
                })
            })
            .collect(),
    ))
}

/// Point the `#/$defs/NAME` references of one task at its prefixed copy.
fn rename_refs(value: &mut Value, prefix: &str) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get_mut("$ref")
                && let Some(name) = reference.strip_prefix("#/$defs/")
            {
                *reference = format!("#/$defs/{prefix}{name}");
            }
            map.values_mut().for_each(|v| rename_refs(v, prefix));
        }
        Value::Array(items) => items.iter_mut().for_each(|v| rename_refs(v, prefix)),
        _ => {}
    }
}

/// A provider that reported its usage limit, skipped until `until`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Cooldown {
    /// Seconds since the Unix epoch.
    pub until: u64,
    /// The provider's own words.
    pub said: String,
}

impl Cooldown {
    /// The skip as a chain error; it names the usage limit, so a campaign
    /// waits for the quota when no other provider drafted either.
    fn error(&self, provider: Provider) -> String {
        format!(
            "AGENT_QUOTA_COOLDOWN: {} reported its usage limit; skipped until {} ({})",
            provider.name(),
            self.until,
            self.said
        )
    }
}

/// An agent's failure that is its usage limit (Codex "You've hit your usage
/// limit", Claude Code "usage limit reached"), not a fault of the request.
pub fn usage_limited(error: &str) -> bool {
    error.to_lowercase().contains("usage limit")
}

/// The time a usage-limit message names ("try again at Nov 6th, 2026 8:32
/// AM"), read as local time, in seconds since the epoch.
pub fn retry_at(error: &str) -> Option<u64> {
    let rest = &error[error.find("try again at ")? + "try again at ".len()..];
    let mut words = rest.split_whitespace();
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let month = words.next()?.to_lowercase();
    let month = MONTHS.iter().position(|m| month.starts_with(m))? as i32;
    let day: i32 = words
        .next()?
        .trim_end_matches(',')
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .parse()
        .ok()?;
    let year: i32 = words.next()?.trim_end_matches(',').parse().ok()?;
    let (hour, minute) = words.next()?.split_once(':')?;
    let (mut hour, minute): (i32, i32) = (hour.parse().ok()?, minute.parse().ok()?);
    match words
        .next()
        .map(|w| w.trim_end_matches(['.', '"', '\\']).to_uppercase())
        .as_deref()
    {
        Some("PM") if hour < 12 => hour += 12,
        Some("AM") if hour == 12 => hour = 0,
        _ => {}
    }
    if !(1..=31).contains(&day) || !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    // SAFETY: `tm` is a plain C struct, zeroed, then filled; mktime only reads
    // and normalises it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_isdst = -1;
    let at = unsafe { libc::mktime(&mut tm) };
    (at > 0).then_some(at as u64)
}

/// The provider is busy for everyone for a moment ("Selected model is at
/// capacity"): the same request succeeds later, so it is no failed draft.
pub fn provider_busy(error: &str) -> bool {
    let error = error.to_lowercase();
    ["at capacity", "overloaded", "temporarily unavailable"]
        .iter()
        .any(|k| error.contains(k))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `<storage.state_dir>/agents/quota-<provider>.json`, shared by every process
/// of one state directory (prepare jobs, ticks).
fn cooldown_path(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    let root = linguist_config::expand_path(
        settings.values.get("storage.state_dir")?.as_str()?,
        environment,
    )
    .ok()
    .filter(|root| root.is_absolute())?;
    Some(
        root.join("agents")
            .join(format!("quota-{}.json", provider.name())),
    )
}

/// The provider's current cooldown (`llm.quota_cooldown_seconds` after its
/// last usage limit), if any.
/// A provider that spent its own budget (`llm.agents.max_calls_per_window`
/// calls in `llm.agents.budget_window_seconds`) cools down the same way, so
/// a quota shared with other work is never run out.
pub fn cooling(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Option<Cooldown> {
    let reported = std::fs::read(cooldown_path(provider, settings, environment)?)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Cooldown>(&bytes).ok())
        .filter(|cooldown| cooldown.until > now());
    reported
        .or_else(|| budget_spent(provider, settings, environment))
        .or_else(|| window_spent(provider, settings, environment))
}

fn budget(settings: &Effective) -> Option<(u64, u64)> {
    let calls = settings
        .values
        .get("llm.agents.max_calls_per_window")
        .and_then(Value::as_u64)
        .filter(|calls| *calls > 0)?;
    let window = settings
        .values
        .get("llm.agents.budget_window_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(18_000);
    Some((calls, window))
}

/// `<storage.state_dir>/agents/calls-<provider>.log`: one start time per
/// line, appended by every process of this state directory.
fn calls_path(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    cooldown_path(provider, settings, environment)
        .map(|path| path.with_file_name(format!("calls-{}.log", provider.name())))
}

fn calls_since(path: &Path, since: u64) -> Vec<u64> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse::<u64>().ok())
        .filter(|at| *at > since)
        .collect()
}

fn budget_spent(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Option<Cooldown> {
    let (calls, window) = budget(settings)?;
    let path = calls_path(provider, settings, environment)?;
    let recent = calls_since(&path, now().saturating_sub(window));
    (recent.len() as u64 >= calls).then(|| Cooldown {
        until: recent.iter().min().copied().unwrap_or_else(now) + window,
        said: format!(
            "its own usage limit: {calls} calls per {window} s (llm.agents.max_calls_per_window)"
        ),
    })
}

/// `llm.agents.codex.max_window_percent` or
/// `llm.agents.claude_code.max_window_percent`, when set. The provider that
/// also runs the campaign's manager session (`llm.agents.manager`) never gets
/// more than `llm.agents.manager_window_ceiling_percent` of its five-hour
/// window, whatever the setting says (0 or a larger value included): the
/// manager needs the rest to watch and steer the run.
fn window_limit(provider: Provider, settings: &Effective) -> Option<f64> {
    let key = match provider {
        Provider::Codex => "llm.agents.codex.max_window_percent",
        Provider::ClaudeCode => "llm.agents.claude_code.max_window_percent",
        _ => return None,
    };
    let configured = settings
        .values
        .get(key)
        .and_then(Value::as_u64)
        .filter(|percent| *percent > 0)
        .map(|percent| percent as f64);
    let manager = settings
        .values
        .get("llm.agents.manager")
        .and_then(Value::as_str)
        .unwrap_or("claude_code");
    let ceiling = settings
        .values
        .get("llm.agents.manager_window_ceiling_percent")
        .and_then(Value::as_u64)
        .filter(|percent| *percent > 0)
        .map(|percent| percent as f64);
    match (Provider::parse(manager) == Some(provider), ceiling) {
        (true, Some(ceiling)) => Some(configured.map_or(ceiling, |c| c.min(ceiling))),
        _ => configured,
    }
}

/// `<storage.state_dir>/agents/window-<provider>.json`: the share of the
/// provider's five-hour window it last reported, and when that window resets.
fn window_path(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    cooldown_path(provider, settings, environment).map(|path| {
        let name = match provider {
            Provider::Codex => "window-codex.json".to_owned(),
            other => format!("window-{}.json", other.name()),
        };
        path.with_file_name(name)
    })
}

/// The five-hour window a Claude Code run reported: `--output-format
/// stream-json --verbose` carries a `rate_limit_event` whose
/// `unifiedWindows.five_hour.utilization` is the used share (0 to 1).
fn record_claude_window(
    stdout: &[u8],
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) {
    let found = String::from_utf8_lossy(stdout)
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "rate_limit_event")
        .find_map(|event| {
            let info = &event["rate_limit_info"];
            let five = info["unifiedWindows"]["five_hour"].clone();
            let used = five["utilization"].as_f64()?;
            let resets = five["resetsAt"]
                .as_u64()
                .or_else(|| info["resetsAt"].as_u64())?;
            Some((used * 100.0, resets))
        });
    let Some((used, resets)) = found else {
        return;
    };
    // The seven-day window rides in the same event when Claude reports it.
    let weekly = String::from_utf8_lossy(stdout)
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "rate_limit_event")
        .find_map(|event| {
            let seven = event["rate_limit_info"]["unifiedWindows"]["seven_day"].clone();
            Some((
                seven["utilization"].as_f64()? * 100.0,
                seven["resetsAt"].as_u64()?,
            ))
        });
    if let Some(path) = window_path(Provider::ClaudeCode, settings, environment) {
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")));
        let mut body = json!({"used_percent": used, "resets_at": resets, "at": now()});
        keep_weekly(&path, &mut body, weekly);
        keep_step(&path, &mut body);
        let _ = std::fs::write(&path, body.to_string());
    }
}

/// The rate limit a Codex run reported (`--json` names the thread; its
/// session file under `$CODEX_HOME/sessions` holds `rate_limits`), kept in
/// the window file. The session file is removed: the run is meant to leave
/// nothing behind, as `--ephemeral` does.
fn record_window(stdout: &[u8], settings: &Effective, environment: &BTreeMap<String, String>) {
    let Some(thread) = String::from_utf8_lossy(stdout).lines().find_map(|line| {
        serde_json::from_str::<Value>(line)
            .ok()?
            .get("thread_id")?
            .as_str()
            .map(str::to_owned)
    }) else {
        return;
    };
    let home = environment
        .get("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| environment.get("HOME").map(|h| Path::new(h).join(".codex")));
    let Some(sessions) = home.map(|h| h.join("sessions")) else {
        return;
    };
    // Sessions are filed by date (YYYY/MM/DD): the newest two days hold it.
    let newest = |dir: &Path, n: usize| -> Vec<PathBuf> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        entries.sort();
        entries.into_iter().rev().take(n).collect()
    };
    let days: Vec<PathBuf> = newest(&sessions, 1)
        .iter()
        .flat_map(|year| newest(year, 2))
        .flat_map(|month| newest(&month, 2))
        .collect();
    let Some(file) = days.iter().find_map(|day| {
        std::fs::read_dir(day)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(&thread) && n.ends_with(".jsonl"))
            })
    }) else {
        return;
    };
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    let _ = std::fs::remove_file(&file);
    fn find(value: &Value) -> Option<&Value> {
        match value {
            Value::Object(map) => map
                .get("rate_limits")
                .filter(|r| r.get("primary").is_some())
                .or_else(|| map.values().find_map(find)),
            Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    let Some(limits) = text
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|v| find(&v).cloned())
    else {
        return;
    };
    let primary = limits["primary"].clone();
    let weekly = limits["secondary"]["used_percent"]
        .as_f64()
        .zip(limits["secondary"]["resets_at"].as_u64());
    let (Some(used), Some(resets)) = (
        primary["used_percent"].as_f64(),
        primary["resets_at"].as_u64(),
    ) else {
        return;
    };
    if let Some(path) = window_path(Provider::Codex, settings, environment) {
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")));
        let mut body = json!({"used_percent": used, "resets_at": resets, "at": now()});
        keep_weekly(&path, &mut body, weekly);
        keep_step(&path, &mut body);
        let _ = std::fs::write(&path, body.to_string());
    }
}

/// `step_percent`: how much of the five-hour window one finished call adds,
/// on average (each call's report is the window's running total, so the
/// change since the previous report is about one call's share). Kept while
/// the window lasts; a new window keeps the last estimate.
fn keep_step(path: &Path, body: &mut Value) {
    let Some(old) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return;
    };
    let previous = old["step_percent"].as_f64();
    let same_window = old["resets_at"] == body["resets_at"];
    let delta = match (old["used_percent"].as_f64(), body["used_percent"].as_f64()) {
        (Some(before), Some(after)) if same_window && after >= before => Some(after - before),
        _ => None,
    };
    let step = match (previous, delta) {
        (Some(previous), Some(delta)) => Some(previous * 0.8 + delta * 0.2),
        (None, Some(delta)) => Some(delta),
        (previous, None) => previous,
    };
    if let Some(step) = step {
        body["step_percent"] = json!((step * 1000.0).round() / 1000.0);
    }
}

/// The weekly share a run reported goes into the window file; a run that
/// reported none keeps the last one while its week lasts.
fn keep_weekly(path: &Path, body: &mut Value, weekly: Option<(f64, u64)>) {
    let kept = weekly.or_else(|| {
        let old: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let resets = old["weekly_resets_at"].as_u64().filter(|r| *r > now())?;
        Some((old["weekly_percent"].as_f64()?, resets))
    });
    if let Some((used, resets)) = kept {
        body["weekly_percent"] = json!(used);
        body["weekly_resets_at"] = json!(resets);
    }
}

/// The provider's own five-hour window is as full as its
/// `max_window_percent` allows: skipped until the window resets.
fn window_spent(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Option<Cooldown> {
    let limit = window_limit(provider, settings)?;
    let window: Value =
        serde_json::from_slice(&std::fs::read(window_path(provider, settings, environment)?).ok()?)
            .ok()?;
    let used = window["used_percent"].as_f64()?;
    let resets = window["resets_at"].as_u64()?;
    // Calls already running add to the window after the check: with
    // `llm.agents.parallel` of them, a 65% cap ended at 73%. Below 100%
    // (where the provider itself stops), stop starting calls once those
    // in flight would reach the cap; never more than a quarter of it early.
    let parallel = settings
        .values
        .get("llm.agents.parallel")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as f64;
    let margin = if limit < 100.0 {
        (window["step_percent"].as_f64().unwrap_or(0.0) * parallel).min(limit / 4.0)
    } else {
        0.0
    };
    (used + margin >= limit && resets > now()).then(|| Cooldown {
        until: resets,
        said: format!(
            "its own usage limit: {used}% of its five-hour window used, about {margin:.1}% more in flight (llm.agents.{}.max_window_percent {limit})",
            provider.name()
        ),
    })
}

/// `llm.agents.weekly_guard_percent`: the share of its weekly limit from
/// which a provider moves to the end of the chain (0 = never).
fn weekly_guard(settings: &Effective) -> f64 {
    settings
        .values
        .get("llm.agents.weekly_guard_percent")
        .and_then(Value::as_u64)
        .unwrap_or(80) as f64
}

/// The provider's weekly window, as it last reported it, is as full as
/// `llm.agents.weekly_guard_percent` and has not reset yet.
fn weekly_near_limit(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> bool {
    let guard = weekly_guard(settings);
    if guard <= 0.0 || !matches!(provider, Provider::Codex | Provider::ClaudeCode) {
        return false;
    }
    let Some(path) = window_path(provider, settings, environment) else {
        return false;
    };
    let window: Value = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    match (
        window["weekly_percent"].as_f64(),
        window["weekly_resets_at"].as_u64(),
    ) {
        (Some(used), Some(resets)) => used >= guard && resets > now(),
        _ => false,
    }
}

/// Keep a draft the validation refused, with its error, in
/// `<storage.state_dir>/agents/rejected-<provider>.jsonl` (WP-24: 素っ気ない
/// failed GENERATION_EXAMPLE_LANGUAGE three times and nothing showed why).
/// The file is moved to `.old` past 8 MB; a draft is cut at 64 KB.
pub fn keep_rejected(
    provider: Provider,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    document_id: &str,
    error: &str,
    content: &[u8],
) {
    let Some(path) = cooldown_path(provider, settings, environment)
        .map(|path| path.with_file_name(format!("rejected-{}.jsonl", provider.name())))
    else {
        return;
    };
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")));
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 8 * 1024 * 1024) {
        let _ = std::fs::rename(&path, path.with_extension("jsonl.old"));
    }
    let text = String::from_utf8_lossy(&content[..content.len().min(64 * 1024)]).into_owned();
    let line =
        serde_json::json!({"at": now(), "document_id": document_id, "error": error, "draft": text});
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()));
}

/// Count one call against the budget (only when a budget is set); the log
/// keeps only the current window once it holds four budgets.
fn count_call(provider: Provider, settings: &Effective, environment: &BTreeMap<String, String>) {
    let Some((calls, window)) = budget(settings) else {
        return;
    };
    let Some(path) = calls_path(provider, settings, environment) else {
        return;
    };
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")));
    let lines = std::fs::read_to_string(&path)
        .map(|text| text.lines().count() as u64)
        .unwrap_or(0);
    if lines >= calls.saturating_mul(4) {
        let keep: String = calls_since(&path, now().saturating_sub(window))
            .iter()
            .map(|at| format!("{at}\n"))
            .collect();
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        let _ = std::fs::write(&temporary, keep).and_then(|()| std::fs::rename(&temporary, &path));
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(format!("{}\n", now()).as_bytes()));
}

/// Record the usage limit; failing to record it only costs one more try.
fn cool_down(
    provider: Provider,
    error: &str,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) {
    let Some(path) = cooldown_path(provider, settings, environment) else {
        return;
    };
    let seconds = settings
        .values
        .get("llm.quota_cooldown_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(1800);
    // A limit that names its end ("try again at Nov 6th, 2026 8:32 AM.",
    // a weekly Codex limit 2026-11-05) cools down until then: the fixed
    // cooldown resumed the session every half hour into the same refusal.
    let until = (now() + seconds).max(retry_at(error).unwrap_or(0));
    let cooldown = Cooldown {
        until,
        said: error.chars().take(300).collect(),
    };
    let Ok(bytes) = serde_json::to_vec(&cooldown) else {
        return;
    };
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))
        .and_then(|()| std::fs::write(&temporary, bytes))
        .and_then(|()| std::fs::rename(&temporary, &path));
}

/// The first provider of the chain that is not cooling down after its usage
/// limit: the one drafts go to now.
pub fn current(
    settings: &Effective,
    environment: &BTreeMap<String, String>,
) -> Result<Option<Provider>, String> {
    Ok(chain(settings)?.into_iter().find(|provider| {
        *provider == Provider::Ollama || cooling(*provider, settings, environment).is_none()
    }))
}

/// The prompt an agent reads on stdin: the same instructions and input JSON as
/// the Ollama request, then the answer contract.
fn prompt(request: &GenerationRequest) -> String {
    format!(
        "{}\n\nInput JSON:\n{}\n\nAnswer with one JSON object that matches the given output schema. Do not use tools.",
        request.system_prompt, request.user_json
    )
}

/// A bare name is looked up only on the given environment's `PATH`; a
/// symlink is kept as is, because tool managers (mise) dispatch on the name.
fn locate(reference: &str, environment: &BTreeMap<String, String>) -> Option<PathBuf> {
    let executable = |path: &Path| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if reference.contains('/') {
        let path = PathBuf::from(reference);
        return (path.is_absolute() && executable(&path)).then_some(path);
    }
    std::env::split_paths(environment.get("PATH")?)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(reference))
        .find(|candidate| executable(candidate))
}

struct Output {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run an agent in its own empty working directory with the given stdin,
/// killing it at the deadline; stdout and stderr are bounded.
fn run(
    mut command: Command,
    workdir: &Path,
    input: &str,
    environment: &BTreeMap<String, String>,
    timeout: Duration,
    limit: u64,
) -> Result<Output, String> {
    command
        .env_clear()
        .envs(environment)
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group: an agent run under a wrapper (codex-meter.sh)
    // is ended whole on a timeout, not just the wrapper (WP-24: orphaned
    // `codex exec` processes outlived their deadline).
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().map_err(|_| "AGENT_SPAWN_FAILED")?;
    let mut stdin = child.stdin.take().ok_or("AGENT_SPAWN_FAILED")?;
    let input = input.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let read = |stream: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(stream) = stream {
                let _ = stream.take(limit + 1).read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = read(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let stderr = read(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|_| "AGENT_WAIT_FAILED")? {
            break status;
        }
        if Instant::now() >= deadline {
            if let Ok(group) = i32::try_from(child.id()) {
                // SAFETY: signals the process group this function created.
                unsafe {
                    libc::kill(-group, libc::SIGKILL);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err("AGENT_TIMEOUT".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = writer.join();
    let stdout = stdout.join().map_err(|_| "AGENT_READ_FAILED")?;
    let stderr = stderr.join().map_err(|_| "AGENT_READ_FAILED")?;
    if stdout.len() as u64 > limit {
        return Err("AGENT_OUTPUT_LIMIT".into());
    }
    if !status.success() {
        // The agent's own last words (bounded) say why: login, quota, flags.
        // A usage limit wins wherever it is said: codex-cli 0.174 ends stderr
        // with an approval warning and reports the limit in its JSON on
        // stdout, so the last line alone made the limit a plain failure and
        // spent three drafts per note (WP-24 1695).
        let text = |bytes: &Vec<u8>| String::from_utf8_lossy(bytes).into_owned();
        let bounded = |line: &str| line.trim().chars().take(300).collect::<String>();
        let said = [&stderr, &stdout]
            .iter()
            .find_map(|bytes| {
                text(bytes)
                    .lines()
                    .rev()
                    .find(|line| usage_limited(line))
                    .map(&bounded)
            })
            .or_else(|| {
                [&stderr, &stdout].iter().find_map(|bytes| {
                    text(bytes)
                        .lines()
                        .rev()
                        .find(|line| !line.trim().is_empty())
                        .map(&bounded)
                })
            })
            .unwrap_or_default();
        return Err(format!("AGENT_FAILED: exit {:?}: {said}", status.code()));
    }
    Ok(Output { stdout, stderr })
}

fn version(executable: &Path, environment: &BTreeMap<String, String>) -> String {
    let mut command = Command::new(executable);
    command.arg("--version");
    let workdir = std::env::temp_dir();
    run(
        command,
        &workdir,
        "",
        environment,
        Duration::from_secs(30),
        64 * 1024,
    )
    .ok()
    .and_then(|o| String::from_utf8(o.stdout).ok())
    .map(|v| v.lines().next().unwrap_or_default().trim().to_owned())
    .filter(|v| !v.is_empty())
    .unwrap_or_else(|| "unknown version".into())
}

fn private_workdir() -> Result<tempdir::Dir, String> {
    tempdir::Dir::new().map_err(|_| "AGENT_WORKDIR_UNAVAILABLE".into())
}

mod tempdir {
    use std::path::{Path, PathBuf};
    /// An empty private directory, removed on drop.
    pub struct Dir(PathBuf);
    impl Dir {
        pub fn new() -> std::io::Result<Self> {
            use std::os::unix::fs::DirBuilderExt;
            let path = std::env::temp_dir()
                .join(format!("linguist-agent-{}", uuid::Uuid::new_v4().simple()));
            std::fs::DirBuilder::new().mode(0o700).create(&path)?;
            Ok(Self(path))
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// The output schema as agents accept it: an object at the top (Codex and
/// OpenAI refuse anything else), a single `oneOf` branch hoisted into it, and
/// no draft-2020-12 meta-schema marker (Claude Code's validator knows none).
/// Accepted output is unchanged: the branch was the only one.
pub fn agent_schema(schema: &Value) -> Value {
    let mut schema = schema.clone();
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    object.remove("$schema");
    if let Some(Value::Array(branches)) = object.get("oneOf")
        && let [Value::Object(branch)] = branches.as_slice()
        && branch.get("type") == Some(&json!("object"))
    {
        let branch = branch.clone();
        object.remove("oneOf");
        object.extend(branch);
    }
    script_patterns(&mut schema);
    schema
}

/// `x-script: "cjk"` (set by the generation schema) becomes a `pattern`
/// requiring one Japanese, Chinese or Korean character: Codex enforces it, so
/// a placeholder sentence cannot come back.
fn script_patterns(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.remove("x-script").as_ref().and_then(Value::as_str) == Some("cjk") {
                map.insert(
                    "pattern".into(),
                    json!("[\\u3040-\\u30ff\\u3400-\\u4dbf\\u4e00-\\u9fff\\uf900-\\ufaff\\uff66-\\uff9f\\uac00-\\ud7af]"),
                );
            }
            map.values_mut().for_each(script_patterns);
        }
        Value::Array(items) => items.iter_mut().for_each(script_patterns),
        _ => {}
    }
}

fn setting<'a>(settings: &'a Effective, key: &str) -> Option<&'a str> {
    settings.values.get(key).and_then(Value::as_str)
}

fn claude_code(
    request: &GenerationRequest,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    timeout: Duration,
    limit: u64,
) -> Result<Option<External>, String> {
    let Some(executable) = setting(settings, "llm.agents.claude_code.executable")
        .and_then(|name| locate(name, environment))
    else {
        return Ok(None);
    };
    let model = setting(settings, "llm.agents.claude_code.model");
    let schema =
        serde_json::to_string(&agent_schema(&request.output_schema)).map_err(|e| e.to_string())?;
    let workdir = private_workdir()?;
    let mut command = Command::new(&executable);
    // Watching the five-hour window needs the stream, which carries the
    // rate limit event; the last `result` line is the plain reply.
    let watch_window = window_limit(Provider::ClaudeCode, settings).is_some();
    command.args(["-p", "--output-format"]);
    if watch_window {
        command.args(["stream-json", "--verbose"]);
    } else {
        command.arg("json");
    }
    command.args([
        "--json-schema",
        &schema,
        "--tools",
        "",
        "--no-session-persistence",
        "--setting-sources",
        "",
    ]);
    if let Some(model) = model {
        command.args(["--model", model]);
    }
    let output = run(
        command,
        workdir.path(),
        &prompt(request),
        environment,
        timeout,
        limit,
    )?;
    if watch_window {
        record_claude_window(&output.stdout, settings, environment);
    }
    let reply: Value = if watch_window {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["type"] == "result")
            .ok_or("AGENT_OUTPUT_INVALID")?
    } else {
        serde_json::from_slice(&output.stdout).map_err(|_| "AGENT_OUTPUT_INVALID")?
    };
    if reply["is_error"] != false || reply["subtype"] != "success" {
        return Err("AGENT_REPORTED_ERROR".into());
    }
    let content = reply
        .get("structured_output")
        .filter(|v| v.is_object())
        .ok_or("AGENT_OUTPUT_INVALID")?;
    let used: Vec<&String> = reply["modelUsage"]
        .as_object()
        .map(|m| m.keys().collect())
        .unwrap_or_default();
    Ok(Some(External {
        provider: Provider::ClaudeCode,
        identity: json!({
            "provider": "claude_code",
            "executable": executable,
            "version": version(&executable, environment),
            "model": model.map(str::to_owned).or_else(|| used.first().map(|m| m.to_string())),
            "models_used": used,
        }),
        content: serde_json::to_string(content).map_err(|e| e.to_string())?,
        raw: output.stdout,
    }))
}

/// Codex features a schema-bound draft never uses; each one adds tool
/// definitions or instructions to every request.
const CODEX_UNUSED_FEATURES: [&str; 19] = [
    "apps",
    "plugins",
    "multi_agent",
    "image_generation",
    "browser_use",
    "computer_use",
    "in_app_browser",
    "goals",
    "hooks",
    "skill_search",
    "tool_suggest",
    "view_image",
    "shell_tool",
    "unified_exec",
    "write_stdin_approval",
    "sleep_tool",
    "collaboration_modes",
    "deferred_tool_world_state",
    "shell_snapshot",
];

fn codex(
    request: &GenerationRequest,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    timeout: Duration,
    limit: u64,
) -> Result<Option<External>, String> {
    let Some(executable) =
        setting(settings, "llm.agents.codex.executable").and_then(|name| locate(name, environment))
    else {
        return Ok(None);
    };
    let model = setting(settings, "llm.agents.codex.model");
    let workdir = private_workdir()?;
    let schema_path = workdir.path().join("schema.json");
    let answer_path = workdir.path().join("answer.json");
    std::fs::write(
        &schema_path,
        serde_json::to_vec(&agent_schema(&request.output_schema)).map_err(|e| e.to_string())?,
    )
    .map_err(|_| "AGENT_WORKDIR_UNAVAILABLE")?;
    // Watching Codex's own five-hour window needs its session file, which
    // holds the rate limit it reports; the file is removed once read.
    let watch_window = window_limit(Provider::Codex, settings).is_some();
    let mut command = Command::new(&executable);
    command.args(["exec", "--skip-git-repo-check"]);
    if watch_window {
        command.arg("--json");
    } else {
        command.arg("--ephemeral");
    }
    command.args(["--sandbox", "read-only", "--output-schema"]);
    command.arg(&schema_path).arg("-o").arg(&answer_path);
    // A draft needs no tools, no agent persona and no project context, yet
    // `codex exec` sent ~20k input tokens of them with every call (measured
    // on a bare call: 20.4k; tools off 14.5k; one-line instructions 10.4k;
    // no environment, permission or AGENTS.md context 7.8k).
    let instructions_path = workdir.path().join("instructions.md");
    std::fs::write(
        &instructions_path,
        "You write only the JSON answer that the output schema asks for, following the task in the user message.\n",
    )
    .map_err(|_| "AGENT_WORKDIR_UNAVAILABLE")?;
    for feature in CODEX_UNUSED_FEATURES {
        command.args(["--disable", feature]);
    }
    command.arg("-c").arg(format!(
        "model_instructions_file={}",
        serde_json::to_string(&instructions_path.display().to_string())
            .map_err(|e| e.to_string())?
    ));
    for setting in [
        "include_environment_context=false",
        "include_permissions_instructions=false",
        "include_apps_instructions=false",
        "project_doc_max_bytes=0",
        "web_search=\"disabled\"",
        // codex-cli 0.174 warns on every run when the user's own setting asks
        // a human to approve, and that warning ended stderr, hiding the usage
        // limit (WP-24 1695). A read-only draft never asks.
        "approval_policy=\"never\"",
    ] {
        command.args(["-c", setting]);
    }
    if let Some(model) = model {
        command.args(["-m", model]);
    }
    if let Some(effort) =
        setting(settings, "llm.agents.codex.reasoning_effort").filter(|effort| *effort != "default")
    {
        command.args(["-c", &format!("model_reasoning_effort=\"{effort}\"")]);
    }
    command.arg("-");
    let output = run(
        command,
        workdir.path(),
        &prompt(request),
        environment,
        timeout,
        limit,
    )?;
    if watch_window {
        record_window(&output.stdout, settings, environment);
    }
    let answer = std::fs::read(&answer_path).map_err(|_| "AGENT_OUTPUT_INVALID")?;
    let content: Value = serde_json::from_slice(&answer).map_err(|_| "AGENT_OUTPUT_INVALID")?;
    if !content.is_object() {
        return Err("AGENT_OUTPUT_INVALID".into());
    }
    // Codex reports the model on stderr as `model: NAME`.
    let reported = String::from_utf8_lossy(&output.stderr)
        .lines()
        .find_map(|l| l.strip_prefix("model: ").map(|m| m.trim().to_owned()));
    let mut raw = output.stdout;
    raw.extend_from_slice(b"\n--- answer ---\n");
    raw.extend_from_slice(&answer);
    Ok(Some(External {
        provider: Provider::Codex,
        identity: json!({
            "provider": "codex",
            "executable": executable,
            "version": version(&executable, environment),
            "model": model.map(str::to_owned).or(reported),
        }),
        content: serde_json::to_string(&content).map_err(|e| e.to_string())?,
        raw,
    }))
}

fn api(
    request: &GenerationRequest,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    timeout: Duration,
    limit: u64,
) -> Result<Option<External>, String> {
    let (Some(endpoint), Some(model)) = (
        setting(settings, "llm.api.endpoint"),
        setting(settings, "llm.api.model"),
    ) else {
        return Ok(None);
    };
    let key = match setting(settings, "llm.api.api_key_env") {
        Some(name) => Some(
            environment
                .get(name)
                .filter(|k| !k.is_empty())
                .ok_or("AGENT_API_KEY_MISSING")?
                .clone(),
        ),
        None => None,
    };
    let url = format!("{}/chat/completions", endpoint.trim_end_matches('/'));
    let body = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": request.system_prompt},
            {"role": "user", "content": request.user_json},
        ],
        "response_format": {"type": "json_schema", "json_schema": {
            "name": "supplement", "schema": agent_schema(&request.output_schema), "strict": false}},
        "temperature": settings.values.get("llm.temperature").cloned().unwrap_or(json!(0.0)),
    });
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "AGENT_API_UNAVAILABLE")?;
    let mut call = client.post(&url).json(&body);
    if let Some(key) = key {
        call = call.bearer_auth(key);
    }
    let response = call.send().map_err(|_| "AGENT_API_UNAVAILABLE")?;
    let status = response.status();
    let mut raw = Vec::new();
    response
        .take(limit + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "AGENT_API_UNAVAILABLE")?;
    if raw.len() as u64 > limit {
        return Err("AGENT_OUTPUT_LIMIT".into());
    }
    if !status.is_success() {
        return Err(format!("AGENT_API_HTTP_FAILED: {}", status.as_u16()));
    }
    let reply: Value = serde_json::from_slice(&raw).map_err(|_| "AGENT_OUTPUT_INVALID")?;
    let text = reply["choices"][0]["message"]["content"]
        .as_str()
        .ok_or("AGENT_OUTPUT_INVALID")?;
    let content: Value = serde_json::from_str(text).map_err(|_| "AGENT_OUTPUT_INVALID")?;
    Ok(Some(External {
        provider: Provider::OpenAiCompatible,
        identity: json!({
            "provider": "openai_compatible",
            "endpoint": endpoint,
            "version": reply["system_fingerprint"].as_str().unwrap_or("unknown version"),
            "model": reply["model"].as_str().unwrap_or(model),
        }),
        content: serde_json::to_string(&content).map_err(|e| e.to_string())?,
        raw,
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_cjk_script_marker_becomes_a_pattern_agents_enforce() {
        let schema = agent_schema(&json!({"$defs":{"E":{"properties":{
            "sentence":{"type":"string","minLength":1,"x-script":"cjk"},
            "translation":{"type":"string","minLength":1}}}}}));
        let sentence = &schema["$defs"]["E"]["properties"]["sentence"];
        assert!(sentence.get("x-script").is_none());
        let pattern = regex_lite_check(sentence["pattern"].as_str().unwrap());
        assert!(pattern, "pattern names the CJK ranges");
        assert!(
            schema["$defs"]["E"]["properties"]["translation"]
                .get("pattern")
                .is_none()
        );
    }

    fn regex_lite_check(pattern: &str) -> bool {
        pattern.contains("\\u3040") && pattern.contains("\\u4e00-\\u9fff")
    }

    #[test]
    fn a_usage_limit_names_when_to_try_again() {
        let said = "You’ve hit your usage limit. Upgrade to Pro, visit … or try again at Nov 6th, 2026 8:32 AM.";
        let at = super::retry_at(said).unwrap();
        let pm = super::retry_at("try again at Nov 6th, 2026 8:32 PM.").unwrap();
        assert_eq!(pm - at, 12 * 3600);
        let next = super::retry_at("try again at Nov 7th, 2026 8:32 AM").unwrap();
        assert_eq!(next - at, 86_400);
        assert!(super::retry_at("You've hit your usage limit.").is_none());
        // Local time: the same wall clock as the system's own conversion.
        let local = std::process::Command::new("date")
            .args(["-d", "2026-11-06 08:32", "+%s"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|t| t.trim().parse::<u64>().ok());
        if let Some(local) = local {
            assert_eq!(at, local);
        }
    }

    use super::*;

    #[test]
    fn agents_get_an_object_schema_without_the_meta_schema() {
        let schema = json!({"$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "Supplement", "$defs": {"B": {"type": "object"}},
            "oneOf": [{"type": "object", "properties": {"kind": {"const": "vocabulary"},
                "body": {"$ref": "#/$defs/B"}}, "required": ["kind", "body"],
                "additionalProperties": false}]});
        let agent = agent_schema(&schema);
        assert_eq!(agent["type"], "object");
        assert_eq!(agent["required"], json!(["kind", "body"]));
        assert!(agent.get("oneOf").is_none() && agent.get("$schema").is_none());
        assert_eq!(agent["$defs"]["B"]["type"], "object");
        // Several branches stay as they are.
        let mut two = schema.clone();
        two["oneOf"] = json!([{"type": "object"}, {"type": "object"}]);
        assert!(agent_schema(&two).get("oneOf").is_some());
    }

    fn agent_test_request() -> (Effective, GenerationRequest) {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        let document = linguist_core::LearningDocument::from_json(include_bytes!(
            "../../../contracts/v2/fixtures/vocabulary.json"
        ))
        .unwrap();
        let request = crate::generation::build_request(&document, &settings).unwrap();
        (settings, request)
    }

    fn fake_agent(directory: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = directory.join(name);
        std::fs::write(
            &script,
            format!("#!/bin/sh\n[ \"$1\" = --version ] && exit 0\n{body}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    const CLAUDE_TEST_REPLY: &str = r#"{"type":"result","is_error":false,"subtype":"success","structured_output":{"source":"fake-claude"}}"#;

    #[test]
    fn a_nondefault_claude_executable_returns_its_distinctive_answer() {
        let directory = private_workdir().unwrap();
        let script = fake_agent(
            directory.path(),
            "fake-claude",
            &format!("printf '%s\n' '{CLAUDE_TEST_REPLY}'"),
        );
        let (mut settings, request) = agent_test_request();
        settings
            .values
            .insert("llm.agents.claude_code.executable".into(), json!(script));
        let answer = claude_code(
            &request,
            &settings,
            &BTreeMap::new(),
            Duration::from_secs(5),
            1 << 20,
        )
        .unwrap()
        .unwrap();
        assert_eq!(answer.content, r#"{"source":"fake-claude"}"#);
    }

    #[test]
    fn a_nondefault_claude_model_is_passed_to_the_agent() {
        let directory = private_workdir().unwrap();
        let recorded = directory.path().join("args.txt");
        fake_agent(
            directory.path(),
            "claude",
            &format!(
                "printf '%s\n' \"$@\" > '{}'\nprintf '%s\n' '{CLAUDE_TEST_REPLY}'",
                recorded.display()
            ),
        );
        let (mut settings, request) = agent_test_request();
        settings.values.insert(
            "llm.agents.claude_code.model".into(),
            json!("test-claude-model"),
        );
        let env = BTreeMap::from([("PATH".into(), directory.path().display().to_string())]);
        claude_code(&request, &settings, &env, Duration::from_secs(5), 1 << 20)
            .unwrap()
            .unwrap();
        let args = std::fs::read_to_string(recorded).unwrap();
        assert!(
            args.lines()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|pair| pair == ["--model", "test-claude-model"]),
            "{args}"
        );
    }

    #[test]
    fn a_nondefault_codex_executable_returns_its_distinctive_answer() {
        let directory = private_workdir().unwrap();
        let script = fake_agent(
            directory.path(),
            "fake-codex",
            r#"out=''; prev=''
for a in "$@"; do [ "$prev" = -o ] && out=$a; prev=$a; done
printf '%s' '{"source":"fake-codex"}' > "$out""#,
        );
        let (mut settings, request) = agent_test_request();
        settings
            .values
            .insert("llm.agents.codex.executable".into(), json!(script));
        let answer = codex(
            &request,
            &settings,
            &BTreeMap::new(),
            Duration::from_secs(5),
            1 << 20,
        )
        .unwrap()
        .unwrap();
        assert_eq!(answer.content, r#"{"source":"fake-codex"}"#);
    }

    // One-request version of the HTTP fixture in tests/ollama.rs.
    fn api_fixture() -> (String, std::thread::JoinHandle<(String, Value)>) {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(stream) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("content-length:") {
                    length = line
                        .split_once(':')
                        .unwrap()
                        .1
                        .trim()
                        .parse::<usize>()
                        .unwrap();
                }
                request.push_str(&line);
            }
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).unwrap();
            let body = r#"{"choices":[{"message":{"content":"{}"}}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            (request, serde_json::from_slice(&bytes).unwrap())
        });
        (endpoint, worker)
    }

    #[test]
    fn a_nondefault_api_endpoint_receives_the_chat_completion_post() {
        let (endpoint, worker) = api_fixture();
        let (mut settings, request) = agent_test_request();
        settings
            .values
            .insert("llm.api.endpoint".into(), json!(endpoint));
        settings
            .values
            .insert("llm.api.model".into(), json!("fixture-model"));
        api(
            &request,
            &settings,
            &BTreeMap::new(),
            Duration::from_secs(5),
            1 << 20,
        )
        .unwrap()
        .unwrap();
        assert!(
            worker
                .join()
                .unwrap()
                .0
                .starts_with("POST /v1/chat/completions HTTP/1.1\r\n")
        );
    }

    #[test]
    fn a_nondefault_api_model_is_sent_in_the_request_body() {
        let (endpoint, worker) = api_fixture();
        let (mut settings, request) = agent_test_request();
        settings
            .values
            .insert("llm.api.endpoint".into(), json!(endpoint));
        settings
            .values
            .insert("llm.api.model".into(), json!("test-api-model"));
        api(
            &request,
            &settings,
            &BTreeMap::new(),
            Duration::from_secs(5),
            1 << 20,
        )
        .unwrap()
        .unwrap();
        assert_eq!(worker.join().unwrap().1["model"], "test-api-model");
    }

    #[test]
    fn a_nondefault_api_key_variable_supplies_the_bearer_token() {
        let (endpoint, worker) = api_fixture();
        let (mut settings, request) = agent_test_request();
        settings
            .values
            .insert("llm.api.endpoint".into(), json!(endpoint));
        settings
            .values
            .insert("llm.api.model".into(), json!("fixture-model"));
        settings
            .values
            .insert("llm.api.api_key_env".into(), json!("TEST_AGENT_API_KEY"));
        let env = BTreeMap::from([("TEST_AGENT_API_KEY".into(), "test-token".into())]);
        api(&request, &settings, &env, Duration::from_secs(5), 1 << 20)
            .unwrap()
            .unwrap();
        assert!(worker.join().unwrap().0.lines().any(|line| {
            let Some((name, value)) = line.split_once(':') else {
                return false;
            };
            name.eq_ignore_ascii_case("authorization") && value.trim() == "Bearer test-token"
        }));
    }

    #[test]
    fn codex_gets_the_configured_model_and_reasoning_effort() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("lab-codex-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("codex");
        // Records its arguments (shell builtins only: the agent runs with
        // the given PATH alone) and answers an empty object.
        let recorded = directory.join("args.txt");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nout=''; prev=''\nfor a in \"$@\"; do [ \"$prev\" = -o ] && out=$a; prev=$a; done\nprintf '%s\\n' \"$@\" > '{}'\nprintf '{{}}' > \"$out\"\n",
                recorded.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = BTreeMap::from([("PATH".into(), directory.display().to_string())]);
        let document = linguist_core::LearningDocument::from_json(include_bytes!(
            "../../../contracts/v2/fixtures/vocabulary.json"
        ))
        .unwrap();
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        let request = crate::generation::build_request(&document, &settings).unwrap();
        let args = |settings: &Effective| {
            let out = codex(&request, settings, &env, Duration::from_secs(10), 1 << 20)
                .unwrap()
                .unwrap();
            assert_eq!(out.content, "{}");
            std::fs::read_to_string(&recorded)
                .unwrap()
                .replace('\n', " ")
        };
        let plain = args(&settings);
        assert!(
            !plain.contains("-m ") && !plain.contains("model_reasoning_effort"),
            "{plain}"
        );
        settings
            .values
            .insert("llm.agents.codex.model".into(), json!("gpt-6.1-sol"));
        settings
            .values
            .insert("llm.agents.codex.reasoning_effort".into(), json!("low"));
        let tuned = args(&settings);
        assert!(tuned.contains("-m gpt-6.1-sol"), "{tuned}");
        assert!(
            tuned.contains("-c model_reasoning_effort=\"low\""),
            "{tuned}"
        );
        assert!(tuned.contains("-c approval_policy=\"never\""), "{tuned}");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_nondefault_quota_cooldown_sets_the_persisted_expiry() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory = std::env::temp_dir().join(format!("lab-cooldown-{}", uuid::Uuid::new_v4()));
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.display().to_string()),
        );
        settings
            .values
            .insert("llm.quota_cooldown_seconds".into(), json!(60));
        let environment = BTreeMap::new();
        let before = now();
        cool_down(
            Provider::Codex,
            "You've hit your usage limit.",
            &settings,
            &environment,
        );
        let after = now();
        let path = cooldown_path(Provider::Codex, &settings, &environment).unwrap();
        let persisted: Cooldown = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!((before + 60..=after + 60).contains(&persisted.until));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_agent_at_its_usage_limit_is_skipped_until_the_cooldown_ends() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("lab-quota-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("codex");
        let calls = directory.join("calls.txt");
        // Answers its usage limit and counts its runs (shell builtins only),
        // as codex-cli 0.174 does: the limit in its JSON on stdout, and an
        // approval warning as the last line on stderr (WP-24 1695).
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
[ "$1" = --version ] && exit 0
echo run >> '{}'
echo 'WARNING: This thread is configured to ask a human for approval.' >&2
echo '{{"type":"turn.failed","error":{{"message":"You hit your usage limit. Try again later."}}}}'
echo '- To disable approval prompts for this and future turns, pass --config.' >&2
exit 1
"#,
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = BTreeMap::from([("PATH".into(), directory.display().to_string())]);
        let document = linguist_core::LearningDocument::from_json(include_bytes!(
            "../../../contracts/v2/fixtures/vocabulary.json"
        ))
        .unwrap();
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.join("state").display().to_string()),
        );
        settings
            .values
            .insert("llm.provider".into(), json!("codex"));
        settings
            .values
            .insert("llm.fallback".into(), json!(["ollama"]));
        let request = crate::generation::build_request(&document, &settings).unwrap();
        assert_eq!(current(&settings, &env).unwrap(), Some(Provider::Codex));
        let first = generate(Provider::Codex, &request, &settings, &env).unwrap_err();
        assert!(
            first.starts_with("AGENT_FAILED") && usage_limited(&first),
            "{first}"
        );
        // Skipped without running it; drafts go to the next provider.
        let second = generate(Provider::Codex, &request, &settings, &env).unwrap_err();
        assert!(
            second.starts_with("AGENT_QUOTA_COOLDOWN: codex") && usage_limited(&second),
            "{second}"
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
        assert_eq!(current(&settings, &env).unwrap(), Some(Provider::Ollama));
        // Once the cooldown ends it is tried again.
        let path = cooldown_path(Provider::Codex, &settings, &env).unwrap();
        std::fs::write(&path, br#"{"until": 1, "said": "old"}"#).unwrap();
        assert_eq!(current(&settings, &env).unwrap(), Some(Provider::Codex));
        let _ = generate(Provider::Codex, &request, &settings, &env).unwrap_err();
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 2);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_agent_past_its_own_budget_cools_down_until_the_window_frees() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory = std::env::temp_dir().join(format!("lab-budget-{}", uuid::Uuid::new_v4()));
        let env = BTreeMap::from([("PATH".into(), directory.display().to_string())]);
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.join("state").display().to_string()),
        );
        settings
            .values
            .insert("llm.provider".into(), json!("codex"));
        settings
            .values
            .insert("llm.fallback".into(), json!(["ollama"]));
        // No budget: nothing is counted.
        count_call(Provider::Codex, &settings, &env);
        assert!(calls_path(Provider::Codex, &settings, &env).is_some_and(|p| !p.exists()));
        settings
            .values
            .insert("llm.agents.max_calls_per_window".into(), json!(2));
        settings
            .values
            .insert("llm.agents.budget_window_seconds".into(), json!(3600));
        count_call(Provider::Codex, &settings, &env);
        assert!(cooling(Provider::Codex, &settings, &env).is_none());
        assert_eq!(current(&settings, &env).unwrap(), Some(Provider::Codex));
        count_call(Provider::Codex, &settings, &env);
        let spent = cooling(Provider::Codex, &settings, &env).unwrap();
        assert!(spent.until > now() + 3500 && usage_limited(&spent.error(Provider::Codex)));
        assert_eq!(current(&settings, &env).unwrap(), Some(Provider::Ollama));
        // Calls older than the window no longer count.
        let path = calls_path(Provider::Codex, &settings, &env).unwrap();
        std::fs::write(&path, "1\n2\n").unwrap();
        assert!(cooling(Provider::Codex, &settings, &env).is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn codex_cools_down_once_its_own_window_is_as_full_as_allowed() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory = std::env::temp_dir().join(format!("lab-window-{}", uuid::Uuid::new_v4()));
        let day = directory.join("codex/sessions/2026/10/18");
        std::fs::create_dir_all(&day).unwrap();
        let session = day.join("rollout-2026-10-18T18-15-26-thread-1.jsonl");
        let resets = now() + 3600;
        std::fs::write(
            &session,
            format!(
                "{{\"type\":\"session_meta\"}}\n{{\"payload\":{{\"rate_limits\":{{\"primary\":{{\"used_percent\":80.0,\"window_minutes\":300,\"resets_at\":{resets}}}}}}}}}\n"
            ),
        )
        .unwrap();
        let env = BTreeMap::from([(
            "CODEX_HOME".to_owned(),
            directory.join("codex").display().to_string(),
        )]);
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.join("state").display().to_string()),
        );
        // No limit set: nothing is watched.
        assert!(window_spent(Provider::Codex, &settings, &env).is_none());
        settings
            .values
            .insert("llm.agents.codex.max_window_percent".into(), json!(75));
        record_window(
            b"{\"type\":\"thread.started\",\"thread_id\":\"thread-1\"}\n",
            &settings,
            &env,
        );
        assert!(!session.exists(), "the session file is removed");
        let spent = cooling(Provider::Codex, &settings, &env).unwrap();
        assert_eq!(spent.until, resets);
        assert!(usage_limited(&spent.error(Provider::Codex)));
        // Below the limit: Codex drafts.
        settings
            .values
            .insert("llm.agents.codex.max_window_percent".into(), json!(90));
        assert!(cooling(Provider::Codex, &settings, &env).is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn calls_in_flight_stop_a_capped_provider_before_its_cap() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory =
            std::env::temp_dir().join(format!("lab-window-step-{}", uuid::Uuid::new_v4()));
        let env = BTreeMap::new();
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.join("state").display().to_string()),
        );
        let path = window_path(Provider::ClaudeCode, &settings, &env).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let resets = now() + 3600;
        // Each finished call reports the window's running total.
        for used in [50.0, 51.0, 52.0, 53.0] {
            let mut body = json!({"used_percent": used, "resets_at": resets, "at": now()});
            keep_step(&path, &mut body);
            std::fs::write(&path, body.to_string()).unwrap();
        }
        let window: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(window["step_percent"], json!(1.0), "one point per call");
        settings.values.insert(
            "llm.agents.claude_code.max_window_percent".into(),
            json!(65),
        );
        settings
            .values
            .insert("llm.agents.parallel".into(), json!(8));
        // 53% used, 8 calls of about 1% each in flight: 61% < 65%, drafts.
        assert!(window_spent(Provider::ClaudeCode, &settings, &env).is_none());
        settings
            .values
            .insert("llm.agents.parallel".into(), json!(12));
        // 12 in flight would end at 65%: stop now.
        let spent = window_spent(Provider::ClaudeCode, &settings, &env).unwrap();
        assert_eq!(spent.until, resets);
        // A new window keeps the estimate but does not count the reset as a step.
        let mut body = json!({"used_percent": 2.0, "resets_at": resets + 18000, "at": now()});
        keep_step(&path, &mut body);
        assert_eq!(body["step_percent"], json!(1.0));
        // At 100% the provider itself stops: no early stop.
        settings.values.insert(
            "llm.agents.claude_code.max_window_percent".into(),
            json!(100),
        );
        assert!(window_spent(Provider::ClaudeCode, &settings, &env).is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn claude_cools_down_once_its_own_window_is_as_full_as_allowed() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory =
            std::env::temp_dir().join(format!("lab-claude-window-{}", uuid::Uuid::new_v4()));
        let env = BTreeMap::new();
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.display().to_string()),
        );
        let resets = now() + 3600;
        let stream = format!(
            "{{\"type\":\"system\"}}\n{{\"type\":\"rate_limit_event\",\"rate_limit_info\":{{\"status\":\"allowed\",\"unifiedWindows\":{{\"five_hour\":{{\"utilization\":0.7,\"resetsAt\":{resets},\"status\":\"allowed\"}}}}}}}}\n{{\"type\":\"result\"}}\n"
        );
        // No limit set: nothing is watched.
        assert!(cooling(Provider::ClaudeCode, &settings, &env).is_none());
        settings.values.insert(
            "llm.agents.claude_code.max_window_percent".into(),
            json!(65),
        );
        record_claude_window(stream.as_bytes(), &settings, &env);
        let spent = cooling(Provider::ClaudeCode, &settings, &env).unwrap();
        assert_eq!(spent.until, resets);
        assert!(
            spent
                .said
                .contains("llm.agents.claude_code.max_window_percent")
        );
        // Codex has its own window: untouched.
        assert!(cooling(Provider::Codex, &settings, &env).is_none());
        settings.values.insert(
            "llm.agents.claude_code.max_window_percent".into(),
            json!(80),
        );
        assert!(cooling(Provider::ClaudeCode, &settings, &env).is_none());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_provider_near_its_weekly_limit_drafts_last() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory = std::env::temp_dir().join(format!("lab-weekly-{}", uuid::Uuid::new_v4()));
        let env = BTreeMap::new();
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.display().to_string()),
        );
        settings
            .values
            .insert("llm.provider".into(), json!("codex"));
        settings
            .values
            .insert("llm.fallback".into(), json!(["claude_code"]));
        settings.values.insert(
            "llm.agents.claude_code.max_window_percent".into(),
            json!(65),
        );
        let first = |settings: &Effective| chain(settings).unwrap()[0];
        assert_eq!(first(&settings), Provider::Codex);
        // Codex reports 85% of its week: Claude Code goes first.
        let path = window_path(Provider::Codex, &settings, &env).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let resets = now() + 86_400;
        std::fs::write(
            &path,
            json!({"used_percent": 5.0, "resets_at": now() + 3600, "at": now(),
                   "weekly_percent": 85.0, "weekly_resets_at": resets})
            .to_string(),
        )
        .unwrap();
        assert_eq!(first(&settings), Provider::ClaudeCode);
        assert_eq!(
            chain(&settings).unwrap(),
            [Provider::ClaudeCode, Provider::Codex]
        );
        // Guard 0 never moves; a week that reset no longer counts.
        settings
            .values
            .insert("llm.agents.weekly_guard_percent".into(), json!(0));
        assert_eq!(first(&settings), Provider::Codex);
        settings
            .values
            .insert("llm.agents.weekly_guard_percent".into(), json!(80));
        std::fs::write(
            &path,
            json!({"used_percent": 5.0, "resets_at": now() + 3600, "at": now(),
                   "weekly_percent": 85.0, "weekly_resets_at": now() - 5})
            .to_string(),
        )
        .unwrap();
        assert_eq!(first(&settings), Provider::Codex);
        // A run that reports no weekly share keeps the known one while its week lasts.
        let mut body = json!({"used_percent": 6.0});
        std::fs::write(
            &path,
            json!({"weekly_percent": 90.0, "weekly_resets_at": resets}).to_string(),
        )
        .unwrap();
        keep_weekly(&path, &mut body, None);
        assert_eq!(body["weekly_percent"], json!(90.0));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_provider_whose_capacity_expires_first_drafts_first() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory = std::env::temp_dir().join(format!("lab-order-{}", uuid::Uuid::new_v4()));
        let env = BTreeMap::new();
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.display().to_string()),
        );
        settings
            .values
            .insert("llm.provider".into(), json!("codex"));
        settings
            .values
            .insert("llm.fallback".into(), json!(["claude_code"]));
        let paths: Vec<(Provider, PathBuf)> = [Provider::Codex, Provider::ClaudeCode]
            .into_iter()
            .map(|p| (p, window_path(p, &settings, &env).unwrap()))
            .collect();
        let write = move |provider: Provider, five: f64, week: f64, week_hours: u64| {
            let path = paths
                .iter()
                .find(|(p, _)| *p == provider)
                .unwrap()
                .1
                .clone();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                path,
                json!({"used_percent": five, "resets_at": now() + 3600, "at": now(),
                       "weekly_percent": week, "weekly_resets_at": now() + week_hours * 3600})
                .to_string(),
            )
            .unwrap();
        };
        // No report: the configured order.
        assert_eq!(chain(&settings).unwrap()[0], Provider::Codex);
        // Claude's week ends in an hour with 40% left; Codex's week has days left.
        write(Provider::ClaudeCode, 10.0, 40.0, 1);
        write(Provider::Codex, 10.0, 2.0, 160);
        assert_eq!(chain(&settings).unwrap()[0], Provider::ClaudeCode);
        // Switched off: the configured order.
        settings
            .values
            .insert("llm.agents.auto_order".into(), json!(false));
        assert_eq!(chain(&settings).unwrap()[0], Provider::Codex);
        settings
            .values
            .insert("llm.agents.auto_order".into(), json!(true));
        // Claude near its weekly limit goes last whatever its hourly share.
        write(Provider::ClaudeCode, 10.0, 85.0, 1);
        assert_eq!(chain(&settings).unwrap()[0], Provider::Codex);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_manager_provider_keeps_room_in_its_window() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        // Unset: the manager's provider is held to the ceiling (80), the other is free.
        assert_eq!(window_limit(Provider::ClaudeCode, &settings), Some(80.0));
        assert_eq!(window_limit(Provider::Codex, &settings), None);
        // A lower setting wins; a higher one is cut.
        settings.values.insert(
            "llm.agents.claude_code.max_window_percent".into(),
            json!(65),
        );
        assert_eq!(window_limit(Provider::ClaudeCode, &settings), Some(65.0));
        settings.values.insert(
            "llm.agents.claude_code.max_window_percent".into(),
            json!(100),
        );
        assert_eq!(window_limit(Provider::ClaudeCode, &settings), Some(80.0));
        // The manager can be Codex instead; 0 switches the ceiling off.
        settings
            .values
            .insert("llm.agents.manager".into(), json!("codex"));
        assert_eq!(window_limit(Provider::ClaudeCode, &settings), Some(100.0));
        assert_eq!(window_limit(Provider::Codex, &settings), Some(80.0));
        settings
            .values
            .insert("llm.agents.manager_window_ceiling_percent".into(), json!(0));
        assert_eq!(window_limit(Provider::Codex, &settings), None);
    }

    #[test]
    fn a_refused_draft_is_kept_with_its_error() {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        let directory = std::env::temp_dir().join(format!("lab-rejected-{}", uuid::Uuid::new_v4()));
        let env = BTreeMap::new();
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        settings.values.insert(
            "storage.state_dir".into(),
            json!(directory.join("state").display().to_string()),
        );
        keep_rejected(
            Provider::Codex,
            &settings,
            &env,
            "doc-1",
            "GENERATION_EXAMPLE_LANGUAGE",
            b"{\"x\":1}",
        );
        let text =
            std::fs::read_to_string(directory.join("state/agents/rejected-codex.jsonl")).unwrap();
        let line: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(line["document_id"], "doc-1");
        assert_eq!(line["error"], "GENERATION_EXAMPLE_LANGUAGE");
        assert_eq!(line["draft"], "{\"x\":1}");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_timed_out_agent_is_ended_with_everything_it_started() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("lab-timeout-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("wrapper");
        let pidfile = directory.join("child.pid");
        // A wrapper whose own child would outlive it (codex-meter.sh -> codex).
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
                pidfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]);
        let started = Instant::now();
        let result = run(
            Command::new(&script),
            &directory,
            "",
            &env,
            Duration::from_millis(500),
            1024,
        );
        assert_eq!(result.err().as_deref(), Some("AGENT_TIMEOUT"));
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the wrapper's child {pid} outlived the timeout");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn agents_are_found_only_on_the_given_path() {
        let directory = std::env::temp_dir().join(format!("lab-agents-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let script = directory.join("fake-agent");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = directory.join("linked-agent");
        std::os::unix::fs::symlink(&script, &link).unwrap();
        let env = BTreeMap::from([("PATH".into(), directory.display().to_string())]);
        assert_eq!(locate("fake-agent", &env), Some(script.clone()));
        // A tool-manager shim keeps its own name.
        assert_eq!(locate("linked-agent", &env), Some(link));
        assert_eq!(locate("fake-agent", &BTreeMap::new()), None);
        assert_eq!(locate("missing", &env), None);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
