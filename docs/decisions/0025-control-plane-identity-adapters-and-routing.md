---
title: "ADR-0025: Control-Plane Identity, Runtime Adapters, Capabilities, Routing, and Grants"
description: Settles the eight open control-plane questions together - stable ids, a runtime adapter, capability evidence, per-project routing, role grants, and typed refusals
status: draft
created: 2026-12-20
updated: 2026-12-22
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

The architecture boundary map lists eight directions that are not implemented and must be decided in
one ADR, so that identities, adapters, capabilities, routing, and grants agree with each other.
Parts of the eight have since been built, which narrows this ADR:

- **Interrupted producers are recorded and recoverable.** `src/state/producer_reservation.rs` keeps
  a digest-checked reservation journal (`PRODUCER_RESERVATIONS.json`, schema v2), and daemon startup
  reconciles open reservations to `NeedsRerun` with a task event, so an interruption is visible and
  the producer can be run again. It does not make a producer run exactly once.
- **Candidate promotion and dismissal are built.** ADR-0020 is implemented: operator-class
  `DecideMemoryCandidate`, the append-only `MEMORY.jsonl`, the regenerated `GENOME_PROJECTION.md`,
  the `memory-review` CLI, and the cockpit buttons.
- **Socket actor provenance is built.** ADR-0018 classifies every connection by peer credentials
  plus a per-run operator capability; mutations need the operator class.
- **The governed flow is proven against the real daemon,** short of launching real runtimes:
  `real_daemon_profiled_run_reaches_acceptance_with_one_daemon_profiled_candidate` runs claim,
  daemon verification, a stubbed API-only Supervisor review, operator approval, one candidate, and
  CLI promotion.

What remains is weaker than it should be in five places:

1. **Identity.** A project id is the sanitized folder name of its root
   (`governed_project_id_for_storage`, `project_summary`). Renaming the folder changes the id, and
   two repositories with the same folder name collide. Of the identities in the boundary map's
   table, only tasks (`GovernedTaskId`) and roles (`AgentRoleId`) have validated types, and runtime
   kinds have `AgentPlatformId`; project, workspace, session, runtime instance, and pane ids are
   plain strings or absent. ADR-0011 keeps a task's assignment immutable and leaves resume and
   reassignment open.
2. **Adapters.** There is no runtime-adapter contract. Launch, input, resize, output, and exit are
   spread across `TerminalBridge`, `DesktopRuntime::spawn_agent`, the CLI harness calls, and Ion
   (ADR-0010 explicitly did not decide one).
3. **Capabilities.** Support is static registry metadata checked before the PTY is created (ADR-0010
   rule 3). Nothing records what a launched runtime actually is, and nothing re-checks after launch.
4. **Routing.** The daemon is bound to one project; requests carry a `project_id` string checked
   against it. There is no typed message envelope, and ADR-0024's `AgentReport` and `Brief` are not
   built. Cross-project isolation is a consequence of one daemon per project, not a stated rule.
5. **Grants and wire errors.** Only the Builder and Supervisor special cases have role-specific
   permissions. Refusals other than `Busy` reach clients as `DaemonResponse::Error { message }`, so
   a revision conflict, an unauthorized caller, and a project mismatch look alike. Task listings
   have no paging, and nothing archives finished tasks.

## Decision

### Identity (open direction 1)

1. **A project has a stable id that does not come from its path.** On `impulse-rs init`, or the
   first daemon start for a project without one, Impulse mints a UUIDv7 `ProjectId` and writes it to
   `.impulse/project.json` with the human label (the folder name). Moving or renaming the folder
   keeps the id. The folder-name id becomes a recorded legacy alias. Requests may name the project
   by either value, reads match records stored under either one (including the `project_id` already
   inside memory records), and new records are written under the `ProjectId`. Existing data is not
   rewritten.

   The record also stores `origin_root_sha256`, the SHA-256 of the canonical root path when the id
   was minted. The stored UUIDv7 is the identity; the hash is metadata, never used to identify the
   project. A current root that hashes differently tells Impulse the folder was moved, renamed, or
   copied (a copy shares the original's id), and the daemon reports that as `root_moved` in
   `Status`. It is a fact for callers and refuses nothing. Because copies share an id, routing by
   `ProjectId` (rule 9) must use `root_moved` to tell an original from its copies rather than
   trust the id alone. The file is created without replacing one
   another process wrote, a corrupt file is an error and is never overwritten, and direct-mode
   commands only read it.

   *Built so far (first step):* the file, the typed `ProjectId`, creation on `init` and daemon
   start, the `Status` report, and acceptance of either id on governed-task, memory-review, and
   blackboard requests. Records are still **written** under the folder-name id, because clients
   still send it; writing under the `ProjectId` is a later step. `project.json` is machine-local:
   `init` gitignores it, and whoever creates it (init or daemon start) also lists it in the
   repository's `info/exclude` when the project is in a Git work tree, so a project whose
   `.impulse/` is partly tracked does not commit it with `git add -A`. A fresh clone therefore has no
   `project.json` and mints its own id at its first `init` or daemon start, unless someone commits
   the file anyway (by force or with the ignore removed); then every clone shares the id and its
   `origin_root_sha256`, and reports `root_moved`. A copied folder (as opposed to a clone) carries
   the file and shares the id the same way.
2. **Ids are typed and nest in one chain.** `impulse-ops` gains validated newtypes `ProjectId`,
   `WorkspaceId`, `SessionId`, `RuntimeInstanceId`, and `PaneId`, alongside `GovernedTaskId` and
   `AgentRoleId`, and the runtime kind keeps `AgentPlatformId`. The containment chain is: a
   **project** has one or more **workspaces** (filesystem roots, such as the main checkout and its
   staged worktrees); a **runtime instance** runs one runtime kind in one role in one workspace; a
   **session** is a bounded history of one instance; a **pane** attaches to an instance for viewing
   and input. A `WorkspaceId` is minted when a root is registered with the project and kept in the
   project's workspace registry under `.impulse/`, so moving a root keeps its id once the registry
   entry is updated, and workspace-scoped records are not orphaned. The identity table in the
   boundary map stays true: none of these is interchangeable, and a pane is never an authorization
   boundary.
3. **Resume and reassignment create a new task linked to the old one.** A governed task's assignment
   stays immutable (ADR-0011). To resume on another runtime, or to reassign, the daemon creates a
   new `GovernedTaskRun` that records `continues: GovernedTaskId`, carries the same acceptance
   criteria, and starts without the old task's evidence. The old task must already be terminal
   (accepted, rejected, or escalated) or have had its runtime cancelled by the operator; it gains a
   `superseded_by` event rather than a new state. History is never rewritten, and each task's
   evidence still describes exactly one assignment. This amends ADR-0011's "later revisioned
   contract" for resume and reassignment.

### Runtime adapters (open direction 2)

4. **One adapter contract with six required operations.** A `RuntimeAdapter` trait covers what every
   runtime must support: `describe` (static descriptor, rule 6), `launch` (a launch spec in, a
   `RuntimeInstanceId` out), `write_input`, `resize`, `observe` (output and lifecycle events), and
   `terminate` (graceful, then forced after a deadline). `status` is derived from `observe`.
5. **Everything else is optional and declared.** `resume`, hook installation, MCP attachment, and a
   structured turn API are optional operations an adapter declares in its descriptor. Impulse may
   emulate an optional operation, but a capability that depends on an emulated operation is reported
   to the compatibility preflight as `Mediated`, never `Structural`, matching how
   `filesystem.scoped` is reported (ADR-0019). External CLIs (Claude Code, Codex, Gemini) are PTY
   adapters. Ion is an adapter too, with a native implementation, so the cockpit and the daemon
   treat every runtime the same way.

   *Built so far (rules 4 and 5, first step):* the contract and the PTY adapter, with no change to
   existing launches. `impulse-ops::runtime_adapter` holds the synchronous `RuntimeAdapter` trait
   (the six operations, plus `status` as the fold of `observe`'s events, and the four optional
   operations defaulting to `Unsupported`), the validated `RuntimeInstanceId`, the
   `RuntimeDescriptor` (platform, `pty` or `native` transport, optional version, and each optional
   operation as `native` or `emulated`), `LaunchSpec`, `RuntimeEvent`, and `RuntimeStatus`.
   `capability_enforcement` lowers a registry level to the weakest declared operation a capability
   depends on, so an emulated operation yields at most `Mediated` and an undeclared one
   `Unsupported`; it never raises the registry's level. `impulse-term::PtyRuntimeAdapter` wraps
   `TerminalBackend` (same environment scrub, working-directory check, and size clamp) and adds an
   ordered event stream (`Started` with the pid, output, `Exited` with code or signal) and
   termination that sends `SIGTERM` to the child's process group and `SIGKILL` after the grace
   period. Until the stream is observed, output that overflows its buffer is dropped and reported
   as an `OutputDropped` count, so an unwatched runtime never stalls on its output; once observed,
   output waits for room and nothing is lost. `Started` and `Exited` are always delivered. It
   declares no optional operations. Still to do: moving `DesktopRuntime::spawn_agent`
   onto the adapter, and the Ion adapter, which needs an in-process driver for the `ion_repl` loop
   (the cockpit launches Ion today as the `ion` binary in a PTY, and `impulse-ion` is the separate
   one-shot verification harness, not this runtime).

### Capabilities (open direction 3)

6. **The registry stays the only source that can grant trust.** ADR-0010 rule 3 holds: a capability
   level comes from Rust-owned registry metadata, and a runtime's own report never raises it.
7. **Launches record capability evidence.** At launch, an adapter may probe the runtime (version,
   flags, available hooks) and the daemon records the result as evidence with a timestamp. Evidence
   can confirm or **lower** the registry level, never raise it. A probe that fails, or that the
   adapter cannot run, lowers nothing but is recorded as absent evidence. This amends ADR-0010 rule
   3, which named probes as an excluded source: a probe is still not a source of trust, only of
   evidence that can reduce it.

   *Built so far (rules 7 and 8, first step):* the evidence types, the probe operation, the ledger
   record, and the downgrade transition, with no change to existing launches.
   `impulse-ops::capability_evidence` holds `CapabilityEvidence` (runtime kind, optional instance,
   optional version, RFC 3339 `probed_at`, outcome `ok`, `failed` with a reason, or `unavailable`,
   per-capability observed level or absent, and `replaces_version`) and `effective_level`, the
   lower of the registry level and the observed one, with absent evidence ignored; a probe that did
   not succeed reads as absent for every capability, so it lowers nothing. `probe` is a fifth
   optional `RuntimeAdapter` operation, declared like the others and `Unsupported` by default, and
   `run_probe` turns every probe error, invalid value, or report about another runtime kind into
   absent evidence. `PtyRuntimeAdapter::with_version_probe` declares it and runs the launch's
   program with configured arguments (such as `--version`), outside the PTY, with no shell, the
   launch's environment scrub and overlay, closed stdin, and a bounded wait that kills the probe's
   process group; the first nonblank output line is the version, read as soon as it arrives, and
   once the probe exits its process group is killed so nothing it left running outlives it. It observes no capability levels,
   so today evidence can only record a version or its absence. The governed ledger gains the
   operator-class `RecordCapabilityEvidence` mutation (actor `system`), stored as
   `capability_evidence` records on the task (serde-defaulted, so old ledgers load unchanged) and
   ledger schema version 3, written only once a ledger holds such a record. Protocol v14.
8. **Evidence goes stale on change, and a downgrade stops work.** Evidence is fresh for one launch.
   The daemon re-evaluates when the runtime's binary version changes between launches, and, for
   adapters that can report it, mid-run. If a re-evaluation lowers a capability a governed task
   depends on, the daemon stops the instance with `terminate` and moves the task to the existing
   `escalated` review state with an event naming the lowered capability. Continuing the work is a
   linked task under rule 3, which the operator starts.

   *Built so far (rule 8, first step):* a capability "the task depends on" is a **mandatory**
   requirement in the task's recorded role compatibility; evidence that brings its effective level
   below the role's minimum is a downgrade. Lowering an optional requirement, or a mandatory one
   that still meets its minimum, is recorded and changes nothing. Recording a downgrade on a task
   whose review is not settled moves it to `escalated` with a `capability_downgraded` event naming
   each lowered capability; on an accepted, rejected, or already escalated task the evidence is
   recorded with a `capability_evidence_recorded` event and the review stays. What was lowered and
   whether it escalated are stored on the record and re-derived on replay, so a stored value that
   disagrees fails the ledger closed. Evidence naming another runtime kind than the task's is
   refused only when the task has role compatibility recorded; a task with none has no runtime kind
   to compare against, so such evidence is recorded and lowers nothing. `probe_at_launch` probes at every launch and sets `replaces_version` when the previous
   launch of the same runtime kind recorded another version (`State::latest_capability_evidence`
   finds it); `reevaluate` re-probes mid-run only when an adapter reports a version that differs
   from the recorded one. `State::apply_capability_evidence` records through the ordinary mutation
   path under a request id derived from the task and the evidence, so a repeat replays, and then
   calls the adapter's `terminate` on a running instance when the evidence lowered a dependency;
   the record-only step is private to it. A task escalated by a downgrade keeps its staged worktree
   until its runtime's exit is recorded, since the Builder may still be writing in it; escalations
   by the loop contract or a supervisor verdict are discardable as before.
   Still to do: the live wiring. Desktop launches do not go through `RuntimeAdapter` yet (rule 5),
   so nothing probes at a real launch, records the result, or terminates a real instance; that
   lands with moving `DesktopRuntime::spawn_agent` onto the adapter. No adapter reports a version
   mid-run yet.

### Routing and isolation (open direction 4)

9. **One daemon per project.** A daemon is bound to exactly one `ProjectId`, as today, and refuses
   any request or message for another project (ADR-0011: multi-daemon project access stays invalid).
   The cockpit and the TUI reach several projects by connecting to several daemons, one socket each,
   found through a per-user project registry that maps `ProjectId` to socket path. Limits that
   span projects, such as total spend or the number of agents running at once, belong to that
   per-user layer (the registry and the super orchestrator), never to a daemon that serves more
   than one project. *Settled 2026-12-22:* one daemon per project, after comparing tools that hold
   per-project state and run project code (Bazel, Nx, Turborepo, language servers) with ones that
   own one machine-wide resource (Watchman, Docker).
10. **Messages travel in one typed envelope.** Every agent-to-agent or daemon-to-agent message is a
    `MessageEnvelope { id, project, from, to, kind, body }`, where `from` and `to` are typed ids
    from rule 2 and `kind` is one of `Brief`, `AgentReport` (ADR-0024 rules 3 and 4), or `Notice`.
    The daemon validates the envelope, refuses one whose project is not its own, and records it.
11. **Projects share nothing implicitly.** Memory, credentials, artifacts, the blackboard, and
    governed tasks are partitioned by `ProjectId`. Moving anything between projects is an
    operator-class copy that records both ids. ADR-0020's `workspace` scope becomes usable once
    `WorkspaceId` exists; its `global` scope stays refused until this rule's operator copy is built.
    The super orchestrator (ADR-0024) is the one per-user component above projects. It talks to each
    project's daemon as a separate client and addresses every envelope inside that daemon's project,
    so no envelope crosses projects. Reading reports from several projects is allowed; writing one
    project's content into another project's stores is the operator-class copy above.

### Role grants (open direction 5)

12. **A role assignment resolves to one grant.** A `RoleGrant` names, for one role on one task: the
    tool capabilities (the existing deny-by-default set), named credential references, the context
    scopes it may read, and the verification profile. The daemon resolves the grant at launch from
    the role assignment and the project's policy, and records it with the task.
13. **Grants are fixed for a run.** A grant cannot be widened during a run. Narrowing it means
    terminating the instance and continuing the work as a linked task under rule 3. Delegation stays
    within the delegating role's grant, as the boundary map already requires.
14. **Secrets go through the broker, never into config or the transcript.** A credential reference
    is resolved by the existing credential providers at launch and handed to the runtime through its
    environment or a broker socket, scoped to the instance. Orchestrator roles (ADR-0024 rule 1) get
    a grant with no file, shell, or network capability.

    *Built so far (rules 12 to 14, first step):* the grant is resolved and recorded; nothing
    enforces it at launch yet. `impulse-ops::role_grant` holds `RoleGrant` (role, tool
    capabilities from the daemon's existing `ToolCapabilityId` set, credential reference names,
    context scopes `project_memory` and `project_blackboard`, verification profile, and whether
    the project's policy or the default supplied it), the `role_grants` policy section of
    `.impulse/config.json`, and `resolve_role_grant`. A role the policy does not name gets the
    daemon's deny-by-default remote set (`file_system_read`, `system_info`), no credentials, and
    both project stores; a field the policy names replaces that default, and a field set to `null`
    is refused rather than read as unnamed. The orchestrator role ids `super_orchestrator` and `workspace_orchestrator` are fixed here, and their grant can never
    hold `file_system_read`, `file_system_write`, `network`, or `python_exec`: a policy that asks
    for one is refused, and so is a stored grant holding one. A role id that differs from one of
    them only in case or in `-` for `_` is refused outright. Shell execution is not in
    `ToolCapabilityId` and so cannot be granted as a tool, but the grant does not yet constrain
    the runtime itself, and a PTY runtime is a shell. The daemon resolves the grant once, when
    it registers a task that has a role assignment, under the ledger lock, and records it on the
    task; a replay returns the grant recorded the first time, and no request changes it, so it is
    fixed for the run (rule 13). A policy that does not parse refuses the registration instead of
    falling back to defaults. `RoleGrant::is_within` is the check a delegated grant must pass.
    The ledger checks each stored grant's shape on load (canonical order by wire name, rule 14, the
    task's own role and verification profile) and writes schema version 4 once it holds one; a
    hand edit within those limits still loads, and a task with a role but no grant must read as
    granting nothing once grants are enforced. The tool-facing config view shows the section with
    each credential name redacted. Still to build: handing the named credentials
    to the runtime through the broker (rule 14), enforcing the tool
    capabilities and context scopes on the runtime's calls, and delegation. Protocol v15.

### Protocol (open direction 6)

15. **Reservations are decided as built.** The producer reservation journal and its startup
    reconciliation are how an interrupted producer is detected and run again. This ADR records them
    and changes nothing; exactly-once production is not a goal.
16. **Refusals are typed.** A new `Refused { code, message, current_revision }` response variant, in
    the daemon's `DaemonResponse` and the shared `WorkbenchDaemonResponse` wire type, replaces
    `Error { message }` for known refusals, with codes `RevisionConflict`, `Unauthorized`,
    `ProjectMismatch`, `NotFound`, and `InvalidRequest`; `Busy` keeps its existing typed response.
    This is an additive protocol version: a client on an older version still receives `Error` with
    the same message.

    *Built (protocol v13):* the refusal is an optional `refusal: {code, current_revision?}` field on
    the existing `Error` variant, not a new `Refused` variant. Clients never tell the daemon their
    protocol version, so the daemon cannot choose a variant per client; an older client ignores the
    extra field and reads `Error` with the same message, while a new variant would fail to parse
    there. An error the daemon does not recognize carries no `refusal`, and its JSON is unchanged.
    `RevisionConflict` covers governed mutations, producer requests, and memory-candidate
    decisions, with `current_revision`; `NotFound` covers a missing task or memory candidate;
    `ProjectMismatch` covers governed, memory-review, and blackboard requests; `Unauthorized`
    covers operator-class requests and a rejected capability; `InvalidRequest` covers field
    validation, request contracts, unparseable or oversized lines, and page limits and cursors.
    `DaemonClient` returns a refusal as `impulse_ops::refusal::RefusalError` with its usual text.
    Fenced writes, idempotency conflicts, workspace mismatches, and invalid transitions stay plain
    `Error`s, as do failures loading stored state, unavailable peer credentials, and a producer
    receipt refused after its side effect ran (`RevisionConflict` is only the pre-check's). Clients
    read a malformed `refusal` leniently instead of failing the `Error`. The desktop does not act
    on the codes yet: it still shows the message, as before.
17. **Listings page with a cursor.** `ListGovernedTasks`, receipt and event listings, and other
    unbounded listings take a limit (default 50, at most 200, matching the blackboard reads) and
    return an opaque cursor ordered by creation time and id.
18. **Finished tasks are archived, not deleted.** A task in a terminal state older than a configured
    age moves to an append-only archive under `.impulse/`, where it stays readable and becomes
    immutable. Listings include archived tasks only when asked (`include_archived`), and a read by
    id finds either. The default keeps everything in the live store, so archiving is opt-in.
19. **Same-user hardening is a deployment profile.** The default profile keeps ADR-0018's stated
    limit: a structural boundary, not a cryptographic one against a process running as the same
    user. A `shared-host` profile, for machines where untrusted code runs as the operator's user,
    requires a separation that process cannot cross, such as a separate user or an OS sandbox for
    agents. Which mechanism is left to the ADR that builds the profile.

### Proofs and memory (open directions 7 and 8)

20. **The launched proof uses real runtimes and a stub model.** The remaining proof launches a real
    Builder runtime (Ion first, then one external CLI) through the desktop runtime path in headless
    mode, against a loopback model endpoint, and must reach acceptance with exactly one staged
    candidate. A run against a live model stays opt-in with a spend cap, like the existing live
    smoke test, and never runs in CI.
21. **The Supervisor half of the proof stays API-only.** ADR-0012 holds, and this settles the
    Supervisor side of open direction 7: review runs on the daemon's configured API agent, and a
    generic harness Supervisor still fails closed. A launched Supervisor runtime needs its own ADR.
22. **Promotion and dismissal stay as built under ADR-0020.** This ADR adds only the scope rule in
    rule 11. Semantic deduplication and correction of promoted records remain out of scope.

### Documentation

23. **This ADR authorizes the schema-level splits.** Once accepted, the identity chain, the adapter
    contract, and the grant schema may move into their own reference documents, which the boundary
    map held back until this decision.

## Decisions for the maintainers

These rules contain a choice an owner should make, not just confirm. Each names the recommended
option first.

- **Rule 1, project id scheme. Decided by the maintainer on 2026-12-21:** a blend. The minted
  UUIDv7 stored in `.impulse/project.json` is the identity, paired with a SHA-256 of the canonical
  root recorded when the project was created, used only to notice a moved or copied folder. (The
  options were a minted UUID alone, or a hash of the canonical root, where a move is a new project.)
- **Rule 9, one daemon per project or one daemon for all projects.** *Settled:* per project, as
  rule 9 says.
- **Rule 3, how a resumed task relates to the old one.** A new linked task (recommended: each task's
  evidence keeps describing one assignment), or a revision of the same task (one id, but evidence
  from two assignments in one record).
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

1. Typed ids and `.impulse/project.json` with the legacy alias (rules 1 and 2). Everything else
   names things by these ids.
2. Typed refusals and cursor paging (rules 16 and 17). Independent of 1 except for
   `ProjectMismatch`.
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
