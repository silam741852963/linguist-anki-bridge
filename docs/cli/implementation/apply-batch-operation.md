# Apply: one fenced operation per batch (design for review)

Status: **decided 2026-11-30: not built.** The shared owner per job run, the per-job binding and plan memo, and the batched `labInspect kind=notes` read (live-tested in a disposable Anki) are in the working tree. The per-batch fenced write was weighed against the measurements below and declined: the gain is about 1 s per batch against 25 to 37 s, and the cost is a protocol revision plus a multi-operation crash surface on the live collection. Revisit only if the `create_*` and `check_*` traces show the remaining time is per-note add-on round trips. This document is the design to start from.

## What is slow today, and what is not known

A native note write is cheap (about 11 ms from queue to verified). A batch of six notes takes 25 to 37 s in `jobs run`, of which about 6 s is CPU, so most of it is waiting. The measured split by stage does not exist yet: `LINGUIST_APPLY_TRACE` (see `jobs.md`) records it, and the first live numbers will come from the one-shot check scheduled for 01:52. Candidates for the waiting time, in the order I suspect them:

1. `archive_source_media`: each media file a note references is read as base64 through JSON and stored in the state database (76 GB).
2. Store writes that each fsync (`publish_apply_operation`, snapshot, `append_journal`, one `advance` per state).
3. Per-note add-on round trips: owner begin and end (now shared), submit, status polls, read-back.

A per-batch operation only attacks the third group. If the trace shows the time is in the first two, this design would not pay for its risk, and the review should say so.

## Measured (2026-11-30, 30 notes, shared owner on)

`LINGUIST_APPLY_TRACE` over 30 applied notes. Per note, inside `apply_item_with`:

| Stage | Mean | Max |
| --- | --- | --- |
| `check_item` (authorize, binding, preflight, checkpoint) | 734 ms | 4,723 ms |
| `drive_steps` (media store, note write, read-back) | 414 ms | 1,007 ms |
| `snapshot` (including media archive, 153 ms, 2.7 files, 82 KB) | 158 ms | 415 ms |
| `finish` | 40 ms | 102 ms |
| `publish_intent` | 12 ms | 16 ms |
| `begin_owner` | 9 ms | 101 ms |
| `journal_open`, `end_owner` | 2 ms, 0 ms | 4 ms, 0 ms |

A note costs about 1.1 s median, 1.4 s mean in these stages. Findings:

- **Media archiving is not the cost** (the first suspect above): 153 ms for 2.7 small files.
- **The write itself is not the cost either.** `drive_steps` is 414 ms per note including the media store and the read-back; a per-batch write could save part of the submit, poll and fsync share of that, at most a few hundred ms per note.
- **`check_item` is the largest per-note stage** (734 ms), mostly plan load and validation (`authorize_role` loads and validates the whole plan for every item) and live reads. It is cut more by memoising per job than by batching writes.
- **Most of a batch's wall time is outside `apply_item_with`.** A one-note batch took about 10 s although its stages sum to about 1.1 s. Per batch the engine also ran `backup list --limit 50` (2.1 s; 0.3 s at 5, 0.08 s at 1), `jobs create`, process starts and a 3 s pause. The list limit is now 5.

Recommendation: do **not** build the per-batch fenced write now. It adds a crash-recovery surface for a saving that the numbers put well below the per-batch overhead already being cut. Revisit after the next trace shows `check_item` split into `check_authorize`, `check_binding`, `check_preflight` and `check_checkpoint`.

## Constraints found in the code (2026-11-30)

Reading the add-on ledger and the CLI contract check shows that the batch call is a **protocol revision**, not a local change:

- **The ledger is strictly serial.** `queue_new` refuses any new operation while another is `queued` or `running` (`BRIDGE_OPERATION_PENDING`, through `_in_flight`). A batch of rows needs that rule relaxed to "one batch in flight", with `mark_running` for entry *k* still requiring entries before it to be terminal. The same rule is what lets `reconcile` assume at most one uncertain operation per lineage; a batch makes up to 8 possible, so reconcile's single-operation assumption needs a review.
- **The action list is closed and pinned.** `native.rs` validates a declared set of seven actions (`known`), `protocol.py` declares the same seven, and the capability fixtures under `contracts/v2/fixtures/` pin them. A new `labMutateBatch` (and `labOperationStatuses`) changes the manifest, the fixtures and the schema, and needs a protocol version decision (`lab-native-v1` to a successor, or an additive capability flag).
- **The variant list is full.** The manifest allows at most 10 mutation variants and has 10, so a batch cannot be a new variant; it has to be a new action.
- **The Rust side cannot slot a batch in without splitting the step driver.** `drive` marks a step `RequestStarted`, calls `mutate`, then reads back, one step at a time. A batch needs `RequestStarted` recorded for every note first, one submit, then per-note accounting, so `dispatch` has to take a result it did not fetch itself.
- **It needs a real-Anki certification run.** The crash table above can only be exercised with fault injection in a disposable Anki (`native_faults_recover_through_reconcile` is the model).

None of this is a reason it cannot be built. It is a reason it should be a scoped work package with its own contract revision and fault-injection tests, not a patch to the apply path.

## What must not change

These are the rules the batch has to keep, taken from the code as it is:

- **One ledger row per native operation**, keyed by `(lineage_id, operation_id)`, with the payload digest stored. A repeated submit of the same operation ID with the same payload returns the existing row; a different payload is `ANKI_NATIVE_PAYLOAD_CONFLICT`.
- **The row state machine** in the add-on ledger: `queued`, `running`, then `verified`, `unknown` or `failed_before_write`. `unknown` means an effect may have happened and the read-back did not complete.
- **Owner and fence on every operation.** `_execute` fails the row before any write (`BRIDGE_OWNER_STALE`) if the current owner token or fence differs from the one the row was queued under.
- **Unknown stops the run.** `apply_items` stops at `APPLY_OUTCOME_UNKNOWN`, the journal goes to `NeedsRecovery`, and only `reconcile` (observe, then verify or resolve) closes it. Nothing is retried blindly.
- **Per-note durability before the write.** Each note has its own intent record, snapshot and journal before its effect is submitted.
- **Per-note read-back.** A note counts as applied only after its own read-back matches its expected digest.

## Proposal: a batch envelope of independent child operations

The batch is a transport and scheduling unit, not a new kind of operation. Every note keeps its own operation ID, its own payload, its own ledger row and its own state. One new call carries several of them.

### Add-on

- A new call `labMutateBatch` takes the same fields as `labMutate` except `operation_id` and `payload`, which become a list of up to 8 `(operation_id, variant, payload)` entries sharing one owner, fence, session epoch and approved digest.
- It queues all entries in **one ledger transaction** (one fsync). Each entry is checked exactly as `queue_new` checks a single one. If any entry would be rejected (payload conflict, stale owner, malformed), **none** is queued and the call fails as a whole, so a batch is never half queued.
- It schedules **one** critical section on the main thread that runs `_execute` for the entries **in order**. Every entry still does its own preflight, effect and read-back, and ends in its own row state.
- **Halt rule:** if an entry ends `unknown` or `failed_before_write`, the entries after it that are still `queued` are moved to `failed_before_write` with reason `batch_halted`. Nothing after an uncertain write is attempted in the same critical section.
- `labOperationStatus` is unchanged and still answers per operation. A new `labOperationStatuses` returns the statuses of a list of operation IDs in one call.

### CLI

`apply_item_with` is one pass per note today: preflight, intent, snapshot, begin, write, read-back, finish. A batch needs the passes split into phases over the notes of one job run:

1. **Prepare, per note:** check, publish the intent, take the snapshot, open the journal. After this phase every note in the batch has the same durable state it has today just before its write. A note that fails here is reported and leaves the batch.
2. **Submit, once:** build the `labMutateBatch` call from the prepared notes (media steps first, then the note write, per note), submit, poll `labOperationStatuses` until every entry is terminal or the deadline passes.
3. **Account, per note:** run the existing read-back and `finish` for each note from its own row state, in order.

Only items with role `Standalone` and no inherited-card or split dependency are batched. Split groups (children before the anchor) and creates that depend on an earlier write in the same job keep the current one-by-one path.

## Crash and failure table

| Point | State left behind | Recovery |
| --- | --- | --- |
| Process dies in phase 1 | Some notes have intent and snapshot, no submit | Same as today per note: journal `Preflight`/`Checkpointed`, no write; `reconcile` finds the row absent and closes it |
| Submit call lost before the add-on answers | Rows may or may not be queued, all or none (one transaction) | `reconcile` observes each operation ID: absent means not written, present continues as below |
| Add-on dies mid-batch | Some rows `verified`, one `running`, the rest `queued` | On restart the add-on's existing recovery treats `running` as `unknown` (to verify in `operations.py` during the build); the queued rows were never started and are failed before write; reconcile observes each note |
| Effect done, read-back fails | One row `unknown`, later rows `batch_halted` | Journal `NeedsRecovery` for that note only; the halted notes are `failed_before_write` and retried by the job's normal retry rules |
| Owner or fence stale | Whole batch fails before write | `BRIDGE_OWNER_STALE` per row; nothing written |
| Anki restarts between submit and status | Statuses unreachable until it is back | Polling retries until the deadline, then the batch is `unknown` per unfinished row, never treated as an outcome |

The key property: because every note keeps its own row, journal and read-back, the unknown-state rules and `reconcile` need no new case. The only new states are `batch_halted` (a `failed_before_write` reason) and the all-or-nothing queue step.

## Expected gain and cost

Per batch of six notes the saving is at most five submit round trips, five owner begin/end pairs (already saved by the shared owner), the poll loops overlapping instead of running one after another, and five add-on fsyncs. At the measured 25 ms per round trip and 10 ms first poll this is of the order of one second per batch, against 25 to 37 s today. **If the trace shows the time is in media archiving or store fsyncs, this change will not move the total.**

Cost: a new add-on call and a ledger transaction (add-on reinstall in live Anki, disposable-Anki certification), a three-phase rewrite of `apply_item_with` for the batched path, new fault-injection tests for each row of the table, and a changelog and `jobs.md` update.

## Decisions needed from the reviewer

1. Is an all-or-nothing queue step acceptable, or must a bad entry be rejected alone while the rest proceed?
2. Is the `batch_halted` rule right (stop the rest of the batch after any `unknown` or `failed_before_write`), or should independent notes continue after a `failed_before_write`?
3. Batch size cap (proposed 8) and whether media-storing steps may share a batch with note writes.
4. Whether to wait for the stage timings before building (recommended): the build is substantial (add-on call, three-phase apply, certification in a disposable Anki), and the timings may show it is not where the time goes.
