# Impulse IPC Protocol

> Unix domain socket protocol between Impulse daemon and clients (GUI, CLI `--daemon` mode).
> **Protocol version: 13** — see [Version section](#protocol-version) for upgrade notes.

---

## Transport

- **Socket:** Unix domain socket at `.impulse/sockets/impulse.sock`
- **Framing:** Newline-delimited JSON (each message is one JSON object followed by `\n`)
- **Direction:** Request-response. Client sends one `DaemonRequest`, daemon replies with one `DaemonResponse`.
- **Encoding:** UTF-8

---

## Envelope Format

All messages use Serde internally-tagged enums:

```rust
#[serde(tag = "type", content = "data")]
```

### Request

```json
{"type": "RequestVariant", "data": { ... }}
```

Requests with no data omit the `data` field:

```json
{"type": "Ping"}
```

### Response

```json
{"type": "Ok", "data": {"result": ...}}
{"type": "Error", "data": {"message": "...", "refusal": {"code": "...", "current_revision": 3}}}
{"type": "Busy", "data": {"resource": "agent_turn", "retry_after_ms": 250}}
{"type": "AgentAssistResult", "data": { ... }}
{"type": "ConflictCheck", "data": {"has_conflict": true, "conflicting_sessions": ["id1"]}}
```

`refusal` on `Error` is optional (v13+): present only on a known refusal, and `current_revision`
inside it only on a `RevisionConflict` whose current revision the daemon knows.

---

## Protocol Version

The daemon reports `protocol_version` in `Ping`/`Status` results.

| Constant | Value | Location |
|----------|-------|----------|
| `DAEMON_PROTOCOL_VERSION` / `PROTOCOL_VERSION` | **15** | Shared ops contract / daemon protocol |

Current clients do **not** perform a version handshake or preflight-reject a mismatched daemon, and
the protocol does not negotiate a downgrade. Known variants continue through normal JSON-line
request/response decoding. When the daemon answers ``Failed to parse request: unknown variant
`<Type>`, expected one of …`` for the request's own type, `DaemonClient` sends `Ping` on the same
connection (the daemon keeps reading after a parse error), waiting at most two seconds. If the
reported version differs from its own or is missing, it replaces the parse error with one that
names both versions and how to restart the daemon from the current build; the rewritten error keeps
the daemon's original `refusal` code (from v13, `InvalidRequest`), so only the message changes. A same-version daemon's parse error, and an unknown response variant, still fail through the
ordinary Serde or client error path. The reported number is observability, not negotiated
compatibility.

**Upgrading from v6:** v7 adds the connection-scoped `PresentOperatorCapability` request and makes
`accepted` provenance-enforced (ADR-0018). Every accepted connection starts non-operator; presenting
this daemon run's capability from a peer uid matching the daemon's raises that one connection to
operator class. `MutateGovernedTask` with `RecordOperatorDecision` — and, for a task with a
verification profile, `MarkRunning`/`MarkLaunchFailed`/`MarkRuntimeExited` — is rejected from a
non-operator connection with a typed error, before the idempotency receipt is read, leaving the task
revision unchanged. An old client keeps working for every other request. The accepted-run candidate
derivation version moves to 2 and gains the `daemon_profiled_evidence_authenticated_operator`
assurance; a `MEMORY_CANDIDATES.json` written at version 1 is pruned and re-derived on load.

**Upgrading from v14:** v15 (ADR-0025 rules 12 to 14) adds an optional `role_grant` to a governed
task: what its assigned role may use (tool capabilities, credential reference names, readable
context scopes, verification profile), resolved by the daemon at registration from the role and the
`role_grants` section of `.impulse/config.json`, and never changed afterwards. No request or
response variant is added, and an older client ignores the field. A section that does not parse
refuses the registration of a task with a role, and so does a `config.json` that does not parse at
all; a task without a role does not read it. A ledger holding a grant is written at schema version
4, which an older daemon refuses by version. Every governed desktop launch assigns the Builder
role, so the first such launch on v15 moves the ledger to version 4, and from then on an older
binary refuses to load it, although nothing enforces the grant yet. There is no rollback:
downgrading means giving up that ledger.

**Upgrading from v13:** v14 (ADR-0025 rules 7 and 8) adds the `RecordCapabilityEvidence` governed
mutation, which records a runtime probe's evidence on a task and is operator-class (a non-operator
connection is refused before the idempotency receipt is read). Governed tasks gain a
serde-defaulted `capability_evidence` list, omitted while empty, and two event kinds,
`capability_evidence_recorded` and `capability_downgraded`; the second moves review to `escalated`.
No request or response variant is added, but an older client fails to parse a task that holds one
of the new event kinds, as at v8. A ledger holding evidence is written at schema version 3, which an
older daemon refuses by version. Today nothing records evidence at a real launch; once launches do,
a ledger moves to schema version 3 on its first evidence record, and from then on an older binary
refuses to load it. There is no rollback: downgrading means giving up that ledger.

**Upgrading from v12:** v13 (ADR-0025 rule 16) adds an optional `refusal` object to the `Error`
response: a typed `code` (`RevisionConflict`, `Unauthorized`, `ProjectMismatch`, `NotFound`, or
`InvalidRequest`) and, for a revision conflict, the `current_revision`. The `message` is unchanged,
and an error without a known refusal has no `refusal` key, so its JSON is exactly what v12 sent. An
older client ignores the field. No request changes.

**Upgrading from v11:** v12 (ADR-0025 rule 17) adds `ListGovernedTasksPage`, a read-only request
open to any connection that returns at most 200 governed tasks and a cursor for the next page.
`ListGovernedTasks` is unchanged. Nothing else changes; an older client is unaffected.

**Upgrading from v10:** v11 (ADR-0023 addendum) adds `ListBlackboardEntries` and
`ReadBlackboardEntry`, read-only requests open to any connection that page the project's
blackboard and read one window of one entry. Nothing else changes; an older client is unaffected.

**Upgrading from v9:** v10 (ADR-0020) adds `ListMemoryCandidates`, a read-only review-queue
request open to any connection, and `DecideMemoryCandidate`, which promotes or dismisses one
candidate and is operator-class: a non-operator connection is refused with the typed error before
the ledger, `MEMORY.jsonl`, or the projection is read or written. The decision acknowledgement adds
optional `indexed_records` and `index_error` fields, reporting the best-effort reindex of promoted
records that follows a promotion. An older client is unaffected by the new variants.

**Upgrading from v8:** v9 makes ADR-0019's staged producers reachable. `RegisterGovernedTask`
materializes the staged worktree when `registration.world_scope` is `staged_authoritative`, before
the response returns and therefore before any PTY launch; that registration requires an
operator-class connection and, if materialization fails, records no task at all. Two new
operator-class requests are added: `PromoteGovernedOutcome` and `DiscardGovernedStagedWorktree`.
Every daemon-owned producer request now answers with an acknowledgement object that *flattens* the
governed task and adds `replayed` plus an optional `pending_rerun_reason`, so a v5-era client
deserializing a bare `GovernedTaskRun` keeps working unchanged; the discard acknowledgement adds
`discarded_root` and an optional `unreferenced_accepted_commit`.

**Upgrading from v7:** v8 (ADR-0019) added the `world_scope` registration field (serde-defaulted
`authoritative`) and the `MaterializeStagedWorktree`, `DiscardStagedWorktree`, and `RecordPromotion`
mutations with the promotion outcome they carry. All three are operator-class. No new request
variant was added at v8; the endpoints arrive at v9.

**Upgrading from v5:** v6 additively exposes the serde-defaulted
`ProjectOpsSnapshot.memory_candidates` collection. Each entry is a deterministic, pending-review
projection of an accepted governed run with record/artifact/command provenance and explicit source
assurance. V6 adds no candidate mutation request, and candidate visibility does not imply a write to
`GENOME.md` or `HISTORY.jsonl`.

**Upgrading from v4:** v5 adds specialized `SubmitGovernedClaim`,
`RunGovernedVerification`, and `RunGovernedSupervisorReview` requests. Their DTOs intentionally
omit actor/subject, commands/evidence, and verdict fields so the daemon derives automatic producer
truth. Profiled registrations add `verification_profile: "rust_workspace_v1"`, exact acceptance
criteria, and an initial clean Git OID. The generic mutation endpoint rejects automatic
claim/evidence/Supervisor payloads for these tasks; explicit operator decisions remain generic.

**Upgrading from v3:** v4 added daemon-owned governed tasks:
`RegisterGovernedTask`, `GetGovernedTask`, `ListGovernedTasks`, and `MutateGovernedTask`, plus the
serde-defaulted `ProjectOpsSnapshot.governed_tasks` collection. Mutations carry an expected revision
and idempotency request ID; process exit and review/acceptance remain independent.

**Upgrading from v2:** v3 adds the typed `Busy` response. Agent-backed requests return `resource: "agent_turn"` with a retry hint when another logical turn owns the cached agent; busy requests never reach a provider or mutate conversation state.

**Upgrading from v1:** v2 added the full Agent System section, Delegation System, `CheckConflict`, `GetSession`, `TrackTool`, `StewardStatus/Proposals/Memory`, `ListTools`, `DescribeTool`, `Chat`, `GetAgentPool`, and the `AgentAssistResult` / `AgentSpecializedResult` response variants.

---

## Request Variants

### Session Management

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `Ping` | — | v1 | Health check, returns `Ok` |
| `Status` | — | v1 | Returns session count, active count, protocol version, `project` |
| `CreateSession` | `{name, platform?}` | v1 | Create a new session |
| `EndSession` | `{session_id, summary}` | v1 | End session with summary |
| `GetSession` | `{session_id}` | v1 | Get details for a specific session |
| `ListSessions` | — | v1 | Returns array of session objects |

`Status` also carries an additive `project` field (no protocol version change): the minted
project identity from `.impulse/project.json` (ADR-0025 rule 1), or `null` when the file does not
exist. The daemon creates the file at start if it is missing, and `impulse-rs init` creates it too.

```json
{"sessions": 0, "active": 0, "protocol_version": 11,
 "project": {"id": "019b4a3e-8c2d-7f10-9a6b-0123456789ab", "label": "my-repo",
             "storage_id": "my-repo", "origin_legacy_id": "my-repo", "root_moved": false}}
```

- `id` is the minted project id; `label` is the folder name when it was minted.
- `storage_id` is the folder-name id records are stored under **now**, taken from the current
  folder name. After a rename it differs from `origin_legacy_id`.
- `origin_legacy_id` is the folder-name id recorded in `project.json` when the id was minted.
- `root_moved` is true when the project root's path no longer hashes to the one recorded when the
  id was minted: the folder was moved or renamed, or this is a copy that shares the original's id.
  It is reported, not enforced.

When `project.json` exists but cannot be used (not a regular file, larger than 64 KiB, unreadable,
or invalid), or the daemon could not create it, `project` is `{"error": "<reason>"}` with no other
fields; a missing file stays `null`. The file is never replaced in either case.

Requests that carry a `project_id` (governed tasks, memory review, blackboard reads) accept either
the minted `id` or the folder-name `storage_id`; records are still stored under `storage_id`, and a
mismatch error names both accepted values. Responses always carry the folder-name (storage) id,
including the `project_id` inside returned records, even when the request named the minted id: the
id a request names is resolved to `storage_id` before anything is read or written.

#### Examples

```json
{"type": "CreateSession", "data": {"name": "feature-work", "platform": "claude-code"}}
{"type": "EndSession", "data": {"session_id": "abc123", "summary": "Added auth module"}}
{"type": "GetSession", "data": {"session_id": "abc123"}}
```

### File & Tool Tracking

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `TrackFile` | `{session_id, file_path}` | v1 | Record a file write |
| `TrackTool` | `{session_id, tool_name}` | v1 | Record a tool use |

```json
{"type": "TrackFile", "data": {"session_id": "abc123", "file_path": "src/main.rs"}}
{"type": "TrackTool", "data": {"session_id": "abc123", "tool_name": "Bash"}}
```

### Tool System

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `ListTools` | `{category?}` | v1 | List all available tools (optionally filtered by category) |
| `DescribeTool` | `{name}` | v1 | Get a tool's descriptor (params, capabilities) |
| `InvokeTool` | `{name, params}` | v1 | Execute a registered tool |
| `ToolSchema` | — | v1 | Export all tool schemas in Claude tool-calling format |

```json
{"type": "ListTools"}
{"type": "ListTools", "data": {"category": "builtin"}}
{"type": "InvokeTool", "data": {"name": "calc", "params": {"expression": "2+2"}}}
{"type": "ToolSchema"}
```

### Stewardship

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `StewardStatus` | — | v1 | Get current stewardship status and mode |
| `StewardProposals` | `{action, id?}` | v1 | Propose or review a stewardship action |
| `StewardMemory` | — | v1 | Analyze and report on memory health |

### Operations Snapshot (Desktop Shell)

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `GetOpsSnapshot` | — | v1 | Full state snapshot for desktop shell rendering |
| `SubscribeOps` | `{since_seq?}` | v1 | Get ops updates since sequence number |
| `PublishTerminalOps` | `{report}` | v1 | Push live terminal telemetry from the desktop shell |

### Connection Provenance

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `PresentOperatorCapability` | `{token}` | v7 | Raise this connection to operator class by presenting the daemon run's capability |

Classification is per connection and is never derived from request payload. A connection begins as
`non_operator` — which is what a launched governed runtime holding `IMPULSE_SOCKET_PATH` is — and a
successful presentation returns `{"connection_class": "operator"}`. The presentation succeeds only
when the peer uid, read from `SO_PEERCRED`/`LOCAL_PEERCRED`, equals the daemon's own uid **and** the
token matches; a rejection leaves the class unchanged and never echoes the token. The daemon writes
its capability at mode 0600 beside the socket (`impulse.sock` -> `impulse.operator-cap`) while it is
listening, and removes it on shutdown. `IMPULSE_OPERATOR_CAPABILITY` is an accepted client override;
governed panes never receive it, because every inherited `IMPULSE_*` key is scrubbed before a pane
spawns. This is a structural boundary, not protection against a same-uid process that deliberately
reads the file — see ADR-0018.

### Governed Tasks

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `RegisterGovernedTask` | `{registration}` | v4 | Persist the client-proposed distinct task identity before PTY launch |
| `GetGovernedTask` | `{project_id, task_id}` | v4 | Return one authoritative governed task, if present |
| `ListGovernedTasks` | `{project_id}` | v4 | Return every governed task record in the bound project, newest first |
| `ListGovernedTasksPage` | `{request: {project_id, cursor?, limit?}}` | v12 | One page of the same records in the same order: `{project_id, tasks, next_cursor?}` (read-only) |
| `MutateGovernedTask` | `{request}` | v4 | Apply an expected-revision/idempotency-key lifecycle mutation and return authoritative state |
| `SubmitGovernedClaim` | `{request: {request_id, project_id, task_id, expected_revision, summary, artifact_ids[]}}` | v5 | Derive assigned Worker and clean Git subject, then record the claim |
| `RunGovernedVerification` | `{request: {request_id, project_id, task_id, expected_revision}}` | v5 | Run the task's closed verification profile and derive evidence |
| `RunGovernedSupervisorReview` | `{request: {request_id, project_id, task_id, expected_revision}}` | v5 | Run one strict API-only Supervisor review and derive its verdict |
| `PromoteGovernedOutcome` | `{request: {request_id, project_id, task_id, expected_revision}}` | v9 | Fast-forward the canonical branch onto an accepted staged outcome (operator-class) |
| `DiscardGovernedStagedWorktree` | `{request: {request_id, project_id, task_id, expected_revision, reason}}` | v9 | Reclaim a finished staged worktree (operator-class) |

`ListGovernedTasks` and `ListGovernedTasksPage` both order tasks newest `created_at` first,
breaking ties by task id, also descending (from v12; before it, tied tasks came out in ascending id
order). `limit` is 1 to 200 and defaults to 50. `next_cursor` is present only when more tasks
follow; pass it back unchanged as `cursor`. A cursor names a position in that order, not a task, so
a client keeps its place when tasks are registered while it pages. A limit out of range, or a
cursor this daemon did not issue, is refused with an `Error` response (from v13, with the
`InvalidRequest` refusal code).

The limit counts tasks, not bytes. Each task still carries its full event history, so a client
reading long-running tasks should ask for a smaller page. ADR-0025 rule 17 also asks for paged
receipt and event listings; those are not built yet.

### Memory review

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `ListMemoryCandidates` | `{request: {project_id}}` | v10 | Review queue: candidates newest first, current `ledger_revision`, promoted record count, index state |
| `DecideMemoryCandidate` | `{request: {decision: {request_id, project_id, candidate_id, decision, actor, expected_ledger_revision}}}` | v10 | Promote (`{"kind": "promote"}`) or dismiss (`{"kind": "dismiss", "data": {"reason": "..."}}`) one candidate (operator-class) |

`DecideMemoryCandidate` is idempotent by `request_id`, compare-and-swap on
`expected_ledger_revision`, and stamps `authentication` from the connection class. A promotion
that leaves the retrieval index dirty is followed by a best-effort reindex of promoted records; its
result is `indexed_records`, or `index_error` if the reindex failed after the decision committed.

### Blackboard (read-only)

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `ListBlackboardEntries` | `{request: {project_id, prefix?, after?, limit?}}` | v11 | Live entries in key order, metadata only: `{project_id, present, entries: [{task_id, content_type, bytes, created_at, expires_at?, metadata}], next_after?}` |
| `ReadBlackboardEntry` | `{request: {project_id, task_id, json_pointer?, offset?, limit?}}` | v11 | One window of one live entry: `{project_id, task_id, entry?: {...summary, sha256, json_pointer?, content, total_bytes, offset, next_offset?}}` |

Both are reads of the ADR-0023 blackboard and are open to every connection class: the rows are
same-user project state that any agent in the project can already read through the file. The
daemon opens the store read-only: it never creates `blackboard.db`, writes its schema or purges
expired rows to answer. A project with no blackboard answers `present: false`, and a missing or
expired key answers with no `entry`. At most four lists or reads run at once; later ones wait. `project_id` must name the daemon's own project, or the
request is refused with the id the daemon serves.

- **List.** `prefix` is literal (no wildcards) and uses the key charset `[A-Za-z0-9._:-]`.
  `limit` defaults to 50 and is at most 200. Pass `next_after` back as `after` for the next page.
- **Read.** The window is at most 8192 bytes (the default). `json_pointer` (RFC 6901, at most 1024
  bytes) selects a value inside a JSON payload first; a string value comes back as its text.
  `offset` and `next_offset` count bytes of the payload or of the selected value. `sha256` is of
  the whole stored payload.
- **Content is untrusted.** It is tool output as stored, not scanned by the guard on the way out. A
  client that puts it in front of a model should frame it as untrusted, as Ion's wire layer does.

**Staged world scope (v9).** A registration carrying `world_scope: "staged_authoritative"` is an
operator-initiated launch: the daemon materializes `<workspace>/.impulse/worktrees/<task id>` from
the attested initial OID as part of registration, so the checkout exists before the Builder's PTY
starts, and `launch_working_directory` on the returned record is the staged root. A non-operator
connection is refused with the same typed error the other operator-class requests use, and a
materialization that fails leaves no task record behind.

**Blocked promotion is a success, not an error.** `PromoteGovernedOutcome` answers `Ok` whenever it
reached a decision, including when it could not move the branch. The recorded outcome is on the
returned task (`promotions[].outcome`): either `{"kind": "promoted", "promoted_revision": "<oid>"}`
or `{"kind": "promotion_blocked", "canonical_head": "<oid>", "reason": "..."}` where the reason is
`canonical_head_moved`, `detached_head`, `concurrent_branch_update`, `repository_config_changed`
(with the `component` that changed), or `repository_config_unpinned`. Review state stays `accepted`
and the staged worktree stays active, so an operator who reconciles the canonical branch can retry.
Submodule configuration found at promotion time is neither a blocked outcome nor an error: it is
the typed staged-configuration refusal described below. `Err` is reserved for a genuine failure: a
non-operator connection, a task that is not staged or not accepted, a revision conflict, or a Git
error.

**Discard states what it costs.** `DiscardGovernedStagedWorktree` is refused, before anything is
deleted, unless the run is rejected, escalated, launch-failed, unpinned, or accepted with a recorded
promotion outcome. When the discard drops the only ref to an accepted commit a blocked promotion
never made canonical, the acknowledgement carries `unreferenced_accepted_commit` with that OID: the
commit survives only in the reflog afterwards, and the operator surface must say so.

**A drifted staged configuration is a typed refusal, not an error.** ADR-0019 rule 13 pins the
worktree-shared repository configuration across a staged run, because a `filter.<name>.smudge` or
`diff.<name>.textconv` defined there executes whenever Git materializes a file — including inside a
daemon-owned producer. When that pin no longer holds, `SubmitGovernedClaim` and
`RunGovernedVerification` refuse **before spawning any Git process** and answer `Ok` with a refusal
acknowledgement rather than an error: the governed task flattened as usual, plus
`"refused": true`, a typed `reason`, and the `remedy` to apply. The task is unchanged — a refusal
records nothing — and any producer reservation taken for the attempt is released, so the retry the
remedy ends in is not blocked. `PromoteGovernedOutcome` answers the same acknowledgement for the one
gate that refuses at promotion — submodule configuration, `unsupported_submodules` — while a drifted
pin at promotion is the recorded `promotion_blocked` outcome above, because promotion has an accepted
run to record it against and the other two producers do not.

```json
{"type": "Ok", "data": {"result": {
  "id": "task-1", "revision": 7, "...": "...",
  "refused": true,
  "reason": {"kind": "repository_config_changed", "component": "repository_config"},
  "remedy": "discard the staged worktree and re-materialize it, then re-run the producer"
}}}
```

`reason.kind` is `repository_config_unpinned` (the worktree predates the pin, so there is nothing
to compare), `repository_config_changed` (with the `component` that differs: `repository_config`,
`worktree_config`, or `info_attributes`), or `unsupported_submodules` (with the `path`; the staged
scope cannot pin a submodule's own configuration and refuses to run in such a repository). The
`kind` token is the same string the daemon logs and the CLI renders — one name per reason. Clients discriminate on the
`refused` flag. An `Error` response from these endpoints still means what it always did: the
producer genuinely failed.

The CLI prints this refusal in text or as the unchanged JSON acknowledgement and exits nonzero
for `governed-claim`, `governed-verify`, and `governed-promote`: a completed protocol exchange does
not mean the requested producer ran. The desktop promotion gateway discriminates `refused` before
mutation adoption, validates the echoed project/task and unchanged revision, and forwards the typed
reason and daemon remedy to a durable per-task notice. Recorded mutation acknowledgements still
require a strictly newer revision; a refusal never updates cached task state.

**Producer acknowledgements and the reservation journal.** `RunGovernedVerification`,
`RunGovernedSupervisorReview`, and `PromoteGovernedOutcome` run their side effect *and* persist the
governed-task mutation that records it inside one durable producer reservation (ADR-0012's
2026-09-02 amendment). Two observable consequences: a request arriving while a same-revision
reservation is still open is refused with the journal's typed
`an open producer reservation already exists for task ... producer ...` error; and a request whose
earlier attempt was interrupted before its receipt — reconciled to `needs_rerun` when the daemon
reloaded — reruns, with `pending_rerun_reason` on the acknowledgement explaining why. A request the
daemon recognizes as a replay of an already-recorded receipt answers with `replayed: true` and runs
no side effect at all.

Governed task actor kinds are typed provenance and transition claims, not cryptographic same-user
authentication. Since v7 the *connection* behind an operator decision is authorized: the mutation
requires operator class, and the daemon stamps `OperatorDecision.authentication`
(`declared` or `capability_authenticated`) from the connection rather than from the payload, which
carries no such field. The daemon socket directory/socket/PID permissions protect the local OS-user
boundary. For unprofiled tasks, the generic mutation endpoint still accepts caller-composed records
and validates their shape/lifecycle consistency. For `rust_workspace_v1`, automatic producer
records can only enter through the three v5 requests: the daemon attests the clean Git subject,
executes fixed Rust commands in a detached worktree, derives evidence, and strictly binds the
Supervisor response. Evidence retains argv/outcome and digests rather than raw output.

The verifier executes host-trusted project code, including Rust build scripts, proc macros, and
tests. Detached checkout, environment scrubbing, bounded timeouts, and process-group cleanup are not
an OS sandbox. Governed Supervisor review uses an API runtime with exactly system+user messages,
temperature zero, no tools, and no shared chat history. Generic external harness mode fails closed
before spawning. Since v13 a
revision (CAS) conflict carries the `RevisionConflict` refusal code and the current revision on its
`Error`; transition failures are still a plain `Error { message }`.
`ProjectOpsSnapshot.governed_tasks` is serde-defaulted for older snapshots, while
`AgentRuntime.governed_task_id` and `governed_task_revision` carry runtime provenance.
`ProjectOpsSnapshot.memory_candidates` is also serde-defaulted. It is a read-only projection from
accepted governed-task truth, not a candidate mutation or semantic-memory promotion surface.

#### PublishTerminalOps — TerminalOpsReport fields

The `report` object carries live telemetry from terminal panes to the daemon for overlay on the durable snapshot:

```json
{
  "source_id": "terminal-1",
  "published_at": "2026-03-31T12:00:00Z",
  "agents": [{ ... }],
  "context": { ... },
  "interventions": [{ ... }]
}
```

| Field | Type | Description |
|-------|------|-------------|
| `source_id` | string | Unique pane/terminal identifier |
| `published_at` | ISO 8601 | Timestamp of the report |
| `agents` | `AgentRuntime[]` | Active agent state per pane — includes `id`, `label`, `status`, `role`, `group`, `context`, `recent_files`, `recent_tools`, `warnings`, `ephemeral`, `tool_invocations`, `diff_summary` |
| `context` | `ContextHealthSummary` | Context health for this pane — includes tier (`hot`/`warm`/`cold`), token counts, and summary |
| `interventions` | `InterventionRecommendation[]` | Pending operator interventions — includes `id`, `title`, `description`, `severity`, `action_kind` |

> **Daemon overlay rules:** Build durable snapshot first. Overlay fresh telemetry by `session_id`, then by `agent.id`. Expose unmatched telemetry as ephemeral agents (`AgentRuntime.ephemeral = true`). Mark stale after 10s without heartbeat. Stop overlaying stale telemetry after 10s. Purge telemetry-only entries after 60s.

```json
{"type": "SubscribeOps", "data": {"since_seq": 42}}
{"type": "GetOpsSnapshot"}
{"type": "PublishTerminalOps", "data": {"report": { ... }}}
```

### Agent System

The agent system provides AI-powered coordination, code review, error analysis, and pane summarization. All agent requests enrich prompts with `ExtractedInsight` context from the context lifecycle.

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `AgentAssist` | `{prompt, context?, insights[]}` | v2 | AI coordination assistance with cross-pane context enrichment |
| `AgentReviewCode` | `{file_path, diff, insights[]}` | v2 | Request code review via the Impulse Agent |
| `AgentAnalyzeError` | `{error_text, context, insights[]}` | v2 | Request error analysis via the Impulse Agent |
| `AgentSummarizePane` | `{pane_id, raw_output?, insights[]}` | v2 | Request pane activity summary via the Impulse Agent |

#### AgentAssist

Formats extracted insights into a structured cross-pane context block and prepends it to the user prompt before delegation. Returns `AgentAssistResult` with coordination recommendations and per-pane summaries.

```json
{"type": "AgentAssist", "data": {
  "prompt": "Should I refactor the auth module?",
  "context": "User is working on feature-branch",
  "insights": [
    {"pane_id": 1, "agent_kind": "ClaudeCode", "insight_type": "FileModified",
     "content": "src/auth/login.rs modified 3 times this session"}
  ]
}}
```

#### AgentReviewCode

Sends a file diff to the Impulse Agent for structured review. Returns `AgentSpecializedResult`.

```json
{"type": "AgentReviewCode", "data": {
  "file_path": "src/main.rs",
  "diff": "-fn old() {}\\n+fn new() {}",
  "insights": []
}}
```

#### AgentAnalyzeError

Provides structured error analysis with context. Returns `AgentSpecializedResult`.

```json
{"type": "AgentAnalyzeError", "data": {
  "error_text": "thread 'main' panicked at 'index out of bounds'",
  "context": "When calling parse_config() with empty input",
  "insights": []
}}
```

#### AgentSummarizePane

Generates a natural-language summary of pane activity. Returns `AgentSpecializedResult`.

```json
{"type": "AgentSummarizePane", "data": {
  "pane_id": 1,
  "raw_output": "...",
  "insights": []
}}
```

### Conflict System

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `CheckConflict` | `{session_id, file_path}` | v1 | Check if a file is being modified by another session |
| `GetConflictHistory` | — | v2 | Get the full conflict resolution audit trail |
| `ClearResolvedConflicts` | — | v2 | Purge resolved conflicts from the audit trail |

```json
{"type": "CheckConflict", "data": {"session_id": "abc123", "file_path": "src/main.rs"}}
{"type": "GetConflictHistory"}
{"type": "ClearResolvedConflicts"}
```

### Delegation System

Tracks sub-agent delegations detected in coordinator output, depth-limited like Hermes Agent's child chains.

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `RegisterDelegation` | `{spec, coordinator_pane_id, context_snapshot?}` | v2 | Register a delegation detected in agent output; returns `{delegation_id}` |
| `CompleteDelegation` | `{delegation_id, summary, tool_trace?, diff_summary?}` | v2 | Mark a delegation as completed; returns `{completed, handoff_prompt}` |
| `ListDelegations` | — | v2 | List all tracked delegations |

```json
{"type": "RegisterDelegation", "data": {
  "spec": { "task": "Refactor the database layer", "target_files": ["src/db.rs"], "max_depth": 1 },
  "coordinator_pane_id": 0,
  "context_snapshot": "Frozen at delegation time..."
}}
{"type": "CompleteDelegation", "data": {
  "delegation_id": "del-1",
  "summary": "Refactored database layer",
  "tool_trace": [{ "kind": "edit", "target": "src/db.rs", "timestamp": null }],
  "diff_summary": { "files_changed": 4, "lines_added": 120, "lines_removed": 30 }
}}
{"type": "ListDelegations"}
```

`spec` takes `task` (required), `target_files`, `constraints`, `max_depth` and `restricted_tools`. The tracker is bounded:

- A delegation is completed once. `CompleteDelegation` for a delegation that already completed or failed is an `Error`, and the first result stands.
- It holds at most 256 delegations. Registering past that drops the oldest finished delegation, or failing that the oldest one pending or in progress for an hour or more (nothing in the protocol cancels a delegation whose worker died); when every slot holds a younger active delegation, the registration is an `Error`.
- It keeps the first 64 KiB of `context_snapshot` (nothing reads the snapshot back yet).
- A spec, and a completion's summary plus tool trace, may each weigh at most 256 KiB: their text, plus 64 for each target file or restricted tool and 128 for each tool-trace record (what an entry costs in memory, rounded up); a heavier one is an `Error`.

### Agent Pool

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `GetAgentPool` | — | v2 | All sessions grouped by role (coordinator, worker, supervisor) |

Returns `AgentAssistResult` with sessions organized by agent role.

### Supervisor System

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `GetSupervisorPermissions` | — | v1 | Get current permission policy |
| `SupervisorChat` | `{prompt, context?}` | v1 | Send a supervisor chat message |
| `RunSupervisorAction` | `{action}` | v1 | Execute a supervisor action with daemon-side policy enforcement |

#### SupervisorAction Variants

```json
{"type": "RunSupervisorAction", "data": {"action": {"FocusAgent": {"pane_id": 1}}}}
{"type": "RunSupervisorAction", "data": {"action": {"ModifyPermissions": {
  "scope": "SessionOverride",
  "grant_actions": ["InjectContext"],
  "grant_tool_capabilities": [],
  "confirmed": true
}}}}
```

`ModifyPermissions`, `ClearSessionOverride` and `ResetBaselinePermissions` change the policy that
gates every later action, so they are operator-class: a non-operator connection is refused with the
typed operator-class error before any policy check runs. `confirmed` is the client's own
acknowledgement and does not authorize the change. Clients present the operator capability for
these three actions only.

### Artifacts

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `ListArtifacts` | `{limit?}` | v1 | List project-scoped artifacts for the desktop shell |
| `GetArtifact` | `{artifact_id}` | v1 | Get a single artifact by ID |
| `RunArtifactAction` | `{artifact_id, action_id, params}` | v1 | Execute an artifact action |

```json
{"type": "ListArtifacts", "data": {"limit": 50}}
{"type": "GetArtifact", "data": {"artifact_id": "doc-1"}}
{"type": "RunArtifactAction", "data": {
  "artifact_id": "doc-1",
  "action_id": "render",
  "params": {"format": "html"}
}}
```

### Guardrails

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `GuardList` | — | v1 | List all active guardrail rules |
| `GuardEvaluate` | `{action, target}` | v1 | Evaluate an action against rules |

### Plugins

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `ListPlugins` | — | v1 | List registered context providers and action handlers |
| `InvokePlugin` | `{name, input?}` | v1 | Invoke a named action handler plugin |

### Search & Retrieval

Protocol v6 does not define daemon request variants for retrieval. `search-history`,
`search-genome`, `index-memory`, and `retrieval-status` are direct-mode CLI operations; the
`--daemon` dispatcher tells callers to retry without the flag.

### Debug

| Request | Data | Since | Description |
|---------|------|-------|-------------|
| `DebugSnapshot` | — | v1 | Internal state dump (pid, sessions, tools, plugins, config) |

---

## Response Format

All responses use the `DaemonResponse` enum.

### Ok

Contains the result as a JSON value. The structure depends on the request.

```json
{"type": "Ok", "data": {"result": {"sessions": 3, "active": 1, "protocol_version": 13}}}
```

### Error

```json
{"type": "Error", "data": {"message": "session not found: abc123"}}
```

From v13 (ADR-0025 rule 16), a known refusal also carries a `refusal` object. `message` is the same
text it was before v13; `refusal` is omitted when the daemon does not recognize the error.

```json
{"type": "Error", "data": {
  "message": "governed task revision conflict: expected 2, current 3",
  "refusal": {"code": "RevisionConflict", "current_revision": 3}
}}
```

| Code | Meaning | Raised by |
|------|---------|-----------|
| `RevisionConflict` | The named revision is stale; `current_revision` is the current one | Governed mutations and producer requests (`expected_revision`), memory decisions (`expected_ledger_revision`) |
| `Unauthorized` | The request needs an operator-class connection, or the presented capability was rejected | Operator-class requests, `PresentOperatorCapability` |
| `ProjectMismatch` | The request names a project this daemon does not serve | Governed-task, memory-review, and blackboard requests |
| `NotFound` | The named record does not exist | A governed task, a memory candidate |
| `InvalidRequest` | The request is malformed | Field validation, request contracts, unparseable or oversized lines, page limits and cursors |

A client that does not know a code reads it as `Unrecognized` (`impulse_ops::refusal::RefusalCode`)
rather than failing to parse the response, and a malformed `refusal` never makes the `Error`
unreadable: anything but an object reads as no refusal, a missing or non-string `code` as
`Unrecognized`, and a `current_revision` that is not a non-negative integer as absent. `DaemonClient` returns a refused governed, memory, or
blackboard request as an `impulse_ops::refusal::RefusalError`, whose text is the same as before.
Fenced writes, idempotency conflicts, workspace mismatches, invalid transitions, and every other
failure stay plain `Error` responses. So does any failure loading or re-validating state already on
disk (a stored record with a foreign project id or an invalid registration is the daemon's problem,
not the caller's), unavailable peer credentials, and a producer receipt the ledger refuses after
the side effect ran: a `RevisionConflict` there must not invite a retry that reruns the effect, so
only the pre-check before anything runs carries the code.

### Busy

Returned when a singleton daemon resource is already owned by another request. The caller may
retry after the supplied backoff; the rejected request has not reached the provider or changed
daemon conversation state.

```json
{"type": "Busy", "data": {"resource": "agent_turn", "retry_after_ms": 250}}
```

### AgentAssistResult

Returned by `AgentAssist`. Contains the agent's response plus coordination recommendations and per-pane summaries.

```json
{"type": "AgentAssistResult", "data": {
  "success": true,
  "response": "Based on the cross-pane context...",
  "recommendations": [
    {"kind": "Conflict", "message": "src/main.rs is being edited in session-2"},
    {"kind": "Error", "message": "Previous pane encountered a timeout"}
  ],
  "pane_summaries": [
    ["pane-0", ["Modified 3 files", "Running tests"]],
    ["pane-1", ["Reviewing PR #42"]]
  ]
}}
```

| Field | Type | Description |
|-------|------|-------------|
| `success` | bool | Whether the agent request succeeded |
| `response` | string | The agent's main response text |
| `recommendations` | array | `CoordinationResult` recommendations (conflicts, errors, delegations). Empty when no insights were provided. |
| `pane_summaries` | array | Per-pane summaries as `[pane_label, summary_lines]` tuples from `aggregate_pane_summaries`. |

### AgentSpecializedResult

Returned by `AgentReviewCode`, `AgentAnalyzeError`, and `AgentSummarizePane`.

```json
{"type": "AgentSpecializedResult", "data": {
  "success": true,
  "response": "The diff introduces a potential nil dereference..."
}}
```

### ConflictCheck

Returned by `CheckConflict`:

```json
{"type": "ConflictCheck", "data": {"has_conflict": true, "conflicting_sessions": ["session-a", "session-b"]}}
```

---

## Connection Lifecycle

1. Client connects to Unix socket
2. Client sends request JSON + newline
3. Daemon processes and sends response JSON + newline
4. Connection can be reused for multiple request-response pairs
5. Client disconnects when done

The GUI maintains a persistent connection via a poller thread that sends periodic `Ping` requests and measures RTT for the status bar health indicator.

Ordinary Desktop IPC reads and writes use a two-second timeout. A profiled
`RegisterGovernedTask` read uses a dedicated 90-second bound because the daemon performs bounded Git
attestation before acknowledging it. Ambiguous transport retries reuse the exact serialized request
and idempotency key; each acknowledged attempt retains its own bound. Registration also recomputes
the supplied role compatibility from the daemon-owned runtime registry and rejects any mismatch.

---

## Error Handling

- Invalid JSON → `Error` response with parse details (`InvalidRequest` refusal from v13)
- Unknown request type → `Error` response (`InvalidRequest` refusal from v13)
- Known refusal → `Error` response with its message and a typed `refusal` (from v13)
- Other handler failure → `Error` response with error message
- Socket not found → client-side connection error (daemon not running)
- Stale socket → daemon startup detects and cleans up (since v0.1, Loop 18)

---

## Changelog

### v15 — Role grants

Added 2026-12-22 (ADR-0025 rules 12 to 14):

- `GovernedTaskRun.role_grant` (serde-defaulted, omitted when absent): `role`, sorted
  `tool_capabilities`, `credential_refs` (names only), `context_scopes` (`project_memory`,
  `project_blackboard`), optional `verification_profile`, and `source` (`default` or
  `project_policy`).
- The `role_grants` config section (`{"roles": {"<role>": {...}}}`), read at registration.
- Orchestrator roles (`super_orchestrator`, `workspace_orchestrator`) can never hold
  `file_system_read`, `file_system_write`, `network`, or `python_exec`.
- Governed task ledger schema version 4, written only once a ledger holds a grant.

### v14 — Capability evidence

Added 2026-12-22 (ADR-0025 rules 7 and 8):

- `RecordCapabilityEvidence` governed mutation (operator-class, actor `system`) carrying an
  `impulse_ops::capability_evidence::CapabilityEvidence`.
- `GovernedTaskRun.capability_evidence` records (serde-defaulted, omitted while empty), each with
  the evidence, the mandatory requirements it lowered, and whether it escalated the review.
- Event kinds `capability_evidence_recorded` and `capability_downgraded`.
- Governed task ledger schema version 3, written only once a ledger holds evidence.

### v13 — Typed refusals

Added 2026-12-21 (ADR-0025 rule 16):

- Optional `refusal: {code, current_revision?}` on the `Error` response, with codes
  `RevisionConflict`, `Unauthorized`, `ProjectMismatch`, `NotFound`, and `InvalidRequest`. The
  message is unchanged and the field is omitted for any other error.
- `impulse_ops::refusal` (`Refusal`, `RefusalCode`, `RefusalError`), shared by the daemon,
  `DaemonClient`, and the workbench wire type.
- `DaemonClient` returns a refused governed, memory, or blackboard request as a `RefusalError`.

### v12 — Paged governed-task listing

Added 2026-12-21 (ADR-0025 rule 17):

- `ListGovernedTasksPage` request variant, read-only and open to every connection class.
- `ListGovernedTasks` gains a defined tie-break: tasks with the same `created_at` now come out in
  descending id order, matching the paged form.
- `DaemonClient::list_governed_tasks_page`.

### v11 — Blackboard read endpoint

Added 2026-12-17 (ADR-0023 addendum):

- `ListBlackboardEntries` and `ReadBlackboardEntry` request variants, both read-only and open to
  every connection class.
- CLI `impulse-rs blackboard list|read`, direct or with `--daemon`. Text output replaces control
  characters so stored escape sequences cannot drive the terminal; `--json` returns content as
  stored.

### v10 — Memory review endpoint

Added 2026-12-11 (ADR-0020 handoff):

- `ListMemoryCandidates` (read-only) and `DecideMemoryCandidate` (operator-class) request variants.
- `DecideMemoryCandidateAck.indexed_records` and `index_error`, both optional and omitted when absent.
- CLI `impulse-rs memory-review list` (direct or `--daemon`) and `impulse-rs --daemon memory-review
  promote|dismiss`, which accept a full candidate id or a unique prefix of at least 8 hex characters.
- Ion `memory_search` gains scope `promoted` (included in `all`), reading promoted records from the
  retrieval index.

### v9 — Daemon governed wiring

Added 2026-09-12 (ADR-0012 amendment, ADR-0019):

- `PromoteGovernedOutcome` and `DiscardGovernedStagedWorktree` requests, both operator-class and
  both checked before any state read or side effect.
- `RegisterGovernedTask` materializes the staged worktree when the registration declares
  `world_scope: "staged_authoritative"`; that registration is operator-class, and a failed
  materialization records no task.
- Producer acknowledgements flatten the governed task and add `replayed` plus an optional
  `pending_rerun_reason`; the discard acknowledgement adds `discarded_root` and an optional
  `unreferenced_accepted_commit`. Older clients reading a bare `GovernedTaskRun` are unaffected.
- `RunGovernedVerification`, `RunGovernedSupervisorReview`, and `PromoteGovernedOutcome` wrap their
  side effect and its receipt in `State::with_reservation`, so a crash between the two is
  reconciled to `needs_rerun` and surfaced rather than silently repeated. A same-revision duplicate
  is refused with the journal's typed error. The wrapper is not panic-safe: an in-process panic is
  treated exactly like a crash.
- CLI `impulse-rs --daemon governed-promote` and `impulse-rs --daemon governed-discard`.
- A blocked promotion is a successful response carrying the typed outcome, never an error.
- A staged run whose pinned shared repository configuration drifted is refused by
  `SubmitGovernedClaim` and `RunGovernedVerification` before any Git process is spawned, answered as
  a successful-shape acknowledgement carrying `refused`, a typed `reason`, and a `remedy`. Additive
  within v9: it adds a response shape to two existing requests and no request variant.
- 2026-09-12 follow-up, additive within v9: `PromoteGovernedOutcome` answers the same refusal
  acknowledgement (`unsupported_submodules`) where it previously fell through to a plain `Error`
  string; its reservation is released and the task is unchanged, as for the other two. A drifted pin
  at promotion stays the recorded `promotion_blocked` outcome (ADR-0019 rule 6).

### v8 — Builder staged-worktree world scope

Added 2026-09-03 (ADR-0019), state and producer layer only — no request variant:

- `world_scope` on governed registrations and records, serde-defaulted `authoritative`, with
  `read_only_snapshot` and `disposable_scratch` declared but refused as unmaterializable.
- `MaterializeStagedWorktree`, `DiscardStagedWorktree`, and `RecordPromotion` mutations, all
  operator-class, plus the `StagedWorktree` record, its shared-repository-configuration pin, and the
  `GovernedPromotion` outcome.
- Loop-contract evidence on staged claims (`loop_report_digest` and `loop_report_version`).

### v7 — Socket actor provenance

Added 2026-09-02 (ADR-0018):

- `PresentOperatorCapability` request; per-connection `operator`/`non_operator` classes decided from
  peer credentials plus a per-daemon-run 0600 capability published beside the socket.
- `RecordOperatorDecision`, and a profiled task's `MarkRunning`/`MarkLaunchFailed`/
  `MarkRuntimeExited`, rejected from non-operator connections with a typed error and no revision
  change.
- `OperatorDecision.authentication` (serde-defaulted `declared`), stamped by the daemon.
- `AcceptedRunSourceAssurance::daemon_profiled_evidence_authenticated_operator` and
  accepted-run memory derivation version 2, with superseded ledger entries re-derived on load.

### v6 — Deterministic accepted-run memory candidates

Added 2026-07-15:

- `ProjectOpsSnapshot.memory_candidates` as a serde-defaulted additive read-model field.
- Versioned pending candidates derived from accepted governed-task evidence, including source
  assurance, source digest, task/criteria, subject, record/artifact references, and successful
  command evidence.
- Owner-only `MEMORY_CANDIDATES.json` projection repaired by acceptance replay or daemon startup;
  orphaned or source-mismatched records fail closed.
- Read-only Dioxus Memory rendering with no promotion, edit, or dismissal request. V6 never mutates
  `GENOME.md` or `HISTORY.jsonl` through candidate staging.

### v5 — Daemon-owned governed producers

Added 2026-07-13:

- `SubmitGovernedClaim`, `RunGovernedVerification`, and `RunGovernedSupervisorReview` request
  variants whose callers cannot supply derived producer truth.
- Optional `rust_workspace_v1` profile, exact acceptance criteria, and daemon-attested initial Git
  subject on governed task registrations.
- Detached fixed Rust verification plus strict acceptance-criteria-digest-bound, stateless,
  tool-free API Supervisor review.
- Env-routed `"$IMPULSE_CONTROL_CLI" --daemon governed-*` commands and Ion claim bridge; the packaged
  executable is `impulse-rs`. Same-user actor authorization and any accepted-run memory projection
  or promotion remain outside v5.
- One per-task lock serializes producer and lifecycle mutations, and persisted receipts deduplicate
  replay. Crash-safe exactly-once producer execution remains outside v5 until a durable pre-side-effect
  reservation journal exists.

### v4 — Daemon-owned governed tasks

Added 2026-07-13:

- `RegisterGovernedTask`, `GetGovernedTask`, `ListGovernedTasks`, and `MutateGovernedTask` request variants.
- `ProjectOpsSnapshot.governed_tasks` plus governed-task provenance on `AgentRuntime`.
- Expected-revision/idempotency-key mutations with execution state independent from review and acceptance.

### v3 — Managed-agent backpressure

Added 2026-07-11:

- `Busy { resource, retry_after_ms }` response variant shared by daemon, workbench, CLI, and GUI contracts.
- `agent_turn` busy resource for fail-fast rejection of concurrent singleton-agent turns.
- Busy requests do not invoke a provider, queue past the client timeout, or mutate cached agent state.

### v2 — Agent System additions

Added in Ralph Plan 3 (2026-03-31):

- `AgentAssist` — AI coordination with context enrichment
- `AgentReviewCode` — code review via Impulse Agent
- `AgentAnalyzeError` — error analysis via Impulse Agent
- `AgentSummarizePane` — pane summary via Impulse Agent
- `GetConflictHistory` / `ClearResolvedConflicts` — conflict audit trail management
- `RegisterDelegation` / `CompleteDelegation` / `ListDelegations` — delegation lifecycle
- `GetAgentPool` — sessions grouped by agent role
- `AgentAssistResult` response variant with `recommendations` + `pane_summaries`
- `AgentSpecializedResult` response variant
- `TrackTool`, `GetSession`, `StewardStatus/Proposals/Memory`, `ListTools`, `DescribeTool`, `Chat`
