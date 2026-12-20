---
title: "ADR-0025: Control-Plane Identity, Runtime Adapters, Capabilities, Routing, and Grants"
description: Settles the eight open control-plane questions together - stable ids, a minimum runtime adapter, capability evidence, per-project routing, role grants, typed refusals, and the remaining proofs
status: draft
created: 2026-12-20
updated: 2026-12-20
type: decision
category: architecture
phase: all
audience: builders
deciders: [Impulse Maintainers]
tags: [adr, identity, runtime-adapter, capabilities, routing, grants, protocol, governance]
---

# ADR-0025: Control-Plane Identity, Runtime Adapters, Capabilities, Routing, and Grants

## Status

Proposed. Nothing in the Decision section is built unless it says so. This is the "next architecture
ADR" that [ARCHITECTURE-CLARIFICATION.md](../ARCHITECTURE-CLARIFICATION.md) says must settle its
eight open directions together. It is a draft for the maintainers to accept, change, or reject rule
by rule; the questions that need an owner's call are listed under **Decisions for the maintainers**.

## Context

The architecture boundary map lists eight directions that are not implemented and must be decided
in one ADR, so that identities, adapters, capabilities, routing, and grants agree with each other.
Two of the eight have since been built, which narrows this ADR:

- **Crash-safe producer replay is built.** `src/state/producer_reservation.rs` keeps a digest-checked
  reservation journal (`PRODUCER_RESERVATIONS.json`, schema v2), and daemon startup reconciles open
  reservations to `NeedsRerun` with a task event.
- **Candidate promotion and dismissal are built.** ADR-0020 is implemented: operator-class
  `DecideMemoryCandidate`, the append-only `MEMORY.jsonl`, the regenerated `GENOME_PROJECTION.md`, the
  `memory-review` CLI, and the cockpit buttons.
- **Socket actor provenance is built.** ADR-0018 classifies every connection by peer credentials plus
  a per-run operator capability; mutations need the operator class.
- **The governed flow is proven against the real daemon,** short of launching real runtimes:
  `real_daemon_profiled_run_reaches_acceptance_with_one_daemon_profiled_candidate` runs claim,
  daemon verification, a stubbed API-only Supervisor review, operator approval, one candidate, and
  CLI promotion.

What remains is weaker than it should be in five places:

1. **Identity.** A project id is the sanitized folder name of its root
   (`governed_project_id_for_storage`, `project_summary`). Renaming the folder changes the id, and
   two repositories with the same folder name collide. Only `GovernedTaskId` and `AgentRoleId` are
   validated types; project, workspace, session, runtime instance, and pane ids are plain strings or
   absent. ADR-0011 keeps a task's assignment immutable and leaves resume and reassignment open.
2. **Adapters.** There is no runtime-adapter contract. Launch, input, resize, output, and exit are
   spread across `TerminalBridge`, `DesktopRuntime::spawn_agent`, the CLI harness calls, and Ion
   (ADR-0010 explicitly did not decide one).
3. **Capabilities.** Support is static registry metadata checked before the PTY is created
   (ADR-0010 rule 3). Nothing records what a launched runtime actually is, and nothing re-checks
   after launch.
4. **Routing.** The daemon is bound to one project; requests carry a `project_id` string checked
   against it. There is no typed message envelope, and ADR-0024's `AgentReport` and `Brief` are not
   built. Cross-project isolation is a consequence of one daemon per project, not a stated rule.
5. **Grants and wire errors.** Only the Builder and Supervisor special cases have role-specific
   permissions. Refusals other than `Busy` reach clients as `DaemonResponse::Error { message }`, so
   a revision conflict, an unauthorized caller, and a project mismatch look alike. Task listings have
   no paging, and nothing archives finished tasks.

## Decision

### Identity (open direction 1)

1. **A project has a stable id that does not come from its path.** On `impulse-rs init`, or the first
   daemon start for a project without one, Impulse mints a UUIDv7 `ProjectId` and writes it to
   `.impulse/project.json` with the human label (the folder name). Moving or renaming the folder keeps
   the id. The folder-name id becomes a recorded legacy alias: existing records stay readable under it,
   and new records are written under the `ProjectId`.
2. **Ids are typed and nest in one chain.** `impulse-ops` gains validated newtypes `ProjectId`,
   `WorkspaceId`, `SessionId`, `RuntimeInstanceId`, and `PaneId`, alongside `GovernedTaskId` and
   `AgentRoleId`. The containment chain is: a **project** has one or more **workspaces** (filesystem
   roots, such as the main checkout and its staged worktrees); a **runtime instance** runs one role in
   one workspace; a **session** is a bounded history of one instance; a **pane** attaches to an
   instance for viewing and input. A `WorkspaceId` is derived from the `ProjectId` and the canonical
   root, so the same root in the same project always has the same id. The identity table in the
   boundary map stays true: none of these is interchangeable, and a pane is never an authorization
   boundary.
3. **Resume and reassignment create a new task linked to the old one.** A governed task's assignment
   stays immutable (ADR-0011). To resume on another runtime, or to reassign, the daemon creates a new
   `GovernedTaskRun` that records `continues: GovernedTaskId`, carries the same acceptance criteria,
   and starts without the old task's evidence. The old task ends in a new terminal review state, `superseded`. History is never
   rewritten, and each task's evidence still describes exactly one assignment.

### Runtime adapters (open direction 2)

4. **One adapter contract with six required operations.** A `RuntimeAdapter` trait covers what every
   runtime must support: `describe` (static descriptor, rule 6), `launch` (a launch spec in, a
   `RuntimeInstanceId` out), `write_input`, `resize`, `observe` (output and lifecycle events), and
   `terminate` (graceful, then forced after a deadline). `status` is derived from `observe`.
5. **Everything else is optional and declared.** `resume`, hook installation, MCP attachment, and a
   structured turn API are optional operations an adapter declares in its descriptor. Impulse may
   emulate an optional operation, but an emulated operation is reported as `Mediated`, never
   `Structural`, matching how `filesystem.scoped` is reported (ADR-0019). External CLIs (Claude Code,
   Codex, Gemini) are PTY adapters. Ion is an adapter too, with a native implementation, so the
   cockpit and the daemon treat every runtime the same way.

### Capabilities (open direction 3)

6. **The registry stays the only source that can grant trust.** ADR-0010 rule 3 holds: a capability
   level comes from Rust-owned registry metadata, and a runtime's own report never raises it.
7. **Launches record capability evidence.** At launch, an adapter may probe the runtime (version,
   flags, available hooks) and the daemon records the result as evidence with a timestamp. Evidence
   can confirm or **lower** the registry level, never raise it. A probe that fails, or that the
   adapter cannot run, lowers nothing but is recorded as absent evidence.
8. **Evidence goes stale on change, and a downgrade pauses work.** Evidence is fresh for one launch.
   The daemon re-evaluates when the runtime's binary version changes between launches, and, for
   adapters that can report it, mid-run. If a re-evaluation lowers a capability a governed task
   depends on, the task moves to the existing `escalated` review state with an event naming the
   lowered capability, and the instance is paused, not killed, so the operator decides what happens
   next.

### Routing and isolation (open direction 4)

9. **One daemon per project.** A daemon is bound to exactly one `ProjectId`, as today, and refuses
   any request or message for another project (ADR-0011: multi-daemon project access stays invalid).
   The cockpit and the TUI reach several projects by connecting to several daemons, one socket each,
   found through a per-user project registry that maps `ProjectId` to socket path.
10. **Messages travel in one typed envelope.** Every agent-to-agent or daemon-to-agent message is a
    `MessageEnvelope { id, project, from, to, kind, body }`, where `from` and `to` are typed ids from
    rule 2 and `kind` is one of `Brief`, `AgentReport` (ADR-0024 rules 3 and 4), or `Notice`. The
    daemon validates the envelope, refuses one whose project is not its own, and records it.
11. **Projects share nothing implicitly.** Memory, credentials, artifacts, the blackboard, and
    governed tasks are partitioned by `ProjectId`. Moving anything between projects is an
    operator-class copy that records both ids. ADR-0020's `workspace` scope becomes usable once
    `WorkspaceId` exists; its `global` scope stays refused until this rule's operator copy is built.

### Role grants (open direction 5)

12. **A role assignment resolves to one grant.** A `RoleGrant` names, for one role on one task: the
    tool capabilities (the existing deny-by-default set), named credential references, the context
    scopes it may read, and the verification profile. The daemon resolves the grant at launch from the
    role assignment and the project's policy, and records it with the task.
13. **Grants are fixed for a run.** A grant cannot be widened during a run. Narrowing it means
    terminating the instance and continuing the work as a linked task under rule 3. Delegation stays within
    the delegating role's grant, as the boundary map already requires.
14. **Secrets go through the broker, never into config or the transcript.** A credential reference is
    resolved by the existing credential providers at launch and handed to the runtime through its
    environment or a broker socket, scoped to the instance. Orchestrator roles (ADR-0024 rule 1) get a
    grant with no file, shell, or network capability.

### Protocol (open direction 6)

15. **Reservations are decided as built.** The producer reservation journal and its startup
    reconciliation are the crash-safe replay mechanism. This ADR records them and changes nothing.
16. **Refusals are typed.** A new `DaemonResponse::Refused { code, message, current_revision }`
    replaces `Error { message }` for known refusals, with codes `RevisionConflict`, `Unauthorized`,
    `ProjectMismatch`, `NotFound`, and `InvalidRequest`; `Busy` keeps its existing typed response. This
    is an additive protocol version: a client on an older version still receives `Error` with the same
    message.
17. **Listings page with a cursor.** `ListGovernedTasks` and other unbounded listings take a limit
    (default 50, at most 200, matching the blackboard reads) and return an opaque cursor ordered by
    creation time and id.
18. **Finished tasks are archived, not deleted.** A task in a terminal state older than a configured
    age moves to an append-only archive under `.impulse/`, where it stays readable and becomes
    immutable. The default keeps everything in the live store, so archiving is opt-in.
19. **Same-user hardening is a deployment profile.** The default profile keeps ADR-0018's stated
    limit: a structural boundary, not a cryptographic one against a process running as the same user.
    A `shared-host` profile, for machines where untrusted code runs as the operator's user, requires a
    per-class socket for operator actions. Which mechanism that profile uses is left to the ADR that
    builds it.

### Proofs and memory (open directions 7 and 8)

20. **The launched proof uses real runtimes and a stub model.** The remaining proof launches a real
    Builder runtime (Ion first, then one external CLI) through the desktop runtime path in headless
    mode, against a loopback model endpoint, and must reach acceptance with exactly one staged
    candidate. A run against a live model stays opt-in with a spend cap, like the existing live smoke
    test, and never runs in CI.
21. **The Supervisor stays API-only.** ADR-0012 holds: review runs on the daemon's configured API
    agent, and a generic harness Supervisor still fails closed. A launched Supervisor runtime needs its
    own ADR.
22. **Promotion and dismissal stay as ADR-0020 decided.** This ADR adds only the scope rule in rule 11.
    Semantic deduplication and correction of promoted records remain out of scope.

### Documentation

23. **This ADR authorizes the schema-level splits.** Once accepted, the identity chain, the adapter
    contract, and the grant schema may move into their own reference documents, which the boundary map
    held back until this decision.

## Decisions for the maintainers

These rules contain a choice an owner should make, not just confirm. Each names the recommended
option first.

- **Rule 1, project id scheme.** A minted UUID stored in `.impulse/project.json` (recommended:
  survives moves and renames), or a hash of the canonical root (no new file, but a move is a new
  project).
- **Rule 9, one daemon per project or one daemon for all projects.** Per project (recommended: keeps
  ADR-0011's invariant and today's isolation for free), or a single multiplexing daemon (one process,
  but isolation becomes code inside it).
- **Rule 3, how a resumed task relates to the old one.** A new linked task (recommended: each task's
  evidence keeps describing one assignment), or a revision of the same task (one id, but evidence
  from two assignments in one record).
- **Rule 18, retention.** Keep everything by default (recommended), or archive after a set age.
- **Rule 19, whether the `shared-host` profile is needed at all** on the machines Impulse targets.

## Consequences

- Moving or renaming a project folder no longer splits its history, and two projects with the same
  folder name no longer share records. Existing data needs a one-time alias, not a migration.
- Adding a runtime means implementing six operations and writing a registry entry; the cockpit,
  daemon, and governance work unchanged.
- Capability reports become more honest over time (evidence can only lower a claim), at the cost of
  a probe at each launch.
- Clients can act on refusals by code, for example retrying a revision conflict with the current
  revision, instead of parsing messages.
- The cockpit has to manage several daemon connections to show several projects. That is more client
  code than one multiplexing daemon, in exchange for isolation that does not depend on getting
  per-project checks right inside one process.
- Grants make each role's reach visible in one record, which the cockpit can show next to the task.

## Order of work

Dependencies only; nothing is scheduled.

1. Typed ids and `.impulse/project.json` with the legacy alias (rules 1 and 2). Everything else names
   things by these ids.
2. Typed refusals and cursor paging (rules 16 and 17). Independent of 1 except for `ProjectMismatch`.
3. The `RuntimeAdapter` trait over the existing PTY path and Ion (rules 4 and 5). Depends on 1.
4. Capability evidence and re-evaluation (rules 7 and 8). Depends on 3.
5. `RoleGrant` resolution and recording (rules 12 to 14). Depends on 1; uses 3 for launch.
6. `MessageEnvelope` with ADR-0024's `AgentReport` and `Brief`, and the per-user project registry
   (rules 9 to 11). Depends on 1.
7. Linked resume and reassignment (rule 3). Depends on 1 and 3.
8. The launched-runtime proof (rule 20). Depends on 3 and 5.
9. Archiving and the `shared-host` profile (rules 18 and 19), when needed.

## Alternatives considered

- **Keep deriving the project id from the path.** Rejected: renames silently fork history, and
  same-named repositories collide.
- **Let runtimes self-report capabilities.** Rejected: it reverses ADR-0010's honesty rule, since a
  runtime could claim a structural boundary it does not have.
- **Mutable grants during a run.** Rejected: evidence and verification would describe a different
  permission set from the one the work ran under.
- **A separate ADR for each direction.** Rejected by the boundary map itself: ids, adapters,
  capabilities, routing, and grants reference each other, and deciding them apart would freeze
  whichever landed first.

## Related

- ADR-0010: static role compatibility preflight, which rules 6 to 8 extend.
- ADR-0011 and ADR-0012: governed task lifecycle and daemon-owned producers.
- ADR-0018: socket actor provenance, which rule 19 builds on.
- ADR-0019: staged worktrees and `Mediated` reporting, used by rules 2 and 5.
- ADR-0020: scoped memory promotion, referenced by rules 11 and 22.
- ADR-0024: orchestration hierarchy, whose `AgentReport` and `Brief` rule 10 carries.
