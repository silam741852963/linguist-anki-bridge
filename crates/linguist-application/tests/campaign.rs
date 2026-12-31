//! WP-24 campaign engine over a fake CLI and companion: the full batch
//! lifecycle, the guardrails, and recovery when the tick is killed after
//! any child command (the effect happened, its record did not).
use linguist_application::campaign::{
    self, BatchData, Definition, Limits, SourceSpec, Spec,
    engine::{Collection, Context, ItemAction, Output, Runner},
    select::{self, NoteInfo},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use uuid::Uuid;

fn source(id: &str) -> SourceSpec {
    SourceSpec {
        id: id.into(),
        query: "deck:x".into(),
        purpose: "japanese_vocab".into(),
        settings: vec!["audio.provider=dictionary".into()],
        target_models: vec!["Linguist Vocabulary v3".into()],
        word_field: Some("Word".into()),
        reading_field: Some("Reading".into()),
        picture_field: Some("Picture".into()),
        audio_field: Some("Audio".into()),
        language: "ja".into(),
        merge_duplicates: true,
        extra_agent_codes: vec![],
    }
}

fn note(id: &str, word: &str, reading: &str, reps: u32) -> NoteInfo {
    NoteInfo {
        id: id.into(),
        model: "2. Picture Words".into(),
        fields: BTreeMap::from([
            ("Word".into(), word.into()),
            ("Reading".into(), reading.into()),
            ("Picture".into(), "<img src=\"a.jpg\">".into()),
            ("Audio".into(), "[sound:a.mp3]".into()),
        ]),
        reps,
    }
}

#[test]
fn cohorts_follow_the_collection_analysis_rules() {
    let s = source("ja");
    let class = |n: &NoteInfo| select::classify(&s, n, false);
    assert_eq!(class(&note("1", "冷房", "れいぼう", 0)), "plain");
    assert_eq!(
        class(&note("2", "朝  ご  飯", "あさごはん", 0)),
        "plain",
        "spaces are formatting"
    );
    assert_eq!(
        class(&note("3", "祖父 お祖父さん", "そふ", 0)),
        "split_candidate"
    );
    assert_eq!(
        class(&note("4", "治る; 直る", "なおる", 0)),
        "split_candidate"
    );
    assert_eq!(
        class(&note("5", "味見(する/を見る)", "あじみ", 0)),
        "split_candidate"
    );
    assert_eq!(class(&note("6", "なぜか", "なぜか", 0)), "kana_only");
    let mut silent = note("7", "神秘", "しんぴ", 0);
    silent.fields.insert("Audio".into(), "しんぴ".into());
    assert_eq!(class(&silent), "missing_media");
    assert_eq!(
        select::text("<span style=\"x\">よ</span>&nbsp;<b>り</b>[sound:x.mp3]"),
        "よ り"
    );
    let notes = [
        note("10", "本", "ほん", 3),
        note("11", "本", "ほん", 9),
        note("12", "本", "もと", 1),
        note("13", "僧侶", "そう りょ", 2),
        note("14", "僧侶", "そうりょ", 2),
    ];
    let groups = select::duplicate_groups(&s, &notes);
    assert_eq!(
        groups,
        vec![
            vec!["13".to_owned(), "14".into()],
            vec!["11".into(), "10".into()]
        ]
    );
}

/// A fake `linguist-anki-bridge`: just enough state to answer each command
/// the engine sends, with every effect counted.
#[derive(Default)]
struct World {
    calls: Vec<String>,
    /// Threads that sent commands (lanes and prep workers).
    threads: BTreeSet<String>,
    prepare_delay_ms: u64,
    next: u64,
    prepare_jobs: BTreeMap<String, Vec<String>>,
    plans: BTreeMap<String, Plan>,
    apply_jobs: BTreeMap<String, (String, Vec<String>, bool)>,
    applied: BTreeMap<String, u32>,
    deleted: BTreeSet<String>,
    checkpoints: Vec<(String, u64)>,
    /// Notes whose sense the policy cannot decide until the agent does.
    hard: BTreeSet<String>,
    agent_decided: BTreeSet<String>,
    /// Drafts made by the next `plans generate` (each reopens its note's reviews).
    drafts: usize,
    /// A prepare job with more notes cannot publish its plan.
    max_notes: Option<usize>,
    /// Notes whose audio synthesis found the service down, and how many
    /// enrichment runs it takes until it is back.
    outage: BTreeMap<String, u32>,
    reenriched: Vec<String>,
    /// Notes whose missing dictionary entry was not written (provider error),
    /// and how many dictionary runs fail the same way.
    dictionary_outage: BTreeMap<String, (u32, String)>,
    redictionaried: Vec<String>,
    /// Split units (`plans split-vocab`) whose word was never looked up.
    unlooked: BTreeSet<String>,
    /// Notes whose every draft meets the provider's usage limit.
    limited: BTreeSet<String>,
    /// Notes whose staged render is stale (STAGED_RENDER_MISMATCH).
    stale_render: BTreeSet<String>,
    restaged: Vec<String>,
    /// Notes whose read fails (Anki busy) this many more times.
    read_fail: BTreeMap<String, u32>,
    /// The code those reads fail with (None: SOURCE_READ_CONNECTION_FAILED).
    read_fail_code: Option<&'static str>,
    /// Apply runs that fail on a held lease this many more times.
    lease_held: u32,
    /// Notes `plans generate` skips as GENERATION_ATTEMPTS_EXHAUSTED.
    spent: BTreeSet<String>,
    /// Notes whose document has an empty example list.
    bare: BTreeSet<String>,
    drafting_off: bool,
    /// Notes whose document's expression is this word (none otherwise).
    words: BTreeMap<String, String>,
    read_retries: u32,
    /// Retries the prepare job's attempt budget still allows (None: any).
    retry_budget: Option<u32>,
    /// Notes with empty required content (REQUIRED_CONTENT) until a
    /// `plans generate` drafts them, after this many generate calls.
    undrafted: BTreeSet<String>,
    undrafted_skips: u32,
    /// Every `plans generate` fails as a command (no JSON) with this error.
    generate_error: Option<String>,
    /// The next `plans generate` calls fail every item with this error.
    draft_fail: Option<(u32, String)>,
    /// An apply that ends needing recovery, then reconcile attempts that
    /// stay unresolved (exit 4) this many times before one resolves it.
    recovery: Option<u32>,
    /// The agent decides the hard notes right after the next policy pass,
    /// while the review step is still running.
    agent_edits_mid_review: bool,
    /// The next policy passes find the companion without its collection
    /// session (Anki reopening the collection): conflict, exit 5.
    no_session: u32,
    anki_down: bool,
    /// The next apply runs halt because the companion lost its collection
    /// session, before writing anything.
    apply_halts: u32,
    /// Notes whose apply item fails before writing (ANKI_READ_TIMEOUT) this
    /// many more times, and the failed items of each job.
    apply_timeouts: BTreeMap<String, u32>,
    /// Those items are reported `failed` and retry-eligible, as the
    /// executor did for 463, instead of `failed_before_write`.
    apply_timeouts_eligible: bool,
    job_failed: BTreeMap<String, BTreeSet<String>>,
    /// The next apply runs halt with the checkpoint file gone: the first
    /// item fails before writing, the rest stay pending.
    checkpoint_gone: u32,
    /// Notes an apply job leaves out without writing them (state `skipped`).
    apply_drops: BTreeSet<String>,
    /// The halted run's stop code (default CHECKPOINT_ARTIFACT_MISSING).
    checkpoint_gone_stop: Option<&'static str>,
    /// Items states a halted run left, per job (item -> state, code).
    job_left: BTreeMap<String, BTreeMap<String, (String, String)>>,
    /// A split group of this note: its unit documents besides the anchor.
    split: Option<(String, Vec<String>)>,
    /// Split units that validation leaves with an open review issue.
    split_review: BTreeSet<String>,
    /// A unit left out of the recorded approval (an approval made before
    /// the engine left out a group with an unapproved unit).
    approve_drop: Option<String>,
    approved_items: Vec<String>,
    /// Split units whose validation carries a warning of their own.
    split_warning: BTreeSet<String>,
}

const GROUP: &str = "00000000-0000-4000-a000-000000000001";

#[derive(Clone, Default)]
struct Plan {
    revision: u32,
    notes: Vec<String>,
    decided: BTreeSet<String>,
    merged: Vec<String>,
}

fn doc(note: &str) -> String {
    format!(
        "00000000-0000-4000-8000-{:012}",
        note.parse::<u64>().unwrap()
    )
}

struct FakeCli {
    world: Mutex<World>,
    /// Panic (a killed tick) after this many child commands.
    kill_after: AtomicU64,
    clock: AtomicU64,
}

impl FakeCli {
    fn answer(&self, args: &[String]) -> Output {
        let mut w = self.world.lock().unwrap();
        w.calls.push(args.join(" "));
        w.next += 1;
        let id = format!("00000000-0000-4000-9000-{:012}", w.next);
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        let ok = |json: Value| Output {
            code: 0,
            json,
            stderr: String::new(),
        };
        let plan_view = |p: &Plan, issues_only: bool| {
            let open: Vec<Value> = p
                .notes
                .iter()
                .filter(|n| !p.decided.contains(*n))
                .map(|n| json!({"issue": {"id": format!("DICTIONARY_SENSE_REVIEW:{n}")}, "request_identity": {"document_id": doc(n)}}))
                .chain(p.notes.iter().filter(|n| w.undrafted.contains(*n))
                    .map(|n| json!({"issue": {"id": "REQUIRED_CONTENT:meaning", "code": "REQUIRED_CONTENT"}, "request_identity": {"document_id": doc(n)}})))
                .chain(p.notes.iter().filter(|n| w.stale_render.contains(*n))
                    .map(|n| json!({"issue": {"id": "STAGED_RENDER_MISMATCH:document", "code": "STAGED_RENDER_MISMATCH"}, "request_identity": {"document_id": doc(n)}})))
                .collect();
            let groups: Vec<Value> = w.split.iter().map(|(anchor, units)| json!({"id": GROUP, "anchor_document": doc(anchor), "units": units})).collect();
            let mut v = json!({"revision": p.revision, "digest": format!("d{}", p.revision), "issues": open, "grammar_groups": groups,
                "settings": {"values": {"llm.enabled": !w.drafting_off}}});
            if !issues_only {
                v["documents"] = p.notes.iter().map(|n| json!({"id": doc(n),
                    "issues": if w.outage.get(n).is_some_and(|left| *left > 0) { json!([{"code": "AUDIO_SYNTHESIS_FAILED", "message": "VOICEVOX_UNAVAILABLE: engine down; no audio candidate was staged. Audio is optional."}]) }
                        else if let Some((left, error)) = w.dictionary_outage.get(n).filter(|(left, _)| *left > 0) { let _ = left; json!([{"code": "DICTIONARY_ENTRY_GENERATION_FAILED", "message": format!("DICTIONARY_ENTRY_FAILED: codex: {error}; author the meaning instead.")}]) }
                        else { json!([]) },
                    "target_language": "ja", "content": {"kind": "vocabulary", "body": {"expression": w.words.get(n).cloned().unwrap_or_default(), "examples": if w.bare.contains(n) { json!([]) } else { json!([{"sentence": "s"}]) }, "meaning": if w.dictionary_outage.get(n).is_some_and(|(left, _)| *left > 0) || w.unlooked.contains(n) { "" } else { "meaning" },
                        "dictionary": if w.unlooked.contains(n) { json!([]) } else { json!([{"sense": "x"}]) }}},
                    "media": [],
                    "sources": if w.unlooked.contains(n) { json!([{"kind": "vocabulary_split_request_v1", "location": "local_split_request"}]) } else { json!([{"location": format!("anki_note:{n}")}]) },
                    "reviews": if p.decided.contains(n) { json!([{"actor": if w.agent_decided.contains(n) { "claude-agent" } else { "campaign-policy" }}]) } else { json!([]) }})).collect();
            }
            v
        };
        match a.as_slice() {
            ["jobs", "create", "--mode", "prepare", rest @ ..] => {
                let notes: Vec<String> = rest.chunks(2).map(|c| c[1].to_owned()).collect();
                w.prepare_jobs.insert(id.clone(), notes);
                ok(json!({"job_id": id}))
            }
            ["jobs", "run", job] => {
                let notes = w.prepare_jobs[*job].clone();
                let failing: Vec<String> = notes
                    .iter()
                    .filter(|n| w.read_fail.get(*n).is_some_and(|left| *left > 0))
                    .cloned()
                    .collect();
                if !failing.is_empty() && !w.plans.contains_key(*job) {
                    let code = w.read_fail_code.unwrap_or("SOURCE_READ_CONNECTION_FAILED");
                    return ok(json!({"plan": null, "captured_this_run": 0,
                        "item_counts": {"captured": notes.len() - failing.len(), "failed": failing.len(), "pending": 0},
                        "error_counts": {code: failing.len()}}));
                }
                if w.max_notes.is_some_and(|max| notes.len() > max) {
                    return Output {
                        code: 2,
                        json: Value::Null,
                        stderr: json!({"error": "REVAMP_BATCH_ARCHIVE_LIMIT"}).to_string(),
                    };
                }
                w.plans.entry((*job).to_owned()).or_insert(Plan {
                    revision: 1,
                    notes: notes.clone(),
                    ..Default::default()
                });
                ok(
                    json!({"plan": {"id": job}, "item_counts": {"captured": notes.len()}, "error_counts": {}, "captured_this_run": notes.len()}),
                )
            }
            ["jobs", "retry", _, "--failed"] if w.retry_budget == Some(0) => Output {
                code: 4,
                json: json!({"eligible": [], "refused": [{"code": "JOB_RETRY_ATTEMPTS_EXHAUSTED"}]}),
                stderr: String::new(),
            },
            ["jobs", "retry", _, "--failed"] => {
                if let Some(left) = w.retry_budget.as_mut() {
                    *left -= 1;
                }
                w.read_retries += 1;
                for left in w.read_fail.values_mut() {
                    *left = left.saturating_sub(1);
                }
                ok(json!({"retried": true}))
            }
            ["jobs", "publish", job, "--skip-failed"] => {
                let notes = w.prepare_jobs[*job].clone();
                let (bad, good): (Vec<String>, Vec<String>) = notes
                    .into_iter()
                    .partition(|n| w.read_fail.get(n).is_some_and(|left| *left > 0));
                if w.max_notes.is_some_and(|max| good.len() > max) {
                    return Output {
                        code: 2,
                        json: Value::Null,
                        stderr: json!({"error": "REVAMP_BATCH_ARCHIVE_LIMIT"}).to_string(),
                    };
                }
                w.plans.insert(
                    (*job).to_owned(),
                    Plan {
                        revision: 1,
                        notes: good,
                        ..Default::default()
                    },
                );
                let code = w.read_fail_code.unwrap_or("SOURCE_READ_CONNECTION_FAILED");
                ok(json!({"plan": {"id": job},
                    "skipped": bad.iter().map(|n| json!({"note_id": n, "error_code": code})).collect::<Vec<_>>()}))
            }
            ["plans", "show", plan, rest @ ..] => {
                let p = w.plans[*plan].clone();
                ok(plan_view(&p, rest.contains(&"--issues-only")))
            }
            ["plans", "edit", plan, "--base-revision", _, "--restage"] => {
                let notes = w.plans[*plan].notes.clone();
                let stale: Vec<String> = notes
                    .into_iter()
                    .filter(|n| w.stale_render.remove(n))
                    .collect();
                let changed = !stale.is_empty();
                w.restaged.extend(stale);
                let p = w.plans.get_mut(*plan).unwrap();
                if changed {
                    p.revision += 1;
                }
                ok(json!({"revision": p.revision, "changed": changed, "ready": true}))
            }
            ["plans", "merge-notes", plan, "--item", _, rest @ ..] => {
                let merged: Vec<String> = rest.chunks(2).map(|c| c[1].to_owned()).collect();
                let p = w.plans.get_mut(*plan).unwrap();
                p.merged = merged;
                p.revision += 1;
                ok(json!({"revision": p.revision}))
            }
            ["plans", "resolve-batch", _, "--policy", _] if w.no_session > 0 => {
                w.no_session -= 1;
                Output {
                    code: 5,
                    json: if w.anki_down {
                        json!({"outcome": {"conflict": {"document_id": "d", "error": "ANKI_DEPENDENCY_UNAVAILABLE", "index": 0, "issue_id": "SOURCE_NATIVE_HISTORY_REVIEW:document", "pass": 1}}})
                    } else {
                        json!({"outcome": {"conflict": {"error": "CAPABILITY_UNAVAILABLE: the companion declares no mutation variants (API key or collection session missing)"}}})
                    },
                    stderr: String::new(),
                }
            }
            ["plans", "resolve-batch", plan, "--policy", _] => {
                let hard = w.hard.clone();
                let p = w.plans.get_mut(*plan).unwrap();
                let todo: Vec<String> = p
                    .notes
                    .iter()
                    .filter(|n| !p.decided.contains(*n) && !hard.contains(*n))
                    .cloned()
                    .collect();
                for n in &todo {
                    p.decided.insert(n.clone());
                }
                if !todo.is_empty() {
                    p.revision += 1;
                }
                let undecided: Vec<Value> = p.notes.iter().filter(|n| !p.decided.contains(*n))
                    .map(|n| json!({"document_id": doc(n), "issue_id": format!("DICTIONARY_SENSE_REVIEW:{n}"), "reason": "SENSE_READING_UNMATCHED"})).collect();
                let ready = undecided.is_empty();
                let revision = p.revision;
                if std::mem::take(&mut w.agent_edits_mid_review) {
                    let p = w.plans.get_mut(*plan).unwrap();
                    for n in &hard {
                        p.decided.insert(n.clone());
                    }
                    p.revision += 1;
                    w.agent_decided.extend(hard.iter().cloned());
                }
                Output {
                    code: if ready { 0 } else { 4 },
                    json: json!({"revision": revision, "ready": ready, "policy": {"decided": todo.len(), "undecided": undecided}}),
                    stderr: String::new(),
                }
            }
            [
                "plans",
                "regenerate",
                plan,
                "--stage",
                "enrichment",
                "--item-id",
                item,
                ..,
            ] => {
                let note = w.plans[*plan]
                    .notes
                    .iter()
                    .find(|n| doc(n) == *item)
                    .cloned()
                    .unwrap();
                w.reenriched.push(note.clone());
                if let Some(left) = w.outage.get_mut(&note) {
                    *left = left.saturating_sub(1);
                }
                w.plans.get_mut(*plan).unwrap().revision += 1;
                ok(json!({"revision": 0}))
            }
            [
                "plans",
                "regenerate",
                plan,
                "--stage",
                "dictionary",
                "--item-id",
                item,
                ..,
            ] => {
                let note = w.plans[*plan]
                    .notes
                    .iter()
                    .find(|n| doc(n) == *item)
                    .cloned()
                    .unwrap();
                w.redictionaried.push(note.clone());
                w.unlooked.remove(&note);
                if let Some((left, _)) = w.dictionary_outage.get_mut(&note) {
                    *left = left.saturating_sub(1);
                }
                w.plans.get_mut(*plan).unwrap().revision += 1;
                ok(json!({"revision": 0}))
            }
            ["plans", "generate", plan, ..] => {
                if let Some(error) = w.generate_error.clone() {
                    return Output {
                        code: 2,
                        json: Value::Null,
                        stderr: json!({"error": error}).to_string(),
                    };
                }
                if let Some((left, error)) = w.draft_fail.clone() {
                    w.draft_fail = (left > 1).then(|| (left - 1, error.clone()));
                    let notes = w.plans[*plan].notes.clone();
                    return ok(
                        json!({"items": notes.iter().map(|n| json!({"document_id": doc(n), "error": error})).collect::<Vec<_>>()}),
                    );
                }
                let drafts = std::mem::take(&mut w.drafts);
                let undrafted = if w.undrafted_skips == 0 {
                    std::mem::take(&mut w.undrafted)
                } else {
                    w.undrafted_skips -= 1;
                    BTreeSet::new()
                };
                let p = w.plans.get_mut(*plan).unwrap();
                let mut drafted: Vec<String> = p.notes.iter().take(drafts).cloned().collect();
                for n in undrafted {
                    if !drafted.contains(&n) {
                        drafted.push(n);
                    }
                }
                for n in &drafted {
                    p.decided.remove(n);
                }
                if !drafted.is_empty() {
                    p.revision += 1;
                }
                let mut items: Vec<Value> = drafted
                    .iter()
                    .map(|n| json!({"document_id": doc(n), "result": {}}))
                    .collect();
                items.extend(w.spent.iter().map(
                    |n| json!({"document_id": doc(n), "skipped": "GENERATION_ATTEMPTS_EXHAUSTED"}),
                ));
                items.extend(w.limited.iter().map(
                    |n| json!({"document_id": doc(n), "error": "AGENT_QUOTA_COOLDOWN: codex reported its usage limit; skipped until 9"}),
                ));
                ok(json!({ "items": items }))
            }
            ["plans", "bind", plan, ..] => {
                let p = w.plans.get_mut(*plan).unwrap();
                p.revision += 1;
                ok(json!({"revision": p.revision}))
            }
            ["plans", "validate", plan, ..] => {
                let p = &w.plans[*plan];
                ok(
                    json!({"evidence": {"items": p.notes.iter().map(|n| json!({"document_id": doc(n), "issues": [{"severity": "warning", "code": "SCHEMA_CHANGE"}]}))
                        .chain(w.split.iter().flat_map(|(_, units)| units.iter().map(|u| json!({"document_id": u,
                            "issues": if w.split_review.contains(u) { json!([{"severity": "review", "code": "GENERATED_FACT_REVIEW"}]) } else if w.split_warning.contains(u) { json!([{"severity": "warning", "code": "UNIT_WARNING"}]) } else { json!([]) }}))))
                        .collect::<Vec<_>>()}}),
                )
            }
            ["plans", "approve", ..] => {
                // The real approval refuses a warning of no approved item.
                let approved: Vec<&String> = args
                    .windows(2)
                    .filter(|p| p[0] == "--item-id")
                    .map(|p| &p[1])
                    .collect();
                let unit_approved = w.split_warning.iter().any(|u| approved.contains(&u));
                if args.iter().any(|a| a == "UNIT_WARNING") && !unit_approved {
                    return Output {
                        code: 2,
                        json: Value::Null,
                        stderr: json!({"error": "UNKNOWN_WARNING_ACCEPTANCE"}).to_string(),
                    };
                }
                let drop = w.approve_drop.clone();
                w.approved_items = args
                    .windows(2)
                    .filter(|p| p[0] == "--item-id" && Some(&p[1]) != drop.as_ref())
                    .map(|p| p[1].clone())
                    .collect();
                ok(json!({"noop": false}))
            }
            ["apply", .., "--accept-schema-change", "--apply"] => {
                let (anchor, units) = w.split.clone().unwrap();
                if std::iter::once(doc(&anchor))
                    .chain(units)
                    .all(|u| w.approved_items.contains(&u))
                {
                    ok(json!({"split": {"state": "complete"}}))
                } else {
                    Output {
                        code: 5,
                        json: Value::Null,
                        stderr: json!({"error": "APPLY_APPROVAL_MISSING: approve this exact revision for every selected item first"}).to_string(),
                    }
                }
            }
            [
                "jobs",
                "create",
                "--mode",
                "apply",
                "--plan",
                plan,
                rest @ ..,
            ] => {
                let items: Vec<String> = rest
                    .windows(2)
                    .filter(|w| w[0] == "--item-id")
                    .map(|w| w[1].to_owned())
                    .collect();
                let now = self.clock.load(Ordering::SeqCst);
                w.checkpoints.push((format!("cp-{id}"), now));
                w.apply_jobs
                    .insert(id.clone(), ((*plan).to_owned(), items, false));
                ok(json!({"job": {"job_id": id}}))
            }
            ["backup", "list", ..] => {
                let list: Vec<Value> = w.checkpoints.iter().map(|(c, t)| json!({"id": c, "path": format!("/nonexistent/{c}.colpkg"), "created_ms": t})).collect();
                ok(json!({"checkpoints": list}))
            }
            ["jobs", "run" | "resume", _, "--apply"] if w.lease_held > 0 => {
                w.lease_held -= 1;
                Output {
                    code: 5,
                    json: Value::Null,
                    stderr: json!({"error": "LEASE_HELD_OR_OWNER_UNVERIFIED"}).to_string(),
                }
            }
            ["jobs", verb @ ("run" | "resume"), job, "--apply"] if w.recovery.is_some() => {
                let _ = verb;
                // The write lands once; its outcome is unknown until reconciled.
                let (plan, items, ran) = w.apply_jobs[*job].clone();
                for n in w.plans[&plan]
                    .notes
                    .clone()
                    .iter()
                    .filter(|n| !ran && items.contains(&doc(n)))
                {
                    *w.applied.entry(n.clone()).or_default() += 1;
                }
                w.apply_jobs.get_mut(*job).unwrap().2 = true;
                ok(
                    json!({"run": {"stop": "recovery_required", "stop_code": null, "status": {"counts": {"needs_recovery": 1}}}}),
                )
            }
            ["recover", "inspect", "--pending"] => ok(match w.recovery {
                Some(_) => json!({"journals": [{"journal": {"id": "op-1"}}]}),
                None => json!({"journals": []}),
            }),
            ["recover", "reconcile", "op-1", "--apply"] => match w.recovery {
                Some(left) if left > 0 => {
                    w.recovery = Some(left - 1);
                    Output {
                        code: 4,
                        json: json!({"reconcile": {"state": "needs_recovery"}}),
                        stderr: String::new(),
                    }
                }
                _ => {
                    w.recovery = None;
                    // The write had landed: reconcile adopts it.
                    ok(json!({"reconcile": {"state": "committed"}}))
                }
            },
            ["jobs", "run" | "resume", _, "--apply"] if w.apply_halts > 0 => {
                w.apply_halts -= 1;
                ok(
                    json!({"run": {"stop": "halted", "stop_code": "CAPABILITY_UNAVAILABLE", "status": {"counts": {}}}}),
                )
            }
            ["jobs", "run" | "resume", job, "--apply"]
                if w.checkpoint_gone > 0 && !w.apply_jobs[*job].2 =>
            {
                w.checkpoint_gone -= 1;
                let (_, items, _) = w.apply_jobs[*job].clone();
                let stop = w
                    .checkpoint_gone_stop
                    .unwrap_or("CHECKPOINT_ARTIFACT_MISSING");
                // A refused checkpoint fails every item with its own code
                // (WP-24 2862: job 72ad3dcc's one item, CHECKPOINT_REUSE_
                // REJECTED, nothing pending); a session ending leaves the
                // rest pending.
                let left = items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        let state = if stop.starts_with("CHECKPOINT_") {
                            ("failed".into(), stop.into())
                        } else if i == 0 {
                            ("failed".into(), "CHECKPOINT_ARTIFACT_MISSING".into())
                        } else {
                            ("pending".into(), String::new())
                        };
                        (item.clone(), state)
                    })
                    .collect();
                w.job_left.insert((*job).to_owned(), left);
                w.apply_jobs.get_mut(*job).unwrap().2 = true;
                let stop = w
                    .checkpoint_gone_stop
                    .unwrap_or("CHECKPOINT_ARTIFACT_MISSING");
                ok(json!({"run": {"stop": "halted", "stop_code": stop, "status": {"counts": {}}}}))
            }
            ["jobs", verb @ ("run" | "resume"), job, "--apply"] => {
                let _ = verb;
                let (plan, items, ran) = w.apply_jobs[*job].clone();
                let notes = w.plans[&plan].notes.clone();
                // Like the executor: committed items are never dispatched again.
                for n in notes.iter().filter(|n| !ran && items.contains(&doc(n))) {
                    if w.apply_drops.contains(n) {
                        continue;
                    }
                    if let Some(left) = w.apply_timeouts.get_mut(n).filter(|l| **l > 0) {
                        *left -= 1;
                        w.job_failed
                            .entry((*job).to_owned())
                            .or_default()
                            .insert(doc(n));
                        continue;
                    }
                    *w.applied.entry(n.clone()).or_default() += 1;
                }
                w.apply_jobs.get_mut(*job).unwrap().2 = true;
                ok(
                    json!({"run": {"stop": "idle", "stop_code": null, "status": {"counts": {"committed": items.len()}}}}),
                )
            }
            ["jobs", "items", job, ..] if w.job_left.contains_key(*job) => {
                let left = w.job_left[*job].clone();
                ok(
                    json!({"items": left.iter().map(|(i, (state, code))| if state == "failed" {
                    json!({"item_id": i, "state": state, "error_code": code, "retry": "halt", "retry_eligible": true})
                } else {
                    json!({"item_id": i, "state": state})
                }).collect::<Vec<_>>()}),
                )
            }
            ["jobs", "items", job, ..] => {
                let (_, items, _) = w.apply_jobs[*job].clone();
                let failed = w.job_failed.get(*job).cloned().unwrap_or_default();
                let eligible = w.apply_timeouts_eligible;
                let dropped: BTreeSet<String> = w.apply_drops.iter().map(|n| doc(n)).collect();
                ok(
                    json!({"items": items.iter().map(|i| if dropped.contains(i) {
                        json!({"item_id": i, "state": "skipped"})
                    } else if failed.contains(i) && eligible {
                        json!({"item_id": i, "state": "failed", "error_code": "ANKI_READ_TIMEOUT", "retry": "transient", "retry_eligible": true})
                    } else if failed.contains(i) {
                        json!({"item_id": i, "state": "failed_before_write", "error_code": "ANKI_READ_TIMEOUT"})
                    } else {
                        json!({"item_id": i, "state": "committed"})
                    }).collect::<Vec<_>>()}),
                )
            }
            ["notes", "delete-merged", note, ..] => {
                w.deleted.insert((*note).to_owned());
                ok(json!({"state": "deleted"}))
            }
            other => panic!("unexpected command {other:?}"),
        }
    }
}

impl Runner for FakeCli {
    fn run(&self, source: &SourceSpec, args: &[String]) -> Output {
        assert_eq!(source.purpose, "japanese_vocab");
        // Preparation takes a while, outside the world lock (as a child
        // process would), so parallel prep workers overlap.
        if args.first().is_some_and(|a| a == "jobs") && args.get(1).is_some_and(|a| a == "run") {
            let delay = self.world.lock().unwrap().prepare_delay_ms;
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        let out = self.answer(args);
        self.world
            .lock()
            .unwrap()
            .threads
            .insert(format!("{:?}", std::thread::current().id()));
        let left = self.kill_after.load(Ordering::SeqCst);
        if left > 0 {
            self.kill_after.store(left - 1, Ordering::SeqCst);
        }
        if left == 1 {
            panic!("tick killed after `{}`", args.join(" "));
        }
        out
    }
}

struct FakeAnki<'a>(&'a FakeCli);
impl Collection for FakeAnki<'_> {
    fn note_evidence(&self, note: &str) -> Result<Option<Value>, String> {
        let w = self.0.world.lock().unwrap();
        if w.deleted.contains(note) {
            return Ok(None);
        }
        let model = if w.applied.contains_key(note) {
            "Linguist Vocabulary v3"
        } else {
            "2. Picture Words"
        };
        Ok(Some(
            json!({"note_id": note, "model": {"name": model}, "media": [],
            "cards": [{"id": format!("{note}1"), "ordinal": 0, "repetitions": 8, "reviews": [{"id": 1}, {"id": 2}]}]}),
        ))
    }
}

fn spec(pilot: bool) -> Spec {
    Spec {
        schema_version: 1,
        name: "test".into(),
        sources: vec![source("ja")],
        order: vec!["ja:plain".into(), "ja:duplicate".into()],
        batch_size: 2,
        batch_sizes: BTreeMap::new(),
        pilot: pilot.then(|| campaign::Pilot {
            cohort: "ja:plain".into(),
            size: 1,
        }),
        merge_extra: vec![],
        limits: Limits {
            max_step_failures: 50,
            ..Limits::default()
        },
        policy: None,
    }
}

fn create(root: &std::path::Path, spec: Spec, notes: Vec<NoteInfo>) -> Uuid {
    spec.validate().unwrap();
    let (batches, selection) =
        select::build(&spec, &BTreeMap::from([("ja".to_owned(), notes)])).unwrap();
    let definition = Definition {
        schema_version: 1,
        spec,
        created_ms: 1,
        global_args: vec![],
        policy_path: "/policy.json".into(),
        selection,
    };
    let id = Uuid::new_v4();
    let new: Vec<_> = batches
        .into_iter()
        .enumerate()
        .map(|(i, (cohort, data))| linguist_store::campaign::NewBatch {
            batch: i as u32 + 1,
            cohort,
            phase: "selected".into(),
            data: data.to_value(),
        })
        .collect();
    linguist_store::Store::open(root)
        .unwrap()
        .create_campaign(id, &serde_json::to_value(&definition).unwrap(), &new, 1)
        .unwrap();
    id
}

fn context<'a>(
    root: &'a std::path::Path,
    id: Uuid,
    cli: &'a FakeCli,
    anki: &'a FakeAnki<'a>,
    clock: &'a (dyn Fn() -> u64 + Sync),
) -> Context<'a> {
    let store = linguist_store::Store::read_only(root).unwrap();
    Context {
        root,
        id,
        definition: linguist_application::campaign::Definition::effective(&store, id).unwrap(),
        runner: cli,
        collection: anki,
        clock,
        poll: std::time::Duration::from_millis(5),
    }
}

fn phases(root: &std::path::Path, id: Uuid) -> Vec<String> {
    linguist_store::Store::read_only(root)
        .unwrap()
        .campaign_batches(id)
        .unwrap()
        .into_iter()
        .map(|b| b.phase)
        .collect()
}

/// Drive the campaign to the end: ticks, then the agent's approvals.
fn drive(root: &std::path::Path, id: Uuid, cli: &FakeCli, kill_every: Option<u64>) -> usize {
    let anki = FakeAnki(cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let mut kills = 0;
    if let Some(k) = kill_every {
        cli.kill_after.store(k, Ordering::SeqCst);
    }
    for _ in 0..400 {
        let ctx = context(root, id, cli, &anki, &clock);
        // A panic in a lane is a killed tick; the lease dies with it.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctx.tick(600))) {
            Err(_) | Ok(Err(_)) => {
                // A lane panic is caught by the tick, which releases its
                // lease as a dead process's lease would be reclaimed.
                kills += 1;
                continue;
            }
            Ok(Ok(_)) => {}
        }
        let batches = linguist_store::Store::read_only(root)
            .unwrap()
            .campaign_batches(id)
            .unwrap();
        // The agent confirms each merge (same word).
        for b in batches.iter().filter(|b| b.phase == "needs_agent") {
            let data = BatchData::from_value(&b.data).unwrap();
            if !data.merge.is_empty() && !data.settled.contains(&data.notes[0]) {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    ctx.item(b.batch, &data.notes[0], ItemAction::Settled)
                })) {
                    Ok(result) => {
                        result.unwrap();
                    }
                    Err(_) => kills += 1,
                }
            }
        }
        for b in batches.iter().filter(|b| b.phase == "ready") {
            // The agent's approval can be killed midway too; it is repeated.
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ctx.approve(b.batch, "claude-agent")
            })) {
                // An approval killed after its bind finds the bound revision
                // unseen: the batch is reviewed again, then approved.
                Ok(Err(e)) if e.starts_with("CAMPAIGN_BATCH_CHANGED") => {}
                Ok(result) => {
                    result.unwrap();
                }
                Err(_) => kills += 1,
            }
        }
        let record = linguist_store::Store::read_only(root)
            .unwrap()
            .campaign(id)
            .unwrap();
        if record.status == "paused" {
            let mut store = linguist_store::Store::open_existing(root).unwrap();
            store
                .set_campaign_status(
                    id,
                    record.version,
                    "running",
                    None,
                    None,
                    "resumed",
                    &json!({}),
                    0,
                )
                .unwrap();
        }
        if phases(root, id).iter().all(|p| p == "done") {
            return kills;
        }
    }
    panic!("campaign did not finish: {:?}", phases(root, id));
}

#[test]
fn a_drafting_tick_and_a_write_tick_each_run_only_their_own_lanes() {
    use linguist_application::campaign::engine::Lanes;
    let root = std::env::temp_dir().join(format!("lab-campaign-lanes-{}", Uuid::new_v4()));
    let mut spec = spec(true);
    spec.limits.retain_done_checkpoints = 1;
    let id = create(&root, spec, world_notes());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let is_write = |c: &String| {
        c.starts_with("jobs create --mode apply")
            || (c.starts_with("jobs run") && c.contains("--apply"))
            || (c.starts_with("jobs resume") && c.contains("--apply"))
    };
    let mut finished = false;
    for _ in 0..400 {
        let ctx = context(&root, id, &cli, &anki, &clock);
        let before = cli.world.lock().unwrap().calls.len();
        ctx.tick_lanes(600, Lanes::Draft).unwrap();
        let drafted: Vec<String> = cli.world.lock().unwrap().calls[before..].to_vec();
        assert!(
            !drafted.iter().any(is_write),
            "a drafting tick wrote: {drafted:?}"
        );
        let before = cli.world.lock().unwrap().calls.len();
        ctx.tick_lanes(600, Lanes::Write).unwrap();
        let written: Vec<String> = cli.world.lock().unwrap().calls[before..].to_vec();
        assert!(
            !written
                .iter()
                .any(|c| c.starts_with("jobs create --mode prepare")
                    || c.starts_with("plans generate")),
            "a write tick drafted: {written:?}"
        );
        let batches = linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batches(id)
            .unwrap();
        for b in batches.iter().filter(|b| b.phase == "needs_agent") {
            let data = BatchData::from_value(&b.data).unwrap();
            if !data.merge.is_empty() && !data.settled.contains(&data.notes[0]) {
                ctx.item(b.batch, &data.notes[0], ItemAction::Settled)
                    .unwrap();
            }
        }
        for b in batches.iter().filter(|b| b.phase == "ready") {
            ctx.approve(b.batch, "claude-agent").unwrap();
        }
        let record = linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign(id)
            .unwrap();
        if record.status == "paused" {
            let mut store = linguist_store::Store::open_existing(&root).unwrap();
            store
                .set_campaign_status(
                    id,
                    record.version,
                    "running",
                    None,
                    None,
                    "resumed",
                    &json!({}),
                    0,
                )
                .unwrap();
        }
        if phases(&root, id).iter().all(|p| p == "done") {
            finished = true;
            break;
        }
    }
    assert!(finished, "{:?}", phases(&root, id));
    let w = cli.world.lock().unwrap();
    assert!(w.applied.values().all(|n| *n == 1), "{:?}", w.applied);
    assert_eq!(w.deleted, BTreeSet::from(["105".to_owned()]));
    drop(w);
    // A tick of every lane refuses to start beside a write tick (its lease).
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let held = store
        .acquire_lease(&linguist_store::lease::Resource::CampaignWrite(id), 120)
        .unwrap();
    let ctx = context(&root, id, &cli, &anki, &clock);
    let refused = ctx.tick(600).unwrap_err();
    assert!(refused.contains("LEASE"), "{refused}");
    // The drafting lease was given back: a drafting tick still starts.
    ctx.tick_lanes(600, Lanes::Draft).unwrap();
    assert!(ctx.tick_lanes(600, Lanes::Write).is_err());
    store.release_lease(&held).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

fn world_notes() -> Vec<NoteInfo> {
    vec![
        note("101", "冷房", "れいぼう", 5),
        note("102", "神秘", "しんぴ", 5),
        note("103", "因子", "いんし", 5),
        note("104", "本", "ほん", 9),
        note("105", "本", "ほん", 2),
    ]
}

#[test]
fn a_campaign_runs_every_batch_to_done_and_merges_duplicates() {
    let root = std::env::temp_dir().join(format!("lab-campaign-engine-{}", Uuid::new_v4()));
    let mut spec = spec(true);
    spec.limits.retain_done_checkpoints = 1;
    let id = create(&root, spec, world_notes());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    drive(&root, id, &cli, None);
    let w = cli.world.lock().unwrap();
    // Every note applied exactly once; the duplicate deleted after its survivor.
    assert_eq!(
        w.applied.keys().cloned().collect::<Vec<_>>(),
        ["101", "102", "103", "104"]
    );
    assert!(w.applied.values().all(|n| *n == 1), "{:?}", w.applied);
    assert_eq!(w.deleted, BTreeSet::from(["105".to_owned()]));
    let survivor_applied = w
        .calls
        .iter()
        .position(|c| {
            c.starts_with("jobs run")
                && c.contains("--apply")
                && w.apply_jobs
                    .iter()
                    .any(|(j, (p, _, _))| c.contains(j) && w.plans[p].notes == ["104"])
        })
        .unwrap();
    let delete = w
        .calls
        .iter()
        .position(|c| c.starts_with("notes delete-merged 105"))
        .unwrap();
    assert!(survivor_applied < delete);
    // Retention keeps the newest done batch's checkpoint and prunes the rest.
    let checkpoints = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_checkpoints(id)
        .unwrap();
    assert_eq!(
        checkpoints.len(),
        3,
        "one per apply job (pilot, plain, merge)"
    );
    assert_eq!(
        checkpoints.iter().filter(|c| c.pruned_ms.is_none()).count(),
        1,
        "{checkpoints:?}"
    );
    // Each apply job's checkpoint also declares the notes of every batch
    // still behind it, so jobs inside the reuse window find it.
    let creates: Vec<&String> = w
        .calls
        .iter()
        .filter(|c| c.starts_with("jobs create --mode apply"))
        .collect();
    // Every job with batches still behind it; the last one has none.
    let (last, earlier) = creates.split_last().unwrap();
    assert!(!earlier.is_empty());
    assert!(
        earlier.iter().all(|c| c.contains("--cover-notes-file")),
        "{creates:?}"
    );
    assert!(!last.contains("--cover-notes-file"), "{last}");
    let cover = std::fs::read_to_string(root.join(format!("campaign-{id}-cover-notes.txt")))
        .expect("the cover notes file was written");
    assert!(cover.lines().all(|l| l.parse::<i64>().is_ok()), "{cover}");
    // The pilot paused the campaign for the user once.
    let events = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_events(id, 0, 1000)
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.body["code"] == "CAMPAIGN_PILOT_REVIEW")
            .count(),
        1
    );
}

#[test]
fn a_tick_killed_after_any_command_loses_no_work_and_repeats_no_write() {
    // How many commands a clean run sends.
    let total = {
        let root = std::env::temp_dir().join(format!("lab-campaign-count-{}", Uuid::new_v4()));
        let id = create(&root, spec(false), world_notes());
        let cli = FakeCli {
            world: Mutex::default(),
            kill_after: AtomicU64::new(0),
            clock: AtomicU64::new(1000),
        };
        drive(&root, id, &cli, None);
        cli.world.into_inner().unwrap().calls.len() as u64
    };
    assert!(total > 20, "{total}");
    // Kill the tick once, right after the k-th command, for every k.
    for every in 1..=total {
        let root = std::env::temp_dir().join(format!("lab-campaign-kill-{}", Uuid::new_v4()));
        let id = create(&root, spec(false), world_notes());
        let cli = FakeCli {
            world: Mutex::default(),
            kill_after: AtomicU64::new(0),
            clock: AtomicU64::new(1000),
        };
        let kills = drive(&root, id, &cli, Some(every));
        let w = cli.world.lock().unwrap();
        // Idle lanes look again while another lane works, so a run may send
        // a few commands fewer than the counting run and never reach `every`.
        assert!(
            kills == 1 || (kills == 0 && (w.calls.len() as u64) < every),
            "kill after command {every}: {kills} kills, {} commands",
            w.calls.len()
        );
        assert_eq!(w.applied.len(), 4, "kill every {every}");
        // A note may be applied by a job only once, even when a killed tick
        // left an orphan job behind (it is never run).
        assert!(
            w.applied.values().all(|n| *n == 1),
            "kill every {every}: {:?}",
            w.applied
        );
        assert_eq!(w.deleted, BTreeSet::from(["105".to_owned()]));
        let store = linguist_store::Store::read_only(&root).unwrap();
        // Every checkpoint any job made is the campaign's (so retention sees it).
        let recorded: BTreeSet<String> = store
            .campaign_checkpoints(id)
            .unwrap()
            .into_iter()
            .map(|c| c.checkpoint)
            .collect();
        for (checkpoint, _) in &w.checkpoints {
            assert!(
                recorded.contains(checkpoint),
                "kill every {every}: {checkpoint} not recorded"
            );
        }
    }
}

#[test]
fn the_agent_settles_or_defers_what_the_policy_left_and_too_many_agent_decisions_pause() {
    let root = std::env::temp_dir().join(format!("lab-campaign-agent-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().hard.insert("102".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["needs_agent"]);
    let status =
        campaign::engine::status(&linguist_store::Store::read_only(&root).unwrap(), id, 0).unwrap();
    assert_eq!(status["agent_needed"], true);
    assert!(
        status["agent"][0]["needs"]["102"][0]
            .as_str()
            .unwrap()
            .starts_with("DICTIONARY_SENSE_REVIEW:102")
    );
    // An unchanged plan is not rechecked.
    let calls = cli.world.lock().unwrap().calls.len();
    ctx.tick(600).unwrap();
    assert_eq!(
        cli.world.lock().unwrap().calls.len(),
        calls + 1,
        "one plans show, nothing else"
    );
    // The agent decides the sense, and an image role of the other note:
    // the whole batch is now agent-decided (one decision alone passes).
    {
        let mut w = cli.world.lock().unwrap();
        w.hard.clear();
        w.agent_decided.insert("101".into());
        w.agent_decided.insert("102".into());
        let plan = w.plans.values_mut().next().unwrap();
        plan.decided.insert("102".into());
        plan.revision += 1;
    }
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    let refused = ctx.approve(1, "claude-agent").unwrap_err();
    assert!(
        refused.starts_with("CAMPAIGN_PAUSED_AGENT_SHARE"),
        "{refused}"
    );
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign(id)
        .unwrap();
    assert_eq!(record.code.as_deref(), Some("CAMPAIGN_PAUSED_AGENT_SHARE"));
    // Deferring the agent-decided note brings the share back under the limit.
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    store
        .set_campaign_status(
            id,
            record.version,
            "running",
            None,
            None,
            "resumed",
            &json!({}),
            0,
        )
        .unwrap();
    drop(store);
    ctx.item(
        1,
        "102",
        ItemAction::Defer("homograph, decide later".into()),
    )
    .unwrap();
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    let approved = ctx.approve(1, "claude-agent").unwrap();
    assert_eq!(approved["approval"]["notes"], json!(["101"]));
    let batch = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    assert_eq!(batch.deferred["102"], "AGENT: homograph, decide later");
}

#[test]
fn verification_pauses_on_a_lost_review_and_accepts_new_ones() {
    use campaign::verify::{CardFacts, NoteFacts, compare};
    let before = NoteFacts {
        note_id: "1".into(),
        model: "2. Picture Words".into(),
        cards: vec![CardFacts {
            id: "11".into(),
            ordinal: 0,
            repetitions: 3,
            reviews: vec!["a".into(), "b".into()],
        }],
        missing_media: vec![],
    };
    let targets = vec!["Linguist Vocabulary v3".to_owned()];
    let mut after = before.clone();
    after.model = targets[0].clone();
    after.cards[0].repetitions = 4;
    after.cards[0].reviews.push("c".into());
    assert!(
        compare(&before, Some(&after), &targets).is_empty(),
        "a review done meanwhile is fine"
    );
    after.cards[0].reviews.remove(0);
    assert_eq!(
        compare(&before, Some(&after), &targets),
        ["1: card 11 lost 1 review rows"]
    );
    after.missing_media.push("x.png".into());
    after.cards.clear();
    assert_eq!(compare(&before, Some(&after), &targets).len(), 2);
    assert_eq!(compare(&before, None, &targets), ["1: note is gone"]);
}

#[test]
fn a_grammar_source_note_converted_to_a_drill_verifies() {
    // WP-24 3745: keigo drill pages come from the grammar source and are
    // applied as Linguist Drill v1; verification paused on the model.
    use campaign::verify::{NoteFacts, compare};
    let before = NoteFacts {
        note_id: "1".into(),
        model: "Linguist Grammar v4".into(),
        cards: vec![],
        missing_media: vec![],
    };
    let targets = vec!["Linguist Grammar v4".to_owned()];
    let mut after = before.clone();
    after.model = "Linguist Drill v1".into();
    assert!(compare(&before, Some(&after), &targets).is_empty());
    let vocab = vec!["Linguist Vocabulary v3".to_owned()];
    assert_eq!(compare(&before, Some(&after), &vocab).len(), 1);
}

#[test]
fn a_batch_is_ready_only_when_the_final_plan_has_no_open_issue() {
    let root = std::env::temp_dir().join(format!("lab-campaign-ready-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // Generation drafts both notes after the first policy pass, reopening them.
    cli.world.lock().unwrap().drafts = 2;
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    let w = cli.world.lock().unwrap();
    let plan = w.plans.values().next().unwrap();
    assert_eq!(
        plan.decided.len(),
        2,
        "the drafted notes were decided again"
    );
    let last = w
        .calls
        .iter()
        .rposition(|c| c.starts_with("plans resolve-batch"))
        .unwrap();
    // The generate that drafted is the first one; a policy pass follows it.
    let generate = w
        .calls
        .iter()
        .position(|c| c.starts_with("plans generate"))
        .unwrap();
    assert!(last > generate, "a policy pass follows the drafts");
}

#[test]
fn a_batch_whose_drafts_failed_is_never_ready() {
    let root = std::env::temp_dir().join(format!("lab-campaign-draftfail-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // A usage limit waits without counting failures; then drafting works.
    cli.world.lock().unwrap().draft_fail = Some((
        3,
        "AGENT_FAILED: exit Some(1): ERROR: You've hit your usage limit.".into(),
    ));
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    let report = ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["reviewing"], "waits while drafts fail");
    // The tick says why the batch waits.
    assert!(
        report
            .waiting
            .values()
            .any(|w| w.contains("GENERATION_UNAVAILABLE")),
        "{:?}",
        report.waiting
    );
    for _ in 0..4 {
        ctx.tick(600).unwrap();
    }
    assert_eq!(phases(&root, id), ["ready"]);
    let generates = cli
        .world
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| c.starts_with("plans generate"))
        .count();
    assert!(generates >= 4, "ready only after a generate without errors");
    let store = linguist_store::Store::read_only(&root).unwrap();
    let batch = &store.campaign_batches(id).unwrap()[0];
    assert_eq!(
        batch.data["step_failures"], 0,
        "a usage limit is not a failure"
    );
    drop(store);

    // A draft the checks refuse is drafted again, then left to the agent.
    let root = std::env::temp_dir().join(format!("lab-campaign-draftfail2-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // Codex at its usage limit, the local fallback's draft refused: that
    // counts as a failed draft, not a wait for the quota.
    cli.world.lock().unwrap().draft_fail = Some((
        99,
        "AGENT_QUOTA_COOLDOWN: codex reported its usage limit; skipped until 9 (x); fallback ollama: GENERATION_INCOMPLETE_EXAMPLE".into(),
    ));
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    assert_eq!(phases(&root, id), ["needs_agent"]);
    let generates = cli
        .world
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| c.starts_with("plans generate"))
        .count();
    assert_eq!(generates, 3, "three drafts per note, then the agent");
    let status =
        campaign::engine::status(&linguist_store::Store::read_only(&root).unwrap(), id, 0).unwrap();
    assert_eq!(status["status"], "running", "a refused draft never pauses");
    let needs = &status["agent"][0]["needs"];
    for note in ["101", "102"] {
        assert!(
            needs[note][0]
                .as_str()
                .unwrap()
                .starts_with("GENERATION_FAILED: 3 drafts failed (AGENT_QUOTA_COOLDOWN")
        );
    }
    // The cause passed (a provider that timed out answers again): settling
    // the notes drafts them again instead of losing them to a defer.
    cli.world.lock().unwrap().draft_fail = None;
    for note in ["101", "102"] {
        ctx.item(1, note, ItemAction::Settled).unwrap();
    }
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    assert_eq!(phases(&root, id), ["ready"]);
}

#[test]
fn a_note_that_ran_out_of_drafts_without_an_example_is_deferred() {
    // WP-24 2578 兆: every draft came back with placeholder examples; the
    // note ran out of drafts and reached ready with none.
    let root = std::env::temp_dir().join(format!("lab-campaign-bare-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().spent.insert("101".into());
    cli.world.lock().unwrap().bare.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    assert_eq!(phases(&root, id), ["ready"]);
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, 1)
        .unwrap();
    let data = BatchData::from_value(&record.data).unwrap();
    assert!(data.deferred.contains_key("101"), "{:?}", data.deferred);
    assert!(
        !data.settled.iter().any(|n| n == "101"),
        "{:?}",
        data.settled
    );
}

#[test]
fn a_note_whose_word_became_several_is_split_not_deferred() {
    // WP-24 4014, 4017: 意志．意思 rewritten to 意志/意思 after selection was
    // drafted whole, every example dropped, and the note deferred again.
    let root = std::env::temp_dir().join(format!("lab-campaign-resplit-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().bare.insert("101".into());
    cli.world
        .lock()
        .unwrap()
        .words
        .insert("101".into(), "意志/意思".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, 1)
        .unwrap();
    let data = BatchData::from_value(&record.data).unwrap();
    assert!(!data.deferred.contains_key("101"), "{:?}", data.deferred);
    assert!(data.split_candidates.contains(&"101".to_owned()));
    assert!(
        data.needs["101"]
            .iter()
            .any(|n| n.starts_with("SPLIT_CANDIDATE")),
        "{:?}",
        data.needs
    );
}

#[test]
fn a_note_drafted_without_an_example_is_deferred_and_not_requeued() {
    // WP-24 2953 兆: every draft "passed" with empty or placeholder
    // examples (nothing failed, so the note never ran out of drafts) and the
    // note reached ready with none. The requeued copy came back the same, so
    // the deferral is not one the driver requeues.
    let root = std::env::temp_dir().join(format!("lab-campaign-bare2-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().bare.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    assert_eq!(phases(&root, id), ["ready"]);
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, 1)
        .unwrap();
    let data = BatchData::from_value(&record.data).unwrap();
    let reason = data.deferred.get("101").expect("bare note deferred");
    // `campaign-session.sh` requeues with `--except "hand look"`.
    assert!(reason.contains("hand look"), "{reason}");
    assert!(!data.deferred.contains_key("102"), "{:?}", data.deferred);
}

#[test]
fn with_drafting_off_a_note_without_examples_is_not_deferred() {
    // 0.4.0 release check: the desktop campaign scenario runs with
    // `llm.enabled=false`; every note has no examples because nothing is
    // drafted, and each was deferred as if its drafts had come back bare.
    let root = std::env::temp_dir().join(format!("lab-campaign-bare4-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.bare.insert("101".into());
        w.drafting_off = true;
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, 1)
        .unwrap();
    let data = BatchData::from_value(&record.data).unwrap();
    assert!(data.deferred.is_empty(), "{:?}", data.deferred);
}

#[test]
fn a_note_waiting_for_the_agent_is_not_deferred_for_its_missing_examples() {
    // WP-24 3048-3050, 3210: notes waiting for a split (反面/半面, 祖父, 母)
    // or a sense decision (細々) had no examples yet, because nothing had been
    // drafted, and were deferred for a hand look, out of the requeue.
    let root = std::env::temp_dir().join(format!("lab-campaign-bare3-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().bare.insert("101".into());
    cli.world.lock().unwrap().hard.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, 1)
        .unwrap();
    let data = BatchData::from_value(&record.data).unwrap();
    assert!(!data.deferred.contains_key("101"), "{:?}", data.deferred);
    assert!(data.needs.contains_key("101"), "{:?}", data.needs);
}

#[test]
fn a_note_whose_every_draft_was_rejected_is_left_to_the_agent() {
    // 378: the review rejected every example of 前もって three times, and
    // generation then skipped it; the note reached ready with no examples.
    let root = std::env::temp_dir().join(format!("lab-campaign-spent-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().spent.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    // A note that ran out of drafts is kept as it is, without an agent turn.
    assert_eq!(phases(&root, id), ["ready"]);
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, 1)
        .unwrap();
    let data = BatchData::from_value(&record.data).unwrap();
    assert!(
        data.settled.iter().any(|n| n == "101"),
        "{:?}",
        data.settled
    );
    assert!(data.needs.is_empty(), "{:?}", data.needs);
    // Drafting runs again (the review rules changed) and the note runs out
    // again: it is deferred for a hand look.
    {
        let mut store = linguist_store::Store::open_existing(&root).unwrap();
        let record = store.campaign_batch(id, 1).unwrap();
        let mut data = BatchData::from_value(&record.data).unwrap();
        data.checked_rules = Some("older rules".into());
        store
            .update_campaign_batch(
                id,
                1,
                record.version,
                "reviewing",
                &data.to_value(),
                "batch",
                &json!("test"),
                5,
            )
            .unwrap();
    }
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    let data = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    assert!(
        data.deferred
            .get("101")
            .is_some_and(|r| r.contains("hand look")),
        "phase {:?} settled {:?} deferred {:?}",
        phases(&root, id),
        data.settled,
        data.deferred
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_uncertified_local_engine_pauses_the_campaign() {
    let root = std::env::temp_dir().join(format!("lab-campaign-engine-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().draft_fail = Some((
        99,
        "AGENT_QUOTA_COOLDOWN: codex reported its usage limit; skipped until 9 (x); fallback ollama: GENERATION_ENGINE_UNVERIFIED: no passed certification covers the local engine as it is now".into(),
    ));
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    let report = ctx.tick(600).unwrap();
    assert_eq!(report.stopped, "GENERATION_ENGINE_UNVERIFIED");
    let status =
        campaign::engine::status(&linguist_store::Store::read_only(&root).unwrap(), id, 0).unwrap();
    assert_eq!(status["status"], "paused");
    assert_eq!(status["code"], "GENERATION_ENGINE_UNVERIFIED");
    let generates = cli
        .world
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| c.starts_with("plans generate") && c.contains("--certified-engine-only"))
        .count();
    assert_eq!(generates, 1, "one refused generate, then the pause");
}

/// WP-24: Anki closing and reopening its collection leaves the companion
/// without a session for a while; the review waits, it never fails.
#[test]
fn a_review_without_the_companion_session_waits_and_never_pauses() {
    let root = std::env::temp_dir().join(format!("lab-campaign-engine-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().no_session = 40;
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    for _ in 0..4 {
        let ctx = context(&root, id, &cli, &anki, &clock);
        ctx.tick(600).unwrap();
    }
    let store = linguist_store::Store::read_only(&root).unwrap();
    assert_eq!(store.campaign(id).unwrap().status, "running");
    for b in store.campaign_batches(id).unwrap() {
        assert_eq!(BatchData::from_value(&b.data).unwrap().step_failures, 0);
    }
    cli.world.lock().unwrap().no_session = 0;
    assert_eq!(drive(&root, id, &cli, None), 0);
}

/// 0.4.0 release check: Anki crashed during an apply, and a review running
/// meanwhile read the native history while Anki was down; three such reviews
/// paused the campaign.
#[test]
fn a_review_while_anki_is_down_waits_and_never_pauses() {
    let root = std::env::temp_dir().join(format!("lab-campaign-down-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.no_session = 40;
        w.anki_down = true;
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    for _ in 0..4 {
        let ctx = context(&root, id, &cli, &anki, &clock);
        ctx.tick(600).unwrap();
    }
    let store = linguist_store::Store::read_only(&root).unwrap();
    assert_eq!(store.campaign(id).unwrap().status, "running");
    for b in store.campaign_batches(id).unwrap() {
        assert_eq!(BatchData::from_value(&b.data).unwrap().step_failures, 0);
    }
    cli.world.lock().unwrap().no_session = 0;
    assert_eq!(drive(&root, id, &cli, None), 0);
}

#[test]
fn an_apply_halted_by_a_lost_collection_session_waits_and_never_pauses() {
    let root = std::env::temp_dir().join(format!("lab-campaign-halt-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().apply_halts = 2;
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..40 {
        ctx.tick(600).unwrap();
        let store = linguist_store::Store::read_only(&root).unwrap();
        assert_eq!(store.campaign(id).unwrap().status, "running");
        for b in store.campaign_batches(id).unwrap() {
            if b.phase == "ready" {
                ctx.approve(b.batch, "claude-agent").unwrap();
            }
        }
        if phases(&root, id).iter().all(|p| p == "done") {
            break;
        }
    }
    assert!(phases(&root, id).iter().all(|p| p == "done"));
    assert_eq!(cli.world.lock().unwrap().apply_halts, 0);
}

#[test]
fn an_apply_item_anki_did_not_answer_for_is_applied_again_once() {
    let run = |timeouts: u32, eligible: bool| {
        let root = std::env::temp_dir().join(format!("lab-campaign-timeout-{}", Uuid::new_v4()));
        let id = create(&root, spec(false), world_notes()[..2].to_vec());
        let cli = FakeCli {
            world: Mutex::default(),
            kill_after: AtomicU64::new(0),
            clock: AtomicU64::new(1000),
        };
        // 440, 442: one note's item failed before writing, ANKI_READ_TIMEOUT.
        cli.world
            .lock()
            .unwrap()
            .apply_timeouts
            .insert("101".into(), timeouts);
        cli.world.lock().unwrap().apply_timeouts_eligible = eligible;
        let anki = FakeAnki(&cli);
        let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
        let ctx = context(&root, id, &cli, &anki, &clock);
        for _ in 0..40 {
            ctx.tick(600).unwrap();
            let store = linguist_store::Store::read_only(&root).unwrap();
            for b in store.campaign_batches(id).unwrap() {
                if b.phase == "ready" {
                    ctx.approve(b.batch, "claude-agent").unwrap();
                }
            }
            if phases(&root, id).iter().all(|p| p == "done") {
                break;
            }
        }
        assert!(phases(&root, id).iter().all(|p| p == "done"));
        let store = linguist_store::Store::read_only(&root).unwrap();
        let deferred = store
            .campaign_batches(id)
            .unwrap()
            .iter()
            .any(|b| b.data["deferred"].get("101").is_some());
        let applied = cli.world.lock().unwrap().applied.get("101").copied();
        (applied, deferred)
    };
    for eligible in [false, true] {
        assert_eq!(
            run(1, eligible),
            (Some(1), false),
            "one timeout: applied by the follow-up job (eligible {eligible})"
        );
        assert_eq!(
            run(2, eligible),
            (None, true),
            "a second timeout defers the note (eligible {eligible})"
        );
    }
}

#[test]
fn an_apply_job_whose_checkpoint_file_is_gone_continues_in_a_follow_up_job() {
    // Job 7bba1fb7 halted on the missing file; its resume then ended with
    // the collection session, and the follow-up must still carry the item
    // that failed before writing.
    // WP-24 1692: a checkpoint past its reuse age is refused the same way.
    for stop in [
        "CHECKPOINT_ARTIFACT_MISSING",
        "JOB_CHECKPOINT_SESSION_ENDED",
        "CHECKPOINT_REUSE_REJECTED",
    ] {
        checkpoint_gone_case(stop);
    }
}

fn checkpoint_gone_case(stop: &'static str) {
    let root = std::env::temp_dir().join(format!("lab-campaign-gone-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // Job 7bba1fb7: retention had pruned the shared checkpoint it named.
    cli.world.lock().unwrap().checkpoint_gone = 1;
    cli.world.lock().unwrap().checkpoint_gone_stop = Some(stop);
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..40 {
        ctx.tick(600).unwrap();
        let store = linguist_store::Store::read_only(&root).unwrap();
        assert_eq!(
            store.campaign(id).unwrap().status,
            "running",
            "never paused"
        );
        for b in store.campaign_batches(id).unwrap() {
            if b.phase == "ready" {
                ctx.approve(b.batch, "claude-agent").unwrap();
            }
        }
        if phases(&root, id).iter().all(|p| p == "done") {
            break;
        }
    }
    assert!(phases(&root, id).iter().all(|p| p == "done"));
    let w = cli.world.lock().unwrap();
    assert_eq!(w.checkpoint_gone, 0);
    assert!(
        w.applied.values().all(|n| *n == 1),
        "{stop}: {:?}",
        w.applied
    );
    assert_eq!(w.applied.len(), 2, "{stop}: {:?}", w.applied);
}

#[test]
fn a_note_no_apply_job_wrote_is_deferred_at_verification_not_paused() {
    // Batch 1365: a follow-up job left out a failed item, its note kept the
    // old model, and verification paused the campaign.
    let root = std::env::temp_dir().join(format!("lab-campaign-unwritten-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().apply_drops.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..40 {
        ctx.tick(600).unwrap();
        let store = linguist_store::Store::read_only(&root).unwrap();
        assert_eq!(
            store.campaign(id).unwrap().status,
            "running",
            "never paused"
        );
        for b in store.campaign_batches(id).unwrap() {
            if b.phase == "ready" {
                ctx.approve(b.batch, "claude-agent").unwrap();
            }
        }
        if phases(&root, id).iter().all(|p| p == "done") {
            break;
        }
    }
    assert!(phases(&root, id).iter().all(|p| p == "done"));
    let store = linguist_store::Store::read_only(&root).unwrap();
    let reason = store
        .campaign_batches(id)
        .unwrap()
        .iter()
        .find_map(|b| b.data["deferred"].get("101").cloned());
    assert_eq!(reason, Some(json!("APPLY_NOT_RUN: no apply job wrote it")));
}

#[test]
fn an_unresolved_reconcile_is_tried_again_before_it_pauses() {
    let run = |unresolved: u32| {
        let root = std::env::temp_dir().join(format!("lab-campaign-reconcile-{}", Uuid::new_v4()));
        let mut spec = spec(false);
        spec.limits.max_step_failures = 3;
        let id = create(&root, spec, world_notes()[..2].to_vec());
        let cli = FakeCli {
            world: Mutex::default(),
            kill_after: AtomicU64::new(0),
            clock: AtomicU64::new(1000),
        };
        cli.world.lock().unwrap().recovery = Some(unresolved);
        let anki = FakeAnki(&cli);
        let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
        let ctx = context(&root, id, &cli, &anki, &clock);
        ctx.tick(600).unwrap();
        ctx.approve(1, "claude-agent").unwrap();
        for _ in 0..8 {
            ctx.tick(600).unwrap();
        }
        let status =
            campaign::engine::status(&linguist_store::Store::read_only(&root).unwrap(), id, 0)
                .unwrap();
        (phases(&root, id), status)
    };
    // Anki was briefly away: the next attempts resolve it, no pause.
    let (phases, status) = run(2);
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(phases, ["done"]);
    // Never resolved: the step-failure guardrail pauses, naming the outcome.
    let (_, status) = run(999);
    assert_eq!(status["status"], "paused", "{status}");
    assert!(
        status["detail"]
            .as_str()
            .unwrap()
            .contains("needs_recovery"),
        "{status}"
    );
}

/// WP-24 2059: an apply that meets another run's lease waits for it; the
/// contention counts as no step failure and pauses nothing.
#[test]
fn a_held_lease_waits_without_a_step_failure() {
    let root = std::env::temp_dir().join(format!("lab-campaign-lease-{}", Uuid::new_v4()));
    let mut spec = spec(false);
    spec.limits.max_step_failures = 3;
    let id = create(&root, spec, world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().lease_held = 5;
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    ctx.approve(1, "claude-agent").unwrap();
    for _ in 0..10 {
        ctx.tick(600).unwrap();
    }
    let status =
        campaign::engine::status(&linguist_store::Store::read_only(&root).unwrap(), id, 0).unwrap();
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(phases(&root, id), ["done"]);
}

#[test]
fn an_agent_edit_during_a_review_is_reviewed_again() {
    let root = std::env::temp_dir().join(format!("lab-campaign-midreview-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.hard.insert("101".into());
        w.agent_edits_mid_review = true;
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    // The needs were computed before the agent's decision: the batch is
    // reviewed again on the newer revision instead of waiting for nothing.
    assert_eq!(phases(&root, id), ["ready"]);
}

#[test]
fn a_batch_held_only_by_undrafted_items_is_drafted_again_every_half_hour() {
    let root = std::env::temp_dir().join(format!("lab-campaign-undrafted-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        // The review rounds run out before 101 is drafted (a grammar split
        // adding many units at once): only PLAN_NOT_READY holds the batch.
        let mut w = cli.world.lock().unwrap();
        w.undrafted.insert("101".into());
        w.undrafted_skips = u32::MAX;
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    let generates = || {
        let w = cli.world.lock().unwrap();
        w.calls
            .iter()
            .filter(|c| c.starts_with("plans generate"))
            .count()
    };
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["needs_agent"]);
    // Reviewed once more on the same revision (a second generate), then
    // the batch waits: no generate loop.
    assert_eq!(generates(), 2, "the batch is drafted again once");
    ctx.tick(600).unwrap();
    assert_eq!(generates(), 2, "not again within the interval");
    assert_eq!(phases(&root, id), ["needs_agent"]);
    // Half an hour later, on the same revision, it is drafted again and the
    // drafts land.
    cli.world.lock().unwrap().undrafted_skips = 0;
    cli.clock.fetch_add(31 * 60 * 1000, Ordering::SeqCst);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
}

#[test]
fn undrafted_batches_are_drafted_again_one_at_a_time_lowest_first() {
    let root = std::env::temp_dir().join(format!("lab-campaign-redraft1-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..3].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        // Two grammar batches with many undrafted split units each.
        let mut w = cli.world.lock().unwrap();
        w.undrafted.insert("101".into());
        w.undrafted.insert("103".into());
        w.undrafted_skips = u32::MAX;
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["needs_agent", "needs_agent"]);
    let store = linguist_store::Store::read_only(&root).unwrap();
    let plan = |batch| {
        BatchData::from_value(&store.campaign_batch(id, batch).unwrap().data)
            .unwrap()
            .plan
            .unwrap()
            .to_string()
    };
    let (first, second) = (plan(1), plan(2));
    let generates = |plan: &str| {
        let w = cli.world.lock().unwrap();
        w.calls
            .iter()
            .filter(|c| c.starts_with(&format!("plans generate {plan}")))
            .count()
    };
    let before = (generates(&first), generates(&second));
    // Half an hour later only the lowest batch is drafted again: the second
    // waits while the first still waits for its redraft.
    cli.clock.fetch_add(31 * 60 * 1000, Ordering::SeqCst);
    ctx.tick(600).unwrap();
    assert_eq!(generates(&first), before.0 + 1);
    assert_eq!(generates(&second), before.1);
    cli.clock.fetch_add(31 * 60 * 1000, Ordering::SeqCst);
    ctx.tick(600).unwrap();
    assert_eq!(generates(&first), before.0 + 2);
    assert_eq!(generates(&second), before.1);
}

#[test]
fn a_failed_generate_command_is_a_step_failure_not_nothing_new() {
    let root = std::env::temp_dir().join(format!("lab-campaign-generr-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.undrafted.insert("101".into());
        w.generate_error = Some("GENERATION_SETTINGS_INVALID: boom".into());
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    let data = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    // Before, the error read as "nothing new": the batch waited for an agent
    // who could not draft it.
    assert!(data.step_failures > 0);
    assert!(
        data.last_error
            .is_some_and(|e| e.contains("GENERATION_SETTINGS_INVALID")),
    );
    assert_eq!(data.redraft_after_ms, None);
}

#[test]
fn needs_already_met_are_reviewed_again_not_waited_for() {
    let root = std::env::temp_dir().join(format!("lab-campaign-met-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().hard.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["needs_agent"]);
    // The issue is settled without a newer revision being seen (a review
    // that raced the agent): the batch is reviewed again.
    {
        let mut w = cli.world.lock().unwrap();
        w.hard.clear();
        let plan = w.plans.values_mut().next().unwrap();
        plan.decided.insert("101".into());
    }
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
}

#[test]
fn a_batch_over_the_size_limit_is_split_until_it_fits() {
    let root = std::env::temp_dir().join(format!("lab-campaign-split-{}", Uuid::new_v4()));
    let mut spec = spec(false);
    spec.batch_size = 4;
    let notes: Vec<NoteInfo> = (0..4)
        .map(|i| note(&format!("20{i}"), &format!("語{i}"), &format!("ご{i}"), 1))
        .collect();
    let id = create(&root, spec, notes);
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().max_notes = Some(1);
    drive(&root, id, &cli, None);
    let store = linguist_store::Store::read_only(&root).unwrap();
    let batches = store.campaign_batches(id).unwrap();
    assert_eq!(batches.len(), 4, "4 notes, at most 1 per publishable plan");
    // Once a split showed the size that publishes, later batches of the
    // source are split before preparing: no further failed preparations.
    let failed = cli
        .world
        .lock()
        .unwrap()
        .prepare_jobs
        .values()
        .filter(|notes| notes.len() > 1)
        .count();
    assert!(failed <= 2, "{failed} oversized prepare jobs");
    assert!(batches.iter().all(|b| b.phase == "done"));
    let w = cli.world.lock().unwrap();
    assert_eq!(w.applied.len(), 4);
    assert!(w.applied.values().all(|n| *n == 1));
}

#[test]
fn a_batch_over_the_size_limit_after_a_failed_read_is_split_not_paused() {
    let root = std::env::temp_dir().join(format!("lab-campaign-split-read-{}", Uuid::new_v4()));
    let mut spec = spec(false);
    spec.batch_size = 4;
    let notes: Vec<NoteInfo> = (0..4)
        .map(|i| note(&format!("20{i}"), &format!("語{i}"), &format!("ご{i}"), 1))
        .collect();
    let id = create(&root, spec, notes);
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.max_notes = Some(2);
        // One note never reads, and the job has no retry left: the notes
        // read are published, which is over the size limit (WP-24 batch 128).
        w.read_fail.insert("200".into(), 99);
        w.retry_budget = Some(0);
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..4 {
        ctx.tick(600).unwrap();
    }
    let store = linguist_store::Store::read_only(&root).unwrap();
    assert_eq!(store.campaign(id).unwrap().status, "running");
    assert!(store.campaign_batches(id).unwrap().len() >= 2, "split");
}

#[test]
fn audio_lost_to_a_service_outage_is_enriched_again_then_left_to_the_agent() {
    let root = std::env::temp_dir().join(format!("lab-campaign-outage-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.outage.insert("101".into(), 1); // back after one more run
        w.outage.insert("102".into(), 9); // stays down
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    assert_eq!(phases(&root, id), ["needs_agent"]);
    let w = cli.world.lock().unwrap();
    assert_eq!(w.reenriched.iter().filter(|n| *n == "101").count(), 1);
    assert_eq!(
        w.reenriched.iter().filter(|n| *n == "102").count(),
        3,
        "three runs, then the agent"
    );
    drop(w);
    let status =
        campaign::engine::status(&linguist_store::Store::read_only(&root).unwrap(), id, 0).unwrap();
    assert!(
        status["agent"][0]["needs"]["102"][0]
            .as_str()
            .unwrap()
            .starts_with("AUDIO_SYNTHESIS_UNAVAILABLE")
    );
}

#[test]
fn a_dictionary_entry_lost_to_a_usage_limit_is_written_again() {
    let root = std::env::temp_dir().join(format!("lab-campaign-dictionary-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..3].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    let limit = "AGENT_QUOTA_COOLDOWN: codex reported its usage limit; skipped until 1".to_owned();
    {
        let mut w = cli.world.lock().unwrap();
        // Still at the limit for one more run: the batch waits, no try spent.
        w.dictionary_outage.insert("101".into(), (2, limit));
        w.dictionary_outage
            .insert("102".into(), (9, "AGENT_TIMEOUT: no answer".into()));
        // A refused entry is no outage: it stays with the agent.
        w.dictionary_outage
            .insert("103".into(), (9, "DICTIONARY_ENTRY_INVALID: x".into()));
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..6 {
        ctx.tick(600).unwrap();
    }
    let w = cli.world.lock().unwrap();
    assert_eq!(w.redictionaried.iter().filter(|n| *n == "101").count(), 2);
    assert_eq!(w.dictionary_outage["101"].0, 0);
    assert_eq!(
        w.redictionaried.iter().filter(|n| *n == "102").count(),
        3,
        "three runs, then the agent"
    );
    assert!(!w.redictionaried.contains(&"103".to_owned()));
}

#[test]
fn a_stale_staged_render_is_staged_again() {
    let root = std::env::temp_dir().join(format!("lab-campaign-restage-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..3].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // 415: 続柄 rendered only after a validation fix; nothing staged it.
    cli.world.lock().unwrap().stale_render.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..6 {
        ctx.tick(600).unwrap();
    }
    let w = cli.world.lock().unwrap();
    assert_eq!(w.restaged, vec!["101".to_owned()]);
    assert!(w.stale_render.is_empty());
}

#[test]
fn a_split_unit_never_looked_up_gets_its_dictionary_entry() {
    let root = std::env::temp_dir().join(format!("lab-campaign-split-lookup-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..3].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // 384: 我々 / 私たち / 僕たち / 僕ら / 我ら kept empty meanings after the split.
    cli.world.lock().unwrap().unlooked.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..6 {
        ctx.tick(600).unwrap();
    }
    let w = cli.world.lock().unwrap();
    assert_eq!(w.redictionaried, vec!["101".to_owned()]);
    assert!(w.unlooked.is_empty());
}

#[test]
fn an_agent_step_on_a_waiting_batch_writes_a_lost_dictionary_entry_again_except_for_deferred_notes()
{
    let root =
        std::env::temp_dir().join(format!("lab-campaign-dictionary-wait-{}", Uuid::new_v4()));
    let mut spec = spec(false);
    spec.batch_size = 3;
    let id = create(&root, spec, world_notes()[..3].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().hard.insert("101".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    assert_eq!(phases(&root, id), ["needs_agent"]);
    // Prepared while the provider was at its limit (before the retry existed).
    let limit = "AGENT_QUOTA_COOLDOWN: codex reported its usage limit; skipped until 1".to_owned();
    {
        let mut w = cli.world.lock().unwrap();
        w.dictionary_outage.insert("102".into(), (1, limit.clone()));
        w.dictionary_outage.insert("103".into(), (1, limit));
    }
    let batch = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batches(id)
        .unwrap()[0]
        .batch;
    // The agent's step reviews the batch again; the deferred note is left
    // as it is.
    ctx.item(batch, "103", ItemAction::Defer("AGENT: x".into()))
        .unwrap();
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    let w = cli.world.lock().unwrap();
    assert_eq!(w.redictionaried, ["102"]);
}

#[test]
fn a_model_at_capacity_is_no_failed_draft() {
    let root = std::env::temp_dir().join(format!("lab-campaign-capacity-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..3].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // 421: three drafts met "Selected model is at capacity" and the note
    // went to the agent as GENERATION_FAILED.
    cli.world.lock().unwrap().draft_fail = Some((
        5,
        r#"AGENT_FAILED: exit Some(1): {"type":"turn.failed","error":{"message":"Selected model is at capacity. Please try a different model."}}"#.into(),
    ));
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..8 {
        ctx.tick(600).unwrap();
    }
    let store = linguist_store::Store::read_only(&root).unwrap();
    for batch in store.campaign_batches(id).unwrap() {
        let data = BatchData::from_value(&batch.data).unwrap();
        assert!(data.draft_failures.is_empty(), "{:?}", data.draft_failures);
        assert_ne!(batch.phase, "needs_agent");
    }
}

#[test]
fn a_deferred_note_at_the_usage_limit_does_not_hold_its_batch() {
    let root = std::env::temp_dir().join(format!("lab-campaign-limited-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..3].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    // 419: 当事者 was deferred, but its missing example was still drafted,
    // and the usage limit held the batch until the window reset.
    cli.world.lock().unwrap().limited.insert("103".into());
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    let phase_of = || {
        linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batches(id)
            .unwrap()
            .into_iter()
            .find(|b| {
                BatchData::from_value(&b.data)
                    .unwrap()
                    .notes
                    .contains(&"103".to_owned())
            })
            .unwrap()
    };
    let held = phase_of();
    assert_eq!(held.phase, "reviewing", "the limit holds the batch");
    ctx.item(held.batch, "103", ItemAction::Defer("AGENT: x".into()))
        .unwrap();
    for _ in 0..3 {
        ctx.tick(600).unwrap();
    }
    let moved = phase_of().phase;
    assert!(
        !["reviewing", "needs_agent"].contains(&moved.as_str()),
        "{moved}"
    );
}

#[test]
fn tuned_prep_workers_prepare_batches_at_once_and_the_agent_holds_its_batches() {
    let root = std::env::temp_dir().join(format!("lab-campaign-parallel-{}", Uuid::new_v4()));
    let mut spec = spec(false);
    spec.batch_size = 1;
    let id = create(&root, spec, world_notes());
    // Parallel prep stays within prepare_ahead; the agent share is the
    // only tunable guardrail (the user's step, checked by the CLI).
    let mut limits = Limits::default();
    let refused = campaign::Tuning {
        prepare_parallel: Some(5),
        ..Default::default()
    }
    .apply(&mut limits)
    .unwrap_err();
    assert!(refused.starts_with("CAMPAIGN_TUNING_INVALID"), "{refused}");
    let tuning = campaign::Tuning {
        prepare_ahead: Some(4),
        prepare_parallel: Some(3),
        agent_runs_per_day: Some(288),
        agent_share_max: None,
    };
    let mut limits = spec_limits(&root, id);
    tuning.apply(&mut limits).unwrap();
    linguist_store::Store::open_existing(&root)
        .unwrap()
        .append_campaign_event(id, None, "tuned", &json!({"limits": limits}), 2)
        .unwrap();
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    cli.world.lock().unwrap().prepare_delay_ms = 50;
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    assert_eq!(ctx.definition.spec.limits.prepare_parallel, 3);
    let store = linguist_store::Store::read_only(&root).unwrap();
    let status = campaign::engine::status(&store, id, 0).unwrap();
    assert_eq!(status["limits"]["prepare_ahead"], 4);
    assert_eq!(status["agent_runs_per_day"], 288);
    // An agent run in progress holds batches waiting for it.
    let mut writer = linguist_store::Store::open_existing(&root).unwrap();
    writer
        .append_campaign_event(id, None, "agent_run", &json!({}), 1000)
        .unwrap();
    ctx.tick(600).unwrap();
    // Three prep workers and the write lane each sent commands.
    assert!(
        cli.world.lock().unwrap().threads.len() >= 3,
        "{:?}",
        cli.world.lock().unwrap().threads
    );
    // Four batches in flight (prepare_ahead), none past preparation.
    let p = phases(&root, id);
    assert_eq!(
        p.iter()
            .filter(|p| matches!(p.as_str(), "needs_agent" | "ready"))
            .count(),
        4,
        "{p:?}"
    );
    assert_eq!(
        campaign::engine::status(&store, id, 2000).unwrap()["agent_active"],
        true
    );
    // A batch waiting for the agent is not rechecked while the agent runs,
    // even when its plan changed.
    let waiting: Vec<u32> = store
        .campaign_batches(id)
        .unwrap()
        .into_iter()
        .filter(|b| b.phase == "needs_agent")
        .map(|b| b.batch)
        .collect();
    assert!(!waiting.is_empty(), "{p:?}");
    {
        let mut w = cli.world.lock().unwrap();
        for plan in w.plans.values_mut() {
            plan.revision += 1;
        }
    }
    let calls = cli.world.lock().unwrap().calls.len();
    ctx.tick(600).unwrap();
    assert_eq!(cli.world.lock().unwrap().calls.len(), calls, "nothing sent");
    writer
        .append_campaign_event(id, None, "agent_done", &json!({}), 3000)
        .unwrap();
    assert_eq!(
        campaign::engine::status(&store, id, 3000).unwrap()["agent_active"],
        false
    );
    ctx.tick(600).unwrap();
    assert!(cli.world.lock().unwrap().calls.len() > calls);
    drop((store, writer));
    std::fs::remove_dir_all(root).unwrap();
}

fn spec_limits(root: &std::path::Path, id: Uuid) -> Limits {
    let store = linguist_store::Store::read_only(root).unwrap();
    Definition::effective(&store, id).unwrap().spec.limits
}

#[test]
fn deferred_notes_of_finished_batches_are_requeued_once() {
    let root = std::env::temp_dir().join(format!("lab-campaign-requeue-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    drive(&root, id, &cli, None);
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let done = store.campaign_batch(id, 1).unwrap();
    let mut data = BatchData::from_value(&done.data).unwrap();
    let note = data.notes[0].clone();
    data.deferred.insert(
        note.clone(),
        "AGENT: spot-check: invented collocation".into(),
    );
    data.deferred
        .insert(data.notes[1].clone(), "VALIDATION: kept".into());
    store
        .update_campaign_batch(
            id,
            1,
            done.version,
            "done",
            &data.to_value(),
            "batch",
            &json!("test"),
            5,
        )
        .unwrap();
    let before = store.campaign_batches(id).unwrap().len() as u32;
    let reasons = ["AGENT:".to_owned()];
    // A running tick holds the campaign lease for minutes: requeue does not
    // wait for it (2026-11-02: LEASE_HELD for ten minutes).
    let mut ticking = linguist_store::Store::open_existing(&root).unwrap();
    let lease = ticking
        .acquire_lease(&linguist_store::lease::Resource::Campaign(id), 120)
        .unwrap();
    let out = campaign::engine::requeue(&mut store, id, &reasons, 6).unwrap();
    ticking.release_lease(&lease).unwrap();
    assert_eq!(out["requeued"][0]["from"], 1, "{out}");
    let new = store.campaign_batch(id, before + 1).unwrap();
    assert_eq!(new.phase, "selected");
    assert_eq!(
        BatchData::from_value(&new.data).unwrap().notes,
        std::slice::from_ref(&note)
    );
    let old = BatchData::from_value(&store.campaign_batch(id, 1).unwrap().data).unwrap();
    assert!(old.deferred[&note].starts_with(&format!("REQUEUED to batch {}", before + 1)));
    // Only the matching reason, and only once.
    let again = campaign::engine::requeue(&mut store, id, &reasons, 7).unwrap();
    assert_eq!(again["requeued"], json!([]));
    drop(store);
    // The requeued note is prepared and applied again.
    drive(&root, id, &cli, None);
    assert_eq!(cli.world.lock().unwrap().applied[&note], 2);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_note_held_back_for_a_hand_look_is_not_requeued() {
    let root = std::env::temp_dir().join(format!("lab-campaign-requeue-except-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    drive(&root, id, &cli, None);
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let done = store.campaign_batch(id, 1).unwrap();
    let mut data = BatchData::from_value(&done.data).unwrap();
    let held = data.notes[0].clone();
    let again = data.notes[1].clone();
    data.deferred.insert(
        held.clone(),
        "AGENT: empty meaning, needs a hand look".into(),
    );
    data.deferred.insert(
        again.clone(),
        "AGENT: spot-check: invented collocation".into(),
    );
    store
        .update_campaign_batch(
            id,
            1,
            done.version,
            "done",
            &data.to_value(),
            "batch",
            &json!("test"),
            5,
        )
        .unwrap();
    let out = campaign::engine::requeue_except(
        &mut store,
        id,
        &["AGENT:".to_owned()],
        &["hand look".to_owned()],
        6,
    )
    .unwrap();
    assert_eq!(out["requeued"].as_array().unwrap().len(), 1, "{out}");
    let new = store
        .campaign_batch(id, out["requeued"][0]["batch"].as_u64().unwrap() as u32)
        .unwrap();
    assert_eq!(BatchData::from_value(&new.data).unwrap().notes, vec![again]);
    let old = BatchData::from_value(&store.campaign_batch(id, 1).unwrap().data).unwrap();
    assert!(old.deferred[&held].contains("hand look"));
    assert!(!old.deferred[&held].starts_with("REQUEUED"));
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_applied_note_is_done_again_after_a_fix() {
    let root = std::env::temp_dir().join(format!("lab-campaign-redo-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    drive(&root, id, &cli, None);
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let note = BatchData::from_value(&store.campaign_batch(id, 1).unwrap().data)
        .unwrap()
        .notes[0]
        .clone();
    let before = store.campaign_batches(id).unwrap().len() as u32;
    let notes = [note.clone(), "999".to_owned()];
    let out = campaign::engine::redo(&mut store, id, &notes, "examples lost", 6).unwrap();
    assert_eq!(out["requeued"][0]["from"], 1, "{out}");
    assert_eq!(out["not_applied"], json!(["999"]), "{out}");
    let new = store.campaign_batch(id, before + 1).unwrap();
    assert_eq!(new.phase, "selected");
    assert_eq!(
        BatchData::from_value(&new.data).unwrap().notes,
        std::slice::from_ref(&note)
    );
    // The revamped note is on its target note type: it is read with the
    // target's own fields (WP-24: every redo failed SOURCE_MAPPING_MODEL_CONFLICT).
    assert_eq!(
        BatchData::from_value(&new.data).unwrap().source,
        "ja+revamped"
    );
    let old = BatchData::from_value(&store.campaign_batch(id, 1).unwrap().data).unwrap();
    assert_eq!(
        old.deferred[&note],
        format!("REQUEUED to batch {}: REDO: examples lost", before + 1)
    );
    // Once: the note is no longer an applied note of batch 1.
    let again = campaign::engine::redo(&mut store, id, &notes[..1], "again", 7).unwrap();
    assert_eq!(again["requeued"], json!([]));
    assert!(campaign::engine::redo(&mut store, id, &notes[..1], " ", 7).is_err());
    drop(store);
    drive(&root, id, &cli, None);
    assert_eq!(cli.world.lock().unwrap().applied[&note], 2);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn notes_of_a_batch_skipped_because_none_prepared_are_requeued() {
    let root = std::env::temp_dir().join(format!("lab-campaign-requeue-skip-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let batch = store.campaign_batches(id).unwrap()[0].clone();
    let mut data = BatchData::from_value(&batch.data).unwrap();
    for note in data.notes.clone() {
        data.deferred.insert(
            note,
            "PREPARE_FAILED: SOURCE_CAPTURE_REVIEW_REQUIRED (ANKI_ACTION_REJECTED: notesInfo)"
                .into(),
        );
    }
    store
        .update_campaign_batch(
            id,
            batch.batch,
            batch.version,
            "skipped",
            &data.to_value(),
            "batch",
            &json!("test"),
            5,
        )
        .unwrap();
    let reasons = ["PREPARE_FAILED:".to_owned()];
    let out = campaign::engine::requeue(&mut store, id, &reasons, 6).unwrap();
    assert_eq!(out["requeued"][0]["from"], batch.batch, "{out}");
    assert_eq!(out["requeued"][0]["notes"], 2, "{out}");
    std::fs::remove_dir_all(root).unwrap();
}

/// WP-24 306-317: a merge whose leader failed to prepare comes back whole,
/// its duplicate still merged into it.
#[test]
fn a_skipped_merge_is_requeued_with_its_duplicates() {
    let root = std::env::temp_dir().join(format!("lab-campaign-requeue-merge-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let batch = store.campaign_batches(id).unwrap()[0].clone();
    let mut data = BatchData::from_value(&batch.data).unwrap();
    let duplicate = data.notes.pop().unwrap();
    data.merge = vec![duplicate.clone()];
    let leader = data.notes[0].clone();
    data.deferred.insert(
        leader.clone(),
        "PREPARE_FAILED: SOURCE_CAPTURE_TRANSIENT (ANKI_ACTION_REJECTED: notesInfo)".into(),
    );
    store
        .update_campaign_batch(
            id,
            batch.batch,
            batch.version,
            "skipped",
            &data.to_value(),
            "batch",
            &json!("test"),
            5,
        )
        .unwrap();
    let reasons = ["PREPARE_FAILED:".to_owned()];
    let out = campaign::engine::requeue(&mut store, id, &reasons, 6).unwrap();
    let next = out["requeued"][0]["batch"].as_i64().expect("requeued") as u32;
    let fresh = BatchData::from_value(&store.campaign_batch(id, next).unwrap().data).unwrap();
    assert_eq!(fresh.notes, vec![leader]);
    assert_eq!(fresh.merge, vec![duplicate]);
    std::fs::remove_dir_all(root).unwrap();
}

/// WP-24: a batch whose every note the agent deferred is finished by its
/// approval (nothing to write), so requeue can send the notes round again.
#[test]
fn a_batch_whose_every_note_is_deferred_finishes_by_itself() {
    let root = std::env::temp_dir().join(format!("lab-campaign-alldeferred-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ready = |root: &std::path::Path| {
        linguist_store::Store::read_only(root)
            .unwrap()
            .campaign_batches(id)
            .unwrap()
            .into_iter()
            .find(|b| b.phase == "ready")
    };
    for _ in 0..10 {
        if ready(&root).is_some() {
            break;
        }
        context(&root, id, &cli, &anki, &clock).tick(600).unwrap();
    }
    let batch = ready(&root).expect("a ready batch");
    let ctx = context(&root, id, &cli, &anki, &clock);
    for note in BatchData::from_value(&batch.data).unwrap().notes {
        ctx.item(batch.batch, &note, ItemAction::Defer("AGENT: test".into()))
            .unwrap();
    }
    // The batch finishes by itself: no approval is needed (WP-24: 28 such
    // batches sat in `ready`, 3013 (Nを) ふる among them, and `campaign
    // requeue`, which takes only finished batches, never sent the fixed
    // notes round again).
    for _ in 0..3 {
        context(&root, id, &cli, &anki, &clock).tick(600).unwrap();
    }
    let phase = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, batch.batch)
        .unwrap()
        .phase;
    assert_eq!(phase, "done");
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let requeued = campaign::engine::requeue(&mut store, id, &["AGENT:".to_owned()], 9).unwrap();
    assert_eq!(requeued["requeued"][0]["from"], batch.batch, "{requeued}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_applying_batch_that_wrote_nothing_reopens() {
    let root =
        std::env::temp_dir().join(format!("lab-campaign-reopen-applying-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    // A split group failed its preflight (a revision without the target
    // deck): the batch is applying with three step failures, nothing written.
    let set = |mutate: &dyn Fn(&mut BatchData)| {
        let mut store = linguist_store::Store::open_existing(&root).unwrap();
        let record = store.campaign_batch(id, 1).unwrap();
        let mut data = BatchData::from_value(&record.data).unwrap();
        mutate(&mut data);
        store
            .update_campaign_batch(
                id,
                1,
                record.version,
                "applying",
                &data.to_value(),
                "batch",
                &json!({}),
                2000,
            )
            .unwrap();
    };
    set(&|data| {
        data.step_failures = 3;
        data.last_error =
            Some("SPLIT_PREFLIGHT_FAILED: unit u: APPLY_TARGET_DECK_UNCONFIGURED".into());
    });
    let out = ctx.reopen(1, "deck lost", false).unwrap();
    assert_eq!(out["phase"], "reviewing");
    let data = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    assert_eq!(
        (data.step_failures, data.last_error, data.approval),
        (0, None, None)
    );
    // Once a split group is done, an applying batch never reopens.
    set(&|data| data.groups_done.push(Uuid::new_v4()));
    // The written group counts as an applied note (a grammar split applies
    // through its own command, not an apply job item).
    let status =
        campaign::engine::status(&linguist_store::Store::read_only(&root).unwrap(), id, 0).unwrap();
    assert_eq!(status["applied_notes"], 1);
    assert!(
        ctx.reopen(1, "again", false)
            .unwrap_err()
            .starts_with("CAMPAIGN_BATCH_LOCKED")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_ready_batch_reopened_fresh_is_prepared_again_from_scratch() {
    let root = std::env::temp_dir().join(format!("lab-campaign-fresh-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    let old = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    let out = ctx.reopen(1, "stronger model", true).unwrap();
    assert_eq!(out["phase"], "selected");
    let data = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    assert_eq!((data.plan, data.prepare_job), (None, None));
    assert_eq!(data.notes, old.notes);
    // A plain reopen still needs an approved batch.
    ctx.tick(600).unwrap();
    assert!(ctx.reopen(1, "again", false).is_err());
    let new = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    assert_ne!(new.plan, old.plan, "a new plan");
    assert_eq!(phases(&root, id), ["ready"]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_rejected_anki_action_is_read_again_before_the_note_is_left_out() {
    // 387-393: AnkiConnect refused notesInfo under load
    // (SOURCE_CAPTURE_TRANSIENT) and every note was deferred on the first run.
    let root = std::env::temp_dir().join(format!("lab-campaign-rejected-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.read_fail.insert("101".into(), 1);
        w.read_fail_code = Some("SOURCE_CAPTURE_TRANSIENT");
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..6 {
        ctx.tick(600).unwrap();
        cli.clock.fetch_add(5 * 60 * 1000, Ordering::SeqCst);
    }
    assert_eq!(cli.world.lock().unwrap().read_retries, 1);
    let data = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    assert!(data.plan.is_some());
    assert!(data.deferred.is_empty(), "{:?}", data.deferred);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn notes_anki_was_too_busy_to_read_are_read_again_before_any_is_left_out() {
    let root = std::env::temp_dir().join(format!("lab-campaign-busy-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.read_fail.insert("101".into(), 2); // readable after two retries
        w.read_fail.insert("102".into(), 9); // never
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    for _ in 0..12 {
        ctx.tick(600).unwrap();
        // Five minutes pass between ticks.
        cli.clock.fetch_add(5 * 60 * 1000, Ordering::SeqCst);
    }
    let w = cli.world.lock().unwrap();
    assert_eq!(
        w.read_retries, 3,
        "three retries, then the rest is published"
    );
    drop(w);
    let data = BatchData::from_value(
        &linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign_batch(id, 1)
            .unwrap()
            .data,
    )
    .unwrap();
    assert!(data.plan.is_some());
    assert_eq!(
        data.deferred.keys().collect::<Vec<_>>(),
        ["102"],
        "{:?}",
        data.deferred
    );
    assert!(data.deferred["102"].starts_with("PREPARE_FAILED: SOURCE_READ_CONNECTION_FAILED"));
    std::fs::remove_dir_all(root).unwrap();

    // A job whose attempt budget is spent is published without the notes
    // at once (exit 4, nothing eligible), never a step failure.
    let root = std::env::temp_dir().join(format!("lab-campaign-budget-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    {
        let mut w = cli.world.lock().unwrap();
        w.read_fail.insert("102".into(), 9);
        w.retry_budget = Some(0);
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    let record = linguist_store::Store::read_only(&root)
        .unwrap()
        .campaign_batch(id, 1)
        .unwrap();
    let data = BatchData::from_value(&record.data).unwrap();
    assert_eq!(
        (data.step_failures, data.plan.is_some()),
        (0, true),
        "{data:?}"
    );
    assert!(data.deferred.contains_key("102"));
    std::fs::remove_dir_all(root).unwrap();
}

/// 277 (全く〜ない): a split unit redrafted after the review kept open review
/// issues. It was left out of the approval while its group was approved, and
/// the group's apply was refused (APPLY_APPROVAL_MISSING), pausing the
/// campaign. The group's note is left out instead, at approval or at apply.
#[test]
fn a_split_group_with_an_unapproved_unit_is_left_out_not_paused() {
    for at_apply in [false, true] {
        let root = std::env::temp_dir().join(format!("lab-campaign-split-{}", Uuid::new_v4()));
        let id = create(&root, spec(false), world_notes()[..2].to_vec());
        let cli = FakeCli {
            world: Mutex::default(),
            kill_after: AtomicU64::new(0),
            clock: AtomicU64::new(1000),
        };
        let unit = "00000000-0000-4000-b000-000000000001".to_owned();
        {
            let mut w = cli.world.lock().unwrap();
            w.split = Some(("101".into(), vec![unit.clone()]));
            if at_apply {
                w.approve_drop = Some(unit.clone());
            } else {
                w.split_review.insert(unit.clone());
            }
        }
        let anki = FakeAnki(&cli);
        let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
        let ctx = context(&root, id, &cli, &anki, &clock);
        ctx.tick(600).unwrap();
        assert_eq!(phases(&root, id), ["ready"]);
        ctx.approve(1, "claude-agent").unwrap();
        let batch = || {
            BatchData::from_value(
                &linguist_store::Store::read_only(&root)
                    .unwrap()
                    .campaign_batch(id, 1)
                    .unwrap()
                    .data,
            )
            .unwrap()
        };
        assert_eq!(
            batch().approval.unwrap().groups.is_empty(),
            !at_apply,
            "the group is approved only when validation found its unit clean"
        );
        for _ in 0..10 {
            ctx.tick(600).unwrap();
        }
        let record = linguist_store::Store::read_only(&root)
            .unwrap()
            .campaign(id)
            .unwrap();
        assert_ne!(record.status, "paused", "{:?}", record.code);
        assert_eq!(phases(&root, id), ["done"]);
        let deferred = &batch().deferred["101"];
        assert!(
            deferred.starts_with(if at_apply {
                "APPLY_APPROVAL_MISSING"
            } else {
                "VALIDATION: GENERATED_FACT_REVIEW"
            }),
            "{deferred}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// WP-24 3475: a deferred note's split unit carried a warning; its group was
/// left out, but its warning was still accepted and the approval refused
/// (UNKNOWN_WARNING_ACCEPTANCE).
#[test]
fn a_left_out_units_warning_is_not_accepted() {
    let root = std::env::temp_dir().join(format!("lab-campaign-unitwarn-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    let unit = "00000000-0000-4000-b000-000000000001".to_owned();
    {
        let mut w = cli.world.lock().unwrap();
        w.split = Some(("101".into(), vec![unit.clone()]));
        w.split_warning.insert(unit.clone());
    }
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    ctx.item(1, "101", ItemAction::Defer("AGENT: x".into()))
        .unwrap();
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    ctx.approve(1, "claude-agent").unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// 278: a usage redrafted by hand while the batch was ready wrote a revision
/// the review never saw; approve sends the batch back to review instead.
#[test]
fn approving_a_revision_the_review_has_not_seen_reviews_it_first() {
    let root = std::env::temp_dir().join(format!("lab-campaign-unseen-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let cli = FakeCli {
        world: Mutex::default(),
        kill_after: AtomicU64::new(0),
        clock: AtomicU64::new(1000),
    };
    let anki = FakeAnki(&cli);
    let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
    let ctx = context(&root, id, &cli, &anki, &clock);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    cli.world
        .lock()
        .unwrap()
        .plans
        .values_mut()
        .next()
        .unwrap()
        .revision += 1;
    let refused = ctx.approve(1, "claude-agent").unwrap_err();
    assert!(refused.starts_with("CAMPAIGN_BATCH_CHANGED"), "{refused}");
    assert_eq!(phases(&root, id), ["needs_agent"]);
    ctx.tick(600).unwrap();
    assert_eq!(phases(&root, id), ["ready"]);
    ctx.approve(1, "claude-agent").unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// 343 (唄): one agent decision in a batch of three is 33%, over the 30%
/// limit; 469 (差出人): in a batch of two it is half. One decision is allowed
/// in a batch of any size, two are not.
#[test]
fn one_agent_decision_never_trips_the_share_limit() {
    for (size, decided) in [(3, 1), (3, 2), (2, 1), (2, 2), (1, 1)] {
        let root = std::env::temp_dir().join(format!("lab-campaign-share-{}", Uuid::new_v4()));
        let mut batch = spec(false);
        batch.batch_size = size;
        let id = create(&root, batch, world_notes()[..size as usize].to_vec());
        let cli = FakeCli {
            world: Mutex::default(),
            kill_after: AtomicU64::new(0),
            clock: AtomicU64::new(1000),
        };
        let anki = FakeAnki(&cli);
        let clock = || cli.clock.fetch_add(10, Ordering::SeqCst);
        let ctx = context(&root, id, &cli, &anki, &clock);
        ctx.tick(600).unwrap();
        assert_eq!(phases(&root, id), ["ready"]);
        {
            let mut w = cli.world.lock().unwrap();
            let notes = w.plans.values().next().unwrap().notes.clone();
            w.agent_decided.extend(notes.into_iter().take(decided));
        }
        let out = ctx.approve(1, "claude-agent");
        match decided {
            1 => assert_eq!(out.unwrap()["phase"], "approved"),
            _ => assert!(out.unwrap_err().starts_with("CAMPAIGN_PAUSED_AGENT_SHARE")),
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn a_rejection_wrapping_a_late_anki_read_is_a_wait_not_a_failure() {
    let failed = |error: &str| Output {
        code: 1,
        json: serde_json::Value::Null,
        stderr: format!("{{\"error\":\"{error}\"}}\n"),
    };
    assert!(failed("CHECKPOINT_EXPORT_REJECTED: ANKI_READ_TIMEOUT").unavailable());
    assert!(failed("CAPABILITY_UNAVAILABLE: no collection session").unavailable());
    // An unknown outcome goes through recovery, never a plain retry.
    assert!(!failed("CHECKPOINT_EXPORT_UNKNOWN: ANKI_NATIVE_TIMEOUT: still Running").unavailable());
    assert!(!failed("PLAN_NOT_READY: open issues remain").unavailable());
}

#[test]
fn a_revamped_source_reads_the_target_note_type() {
    let mut en = source("en");
    en.purpose = "english_vocab".into();
    en.target_models = vec!["Linguist English Vocabulary v1".into()];
    en.settings = vec![
        "audio.provider=dictionary".into(),
        "purposes.english_vocab.source_model=2. Picture Words".into(),
        r#"purposes.english_vocab.fields={"expression": "Word"}"#.into(),
    ];
    let mut spec = spec(false);
    spec.sources.push(en);
    let revamped = spec.source("en+revamped").unwrap();
    assert_eq!(revamped.id, "en+revamped");
    assert_eq!(revamped.word_field.as_deref(), Some("Expression"));
    assert!(!revamped.merge_duplicates);
    assert_eq!(
        revamped.settings,
        vec![
            "audio.provider=dictionary".to_owned(),
            r#"purposes.english_vocab.fields={"audio":"Audio","enable_production":"EnableProduction","enable_spelling":"EnableSpelling","expression":"Expression","picture":"Picture","pronunciation":"Pronunciation"}"#.to_owned(),
            "purposes.english_vocab.source_model=Linguist English Vocabulary v1".to_owned(),
        ]
    );
    assert!(spec.source("nope+revamped").is_none());
    let mut grammar = source("g");
    grammar.purpose = "japanese_grammar".into();
    grammar.target_models = vec!["Linguist Grammar v4".into()];
    assert!(grammar.revamped().is_none());
}

#[test]
fn a_note_already_on_its_target_type_is_requeued_to_the_revamped_source() {
    let root = std::env::temp_dir().join(format!("lab-campaign-requeue-v3-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let batch = store.campaign_batches(id).unwrap()[0].clone();
    let mut data = BatchData::from_value(&batch.data).unwrap();
    let (on_v3, other) = (data.notes[0].clone(), data.notes[1].clone());
    data.deferred.insert(
        on_v3.clone(),
        "PREPARE_FAILED: SOURCE_CAPTURE_REVIEW_REQUIRED (SOURCE_MAPPING_MODEL_CONFLICT)".into(),
    );
    data.deferred.insert(
        other.clone(),
        "PREPARE_FAILED: SOURCE_CAPTURE_TRANSIENT (ANKI_ACTION_REJECTED: notesInfo)".into(),
    );
    store
        .update_campaign_batch(
            id,
            batch.batch,
            batch.version,
            "skipped",
            &data.to_value(),
            "batch",
            &json!("test"),
            5,
        )
        .unwrap();
    let reasons = ["PREPARE_FAILED:".to_owned()];
    let first = campaign::engine::requeue_except(&mut store, id, &reasons, &[], 6).unwrap();
    let new = store
        .campaign_batch(id, first["requeued"][0]["batch"].as_u64().unwrap() as u32)
        .unwrap();
    let new = BatchData::from_value(&new.data).unwrap();
    assert_eq!(new.source, "ja+revamped");
    assert_eq!(new.notes, vec![on_v3]);
    // The other note waits for the next pass, read with its own source.
    let second = campaign::engine::requeue_except(&mut store, id, &reasons, &[], 7).unwrap();
    let again = store
        .campaign_batch(id, second["requeued"][0]["batch"].as_u64().unwrap() as u32)
        .unwrap();
    let again = BatchData::from_value(&again.data).unwrap();
    assert_eq!((again.source.as_str(), again.notes), ("ja", vec![other]));
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn notes_of_a_merge_the_agent_skipped_come_back_one_by_one() {
    let root = std::env::temp_dir().join(format!("lab-campaign-requeue-merge-{}", Uuid::new_v4()));
    let id = create(&root, spec(false), world_notes()[..2].to_vec());
    let mut store = linguist_store::Store::open_existing(&root).unwrap();
    let batch = store.campaign_batches(id).unwrap()[0].clone();
    let mut data = BatchData::from_value(&batch.data).unwrap();
    let (survivor, partner) = (data.notes[0].clone(), data.notes[1].clone());
    data.notes = vec![survivor.clone()];
    data.merge = vec![partner.clone()];
    data.last_error = Some("SKIPPED: AGENT: homophones, not duplicates".into());
    store
        .update_campaign_batch(
            id,
            batch.batch,
            batch.version,
            "deferred",
            &data.to_value(),
            "batch",
            &json!("test"),
            5,
        )
        .unwrap();
    // Another reason leaves it alone.
    let none =
        campaign::engine::requeue_except(&mut store, id, &["APPLY_FAILED:".to_owned()], &[], 6)
            .unwrap();
    assert_eq!(none["requeued"], json!([]));
    let out =
        campaign::engine::requeue_except(&mut store, id, &["AGENT:".to_owned()], &[], 7).unwrap();
    let new = store
        .campaign_batch(id, out["requeued"][0]["batch"].as_u64().unwrap() as u32)
        .unwrap();
    let new = BatchData::from_value(&new.data).unwrap();
    assert_eq!(new.notes, vec![survivor.clone(), partner.clone()]);
    assert!(new.merge.is_empty());
    let old = store.campaign_batch(id, batch.batch).unwrap();
    assert_eq!(old.phase, "done");
    let old = BatchData::from_value(&old.data).unwrap();
    assert!(old.deferred[&partner].starts_with("REQUEUED to batch"));
    // Once.
    let again =
        campaign::engine::requeue_except(&mut store, id, &["AGENT:".to_owned()], &[], 8).unwrap();
    assert_eq!(again["requeued"], json!([]));
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}
