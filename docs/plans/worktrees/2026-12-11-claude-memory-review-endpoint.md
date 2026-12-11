---
title: Memory Review Endpoint
description: Wire ADR-0020's operator-class memory decision endpoint, a review-queue read, a CLI, and retrieval of promoted memory.
created: 2026-12-11
updated: 2026-12-11
author: James Pustorino
agent: claude/Claude Code
type: doc
status: active
summary: ADR-0020 shipped the state layer and request types for promoting or dismissing accepted-run memory candidates but no daemon handler, so nothing outside tests could decide a candidate, and promoted records never reached retrieval. Protocol v10 adds ListMemoryCandidates and the operator-class DecideMemoryCandidate, a memory-review CLI, a best-effort reindex after promotion, and a promoted scope on Ion's memory_search.
next_steps:
  - Review the branch; decide whether to open a PR.
  - Add Promote and Dismiss to the Dioxus Memory view once the desktop WIP lanes land (needs WorkbenchDaemonRequest mirror variants).
remaining:
  - Cockpit controls (ADR-0020 handoff).
  - End-to-end promote through the CLI against a real accepted governed run (unit and socket tests cover it; no live run was exercised).
open_questions:
  - Should the reindex after promotion be synchronous as here, or queued so a large index never delays the acknowledgement?
---

# Memory Review Endpoint

## Lane Facts

- Owner: Claude Code
- Role: Feature, ADR-0020 handoff rule 19
- Branch: `claude/memory-review-endpoint-20261211`
- Owned paths: `impulse-rs/src/daemon/memory_wiring.rs` (new), `impulse-rs/src/handlers/memory_review.rs` (new), `impulse-rs/impulse-ops/src/memory_wiring.rs`, `impulse-rs/src/state/memory_candidate.rs`, `impulse-rs/src/tooling/builtin/memory_search.rs`, request routing in `daemon/{protocol,handlers,mod}.rs`, `client/mod.rs`, `cli.rs`, `handlers/{mod,direct_dispatch,daemon_dispatch}.rs`, `tests/daemon_governed_wiring.rs`, protocol docs, this work card
- Shared paths touched: `impulse-ops/src/lib.rs` (protocol 9 to 10), `daemon/mod.rs` (one `pub mod` line)
- Avoided: `impulse-desktop` (uncommitted desktop WIP in other lanes)
- Acceptance: a non-operator connection can list the queue but is refused a decision with the ledger, log, and projection byte-identical; an operator promotion stamps `capability_authenticated`, appends one record, and reindexes it; a dismissal writes no record and no reindex; a stale ledger revision is a conflict; `memory_search` scope `promoted` returns promoted records
- Verification: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo test --no-default-features --lib`, `python3 docs/validate_docs.py --all`

## Decisions

- 2026-12-11: The decision handler checks the connection class before any state read, then stamps authentication from the class, mirroring `RecordOperatorDecision`.
- 2026-12-11: The reindex after promotion is best-effort: the decision has already committed, so a reindex failure is reported as `index_error` on the acknowledgement and logged, never turned into a failed decision.
- 2026-12-11: The review snapshot reads the ledger from disk without the storage lock, matching other read-model snapshots; the CAS revision on the decision protects against a stale read.
- 2026-12-11: The CLI resolves a unique candidate id prefix of at least 8 characters so an operator need not paste a 64-character digest.
- 2026-12-11: `WorkbenchDaemonRequest` is not extended, to keep the desktop's exhaustive matches untouched while other lanes hold desktop WIP.
