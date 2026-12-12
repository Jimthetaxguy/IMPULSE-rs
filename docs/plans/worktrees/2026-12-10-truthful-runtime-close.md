---
title: Governed runtime close after child exit
description: Work card for truthful-runtime-close
updated: 2026-12-10
type: doc
category: planning
phase: all
status: active
audience: builders
tags: [worktree, lane, handoff]
---

# Governed runtime close after child exit

## Lane Facts

- Owner and role: Codex, desktop PTY process lifecycle.
- Branch and worktree: `codex/truthful-runtime-close` in `.worktrees/truthful-runtime-close`.
- Base: `921f5c92ea2e3b3e907ceec47b1d61e7df4c6a63`.
- Owned paths: desktop `src/runtime.rs`, terminal `src/backend.rs`, and this work card.
- Shared paths: manifests, lockfiles, protocol, status and resume UI.
- Plan: Preserve the process-exit evidence required by ADR-0011 when Close wins the race with the PTY EOF callback.
- Acceptance: Closing an already-reaped process records Natural. Closing a live child still records OperatorCancelled. PTY reap bounds and refused-launch abort handling are preserved.
- Verification: Offline Cargo workspace check, build, tests, clippy, and formatting in an isolated target. Run the desktop close regression separately before and after the fix.

## Decisions

- Use a shell child and pause the PTY reader at event delivery to exercise Close after the child exits.

## Tests

- `cargo check --offline --workspace` passed.
- `cargo fmt --all -- --check` and `git diff --check` passed.
- `cargo test --offline -p impulse-desktop --lib test_close_` passed all six close tests.
- `cargo test --offline -p impulse-desktop -p impulse-term -- --quiet` passed 453 tests, with 1 ignored and 0 failed.
- `cargo build --offline --workspace` and `cargo clippy --offline --workspace --all-targets -- -D warnings` passed.
- The first workspace test attempt was stopped after nested Cargo subprocesses waited on build and package-cache locks. Five reported governed-producer failures all passed in isolation once the installed toolchain was put directly on PATH.
- `cargo test --offline --workspace` passed with the toolchain on PATH and `CARGO_NET_OFFLINE=true` inherited by nested Cargo subprocesses. Totals: 4,023 passed, 0 failed, 11 ignored. Log: `/tmp/impulse-lifecycle-offline.uX3r9Dt1/test.log`.

## Changes

- The terminal backend reports whether it confirmed exit before successfully requesting a kill. The reaping deadline and existing kill callers' signatures are preserved.
- The desktop Close handler uses that outcome to record Natural or OperatorCancelled. Launch aborts still follow their existing branch.
- The regression drives the Dioxus host's agent-close invoke using a real shell PTY and a synthetic governed-task gateway.

## Handoff Notes

- The pre-fix fixture reached RuntimeExited with OperatorCancelled for an already-exited child.
- The host-dispatched regression passed 15 consecutive repetitions after the lifecycle fix.
- The documentation checks report the same missing VISION markers and stale-doc errors on the base and worktree. Metadata validated for all 224 scanned docs, including this card.
- Keep the branch local for integration review. No publishing is part of this lane.
