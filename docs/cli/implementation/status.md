# Implementation status

Current state on 2027-01-02 (release 0.5.1, companion add-on 0.7.2, store schema 16). Earlier progress notes were removed from this page (review issue RI-07); every package's specification, completion audit and known limits are in the [consolidated package record](packages.md) and the `wp-*.md` files, and the history is in git. All 360 known limits of the packages are marked Resolved (101), Accepted with evidence (242) or Obsolete (17).

## What the CLI does

- **Prepare and review.** Vocabulary and grammar add and revamp (authored, dictionary and local generation sources), capture of existing notes with full archives, review decisions (including `plans resolve-history` for native card history), typed edits, grammar splits, validation, approval and export.
- **Read Anki.** Decks, models, notes, cards and media through AnkiConnect, profile-pinned.
- **Write Anki.** Through the verified `lab-native-v1` companion add-on (`dist/linguist-bridge.ankiaddon`, installed next to AnkiConnect): `plans bind` records the collection binding before approval; `apply --apply` (items and split groups), `snapshots restore --apply`, `jobs rollback --apply`, `recover reconcile --apply [--rebind]`, `backup create --apply` and `models install --apply` run their journaled orchestration under the collection-writer lease after a verified native checkpoint. Without a verified companion, API key, loopback endpoint and open profile, every write stops with `CAPABILITY_UNAVAILABLE` before any lease, journal or Anki request.
- **Recover.** Every uncertain native outcome is journaled and resolved by `recover reconcile OPERATION --apply`; nothing is re-sent blindly.
- **Jobs.** Prepare jobs capture and enrich every note with per-item checkpoints, and `plans resolve-batch` reviews a whole plan in one call; simulate/apply jobs run over the companion with one checkpoint per job, resume after a crash through reconcile and a follow-up job, and roll back as a group ([WP-21](wp-21.md)).
- **Campaigns.** A collection revamp campaign (`campaign create|run|status|approve|item|requeue|reopen|tune|wrap-up|close`, [WP-24](wp-24.md)) freezes the selected notes into batches and takes each through prepare, review, approval, apply and verification; it survives restarts and Anki crashes and merges duplicate notes. Campaign `42e5a4e4` revamped 18,957 notes of the user's collection and closed on 2026-12-31.
- **Drafting.** Codex and Claude Code draft through their CLIs, each capped at a share of its usage window (`llm.agents.*`); several notes go into one call. A local Ollama draft that fails a check is sent back to the same model up to `llm.repair_attempts` times.
- **Profiles, words and drills.** Part-of-speech tags and colours, `domains-v1` domains, register, connotation and transitivity partners (`plans classify`, `notes retag`, `models update`, [WP-27](wp-27.md)); the word harvester (`harvest …`, [WP-25](wp-25.md)); keigo drill cards (`plans convert-drill`, `models install japanese_drill`, [WP-28](wp-28.md)).

## Packages

All work packages WP-01–WP-17 are complete; WP-03 was completed by [WP-17](wp-17.md). Statuses, audits and known limits: [consolidated record](packages.md).

Later packages, each with its completion audit and known limits:
- Complete: [WP-18](wp-18.md), [WP-19](wp-19.md), [WP-20](wp-20.md) (flagged-card revamp, vocabulary split), [WP-21](wp-21.md) (apply jobs over the companion, full-pipeline prepare jobs, `plans resolve-batch`), [WP-22](wp-22.md) (Linguist Grammar v3), [WP-23](wp-23.md) (Linguist Grammar v4 with per-example audio).
- [WP-24](wp-24.md): collection revamp campaigns; the live campaign finished and closed on 2026-12-31.
- [WP-25](wp-25.md): word harvester, done and approved 2026-11-26.
- [WP-27](wp-27.md): card profiles and the three-level [domain taxonomy](wp-27-domains.md); every applied vocabulary note has a domain since 2027-01-02.
- [WP-28](wp-28.md): keigo drill cards (`Linguist Drill v1`); rolled out live, all 35 drills converted and applied.
- Planned: [WP-26](wp-26.md) (offline writing drills graded on the phone without an LLM, on the WP-28 drill foundation).

## Evidence

- [Release check 2027-01-01 (0.5.0)](https://github.com/silam741852963/linguist-anki-bridge/blob/cli-dev/docs/cli/evidence/release-2027-01-01-v0.5.0/README.md): all 14 gates pass, including EV-02 (every setting has a non-default behaviour test) and EV-11 (local model schema compliance 98.2%). The gate registry is [`resources/release-gates.json`](../../../resources/release-gates.json), embedded in the binary and reported by `doctor`.
- [Implementation pass review](https://github.com/silam741852963/linguist-anki-bridge/blob/cli-dev/docs/cli/review/implementation-pass-2026-10-06.md): review issues RI-01–RI-08 and what is proven against real Anki.
- [Invariant ownership](invariant-test-ownership.md), [operation coverage](op-coverage.md), [traceability](https://github.com/silam741852963/linguist-anki-bridge/blob/cli-dev/docs/cli/review/traceability.md), [setting coverage](../configuration/setting-coverage.md).
