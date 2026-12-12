---
title: Governed task resume status
description: Work card for the Supervisor board's governed task cards
updated: 2026-12-10
type: doc
category: planning
phase: all
status: active
audience: builders
tags: [worktree, lane, handoff]
---

# Governed task resume status

- Owner and role: Codex, desktop operator experience.
- Branch and worktree: `codex/governed-resume-status`, `.worktrees/governed-resume-status`.
- Owned paths: the governed card in `impulse-desktop/src/ui.rs`, its SSR tests in `impulse-desktop/tests/desktop_contract.rs`, and this card.
- Shared and out of scope: daemon process management, protocol, state transitions, launch/reassignment, and memory persistence.
- Existing contract: [ADR-0011](../../decisions/0011-governed-task-run-lifecycle.md).
- Acceptance: show a next action on the Supervisor card, distinguish superseded evidence from current evidence, and route the operator away from dead terminals. Require a coherent evidence chain before suggesting operator approval.
- Verification: use an isolated Cargo target, run the desktop contract tests and check the desktop host build. Use synthetic snapshot records throughout.
- Handoff: this is a read-side UI change. Restore the prior UI and SSR test diff to revert it.
