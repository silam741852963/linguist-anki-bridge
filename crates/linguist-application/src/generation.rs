//! Generation contracts. No provider requests or document mutation occur in this module.
use linguist_config::Effective;
use linguist_core::{
    Example, LearningContent, LearningDocument, Provenance, Task, canonical, validation,
};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub mod repair;

pub const VOCABULARY_PROMPT_V3: &str = include_str!("../../../resources/prompts/vocabulary-v3.txt");
pub const GRAMMAR_PROMPT_V3: &str = include_str!("../../../resources/prompts/grammar-v3.txt");

/// The system prompt sent for a kind: the prompt file followed by the
/// `domains-v1` list it refers to (WP-27), so the list has one source.
pub fn system_prompt(kind: &str) -> &'static str {
    static VOCABULARY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static GRAMMAR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let (cell, prompt, grammar) = if kind == "grammar" {
        (&GRAMMAR, GRAMMAR_PROMPT_V3, true)
    } else {
        (&VOCABULARY, VOCABULARY_PROMPT_V3, false)
    };
    cell.get_or_init(|| {
        format!(
            "{prompt}\nThe {} list of leaf paths:\n{}",
            linguist_core::profile::TAXONOMY,
            linguist_core::profile::prompt_list(grammar)
        )
    })
}

/// The prompt for one request: the full prompt when the request asks for the
/// domain fields, the prompt file alone when `domain` is not an allowed field
/// (a profiled note keeps its domain): the leaf list is then ~76 KB of input
/// tokens a call cannot use. Its digest differs, and each request records it.
fn request_prompt(kind: &str, with_domains: bool) -> &'static str {
    if with_domains {
        return system_prompt(kind);
    }
    if kind == "grammar" {
        GRAMMAR_PROMPT_V3
    } else {
        VOCABULARY_PROMPT_V3
    }
}

#[derive(Debug, Serialize)]
pub struct ModelIdentity {
    pub name: String,
    pub digest: String,
}
pub struct GeneratedDraft {
    pub document: LearningDocument,
    /// Publish these exact bytes before publishing any plan that references the draft.
    pub assets: BTreeMap<String, Vec<u8>>,
}

/// Publish one transport-validated candidate as a blocked review revision.
/// Inference is never retried here and no native collection effect is possible.
pub fn publish_candidate(
    store: &mut linguist_store::Store,
    base: &linguist_core::records::PlanRevision,
    document_id: uuid::Uuid,
    expected_digest: &str,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
) -> Result<Value, String> {
    if base.approval_digest().map_err(|e| e.to_string())? != expected_digest
        || store.latest_revision(base.id)? != base.revision
    {
        return Err("GENERATION_BASE_CONFLICT".into());
    }
    let parent = base
        .documents
        .iter()
        .find(|document| document.id == document_id)
        .ok_or("PLAN_ITEM_NOT_FOUND")?
        .clone();
    publish_candidate_from(
        store,
        base,
        &parent,
        expected_digest,
        settings,
        environment,
        client,
    )
}

/// As [`publish_candidate`], generating from a caller-prepared copy of the item
/// (for example with regenerable fields cleared). The base revision and digest
/// are still checked against the store before any provider call.
pub fn publish_candidate_from(
    store: &mut linguist_store::Store,
    base: &linguist_core::records::PlanRevision,
    parent: &LearningDocument,
    expected_digest: &str,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
) -> Result<Value, String> {
    if store.latest_revision(base.id)? != base.revision {
        return Err("GENERATION_BASE_CONFLICT".into());
    }
    let (child, mut result) = candidate_from(
        store,
        base,
        parent,
        expected_digest,
        settings,
        environment,
        client,
        None,
    )?;
    let digest = store.publish_revision(&child)?;
    result["digest"] = json!(digest);
    Ok(result)
}

/// WP-24 `plans generate --all-items --pending`: generate every pending item
/// on an in-memory chain and publish one revision per `chunk` generated
/// items (and at the end). A crash loses at most one chunk of drafts; their
/// items are still pending and are generated again. Returns the per-item
/// results and the newest published revision.
pub fn generate_pending_chained(
    store: &mut linguist_store::Store,
    base: &linguist_core::records::PlanRevision,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
    chunk: usize,
    certified_only: bool,
) -> Result<(Vec<Value>, u32), String> {
    if store.latest_revision(base.id)? != base.revision {
        return Err("GENERATION_BASE_CONFLICT".into());
    }
    // `--certified-engine-only` (a campaign): a local engine without a
    // passed certification of its identity and version would only write
    // drafts blocked by GENERATION_ENGINE_UNVERIFIED. As a fallback it is
    // left out; as the provider drafts go to now, every item is refused.
    let mut refused = None;
    let trimmed;
    let chain = crate::agents::chain(settings)?;
    let settings = if certified_only && chain.contains(&crate::agents::Provider::Ollama) {
        let certified = client.certified(store);
        if matches!(certified, Ok(true)) {
            settings
        } else if crate::agents::current(settings, environment)?
            == Some(crate::agents::Provider::Ollama)
        {
            refused = Some(match certified {
                Err(error) => format!("GENERATION_ENGINE_UNVERIFIED: the local engine cannot be checked ({error})"),
                _ => "GENERATION_ENGINE_UNVERIFIED: no passed certification covers the local engine as it is now (run `doctor --ollama --certify`)".to_owned(),
            });
            settings
        } else {
            let mut without = settings.clone();
            without.values.insert(
                "llm.fallback".into(),
                json!(
                    chain
                        .iter()
                        .skip(1)
                        .filter(|p| **p != crate::agents::Provider::Ollama)
                        .map(|p| p.name())
                        .collect::<Vec<_>>()
                ),
            );
            trimmed = without;
            &trimmed
        }
    } else {
        settings
    };
    let mut published = (
        base.revision,
        base.approval_digest().map_err(|e| e.to_string())?,
    );
    let mut current = base.clone();
    let mut pending = 0usize;
    let mut items = Vec::new();
    let flush = |store: &mut linguist_store::Store,
                 current: &mut linguist_core::records::PlanRevision,
                 published: &mut (u32, String)|
     -> Result<(), String> {
        if current.revision == published.0 {
            return Ok(());
        }
        current.revision = published.0 + 1;
        current.parent_digest = Some(published.1.clone());
        let digest = store.publish_revision(current)?;
        *published = (current.revision, digest);
        Ok(())
    };
    // `llm.agents.parallel` drafts are requested at once from an external
    // provider; each window is then merged onto the chain one by one, in
    // order. Every item is drafted from the chain head before its window,
    // which no other item of the window changes.
    // A provider cooling down after its usage limit is skipped: when that
    // leaves local Ollama first, drafts go one at a time.
    let parallel = match crate::agents::current(settings, environment)? {
        Some(crate::agents::Provider::Ollama) | None => 1,
        Some(_) => settings.values["llm.agents.parallel"]
            .as_u64()
            .unwrap_or(1)
            .max(1) as usize,
    };
    // Codex answers several notes in one call; the other providers draft one
    // note per call, so a window of them stays one thread per note.
    let per_call = match crate::agents::chain(settings)?.first() {
        Some(crate::agents::Provider::Codex) => crate::agents::NOTES_PER_CALL,
        _ => 1,
    };
    let mut eligible = Vec::new();
    for id in base.documents.iter().map(|d| d.id) {
        let parent = current
            .documents
            .iter()
            .find(|d| d.id == id)
            .ok_or("PLAN_ITEM_NOT_FOUND")?;
        match build_request(parent, settings) {
            Err(reason) => items.push(json!({"document_id": id, "skipped": reason})),
            Ok(request) if nothing_to_fill(&request) => {
                items.push(json!({"document_id": id, "skipped": "GENERATION_NOTHING_TO_FILL"}))
            }
            // Nuance, collocations and grammar forms may rightly be empty
            // (ポーランド has no near-synonym): a draft that left them empty
            // answered, and is not asked again (WP-24: 20 of 25 notes of a
            // batch were drafted three times for an empty nuance).
            Ok(request)
                if drafts(parent) > 0
                    && request.allowed_fields.iter().all(|f| {
                        matches!(f.as_str(), "nuance" | "collocations" | "forms" | "domain")
                    }) =>
            {
                items.push(json!({"document_id": id, "skipped": "GENERATION_NOTHING_TO_FILL"}))
            }
            // A field the review keeps rejecting is not drafted forever.
            Ok(_) if drafts(parent) >= MAX_DRAFTS_PER_ITEM => {
                items.push(json!({"document_id": id, "skipped": "GENERATION_ATTEMPTS_EXHAUSTED"}))
            }
            Ok(_) => eligible.push(id),
        }
    }
    if let Some(reason) = refused {
        for id in std::mem::take(&mut eligible) {
            items.push(json!({"document_id": id, "error": reason}));
        }
    }
    for window in eligible.chunks(parallel) {
        let parents = window
            .iter()
            .map(|id| {
                current
                    .documents
                    .iter()
                    .find(|d| d.id == *id)
                    .cloned()
                    .ok_or("PLAN_ITEM_NOT_FOUND")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let drafts: Vec<Option<Result<Produced, String>>> =
            // Disabled generation is reported per item by candidate_from.
            if window.len() == 1 || settings.values["llm.enabled"] != true {
                window.iter().map(|_| None).collect()
            } else {
                std::thread::scope(|scope| {
                    let handles = parents
                        .chunks(per_call)
                        .map(|group| {
                            let group: Vec<&LearningDocument> = group.iter().collect();
                            let size = group.len();
                            (
                                size,
                                scope.spawn(move || {
                                    produce_group(&group, settings, environment, client)
                                }),
                            )
                        })
                        .collect::<Vec<_>>();
                    handles
                        .into_iter()
                        .flat_map(|(size, handle)| {
                            handle.join().unwrap_or_else(|_| {
                                (0..size)
                                    .map(|_| Err("GENERATION_WORKER_PANICKED".to_owned()))
                                    .collect()
                            })
                        })
                        .map(Some)
                        .collect()
                })
            };
        for ((id, parent), produced) in window.iter().zip(&parents).zip(drafts) {
            let digest = current.approval_digest().map_err(|e| e.to_string())?;
            match candidate_from(
                store,
                &current,
                parent,
                &digest,
                settings,
                environment,
                client,
                produced,
            ) {
                Ok((child, result)) => {
                    current = child;
                    pending += 1;
                    items.push(json!({"document_id": id, "result": result}));
                }
                Err(error) => items.push(json!({"document_id": id, "error": error})),
            }
            if pending >= chunk.max(1) {
                flush(store, &mut current, &mut published)?;
                pending = 0;
            }
        }
    }
    flush(store, &mut current, &mut published)?;
    // Report items in plan order, skipped ones included.
    let order: BTreeMap<String, usize> = base
        .documents
        .iter()
        .enumerate()
        .map(|(index, d)| (d.id.to_string(), index))
        .collect();
    items.sort_by_key(|item| {
        item["document_id"]
            .as_str()
            .and_then(|id| order.get(id))
            .copied()
    });
    Ok((items, published.0))
}

/// Drafts `plans generate --all-items --pending` makes of one item at most.
pub const MAX_DRAFTS_PER_ITEM: usize = 3;

/// No field to draft. The WP-27 domain rides along with a draft that is made
/// anyway; it never makes one on its own (a later classify pass fills it).
fn nothing_to_fill(request: &GenerationRequest) -> bool {
    request.allowed_fields.iter().all(|f| f == "domain")
}

/// The request asks for more than examples (the domain riding along does not
/// count): an examples-only round keeps its own retry rules.
fn full_draft(request: &GenerationRequest) -> bool {
    request
        .allowed_fields
        .iter()
        .any(|f| f != "examples" && f != "domain")
}

fn drafts(document: &LearningDocument) -> usize {
    document
        .sources
        .iter()
        .filter(|s| s.kind == "generated_supplement_v2")
        .count()
}

/// A provider's draft for one item, with the provider and every attempt.
type Produced = (GeneratedDraft, crate::agents::Provider, Vec<Value>);

/// Ask `llm.provider`, then `llm.fallback` in order, for one item's draft;
/// a provider that is not available here is skipped and every failure is
/// reported, the first first. No store access: safe to run concurrently.
fn produce(
    parent: &LearningDocument,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
) -> Result<Produced, String> {
    produce_with(parent, settings, environment, client, None)
}

/// Several items drafted together: the head provider answers them in as few
/// calls as it can (Codex: `NOTES_PER_CALL` notes in one), then each item is
/// checked and merged as if it had been drafted alone. An item the shared
/// call did not answer is drafted on its own, so a bad answer for one note
/// costs one more call, not the batch.
fn produce_group(
    parents: &[&LearningDocument],
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
) -> Vec<Result<Produced, String>> {
    let alone = |parent: &LearningDocument, prefetched| {
        produce_with(parent, settings, environment, client, prefetched)
    };
    let head = crate::agents::chain(settings)
        .ok()
        .and_then(|chain| chain.first().copied());
    let requests: Option<Vec<GenerationRequest>> = parents
        .iter()
        .map(|parent| build_request(parent, settings).ok())
        .collect();
    let (Some(head), Some(requests)) = (head, requests) else {
        return parents.iter().map(|p| alone(p, None)).collect();
    };
    let refs: Vec<&GenerationRequest> = requests.iter().collect();
    match crate::agents::generate_many(head, &refs, settings, environment) {
        Ok(Some(answers)) => parents
            .iter()
            .zip(answers)
            .map(|(parent, answer)| alone(parent, answer))
            .collect(),
        // A usage limit is the same for every note: one call, one answer.
        Err(error) if crate::agents::usage_limited(&error) => {
            parents.iter().map(|_| Err(error.clone())).collect()
        }
        _ => parents.iter().map(|p| alone(p, None)).collect(),
    }
}

fn produce_with(
    parent: &LearningDocument,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
    prefetched: Option<crate::agents::External>,
) -> Result<Produced, String> {
    let mut prefetched = prefetched;
    let request = build_request(parent, settings)?;
    let mut attempts = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut produced = None;
    for provider in crate::agents::chain(settings)? {
        let result = match provider {
            // A thin local draft is sent back for repair inside
            // llm.repair_attempts before the next provider is tried.
            crate::agents::Provider::Ollama => client
                .generate_draft_checked(parent, &|draft| {
                    if thin(parent, &draft.document, &request) {
                        Err("GENERATION_FEW_EXAMPLES".to_owned())
                    } else {
                        Ok(())
                    }
                })
                .map(Some),
            other => match prefetched.take().filter(|e| e.provider == other) {
                Some(answer) => Ok(Some(answer)),
                None => crate::agents::generate(other, &request, settings, environment),
            }
            .and_then(|external| {
                external
                    .map(|e| {
                        // A thin draft is kept too: 痙攣 (448) failed three
                        // drafts with GENERATION_FEW_EXAMPLES and nothing
                        // showed what the model had sent.
                        merge_external_response(parent, settings, &request, &e)
                            .and_then(|draft| {
                                if thin(parent, &draft.document, &request) {
                                    return Err("GENERATION_FEW_EXAMPLES".to_owned());
                                }
                                // A full draft kept without one example
                                // is kept for review as well (465: 臭う
                                // came back three times with three empty
                                // sentences, and nothing logged them).
                                if added_examples(parent, &draft.document) == Some(0)
                                    && request.allowed_fields.iter().any(|f| f == "examples")
                                {
                                    crate::agents::keep_rejected(
                                        other,
                                        settings,
                                        environment,
                                        &parent.id.to_string(),
                                        "GENERATION_EXAMPLES_DROPPED",
                                        e.content.as_bytes(),
                                    );
                                }
                                Ok(draft)
                            })
                            .inspect_err(|error| {
                                crate::agents::keep_rejected(
                                    other,
                                    settings,
                                    environment,
                                    &parent.id.to_string(),
                                    error,
                                    e.content.as_bytes(),
                                )
                            })
                    })
                    .transpose()
            }),
        };
        // A vocabulary draft asked for examples adds at least two (or all
        // it was asked for): one sentence is too thin a card, so the next
        // provider tries (WP-24: local drafts of 代替, 再帰 and 相乗 had
        // one each).
        let result = result.and_then(|draft| match draft {
            Some(draft) if thin(parent, &draft.document, &request) => {
                Err("GENERATION_FEW_EXAMPLES".to_owned())
            }
            other => Ok(other),
        });
        match result {
            Ok(Some(draft)) => {
                attempts.push(json!({"provider": provider.name(), "result": "generated"}));
                produced = Some((draft, provider));
                break;
            }
            Ok(None) => {
                attempts.push(json!({"provider": provider.name(), "result": "not available"}))
            }
            Err(error) => {
                attempts
                    .push(json!({"provider": provider.name(), "result": "failed", "error": error}));
                errors.push(if errors.is_empty() {
                    error
                } else {
                    format!("fallback {}: {error}", provider.name())
                });
            }
        }
    }
    let Some((draft, provider)) = produced else {
        return Err(if errors.is_empty() {
            "GENERATION_PROVIDERS_UNAVAILABLE: no configured provider is available".into()
        } else {
            errors.join("; ")
        });
    };
    Ok((draft, provider, attempts))
}

/// The examples a vocabulary draft adds to its parent (None: not vocabulary).
fn added_examples(parent: &LearningDocument, draft: &LearningDocument) -> Option<usize> {
    match (&parent.content, &draft.content) {
        (LearningContent::Vocabulary(before), LearningContent::Vocabulary(after)) => {
            Some(after.examples.len().saturating_sub(before.examples.len()))
        }
        _ => None,
    }
}

/// True when a vocabulary draft that was asked for examples added fewer than
/// `min(2, examples_requested)` of them.
fn thin(parent: &LearningDocument, draft: &LearningDocument, request: &GenerationRequest) -> bool {
    let Some(added) = added_examples(parent, draft) else {
        return false;
    };
    // A full draft whose examples were dropped asks for them alone next.
    let salvaged = added == 0 && full_draft(request);
    request
        .allowed_fields
        .iter()
        .any(|field| field == "examples")
        && !salvaged
        && added < request.examples_requested.min(2)
}

/// Generate one item's draft on `base` without publishing the revision (its
/// assets are published). The caller checks `base` is the newest revision or
/// the head of its own in-memory chain.
#[allow(clippy::too_many_arguments)]
fn candidate_from(
    store: &mut linguist_store::Store,
    base: &linguist_core::records::PlanRevision,
    parent: &LearningDocument,
    expected_digest: &str,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
    produced: Option<Result<Produced, String>>,
) -> Result<(linguist_core::records::PlanRevision, Value), String> {
    if base.approval_digest().map_err(|e| e.to_string())? != expected_digest
        || !base
            .documents
            .iter()
            .any(|document| document.id == parent.id)
    {
        return Err("GENERATION_BASE_CONFLICT".into());
    }
    let document_id = parent.id;
    let frozen = crate::freeze_settings(settings, environment)?;
    if frozen.values["storage.state_dir"] != base.settings.values["storage.state_dir"] {
        return Err("GENERATION_STORAGE_CONFLICT".into());
    }
    if settings.values["llm.enabled"] != true {
        return Err("GENERATION_DISABLED: enable llm.enabled in current settings".into());
    }
    let mut child = base.clone();
    child.revision = base
        .revision
        .checked_add(1)
        .ok_or("GENERATION_REVISION_LIMIT")?;
    child.parent_digest = Some(expected_digest.into());
    child.settings = frozen;
    child.binding = None;
    child.approval_digest().map_err(|e| e.to_string())?;
    let (mut draft, provider, attempts) = match produced {
        Some(produced) => produced?,
        None => produce(parent, settings, environment, client)?,
    };
    let local = provider == crate::agents::Provider::Ollama;
    let marker = if local {
        ("GENERATION_ENGINE_UNVERIFIED", validation::Severity::Error)
    } else {
        ("GENERATION_ENGINE_EXTERNAL", validation::Severity::Warning)
    };
    if draft.document.id != document_id
        || draft.document.target_language != parent.target_language
        || draft.document.explanation_language != parent.explanation_language
        || !draft
            .document
            .issues
            .iter()
            .any(|issue| issue.code == marker.0 && issue.severity == marker.1)
    {
        return Err("GENERATION_DRAFT_CONFLICT".into());
    }
    // merge_checked_output kept only the decisions about the source alone,
    // rebound to the draft; nothing else survives a draft.
    draft.document.reviews.retain(|review| {
        matches!(
            review.choice,
            linguist_core::records::ReviewChoice::SourceMediaRole { .. }
                | linguist_core::records::ReviewChoice::SourceContentVerified { .. }
        )
    });
    // The newest draft supersedes earlier ones: their engine markers (an
    // uncertified local fallback, an external provider) no longer apply.
    let newest = draft
        .document
        .sources
        .iter()
        .rev()
        .find(|s| s.kind == "generated_supplement_v2")
        .map(|s| s.id.to_string());
    draft.document.issues.retain(|issue| {
        !(issue.stage == "generation"
            && issue.code.starts_with("GENERATION_ENGINE_")
            && issue.source_refs.first() != newest.as_ref())
    });
    let verified = if local {
        certified_engine(store, client, &draft.document)?
    } else {
        None
    };
    if let Some(certification) = &verified {
        // RI-06: a passed certification of this exact engine identity
        // replaces the blocker with an informational record of it.
        let issue = draft
            .document
            .issues
            .iter_mut()
            .find(|issue| issue.code == "GENERATION_ENGINE_UNVERIFIED")
            .ok_or("GENERATION_DRAFT_CONFLICT")?;
        issue.code = "GENERATION_ENGINE_CERTIFIED".into();
        issue.severity = validation::Severity::Warning;
        issue.message = format!(
            "Generated by an engine identity certified in run {} (Ollama {}).",
            certification.id, certification.engine_version
        );
        issue.source_refs.push(certification.id.to_string());
    }
    let max_bytes = settings.values["input.max_file_mb"].as_u64().unwrap() * 1024 * 1024;
    let mut total = 0u64;
    for (digest, bytes) in &draft.assets {
        if canonical::asset_digest(bytes) != *digest {
            return Err("GENERATION_ASSET_DIGEST_CONFLICT".into());
        }
        total = total
            .checked_add(bytes.len() as u64)
            .ok_or("GENERATION_ARCHIVE_LIMIT")?;
        if total > max_bytes {
            return Err("GENERATION_ARCHIVE_LIMIT".into());
        }
    }
    let index = child
        .documents
        .iter()
        .position(|document| document.id == document_id)
        .ok_or("PLAN_ITEM_NOT_FOUND")?;
    child.documents[index] = draft.document;
    // Render the other items again: a revision frozen before a renderer
    // change carries renders the store now rejects as stale.
    child.rendered = linguist_core::render::render_ready(&child.documents);
    child
        .rendered
        .retain(|rendered| rendered.document_id != document_id);
    child.review_decisions.clear();
    let sources: Vec<_> = child
        .documents
        .iter()
        .flat_map(|document| &document.sources)
        .collect();
    child.source_digest =
        canonical::digest("source-capture", &sources).map_err(|e| e.to_string())?;
    child.approval_digest().map_err(|e| e.to_string())?;
    for (digest, bytes) in draft.assets {
        if store.publish_asset(&bytes, max_bytes)? != digest {
            return Err("GENERATION_ASSET_DIGEST_CONFLICT".into());
        }
    }
    let result = json!({"schema_version":2,"plan_id":child.id,"revision":child.revision,"document_id":document_id,"ready":false,"generation_engine_verified":verified.is_some(),"engine_certification":verified.map(|c| c.id),"provider":provider.name(),"attempts":attempts,"apply_eligible":false,"issues":child.documents[index].issues,"assets_archived":true});
    Ok((child, result))
}

/// The passed certification covering the engine that produced this draft:
/// the newest run for the draft's identity digest passed and the live engine
/// still reports the certified version.
fn certified_engine(
    store: &linguist_store::Store,
    client: &crate::ollama::transport::Client,
    draft: &LearningDocument,
) -> Result<Option<linguist_store::engine::EngineCertificationRecord>, String> {
    let Some(identity) = draft
        .sources
        .last()
        .and_then(|source| source.fields.get("engine_identity_digest"))
    else {
        return Ok(None);
    };
    let Some(certification) = store.latest_engine_certification(identity)? else {
        return Ok(None);
    };
    if !certification.passed || client.engine_version()? != certification.engine_version {
        return Ok(None);
    }
    Ok(Some(certification))
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GeneratedExample {
    pub sentence: String,
    pub translation: String,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GeneratedContrast {
    pub expression: String,
    pub difference: String,
}
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GeneratedCollocation {
    pub phrase: String,
    pub gloss: String,
}
/// v3 vocabulary supplement. Text cues are gone: v3 fronts show fields.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VocabularySupplement {
    pub usage: String,
    pub nuance: Vec<GeneratedContrast>,
    pub collocations: Vec<GeneratedCollocation>,
    pub examples: Vec<GeneratedExample>,
    /// WP-27 judged profile: a `domains-v1` leaf path and up to two more.
    /// Absent in replies drafted before WP-27.
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub domains_secondary: Vec<String>,
    /// `positive`, `neutral` or `negative`.
    #[serde(default)]
    pub connotation: String,
    /// A Japanese verb's transitivity partner, kept after `partner_problem`.
    #[serde(default)]
    pub transitivity_partner: String,
}
/// Bounds on the v3 list fields; the request schema enforces them.
pub const NUANCE_MAX: usize = 3;
pub const COLLOCATIONS_MAX: usize = 4;
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
/// v3 grammar supplement: no recognition text cue (the v3 front shows the
/// pattern and an example); nuance, highlight forms and a JLPT level added.
pub struct GrammarSupplement {
    pub meaning: String,
    pub formation: String,
    pub usage: String,
    pub nuance: Vec<GeneratedContrast>,
    pub forms: Vec<String>,
    pub examples: Vec<GeneratedExample>,
    pub exercise_prompt: String,
    pub exercise_answer: String,
    pub jlpt: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub domains_secondary: Vec<String>,
    /// Communicative functions, `group::function`.
    #[serde(default)]
    pub functions: Vec<String>,
    /// Register, from `profile::REGISTERS`.
    #[serde(default)]
    pub register: Vec<String>,
}
/// Bound on generated highlight forms.
pub const FORMS_MAX: usize = 6;
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Supplement {
    Vocabulary(VocabularySupplement),
    Grammar(GrammarSupplement),
}
#[derive(Debug, Serialize)]
pub struct GenerationRequest {
    pub system_prompt: String,
    pub user_json: String,
    pub output_schema: Value,
    pub prompt_digest: String,
    pub schema_digest: String,
    pub input_digest: String,
    pub allowed_fields: Vec<String>,
    pub examples_requested: usize,
}

pub fn build_request(
    doc: &LearningDocument,
    settings: &Effective,
) -> Result<GenerationRequest, String> {
    let registry = linguist_config::Registry::builtin();
    for key in [
        "llm.enabled",
        "llm.prompts.vocabulary",
        "llm.prompts.grammar",
        "learning.examples_min",
        "learning.generated_examples_max",
    ] {
        registry.validate_value(
            key,
            settings
                .values
                .get(key)
                .ok_or("GENERATION_SETTING_MISSING")?,
        )?;
    }
    if settings.values["llm.enabled"] != true {
        return Err("GENERATION_DISABLED".into());
    }
    if validation::validate(doc)
        .iter()
        .any(|issue| issue.code == "DICTIONARY_SENSE_REVIEW")
    {
        return Err("GENERATION_SENSE_SELECTION_REQUIRED".into());
    }
    if !doc.target_language.is_target_supported() {
        return Err("GENERATION_TARGET_UNSUPPORTED".into());
    }
    // ALG-OCR: required OCR and its reviews finish before dependent generation.
    crate::ocr_inspection::generation_ready(doc, settings)?;
    let mut allowed = Vec::new();
    let mut field = |name: &str, value: &str| {
        let managed_name = match name {
            "meaning" => "Meaning",
            "formation" => "Formation",
            "usage" => "Usage",
            "production_prompt" => "ProductionPrompt",
            "spelling_prompt" => "SpellingPrompt",
            "recognition_prompt" => "RecognitionPrompt",
            "exercise_prompt" => "ExercisePrompt",
            "exercise_answer" => "ExerciseAnswer",
            _ => name,
        };
        if value.trim().is_empty() && !doc.edits.contains_key(managed_name) {
            allowed.push(name.to_owned());
        }
    };
    let (kind, prompt_key, prompt_ref, _full_prompt, example_count) = match &doc.content {
        LearningContent::Vocabulary(v) => {
            if v.expression.trim().is_empty() || v.meaning.trim().is_empty() {
                return Err("GENERATION_ACCEPTED_ANSWER_REQUIRED".into());
            }
            field("usage", &v.usage);
            if v.nuance.is_empty() {
                allowed.push("nuance".into());
            }
            if v.collocations.is_empty() {
                allowed.push("collocations".into());
            }
            if v.profile.is_none() {
                allowed.push("domain".into());
            }
            (
                "vocabulary",
                "llm.prompts.vocabulary",
                "builtin:vocabulary-v3",
                system_prompt("vocabulary"),
                v.examples.len(),
            )
        }
        LearningContent::Grammar(g) => {
            if g.pattern.trim().is_empty() || g.use_key.trim().is_empty() {
                return Err("GENERATION_ACCEPTED_UNIT_REQUIRED".into());
            }
            field("meaning", &g.meaning);
            field("formation", &g.formation);
            field("usage", &g.usage);
            field("jlpt", &g.jlpt);
            if doc.requested_tasks.contains(&Task::Application) {
                field("exercise_prompt", &g.exercise_prompt);
                field("exercise_answer", &g.exercise_answer);
            }
            if g.nuance.is_empty() {
                allowed.push("nuance".into());
            }
            if g.forms.is_empty() {
                allowed.push("forms".into());
            }
            if g.profile.is_none() {
                allowed.push("domain".into());
            }
            (
                "grammar",
                "llm.prompts.grammar",
                "builtin:grammar-v3",
                system_prompt("grammar"),
                g.examples.len(),
            )
        }
        // WP-28: the reviewer writes a drill from its source pages; nothing
        // is drafted, so no provider call is spent on it.
        LearningContent::Drill(_) => {
            return Err("GENERATION_DRILL_AUTHORED: a drill is written by its reviewer".into());
        }
    };
    if settings.values[prompt_key] != prompt_ref {
        return Err(
            "CAPABILITY_UNAVAILABLE: pinned custom prompt loading is not implemented".into(),
        );
    }
    let examples_requested = (settings.values["learning.examples_min"].as_u64().unwrap() as usize)
        .saturating_sub(example_count)
        .min(
            settings.values["learning.generated_examples_max"]
                .as_u64()
                .unwrap() as usize,
        );
    if examples_requested > 0 {
        allowed.push("examples".into());
    }
    // Scheduling/history and approval actors are not learning material sent to the model.
    // Raw provider archives (whole dictionary responses and kanji pages) are
    // already in accepted_content as structured facts; sending them again
    // would only exceed the context window.
    const ARCHIVE_ONLY: [&str; 5] = [
        "generated_supplement_v2",
        "jisho_api_v1",
        "wiktionary_definition_v0.8",
        "cambridge_html_v1",
        "jisho_kanji_pages_v2",
    ];
    // Media-candidate receipts and kanji page claims are not learning material
    // (kanji facts are already in accepted_content.kanji_details).
    let evidence: Vec<_> = doc
        .evidence
        .iter()
        .filter(|e| {
            !matches!(
                e.target,
                Some(linguist_core::records::EvidenceTarget::MediaAsset { .. })
            ) && e.field != "kanji"
        })
        .collect();
    // Fields a reviewer decided not to carry over are not learning material.
    let dropped: Vec<(uuid::Uuid, &str)> = doc
        .reviews
        .iter()
        .filter_map(|review| match &review.choice {
            linguist_core::records::ReviewChoice::SourceFieldDropped { source_id, field } => {
                Some((*source_id, field.as_str()))
            }
            _ => None,
        })
        .collect();
    let sources: Vec<_> = doc
        .sources
        .iter()
        .filter(|source| !ARCHIVE_ONLY.contains(&source.kind.as_str()))
        .map(|source| {
            let fields: BTreeMap<_, _> = source
                .fields
                .iter()
                .filter(|(name, _)| !dropped.contains(&(source.id, name.as_str())))
                .collect();
            json!({"id":source.id,"kind":source.kind,"fields":fields,"digest":source.digest})
        })
        .collect();
    // Only exact dictionary entries, without raw provider JSON metadata.
    let mut content = serde_json::to_value(&doc.content).map_err(|e| e.to_string())?;
    if let LearningContent::Vocabulary(v) = &doc.content {
        let exact: Vec<Value> = v
            .dictionary
            .iter()
            .filter(|entry| {
                entry
                    .forms
                    .iter()
                    .chain(&entry.readings)
                    .any(|form| *form == v.expression)
            })
            .map(|entry| {
                let mut entry = entry.clone();
                entry.metadata.retain(|key, _| !key.ends_with("_json"));
                serde_json::to_value(entry).map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?;
        content["body"]["dictionary"] = Value::Array(exact);
    }
    // WP-27: the dictionary's field labels and topic, as domain hints.
    let domain_hints = match &doc.content {
        LearningContent::Vocabulary(v) if allowed.iter().any(|f| f == "domain") => {
            linguist_core::profile::domain_hints(doc.target_language.as_str(), v)
        }
        _ => Vec::new(),
    };
    let user = json!({"schema_version":2,"kind":kind,"domain_hints":domain_hints,"target_language":doc.target_language,"explanation_language":doc.explanation_language,
        "accepted_content":content,"context":doc.context,"sources":sources,"regions":doc.regions,"evidence":evidence,
        "allowed_fields":allowed,"examples_requested":examples_requested});
    let cjk = matches!(
        doc.target_language.as_str().split('-').next(),
        Some("ja" | "zh" | "ko")
    );
    let translated = doc.target_language.as_str().split('-').next()
        != doc.explanation_language.as_str().split('-').next();
    let output_schema = constrained_schema(kind, &allowed, examples_requested, cjk, translated)?;
    let prompt = request_prompt(kind, allowed.iter().any(|f| f == "domain"));
    Ok(GenerationRequest {
        system_prompt: prompt.into(),
        user_json: String::from_utf8(canonical::bytes(&user).map_err(|e| e.to_string())?)
            .map_err(|_| "GENERATION_ENCODING")?,
        prompt_digest: canonical::asset_digest(prompt.as_bytes()),
        schema_digest: canonical::digest("generation-schema-v2", &output_schema)
            .map_err(|e| e.to_string())?,
        input_digest: doc.semantic_digest().map_err(|e| e.to_string())?,
        output_schema,
        allowed_fields: allowed,
        examples_requested,
    })
}

/// The supplement schema narrowed to this request: only the document's kind,
/// fields that are not allowed must be empty, and at most `examples` new
/// examples. Constrained decoding then cannot produce output that
/// `validate_output` must reject; validation still runs on every reply.
fn constrained_schema(
    kind: &str,
    allowed: &[String],
    examples: usize,
    cjk: bool,
    translated: bool,
) -> Result<Value, String> {
    let mut schema =
        serde_json::to_value(schema_for!(Supplement)).map_err(|_| "GENERATION_SCHEMA_INVALID")?;
    let branch = schema["oneOf"]
        .as_array()
        .and_then(|branches| {
            branches
                .iter()
                .find(|b| b["properties"]["kind"]["const"] == kind)
                .cloned()
        })
        .ok_or("GENERATION_SCHEMA_INVALID")?;
    schema["oneOf"] = json!([branch]);
    let definition = if kind == "vocabulary" {
        "VocabularySupplement"
    } else {
        "GrammarSupplement"
    };
    let properties = schema["$defs"][definition]["properties"]
        .as_object_mut()
        .ok_or("GENERATION_SCHEMA_INVALID")?;
    // Fields with a serde default are still required: strict structured
    // output wants every property listed.
    let names: Vec<Value> = properties.keys().map(|name| json!(name)).collect();
    for (name, property) in properties.iter_mut() {
        if name == "examples" {
            // Requested examples are required: a model left free returns none.
            property["minItems"] = json!(examples);
            property["maxItems"] = json!(examples);
        } else if name == "nuance" || name == "collocations" || name == "forms" {
            let max = if !allowed.iter().any(|field| field == name) {
                0
            } else if name == "nuance" {
                NUANCE_MAX
            } else if name == "forms" {
                FORMS_MAX
            } else {
                COLLOCATIONS_MAX
            };
            property["maxItems"] = json!(max);
        } else if name == "domains_secondary" || name == "functions" || name == "register" {
            // Paths are checked on merge, not enumerated here: 459 leaves
            // twice would pass the structured-output enum limits.
            let max = if !allowed.iter().any(|field| field == "domain") {
                0
            } else if name == "functions" {
                linguist_core::profile::FUNCTIONS_MAX
            } else if name == "register" {
                property["items"]["enum"] = json!(linguist_core::profile::REGISTERS);
                linguist_core::profile::REGISTER_MAX
            } else {
                linguist_core::profile::SECONDARY_MAX
            };
            property["maxItems"] = json!(max);
        } else if name == "connotation" || name == "transitivity_partner" {
            // Judged with the domain, in the same call.
            if !allowed.iter().any(|field| field == "domain") {
                property["enum"] = json!([""]);
            } else if name == "connotation" {
                let mut values = vec![""];
                values.extend(linguist_core::profile::CONNOTATIONS);
                property["enum"] = json!(values);
            }
        } else if !allowed.iter().any(|field| field == name) {
            property["enum"] = json!([""]);
        }
    }
    schema["$defs"][definition]["required"] = Value::Array(names);
    // The other kind's definition is unused, and its defaulted fields are not
    // listed as required: Codex validates every definition and refused the
    // whole schema ("required must include declared property domain").
    let other = if kind == "vocabulary" {
        "GrammarSupplement"
    } else {
        "VocabularySupplement"
    };
    if let Some(defs) = schema["$defs"].as_object_mut() {
        defs.remove(other);
    }
    // An example is never empty, and on a Japanese, Chinese or Korean card its
    // sentence carries the target script: a model left free echoed the schema's
    // own placeholder (`x = x`). `x-script` is turned into a `pattern` for the
    // agents that enforce one (`agents::agent_schema`).
    if let Some(example) = schema["$defs"]["GeneratedExample"]["properties"].as_object_mut() {
        // A monolingual card has no translation: demanding one made a model
        // pad it with junk (`/final`, `,`), so only a translated card needs it.
        for field in ["sentence", "translation"] {
            if field == "translation" && !translated {
                continue;
            }
            if let Some(property) = example.get_mut(field) {
                property["minLength"] = json!(1);
            }
        }
        if cjk && let Some(property) = example.get_mut("sentence") {
            property["x-script"] = json!("cjk");
        }
    }
    Ok(schema)
}

pub fn parse_output(bytes: &[u8], max_bytes: u64, max_chars: usize) -> Result<Supplement, String> {
    if !(1..=100 * 1024 * 1024).contains(&max_bytes) || !(1..=1000000).contains(&max_chars) {
        return Err("GENERATION_INVALID_LIMITS".into());
    }
    if bytes.len() as u64 > max_bytes {
        return Err("GENERATION_OUTPUT_LIMIT".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "GENERATION_OUTPUT_ENCODING")?;
    if text.chars().take(max_chars + 1).count() > max_chars {
        return Err("GENERATION_OUTPUT_LIMIT".into());
    }
    canonical::parse(bytes).map_err(|_| "GENERATION_OUTPUT_SCHEMA_INVALID".into())
}

/// More than half of the letters are kana or CJK ideographs (a few quoted
/// words such as する or を in an English sentence are fine).
fn mostly_cjk(text: &str) -> bool {
    let letters: Vec<char> = text.chars().filter(|c| c.is_alphabetic()).collect();
    let cjk = letters
        .iter()
        .filter(|c| {
            matches!(**c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}' | '\u{ac00}'..='\u{d7af}')
        })
        .count();
    cjk * 2 > letters.len()
}

/// Validate a supplement against the exact document/request before any future merge.
pub fn validate_output(
    doc: &LearningDocument,
    request: &GenerationRequest,
    bytes: &[u8],
    max_bytes: u64,
    max_chars: usize,
) -> Result<Supplement, String> {
    if doc.semantic_digest().map_err(|e| e.to_string())? != request.input_digest {
        return Err("GENERATION_INPUT_CONFLICT".into());
    }
    let output = parse_output(bytes, max_bytes, max_chars)?;
    let (fields, examples): (Vec<(&str, &str)>, _) = match (&doc.content, &output) {
        (LearningContent::Vocabulary(vocab), Supplement::Vocabulary(v)) => {
            let allowed = |name: &str| request.allowed_fields.iter().any(|field| field == name);
            if (!v.nuance.is_empty() && !allowed("nuance"))
                || (!v.collocations.is_empty() && !allowed("collocations"))
                || v.nuance.len() > NUANCE_MAX
                || v.collocations.len() > COLLOCATIONS_MAX
                || (!allowed("domain")
                    && !(v.domains_secondary.is_empty()
                        && v.connotation.is_empty()
                        && v.transitivity_partner.is_empty()))
            {
                return Err("GENERATION_FIELD_NOT_ALLOWED".into());
            }
            if v.nuance
                .iter()
                .any(|c| c.expression.trim().is_empty() || c.difference.trim().is_empty())
                || v.collocations.iter().any(|c| c.phrase.trim().is_empty())
            {
                return Err("GENERATION_INCOMPLETE_ENTRY".into());
            }
            // A gloss in another language than the phrase's must translate it,
            // not repeat it (迷惑がかかる状況 (迷惑がかかる状況)).
            let bilingual = doc.target_language.as_str().split('-').next()
                != doc.explanation_language.as_str().split('-').next();
            let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            if bilingual
                && v.collocations
                    .iter()
                    .any(|c| !c.gloss.trim().is_empty() && squash(&c.gloss) == squash(&c.phrase))
            {
                return Err("GENERATION_GLOSS_UNTRANSLATED".into());
            }
            // An example is a sentence, not one of the collocations again
            // (血液の流れ as both).
            // Nor the bare word (白菜 drew the example 白菜 / "napa cabbage").
            if v.examples.iter().any(|e| {
                let sentence = squash(e.sentence.trim_end_matches(['。', '.', '！', '？']));
                sentence == squash(&vocab.expression)
                    || v.collocations.iter().any(|c| squash(&c.phrase) == sentence)
            }) {
                return Err("GENERATION_EXAMPLE_NOT_SENTENCE".into());
            }
            (
                vec![("usage", &v.usage), ("domain", &v.domain)],
                &v.examples,
            )
        }
        (LearningContent::Grammar(_), Supplement::Grammar(g)) => {
            let allowed = |name: &str| request.allowed_fields.iter().any(|field| field == name);
            if (!g.nuance.is_empty() && !allowed("nuance"))
                || (!g.forms.is_empty() && !allowed("forms"))
                || g.nuance.len() > NUANCE_MAX
                || g.forms.len() > FORMS_MAX
                || (!allowed("domain")
                    && !(g.domains_secondary.is_empty()
                        && g.functions.is_empty()
                        && g.register.is_empty()))
            {
                return Err("GENERATION_FIELD_NOT_ALLOWED".into());
            }
            if g.nuance
                .iter()
                .any(|c| c.expression.trim().is_empty() || c.difference.trim().is_empty())
                || g.forms.iter().any(|form| form.trim().is_empty())
            {
                return Err("GENERATION_INCOMPLETE_ENTRY".into());
            }
            if !matches!(g.jlpt.as_str(), "" | "n5" | "n4" | "n3" | "n2" | "n1") {
                return Err("GENERATION_JLPT_INVALID".into());
            }
            (
                vec![
                    ("meaning", &g.meaning),
                    ("formation", &g.formation),
                    ("usage", &g.usage),
                    ("exercise_prompt", &g.exercise_prompt),
                    ("exercise_answer", &g.exercise_answer),
                    ("jlpt", &g.jlpt),
                    ("domain", &g.domain),
                ],
                &g.examples,
            )
        }
        _ => return Err("GENERATION_KIND_CONFLICT".into()),
    };
    for (name, value) in fields {
        if !value.is_empty() && !request.allowed_fields.iter().any(|field| field == name) {
            return Err("GENERATION_FIELD_NOT_ALLOWED".into());
        }
    }
    if examples.len() > request.examples_requested
        || (!examples.is_empty()
            && !request
                .allowed_fields
                .iter()
                .any(|field| field == "examples"))
    {
        return Err("GENERATION_EXAMPLE_LIMIT".into());
    }
    let translation_required = doc.target_language.as_str().split('-').next()
        != doc.explanation_language.as_str().split('-').next();
    // Explanations are written in the explanation language: a usage note in
    // Japanese on an English card (殺す, 笑う) is refused and drafted again.
    let explaining = match &output {
        Supplement::Vocabulary(v) => [v.usage.as_str()]
            .into_iter()
            .chain(v.nuance.iter().map(|n| n.difference.as_str()))
            .chain(v.collocations.iter().map(|c| c.gloss.as_str()))
            .chain(v.examples.iter().map(|e| e.translation.as_str()))
            .collect::<Vec<_>>(),
        Supplement::Grammar(g) => [g.meaning.as_str(), g.usage.as_str()]
            .into_iter()
            .chain(g.nuance.iter().map(|n| n.difference.as_str()))
            .chain(g.examples.iter().map(|e| e.translation.as_str()))
            .collect(),
    };
    if translation_required
        && !matches!(
            doc.explanation_language.as_str().split('-').next(),
            Some("ja" | "zh" | "ko")
        )
        && explaining.iter().any(|text| mostly_cjk(text))
    {
        return Err("GENERATION_EXPLANATION_LANGUAGE".into());
    }
    // The prompt's own wording is no explanation ("…, while the accepted
    // expression can refer…", "less honorific than the expression", 全く〜ない:
    // "as in the authored example describing a new plan", 気味: "the source
    // notes that it is less common in speech"): the learner sees the card,
    // not the request. A vocabulary card has no other "expression"
    // to refer to.
    let vocabulary = matches!(output, Supplement::Vocabulary(_));
    // A word that means a facial or eye expression is explained with "the
    // expression" in plain English (目つき, "expression (of the eyes)": "the
    // expression in her eyes" failed three drafts, WP-24 1998).
    let means_expression = matches!(&doc.content, LearningContent::Vocabulary(v)
        if v.meaning.to_lowercase().contains("expression"));
    if explaining.iter().any(|text| {
        let text = text.to_lowercase();
        [
            "accepted expression",
            "accepted pattern",
            "authored",
            "source meaning",
            "the source notes",
            "the source says",
            "the source states",
            "according to the source",
        ]
        .iter()
        .any(|wording| text.contains(wording))
            || (vocabulary && !means_expression && text.contains("the expression"))
    }) {
        return Err("GENERATION_PROMPT_WORDING".into());
    }
    // An example is a sentence in the target language (立ち上がる drew
    // `x = x` from gpt-6-luna): a Japanese, Chinese or Korean card needs a
    // sentence with its own script in it (loanwords in Latin letters, as in
    // LINEでやり取りする, are fine).
    let cjk = |c: char| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff66}'..='\u{ff9f}' | '\u{ac00}'..='\u{d7af}');
    if matches!(
        doc.target_language.as_str().split('-').next(),
        Some("ja" | "zh" | "ko")
    ) && examples
        .iter()
        .any(|example| !example.sentence.trim().is_empty() && !example.sentence.chars().any(cjk))
    {
        return Err("GENERATION_EXAMPLE_LANGUAGE".into());
    }
    // A long run of Latin letters and digits in such a sentence is model
    // noise, not a loanword (WP-24, 1477: ちやほや drew
    // `xabc3141592653589793…xabc その子をちやほやしすぎないで。`).
    // Spaced English filler is noise as well (WP-24 2065: 舌禍 drew 2,000
    // characters of "a test sentence … repeated repeated …" ahead of one
    // Japanese sentence): more than 20 Latin letters that outnumber the
    // sentence's own script.
    let noise = |sentence: &str| {
        let latin = sentence.chars().filter(|c| c.is_ascii_alphabetic()).count();
        if latin > 20 && latin > sentence.chars().filter(|c| cjk(*c)).count() {
            return true;
        }
        let mut run = 0;
        sentence.chars().any(|c| {
            run = if c.is_ascii_alphanumeric() {
                run + 1
            } else {
                0
            };
            run >= 20
        })
    };
    if matches!(
        doc.target_language.as_str().split('-').next(),
        Some("ja" | "zh" | "ko")
    ) && examples.iter().any(|example| noise(&example.sentence))
    {
        return Err("GENERATION_EXAMPLE_LANGUAGE".into());
    }
    // A word of eight or more characters with digits between letters is a
    // placeholder, not language (WP-24 2435: 視聴 drew `x123tstsent Sentence
    // 1 視聴` = `x123tsttrans Translation 1` from gpt-6.1-sol, short enough
    // to pass the filler rule above); a model name ending in digits
    // (iPhone15) is not. Checked in sentences and translations alike.
    let placeholder = |text: &str| {
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| {
                let first_digit = word.find(|c: char| c.is_ascii_digit());
                let last_digit = word.rfind(|c: char| c.is_ascii_digit());
                word.len() >= 8
                    && first_digit.zip(last_digit).is_some_and(|(first, last)| {
                        word[..first].chars().any(|c| c.is_ascii_alphabetic())
                            && word[last + 1..].chars().any(|c| c.is_ascii_alphabetic())
                    })
            })
    };
    if examples
        .iter()
        .any(|example| placeholder(&example.sentence) || placeholder(&example.translation))
    {
        return Err("GENERATION_EXAMPLE_LANGUAGE".into());
    }
    // Hangul on a Japanese card is a model slip (決して: 絶대로 for 絶対に, a
    // gemma4:12b draft): nothing a Japanese card shows is written in it.
    let hangul = |c: char| matches!(c, '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}' | '\u{ac00}'..='\u{d7af}');
    if doc.target_language.as_str().split('-').next() == Some("ja")
        && doc.explanation_language.as_str().split('-').next() != Some("ko")
        && serde_json::to_string(&output)
            .map_err(|e| e.to_string())?
            .chars()
            .any(hangul)
    {
        return Err("GENERATION_SCRIPT_MIXED".into());
    }
    // A collocation's gloss translates the phrase, not an example (整う got
    // "All the necessary preparations are complete." as a gloss), and two
    // different phrases never share one gloss (血脈が通う and 血脈を流れる
    // both drew "blood vessel", 多彩な色 and 多彩な色彩 both "colorful":
    // the gloss named the word, not the phrase).
    // The refusal names the phrase and its gloss: 夜更け (447) failed three
    // drafts with the bare code, and nothing showed what was refused.
    let refused = |c: &GeneratedCollocation| {
        format!(
            "GENERATION_COLLOCATION_GLOSS: {} \"{}\"",
            c.phrase.trim(),
            c.gloss.trim()
        )
    };
    if let Supplement::Vocabulary(v) = &output
        && let Some((_, c)) = v.collocations.iter().enumerate().find(|(i, c)| {
            let gloss = c.gloss.trim().to_lowercase();
            !gloss.is_empty()
                && (v
                    .examples
                    .iter()
                    .any(|e| e.translation.trim().to_lowercase() == gloss)
                    || v.collocations[..*i].iter().any(|o| {
                        o.gloss.trim().to_lowercase() == gloss && o.phrase.trim() != c.phrase.trim()
                    }))
        })
    {
        return Err(refused(c));
    }
    // A する-verb phrase that goes on to a noun is a noun modified by the
    // verb (リセットする機械, "a machine that resets"); glossed "to reset a
    // machine" it was meant as the verb's object, which Japanese writes
    // 機械をリセットする (WP-24: リセット, 拡大解釈).
    if let (Supplement::Vocabulary(v), LearningContent::Vocabulary(vocab)) = (&output, &doc.content)
        && doc.target_language.as_str().split('-').next() == Some("ja")
        && let Some(c) = v.collocations.iter().find(|c| {
            c.phrase
                .trim()
                .strip_prefix(vocab.expression.trim())
                .and_then(|rest| rest.strip_prefix("する"))
                .is_some_and(|noun| !noun.is_empty())
                && verb_gloss(&c.gloss)
        })
    {
        return Err(refused(c));
    }
    // A longer phrase is no gloss of the word alone: インスタントラーメンを食べる
    // glossed "instant ramen" names the word, not the phrase (WP-24). Only
    // the first meaning: a later, narrower one is what a compound adds
    // (385: バス乗り場 "bus stop" for 乗り場 "place for boarding vehicles;
    // bus stop; ..." was refused three times).
    if let (Supplement::Vocabulary(v), LearningContent::Vocabulary(vocab)) = (&output, &doc.content)
        && let Some(first) = vocab
            .meaning
            .split([';', '；'])
            .map(|m| m.trim().to_lowercase())
            .find(|m| !m.is_empty())
        && let Some(c) = v.collocations.iter().find(|c| {
            c.phrase.trim() != vocab.expression.trim() && c.gloss.trim().to_lowercase() == first
        })
    {
        return Err(refused(c));
    }
    // A phrase ending in kanji or katakana is a noun phrase (計算ミス, 入力ミス):
    // a gloss "to make a mistake in calculation" translates a verb it does
    // not hold (WP-24: ミス).
    if let Supplement::Vocabulary(v) = &output
        && doc.target_language.as_str().split('-').next() == Some("ja")
        && let Some(c) = v.collocations.iter().find(|c| {
            c.phrase.trim().chars().last().is_some_and(|last| {
                matches!(last, '\u{30a1}'..='\u{30fa}' | '\u{30fc}' | '\u{4e00}'..='\u{9fff}')
            }) && verb_gloss(&c.gloss)
        })
    {
        return Err(refused(c));
    }
    if examples.iter().any(|example| {
        example.sentence.trim().is_empty()
            || (translation_required && example.translation.trim().is_empty())
    }) {
        return Err("GENERATION_INCOMPLETE_EXAMPLE".into());
    }
    Ok(output)
}

/// A gloss that reads as an English verb ("to make a mistake"). "to" before
/// a determiner is a preposition: ある程度 "to some extent" names no verb
/// (WP-24 3647: refused three drafts).
fn verb_gloss(gloss: &str) -> bool {
    let gloss = gloss.trim().to_lowercase();
    let Some(rest) = gloss.strip_prefix("to ") else {
        return false;
    };
    let next = rest.split_whitespace().next().unwrap_or_default();
    !matches!(
        next,
        "some"
            | "a"
            | "an"
            | "the"
            | "what"
            | "this"
            | "that"
            | "such"
            | "any"
            | "no"
            | "each"
            | "every"
            | "all"
            | "my"
            | "your"
            | "his"
            | "her"
            | "its"
            | "our"
            | "their"
            | "one's"
            | "someone's"
    )
}

/// Refusals that concern only a draft's examples.
const EXAMPLE_FAULTS: [&str; 4] = [
    "GENERATION_EXAMPLE_LANGUAGE",
    "GENERATION_INCOMPLETE_EXAMPLE",
    "GENERATION_EXAMPLE_NOT_SENTENCE",
    "GENERATION_SCRIPT_MIXED",
];

/// Stage an immutable child document; callers must prove installed model capabilities separately.
/// Never mutates the parent or publishes assets/state/Anki effects.
pub fn merge_output(
    doc: &LearningDocument,
    settings: &Effective,
    request: &GenerationRequest,
    bytes: &[u8],
    model: &ModelIdentity,
) -> Result<GeneratedDraft, String> {
    merge_checked_output(doc, settings, request, bytes, model, None, true)
}

/// Parse the provider envelope again at the trust boundary, then validate its supplement.
/// This creates a reviewable draft, not proof of prompt fit or permission to apply.
pub fn merge_ollama_response(
    doc: &LearningDocument,
    settings: &Effective,
    request: &GenerationRequest,
    response: &[u8],
    model: &ModelIdentity,
) -> Result<GeneratedDraft, String> {
    let completion = crate::ollama::parse_completion(response, settings)?;
    merge_checked_output(
        doc,
        settings,
        request,
        completion.content.as_bytes(),
        model,
        Some(&completion),
        true,
    )
}

/// A draft from an external provider (agent or API): the same validation as a
/// local draft, with the provider's identity and exact response archived and
/// `GENERATION_ENGINE_EXTERNAL` (warning) instead of the engine certification.
pub fn merge_external_response(
    doc: &LearningDocument,
    settings: &Effective,
    request: &GenerationRequest,
    external: &crate::agents::External,
) -> Result<GeneratedDraft, String> {
    let identity = canonical::bytes(&external.identity).map_err(|e| e.to_string())?;
    let model = ModelIdentity {
        name: format!(
            "{}:{}",
            external.provider.name(),
            external.identity["model"].as_str().unwrap_or("default")
        ),
        digest: format!("sha256:{}", canonical::asset_digest(&identity)),
    };
    let mut draft = merge_checked_output(
        doc,
        settings,
        request,
        external.content.as_bytes(),
        &model,
        None,
        false,
    )?;
    let source = draft
        .document
        .sources
        .last_mut()
        .ok_or("GENERATION_ARCHIVE_MISSING")?;
    source.fields.insert(
        "engine_identity".into(),
        String::from_utf8(identity).map_err(|_| "GENERATION_ENCODING")?,
    );
    source.fields.insert(
        "provider_response".into(),
        String::from_utf8_lossy(&external.raw).into_owned(),
    );
    let manifest = canonical::bytes(&source.fields).map_err(|_| "GENERATION_ENCODING")?;
    if manifest.len() > 100 * 1024 * 1024 {
        return Err("GENERATION_ARCHIVE_LIMIT".into());
    }
    let digest = canonical::asset_digest(&manifest);
    draft.assets.remove(&source.digest);
    draft.assets.insert(digest.clone(), manifest);
    draft
        .assets
        .insert(canonical::asset_digest(&external.raw), external.raw.clone());
    source.digest = digest.clone();
    let source_id = source.id;
    let fields = source.fields.clone();
    let archive = draft
        .document
        .archives
        .last_mut()
        .filter(|archive| archive.source_id == source_id)
        .ok_or("GENERATION_ARCHIVE_MISSING")?;
    archive.digest = digest;
    archive.original_fields = fields;
    archive.asset_digests = draft.assets.keys().cloned().collect();
    let mut issue = validation::Issue::new(
        "GENERATION_ENGINE_EXTERNAL",
        validation::Severity::Warning,
        None,
        format!(
            "Generated by {}, an external provider; it is not a certified local engine. Review every generated fact.",
            external.describe()
        ),
    );
    issue.stage = "generation".into();
    issue.source_refs = vec![source_id.to_string()];
    draft.document.issues.push(issue);
    Ok(draft)
}

#[allow(clippy::too_many_arguments)]
/// A reply's judged profile (WP-27), kept only when its primary domain is a
/// `domains-v1` leaf. Unknown or repeated secondary paths and functions are
/// dropped, not refused: a slip costs no draft, and a note without a profile
/// is found and filled later.
pub(crate) fn judged(
    domain: String,
    secondary: Vec<String>,
    functions: Vec<String>,
    grammar: bool,
) -> Option<linguist_core::document::JudgedProfile> {
    use linguist_core::profile::{FUNCTIONS_MAX, SECONDARY_MAX, TAXONOMY, taxonomy};
    let taxonomy = taxonomy();
    let domain = domain.trim().to_owned();
    if !taxonomy.leaves.contains(&domain) {
        return None;
    }
    let mut seen = vec![domain.clone()];
    let secondary = secondary
        .into_iter()
        .map(|path| path.trim().to_owned())
        .filter(|path| {
            let new = taxonomy.leaves.contains(path) && !seen.contains(path);
            if new {
                seen.push(path.clone());
            }
            new
        })
        .take(SECONDARY_MAX)
        .collect();
    let mut functions: Vec<String> = functions
        .into_iter()
        .map(|function| function.trim().to_owned())
        .filter(|function| grammar && taxonomy.functions.contains(function))
        .collect();
    functions.dedup();
    functions.truncate(FUNCTIONS_MAX);
    Some(linguist_core::document::JudgedProfile {
        taxonomy: TAXONOMY.into(),
        domain,
        secondary,
        functions,
        ..Default::default()
    })
}

/// The judged facts that come with the domain: a grammar register, a word's
/// connotation and a verb's transitivity partner. Anything outside the
/// closed lists, or a partner that fails `partner_problem`, is dropped.
pub(crate) fn judged_extras(
    profile: &mut linguist_core::document::JudgedProfile,
    register: Vec<String>,
    connotation: String,
    partner: Option<(&LearningDocument, &linguist_core::Vocabulary, String)>,
) {
    use linguist_core::profile::{CONNOTATIONS, REGISTER_MAX, REGISTERS};
    for r in register.into_iter().map(|r| r.trim().to_owned()) {
        if REGISTERS.contains(&r.as_str()) && !profile.register.contains(&r) {
            profile.register.push(r);
        }
    }
    profile.register.truncate(REGISTER_MAX);
    let connotation = connotation.trim();
    if CONNOTATIONS.contains(&connotation) {
        profile.connotation = connotation.to_owned();
    }
    if let Some((doc, v, partner)) = partner
        && doc.target_language.as_str().starts_with("ja")
        && !partner.trim().is_empty()
    {
        let derived = linguist_core::profile::vocabulary(doc.target_language.as_str(), v);
        let transitivity = ["transitive", "intransitive"]
            .into_iter()
            .find(|t| derived.subclasses.contains(t));
        let word = linguist_core::review::dictionary_form(v);
        if linguist_core::profile::partner_problem(&word, transitivity, &partner).is_none() {
            profile.partner = partner.trim().to_owned();
        }
    }
}

fn merge_checked_output(
    doc: &LearningDocument,
    settings: &Effective,
    request: &GenerationRequest,
    bytes: &[u8],
    model: &ModelIdentity,
    completion: Option<&crate::ollama::Completion>,
    local: bool,
) -> Result<GeneratedDraft, String> {
    let expected = build_request(doc, settings)?;
    if canonical::bytes(&expected).map_err(|e| e.to_string())?
        != canonical::bytes(request).map_err(|e| e.to_string())?
    {
        return Err("GENERATION_REQUEST_CONFLICT".into());
    }
    if local
        && settings.values.get("llm.model").and_then(Value::as_str) != Some(model.name.as_str())
        || model.digest.len() != 71
        || !model.digest.starts_with("sha256:")
        || !model.digest[7..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("GENERATION_MODEL_IDENTITY_INVALID".into());
    }
    let registry = linguist_config::Registry::builtin();
    for key in ["network.max_response_mb", "input.max_record_chars"] {
        registry.validate_value(
            key,
            settings
                .values
                .get(key)
                .ok_or("GENERATION_SETTING_MISSING")?,
        )?;
    }
    let max_bytes = settings.values["network.max_response_mb"].as_u64().unwrap() * 1024 * 1024;
    let max_chars = settings.values["input.max_record_chars"].as_u64().unwrap() as usize;
    // A full vocabulary draft whose only fault is its examples keeps its other
    // fields; the examples are asked for alone in the next round (WP-24:
    // Codex wrote {"sentence": "translation"} in about a third of full drafts
    // and in none of the examples-only ones).
    let output = match validate_output(doc, request, bytes, max_bytes, max_chars) {
        Err(error) if EXAMPLE_FAULTS.contains(&error.as_str()) && full_draft(request) => {
            let mut value: Value = serde_json::from_slice(bytes).map_err(|_| error.clone())?;
            if value["kind"] != "vocabulary" {
                return Err(error);
            }
            value["body"]["examples"] = json!([]);
            let without = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
            validate_output(doc, request, &without, max_bytes, max_chars).map_err(|_| error)?
        }
        result => result?,
    };
    let mut child = doc.clone();
    let source_id = uuid::Uuid::new_v4();
    let mut claims = Vec::new();
    let mut set = |name: &str, current: &mut String, value: String| -> Result<(), String> {
        if !value.is_empty() {
            if !current.trim().is_empty() {
                return Err("GENERATION_AUTHORED_FIELD_CONFLICT".into());
            }
            *current = value.clone();
            claims.push((name.to_owned(), value));
        }
        Ok(())
    };
    // A translation or gloss that only repeats the target text carries no
    // meaning (monolingual cards); keep it empty instead.
    let mut output = output;
    let monolingual = doc.target_language.as_str().split('-').next()
        == doc.explanation_language.as_str().split('-').next();
    let bare = |text: &str| {
        let text = text.trim().to_lowercase();
        ["a ", "an ", "the ", "to "]
            .iter()
            .find_map(|article| text.strip_prefix(article).map(str::to_owned))
            .unwrap_or(text)
    };
    // Padding without a letter or digit (`/final`, `,`) is no translation either.
    let echo = |a: &str, b: &str| {
        monolingual && (bare(a) == bare(b) || !a.chars().any(char::is_alphanumeric))
    };
    match &mut output {
        Supplement::Vocabulary(s) => {
            for example in &mut s.examples {
                if echo(&example.translation, &example.sentence) {
                    example.translation.clear();
                }
            }
            for collocation in &mut s.collocations {
                if echo(&collocation.gloss, &collocation.phrase) {
                    collocation.gloss.clear();
                }
            }
        }
        Supplement::Grammar(s) => {
            for example in &mut s.examples {
                if echo(&example.translation, &example.sentence) {
                    example.translation.clear();
                }
            }
        }
    }
    let new_examples = match (&mut child.content, output) {
        (LearningContent::Vocabulary(v), Supplement::Vocabulary(s)) => {
            set("usage", &mut v.usage, s.usage)?;
            if !s.nuance.is_empty() {
                if !v.nuance.is_empty() {
                    return Err("GENERATION_AUTHORED_FIELD_CONFLICT".into());
                }
                // A word is never its own near-synonym; such contrasts are dropped.
                let own: String = v.expression.split_whitespace().collect();
                v.nuance = s
                    .nuance
                    .into_iter()
                    .filter(|c| c.expression.split_whitespace().collect::<String>() != own)
                    .map(|c| linguist_core::document::Contrast {
                        expression: c.expression,
                        difference: c.difference,
                    })
                    .collect();
                if !v.nuance.is_empty() {
                    claims.push((
                        "nuance".into(),
                        serde_json::to_string(&v.nuance).map_err(|_| "GENERATION_ENCODING")?,
                    ));
                }
            }
            if !s.collocations.is_empty() {
                if !v.collocations.is_empty() {
                    return Err("GENERATION_AUTHORED_FIELD_CONFLICT".into());
                }
                v.collocations = s
                    .collocations
                    .into_iter()
                    .map(|c| linguist_core::document::Collocation {
                        phrase: c.phrase,
                        gloss: c.gloss,
                    })
                    .collect();
                claims.push((
                    "collocations".into(),
                    serde_json::to_string(&v.collocations).map_err(|_| "GENERATION_ENCODING")?,
                ));
            }
            if let Some(mut profile) = judged(s.domain, s.domains_secondary, vec![], false) {
                let before = v.clone();
                judged_extras(
                    &mut profile,
                    vec![],
                    s.connotation,
                    Some((doc, &before, s.transitivity_partner)),
                );
                if v.profile.is_some() {
                    return Err("GENERATION_AUTHORED_FIELD_CONFLICT".into());
                }
                claims.push((
                    "profile".into(),
                    serde_json::to_string(&profile).map_err(|_| "GENERATION_ENCODING")?,
                ));
                v.profile = Some(profile);
            }
            s.examples
        }
        (LearningContent::Grammar(g), Supplement::Grammar(s)) => {
            set("meaning", &mut g.meaning, s.meaning)?;
            set("formation", &mut g.formation, s.formation)?;
            set("usage", &mut g.usage, s.usage)?;
            set("exercise_prompt", &mut g.exercise_prompt, s.exercise_prompt)?;
            set("exercise_answer", &mut g.exercise_answer, s.exercise_answer)?;
            set("jlpt", &mut g.jlpt, s.jlpt)?;
            if !s.nuance.is_empty() {
                if !g.nuance.is_empty() {
                    return Err("GENERATION_AUTHORED_FIELD_CONFLICT".into());
                }
                // A pattern is never its own near-synonym, whatever its 〜 spelling.
                let bare = |text: &str| -> String {
                    text.chars()
                        .filter(|c| !c.is_whitespace() && !matches!(c, '〜' | '～' | '~'))
                        .collect()
                };
                let own = bare(&g.pattern);
                g.nuance = s
                    .nuance
                    .into_iter()
                    .filter(|c| bare(&c.expression) != own)
                    .map(|c| linguist_core::document::Contrast {
                        expression: c.expression,
                        difference: c.difference,
                    })
                    .collect();
                if !g.nuance.is_empty() {
                    claims.push((
                        "nuance".into(),
                        serde_json::to_string(&g.nuance).map_err(|_| "GENERATION_ENCODING")?,
                    ));
                }
            }
            if !s.forms.is_empty() {
                if !g.forms.is_empty() {
                    return Err("GENERATION_AUTHORED_FIELD_CONFLICT".into());
                }
                // Forms are sentence text: no 〜 placeholder.
                g.forms = s
                    .forms
                    .into_iter()
                    .map(|f| f.trim().trim_matches(['〜', '～', '~']).trim().to_owned())
                    .filter(|f| !f.is_empty())
                    .collect();
                claims.push((
                    "forms".into(),
                    serde_json::to_string(&g.forms).map_err(|_| "GENERATION_ENCODING")?,
                ));
            }
            if let Some(mut profile) = judged(s.domain, s.domains_secondary, s.functions, true) {
                judged_extras(&mut profile, s.register, String::new(), None);
                if g.profile.is_some() {
                    return Err("GENERATION_AUTHORED_FIELD_CONFLICT".into());
                }
                claims.push((
                    "profile".into(),
                    serde_json::to_string(&profile).map_err(|_| "GENERATION_ENCODING")?,
                ));
                g.profile = Some(profile);
            }
            s.examples
        }
        _ => return Err("GENERATION_KIND_CONFLICT".into()),
    };
    let examples = match &mut child.content {
        LearningContent::Vocabulary(v) => &mut v.examples,
        LearningContent::Grammar(g) => &mut g.examples,
        LearningContent::Drill(_) => return Err("GENERATION_KIND_CONFLICT".into()),
    };
    for example in new_examples {
        if examples
            .iter()
            .any(|old| old.sentence == example.sentence && old.translation == example.translation)
        {
            continue;
        }
        let id = uuid::Uuid::new_v4();
        child.evidence.push(linguist_core::records::Evidence {
            id,
            field: "examples".into(),
            provenance: Provenance::Generated,
            source_id: Some(source_id),
            region_id: None,
            target: Some(linguist_core::records::EvidenceTarget::Example {
                index: examples.len(),
            }),
            source_span: None,
            language: child.target_language.clone(),
            claim: serde_json::to_string(&example).map_err(|_| "GENERATION_ENCODING")?,
            source_url: None,
            ambiguous: false,
        });
        examples.push(Example {
            sentence: example.sentence,
            translation: example.translation,
            provenance: Provenance::Generated,
            evidence_ids: vec![id],
        });
    }
    for (field, claim) in claims {
        let target = (field == "formation")
            .then_some(linguist_core::records::EvidenceTarget::GrammarFormation);
        child.evidence.push(linguist_core::records::Evidence {
            id: uuid::Uuid::new_v4(),
            field,
            provenance: Provenance::Generated,
            source_id: Some(source_id),
            region_id: None,
            target,
            source_span: None,
            language: child.explanation_language.clone(),
            claim,
            source_url: None,
            ambiguous: false,
        });
    }
    let raw = std::str::from_utf8(bytes).map_err(|_| "GENERATION_OUTPUT_ENCODING")?;
    let parameters: BTreeMap<_, _> = settings
        .values
        .iter()
        .filter(|(key, _)| key.starts_with("llm.") || key.starts_with("learning."))
        .collect();
    let mut fields = BTreeMap::from([
        ("provider_output".into(), raw.into()),
        (
            "request".into(),
            String::from_utf8(canonical::bytes(request).map_err(|e| e.to_string())?)
                .map_err(|_| "GENERATION_ENCODING")?,
        ),
        (
            "generation_parameters".into(),
            String::from_utf8(canonical::bytes(&parameters).map_err(|e| e.to_string())?)
                .map_err(|_| "GENERATION_ENCODING")?,
        ),
        (
            "model_identity".into(),
            serde_json::to_string(model).map_err(|_| "GENERATION_ENCODING")?,
        ),
        (
            "prior_reviews".into(),
            String::from_utf8(canonical::bytes(&doc.reviews).map_err(|e| e.to_string())?)
                .map_err(|_| "GENERATION_ENCODING")?,
        ),
    ]);
    if let Some(completion) = completion {
        fields.insert(
            "provider_response".into(),
            String::from_utf8(completion.raw.clone()).map_err(|_| "GENERATION_ENCODING")?,
        );
        fields.insert(
            "response_receipt".into(),
            String::from_utf8(canonical::bytes(completion).map_err(|e| e.to_string())?)
                .map_err(|_| "GENERATION_ENCODING")?,
        );
    }
    let manifest = canonical::bytes(&fields).map_err(|e| e.to_string())?;
    if manifest.len() > 100 * 1024 * 1024 {
        return Err("GENERATION_ARCHIVE_LIMIT".into());
    }
    let digest = canonical::asset_digest(&manifest);
    let output_digest = canonical::asset_digest(bytes);
    let output_text = String::from_utf8(bytes.to_vec()).map_err(|_| "GENERATION_ENCODING")?;
    let mut assets = BTreeMap::from([
        (digest.clone(), manifest),
        (output_digest.clone(), bytes.to_vec()),
    ]);
    if let Some(completion) = completion {
        assets.insert(completion.raw_digest.clone(), completion.raw.clone());
    }
    child.sources.push(linguist_core::records::SourceRecord {
        id: source_id,
        kind: "generated_supplement_v2".into(),
        location: "local_generation_artifact".into(),
        digest: digest.clone(),
        text: Some(output_text.clone()),
        fields: fields.clone(),
        model_manifest: format!("{}@{}", model.name, model.digest),
        template_manifest: None,
        captured_at_unix_seconds: None,
        tags: vec![],
        cards: vec![],
        media_refs: vec![],
    });
    child.archives.push(linguist_core::records::SourceArchive {
        id: uuid::Uuid::new_v4(),
        source_id,
        digest: digest.clone(),
        original_text: Some(output_text),
        original_fields: fields,
        asset_digests: assets.keys().cloned().collect(),
    });
    // Conservative invalidation: a draft changes generated content, so every
    // decision about it goes. Decisions about the source alone (a source
    // image's role, verified source or OCR text) cannot depend on generated
    // content; they are kept, rebound to the new document, while they still
    // settle an open issue.
    let kept: Vec<_> = child
        .reviews
        .iter()
        .filter(|review| {
            matches!(
                review.choice,
                linguist_core::records::ReviewChoice::SourceMediaRole { .. }
                    | linguist_core::records::ReviewChoice::SourceContentVerified { .. }
            )
        })
        .cloned()
        .collect();
    child.reviews.clear();
    child.issues.retain(|issue| issue.stage != "validation");
    let open: std::collections::BTreeSet<_> = validation::validate(&child)
        .into_iter()
        .map(|issue| issue.id)
        .collect();
    let digest = child.semantic_digest().map_err(|e| e.to_string())?;
    for mut review in kept {
        if open.contains(&review.issue_id) {
            review.input_digest = digest.clone();
            child.reviews.push(review);
        }
    }
    // A kept decision that no longer settles its issue is dropped.
    let still_open: std::collections::BTreeSet<_> = validation::validate(&child)
        .into_iter()
        .map(|issue| issue.id)
        .collect();
    child
        .reviews
        .retain(|review| !still_open.contains(&review.issue_id));
    child.issues.extend(validation::validate(&child));
    Ok(GeneratedDraft {
        document: child,
        assets,
    })
}

/// ALG-VOCAB step 5 after preparation: generate supplements for every item whose
/// request is currently buildable, one child revision per item. Ineligible items
/// (pending sense review, OCR review, nothing to fill) are reported, not forced.
/// A failure for one item leaves earlier revisions and other items intact.
pub fn generate_pending(
    plan_id: uuid::Uuid,
    settings: &Effective,
    environment: &BTreeMap<String, String>,
    client: &crate::ollama::transport::Client,
) -> Result<Vec<Value>, String> {
    let frozen = crate::freeze_settings(settings, environment)?;
    let root = std::path::PathBuf::from(
        frozen.values["storage.state_dir"]
            .as_str()
            .ok_or("GENERATION_STATE_PATH_MISSING")?,
    );
    let ids: Vec<uuid::Uuid> = {
        let store = linguist_store::Store::read_only(&root)?;
        let latest = store.latest_revision(plan_id)?;
        store
            .revision(plan_id, latest)?
            .documents
            .iter()
            .map(|document| document.id)
            .collect()
    };
    let mut results = Vec::new();
    for id in ids {
        let mut store = linguist_store::Store::open_existing(&root)?;
        let latest = store.latest_revision(plan_id)?;
        let base = store.revision(plan_id, latest)?;
        let document = base
            .documents
            .iter()
            .find(|document| document.id == id)
            .ok_or("PLAN_ITEM_NOT_FOUND")?;
        match build_request(document, settings) {
            Err(reason) => {
                results.push(json!({"document_id":id,"generated":false,"skipped":reason}));
                continue;
            }
            Ok(request) if nothing_to_fill(&request) => {
                results.push(json!({"document_id":id,"generated":false,"skipped":"GENERATION_NOTHING_TO_FILL"}));
                continue;
            }
            Ok(_) => {}
        }
        let digest = base.approval_digest().map_err(|e| e.to_string())?;
        match publish_candidate(&mut store, &base, id, &digest, settings, environment, client) {
            Ok(result) => results.push(json!({"document_id":id,"generated":true,"result":result})),
            Err(error) => results.push(json!({"document_id":id,"generated":false,"error":error,
                "next_command":format!("linguist-anki-bridge plans generate {plan_id} --item-id {id} --base-revision {latest} --digest {digest} --use-current-settings")})),
        }
    }
    Ok(results)
}

#[cfg(test)]
mod thin_tests {
    use super::*;

    /// `produce` with a fake Codex that answers `answer`; the result and the
    /// rejected-drafts log.
    fn with_fake_codex(answer: &str) -> (Result<Produced, String>, String) {
        use linguist_config::{ConfigFile, Registry, ResolveOptions, resolve};
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("lab-thin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        // Writes the answer to the file after `-o` (shell builtins only).
        let script = directory.join("codex");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && out=\"$2\"; shift; done\nwhile read -r line; do :; done\necho '{answer}' > \"$out\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = BTreeMap::from([("PATH".into(), directory.display().to_string())]);
        let mut parent = LearningDocument::from_json(include_bytes!(
            "../../../contracts/v2/fixtures/vocabulary.json"
        ))
        .unwrap();
        if let LearningContent::Vocabulary(v) = &mut parent.content {
            v.usage.clear();
        }
        let mut settings = resolve(
            &Registry::builtin(),
            &ConfigFile::default(),
            &ResolveOptions::default(),
        )
        .unwrap();
        for (key, value) in [
            (
                "storage.state_dir",
                json!(directory.join("state").display().to_string()),
            ),
            ("llm.provider", json!("codex")),
            ("llm.fallback", json!([])),
        ] {
            settings.values.insert(key.into(), value);
        }
        let request = build_request(&parent, &settings).unwrap();
        assert!(
            request.examples_requested >= 2,
            "{}",
            request.examples_requested
        );
        let client = crate::ollama::transport::Client::from_settings(&settings, &env).unwrap();
        let result = produce(&parent, &settings, &env, &client);
        let kept = std::fs::read_to_string(directory.join("state/agents/rejected-codex.jsonl"))
            .unwrap_or_default();
        let _ = std::fs::remove_dir_all(&directory);
        (result, kept)
    }

    #[test]
    fn a_thin_agent_draft_is_kept_with_its_error() {
        let (result, kept) = with_fake_codex(
            r#"{"kind":"vocabulary","body":{"usage":"Everyday meals.","examples":[{"sentence":"朝ご飯を食べました。","translation":"I ate breakfast."}],"nuance":[],"collocations":[]}}"#,
        );
        let error = result.err().unwrap();
        assert!(error.starts_with("GENERATION_FEW_EXAMPLES"), "{error}");
        assert!(kept.contains("GENERATION_FEW_EXAMPLES"), "{kept}");
        assert!(kept.contains("朝ご飯"), "{kept}");
    }

    #[test]
    fn a_full_draft_kept_without_examples_is_logged_too() {
        // 465: 臭う came back with three empty sentences.
        let (result, kept) = with_fake_codex(
            r#"{"kind":"vocabulary","body":{"usage":"Everyday meals.","examples":[{"sentence":"","translation":""},{"sentence":"","translation":""}],"nuance":[],"collocations":[]}}"#,
        );
        assert!(result.is_ok(), "{:?}", result.err());
        assert!(kept.contains("GENERATION_EXAMPLES_DROPPED"), "{kept}");
    }
}
