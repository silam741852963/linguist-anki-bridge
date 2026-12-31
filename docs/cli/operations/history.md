# History operations

Read [shared command rules](README.md) before implementing any handler.

## OP-48 — `snapshots list`

Inputs: Note/job/status filters/cursor.

Effects: Local read.

1. List immutable snapshots and linked post-state/restore receipts.

Result/failure: Unknown post-state clearly labelled. The shared wrapper supplies typed errors and leaves durable evidence for any started effect.

## OP-49 — `snapshots show SNAPSHOT`

Inputs: Snapshot ID.

Effects: Local read.

1. Verify stored checksums and archive presence.
2. Show original model/fields/tags/decks/cards/scheduler plus observed post-state/intermediate effects.

Result/failure: Missing evidence blocks dependent restore. The shared wrapper supplies typed errors and leaves durable evidence for any started effect.

## OP-50 — `snapshots restore SNAPSHOT`

Inputs: Optional --apply; conflict decisions bound to current digest.

Effects: Preview or journaled restore.

1. Run ALG-RESTORE preview/conflict checks.
2. With --apply create or resume restore journal and execute guarded effects. Imported legacy snapshots lacking verifiable binding/post-state are inspect/export only; no force fallback. After a session change in the same collection, ordinary resume refuses with `RESTORE_SESSION_CHANGED`. Run `snapshots restore SNAPSHOT --rebind --apply` (without `--decision`) to settle the old journal without sending collection mutations or taking a checkpoint: it adopts proven effects or closes unsent/proven-absent work with `RESTORE_CLOSED_BEFORE_WRITE`. A committed restore finalizes its target from its stored receipt. If closed, preview again and supply a fresh `--decision` for further writes. Pending native operations, effects without proof, and notes studied or edited after the restore landed remain in recovery; resume before studying. Closed partial restores remain listed as pending.

Result/failure: Restore receipt or needs_recovery; later study preserved. The shared wrapper supplies typed errors and leaves durable evidence for any started effect.

## OP-51 — `snapshots export SNAPSHOT`

Inputs: Create-new output bundle path.

Effects: Local file.

1. Gather immutable source/post-state/journal links and media bytes.
2. Export checksummed versioned bundle with private-content notice and secret redaction.

Result/failure: Recoverable evidence, not claimed full collection backup. The shared wrapper supplies typed errors and leaves durable evidence for any started effect.

Current implementation: `snapshots export SNAPSHOT --output FILE` re-reads and revalidates the immutable snapshot. It streams a 0600 create-new bundle `{manifest, manifest_digest, asset_data}` containing the originals, archives, media, after-state receipt and status, plus every linked original asset and, when an after-state receipt exists, its evidence and read-back observed-state assets in Base64, and publishes it with a no-overwrite link. The manifest declares `contains_private_note_content=true`, `full_collection_backup=false` and `apply_authorized=false`; the receipt gives the whole-file SHA-256.

## OP-52 — `backup create`

Inputs: Explicit scope/output; --apply required for Anki export/checkpoint action.

Effects: Preview or external checkpoint/local artifact.

1. Preview coverage and path without mutation endpoint.
2. With --apply bind identity/lease and execute ALG-BACKUP with journaled export intent.

Result/failure: Verified coverage receipt; unsupported/missing package fails. The shared wrapper supplies typed errors and leaves durable evidence for any started effect.

Current implementation: `backup create --scope affected|collection --output FILE [--scope-manifest FILE]` previews only. It validates the scope manifest (sorted unique note, card, note-type and media entries with SHA-1), checks that the output is an absolute create-new `.colpkg` path whose parent exists, and reports the coverage plan. Schema actions always escalate to a collection package with scheduling and media; content-only scopes also escalate because affected-scope deck packages are not implemented. `--apply` fails with `CAPABILITY_UNAVAILABLE` before any lease, journal, file or Anki request, because no tested native `export_checkpoint` adapter exists. The ALG-BACKUP orchestration behind it (`linguist_application::backup::create_checkpoint`) is complete over an injected export port and tested with fakes: it journals the export intent, requires a durable `request_started` before dispatch, checks the claimed path, size and SHA-256 against the actual file, inspects the package and every scope entry, runs a disposable restoration test, links the artifact create-new and only then saves an immutable receipt.

## OP-53 — `backup list`

Inputs: Scope/date filters.

Effects: Local read.

1. List receipts/checksum/coverage/restore-test status.

Result/failure: Unverified artifact is not a valid checkpoint. The shared wrapper supplies typed errors and leaves durable evidence for any started effect.

Current implementation: `backup list [--scope affected|collection] [--since YYYY-MM-DD|YYYY-MM-DDTHH:MM:SSZ] [--limit N]` reads stored receipts newest first without creating state (a missing state directory lists nothing). Each entry gives the path, SHA-256, size, coverage flags, scope digest, restoration status, count of later verifications and `checkpoint_eligible`, which is true only when the stored restoration test passed for the receipt's scope. Listing does not re-hash artifacts; the write gate does.

## OP-54 — `backup verify BACKUP`

Inputs: Receipt/file; optional disposable restore-test target.

Effects: Read file; explicit disposable-target test separately authorized.

1. Check checksum/package metadata/scope/assets.
2. Compare receipt coverage; mark verified only evidence supports it.
3. Never import backup into active user collection; restoration test requires isolated disposable environment.

Result/failure: Verification report; no claim of scheduler recovery from file presence alone. The shared wrapper supplies typed errors and leaves durable evidence for any started effect.

Current implementation: `backup verify RECEIPT_ID [--restore-test-target DIR]` re-hashes the registered artifact, compares size and SHA-256 with the receipt (a missing or changed file fails), re-inspects the package and re-checks the stored scope. With a target it repeats the disposable restoration test and appends the evidence to the receipt's verification log. `backup verify FILE [--scope-manifest FILE] [--restore-test-target DIR]` checks an unregistered package without creating state; it is always reported `checkpoint_eligible=false` because it has no collection binding or receipt. The restoration test decodes the package into a fresh private directory below the target, writes the collection and every media file, reopens them independently, checks SQLite integrity, every scope note/card/review count/note type and the media bytes again, then removes the directory. It does not use Anki's importer and never touches the active collection.

Available preliminary command: `backup inspect FILE` reads an existing current-format `.colpkg` and reports container, declared-media, decoded SQLite integrity and core Anki schema checks. The output includes note/card/review-log counts without proving source scope. It uses a private decoded collection scratch file in the configured existing directory and removes it on normal exit. It does not require a registered backup receipt, create local state, call Anki, restore a collection, or mark the file as a verified checkpoint. Its `checkpoint_eligible` is always false; scope checks and restoration tests belong to `backup verify` and to checkpoint creation. The file and decoded-entry limits, timeout and scratch directory are configurable through the backup settings group.
