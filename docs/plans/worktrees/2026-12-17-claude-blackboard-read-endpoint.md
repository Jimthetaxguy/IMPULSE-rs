---
title: Blackboard Read Endpoint
description: Serve ADR-0023's blackboard over the daemon as two read-only requests, with an `impulse-rs blackboard` CLI.
created: 2026-12-17
updated: 2026-12-17
author: James Pustorino
agent: claude/Claude Code
type: doc
status: active
summary: ADR-0023 left the blackboard reachable only through the file, so the cockpit and any client without filesystem access could not see spilled results. Protocol v11 adds ListBlackboardEntries and ReadBlackboardEntry, both read-only and open to every connection class, plus `impulse-rs blackboard list|read` (direct or --daemon) sharing one inspection module.
next_steps:
  - Review the branch and merge.
  - A cockpit view of the blackboard on top of the v11 read endpoint.
remaining:
  - Cockpit view (not started).
  - Store and delete over IPC are out of scope until rows carry an actor.
open_questions:
  - Should a client that forwards content to a model get a guard-scanned variant, or is framing it as untrusted enough?
---

# Blackboard Read Endpoint

## Lane Facts

- Owner: Claude Code
- Role: Feature, ADR-0023 known gap "No daemon IPC"
- Branch: `claude/blackboard-endpoint-20261217`
- Owned paths: `impulse-rs/impulse-ops/src/blackboard_wiring.rs` (new), `impulse-rs/src/blackboard/inspect.rs` (new), `impulse-rs/src/daemon/blackboard_wiring.rs` (new), `impulse-rs/src/handlers/blackboard.rs` (new), `Blackboard::list_at` in `src/blackboard/mod.rs`, request routing in `daemon/{protocol,handlers,mod}.rs`, `client/mod.rs`, `cli.rs`, `handlers/{mod,direct_dispatch,daemon_dispatch}.rs`, `tests/daemon_governed_wiring.rs`, protocol docs, this work card
- Shared paths touched: `impulse-ops/src/lib.rs` (protocol 10 to 11, two `WorkbenchDaemonRequest` variants), `daemon/mod.rs` (one `pub mod` line), `handlers/memory_review.rs` (`review_project_id` made `pub(crate)`)
- Acceptance: a non-operator socket can list and read; a project with no `blackboard.db` answers empty and the file is never created; expired rows are invisible; `prefix` is literal; a foreign `project_id` is refused with the daemon's own id; the CLI's text output cannot emit terminal escape sequences
- Verification: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --no-default-features --all-targets -- -D warnings`, `cargo test --workspace`, `cargo test --no-default-features --lib`, `python3 docs/validate_docs.py --all`

## Decisions

- 2026-12-17: Read-only. Writes stay with the agents doing the work under the insert-only rule; a remote write would need an actor on the row.
- 2026-12-17: Open to every connection class. Any agent in the project can already read the file.
- 2026-12-17: One project per daemon. A foreign `project_id` is refused with the expected id rather than answered.
- 2026-12-17: Pages default to 50 entries, at most 200, cursor-paged by key. Windows are at most 8192 bytes and reuse `blackboard_fetch`'s JSON-pointer projection.
- 2026-12-17: The prefix filter compares a substring instead of using `LIKE`, so `_` and `%` are never wildcards.
- 2026-12-17: Not guard-scanned on the way out; the protocol doc tells clients to frame content as untrusted.
- 2026-12-17: `WorkbenchDaemonRequest` gains the two variants so the desktop can call them later; the desktop's matches on it are non-exhaustive, so nothing there changes.
