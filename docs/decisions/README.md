---
title: Architecture Decision Records
description: Decision index separating current control-plane authority from accepted historical phase-era scope
version: '1.5'
status: active
phase: all
type: reference
category: architecture
audience: builder
tags: [decisions, adr, architecture]
updated: 2026-09-26
last_updated: 2026-09-26
---

# Architecture Decision Records

> Decision index for Impulse. `Accepted` means the decision is preserved, not that every phase-era
> assumption remains current whole-product authority. Use [`VISION.md`](../../VISION.md),
> [`RUST-CANONICAL-CONTRACT.md`](../spec/RUST-CANONICAL-CONTRACT.md), and the most recent
> applicable ADR for current direction.

ADRs 0001-0005 were written for the early hook/memory and TypeScript/npm product shape. They remain
accepted records within that historical scope, but they do not override the Rust control plane,
registry-backed runtime identity, daemon truth, or the current Now/Next/Later roadmap.

## Decision Log

| # | Title | Decision status | Current authority | Date | Supersedes |
|---|-------|-----------------|-------------------|------|------------|
| [0001](0001-claude-code-primary.md) | Claude Code as primary agent | **Accepted** | Historical integration scope | 2026-02-20 | historical `0001-opencode-first` |
| [0002](0002-file-first-memory.md) | File-first memory (no DB in Phase 1) | **Accepted** | Historical Phase 1 memory scope | 2026-02-20 | historical `0002-unified-steward` |
| [0003](0003-progressive-search.md) | Progressive search (FTS5 then vectors) | **Accepted** | Historical phase framing; Rust contract owns current retrieval truth | 2026-02-20 | historical `0003-split-schema` |
| [0004](0004-extraction-strategy.md) | LLM extraction strategy | **Accepted** | Historical extraction scope | 2026-02-20 | -- |
| [0005](0005-distribution-model.md) | npm distribution model | **Accepted** | Historical distribution scope; superseded in practice by Rust | 2026-02-20 | -- |
| [0006](0006-hook-enhancement-conflict-resolution.md) | Hook enhancement conflict resolution | **Accepted** | Narrow hook/guardrail policy scope | 2026-03-31 | -- |
| [0007](0007-desktop-shell-stack.md) | Desktop shell stack | **Superseded** | Historical only | 2026-04-15 | -- |
| [0008](0008-dioxus-desktop-host.md) | Dioxus Desktop host | **Accepted** | Current desktop host authority | 2026-06-14 | 0007 |
| [0009](0009-reconcile-impulse-copies.md) | Reconcile duplicate Impulse codebases | **Accepted** | Current canonical-tree authority | 2026-06-25 | -- |
| [0010](0010-product-role-launch-contract.md) | Product role launch contract | **Accepted** | Current explicit role/task launch-preflight authority | 2026-07-13 | -- |
| [0011](0011-governed-task-run-lifecycle.md) | Daemon-owned governed task lifecycle | **Accepted** | Durable evidence/review state and operator-required acceptance | 2026-07-13 | -- |
| [0012](0012-daemon-owned-governed-runtime-producers.md) | Daemon-owned governed runtime producers | **Accepted** | Clean-Git Builder claims, detached daemon verification, and strict API-only Supervisor review | 2026-07-13 | -- |
| [0013](0013-deterministic-accepted-run-memory-candidates.md) | Deterministic accepted-run memory candidates | **Accepted** | Owner-only pending review projection and explicit no-promotion boundary | 2026-07-15 | -- |
| [0014](0014-work-item-and-comparative-settlement.md) | WorkItem identity and comparative settlement | **Proposed** | Proposed planning identity, fan-out effect bound, and four-part settlement record | 2026-08-10 | -- |
| [0015](0015-harness-owned-step-model.md) | Harness-owned step model choice | **Accepted** | Pure Impulse-owned per-step policy; applications retain inference and semantic authority | 2026-08-17 | -- |
| [0016](0016-governed-harness-evolution-plane.md) | Governed harness evolution plane | **Proposed** | Typed harness-patch candidates in an owner-only review ledger, review- or sandbox-gated evaluation, and no automatic promotion; draft | 2026-08-26 | -- |
| [0017](0017-canonical-loop-contract.md) | Canonical loop contract | **Proposed** | Typed loop budgets, breaker-evaluated stop conditions, and termination evidence for Ion tool loops; 0016 reserved by the drafted harness evolution plane | 2026-09-01 | -- |
| [0018](0018-socket-actor-provenance.md) | Socket actor provenance | **Proposed** | Peer credentials plus a per-run operator capability classify every daemon connection, so only an operator surface can mint `accepted` | 2026-09-02 | -- |
| [0019](0019-builder-staged-worktree-world-scope.md) | Builder staged-worktree world scope | **Proposed** | Declared `WorldScope`, a disposable staged Builder worktree, fast-forward-only promotion after operator acceptance, mediated (never structural) `filesystem.scoped` reporting, and the governed Builder loop binding; 0018 reserved by the socket actor-provenance lane | 2026-09-02 | -- |
| [0020](0020-scoped-memory-promotion-and-dismissal.md) | Scoped memory promotion and dismissal | **Proposed** | Operator-class promote/dismiss with receipts, an append-only hash-chained `MEMORY.jsonl`, a separate regenerated `GENOME_PROJECTION.md` that never rewrites the hand-curated `GENOME.md`, a status-preserving derivation migration, and promoted-only retrieval indexing | 2026-09-12 | -- |
| [0021](0021-monty-sandbox-for-calculator-and-python-exec.md) | Monty sandbox for calculator and python_exec | **Proposed** | `calculator`, `python_exec`, `calc`, and `exec` run Python in the in-process Monty interpreter with no filesystem, network, process, or host-function access; typed `fault` classes; MSRV 1.96; `monty-pool` crash isolation deferred | 2026-09-26 | -- |
| [0022](0022-typed-model-endpoints.md) | Typed model endpoints (protocol, not vendor) | **Proposed** | Endpoints are typed `{protocol, base_url, auth-by-env-name, model, max_output_tokens, capabilities}` values in named `config.json` profiles selected per role (ion, photon, orchestrator); stage 2 adds the `ModelProvider` trait, capability checks, one `EndpointPolicy` for retry/fallback/local-first routing, and Ion on endpoints | 2026-10-03 | -- |
| [0023](0023-sqlite-blackboard-off-context-state.md) | SQLite blackboard for off-context agent state | **Proposed** | Tool results over 4 KiB go to `.impulse/blackboard.db` and the model gets a reference it pages with `blackboard_fetch`; long governed claim summaries spill to a `blackboard:` artifact; Ion gains `blackboard_store`, `blackboard_fetch`, `search_tools`; orchestrator surface fixed at five tools | 2026-10-03 | -- |
| [0024](0024-orchestration-hierarchy.md) | Orchestration hierarchy (super orchestrator, workspace orchestrators, workers) | **Proposed** | A long-running super orchestrator and persistent per-workspace orchestrators delegate to tool-using workers; only bounded `AgentReport`s travel up and `Brief`s travel down; the cockpit shows full output from the blackboard and artifact store instead of any orchestrator's context; approval stays with the operator at every level | 2026-10-04 | -- |
| [0025](0025-control-plane-identity-adapters-and-routing.md) | Control-plane identity, runtime adapters, capabilities, routing, and grants | **Proposed** | Settles the boundary map's eight open directions together: a minted `ProjectId` and typed id chain, linked resume, a six-operation `RuntimeAdapter`, capability evidence that can only lower registry claims, one daemon per project with a typed `MessageEnvelope`, fixed per-run `RoleGrant`s, typed `Refused` codes, and cursor paging; records the reservation journal and ADR-0020 as built; draft with owner decisions listed | 2026-12-20 | -- |

## ADR Format

Each ADR follows the template:

```markdown
# ADR-NNNN: Title

## Status
Accepted | Superseded | Proposed

## Context
What problem does this solve?

## Decision
What did we decide?

## Consequences
What follows from this decision?
```

## Adding New ADRs

1. Use the next sequential number
2. Create in `docs/decisions/`
3. Update this table
4. If superseding an existing ADR, preserve the old file only if the archive path actually exists in the workspace; otherwise record the historical filename in plain text
