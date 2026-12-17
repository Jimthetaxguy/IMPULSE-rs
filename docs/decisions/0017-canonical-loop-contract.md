---
title: "ADR-0017: Canonical Loop Contract"
description: Typed loop budgets, layered stop conditions, and termination evidence for Impulse-owned loops
status: review
created: 2026-09-01
updated: 2026-09-12
type: decision
category: architecture
phase: all
audience: builders
deciders: [Impulse Maintainers]
tags: [adr, loop, ion, governance, evidence, context-budget]
---

# ADR-0017: Canonical Loop Contract

## Status

Proposed and implemented on lane `claude/loop-contract-20260901`; accepted on merge.
Provenance: the unfiled 2026-08-09 loop-discipline draft in `_working-files`, reduced to the
slice that can be proven in code today.

## Context

ADR-0011 through ADR-0013 govern *runs*: registration, four separated attestations, detached
verification, operator-required acceptance, and review-only memory candidates. None of them
govern the *loops* inside a run. Loop safety existed only as scattered per-call-site constants:
the Ion tool loop capped rounds (`DEFAULT_MAX_TOOL_ROUNDS`) and wall-clock time
(`DEFAULT_TOOL_LOOP_TIMEOUT`), and the harness subprocess query had its own timeout. Two failure
modes those constants do not catch are the ones that actually waste budget in practice:

- the model re-issues the exact same tool call round after round, and
- the same tool fails the same way round after round while the model keeps retrying.

Both burn every remaining round and the whole wall-clock budget before anything stops them, and
when they do stop, the only evidence is a bare error variant. Nothing records how many rounds ran,
how many tool calls executed, or why the loop ended. That evidence is exactly what a future
harness-diagnosis loop (the drafted ADR-0016, following the AutoSaddler finding that
trace-grounded diagnosis beats shallow reflection) needs as input, and what an operator surface
needs to explain a stalled agent.

Circuit-breaker termination with layered stop conditions (iteration cap, budget cap, no-progress
detection) is the established pattern for agent loops. Impulse adopts the pattern as a typed
primitive rather than as more constants.

## Decision

1. **Every Impulse-owned loop runs under a declared `LoopContract`.** A contract is a stable name
   plus a `LoopBudget`: `max_rounds` and `wall_clock` (hard caps, always enforced) and two
   optional no-progress detectors, `max_repeated_call_streak` and `max_same_error_streak`. A
   contract that could never run (zero rounds, zero wall clock, a zero streak limit) fails
   validation and is rejected before the loop starts. The stored contract is only replaceable
   through a validating setter, and the *effective* contract, after any per-call round or
   wall-clock override, is validated again at the execution boundary.
2. **A `LoopBreaker` evaluates every trip condition on every round.** The breaker admits each
   model round (`begin_round`) and observes each executed tool call (`observe_call`). A repeated
   call is the same tool name with structurally equal input, compared through key-order-independent
   canonical JSON. A same-error streak is consecutive error results from the same tool whose
   trimmed first line matches. A different call resets the first streak; a non-error result or a
   different error resets the second. An error signature is the first line of the result that
   carries a letter or digit, so a pretty-printed JSON failure payload (whose first line is `{`)
   is keyed by its first field rather than matching every other failure. The breaker also closes
   each round: the same set of calls requested in `max_repeated_call_streak` consecutive rounds
   trips `RepeatedRound`, which catches a batch such as `[read a, read b]` re-issued every round
   that the per-call comparison cannot see. A trip stops the loop immediately, including the
   remaining calls of a batched tool-use response; the caller must not continue.
3. **Termination is typed evidence.** Every run leaves a `LoopReport`: contract name,
   `LoopTermination` (`Completed`, `Tripped { trip }` with a `LoopTrip` of `RoundCap`,
   `WallClock` (milliseconds), `RepeatedCall`, `RepeatedRound`, or `SameError`, or
   `Failed { error }` when a model round itself failed), rounds used, tool calls that completed,
   tool calls that were dispatched but interrupted by the wall clock, tool errors, and elapsed
   time. A run clears the previous report when it starts, so a reader never sees stale evidence
   describing a later turn.
   Reports are serde round-trippable and carry no verdict: a trip is an execution fact, not
   a rejection, not a failed claim, and not a verification outcome. This extends ADR-0011's
   "process exit is not acceptance" with "a trip is not review".
4. **The contract owns the defaults.** `DEFAULT_MAX_TOOL_ROUNDS` and `DEFAULT_TOOL_LOOP_TIMEOUT`
   are defined from `LoopContract::ion_tool_loop()` so a constant and the contract can never
   disagree. Existing error variants stay for callers that match on them; the two new trips
   surface as `AgentError::ToolLoopStalled { trip }`.
5. **Wall-clock enforcement stays with the caller.** `tokio::time::timeout` still bounds the
   whole exchange; the breaker records the `WallClock` trip so the report is complete. Full
   mid-`.await` interruptibility remains out of scope, as before.
6. **The module depends on no provider, tool, or daemon type.** The same contract will bound
   governed Builder iterations and future scheduled or autonomous runs without a second breaker.

## Consequences

- Ion's REPL now stops a stalled model after three identical calls, three identical batches, or
  three identical failures instead of spending the full ten rounds, and
  `ChatState::last_loop_report` exposes why.
- A user who declines a gated tool three times in one turn ends that turn: declines are error
  results with one fixed signature, so the same-error detector trips and the REPL prints the
  reason. This is intended. A human saying no three times is a stronger stop signal than any
  budget, and the next prompt starts clean.
- A tool call cut off by the wall clock while running is reported as interrupted, not as never
  having happened. Whether that call's side effects landed is unknowable to the loop; the report
  says so instead of implying no tool ran.
- Callers of `chat_with_tools` that matched on `ToolLoopLimitExceeded` or `ToolLoopTimedOut` are
  unchanged; callers that render errors generically already show the new trip's `Display`.
- The report is the first typed loop-evidence record. Persisting it beside governed-task
  evidence, attaching it to `GovernedTaskEvent` chains, and feeding it to a harness-diagnosis
  producer are follow-on work, sequenced after ADR-0016 is accepted.
- Not adopted here: heartbeat liveness, checkpoint/replay of loop state, HALF_OPEN automatic
  probes, decision-trace records, and external-trigger intake. Each stays with the 2026-08-09
  draft until it can be proven in code; external triggers remain blocked behind socket
  peer-credential authorization.
- The harness subprocess timeout (`DEFAULT_HARNESS_TIMEOUT`) is not yet expressed as a contract.
  Moving it is mechanical and should happen when that path grows a second stop condition.

## Verification

This decision is represented when tests prove:

1. every contract type round-trips through serde;
2. invalid budgets are rejected with a typed error;
3. the breaker trips on round cap, repeated identical calls (key order ignored), and same-error
   streaks, and resets exactly as rule 2 states;
4. `Agent::chat_with_tools` surfaces each trip as the documented `AgentError`, leaves history
   untouched, stops a batched tool-use response at the tripping call, records a `LoopReport` on
   completion, cap, timeout, stall, and provider failure, and rejects an invalid effective
   contract before any model round runs;
5. `DEFAULT_MAX_TOOL_ROUNDS` and `DEFAULT_TOOL_LOOP_TIMEOUT` equal the Ion contract's budget.

Source of truth: `impulse-rs/src/loop_contract.rs`, `impulse-rs/src/llm_backends/mod.rs`,
`impulse-rs/src/error.rs`.


## Addendum, 2026-09-12: context budget (Stage 1b-A)

Status unchanged. This addendum records one additive rule; it revises nothing above.

**Rule 7. A loop may also declare what its own conversation may weigh, and must try to fit before
it trips.** `LoopBudget` gains `max_context_chars: Option<usize>` (serde default `None`, rejected
when `Some(0)`), `LoopTrip` gains `ContextBudget { chars, limit }`, and `LoopReport` gains
`compactions`. Unlike every trip in rule 2, this one is not reached on first breach: the loop first
compacts tool-result content oldest-first into a bounded stub that preserves the `tool_use` id and
names the originating tool, and only trips when compaction cannot get the history back under
budget. Two classes of content are never compacted: prose — the user's turn and the model's own
words — and **the results this run produced**, which the model has not been shown even once. A
loop that cannot fit without touching either trips instead of silently eliding it. That second
exemption is scoped to the current run: a tool result carried in from an earlier, completed turn
has already been seen and is ordinary compactible history.

The budget is evaluated *before* the round is admitted, so a history that never fit reports
`rounds_used: 0` rather than claiming a round it never spent.

**Rule 8. A truncated or refused turn is neither executed nor completed.** A provider that stops on
`max_tokens` while emitting tool calls produced a partial batch: a call's input may be missing
fields, or the batch may be missing calls. Running it executes the model's half-written intent;
returning it as a final reply hands the caller an empty string with a `Completed` report and no
tool ever run — a truncation rendered as a successful answer. The loop fails with
`AgentError::TruncatedToolCall { provider, tool_calls }` instead, history untouched. A truncated
*plain* reply is unaffected: it is still the model's answer and is returned as before.

The same principle covers a provider that declines, on every provider: an OpenAI-style refusal
(`message.refusal` with null content), a blocked completion
(`finish_reason: "content_filter"`), and Anthropic's `stop_reason: "refusal"` all return
`AgentError::ProviderRefusal { provider, message }` rather than an empty assistant message
committed as success — with the response text when there is any, and a fixed reason when there is
not. An empty reply is never an acceptable rendering of "the model would not answer".
`StopReason::Other` keeps its literal meaning, a stop reason this code does not recognize, and such
a response still completes normally.

Measurement and compaction live with the caller (`llm_backends`), which owns the message types;
this module declares the limit, counts the compactions, and names the trip. Rule 6 is therefore
preserved: `loop_contract` still depends on no provider, tool, or daemon type.

**Measurement is of what is sent, at its widest.** A call's input costs different amounts on
different wires: Anthropic sends it as a JSON object, OpenAI as `function.arguments`, a JSON
*string* holding that object's serialization, so quotes and backslashes are escaped twice.
Measuring the un-escaped form under-counted the OpenAI wire by roughly 1.28x on escape-heavy
inputs. The measurement therefore takes `WireFormat::widest_tool_input_chars` — the largest
rendering across every wire shape — rather than reading the shape off the running provider. Reading
it off the provider would mean a `LlmProvider` trait method, and a defaulted trait method is
exactly how this under-measurement would return: a future provider that forgets to override it
silently measures its own traffic short. The widest can never under-count for anyone; over-counting
only spends the budget's deliberate headroom slightly sooner.

**Already-compacted is tracked by identity.** The run carries a set of compacted `tool_use_id`s
beside the working history, committed with it on success and discarded with it on every error path.
Classifying by the stub's marker text was wrong in both directions: a re-wrapped stub no longer
begins with the marker, and a genuine tool result that merely contains it was skipped as though it
were a stub, tripping the budget where compaction would have succeeded.

**A stub carries untrusted text and must stay framed.** The tool name a stub quotes comes from the
model's own request, not from a registry, so it is rendered through `serde_json::Value::String`
(escaping quotes, backslashes, and control characters) and bounded to 64 characters. Because a stub
replaces the result's *entire* stored content — including any framing the executor applied — it is
re-wrapped through `ToolExecutor::wrap_compaction_stub`, a hook on the executor because the
executor is the layer that framed the content in the first place. `llm_backends` neither knows nor
imports what that framing is.

The Ion contract defaults to 200,000 characters (`ION_DEFAULT_MAX_CONTEXT_CHARS`); the governed
Builder contract leaves the budget unset, because the daemon holds claim records rather than a
conversation. `LoopReport::compactions` is omitted from the wire form when zero, so every
already-persisted governed `loop_report_digest` reproduces byte-for-byte and
`GOVERNED_BUILDER_LOOP_VERSION` does not move.

Rule 3's invariant is unchanged: compaction mutates only the caller's working copy, a trip discards
it, and history is committed only on success. A `ContextBudget` trip surfaces through the existing
`AgentError::ToolLoopStalled { trip }` rather than a new error variant.

**Verification.** This addendum is represented when tests prove: a budget of `Some(0)` is rejected;
`LoopBudget`, `LoopTrip::ContextBudget`, and a `LoopReport` carrying `compactions` round-trip
through serde, and JSON written before either field existed still loads; a zero compaction count
never reaches the wire form; compaction preserves `tool_use_id`, runs oldest-first, stops as soon
as it is under budget, refuses to grow the history, never re-compacts a result whose id the run already
recorded, still compacts a genuine result that merely contains the stub marker, and never touches
the newest round's results; the compaction record is committed with history on success, discarded
with it on failure, and cleared by `clear_history`; a history of prose alone over budget trips; the measurement of an
escape-heavy input is the OpenAI rendering, not the Anthropic one; a hostile tool name survives only
as an escaped, bounded JSON string; a stub is re-wrapped in the executor's framing; and
`chat_with_tools` surfaces the trip as `ToolLoopStalled` with history untouched, a `Tripped`
report, and `rounds_used: 0` when nothing ever fit. a result carried in from an
earlier completed turn is compactible on the next turn while one this run produced is not. Rule 8
is represented when a provider stopping on `max_tokens` with tool calls returns
`TruncatedToolCall`, runs no tool, leaves history untouched, and never returns `Ok("")`, while a
truncated plain reply still completes; and when an OpenAI-style `refusal`, a `content_filter`
finish, or an Anthropic `stop_reason: "refusal"` returns `ProviderRefusal` rather than an empty
success — carrying the response text when there is any and a fixed reason when there is not, and
leaving history untouched — while an empty or null `refusal` field on an ordinary reply, and an
unrecognized stop reason carrying real text, both still complete.

Full design, including the algorithm's exact ordering and what was deliberately not adopted:
`docs/superpowers/specs/2026-09-01-loop-contract-design.md` (addendum of the same date).

## Addendum, 2026-12-17: token and money budgets

The round cap and wall clock bound how long a loop runs, not what it spends. A model that reads
large files every round can burn far more tokens inside ten rounds than its owner expects, and
nothing in the contract saw it. This addendum adds two optional budgets to `LoopBudget`, both
per run (one Ion exchange, one `chat_with_tools` call):

- `max_tokens`: every token the run's model rounds reported, input and output, with cached input
  (cache writes and cache reads) counted in full. 2,000,000 for the Ion tool loop
  (`ION_DEFAULT_MAX_TOKENS`, a runaway guard well above a normal exchange), unset for the governed
  Builder.
- `max_cost_micro_usd`: estimated spend in micro-dollars. Unset by default everywhere. Ion takes it
  from `budgets.ion.max_usd` in `<impulse_dir>/config.json`.

Rules:

1. Usage is observed after each model round (`LoopBreaker::observe_usage`), as soon as the response
   exists, so the report carries it whatever happens next. `LoopReport` gains `tokens_used`,
   `cost_micro_usd`, and `unpriced_rounds`, each omitted from the wire form at zero, so every
   governed report (which never sees Builder model usage) serializes exactly as before and
   `GOVERNED_BUILDER_LOOP_VERSION` does not move.
2. A budget is spent when the running total reaches its limit. If the round that spent it asked for
   tools, the loop trips (`LoopTrip::TokenBudget` or `LoopTrip::SpendBudget`, surfaced as
   `ToolLoopStalled`) before any of them run, with history untouched like every trip. If the round
   was the final answer, the answer is kept: it is already paid for, and throwing it away would
   spend the budget for nothing. A round's own size is not predicted; the last round may overshoot
   the limit by up to one response.
3. Spend is an estimate: reported tokens times a list price (`llm_backends::pricing`). It rounds
   up per round, prices a cache write at 1.25x input and a cache read at 0.1x input, and matches a
   model only by exact name or a dated snapshot of it, after stripping a cloud prefix such as
   `us.anthropic.`. The built-in table holds Anthropic first-party prices; `budgets.prices` adds
   or overrides any model, including a local one at zero.
4. With a money cap set, an unpriced model is a trip, not a free pass: `admit_model` raises
   `LoopTrip::UnpricedModel` before the provider is called, and no round is claimed. A round is
   priced by the model the provider reports, since a fallback endpoint may have served it; the
   requested model stands in only when the response names none. If the model that served a round
   has no price, that round trips `UnpricedModel` too, so spend through an unpriced fallback stops
   after one round instead of counting as free. Without a money cap, unpriced rounds only
   increment `unpriced_rounds`.
5. A `budgets` section that is present but invalid (unknown key, negative or non-numeric amount,
   zero cap) fails closed: Ion refuses chat turns and names the problem, rather than running without
   a cap its owner believes is set. A `config.json` that is not valid JSON fails closed the same way
   when its text mentions `budgets`; a missing file, or a broken one that never mentions budgets,
   keeps the defaults, as it does for `model_endpoints`.

Not in this addendum: budgets for the governed Builder or daemon harness turns, budgets that
accumulate across exchanges or per project, and live price lookup.

Verification: the new trips round-trip through serde and display amounts in dollars; validation
rejects zero caps; a token or money budget trips at its limit and not before; the token trip wins
when both are spent in one round; a tool round over budget runs none of its tools while a final
answer over budget is returned with a `Completed` report; cached tokens count; a money cap with an
unpriced model trips with `rounds_used: 0` and the provider never called; pricing matches exact
names and dated snapshots only, rounds up, applies the long-prompt tier, and falls back from the
reported model to the requested one; and `config.json` budgets apply, `null` removes the token cap,
and every invalid form is rejected and refuses the next turn.

## Related Documents

- [`0011-governed-task-run-lifecycle.md`](0011-governed-task-run-lifecycle.md)
- [`0012-daemon-owned-governed-runtime-producers.md`](0012-daemon-owned-governed-runtime-producers.md)
- [`0015-harness-owned-step-model.md`](0015-harness-owned-step-model.md)
- `docs/superpowers/specs/2026-09-01-loop-contract-design.md`
- `docs/plans/worktrees/2026-09-01-claude-loop-contract.md`
