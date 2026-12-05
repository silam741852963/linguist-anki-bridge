//! The `lab-native-v1` transport behind every managed write (WP-03).
//!
//! [`NativePort`] implements [`ApplyPort`], [`CheckpointExporter`] and
//! [`ModelPort`] over the companion actions that
//! `linguist_anki::native` speaks (`labBegin`, `labInspect`, `labMutate`,
//! `labOperationStatus`, `labEnd`). It is constructed only from a
//! [`linguist_anki::native::VerifiedNative`] declaration, so an unverified
//! build, a missing API key, a remote endpoint or a missing session keeps
//! every write unavailable. A mutation is accepted by the companion, then
//! polled until it is terminal or the deadline passes; a deadline or an
//! ambiguous transport error is reported as unknown, never as success, and
//! the orchestration still checks an actual read-back.
use crate::{
    apply::{
        ApplyPort, Effect, MutationRequest, NativeStatus, ObservedDeck, ObservedMedia,
        ObservedNote, OwnerToken,
    },
    backup::{CheckpointExporter, ExportClaim, ExportRequest, PortFailure, Result},
    checkpoint::{CoverageRequirement, ScopeManifest},
    model_install::{
        ModelInstallRequest, ModelPort, ModelUpdateRequest, ObservedModel, OperationEvidence,
    },
};
use base64::Engine;
use linguist_anki::{
    Client,
    native::{NativeObservation, NativeOperationState, NativeOwner, VerifiedNative},
};
use linguist_core::{canonical, records::CollectionBinding};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Deadlines for one native operation, from settings.
#[derive(Clone, Copy, Debug)]
pub struct NativeDeadlines {
    /// Accept-to-terminal deadline for one note/media/model operation.
    pub operation: Duration,
    /// Accept-to-terminal deadline for a checkpoint export.
    pub export: Duration,
    pub poll: Duration,
}

pub struct NativePort<'a> {
    client: &'a Client,
    state_root: PathBuf,
    deadlines: NativeDeadlines,
    max_asset_bytes: u64,
    verified: VerifiedNative,
    owner: Option<NativeOwner>,
    /// `ApplyPort::share_owner`: one owner for the items of a job run.
    sharing: bool,
    shared: Option<(String, OwnerToken)>,
    /// When the binding was last read from the companion; a job run reuses
    /// it for `BINDING_TTL` instead of asking again for every item.
    verified_at: Option<Instant>,
    stable: StableReads,
}

/// How long a job run trusts the binding it just read. A changed session is
/// still caught before any write: `begin` compares the binding it is given
/// and the companion rejects an operation whose session epoch changed.
const BINDING_TTL: Duration = Duration::from_secs(10);

/// Reads that no note write changes, kept for the life of one collection
/// session: note type by name and deck by name, asked once per apply item
/// before (about 25 ms of AnkiConnect each, per item). A new session, or a
/// write that could change them (anything but updating or creating a note
/// or storing media), starts them over.
#[derive(Default)]
struct StableReads {
    session: Option<Uuid>,
    models: std::collections::BTreeMap<String, Vec<crate::model_install::ObservedModel>>,
    decks: std::collections::BTreeMap<String, Option<crate::apply::ObservedDeck>>,
    /// Notes read ahead in one batch: each is handed out once, never after a
    /// write that could have changed it, and not after `PREFETCH_TTL`.
    notes: std::collections::BTreeMap<i64, Option<ObservedNote>>,
    notes_at: Option<Instant>,
}

/// A prefetched note older than this is read again.
const PREFETCH_TTL: Duration = Duration::from_secs(120);

impl StableReads {
    fn for_session(&mut self, epoch: Uuid) {
        if self.session != Some(epoch) {
            *self = Self {
                session: Some(epoch),
                ..Self::default()
            };
        }
    }

    fn take_prefetched(&mut self, note_id: i64) -> Option<Option<ObservedNote>> {
        if self.notes_at.is_some_and(|at| at.elapsed() > PREFETCH_TTL) {
            self.notes.clear();
            self.notes_at = None;
        }
        self.notes.remove(&note_id)
    }

    fn before_write(&mut self, variant: &str) {
        if !matches!(variant, "update_note" | "create_note" | "store_media") {
            let session = self.session;
            *self = Self {
                session,
                ..Self::default()
            };
        }
    }
}

fn rejected(error: String) -> PortFailure {
    // A companion `BRIDGE_*` refusal of the request itself queued nothing.
    if error.starts_with("ANKI_ACTION_REJECTED: labMutate: BRIDGE_") {
        PortFailure::Rejected(error)
    } else {
        PortFailure::Unknown(error)
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value, code: &str) -> Result<T> {
    serde_json::from_value(value).map_err(|_| code.to_owned())
}

/// Approval identity of a checkpoint export, distinct from plan approvals.
pub fn checkpoint_approval(operation: Uuid, binding: &CollectionBinding) -> Result<String> {
    canonical::digest(
        "checkpoint",
        &json!({"operation_id": operation, "lineage_id": binding.lineage_id,
                "session_epoch": binding.session_epoch}),
    )
    .map_err(|e| e.to_string())
}

/// Approval identity of a managed model install.
pub fn model_install_approval(operation: Uuid, manifest_digest: &str) -> Result<String> {
    canonical::digest(
        "model-install",
        &json!({"operation_id": operation, "manifest_digest": manifest_digest}),
    )
    .map_err(|e| e.to_string())
}

impl<'a> NativePort<'a> {
    /// Fails closed unless the companion passes `Client::native_verified`.
    pub fn connect(
        client: &'a Client,
        state_root: &Path,
        deadlines: NativeDeadlines,
        max_asset_bytes: u64,
    ) -> Result<Self> {
        let verified = client.native_verified()?;
        Ok(Self {
            client,
            state_root: state_root.to_owned(),
            deadlines,
            max_asset_bytes,
            stable: StableReads {
                session: Some(verified.session_epoch),
                ..StableReads::default()
            },
            verified,
            owner: None,
            sharing: false,
            shared: None,
            verified_at: None,
        })
    }

    /// Binding of the session verified at the last capability read.
    pub fn binding(&self) -> CollectionBinding {
        CollectionBinding {
            endpoint: self.client.endpoint(),
            profile_fingerprint: self.verified.profile_fingerprint.clone(),
            path_fingerprint: self.verified.path_fingerprint.clone(),
            bridge_id: self.verified.bridge_id,
            lineage_id: self.verified.lineage_id,
            session_epoch: self.verified.session_epoch,
            capability_digest: self.verified.manifest_digest.clone(),
        }
    }

    pub fn refresh(&mut self) -> Result<CollectionBinding> {
        self.verified = self.client.native_verified()?;
        self.verified_at = Some(Instant::now());
        self.stable.for_session(self.verified.session_epoch);
        Ok(self.binding())
    }

    fn inspect(&self, kind: &str, params: Value) -> Result<Value> {
        self.client
            .native_inspect(self.verified.session_epoch, kind, params)
    }

    /// Checkpoint scope manifest for these notes and extra models, observed natively.
    pub fn scope(
        &self,
        note_ids: &[i64],
        model_ids: &[i64],
        requirement: CoverageRequirement,
    ) -> Result<ScopeManifest> {
        let value = self.inspect(
            "scope",
            json!({"note_ids": note_ids, "model_ids": model_ids, "requirement": requirement}),
        )?;
        let scope: ScopeManifest = decode(value, "ANKI_NATIVE_SCOPE_INVALID")?;
        scope.validate()?;
        Ok(scope)
    }

    /// Complete bounded note evidence (`inspection.py`): fields, model,
    /// every card with scheduling, FSRS state and review rows, and media.
    pub fn note_evidence(&self, note_id: i64) -> Result<Value> {
        self.inspect("note_evidence", json!({"note_id": note_id}))
    }

    fn owner_for(&mut self, binding: &CollectionBinding, approval: &str) -> Result<NativeOwner> {
        let binding = serde_json::to_value(binding).map_err(|e| e.to_string())?;
        let owner = self.client.native_begin(binding, approval)?;
        self.owner = Some(owner.clone());
        Ok(owner)
    }

    /// Hand one approved local asset to the companion's private staging
    /// directory (create-new, verified by hash); the companion reads it by
    /// digest and never receives a path.
    fn stage(&self, owner: &NativeOwner, staged_asset: &str, sha256: &str) -> Result<()> {
        if staged_asset != sha256
            || sha256.len() != 64
            || !sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("APPLY_MEDIA_STAGE_INVALID".into());
        }
        let bytes = linguist_store::Store::read_only(&self.state_root)?
            .asset(staged_asset, self.max_asset_bytes)?;
        if canonical::asset_digest(&bytes) != sha256 {
            return Err("APPLY_MEDIA_STAGE_INVALID".into());
        }
        let directory = PathBuf::from(&owner.staging_dir);
        let metadata =
            fs::symlink_metadata(&directory).map_err(|_| "ANKI_NATIVE_STAGING_INVALID")?;
        if !directory.is_absolute() || !metadata.is_dir() {
            return Err("ANKI_NATIVE_STAGING_INVALID".into());
        }
        let target = directory.join(sha256);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&target)
        {
            Ok(mut file) => {
                file.write_all(&bytes)
                    .map_err(|_| "ANKI_NATIVE_STAGING_WRITE_FAILED")?;
                file.sync_all()
                    .map_err(|_| "ANKI_NATIVE_STAGING_WRITE_FAILED")?;
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Content addressed: an existing file must hold exactly these bytes.
                let existing = fs::read(&target).map_err(|_| "ANKI_NATIVE_STAGING_INVALID")?;
                if canonical::asset_digest(&existing) == sha256 {
                    Ok(())
                } else {
                    Err("ANKI_NATIVE_STAGING_CONFLICT".into())
                }
            }
            Err(_) => Err("ANKI_NATIVE_STAGING_WRITE_FAILED".into()),
        }
    }

    /// Submit one envelope and poll until terminal or the deadline passes.
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &self,
        lineage_id: Uuid,
        operation_id: Uuid,
        session_epoch: Uuid,
        owner: &NativeOwner,
        approval: &str,
        variant: &str,
        payload: &[u8],
        deadline: Duration,
    ) -> std::result::Result<linguist_anki::native::NativeOperationStatus, PortFailure> {
        let payload = std::str::from_utf8(payload)
            .map_err(|_| PortFailure::Rejected("APPLY_PAYLOAD_INVALID".into()))?;
        let started = Instant::now();
        let mut status = self
            .client
            .native_mutate(
                lineage_id,
                operation_id,
                session_epoch,
                owner,
                approval,
                variant,
                payload,
            )
            .map_err(rejected)?;
        // A note write finishes in tens of milliseconds: poll soon, then back
        // off to the configured interval for long effects such as exports.
        let mut wait = Duration::from_millis(10).min(self.deadlines.poll);
        // A companion row stays `running` when Anki quits under it (WP-24:
        // Anki restarted six minutes into a checkpoint export, and the poll
        // waited out the 30-minute export deadline on a worker that was
        // gone). Anki's collection session is looked at every twenty poll
        // intervals: a new session epoch means the worker ended with the old
        // one, so the outcome is reported unknown at once.
        let session_check = self.deadlines.poll * 20;
        let mut session_checked = Instant::now();
        while matches!(
            status.state,
            NativeOperationState::Queued | NativeOperationState::Running
        ) {
            if started.elapsed() >= deadline {
                return Err(PortFailure::Unknown(format!(
                    "ANKI_NATIVE_TIMEOUT: operation {operation_id} still {:?} after {}s",
                    status.state,
                    deadline.as_secs()
                )));
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(self.deadlines.poll);
            if session_checked.elapsed() >= session_check {
                session_checked = Instant::now();
                if let Ok(now) = self.client.native_verified()
                    && now.session_epoch != session_epoch
                {
                    return Err(PortFailure::Unknown(format!(
                        "ANKI_NATIVE_SESSION_ENDED: operation {operation_id} was {:?} when \
                         Anki's collection session {session_epoch} ended (now {})",
                        status.state, now.session_epoch
                    )));
                }
            }
            status = match self.client.native_observe(lineage_id, operation_id) {
                Ok(NativeObservation::Present(status)) => status,
                Ok(NativeObservation::Absent) => {
                    return Err(PortFailure::Unknown(
                        "ANKI_NATIVE_LEDGER_ROW_MISSING after acceptance".into(),
                    ));
                }
                // Status reads are idempotent: a transient transport failure
                // (Anki busy, for example while a large export closes the
                // collection) is retried until the deadline, never treated
                // as an outcome.
                Err(error)
                    if (error.starts_with("ANKI_DEPENDENCY_UNAVAILABLE")
                        || error.starts_with("ANKI_READ_TIMEOUT"))
                        && started.elapsed() < deadline =>
                {
                    continue;
                }
                Err(error) => return Err(PortFailure::Unknown(error)),
            };
        }
        Ok(status)
    }
}

fn native_status(status: &linguist_anki::native::NativeOperationStatus) -> NativeStatus {
    match status.state {
        NativeOperationState::Queued => NativeStatus::Queued,
        NativeOperationState::Running => NativeStatus::Running,
        NativeOperationState::Verified => NativeStatus::Verified,
        NativeOperationState::Unknown => NativeStatus::Unknown {
            reason: status.reason.clone().unwrap_or_default(),
        },
        NativeOperationState::FailedBeforeWrite => {
            let code = status
                .receipt
                .as_ref()
                .and_then(|r| r["code"].as_str())
                .unwrap_or_default();
            NativeStatus::FailedBeforeWrite {
                reason: format!(
                    "{}{}{code}",
                    status.reason.clone().unwrap_or_default(),
                    if code.is_empty() { "" } else { ": " }
                ),
            }
        }
    }
}

impl ApplyPort for NativePort<'_> {
    fn execution_binding(&mut self) -> Result<CollectionBinding> {
        if self.sharing
            && self
                .verified_at
                .is_some_and(|at| at.elapsed() < BINDING_TTL)
        {
            return Ok(self.binding());
        }
        self.refresh()
    }
    fn mutation_variants(&mut self) -> Result<Vec<String>> {
        Ok([
            "install_model",
            "export_checkpoint",
            "store_media",
            "create_note",
            "update_note",
            "restore_note",
            "delete_unstudied_created_note",
            "delete_merged_note",
            "recreate_deleted_note",
        ]
        .map(str::to_owned)
        .to_vec())
    }
    fn begin(&mut self, binding: &CollectionBinding, approval_digest: &str) -> Result<OwnerToken> {
        if binding != &self.binding() {
            return Err("ANKI_NATIVE_BINDING_STALE: refresh the execution binding first".into());
        }
        if self.sharing
            && let Some((approval, token)) = &self.shared
            && approval == approval_digest
        {
            return Ok(token.clone());
        }
        let owner = self.owner_for(binding, approval_digest)?;
        let token = OwnerToken {
            token: owner.owner_token,
            fence: owner.fence,
        };
        if self.sharing {
            self.shared = Some((approval_digest.to_owned(), token.clone()));
        }
        Ok(token)
    }
    fn share_owner(&mut self, on: bool) {
        self.sharing = on;
        self.verified_at = None;
        if !on && let Some((_, token)) = self.shared.take() {
            let _ = self.client.native_end(token.token, token.fence);
            if self
                .owner
                .as_ref()
                .is_some_and(|o| o.owner_token == token.token)
            {
                self.owner = None;
            }
        }
    }
    fn end(&mut self, owner: &OwnerToken) -> Result<()> {
        if self.sharing
            && self
                .shared
                .as_ref()
                .is_some_and(|(_, held)| held.token == owner.token)
        {
            return Ok(());
        }
        self.client.native_end(owner.token, owner.fence)?;
        if self
            .owner
            .as_ref()
            .is_some_and(|o| o.owner_token == owner.token)
        {
            self.owner = None;
        }
        Ok(())
    }
    fn prefetch_notes(&mut self, note_ids: &[i64]) {
        let ids: Vec<i64> = note_ids.iter().copied().take(200).collect();
        // An older add-on refuses the `notes` kind: reads stay one by one.
        let Ok(value) = self.inspect("notes", json!({"note_ids": ids})) else {
            return;
        };
        let Ok(read) = decode::<Vec<Option<ObservedNote>>>(value, "ANKI_NATIVE_NOTE_INVALID")
        else {
            return;
        };
        if read.len() != ids.len() {
            return;
        }
        self.stable.notes = ids.into_iter().zip(read).collect();
        self.stable.notes_at = Some(Instant::now());
    }
    fn note(&mut self, note_id: i64) -> Result<Option<ObservedNote>> {
        if let Some(known) = self.stable.take_prefetched(note_id) {
            return Ok(known);
        }
        decode(
            self.inspect("note", json!({"note_id": note_id}))?,
            "ANKI_NATIVE_NOTE_INVALID",
        )
    }
    fn notes_tagged(&mut self, tag: &str) -> Result<Vec<ObservedNote>> {
        decode(
            self.inspect("notes_tagged", json!({"tag": tag}))?,
            "ANKI_NATIVE_NOTE_INVALID",
        )
    }
    fn models_named(&mut self, name: &str) -> Result<Vec<ObservedModel>> {
        if let Some(known) = self.stable.models.get(name) {
            return Ok(known.clone());
        }
        let read: Vec<ObservedModel> = decode(
            self.inspect("models_named", json!({"name": name}))?,
            "ANKI_NATIVE_MODEL_INVALID",
        )?;
        self.stable.models.insert(name.to_owned(), read.clone());
        Ok(read)
    }
    fn deck(&mut self, name: &str) -> Result<Option<ObservedDeck>> {
        if let Some(known) = self.stable.decks.get(name) {
            return Ok(known.clone());
        }
        let read: Option<ObservedDeck> = decode(
            self.inspect("deck", json!({"name": name}))?,
            "ANKI_NATIVE_DECK_INVALID",
        )?;
        self.stable.decks.insert(name.to_owned(), read.clone());
        Ok(read)
    }
    fn media(&mut self, filename: &str) -> Result<Option<ObservedMedia>> {
        decode(
            self.inspect("media", json!({"filename": filename}))?,
            "ANKI_NATIVE_MEDIA_INVALID",
        )
    }
    fn media_bytes(&mut self, filename: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        let value = self.inspect(
            "media_bytes",
            json!({"filename": filename, "max_bytes": max_bytes.min(64 << 20)}),
        )?;
        let Some(text) = value.as_str() else {
            return if value.is_null() {
                Ok(None)
            } else {
                Err("ANKI_NATIVE_MEDIA_INVALID".into())
            };
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|_| "ANKI_NATIVE_MEDIA_INVALID")?;
        if bytes.len() as u64 > max_bytes {
            return Err("ANKI_MEDIA_TOO_LARGE".into());
        }
        Ok(Some(bytes))
    }
    fn mutate(
        &mut self,
        request: &MutationRequest,
    ) -> std::result::Result<NativeStatus, PortFailure> {
        self.stable.before_write(request.effect.variant());
        let owner = match &self.owner {
            Some(owner)
                if owner.owner_token == request.owner.token
                    && owner.fence == request.owner.fence =>
            {
                owner.clone()
            }
            _ => return Err(PortFailure::Rejected("ANKI_NATIVE_OWNER_STALE".into())),
        };
        if let Effect::StoreMedia {
            staged_asset,
            sha256,
            ..
        } = &request.effect
        {
            self.stage(&owner, staged_asset, sha256)
                .map_err(PortFailure::Rejected)?;
        }
        let payload = request.effect.wire_bytes().map_err(PortFailure::Rejected)?;
        if canonical::asset_digest(&payload) != request.payload_digest {
            return Err(PortFailure::Rejected(
                "APPLY_PAYLOAD_DIGEST_MISMATCH".into(),
            ));
        }
        let submitted = self.submit(
            request.binding.lineage_id,
            request.operation_id,
            request.binding.session_epoch,
            &owner,
            &request.approval_digest,
            request.effect.variant(),
            &payload,
            self.deadlines.operation,
        );
        let status = match submitted {
            Ok(status) => status,
            Err(failure) => {
                // A failed or unknown write ends the shared owner: the next
                // item begins a fresh one rather than trusting this one.
                if self.sharing && self.shared.is_some() {
                    self.share_owner(false);
                    self.sharing = true;
                }
                self.verified_at = None;
                return Err(failure);
            }
        };
        if status.payload_digest != request.payload_digest {
            return Err(PortFailure::Unknown(
                "ANKI_NATIVE_PAYLOAD_CONFLICT: ledger row holds another payload".into(),
            ));
        }
        Ok(native_status(&status))
    }
    fn status(&mut self, operation_id: Uuid) -> Result<NativeStatus> {
        match self
            .client
            .native_observe(self.verified.lineage_id, operation_id)?
        {
            NativeObservation::Absent => Ok(NativeStatus::Absent),
            NativeObservation::Present(status) => Ok(native_status(&status)),
        }
    }
}

fn copy_verified(source: &Path, destination: &Path, size: u64, sha256: &str) -> Result<()> {
    let mut input = File::open(source).map_err(|_| "CHECKPOINT_EXPORT_UNREADABLE")?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(destination)
        .map_err(|_| "CHECKPOINT_EXPORT_DESTINATION_INVALID")?;
    let mut hash = <sha2::Sha256 as sha2::Digest>::new();
    let mut total = 0u64;
    let mut chunk = vec![0u8; 1 << 20];
    loop {
        let count = input
            .read(&mut chunk)
            .map_err(|_| "CHECKPOINT_EXPORT_UNREADABLE")?;
        if count == 0 {
            break;
        }
        total += count as u64;
        sha2::Digest::update(&mut hash, &chunk[..count]);
        output
            .write_all(&chunk[..count])
            .map_err(|_| "CHECKPOINT_EXPORT_WRITE_FAILED")?;
    }
    output
        .sync_all()
        .map_err(|_| "CHECKPOINT_EXPORT_WRITE_FAILED")?;
    if total != size || format!("{:x}", sha2::Digest::finalize(hash)) != sha256 {
        return Err("CHECKPOINT_EXPORT_CLAIM_MISMATCH".into());
    }
    Ok(())
}

impl CheckpointExporter for NativePort<'_> {
    /// Native `export_checkpoint` into the companion's private exports
    /// directory, then a verified create-new copy to the requested path.
    fn export_checkpoint(
        &mut self,
        request: &ExportRequest,
    ) -> std::result::Result<ExportClaim, PortFailure> {
        let binding = self.refresh().map_err(PortFailure::Rejected)?;
        if !crate::apply::same_collection(&binding, &request.binding)
            || binding.session_epoch != request.binding.session_epoch
        {
            return Err(PortFailure::Rejected("CHECKPOINT_BINDING_MISMATCH".into()));
        }
        let approval =
            checkpoint_approval(request.operation_id, &binding).map_err(PortFailure::Rejected)?;
        let owner = self
            .owner_for(&binding, &approval)
            .map_err(PortFailure::Rejected)?;
        let payload = canonical::bytes(&json!({
            "schema_version": 1, "variant": "export_checkpoint",
            "body": {"include_media": request.include_media, "include_scheduling": true},
        }))
        .map_err(|e| PortFailure::Rejected(e.to_string()))?;
        let result = self.submit(
            binding.lineage_id,
            request.operation_id,
            binding.session_epoch,
            &owner,
            &approval,
            "export_checkpoint",
            &payload,
            self.deadlines.export,
        );
        let _ = self.client.native_end(owner.owner_token, owner.fence);
        self.owner = None;
        let status = result?;
        if status.state != NativeOperationState::Verified {
            return Err(PortFailure::Rejected(format!(
                "CHECKPOINT_EXPORT_NOT_VERIFIED: {}",
                native_status(&status).reason()
            )));
        }
        let receipt = status.receipt.unwrap_or(Value::Null);
        let (Some(path), Some(size), Some(sha256)) = (
            receipt["path"].as_str(),
            receipt["size_bytes"].as_u64(),
            receipt["sha256"].as_str(),
        ) else {
            return Err(PortFailure::Unknown(
                "CHECKPOINT_EXPORT_RECEIPT_INVALID".into(),
            ));
        };
        if let Err(code) = copy_verified(Path::new(path), &request.destination, size, sha256) {
            // Never leave an unverified copy at the requested path.
            if code != "CHECKPOINT_EXPORT_DESTINATION_INVALID" {
                let _ = fs::remove_file(&request.destination);
            }
            return Err(PortFailure::Rejected(code));
        }
        // The companion copy is no longer needed once the verified copy exists.
        let _ = fs::remove_file(path);
        Ok(ExportClaim {
            path: request.destination.clone(),
            size_bytes: size,
            sha256: sha256.to_owned(),
        })
    }
}

impl NativeStatus {
    fn reason(&self) -> String {
        match self {
            Self::FailedBeforeWrite { reason } | Self::Unknown { reason } => reason.clone(),
            other => format!("{other:?}"),
        }
    }
}

impl ModelPort for NativePort<'_> {
    fn models_named(&mut self, name: &str) -> Result<Vec<ObservedModel>> {
        ApplyPort::models_named(self, name)
    }
    fn install_model(
        &mut self,
        request: &ModelInstallRequest,
    ) -> std::result::Result<i64, PortFailure> {
        // This write changes what a model-by-name read returns.
        self.stable.before_write("install_model");
        let binding = self.refresh().map_err(PortFailure::Rejected)?;
        if !crate::apply::same_collection(&binding, &request.binding) {
            return Err(PortFailure::Rejected(
                "MODEL_INSTALL_BINDING_MISMATCH".into(),
            ));
        }
        let approval = model_install_approval(request.operation_id, &request.manifest_digest)
            .map_err(PortFailure::Rejected)?;
        let owner = self
            .owner_for(&binding, &approval)
            .map_err(PortFailure::Rejected)?;
        let payload = canonical::bytes(&json!({
            "schema_version": 1, "variant": "install_model",
            "body": {"manifest": request.manifest, "manifest_digest": request.manifest_digest,
                     "expected_absent": request.expected_absent},
        }))
        .map_err(|e| PortFailure::Rejected(e.to_string()))?;
        let result = self.submit(
            binding.lineage_id,
            request.operation_id,
            binding.session_epoch,
            &owner,
            &approval,
            "install_model",
            &payload,
            self.deadlines.operation,
        );
        let _ = self.client.native_end(owner.owner_token, owner.fence);
        self.owner = None;
        let status = result?;
        match status.state {
            NativeOperationState::Verified => status
                .receipt
                .as_ref()
                .filter(|r| r["manifest_digest"] == request.manifest_digest.as_str())
                .and_then(|r| r["model_id"].as_i64())
                .ok_or_else(|| PortFailure::Unknown("MODEL_INSTALL_RECEIPT_INVALID".into())),
            NativeOperationState::FailedBeforeWrite => {
                Err(PortFailure::Rejected(native_status(&status).reason()))
            }
            _ => Err(PortFailure::Unknown(native_status(&status).reason())),
        }
    }
    fn update_model(
        &mut self,
        request: &ModelUpdateRequest,
    ) -> std::result::Result<i64, PortFailure> {
        // This write changes what a model-by-name read returns.
        self.stable.before_write("update_model");
        let binding = self.refresh().map_err(PortFailure::Rejected)?;
        if !crate::apply::same_collection(&binding, &request.binding) {
            return Err(PortFailure::Rejected(
                "MODEL_INSTALL_BINDING_MISMATCH".into(),
            ));
        }
        let approval = model_install_approval(request.operation_id, &request.manifest_digest)
            .map_err(PortFailure::Rejected)?;
        let owner = self
            .owner_for(&binding, &approval)
            .map_err(PortFailure::Rejected)?;
        let payload = canonical::bytes(&json!({
            "schema_version": 1, "variant": "update_model",
            "body": {"manifest": request.manifest, "manifest_digest": request.manifest_digest,
                     "model_id": request.model_id,
                     "expected_prior_digest": request.expected_prior_digest},
        }))
        .map_err(|e| PortFailure::Rejected(e.to_string()))?;
        let result = self.submit(
            binding.lineage_id,
            request.operation_id,
            binding.session_epoch,
            &owner,
            &approval,
            "update_model",
            &payload,
            self.deadlines.operation,
        );
        let _ = self.client.native_end(owner.owner_token, owner.fence);
        self.owner = None;
        let status = result?;
        match status.state {
            NativeOperationState::Verified => status
                .receipt
                .as_ref()
                .filter(|r| r["manifest_digest"] == request.manifest_digest.as_str())
                .and_then(|r| r["model_id"].as_i64())
                .filter(|id| *id == request.model_id)
                .ok_or_else(|| PortFailure::Unknown("MODEL_UPDATE_RECEIPT_INVALID".into())),
            NativeOperationState::FailedBeforeWrite => {
                Err(PortFailure::Rejected(native_status(&status).reason()))
            }
            _ => Err(PortFailure::Unknown(native_status(&status).reason())),
        }
    }
    fn operation_evidence(&mut self, operation_id: Uuid) -> Result<OperationEvidence> {
        match self
            .client
            .native_observe(self.verified.lineage_id, operation_id)?
        {
            NativeObservation::Absent => Ok(OperationEvidence::Absent),
            NativeObservation::Present(status) => match status.state {
                NativeOperationState::FailedBeforeWrite => Ok(OperationEvidence::FailedBeforeWrite),
                NativeOperationState::Verified => {
                    let receipt = status.receipt.unwrap_or(Value::Null);
                    match (
                        receipt["model_id"].as_i64(),
                        receipt["manifest_digest"].as_str(),
                    ) {
                        (Some(model_id), Some(digest)) => Ok(OperationEvidence::Created {
                            model_id,
                            manifest_digest: digest.to_owned(),
                        }),
                        _ => Err("MODEL_INSTALL_RECEIPT_INVALID".into()),
                    }
                }
                state => Err(format!(
                    "MODEL_INSTALL_EVIDENCE_PENDING: companion reports {state:?}"
                )),
            },
        }
    }
}

#[cfg(test)]
mod stable_read_tests {
    use super::StableReads;
    use uuid::Uuid;

    fn filled(session: Uuid) -> StableReads {
        let mut reads = StableReads::default();
        reads.for_session(session);
        reads.decks.insert("Japanese".into(), None);
        reads
    }

    #[test]
    fn note_writes_keep_the_reads_and_anything_else_clears_them() {
        let session = Uuid::new_v4();
        for variant in ["update_note", "create_note", "store_media"] {
            let mut reads = filled(session);
            reads.before_write(variant);
            assert_eq!(reads.decks.len(), 1, "{variant}");
        }
        for variant in [
            "install_model",
            "update_model",
            "restore_note",
            "delete_merged_note",
            "recreate_deleted_note",
            "delete_unstudied_created_note",
            "something_new",
        ] {
            let mut reads = filled(session);
            reads.before_write(variant);
            assert!(reads.decks.is_empty(), "{variant}");
            assert_eq!(reads.session, Some(session));
        }
    }

    #[test]
    fn a_prefetched_note_is_handed_out_once() {
        let mut reads = filled(Uuid::new_v4());
        reads.notes.insert(7, None);
        reads.notes_at = Some(std::time::Instant::now());
        assert_eq!(reads.take_prefetched(7), Some(None));
        assert_eq!(reads.take_prefetched(7), None, "a second read goes live");
        assert_eq!(reads.take_prefetched(8), None, "never prefetched");
    }

    #[test]
    fn a_prefetched_note_survives_note_writes_but_not_other_writes() {
        let session = Uuid::new_v4();
        let mut reads = filled(session);
        reads.notes.insert(7, None);
        reads.notes_at = Some(std::time::Instant::now());
        reads.before_write("update_note");
        assert_eq!(reads.notes.len(), 1);
        reads.before_write("restore_note");
        assert!(reads.notes.is_empty());
    }

    #[test]
    fn a_stale_prefetch_is_read_again() {
        let mut reads = filled(Uuid::new_v4());
        reads.notes.insert(7, None);
        reads.notes_at = std::time::Instant::now()
            .checked_sub(super::PREFETCH_TTL + std::time::Duration::from_secs(1));
        assert_eq!(reads.take_prefetched(7), None);
        assert!(reads.notes.is_empty());
    }

    #[test]
    fn a_new_session_starts_the_reads_over() {
        let mut reads = filled(Uuid::new_v4());
        reads.for_session(reads.session.unwrap());
        assert_eq!(reads.decks.len(), 1);
        reads.for_session(Uuid::new_v4());
        assert!(reads.decks.is_empty());
    }
}
