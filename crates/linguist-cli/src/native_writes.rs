//! `--apply` paths over the verified `lab-native-v1` companion (WP-03).
//!
//! Every path fails closed before any lease, journal or Anki request unless
//! `Client::native_verified` accepts the companion: a pinned verified build,
//! all seven actions and variants, an API key on both sides, a loopback
//! endpoint and a live collection session. Each write then holds the local
//! collection-writer lease, creates and verifies a full-collection checkpoint
//! through native `export_checkpoint`, and runs the existing journaled
//! orchestration (apply, split, restore, rollback, reconcile, model install).
use linguist_application::{
    apply::{self, ApplyRequest, ReconcileRequest},
    backup::{self, CheckpointRequest, DependentScope, ScopePreference},
    checkpoint::CoverageRequirement,
    model_install,
    native_port::{NativeDeadlines, NativePort},
    restore::{self, RestoreDecision, RestoreRequest},
    split::{self, SplitApplyRequest},
};
use linguist_core::records::OperationState;
use linguist_store::{
    Store,
    lease::{LeaseToken, Resource},
};
use serde_json::json;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

use crate::{emit, now_ms, package_limits, state_root};

/// Writer lease for one invocation (the store's maximum), renewed after the
/// checkpoint and before each item; released on every exit path.
const LEASE_SECONDS: u64 = linguist_application::backup::WRITER_LEASE_SECONDS;

fn setting_u64(settings: &linguist_config::Effective, key: &str) -> u64 {
    settings.values[key].as_u64().unwrap_or(0)
}

fn deadlines(settings: &linguist_config::Effective) -> NativeDeadlines {
    let request = setting_u64(settings, "anki.request_timeout_seconds").max(1);
    let verify = setting_u64(settings, "backup.verify_timeout_seconds").max(request);
    let poll = settings.values["anki.commit_interval_seconds"]
        .as_f64()
        .unwrap_or(0.25)
        .clamp(0.05, 5.0);
    NativeDeadlines {
        operation: Duration::from_secs(request),
        export: Duration::from_secs(verify),
        poll: Duration::from_secs_f64(poll),
    }
}

fn max_asset_bytes(settings: &linguist_config::Effective) -> u64 {
    setting_u64(settings, "media.max_asset_mb").max(1) * 1024 * 1024
}

/// Client plus verified port; fails closed with `CAPABILITY_UNAVAILABLE`.
pub(crate) fn connect<'a>(
    client: &'a linguist_anki::Client,
    settings: &linguist_config::Effective,
) -> Result<NativePort<'a>, String> {
    apply::require_native_adapter(&settings.values)?;
    NativePort::connect(
        client,
        &state_root(settings)?,
        deadlines(settings),
        max_asset_bytes(settings),
    )
}

struct Writer<'a> {
    store: Store,
    lease: LeaseToken,
    port: NativePort<'a>,
}

impl<'a> Writer<'a> {
    fn open(port: NativePort<'a>, settings: &linguist_config::Effective) -> Result<Self, String> {
        let mut store = Store::open(&state_root(settings)?)?;
        let lineage = port.binding().lineage_id;
        let lease = store.acquire_lease(&Resource::CollectionWriter(lineage), LEASE_SECONDS)?;
        Ok(Self { store, lease, port })
    }

    /// Full-collection checkpoint through native export, verified by size,
    /// hash, package structure, every scope entry and a decode-restore test.
    fn checkpoint(
        &mut self,
        settings: &linguist_config::Effective,
        note_ids: &[i64],
        model_ids: &[i64],
        group: Option<Uuid>,
    ) -> Result<(Uuid, String), String> {
        self.checkpoint_to(settings, note_ids, model_ids, group, None)
    }

    fn checkpoint_to(
        &mut self,
        settings: &linguist_config::Effective,
        note_ids: &[i64],
        model_ids: &[i64],
        group: Option<Uuid>,
        output: Option<PathBuf>,
    ) -> Result<(Uuid, String), String> {
        let binding = self.port.refresh()?;
        let scope = self.port.scope(
            note_ids,
            model_ids,
            CoverageRequirement {
                scheduling: true,
                media: true,
                schema: true,
            },
        )?;
        let protected = scope.digest()?;
        let limits = package_limits(settings)?;
        let stamp = now_ms()?;
        let output = match output {
            Some(output) => output,
            None => {
                let suffix = Uuid::new_v4().simple().to_string();
                backup_dir(settings)?.join(format!("checkpoint-{stamp}-{}.colpkg", &suffix[..12]))
            }
        };
        let restore_target = private_scratch(&limits.scratch_dir)?;
        let outcome = backup::create_checkpoint(
            &mut self.store,
            &self.lease,
            &mut self.port,
            CheckpointRequest {
                binding,
                scope,
                preference: ScopePreference::Collection,
                output,
                group_id: group,
                protected_manifest_digest: protected.clone(),
                restore_target: restore_target.clone(),
                limits,
                now_ms: stamp,
            },
        );
        let _ = std::fs::remove_dir_all(&restore_target);
        self.renew()?;
        let outcome = outcome.map_err(|failure| {
            format!(
                "{}{}",
                failure.code,
                failure
                    .journal_id
                    .map(|id| format!(" (checkpoint journal {id})"))
                    .unwrap_or_default()
            )
        })?;
        Ok((outcome.record.receipt.id, protected))
    }

    /// A recent full-collection checkpoint with no group of its own that the
    /// reuse gate accepts for these notes: `(id, its protected manifest)`.
    fn reusable_checkpoint(
        &mut self,
        settings: &linguist_config::Effective,
        notes: &[i64],
        reuse_seconds: u64,
    ) -> Result<Option<(Uuid, String)>, String> {
        let now = now_ms()?;
        let binding = self.port.refresh()?;
        let since = now.saturating_sub(reuse_seconds.saturating_mul(1000));
        for record in self
            .store
            .list_checkpoints(Some("collection"), Some(since), 50)?
        {
            if record.evidence["group_id"].as_str().is_some() {
                continue;
            }
            let Some(manifest) = record.evidence["protected_manifest_digest"]
                .as_str()
                .map(str::to_owned)
            else {
                continue;
            };
            let accepted = backup::require_checkpoint(
                &self.store,
                record.receipt.id,
                &DependentScope {
                    binding: &binding,
                    requirement: CoverageRequirement {
                        scheduling: true,
                        media: true,
                        schema: false,
                    },
                    note_ids: notes,
                    card_ids: &[],
                    model_ids: &[],
                    media_names: &[],
                    group_id: None,
                    protected_manifest_digest: &manifest,
                    now_ms: now,
                    reuse_max_age_seconds: reuse_seconds,
                    max_package_bytes: max_package(settings),
                },
            );
            if accepted.is_ok() {
                return Ok(Some((record.receipt.id, manifest)));
            }
        }
        Ok(None)
    }

    fn renew(&mut self) -> Result<(), String> {
        self.store.renew_lease(&self.lease, LEASE_SECONDS)
    }

    fn finish(mut self) {
        let _ = self.store.release_lease(&self.lease);
    }
}

fn backup_dir(settings: &linguist_config::Effective) -> Result<PathBuf, String> {
    let directory = linguist_config::expand_path(
        settings.values["storage.backup_dir"]
            .as_str()
            .ok_or("INVALID_BACKUP_DIR")?,
        &std::env::vars().collect(),
    )?;
    if !directory.is_absolute() {
        return Err("STORE_PATH_MUST_BE_ABSOLUTE".into());
    }
    private_dir(&directory)?;
    Ok(directory)
}

fn private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(format!(
            "CHECKPOINT_OUTPUT_PARENT_INVALID: {}",
            path.display()
        )),
        Err(_) => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| format!("CHECKPOINT_OUTPUT_PARENT_UNAVAILABLE: {}", path.display())),
    }
}

fn private_scratch(parent: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let path = parent.join(format!("lab-restore-test-{}", Uuid::new_v4().simple()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(|_| "CHECKPOINT_SCRATCH_UNAVAILABLE".to_owned())?;
    Ok(path)
}

fn source_note_ids(
    store: &Store,
    plan: Uuid,
    revision: u32,
    items: &[Uuid],
) -> Result<Vec<i64>, String> {
    let revision = store.revision(plan, revision)?;
    let mut notes = BTreeSet::new();
    for document in revision.documents.iter().filter(|d| items.contains(&d.id)) {
        if let Some((_, note)) = apply::source_note(document)? {
            notes.insert(note);
        }
    }
    Ok(notes.into_iter().collect())
}

fn approval_for(
    store: &Store,
    plan: Uuid,
    revision: u32,
    digest: &str,
    items: &[Uuid],
) -> Result<Uuid, String> {
    store
        .approvals_for(plan, revision)?
        .into_iter()
        .rev()
        .find(|receipt| {
            receipt.approval.digest == digest
                && items
                    .iter()
                    .all(|item| receipt.approval.item_ids.contains(item))
        })
        .map(|receipt| receipt.id)
        .ok_or_else(|| {
            "APPLY_APPROVAL_MISSING: approve this exact revision for every selected item first"
                .into()
        })
}

fn reuse_seconds(settings: &linguist_config::Effective) -> u64 {
    setting_u64(settings, "backup.reuse_max_age_seconds")
}

fn max_package(settings: &linguist_config::Effective) -> u64 {
    setting_u64(settings, "backup.max_package_gb") * 1024 * 1024 * 1024
}

/// OP-34 `apply PLAN --apply`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_plan(
    settings: &linguist_config::Effective,
    plan: Uuid,
    revision: u32,
    digest: &str,
    item_ids: &[Uuid],
    split_group: Option<Uuid>,
    accept_schema_change: bool,
) -> Result<u8, String> {
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let stored = writer.store.revision(plan, revision)?;
        if let Some(group) = split_group {
            let units = stored
                .grammar_groups
                .iter()
                .find(|g| g.id == group)
                .ok_or("SPLIT_GROUP_NOT_FOUND")?
                .units
                .clone();
            let approval = approval_for(&writer.store, plan, revision, digest, &units)?;
            let execution = match writer.store.split_execution_for(plan, revision, group)? {
                Some(record) => record.execution_id,
                None => Uuid::new_v4(),
            };
            let notes = source_note_ids(&writer.store, plan, revision, &units)?;
            let (checkpoint, protected) =
                writer.checkpoint(settings, &notes, &[], Some(execution))?;
            let outcome = split::apply_group(
                &mut writer.store,
                &writer.lease,
                &mut writer.port,
                &SplitApplyRequest {
                    apply: true,
                    plan_id: plan,
                    revision,
                    digest,
                    grammar_group: group,
                    approval_id: approval,
                    checkpoint_id: checkpoint,
                    protected_manifest_digest: &protected,
                    reuse_max_age_seconds: reuse_seconds(settings),
                    max_package_bytes: max_package(settings),
                    max_media_bytes: max_asset_bytes(settings),
                    accept_schema_change,
                    now_ms: now_ms()?,
                    new_execution_id: Some(execution),
                },
            )?;
            let complete = outcome.state == "complete";
            emit(&json!({
                "schema_version": 2, "mode": "apply", "plan_id": plan, "revision": revision,
                "digest": digest, "checkpoint_id": checkpoint, "split": outcome,
                "collection_writes_enabled": true,
            }))?;
            return Ok(if complete { 0 } else { 4 });
        }
        let grouped: BTreeSet<Uuid> = stored
            .grammar_groups
            .iter()
            .flat_map(|g| g.units.iter().copied())
            .collect();
        let items: Vec<Uuid> = if item_ids.is_empty() {
            stored
                .documents
                .iter()
                .map(|d| d.id)
                .filter(|id| !grouped.contains(id))
                .collect()
        } else {
            item_ids.to_vec()
        };
        if items.is_empty() {
            return Err(
                "APPLY_NOTHING_SELECTED: use --split-group for reviewed grammar split units".into(),
            );
        }
        let approval = approval_for(&writer.store, plan, revision, digest, &items)?;
        let group = Uuid::new_v4();
        let notes = source_note_ids(&writer.store, plan, revision, &items)?;
        let (checkpoint, protected) = writer.checkpoint(settings, &notes, &[], Some(group))?;
        let mut outcomes = Vec::new();
        let mut committed = true;
        for item in &items {
            writer.renew()?;
            let outcome = apply::apply_item(
                &mut writer.store,
                &writer.lease,
                &mut writer.port,
                &ApplyRequest {
                    apply: true,
                    plan_id: plan,
                    revision,
                    digest,
                    item_id: *item,
                    approval_id: approval,
                    checkpoint_id: checkpoint,
                    group_id: Some(group),
                    protected_manifest_digest: &protected,
                    reuse_max_age_seconds: reuse_seconds(settings),
                    max_package_bytes: max_package(settings),
                    max_media_bytes: max_asset_bytes(settings),
                    accept_schema_change,
                    now_ms: now_ms()?,
                },
            )?;
            committed &= outcome.state == OperationState::Committed;
            let stop = outcome.state != OperationState::Committed;
            outcomes.push(outcome);
            if stop {
                break;
            }
        }
        emit(&json!({
            "schema_version": 2, "mode": "apply", "plan_id": plan, "revision": revision,
            "digest": digest, "group_id": group, "checkpoint_id": checkpoint,
            "items": outcomes, "rollback_command": format!("linguist-anki-bridge jobs rollback {group}"),
            "collection_writes_enabled": true,
        }))?;
        Ok(if committed { 0 } else { 4 })
    })();
    writer.finish();
    result
}

/// Live ALG-RESTORE preview through the companion; writes nothing.
pub(crate) fn restore_preview(
    settings: &linguist_config::Effective,
    snapshot: Uuid,
) -> Result<restore::RestorePlan, String> {
    let client = crate::anki_client(settings)?;
    let mut port = connect(&client, settings)?;
    let store = Store::read_only(&state_root(settings)?)?;
    restore::plan_restore(&store, &mut port, snapshot, None)
}

fn restore_scope(plan: &restore::RestorePlan) -> (Vec<i64>, Vec<i64>) {
    let mut notes: Vec<i64> = plan
        .note_id
        .into_iter()
        .chain(plan.created_notes.iter().map(|created| created.note_id))
        .collect();
    notes.sort();
    notes.dedup();
    let models = plan
        .model
        .as_ref()
        .map(|m| {
            let mut ids = vec![m.original_model_id, m.current_model_id];
            ids.sort();
            ids.dedup();
            ids
        })
        .unwrap_or_default();
    (notes, models)
}

/// Settle a restore after restart without a checkpoint or collection writes.
pub(crate) fn settle_restore(
    settings: &linguist_config::Effective,
    snapshot: Uuid,
) -> Result<u8, String> {
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let outcome =
            restore::settle_rebound(&mut writer.store, &writer.lease, &mut writer.port, snapshot)?;
        let committed = outcome.state == Some(OperationState::Committed);
        emit(&json!({
            "schema_version": 2, "mode": "restore", "restore": outcome,
            "collection_writes_enabled": false,
        }))?;
        Ok(if committed { 0 } else { 4 })
    })();
    writer.finish();
    result
}

/// OP-43 `snapshots restore SNAPSHOT --decision FILE --apply`.
pub(crate) fn restore_snapshot(
    settings: &linguist_config::Effective,
    snapshot: Uuid,
    decision: Option<RestoreDecision>,
) -> Result<u8, String> {
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let preview = restore::plan_restore(&writer.store, &mut writer.port, snapshot, None)?;
        if preview.resume_operation.is_none() && decision.is_none() {
            return Err("RESTORE_DECISION_REQUIRED: preview with `snapshots restore SNAPSHOT`, then pass --decision bound to the observed state".into());
        }
        let (notes, models) = restore_scope(&preview);
        let group = Uuid::new_v4();
        let (checkpoint, protected) = writer.checkpoint(settings, &notes, &models, Some(group))?;
        let outcome = restore::restore(
            &mut writer.store,
            &writer.lease,
            &mut writer.port,
            &RestoreRequest {
                apply: true,
                snapshot_id: snapshot,
                decision: decision.clone(),
                checkpoint_id: checkpoint,
                group_id: Some(group),
                protected_manifest_digest: &protected,
                reuse_max_age_seconds: reuse_seconds(settings),
                max_package_bytes: max_package(settings),
                max_media_bytes: max_asset_bytes(settings),
                now_ms: now_ms()?,
            },
        )?;
        let restored = outcome.state == Some(OperationState::Committed);
        emit(&json!({
            "schema_version": 2, "mode": "restore", "checkpoint_id": checkpoint,
            "restore": outcome, "collection_writes_enabled": true,
        }))?;
        Ok(if restored { 0 } else { 4 })
    })();
    writer.finish();
    result
}

/// OP-44 `jobs rollback GROUP --apply`: restore every apply operation of the
/// group with an observed-state-bound decision built from its live preview.
/// Any conflict stops before the first write and names the snapshot to
/// restore explicitly with a decision file.
pub(crate) fn rollback(
    settings: &linguist_config::Effective,
    group: Uuid,
    item_ids: &[Uuid],
    accept_schema_change: bool,
    delete_unstudied_created: bool,
) -> Result<u8, String> {
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let order = restore::plan_group_rollback(&writer.store, &mut writer.port, group)?;
        let mut requests = Vec::new();
        let (mut notes, mut models) = (BTreeSet::new(), BTreeSet::new());
        let mut decisions = Vec::new();
        for item in &order {
            let record = writer.store.apply_operation(item.operation_id)?;
            if !item_ids.is_empty() && !item_ids.contains(&record.item_id) {
                continue;
            }
            let plan = match (&item.plan, &item.error) {
                (Some(plan), None) => plan,
                (_, error) => {
                    return Err(format!(
                        "ROLLBACK_PREVIEW_FAILED: snapshot {}: {}",
                        item.snapshot_id,
                        error.clone().unwrap_or_default()
                    ));
                }
            };
            // `--accept-schema-change` is the decision for the one conflict a
            // note-type migration always reports; any other needs a file.
            let accepted = |c: &String| {
                accept_schema_change
                    && plan.model.is_some()
                    && c == "RESTORE_SCHEMA_CHANGE_NOT_ACCEPTED"
            };
            if plan.conflicts.iter().any(|c| !accepted(c)) || !plan.blockers.is_empty() {
                return Err(format!(
                    "ROLLBACK_DECISION_REQUIRED: snapshot {} has {:?} {:?}; restore it with `snapshots restore {} --decision FILE --apply`",
                    item.snapshot_id, plan.conflicts, plan.blockers, item.snapshot_id
                ));
            }
            let (n, m) = restore_scope(plan);
            notes.extend(n);
            models.extend(m);
            decisions.push(RestoreDecision {
                schema_version: 1,
                snapshot_id: item.snapshot_id,
                observed_state_digest: plan.observed_state_digest.clone(),
                actor: "jobs rollback".into(),
                fields: Default::default(),
                decks: Default::default(),
                remove_unstudied_cards: vec![],
                delete_created_notes: if delete_unstudied_created {
                    plan.created_notes
                        .iter()
                        .filter(|note| note.unchanged && !note.studied)
                        .map(|note| note.note_id)
                        .collect()
                } else {
                    vec![]
                },
                accept_missing_media: vec![],
                accept_schema_change: accept_schema_change && plan.model.is_some(),
            });
        }
        if decisions.is_empty() {
            return Err("ROLLBACK_GROUP_EMPTY: no matching apply operation in this group".into());
        }
        let notes: Vec<i64> = notes.into_iter().collect();
        let models: Vec<i64> = models.into_iter().collect();
        let checkpoint_group = Uuid::new_v4();
        let (checkpoint, protected) =
            writer.checkpoint(settings, &notes, &models, Some(checkpoint_group))?;
        let now = now_ms()?;
        for decision in &decisions {
            requests.push(RestoreRequest {
                apply: true,
                snapshot_id: decision.snapshot_id,
                decision: Some(decision.clone()),
                checkpoint_id: checkpoint,
                group_id: Some(checkpoint_group),
                protected_manifest_digest: &protected,
                reuse_max_age_seconds: reuse_seconds(settings),
                max_package_bytes: max_package(settings),
                max_media_bytes: max_asset_bytes(settings),
                now_ms: now,
            });
        }
        let outcomes = restore::rollback_group(
            &mut writer.store,
            &writer.lease,
            &mut writer.port,
            group,
            &requests,
        )?;
        let mut all = true;
        let items: Vec<_> = outcomes
            .into_iter()
            .map(|outcome| match outcome {
                Ok(outcome) => {
                    all &= outcome.state == Some(OperationState::Committed);
                    json!({"restore": outcome})
                }
                Err((snapshot, error)) => {
                    all = false;
                    json!({"snapshot_id": snapshot, "error": error})
                }
            })
            .collect();
        emit(&json!({
            "schema_version": 2, "mode": "rollback", "group_id": group,
            "checkpoint_id": checkpoint, "items": items, "collection_writes_enabled": true,
        }))?;
        Ok(if all { 0 } else { 4 })
    })();
    writer.finish();
    result
}

/// OP-60 `recover reconcile OPERATION --apply [--rebind]`.
pub(crate) fn reconcile(
    settings: &linguist_config::Effective,
    operation: Uuid,
    rebind: bool,
) -> Result<u8, String> {
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let journal = writer.store.journal(operation)?.journal;
        if journal
            .steps
            .first()
            .is_some_and(|s| s.action == "export_checkpoint")
        {
            // The companion may hold a finished export of this operation; it
            // is ours to remove (only `exports/<operation>.colpkg`).
            if let Ok(linguist_anki::native::NativeObservation::Present(status)) =
                client.native_observe(journal.binding.lineage_id, operation)
                && let Some(path) = status.receipt.as_ref().and_then(|r| r["path"].as_str())
            {
                let path = PathBuf::from(path);
                if path.file_name().and_then(|n| n.to_str())
                    == Some(format!("{operation}.colpkg").as_str())
                    && path
                        .parent()
                        .and_then(|p| p.file_name())
                        .is_some_and(|n| n == "exports")
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
            let closed = backup::abandon_checkpoint(
                &mut writer.store,
                &writer.lease,
                operation,
                &backup_dir(settings)?,
            )?;
            emit(&json!({"schema_version": 2, "mode": "reconcile", "checkpoint_journal": closed}))?;
            return Ok(0);
        }
        if writer.store.model_operation(operation).is_ok() {
            let outcome = model_install::reconcile(
                &mut writer.store,
                &writer.lease,
                &mut writer.port,
                operation,
            )?;
            let verified = outcome.verified;
            emit(&json!({"schema_version": 2, "mode": "reconcile", "model_install": outcome}))?;
            return Ok(if verified { 0 } else { 4 });
        }
        if let Ok(record) = writer.store.restore_operation(operation) {
            return Err(format!(
                "RESTORE_RESUME_REQUIRED: resume with `{}`",
                if rebind {
                    restore::rebind_command(record.target_snapshot)
                } else {
                    restore::restore_command(record.target_snapshot)
                }
            ));
        }
        let decision = if rebind {
            Some(apply::rebind_decision(
                &writer.store,
                &mut writer.port,
                operation,
                "recover reconcile --rebind",
                now_ms()?.to_string(),
            )?)
        } else {
            None
        };
        let outcome = apply::reconcile(
            &mut writer.store,
            &writer.lease,
            &mut writer.port,
            &ReconcileRequest {
                operation_id: operation,
                apply: true,
                rebind: decision,
            },
        )?;
        let resolved = matches!(
            outcome.state,
            OperationState::Committed
                | OperationState::FailedBeforeWrite
                | OperationState::Restored
                | OperationState::Superseded
        );
        emit(&json!({"schema_version": 2, "mode": "reconcile", "reconcile": outcome}))?;
        Ok(if resolved { 0 } else { 4 })
    })();
    writer.finish();
    result
}

/// OP-41 `backup create --apply`: a verified full-collection checkpoint.
pub(crate) fn backup_create(
    settings: &linguist_config::Effective,
    preference: ScopePreference,
    scope_manifest_given: bool,
    output: Option<PathBuf>,
) -> Result<u8, String> {
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    if preference != ScopePreference::Collection || scope_manifest_given {
        return Err("CHECKPOINT_SCOPE_PREFERENCE_UNSUPPORTED: native export writes whole-collection packages with a natively observed scope; use --scope collection without --scope-manifest".into());
    }
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let (checkpoint, _) = writer.checkpoint_to(settings, &[], &[], None, output.clone())?;
        let record = writer.store.checkpoint(checkpoint)?;
        emit(&json!({
            "schema_version": 2, "mode": "apply", "checkpoint": backup::summarize(&writer.store, &record)?,
            "collection_writes_enabled": true,
        }))?;
        Ok(0)
    })();
    writer.finish();
    result
}

/// OP-25 `models install PURPOSE --apply`.
pub(crate) fn models_install(
    settings: &linguist_config::Effective,
    target: linguist_core::model::ManagedModel,
) -> Result<u8, String> {
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let group = Uuid::new_v4();
        let (checkpoint, protected) = writer.checkpoint(settings, &[], &[], Some(group))?;
        let binding = writer.port.binding();
        let outcome = model_install::install(
            &mut writer.store,
            &writer.lease,
            &mut writer.port,
            model_install::InstallRequest {
                binding,
                target,
                checkpoint_id: checkpoint,
                group_id: Some(group),
                protected_manifest_digest: &protected,
                reuse_max_age_seconds: reuse_seconds(settings),
                max_package_bytes: max_package(settings),
                now_ms: now_ms()?,
            },
        )?;
        let verified = outcome.verified;
        emit(&json!({
            "schema_version": 2, "mode": "apply", "model_install": outcome,
            "checkpoint_id": checkpoint, "collection_writes_enabled": true,
        }))?;
        Ok(if verified { 0 } else { 4 })
    })();
    writer.finish();
    result
}

/// WP-27 `models update PURPOSE [--apply]`: the managed note type's templates
/// and CSS rewritten in place. The preview reads the note type and says what
/// apply would do; apply needs companion 0.6.0 (`update_model`).
pub(crate) fn models_update(
    settings: &linguist_config::Effective,
    target: linguist_core::model::ManagedModel,
    apply: bool,
) -> Result<u8, String> {
    use linguist_application::model_install::ModelPort;
    let client = crate::anki_client(settings)?;
    let prior = linguist_core::model::prior_manifests(&target.name);
    let digest = target.manifest_digest().map_err(|e| e.to_string())?;
    if !apply {
        let mut port = connect(&client, settings)?;
        let observed = port.models_named(&target.name)?;
        let (proposal, current) = match observed.as_slice() {
            [] => ("absent", None),
            [one] if model_install::exact_match(one, &target) => ("current", Some(one)),
            [one] => {
                let current = linguist_core::model::ManifestProjection::new(
                    &one.name,
                    &one.fields,
                    &one.templates,
                    &one.css,
                )
                .digest()
                .map_err(|e| e.to_string())?;
                if prior.contains(&current.as_str()) {
                    ("update", Some(one))
                } else {
                    ("unknown_prior", Some(one))
                }
            }
            _ => ("ambiguous", None),
        };
        let variant = client
            .native_capabilities()?
            .declaration
            .mutation_variants
            .contains(&linguist_anki::native::MutationVariant::UpdateModel);
        emit(&json!({
            "schema_version": 2, "mode": "preview", "model_name": target.name,
            "proposal": proposal, "model_id": current.map(|m| m.id),
            "manifest_digest": digest, "prior_manifests": prior,
            "companion_update_model": variant,
            "apply_requires": {"checkpoint": "collection", "journal_before_call": true},
        }))?;
        return Ok(if matches!(proposal, "current" | "update") {
            0
        } else {
            4
        });
    }
    // A companion that is not verified is refused first, then one without
    // `update_model`, before any lease or checkpoint.
    let port = connect(&client, settings)?;
    if !client
        .native_capabilities()?
        .declaration
        .mutation_variants
        .contains(&linguist_anki::native::MutationVariant::UpdateModel)
    {
        return Err("CAPABILITY_UNAVAILABLE: models update needs companion 0.6.0 (update_model); install it and restart Anki".into());
    }
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let observed = writer.port.models_named(&target.name)?;
        if let [one] = observed.as_slice()
            && model_install::exact_match(one, &target)
        {
            emit(&json!({
                "schema_version": 2, "mode": "apply",
                "model_update": {"model_name": target.name, "action": "current", "model_id": one.id,
                                 "manifest_digest": digest, "verified": true},
                "collection_writes_enabled": true,
            }))?;
            return Ok(0);
        }
        let group = Uuid::new_v4();
        let (checkpoint, protected) = writer.checkpoint(settings, &[], &[], Some(group))?;
        let binding = writer.port.binding();
        let outcome = model_install::update(
            &mut writer.store,
            &writer.lease,
            &mut writer.port,
            model_install::InstallRequest {
                binding,
                target,
                checkpoint_id: checkpoint,
                group_id: Some(group),
                protected_manifest_digest: &protected,
                reuse_max_age_seconds: reuse_seconds(settings),
                max_package_bytes: max_package(settings),
                now_ms: now_ms()?,
            },
            prior,
        )?;
        let verified = outcome.verified;
        emit(&json!({
            "schema_version": 2, "mode": "apply", "model_update": outcome,
            "checkpoint_id": checkpoint, "collection_writes_enabled": true,
        }))?;
        Ok(if verified { 0 } else { 4 })
    })();
    writer.finish();
    result
}

/// WP-27 `notes retag [NOTE...|--all] [--apply]`: the preview lists what the
/// current renderer would change on each applied note; apply takes one
/// checkpoint for the changed notes and writes them one journaled operation
/// at a time, stopping at the first unresolved one.
pub(crate) fn notes_retag(
    settings: &linguist_config::Effective,
    notes: &[String],
    limit: Option<usize>,
    show_fields: bool,
    apply: bool,
) -> Result<u8, String> {
    use linguist_application::retag;
    // An unverified companion is refused before the store is read.
    let client = crate::anki_client(settings)?;
    let mut port = connect(&client, settings)?;
    let root = state_root(settings)?;
    let latest = retag::latest_by_note(&Store::read_only(&root)?)?;
    let mut selected: Vec<i64> = if notes.is_empty() {
        latest.keys().copied().collect()
    } else {
        notes
            .iter()
            .map(|n| n.parse().map_err(|_| "RETAG_NOTE_ID_INVALID".to_owned()))
            .collect::<Result<_, _>>()?
    };
    if let Some(limit) = limit {
        selected.truncate(limit);
    }
    port.refresh()?;
    let mut revisions = retag::Revisions::default();
    let mut proposals = Vec::new();
    {
        let store = Store::read_only(&root)?;
        for id in &selected {
            // Proposals only read, so a dropped AnkiConnect connection is
            // retried: one in thousands of reads must not end a long run.
            let mut attempt = 0;
            let proposal = loop {
                match retag::propose(&store, &mut port, &mut revisions, *id, latest.get(id)) {
                    Err(error)
                        if attempt < 4
                            && (error.starts_with("ANKI_DEPENDENCY_UNAVAILABLE")
                                || error.starts_with("ANKI_READ_TIMEOUT")) =>
                    {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_secs(2 << attempt));
                    }
                    other => break other?,
                }
            };
            proposals.push(proposal);
        }
    }
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for p in &proposals {
        let key = match &p.verdict {
            retag::Verdict::Change { .. } => "change".to_owned(),
            retag::Verdict::Current => "current".to_owned(),
            retag::Verdict::Skip { code } => code.split(':').next().unwrap_or_default().to_owned(),
        };
        *counts.entry(key).or_default() += 1;
    }
    let changes: Vec<&retag::Proposal> = proposals
        .iter()
        .filter(|p| matches!(p.verdict, retag::Verdict::Change { .. }))
        .collect();
    if !apply || changes.is_empty() {
        let shown: Vec<serde_json::Value> = proposals
            .iter()
            .map(|p| {
                let mut value = serde_json::to_value(p).unwrap_or_default();
                if show_fields {
                    value["field_changes"] = p
                        .field_changes()
                        .into_iter()
                        .map(|(name, before, after)| json!({"field": name, "before": before, "after": after}))
                        .collect();
                }
                value
            })
            .collect();
        emit(&json!({
            "schema_version": 2, "mode": if apply { "apply" } else { "preview" },
            "selected": selected.len(), "counts": counts, "proposals": shown,
            "apply_requires": {"checkpoint": "collection", "journal_before_call": true},
            "collection_writes_enabled": false,
        }))?;
        return Ok(0);
    }
    let mut writer = Writer::open(port, settings)?;
    let result = (|| {
        let group = Uuid::new_v4();
        let ids: Vec<i64> = changes.iter().map(|p| p.note_id).collect();
        let (checkpoint, protected) = writer.checkpoint(settings, &ids, &[], Some(group))?;
        let mut outcomes = Vec::new();
        let mut refused = Vec::new();
        let mut stopped = false;
        for proposal in &changes {
            // Thousands of notes outlast one lease period.
            writer.renew()?;
            let request = retag::RetagRequest {
                checkpoint_id: checkpoint,
                group_id: Some(group),
                protected_manifest_digest: &protected,
                reuse_max_age_seconds: reuse_seconds(settings),
                max_package_bytes: max_package(settings),
                now_ms: now_ms()?,
            };
            match retag::retag(
                &mut writer.store,
                &writer.lease,
                &mut writer.port,
                proposal,
                &request,
            ) {
                Ok(outcome) => {
                    let committed = outcome.state == OperationState::Committed;
                    outcomes.push(outcome);
                    if !committed {
                        stopped = true;
                        break;
                    }
                }
                // Refused before the journal: nothing was written.
                Err(code) if code.starts_with("RETAG_NOTE_") => {
                    refused.push(json!({"note_id": proposal.note_id, "code": code}));
                }
                Err(code) => {
                    refused.push(json!({"note_id": proposal.note_id, "code": code}));
                    stopped = true;
                    break;
                }
            }
        }
        emit(&json!({
            "schema_version": 2, "mode": "apply", "selected": selected.len(),
            "counts": counts, "retagged": outcomes, "refused": refused,
            "stopped": stopped, "checkpoint_id": checkpoint, "group_id": group,
            "collection_writes_enabled": true,
        }))?;
        Ok(if stopped { 4 } else { 0 })
    })();
    writer.finish();
    result
}

/// RI-03 explicit binding: a child revision bound to the verified live
/// session's stable identity (endpoint, profile, path, bridge, lineage).
/// Approval then covers the binding; apply compares it with the execution
/// binding and a lineage or profile change requires binding and approving again.
pub(crate) fn bind_plan(
    settings: &linguist_config::Effective,
    root: &Path,
    base: &linguist_core::records::PlanRevision,
    renew: bool,
) -> Result<serde_json::Value, String> {
    let client = crate::anki_client(settings)?;
    let mut port = connect(&client, settings)?;
    let binding = port.refresh()?;
    if !renew
        && base
            .binding
            .as_ref()
            .is_some_and(|bound| apply::same_collection(bound, &binding))
    {
        return Ok(json!({
            "schema_version": 2, "plan_id": base.id, "revision": base.revision,
            "digest": base.approval_digest().map_err(|e| e.to_string())?,
            "binding": base.binding, "noop": true,
        }));
    }
    let mut child = base.clone();
    child.revision = base.revision.checked_add(1).ok_or("REVISION_LIMIT")?;
    child.parent_digest = Some(base.approval_digest().map_err(|e| e.to_string())?);
    child.binding = Some(binding.clone());
    // Items render with the current renderer; content and reviews are kept.
    child.rendered = linguist_core::render::render_ready(&child.documents);
    let digest = Store::open(root)?.publish_revision(&child)?;
    Ok(json!({
        "schema_version": 2, "plan_id": child.id, "revision": child.revision,
        "parent_revision": base.revision, "digest": digest, "binding": binding,
        "noop": false,
        "next": format!("linguist-anki-bridge plans validate {} --revision {}, then plans approve", child.id, child.revision),
    }))
}

/// Live note evidence for a revamp source, turned into a typed
/// `SOURCE_NATIVE_HISTORY_REVIEW` resolution request (RI-04).
pub(crate) fn native_history_request(
    settings: &linguist_config::Effective,
    plan: &linguist_core::records::PlanRevision,
    item: Uuid,
    maps: &[(u16, linguist_core::document::Task)],
    actor: &str,
) -> Result<linguist_core::review::ResolutionRequest, String> {
    let document = plan
        .documents
        .iter()
        .find(|doc| doc.id == item)
        .ok_or("PLAN_DOCUMENT_NOT_FOUND")?;
    let (_, note_id) = apply::source_note(document)?
        .ok_or("NATIVE_HISTORY_SOURCE_MISSING: the item has no captured Anki note")?;
    let client = crate::anki_client(settings)?;
    let mut port = connect(&client, settings)?;
    port.refresh()?;
    let evidence = port.note_evidence(note_id)?;
    linguist_application::revamp::native_history_request(plan, item, &evidence, maps, actor)
}

/// What `jobs run|resume|retry` asks of a simulate/apply job before it runs.
pub(crate) enum JobStart {
    Run,
    Resume,
    Retry { item_ids: Vec<Uuid>, failed: bool },
}

/// OP-39/OP-41 `jobs run|resume|retry JOB [--apply]` for simulate/apply jobs:
/// the job executor over the verified companion. Apply jobs hold the
/// collection-writer lease for the whole run; every item reuses the job's
/// checkpoint. Simulate jobs read Anki and never take the writer lease.
pub(crate) fn run_apply_job(
    settings: &linguist_config::Effective,
    job: Uuid,
    write: bool,
    start: JobStart,
) -> Result<u8, String> {
    use linguist_application::job_executor::{self, RunRequest};
    use linguist_store::apply_job::JobControl;
    // The resume or retry request is recorded locally first; a refusal or an
    // empty retry never contacts Anki.
    let request = {
        let mut store = Store::open_existing(&state_root(settings)?)?;
        match &start {
            JobStart::Run => None,
            JobStart::Resume => Some(
                serde_json::to_value(job_executor::request_control(
                    &mut store,
                    job,
                    JobControl::Resume,
                )?)
                .map_err(|e| e.to_string())?,
            ),
            JobStart::Retry { item_ids, failed } => {
                let outcome = job_executor::request_retry(&mut store, job, item_ids, *failed)?;
                if outcome.accepted.is_empty() {
                    emit(&json!({
                        "schema_version": 2, "retry": outcome, "run": null,
                        "collection_writes_enabled": false,
                    }))?;
                    return Ok(4);
                }
                Some(json!({ "retry": outcome }))
            }
        }
    };
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    let run = |store: &mut Store, lease: Option<&LeaseToken>, port: &mut NativePort| {
        let report = job_executor::run(
            store,
            lease,
            port,
            &RunRequest {
                job,
                apply: write,
                now_ms: now_ms()?,
            },
        )?;
        let exit = report.exit_code;
        emit(&json!({
            "schema_version": 2, "request": request, "run": report,
            "collection_writes_enabled": write,
        }))?;
        Ok(exit)
    };
    if write {
        let mut writer = Writer::open(port, settings)?;
        let result = run(&mut writer.store, Some(&writer.lease), &mut writer.port);
        writer.finish();
        result
    } else {
        let mut port = port;
        let mut store = Store::open_existing(&state_root(settings)?)?;
        run(&mut store, None, &mut port)
    }
}

/// Note IDs of a `--cover-notes-file`: one per line, blank lines ignored.
fn read_cover_notes(path: &Path) -> Result<Vec<i64>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("JOB_COVER_NOTES_UNREADABLE: {}: {e}", path.display()))?;
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.parse::<i64>()
                .map_err(|_| format!("JOB_COVER_NOTES_INVALID: {line:?} is not a note ID"))
        })
        .collect()
}

/// `jobs create --mode apply --create-checkpoint`: one verified checkpoint
/// over every selected item's source notes, created for a new group that the
/// job then adopts as its ID, so every item shares it.
///
/// With `backup.reuse_max_age_seconds` above zero the checkpoint is looser: a
/// verified full-collection checkpoint younger than that, whose scope holds
/// this job's notes, is used again (the gate checks binding, restoration,
/// scope, age, protected manifest and the artifact hash, exactly as for any
/// reused checkpoint). A new one covers this job's notes and those of every
/// `--cover PLAN:REVISION` plan (the campaign's other approved batches) and
/// every note of `--cover-notes-file` (the whole campaign backlog), so
/// the next jobs find it. The campaign wrote one 5.3 GB package, 3.5 minutes,
/// per batch before.
pub(crate) fn job_checkpoint(
    settings: &linguist_config::Effective,
    plan: Uuid,
    revision: u32,
    items: &[Uuid],
    cover: &[String],
    cover_notes_file: Option<&Path>,
) -> Result<(Uuid, String), String> {
    use linguist_application::apply::trace_stage;
    let stage = std::time::Instant::now();
    let client = crate::anki_client(settings)?;
    let port = connect(&client, settings)?;
    trace_stage(plan, "create_connect", stage, 0);
    let stage = std::time::Instant::now();
    let mut writer = Writer::open(port, settings)?;
    trace_stage(plan, "create_writer_open", stage, 0);
    let result = (|| {
        let stage = std::time::Instant::now();
        let own = source_note_ids(&writer.store, plan, revision, items)?;
        trace_stage(plan, "create_source_notes", stage, own.len());
        let reuse = reuse_seconds(settings);
        if reuse == 0 {
            return writer.checkpoint(settings, &own, &[], Some(Uuid::new_v4()));
        }
        let stage = std::time::Instant::now();
        let reusable = writer.reusable_checkpoint(settings, &own, reuse)?;
        trace_stage(
            plan,
            "create_reuse_check",
            stage,
            usize::from(reusable.is_some()),
        );
        if let Some(found) = reusable {
            return Ok(found);
        }
        let mut notes: BTreeSet<i64> = own.into_iter().collect();
        for spec in cover {
            // `PLAN:REVISION`, or just `PLAN` for its latest revision.
            let (plan_text, revision_text) = match spec.split_once(':') {
                Some((p, r)) => (p, Some(r)),
                None => (spec.as_str(), None),
            };
            let other = plan_text
                .parse::<Uuid>()
                .map_err(|_| "JOB_COVER_INVALID: --cover takes PLAN or PLAN:REVISION")?;
            let other_revision = match revision_text {
                Some(r) => r
                    .parse::<u32>()
                    .map_err(|_| "JOB_COVER_INVALID: --cover takes PLAN or PLAN:REVISION")?,
                None => match writer.store.latest_revision(other) {
                    Ok(r) => r,
                    Err(_) => continue,
                },
            };
            let documents: Vec<Uuid> = match writer.store.revision(other, other_revision) {
                Ok(revision) => revision.documents.iter().map(|d| d.id).collect(),
                // A plan that changed or vanished is only left out of the cover.
                Err(_) => continue,
            };
            notes.extend(source_note_ids(
                &writer.store,
                other,
                other_revision,
                &documents,
            )?);
        }
        if let Some(path) = cover_notes_file {
            notes.extend(read_cover_notes(path)?);
        }
        let notes: Vec<i64> = notes.into_iter().collect();
        // No group: later jobs use it through the cross-group reuse rule.
        writer.checkpoint(settings, &notes, &[], None)
    })();
    writer.finish();
    result
}
