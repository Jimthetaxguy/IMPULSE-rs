# Impulse CLI Command Reference

> Packaged executable: `impulse-rs`
> All commands: `impulse-rs [global flags] <command> [command flags]`
> Daemon mode: `impulse-rs --daemon <command>` (requires a foreground daemon in another terminal)
> Direct mode: `impulse-rs <command>` (default, stateless)

The **With `--daemon`** column distinguishes actual socket IPC from commands that still execute
locally. `—` means the command exits with an error that says which mode to use instead: without
`--daemon` in that column, with it in the **Direct** column.

## Command Matrix

| Command | Direct | With `--daemon` | Description |
|---------|--------|--------|-------------|
| `daemon` | Yes | IPC status only | Run the foreground daemon listener. `daemon --stop` fails with an explanation: the protocol has no stop request, so end the daemon process itself |
| `run` | Yes | — | Launch the 10-tab ratatui workbench |
| `session-start` | Yes | IPC | Begin a new session (`--name`, `--platform`, `--inject-mode`) |
| `session-end` | Yes | IPC | End session (`--session-id`, `--summary`, `--verify`, `--sem-diff-base`) |
| `track-write` | Yes | IPC | Record a file write (`--file`, `--session-id`) |
| `track-tool` | Yes | IPC | Record a tool use (`--tool`, `--session-id`) |
| `list-sessions` | Yes | IPC | List all sessions |
| `session-info` | Yes | IPC | Show details for a session (`<id>`) |
| `session-conflicts` | Yes | IPC | Check cross-session file conflicts (`--file`, `--session-id`) |
| `status` | Yes | IPC | Show daemon/control-plane status |
| `debug` | — | IPC | Show internal state snapshot (sessions, tools, plugins, config) |
| `conflict-history` | Yes | — | Show historical file conflict audit trail |
| `chat` | Yes | IPC | Send a message to the LLM (`--session-id`, `--message`, `--inject-mode`) |
| `genome` | Yes | — | Display genome (permanent decisions) |
| `history` | Yes | — | Display session history |
| `list-providers` | Yes | — | List available LLM providers |
| `add-decision` | Yes | — | Add a genome decision (`--description`, `--rationale`) |
| `init` | Yes | — | Initialize `.impulse/`; in a Git root append exact runtime-only ignore rules and warn on an existing blanket rule |
| `config` | Yes | — | Get/set config (`<key>`, `--value`, `--list`) |
| `extract` | Yes | — | Extract structured data using Monty (`--content`, `--json`) |
| `swarm` | Yes | — | Analyze SWARM patterns (`--agent-a`, `--agent-b`, `--threshold`) |
| `activity` | Yes | — | Show recent activity (`--limit`) |
| `hooks` | Yes | — | Generate hook configurations (`--platform`) |
| `validate-hooks` | Yes | — | Generate hook validation kit (`--platform`) |
| `orchestrate` | Yes | — | Orchestrate a multi-agent task (`--task`, `--inject-mode`) |
| `handoff` | Yes | — | Hand off context between tools (`--tool`, `--task`, `--session-id`) |
| `sync-context` | Yes | — | Synchronize context across sessions (`--session-id`, `--inject-mode`) |
| `compute-injection` | Yes | — | Compute dynamic injection selection (`--query`, `--limit`) |
| `verify` | Yes | Local | Run project verification checks |
| `search-history` | Yes | — | Search session history (`--query`, `--mode`, `--backend`, `--limit`; `--offset`/`--page` page through the first 1000 matches, `--total` counts them; `--explain`, `--json`) |
| `search-genome` | Yes | — | Search genome decisions (`--query`, `--mode`, `--backend`, `--limit`; `--offset`/`--page` page through the first 1000 matches, `--total` counts them; `--explain`, `--json`) |
| `index-memory` | Yes | — | Index memory for search (`--scope`, `--rebuild`) |
| `retrieval-status` | Yes | — | Show retrieval index status (`--check`, `--json`) |
| `tools` | Yes | — | Manage installed tools (`list`/`init`/`update`/`check`, `--tool`, `--dry-run`) |
| `docs` | Yes | — | Manage model/provider docs cache (`list`/`fetch`/`update`/`providers`/`status`, `--provider`, `--force`) |
| `model` | Yes | — | Manage models (`list`/`set`, `--provider`, `--model`) |
| `office` | Yes | — | Office document handling (`info`/`extract`, `--file`, `--goal`) |
| `credentials` | Yes | — | Manage credentials (`list`/`get`/`set`/`delete`/`status`, `--provider`, `--key`, `--socket-path`, `--tool`) |
| `steward` | Yes | — | Stewardship (`status`/`analyze`/`list`/`approve`/`reject`/`memory`/`compact`) |
| `calc` | Yes | — | Python calculation (`--expression`) |
| `exec` | Yes | — | Python execution (`--code`) |
| `system` | Yes | — | Show system info |
| `analyze` | Yes | — | Analyze session/performance (`--session-id`, `--scope`) |
| `health` | Yes | — | Health check |
| `summary` | Yes | — | Quick summary |
| `sweep` | Yes | — | Sweep stale build artifacts (`--dry-run`, `--path`, `--days`) |
| `wipe` | Yes | — | Aggressive wipe of target/ dirs (`--dry-run`, `--path`) |
| `clean-all` | Yes | — | Remove every discovered project's `target/` (`--dry-run`) |
| `sccache-setup` | Yes | — | Setup sccache compilation cache (`--check`, `--json`) |
| `build-health` | Yes | — | Disk usage report for build artifacts (`--json`) |
| `tooling-list` | Yes | — | List dynamic tools (`--category`, `--json`) |
| `tooling-describe` | Yes | — | Describe a dynamic tool (`<tool_id>`, `--json`) |
| `tooling-run` | Yes | — | Execute a dynamic tool (`<tool_id>`, `--params`, `--json`) |
| `tooling-schema` | Yes | — | Export tool schemas for agent discovery (`--format`) |
| `tooling-validate` | Yes | — | Validate manifest-defined tools (`--json`) |
| `tooling-reload` | Yes | — | Reload runtime tooling (`--json`) |
| `mcp serve` | Yes | Local | Serve the tool registry as an MCP server (`--transport stdio\|tcp`, `--port`); see [MCP Server](#mcp-server) |
| `agent-configure` | Yes | — | Configure Impulse Agent (`--provider`, `--model`, `--harness`); the API key comes from the environment (`--api-key` is refused because config.json never stores it) |
| `agent-status` | Yes | — | Show agent status (`--json`) |
| `agent-query` | Yes | — | Query the agent (`--prompt`, `--json`) |
| `guard` | Yes | — | Evaluate guardrail rules (`--action`, `--target`, `--list`, `--enable`) |
| `sem-diff` | Yes | — | Semantic diff between Git refs (`--base`, `--head`, `--json`) |
| `sem-blame` | Yes | — | Semantic blame for a file (`--file`, `--json`) |
| `sem-impact` | Yes | — | Semantic impact analysis (`--entity`, `--json`) |
| `sem-status` | Yes | — | Check if sem CLI is available (`--json`) |
| `analytics` | Yes | — | Show conflict analytics (`--json`, `--period`) |
| `describe` | Yes | Local | Emit machine-readable command registry (ATCC v1) |
| `schema` | Yes | Local | Emit JSON Schema for a command (`<command>`) |
| `plugin-list` | Yes | IPC | List registered plugins (`--json`) |
| `plugin-invoke` | Yes | IPC | Invoke a plugin action handler (`<name>`, `--path`, `--query`) |
| `ion-verify` | Yes | — | Run the Ion/Pi verification gate (`--repo`, `--diff-ref`, `--description`, `--json`) |
| `governed-claim` | — | IPC | Submit only Builder intent (`--summary`, repeated `--artifact-id`); daemon derives actor and clean Git subject |
| `governed-verify` | — | IPC | Trigger the current task's daemon-owned closed verification profile |
| `governed-review` | — | IPC | Trigger strict API-only, tool-free, stateless Supervisor review |

## Global Flags

| Flag | Description |
|------|-------------|
| `-c, --impulse-dir` | Custom `.impulse/` directory (default: `.impulse`) |
| `-v, --verbose` | Verbose output |
| `--daemon` | Route command through daemon IPC instead of direct mode |
| `--socket` | Custom Unix socket path; otherwise `IMPULSE_SOCKET_PATH`, then `.impulse/sockets/impulse.sock` |
| `--format` | Output format: `json`, `text`, `ndjson` |

## Mode Differences

**Direct mode** (default): Stateless. Each command reads from disk, processes, writes back, and exits. Best for hooks and one-off queries.

**Daemon mode** (`--daemon`): Routes commands through the running daemon via Unix socket IPC. In-memory state, periodic disk sync. Best for interactive use and the GUI.

Only entries marked **IPC** are routed through the Unix socket. Entries marked **Local** are accepted
with the flag but execute in the client process; they do not acquire daemon state or semantics.

With `--daemon`, a command that can't reach the daemon, or that the daemon refuses, prints the error
on stderr and exits nonzero. The hook commands `session-start`, `track-write` and `track-tool` are
the exception: they report the problem on stderr and still exit 0, so a daemon that is down never
breaks the agent session that runs the hook. `session-end` keeps its own rule: an unknown session
exits 0, and any other failure exits nonzero. The generated hook configs run in direct mode, so they
don't use the daemon at all.

### Governed launch routing

The three governed producer commands require `--daemon`; direct mode fails with an explicit retry
instruction. `--project-id` and `--task-id` are optional only inside a governed launch, where the
desktop runtime injects `IMPULSE_PROJECT_ID` and `IMPULSE_GOVERNED_TASK_ID`. Only a profiled
governed pane also receives `IMPULSE_SOCKET_PATH`, `IMPULSE_CONTROL_CLI`, and
`IMPULSE_GOVERNED_VERIFICATION_PROFILE`; ordinary and unprofiled panes have inherited producer
routing removed.

```bash
"$IMPULSE_CONTROL_CLI" --daemon governed-claim --summary "Implemented the exact acceptance criteria"
"$IMPULSE_CONTROL_CLI" --daemon governed-verify
"$IMPULSE_CONTROL_CLI" --daemon governed-review
```

Outside an injected pane, the equivalent prefix is `impulse-rs --daemon`. The executable name is
not `impulse`; `$IMPULSE_CONTROL_CLI` remains the launch-time path supplied by Impulse.

Ion exposes the same claim path as the typed `governed_submit_claim` tool. Neither transport can
submit actor identity, subject revision, command evidence, or a Supervisor verdict. Verification
executes the fixed profile against a detached committed subject and may run project-authored Rust
build scripts/tests; it is host-trusted execution, not an OS sandbox. Review requires a configured
API provider. A generic Claude Code/Codex/Gemini harness configuration fails closed before spawn.
Only the existing operator decision path can accept the task.

`rust_workspace_v1` requires a committed, regular root `Cargo.lock`; dependency-resolving commands
use `--locked`. It rejects source-tree symlinks, and requires the detached subject to remain
Git-clean and its bounded source-tree byte manifest, including ignored paths, to remain unchanged
after all fixed commands. Generated source-tree output makes the result inconclusive rather than
passing.

## MCP Server

`impulse-rs mcp serve` speaks JSON-RPC 2.0, one message per line, so MCP clients can launch it
over stdio. It accepts both protocol eras on the same connection:

- **2026-07-28 (stateless):** no handshake. Each request names its revision in
  `params._meta["io.modelcontextprotocol/protocolVersion"]` and carries
  `_meta["io.modelcontextprotocol/clientCapabilities"]` (a request without it gets -32602).
  `server/discover` lists the revisions that metadata may name (2026-07-28) and the capabilities.
  Results carry `resultType`, `_meta["io.modelcontextprotocol/serverInfo"]`, and, for discover,
  list and read results, `ttlMs` (5000) and `cacheScope` (`private`). Any other revision in
  metadata gets error -32022 with that list.
- **2025-11-25 and earlier:** `initialize` negotiates one of 2025-11-25, 2025-06-18, 2025-03-26 or
  2024-11-05, falling back to the newest when the client asks for another. `ping` still answers.
  These revisions are reached only through `initialize`, not through request metadata.

Methods: `initialize`, `ping` (handshake era), `server/discover`, `tools/list`, `tools/call`,
`resources/list`, `resources/read` and `resources/templates/list` (always empty). Tools run with
the MCP execution origin, so capabilities stay deny-by-default. An unknown tool or a malformed
call (no name, `arguments` that is not an object) is a -32602 protocol error; a denied tool, a
failing tool or invalid argument values come back as a result with `isError: true`. A resource
whose file doesn't exist yet is -32602, as MCP asks for a resource that does not exist.
Resources follow the same file-read rule as tools: they are listed and readable only when the
server has the `filesystem_read` capability and the file sits under
`tool_execution.allowed_read_roots` (by default the project and its `.impulse`; an empty list
allows any path). Otherwise they are left out of the list and a read gets -32602 saying they are
outside the server's read permissions. A symlink is followed before the check, and the checked
path is the one read.

A client sees one view of `config.json`, whether it reads `impulse://config` or calls
`config_get`:

- Only keys the file sets and Impulse knows are shown. A field Impulse never saves (the agent
  API key) and any unknown key written in by hand are left out.
- `model_endpoints` and `blackboard` are shown as their own types write them, including the
  defaults they fill in; a section with a field its type doesn't know is left out.
- A set `conflict_webhook_url` shows as `[redacted]`, and each `external_mcp_servers` command
  line shows as `[redacted]`, since either can carry a token.
- In any string, a URL keeps its scheme, host and path. A query or fragment becomes
  `[redacted]`, and a URL with an `@` in it (a user name or password) shows as
  `scheme://[redacted]`.
- Numbers, strings and booleans are shown as the file writes them.

A `config.json` that isn't valid configuration is not shown: the resource gets -32603, and
`config_get` returns an error. For MCP and voice callers, read tools such as `file_read` refuse an
Impulse `config.json` as a plain file, since it would carry what the view leaves out. The
resource is listed whenever the file is within the read roots, so a read of an invalid
`config.json` can still fail with -32603.
A voice peer that confirms a `bash_exec` or `python_exec` call can still read any file the command
can, `config.json` included; only the trusted stdio peer can confirm such a call.
The server starts even when the Impulse folder doesn't exist yet, since a client may launch it
from any directory. It doesn't create the folder; it serves without the capabilities manifest,
lists no resources until the files exist, and says so once on stderr. `impulse-rs init` with the
same `--impulse-dir` creates the folder. A manifest that can't be updated is also reported on
stderr rather than stopping the server.
Notifications, client responses and blank lines get no reply. On stdio, stdout carries only
protocol messages. A line over 10 MB gets one error with a null id and then ends the session,
because the rest of the line can't be skipped safely.

A line without a `"jsonrpc"` member is answered in the older Impulse shape
(`{"method": ..., "params": ...}` in, a bare result out), so existing scripts keep working.

Example client entry (paths are placeholders):

```json
{"mcpServers": {"impulse": {"command": "impulse-rs", "args": ["--impulse-dir", "/path/to/.impulse", "mcp", "serve"]}}}
```

The protocol code lives in `impulse-rs/src/mcp/protocol.rs`, apart from the transports and tool
dispatch, so a later spec revision is a change in one file. Impulse launches no external MCP
servers today; the reserved `external_mcp_servers` config key is unused, and an allowlist should
come with the first client that launches one.

## Feature Flags

| Flag | Default | Commands Affected |
|------|---------|-------------------|
| `office-support` | Yes | `office` |
| `photon-subagent` | Yes | Ion `photon` |
| `datafusion-support` | No | Advanced analytics |

`calc` and `exec` run through the in-process Monty sandbox in `src/tools/python.rs`. They are not behind a feature flag. `extract` and `compute-injection` use the always-compiled keyword helpers in `src/monty/`.
