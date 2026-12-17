//! Canonical loop contract for Impulse-owned iterative loops (ADR-0017).
//!
//! Before this module, loop safety lived in scattered per-call-site
//! constants: the Ion tool loop capped rounds and wall-clock time, and the
//! harness subprocess query had its own timeout. Nothing declared, in one
//! typed place, what a loop may spend, when it must stop, and what it leaves
//! behind when it stops. This module supplies that contract:
//!
//! - [`LoopBudget`] / [`LoopContract`]: the declared budget a loop runs under.
//! - [`LoopBreaker`]: the per-run state machine that evaluates every trip
//!   condition on every round (a circuit breaker in the CLOSED state; a trip
//!   opens it and the loop must stop).
//! - [`LoopTrip`] / [`LoopTermination`] / [`LoopReport`]: typed termination
//!   evidence. A report is loop evidence for operators and future harness
//!   diagnosis; it decides nothing on its own.
//!
//! The module is deliberately independent of provider, tool, and daemon
//! types so the same contract can bound Ion tool loops today and governed
//! Builder iterations later. Wall-clock enforcement stays with the caller
//! (`tokio::time::timeout`); the breaker records the trip so the report is
//! complete either way.

use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default round cap for the Ion tool loop (TUI_SPEC.md T9).
pub const ION_DEFAULT_MAX_ROUNDS: usize = 10;
/// Default wall-clock budget for one Ion tool-loop exchange.
pub const ION_DEFAULT_WALL_CLOCK: Duration = Duration::from_secs(180);
/// Default consecutive identical tool calls that trip the Ion loop.
pub const ION_DEFAULT_REPEATED_CALL_STREAK: usize = 3;
/// Default consecutive identical tool errors that trip the Ion loop.
pub const ION_DEFAULT_SAME_ERROR_STREAK: usize = 3;
/// Default total tool calls one Ion tool-loop exchange may run.
///
/// The round cap alone does not bound the work: one round runs every call
/// the model batched into it, so ten rounds of wide fan-out could run any
/// number of ungated reads. Fifty is five calls a round across the full ten
/// rounds, enough for a real investigation and well short of a runaway.
pub const ION_DEFAULT_MAX_TOOL_CALLS: usize = 50;
/// Default context budget for the Ion tool loop, in characters of working
/// conversation history.
///
/// Characters, not tokens: the budget has to be measurable without a
/// tokenizer, because the same contract bounds Anthropic, OpenAI, and
/// MiniMax runs and every one of them tokenizes differently. A character
/// count is the cheapest measure that is exact, provider-neutral, and
/// reproducible from a stored history.
///
/// 200,000 is chosen against the *smallest* context window in the supported
/// model set (200k tokens). At the commonly cited ~3.5-4 characters per
/// token for English prose and code, 200,000 characters is roughly 50-57k
/// tokens — about a quarter of that window. The remaining headroom is
/// deliberate: the measured history excludes the system prompt and the tool
/// schemas that ride along on every request, the model's own reply has to
/// fit, and a compaction pass that only begins once the window is nearly
/// full has nothing cheap left to drop. The budget is a *working-set* cap
/// that keeps turns small and affordable, not a last-resort guard against
/// provider rejection.
pub const ION_DEFAULT_MAX_CONTEXT_CHARS: usize = 200_000;
/// Default token budget for one Ion tool-loop exchange: every input, cached
/// input, and output token the provider reports, summed across rounds.
///
/// A runaway guard, not a working limit. The context budget above keeps one
/// round's history near 50-100k tokens (characters-per-token runs from ~2
/// for dense JSON to ~4 for prose), and ten such rounds plus the system
/// prompt, tool schemas, and replies stay under a million. Two million leaves
/// that whole range untripped while still stopping a loop that has gone far
/// past anything a normal exchange spends.
pub const ION_DEFAULT_MAX_TOKENS: u64 = 2_000_000;

/// Claim cycles a governed Builder may spend on one task (ADR-0019 rule 6).
pub const GOVERNED_BUILDER_MAX_CLAIM_CYCLES: usize = 5;
/// Wall-clock budget for one governed Builder task, measured from registration.
pub const GOVERNED_BUILDER_WALL_CLOCK: Duration = Duration::from_secs(4 * 60 * 60);
/// Consecutive verification failures with the same signature that trip the
/// governed Builder loop.
pub const GOVERNED_BUILDER_SAME_FAILURE_STREAK: usize = 3;
/// Version of the governed Builder loop evidence contract.
///
/// Bump this whenever anything that feeds a persisted `loop_report_digest`
/// changes: the budget constants above, the shape of [`LoopReport`], or the
/// way the digest is composed. A stored claim records the version its digest
/// was computed under, and ledger replay only recomputes digests written under
/// the version it is running — so revising a constant can never make an
/// existing `GOVERNED_TASKS.json` unloadable.
pub const GOVERNED_BUILDER_LOOP_VERSION: u32 = 1;

/// Longest error signature retained for same-error detection and reports.
const ERROR_SIGNATURE_MAX_CHARS: usize = 120;

/// What one loop may spend before it must stop.
///
/// `max_rounds` and `wall_clock` are hard caps and always enforced. The two
/// streak limits detect a loop that is technically still running but no
/// longer making progress: a model re-issuing the exact same tool call, or a
/// tool failing the same way over and over. `None` disables that detector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopBudget {
    /// Maximum model round trips in one loop run. Must be non-zero.
    pub max_rounds: usize,
    /// Wall-clock budget for the entire run. Must be non-zero.
    pub wall_clock: Duration,
    /// Trip when this many consecutive tool calls are identical
    /// (same tool name and structurally equal input).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_repeated_call_streak: Option<usize>,
    /// Trip when this many consecutive tool results are errors from the same
    /// tool with the same error signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_same_error_streak: Option<usize>,
    /// Characters of working conversation history the loop may carry into a
    /// model round. Unlike the caps above this one is not purely a stop
    /// condition: a loop that exceeds it first tries to get back under it by
    /// compacting (see [`LoopTrip::ContextBudget`] and the caller-side
    /// compaction in `llm_backends`), and only trips when compaction cannot.
    /// `None` disables the budget. Must be non-zero when set.
    ///
    /// Measurement and compaction live with the caller, which owns the
    /// message types; this module only declares the limit, counts the
    /// compactions, and names the trip (ADR-0017 rule 6: no provider, tool,
    /// or daemon types here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_chars: Option<usize>,
    /// Tool calls the whole run may execute, across every round. Checked
    /// before each call runs, so the call that would exceed it never does.
    /// `None` disables the cap. Must be non-zero when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<usize>,
    /// Provider-reported tokens the whole run may spend: input, cached input
    /// (written and read), and output, summed across every round. `None`
    /// disables the cap. Must be non-zero when set.
    ///
    /// Checked after each round's usage arrives, so it bounds what the loop
    /// *starts*, not what one round can cost: the round that crosses the
    /// line has already been paid for. When that round asked for tools, the
    /// loop trips before running them; when it was the final answer, the
    /// answer is kept, because discarding a reply that has already been paid
    /// for saves nothing (see [`LoopBreaker::observe_usage`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Estimated spend the whole run may reach, in millionths of a US
    /// dollar. Integer micro-dollars keep the budget exact and comparable
    /// (`Eq`), and one micro-dollar is far below any single request's cost.
    /// `None` disables the cap. Must be non-zero when set.
    ///
    /// Enforced like [`LoopBudget::max_tokens`]. The price of each round is
    /// the caller's business (ADR-0017 rule 6: no provider types here); the
    /// breaker only sums what it is told. A round whose model has no known
    /// price cannot be counted, so with this cap set such a round trips
    /// [`LoopTrip::UnpricedModel`] instead of running uncounted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micro_usd: Option<u64>,
}

impl LoopBudget {
    /// The budget the Ion REPL tool loop runs under by default.
    pub fn ion_default() -> Self {
        Self {
            max_rounds: ION_DEFAULT_MAX_ROUNDS,
            wall_clock: ION_DEFAULT_WALL_CLOCK,
            max_repeated_call_streak: Some(ION_DEFAULT_REPEATED_CALL_STREAK),
            max_same_error_streak: Some(ION_DEFAULT_SAME_ERROR_STREAK),
            max_context_chars: Some(ION_DEFAULT_MAX_CONTEXT_CHARS),
            max_tool_calls: Some(ION_DEFAULT_MAX_TOOL_CALLS),
            max_tokens: Some(ION_DEFAULT_MAX_TOKENS),
            // Off by default: a money cap needs a price for every model the
            // loop might call, and only the operator knows what their local
            // or negotiated models cost. Set it in config.json.
            max_cost_micro_usd: None,
        }
    }

    /// The budget one governed Builder task runs under.
    ///
    /// A round here is a worker completion claim, not a model round trip, and
    /// the wall clock is measured from task registration rather than from a
    /// single exchange. The repeated-call detector is disabled: the daemon
    /// never sees the Builder's individual tool calls.
    ///
    /// The context budget is disabled for the same reason: the daemon holds
    /// claim records, not the Builder's conversation, so it has no history to
    /// measure or compact. So is the tool-call cap, and leaving it `None`
    /// also keeps the serialized budget, and with it every stored
    /// `loop_report_digest`, unchanged. The token and money caps stay `None`
    /// for both reasons: the daemon never sees the Builder's model usage.
    pub fn governed_builder() -> Self {
        Self {
            max_rounds: GOVERNED_BUILDER_MAX_CLAIM_CYCLES,
            wall_clock: GOVERNED_BUILDER_WALL_CLOCK,
            max_repeated_call_streak: None,
            max_same_error_streak: Some(GOVERNED_BUILDER_SAME_FAILURE_STREAK),
            max_context_chars: None,
            max_tool_calls: None,
            max_tokens: None,
            max_cost_micro_usd: None,
        }
    }

    /// Evaluate the budget against externally observed, already-persisted
    /// counts and elapsed time.
    ///
    /// Deliberately pure: it reads no clock, so replaying a stored event
    /// history with the timestamps that history carries produces the same
    /// verdict it produced when the event was first written.
    pub fn evaluate_observed(&self, observed: &LoopObservation<'_>) -> Option<LoopTrip> {
        if observed.rounds_used >= self.max_rounds {
            return Some(LoopTrip::RoundCap {
                rounds: self.max_rounds,
            });
        }
        if observed.elapsed >= self.wall_clock {
            return Some(LoopTrip::WallClock {
                millis: u64::try_from(observed.elapsed.as_millis()).unwrap_or(u64::MAX),
            });
        }
        if let (Some(limit), Some(same_error)) = (self.max_same_error_streak, &observed.same_error)
        {
            if same_error.streak >= limit {
                return Some(LoopTrip::SameError {
                    tool: same_error.tool.to_string(),
                    streak: same_error.streak,
                    signature: error_signature(same_error.signature),
                });
            }
        }
        None
    }
}

/// A run of consecutive identical failures observed outside the breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SameErrorObservation<'a> {
    pub tool: &'a str,
    pub streak: usize,
    pub signature: &'a str,
}

/// Loop state observed from a durable record rather than from a live breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopObservation<'a> {
    /// Rounds already spent, counting the round being admitted.
    pub rounds_used: usize,
    /// Time elapsed since the loop started, derived from stored timestamps.
    pub elapsed: Duration,
    pub same_error: Option<SameErrorObservation<'a>>,
}

/// A named loop plus the budget it declares before running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopContract {
    /// Stable loop identity used in reports (for example `ion_tool_loop`).
    pub name: String,
    pub budget: LoopBudget,
}

/// Why a [`LoopContract`] cannot be run.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LoopContractError {
    #[error("loop contract '{name}' must allow at least one round")]
    ZeroRounds { name: String },
    #[error("loop contract '{name}' must have a non-zero wall-clock budget")]
    ZeroWallClock { name: String },
    #[error("loop contract '{name}' streak limit '{limit}' must be non-zero when set")]
    ZeroStreak { name: String, limit: &'static str },
    #[error("loop contract '{name}' context budget must be non-zero when set")]
    ZeroContextBudget { name: String },
    #[error("loop contract '{name}' tool-call budget must be non-zero when set")]
    ZeroToolCallBudget { name: String },
    #[error("loop contract '{name}' token budget must be non-zero when set")]
    ZeroTokenBudget { name: String },
    #[error("loop contract '{name}' money budget must be non-zero when set")]
    ZeroSpendBudget { name: String },
}

impl LoopContract {
    /// The contract the Ion REPL tool loop runs under by default.
    pub fn ion_tool_loop() -> Self {
        Self {
            name: "ion_tool_loop".to_string(),
            budget: LoopBudget::ion_default(),
        }
    }

    /// The contract one governed Builder task runs under (ADR-0019 rule 6).
    pub fn governed_builder() -> Self {
        Self {
            name: "governed_builder".to_string(),
            budget: LoopBudget::governed_builder(),
        }
    }

    /// Rejects budgets that could never run or could never trip.
    pub fn validate(&self) -> Result<(), LoopContractError> {
        if self.budget.max_rounds == 0 {
            return Err(LoopContractError::ZeroRounds {
                name: self.name.clone(),
            });
        }
        if self.budget.wall_clock.is_zero() {
            return Err(LoopContractError::ZeroWallClock {
                name: self.name.clone(),
            });
        }
        if self.budget.max_repeated_call_streak == Some(0) {
            return Err(LoopContractError::ZeroStreak {
                name: self.name.clone(),
                limit: "max_repeated_call_streak",
            });
        }
        if self.budget.max_same_error_streak == Some(0) {
            return Err(LoopContractError::ZeroStreak {
                name: self.name.clone(),
                limit: "max_same_error_streak",
            });
        }
        if self.budget.max_context_chars == Some(0) {
            return Err(LoopContractError::ZeroContextBudget {
                name: self.name.clone(),
            });
        }
        if self.budget.max_tool_calls == Some(0) {
            return Err(LoopContractError::ZeroToolCallBudget {
                name: self.name.clone(),
            });
        }
        if self.budget.max_tokens == Some(0) {
            return Err(LoopContractError::ZeroTokenBudget {
                name: self.name.clone(),
            });
        }
        if self.budget.max_cost_micro_usd == Some(0) {
            return Err(LoopContractError::ZeroSpendBudget {
                name: self.name.clone(),
            });
        }
        Ok(())
    }
}

/// The condition that opened the breaker and stopped the loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoopTrip {
    /// The round cap was reached without a final reply.
    RoundCap { rounds: usize },
    /// The wall-clock budget elapsed. Recorded by the caller that enforces
    /// the timeout. Milliseconds, so a sub-second budget is reported
    /// faithfully.
    WallClock { millis: u64 },
    /// The model issued the same tool call `streak` times in a row.
    RepeatedCall { tool: String, streak: usize },
    /// The model issued the same set of `calls` tool calls in `streak`
    /// consecutive rounds. Catches a batch such as `[read a, read b]`
    /// re-issued every round, which the per-call detector cannot see.
    RepeatedRound { calls: usize, streak: usize },
    /// The same tool failed with the same error signature `streak` times in
    /// a row.
    SameError {
        tool: String,
        streak: usize,
        signature: String,
    },
    /// The working conversation history was still over
    /// [`LoopBudget::max_context_chars`] after every compaction the caller
    /// could apply. `chars` is the measured size at that point, `limit` the
    /// budget. Unlike the other trips this one is reached only after
    /// compaction has already been tried and failed to recover enough room.
    ContextBudget { chars: usize, limit: usize },
    /// The run had already executed [`LoopBudget::max_tool_calls`] tool
    /// calls when the model requested another; that call did not run.
    ToolCallBudget { calls: usize },
    /// The run had spent `tokens` provider-reported tokens, at or over
    /// [`LoopBudget::max_tokens`] (`limit`), and the model asked for more
    /// work; the requested tools did not run.
    TokenBudget { tokens: u64, limit: u64 },
    /// The run's estimated spend reached [`LoopBudget::max_cost_micro_usd`]
    /// (`limit`) and the model asked for more work; the requested tools did
    /// not run. Both amounts are micro-dollars.
    SpendBudget { micro_usd: u64, limit: u64 },
    /// A money cap is set but `model` has no known price, so the round could
    /// not be counted against it. Raised before the provider is called when
    /// the requested model is unpriced, so no uncounted spend happens.
    UnpricedModel { model: String },
}

/// Renders micro-dollars as dollars for trip and report messages, rounding
/// up to the cent above a cent and to four places below it, so a small
/// spend never displays as `$0.00`.
pub fn format_micro_usd(micro_usd: u64) -> String {
    if micro_usd >= 10_000 {
        let cents = micro_usd.div_ceil(10_000);
        format!("${}.{:02}", cents / 100, cents % 100)
    } else {
        let hundredths_of_cents = micro_usd.div_ceil(100);
        format!("$0.{hundredths_of_cents:04}")
    }
}

impl fmt::Display for LoopTrip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoopTrip::RoundCap { rounds } => {
                write!(f, "round cap of {rounds} reached without a final reply")
            }
            LoopTrip::WallClock { millis } => {
                write!(f, "wall-clock budget of {millis}ms elapsed")
            }
            LoopTrip::RepeatedCall { tool, streak } => write!(
                f,
                "tool '{tool}' was requested with identical input {streak} times in a row"
            ),
            LoopTrip::RepeatedRound { calls, streak } => write!(
                f,
                "the same batch of {calls} tool call(s) was requested in {streak} consecutive rounds"
            ),
            LoopTrip::SameError {
                tool,
                streak,
                signature,
            } => write!(
                f,
                "tool '{tool}' failed {streak} times in a row with the same error: {signature}"
            ),
            LoopTrip::ContextBudget { chars, limit } => write!(
                f,
                "conversation history is {chars} characters after compaction, over the {limit}-character context budget"
            ),
            LoopTrip::ToolCallBudget { calls } => write!(
                f,
                "tool-call budget of {calls} spent; the next requested call did not run"
            ),
            LoopTrip::TokenBudget { tokens, limit } => write!(
                f,
                "token budget of {limit} spent ({tokens} tokens used); the requested tools did not run"
            ),
            LoopTrip::SpendBudget { micro_usd, limit } => write!(
                f,
                "money budget of {} spent (about {} used); the requested tools did not run",
                format_micro_usd(*limit),
                format_micro_usd(*micro_usd)
            ),
            LoopTrip::UnpricedModel { model } => write!(
                f,
                "a money budget is set but model '{model}' has no known price, so its spend cannot be counted"
            ),
        }
    }
}

/// How a loop run ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LoopTermination {
    /// The loop produced its final result inside budget.
    Completed,
    /// A trip condition stopped the loop before a final result.
    Tripped { trip: LoopTrip },
    /// The loop ended because a model round itself failed (provider error),
    /// not because the contract tripped. `error` is the bounded first line
    /// of the failure, see [`error_signature`].
    Failed { error: String },
}

/// Typed evidence left behind by one loop run, whether it completed or
/// tripped. Counts are facts about the run; they carry no verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopReport {
    pub contract: String,
    pub termination: LoopTermination,
    /// Rounds that actually began.
    pub rounds_used: usize,
    /// Tool calls that executed to completion and were observed.
    pub tool_calls: usize,
    /// Tool calls whose result was an error.
    pub tool_errors: usize,
    /// Tool calls that were dispatched but never observed, because the run
    /// was cut off (wall clock) while they were in flight.
    #[serde(default)]
    pub tool_calls_interrupted: usize,
    /// Tool results whose content this run replaced with a compaction stub to
    /// stay under [`LoopBudget::max_context_chars`]. Zero for a run that
    /// never approached the budget, and for every contract that leaves the
    /// budget unset.
    ///
    /// Omitted from the serialized form when zero, which is what keeps this
    /// additive field out of every already-persisted governed
    /// `loop_report_digest`: the governed Builder contract sets no context
    /// budget, so its reports serialize byte-identically to the ones written
    /// before this field existed and `GOVERNED_BUILDER_LOOP_VERSION` does not
    /// have to move.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub compactions: usize,
    /// Observed calls per tool name. Shows whether a tool earns its place in
    /// the schema the model sees every round: a recall tool such as
    /// `blackboard_fetch` that is never called is pure context cost.
    ///
    /// Omitted when empty, for the same reason as `compactions`: the governed
    /// Builder report never observes individual calls, so its serialized form
    /// and every stored `loop_report_digest` stay byte-identical.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub calls_by_tool: std::collections::BTreeMap<String, usize>,
    /// Provider-reported tokens the run spent: input, cached input, and
    /// output across every round that returned. Omitted when zero, which
    /// keeps governed reports (the daemon sees no model usage) and every
    /// stored `loop_report_digest` byte-identical.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub tokens_used: u64,
    /// Estimated spend of the rounds whose model had a known price, in
    /// micro-dollars, rounded up per round. An estimate from list prices,
    /// not a bill. Omitted when zero, as `tokens_used`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cost_micro_usd: u64,
    /// Rounds whose model had no known price, so `cost_micro_usd` leaves
    /// them out. Non-zero only when no money cap was set (with one set, an
    /// unpriced round trips instead). Omitted when zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unpriced_rounds: usize,
    pub elapsed_ms: u64,
}

/// `skip_serializing_if` predicate for count fields that must stay out of the
/// wire form (and therefore out of any digest over it) when they are zero.
fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// [`is_zero`] for the `u64` token and spend totals.
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// One model round's usage, as the breaker needs to see it. The caller
/// turns its provider's usage report into this (ADR-0017 rule 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundUsage {
    /// Every token the provider reported for the round: input, cached input
    /// written and read, and output.
    pub tokens: u64,
    /// The round's estimated cost in micro-dollars, or `None` when its model
    /// has no known price.
    pub cost_micro_usd: Option<u64>,
}

/// Outcome of one executed tool call, as the breaker needs to see it.
#[derive(Debug, Clone, Copy)]
pub struct CallOutcome<'a> {
    pub is_error: bool,
    pub content: &'a str,
}

/// Per-run breaker state. Create one per loop run. For each model round:
/// [`LoopBreaker::begin_round`], then for each tool call the model requested
/// [`LoopBreaker::admit_call`] before executing it and
/// [`LoopBreaker::observe_call`] after, then [`LoopBreaker::end_round`].
/// Read [`LoopBreaker::report`] when the run ends.
#[derive(Debug)]
pub struct LoopBreaker {
    contract: LoopContract,
    started: Instant,
    rounds_used: usize,
    dispatched: usize,
    tool_calls: usize,
    tool_errors: usize,
    last_call_key: Option<String>,
    repeated_call_streak: usize,
    last_error_key: Option<(String, String)>,
    same_error_streak: usize,
    round_keys: Vec<String>,
    last_round_keys: Option<Vec<String>>,
    repeated_round_streak: usize,
    compactions: usize,
    calls_by_tool: std::collections::BTreeMap<String, usize>,
    tokens_used: u64,
    cost_micro_usd: u64,
    unpriced_rounds: usize,
}

impl LoopBreaker {
    pub fn new(contract: LoopContract) -> Self {
        Self {
            contract,
            started: Instant::now(),
            rounds_used: 0,
            dispatched: 0,
            tool_calls: 0,
            tool_errors: 0,
            last_call_key: None,
            repeated_call_streak: 0,
            last_error_key: None,
            same_error_streak: 0,
            round_keys: Vec::new(),
            last_round_keys: None,
            repeated_round_streak: 0,
            compactions: 0,
            calls_by_tool: std::collections::BTreeMap::new(),
            tokens_used: 0,
            cost_micro_usd: 0,
            unpriced_rounds: 0,
        }
    }

    pub fn contract(&self) -> &LoopContract {
        &self.contract
    }

    pub fn rounds_used(&self) -> usize {
        self.rounds_used
    }

    /// Tool results compacted so far in this run.
    pub fn compactions(&self) -> usize {
        self.compactions
    }

    /// Records that the caller replaced one tool result's content with a
    /// compaction stub to stay under the context budget. The caller owns the
    /// message types and therefore the compaction itself (ADR-0017 rule 6);
    /// the breaker only counts it so the report is complete.
    pub fn observe_compaction(&mut self) {
        self.compactions += 1;
    }

    /// Tokens the run has spent so far.
    pub fn tokens_used(&self) -> u64 {
        self.tokens_used
    }

    /// Estimated micro-dollars the run has spent so far.
    pub fn cost_micro_usd(&self) -> u64 {
        self.cost_micro_usd
    }

    /// Trips when a money cap is set and the model about to be called has no
    /// known price. Call it before each provider request, so a round that
    /// could not be counted against the cap never starts.
    pub fn admit_model(&self, model: &str, priced: bool) -> Result<(), LoopTrip> {
        if self.contract.budget.max_cost_micro_usd.is_some() && !priced {
            return Err(LoopTrip::UnpricedModel {
                model: model.to_string(),
            });
        }
        Ok(())
    }

    /// Records one model round's usage and returns a trip when the run's
    /// token or money budget is now spent (at or over its limit), or when a
    /// money cap is set and the round could not be priced.
    ///
    /// The round has already happened, so the trip is advice about what
    /// comes next: a caller whose round asked for tools must stop before
    /// running them, while a caller holding the final answer may keep it.
    /// Either way the totals land in the report.
    pub fn observe_usage(&mut self, model: &str, usage: RoundUsage) -> Option<LoopTrip> {
        self.tokens_used = self.tokens_used.saturating_add(usage.tokens);
        match usage.cost_micro_usd {
            Some(cost) => self.cost_micro_usd = self.cost_micro_usd.saturating_add(cost),
            None => self.unpriced_rounds += 1,
        }
        let budget = &self.contract.budget;
        if let Some(limit) = budget.max_tokens {
            if self.tokens_used >= limit {
                return Some(LoopTrip::TokenBudget {
                    tokens: self.tokens_used,
                    limit,
                });
            }
        }
        if let Some(limit) = budget.max_cost_micro_usd {
            if usage.cost_micro_usd.is_none() {
                return Some(LoopTrip::UnpricedModel {
                    model: model.to_string(),
                });
            }
            if self.cost_micro_usd >= limit {
                return Some(LoopTrip::SpendBudget {
                    micro_usd: self.cost_micro_usd,
                    limit,
                });
            }
        }
        None
    }

    /// Admits the next model round, returning its zero-based index, or trips
    /// when the round cap is already spent.
    pub fn begin_round(&mut self) -> Result<usize, LoopTrip> {
        let max_rounds = self.contract.budget.max_rounds;
        if self.rounds_used >= max_rounds {
            return Err(LoopTrip::RoundCap { rounds: max_rounds });
        }
        let index = self.rounds_used;
        self.rounds_used += 1;
        self.round_keys.clear();
        Ok(index)
    }

    /// Admits one tool call about to execute, or trips when the run's
    /// tool-call budget is already spent (the call must then not run). A
    /// call that is admitted but never observed (the run was cut off while
    /// it ran) is reported as interrupted rather than silently missing.
    pub fn admit_call(&mut self) -> Result<(), LoopTrip> {
        if let Some(limit) = self.contract.budget.max_tool_calls {
            if self.dispatched >= limit {
                return Err(LoopTrip::ToolCallBudget { calls: limit });
            }
        }
        self.dispatched += 1;
        Ok(())
    }

    /// Closes the current round and trips when the model has requested the
    /// same set of tool calls in `max_repeated_call_streak` consecutive
    /// rounds. Rounds without tool calls reset the streak.
    pub fn end_round(&mut self) -> Option<LoopTrip> {
        if self.round_keys.is_empty() {
            self.last_round_keys = None;
            self.repeated_round_streak = 0;
            return None;
        }
        let mut keys = std::mem::take(&mut self.round_keys);
        keys.sort();
        if self.last_round_keys.as_ref() == Some(&keys) {
            self.repeated_round_streak += 1;
        } else {
            self.repeated_round_streak = 1;
        }
        let calls = keys.len();
        self.last_round_keys = Some(keys);
        match self.contract.budget.max_repeated_call_streak {
            Some(limit) if self.repeated_round_streak >= limit => Some(LoopTrip::RepeatedRound {
                calls,
                streak: self.repeated_round_streak,
            }),
            _ => None,
        }
    }

    /// Records one executed tool call and returns a trip if it pushed a
    /// streak past its limit. A different call resets the repeated-call
    /// streak; a non-error result or a different error resets the same-error
    /// streak.
    pub fn observe_call(
        &mut self,
        tool: &str,
        input: &serde_json::Value,
        outcome: CallOutcome<'_>,
    ) -> Option<LoopTrip> {
        self.tool_calls += 1;
        *self.calls_by_tool.entry(tool.to_string()).or_default() += 1;

        let call_key = format!("{tool}\u{1f}{}", canonical_json(input));
        self.round_keys.push(call_key.clone());
        if self.last_call_key.as_deref() == Some(call_key.as_str()) {
            self.repeated_call_streak += 1;
        } else {
            self.last_call_key = Some(call_key);
            self.repeated_call_streak = 1;
        }

        if outcome.is_error {
            self.tool_errors += 1;
            let key = (tool.to_string(), error_signature(outcome.content));
            if self.last_error_key.as_ref() == Some(&key) {
                self.same_error_streak += 1;
            } else {
                self.last_error_key = Some(key);
                self.same_error_streak = 1;
            }
        } else {
            self.last_error_key = None;
            self.same_error_streak = 0;
        }

        if let Some(limit) = self.contract.budget.max_repeated_call_streak {
            if self.repeated_call_streak >= limit {
                return Some(LoopTrip::RepeatedCall {
                    tool: tool.to_string(),
                    streak: self.repeated_call_streak,
                });
            }
        }
        if let Some(limit) = self.contract.budget.max_same_error_streak {
            if self.same_error_streak >= limit {
                if let Some((_, signature)) = &self.last_error_key {
                    return Some(LoopTrip::SameError {
                        tool: tool.to_string(),
                        streak: self.same_error_streak,
                        signature: signature.clone(),
                    });
                }
            }
        }
        None
    }

    /// The termination report for this run so far.
    pub fn report(&self, termination: LoopTermination) -> LoopReport {
        LoopReport {
            contract: self.contract.name.clone(),
            termination,
            rounds_used: self.rounds_used,
            tool_calls: self.tool_calls,
            tool_errors: self.tool_errors,
            tool_calls_interrupted: self.dispatched.saturating_sub(self.tool_calls),
            compactions: self.compactions,
            calls_by_tool: self.calls_by_tool.clone(),
            tokens_used: self.tokens_used,
            cost_micro_usd: self.cost_micro_usd,
            unpriced_rounds: self.unpriced_rounds,
            elapsed_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }
}

/// The first line of an error that carries any letter or digit, trimmed and
/// bounded, so two failures that differ only in trailing detail still count
/// as the same failure while a structural opener such as `{` (the first line
/// of a pretty-printed JSON failure payload) never becomes a signature that
/// matches every failure. Content with no letters or digits at all falls
/// back to its trimmed, bounded whole.
pub fn error_signature(content: &str) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|line| line.chars().any(char::is_alphanumeric))
        .unwrap_or_else(|| content.trim());
    line.chars().take(ERROR_SIGNATURE_MAX_CHARS).collect()
}

/// Serializes `value` with object keys sorted at every level, so two inputs
/// that differ only in key order compare equal.
pub fn canonical_json(value: &serde_json::Value) -> String {
    fn write(value: &serde_json::Value, out: &mut String) {
        match value {
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (i, key) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::Value::String((*key).clone()).to_string());
                    out.push(':');
                    write(&map[*key], out);
                }
                out.push('}');
            }
            serde_json::Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn contract(
        max_rounds: usize,
        repeated: Option<usize>,
        same_error: Option<usize>,
    ) -> LoopContract {
        LoopContract {
            name: "test_loop".to_string(),
            budget: LoopBudget {
                max_rounds,
                wall_clock: Duration::from_secs(5),
                max_repeated_call_streak: repeated,
                max_same_error_streak: same_error,
                max_context_chars: None,
                max_tool_calls: None,
                max_tokens: None,
                max_cost_micro_usd: None,
            },
        }
    }

    const OK: CallOutcome<'static> = CallOutcome {
        is_error: false,
        content: "fine",
    };

    fn err(content: &str) -> CallOutcome<'_> {
        CallOutcome {
            is_error: true,
            content,
        }
    }

    #[test]
    fn round_trip_loop_budget() {
        let original = LoopBudget::ion_default();
        let json = serde_json::to_string(&original).unwrap();
        let recovered: LoopBudget = serde_json::from_str(&json).unwrap();
        assert_eq!(original, recovered);
    }

    #[test]
    fn round_trip_loop_budget_without_streaks() {
        let original = LoopBudget {
            max_rounds: 1,
            wall_clock: Duration::from_millis(1),
            max_repeated_call_streak: None,
            max_same_error_streak: None,
            max_context_chars: None,
            max_tool_calls: None,
            max_tokens: None,
            max_cost_micro_usd: None,
        };
        let json = serde_json::to_string(&original).unwrap();
        assert!(
            !json.contains("streak"),
            "None streaks must be omitted: {json}"
        );
        let recovered: LoopBudget = serde_json::from_str(&json).unwrap();
        assert_eq!(original, recovered);
    }

    #[test]
    fn round_trip_loop_contract() {
        let original = LoopContract::ion_tool_loop();
        let json = serde_json::to_string(&original).unwrap();
        let recovered: LoopContract = serde_json::from_str(&json).unwrap();
        assert_eq!(original, recovered);
    }

    #[test]
    fn round_trip_loop_trip_every_variant() {
        let variants = [
            LoopTrip::RoundCap { rounds: 3 },
            LoopTrip::WallClock { millis: 9_500 },
            LoopTrip::RepeatedCall {
                tool: "bash_exec".into(),
                streak: 3,
            },
            LoopTrip::RepeatedRound {
                calls: 2,
                streak: 3,
            },
            LoopTrip::SameError {
                tool: "file_read".into(),
                streak: 2,
                signature: "no such file".into(),
            },
            LoopTrip::TokenBudget {
                tokens: 2_000_100,
                limit: 2_000_000,
            },
            LoopTrip::SpendBudget {
                micro_usd: 1_500_250,
                limit: 1_500_000,
            },
            LoopTrip::UnpricedModel {
                model: "local-llama".into(),
            },
        ];
        for original in variants {
            let json = serde_json::to_string(&original).unwrap();
            let recovered: LoopTrip = serde_json::from_str(&json).unwrap();
            assert_eq!(original, recovered);
        }
    }

    #[test]
    fn round_trip_loop_report() {
        let original = LoopReport {
            contract: "ion_tool_loop".into(),
            termination: LoopTermination::Tripped {
                trip: LoopTrip::RoundCap { rounds: 10 },
            },
            rounds_used: 10,
            tool_calls: 9,
            tool_errors: 2,
            tool_calls_interrupted: 1,
            compactions: 2,
            calls_by_tool: [
                ("file_read".to_string(), 7),
                ("blackboard_fetch".to_string(), 2),
            ]
            .into_iter()
            .collect(),
            elapsed_ms: 1234,
            tokens_used: 0,
            cost_micro_usd: 0,
            unpriced_rounds: 0,
        };
        let json = serde_json::to_string(&original).unwrap();
        let recovered: LoopReport = serde_json::from_str(&json).unwrap();
        assert_eq!(original, recovered);
        // Older reports without the interrupted count still deserialize.
        let legacy = json.replace(",\"tool_calls_interrupted\":1", "");
        assert_ne!(legacy, json);
        let recovered: LoopReport = serde_json::from_str(&legacy).unwrap();
        assert_eq!(recovered.tool_calls_interrupted, 0);

        let completed = LoopReport {
            termination: LoopTermination::Completed,
            ..original.clone()
        };
        let json = serde_json::to_string(&completed).unwrap();
        assert!(json.contains("\"outcome\":\"completed\""), "{json}");
        let recovered: LoopReport = serde_json::from_str(&json).unwrap();
        assert_eq!(completed, recovered);

        let failed = LoopReport {
            termination: LoopTermination::Failed {
                error: "API request failed: boom".into(),
            },
            ..original
        };
        let json = serde_json::to_string(&failed).unwrap();
        assert!(json.contains("\"outcome\":\"failed\""), "{json}");
        let recovered: LoopReport = serde_json::from_str(&json).unwrap();
        assert_eq!(failed, recovered);
    }

    #[test]
    fn test_ion_defaults_match_documented_constants() {
        let contract = LoopContract::ion_tool_loop();
        assert_eq!(contract.name, "ion_tool_loop");
        assert_eq!(contract.budget.max_rounds, 10);
        assert_eq!(contract.budget.wall_clock, Duration::from_secs(180));
        assert_eq!(contract.budget.max_repeated_call_streak, Some(3));
        assert_eq!(contract.budget.max_same_error_streak, Some(3));
        assert_eq!(contract.validate(), Ok(()));
    }

    #[test]
    fn test_validate_rejects_zero_rounds() {
        let err = contract(0, None, None).validate().unwrap_err();
        assert!(matches!(err, LoopContractError::ZeroRounds { .. }));
        assert!(format!("{err}").contains("test_loop"));
    }

    #[test]
    fn test_validate_rejects_zero_wall_clock() {
        let mut c = contract(1, None, None);
        c.budget.wall_clock = Duration::ZERO;
        let err = c.validate().unwrap_err();
        assert!(matches!(err, LoopContractError::ZeroWallClock { .. }));
        assert!(format!("{err}").contains("wall-clock"));
    }

    #[test]
    fn test_validate_rejects_zero_streak_limits() {
        let err = contract(1, Some(0), None).validate().unwrap_err();
        assert!(matches!(
            err,
            LoopContractError::ZeroStreak {
                limit: "max_repeated_call_streak",
                ..
            }
        ));
        let err = contract(1, None, Some(0)).validate().unwrap_err();
        assert!(matches!(
            err,
            LoopContractError::ZeroStreak {
                limit: "max_same_error_streak",
                ..
            }
        ));
        assert!(format!("{err}").contains("max_same_error_streak"));
    }

    #[test]
    fn test_begin_round_trips_when_cap_spent() {
        let mut breaker = LoopBreaker::new(contract(2, None, None));
        assert_eq!(breaker.begin_round(), Ok(0));
        assert_eq!(breaker.begin_round(), Ok(1));
        assert_eq!(breaker.begin_round(), Err(LoopTrip::RoundCap { rounds: 2 }));
        assert_eq!(breaker.rounds_used(), 2);
    }

    #[test]
    fn test_repeated_identical_call_trips_at_limit() {
        let mut breaker = LoopBreaker::new(contract(10, Some(3), None));
        let input = json!({"command": "ls"});
        assert_eq!(breaker.observe_call("bash_exec", &input, OK), None);
        assert_eq!(breaker.observe_call("bash_exec", &input, OK), None);
        assert_eq!(
            breaker.observe_call("bash_exec", &input, OK),
            Some(LoopTrip::RepeatedCall {
                tool: "bash_exec".into(),
                streak: 3,
            })
        );
    }

    #[test]
    fn test_different_call_resets_repeated_streak() {
        let mut breaker = LoopBreaker::new(contract(10, Some(3), None));
        let a = json!({"command": "ls"});
        let b = json!({"command": "pwd"});
        assert_eq!(breaker.observe_call("bash_exec", &a, OK), None);
        assert_eq!(breaker.observe_call("bash_exec", &a, OK), None);
        assert_eq!(breaker.observe_call("bash_exec", &b, OK), None);
        assert_eq!(breaker.observe_call("bash_exec", &a, OK), None);
        assert_eq!(breaker.observe_call("bash_exec", &a, OK), None);
        assert!(matches!(
            breaker.observe_call("bash_exec", &a, OK),
            Some(LoopTrip::RepeatedCall { streak: 3, .. })
        ));
    }

    #[test]
    fn test_same_tool_name_different_tool_is_not_repeated() {
        let mut breaker = LoopBreaker::new(contract(10, Some(2), None));
        let input = json!({"path": "x"});
        assert_eq!(breaker.observe_call("file_read", &input, OK), None);
        assert_eq!(breaker.observe_call("file_write", &input, OK), None);
    }

    #[test]
    fn test_repeated_call_ignores_key_order() {
        let mut breaker = LoopBreaker::new(contract(10, Some(2), None));
        let a = json!({"a": 1, "b": {"c": [1, 2], "d": "x"}});
        let b = json!({"b": {"d": "x", "c": [1, 2]}, "a": 1});
        assert_eq!(breaker.observe_call("t", &a, OK), None);
        assert!(matches!(
            breaker.observe_call("t", &b, OK),
            Some(LoopTrip::RepeatedCall { streak: 2, .. })
        ));
    }

    #[test]
    fn test_same_error_streak_trips_at_limit() {
        let mut breaker = LoopBreaker::new(contract(10, None, Some(3)));
        let mut inputs = (0..).map(|i| json!({"n": i}));
        assert_eq!(
            breaker.observe_call("bash_exec", &inputs.next().unwrap(), err("boom: 1")),
            None
        );
        assert_eq!(
            breaker.observe_call("bash_exec", &inputs.next().unwrap(), err("boom: 1\ndetail")),
            None
        );
        assert_eq!(
            breaker.observe_call("bash_exec", &inputs.next().unwrap(), err("  boom: 1  ")),
            Some(LoopTrip::SameError {
                tool: "bash_exec".into(),
                streak: 3,
                signature: "boom: 1".into(),
            })
        );
    }

    #[test]
    fn test_success_or_different_error_resets_same_error_streak() {
        let mut breaker = LoopBreaker::new(contract(10, None, Some(2)));
        let mut inputs = (0..).map(|i| json!({"n": i}));
        assert_eq!(
            breaker.observe_call("t", &inputs.next().unwrap(), err("boom")),
            None
        );
        assert_eq!(breaker.observe_call("t", &inputs.next().unwrap(), OK), None);
        assert_eq!(
            breaker.observe_call("t", &inputs.next().unwrap(), err("boom")),
            None
        );
        assert_eq!(
            breaker.observe_call("t", &inputs.next().unwrap(), err("other")),
            None
        );
        assert!(matches!(
            breaker.observe_call("t", &inputs.next().unwrap(), err("other")),
            Some(LoopTrip::SameError { streak: 2, .. })
        ));
    }

    #[test]
    fn test_same_error_from_different_tool_does_not_count() {
        let mut breaker = LoopBreaker::new(contract(10, None, Some(2)));
        assert_eq!(breaker.observe_call("a", &json!(1), err("boom")), None);
        assert_eq!(breaker.observe_call("b", &json!(2), err("boom")), None);
    }

    #[test]
    fn test_disabled_streak_detectors_never_trip() {
        let mut breaker = LoopBreaker::new(contract(100, None, None));
        let input = json!({"same": true});
        for _ in 0..50 {
            assert_eq!(breaker.observe_call("t", &input, err("boom")), None);
        }
        let report = breaker.report(LoopTermination::Completed);
        assert_eq!(report.tool_calls, 50);
        assert_eq!(report.tool_errors, 50);
    }

    #[test]
    fn test_report_counts_rounds_calls_and_errors() {
        let mut breaker = LoopBreaker::new(contract(5, None, None));
        breaker.begin_round().unwrap();
        breaker.observe_call("t", &json!(1), OK);
        breaker.observe_call("u", &json!(2), err("x"));
        breaker.begin_round().unwrap();
        let report = breaker.report(LoopTermination::Tripped {
            trip: LoopTrip::WallClock { millis: 5_000 },
        });
        assert_eq!(report.contract, "test_loop");
        assert_eq!(report.rounds_used, 2);
        assert_eq!(report.tool_calls, 2);
        assert_eq!(report.tool_errors, 1);
        assert_eq!(report.tool_calls_interrupted, 0);
        assert!(matches!(
            report.termination,
            LoopTermination::Tripped {
                trip: LoopTrip::WallClock { millis: 5_000 }
            }
        ));
    }

    #[test]
    fn test_dispatched_but_unobserved_calls_are_reported_as_interrupted() {
        let mut breaker = LoopBreaker::new(contract(5, None, None));
        breaker.begin_round().unwrap();
        breaker.admit_call().unwrap();
        breaker.observe_call("t", &json!(1), OK);
        breaker.admit_call().unwrap();
        // The second call never comes back: the run was cut off mid-flight.
        let report = breaker.report(LoopTermination::Tripped {
            trip: LoopTrip::WallClock { millis: 100 },
        });
        assert_eq!(report.tool_calls, 1);
        assert_eq!(report.tool_calls_interrupted, 1);
    }

    #[test]
    fn test_end_round_trips_when_the_same_batch_repeats() {
        let mut breaker = LoopBreaker::new(contract(10, Some(3), None));
        let a = json!({"path": "a"});
        let b = json!({"path": "b"});
        for round in 1..=3 {
            breaker.begin_round().unwrap();
            // Order within the batch must not matter.
            let (first, second) = if round % 2 == 0 { (&b, &a) } else { (&a, &b) };
            assert_eq!(breaker.observe_call("file_read", first, OK), None);
            assert_eq!(breaker.observe_call("file_read", second, OK), None);
            let trip = breaker.end_round();
            if round < 3 {
                assert_eq!(trip, None, "round {round}");
            } else {
                assert_eq!(
                    trip,
                    Some(LoopTrip::RepeatedRound {
                        calls: 2,
                        streak: 3
                    })
                );
            }
        }
    }

    #[test]
    fn test_end_round_resets_on_a_different_batch_or_an_empty_round() {
        let mut breaker = LoopBreaker::new(contract(10, Some(2), None));
        let a = json!({"path": "a"});
        let b = json!({"path": "b"});
        breaker.begin_round().unwrap();
        breaker.observe_call("t", &a, OK);
        breaker.observe_call("t", &b, OK);
        assert_eq!(breaker.end_round(), None);
        // Different batch resets.
        breaker.begin_round().unwrap();
        breaker.observe_call("t", &a, OK);
        assert_eq!(breaker.end_round(), None);
        breaker.begin_round().unwrap();
        breaker.observe_call("t", &a, OK);
        breaker.observe_call("t", &b, OK);
        assert_eq!(breaker.end_round(), None);
        // A round with no tool calls resets too.
        breaker.begin_round().unwrap();
        assert_eq!(breaker.end_round(), None);
        breaker.begin_round().unwrap();
        breaker.observe_call("t", &a, OK);
        breaker.observe_call("t", &b, OK);
        assert_eq!(breaker.end_round(), None);
        breaker.begin_round().unwrap();
        breaker.observe_call("t", &a, OK);
        breaker.observe_call("t", &b, OK);
        assert!(matches!(
            breaker.end_round(),
            Some(LoopTrip::RepeatedRound {
                calls: 2,
                streak: 2
            })
        ));
    }

    #[test]
    fn test_end_round_never_trips_when_the_detector_is_disabled() {
        let mut breaker = LoopBreaker::new(contract(50, None, None));
        for _ in 0..20 {
            breaker.begin_round().unwrap();
            breaker.observe_call("t", &json!(1), OK);
            breaker.observe_call("t", &json!(2), OK);
            assert_eq!(breaker.end_round(), None);
        }
    }

    #[test]
    fn test_loop_trip_display_names_tool_and_streak() {
        let trip = LoopTrip::RepeatedCall {
            tool: "bash_exec".into(),
            streak: 3,
        };
        let msg = format!("{trip}");
        assert!(msg.contains("bash_exec"), "{msg}");
        assert!(msg.contains('3'), "{msg}");

        let trip = LoopTrip::SameError {
            tool: "file_read".into(),
            streak: 2,
            signature: "no such file".into(),
        };
        let msg = format!("{trip}");
        assert!(
            msg.contains("file_read") && msg.contains("no such file"),
            "{msg}"
        );

        assert!(format!("{}", LoopTrip::RoundCap { rounds: 10 }).contains("10"));
        assert!(format!("{}", LoopTrip::WallClock { millis: 180_000 }).contains("180000ms"));
        let msg = format!(
            "{}",
            LoopTrip::RepeatedRound {
                calls: 2,
                streak: 3
            }
        );
        assert!(msg.contains('2') && msg.contains('3'), "{msg}");
    }

    #[test]
    fn test_error_signature_skips_structural_lines_of_json_payloads() {
        // A bridged tool's failure payload is pretty-printed JSON whose
        // first line is just `{`; two different failures must not share a
        // signature, and the same failure must.
        let cargo =
            "{\n  \"command\": \"cargo build\",\n  \"exit_code\": 101,\n  \"success\": false\n}";
        let grep =
            "{\n  \"command\": \"grep -rn x src/\",\n  \"exit_code\": 1,\n  \"success\": false\n}";
        assert_eq!(error_signature(cargo), "\"command\": \"cargo build\",");
        assert_ne!(error_signature(cargo), error_signature(grep));
        assert_eq!(
            error_signature(cargo),
            error_signature(&cargo.replace("101", "102"))
        );
        // Content with no letters or digits at all falls back to itself.
        assert_eq!(error_signature("{}\n  \n"), "{}");
    }

    #[test]
    fn test_same_error_streak_ignores_json_structural_first_lines() {
        let mut breaker = LoopBreaker::new(contract(10, None, Some(3)));
        let mut inputs = (0..).map(|i| json!({"n": i}));
        let failures = [
            "{\n  \"command\": \"a\",\n  \"success\": false\n}",
            "{\n  \"command\": \"b\",\n  \"success\": false\n}",
            "{\n  \"command\": \"c\",\n  \"success\": false\n}",
        ];
        for failure in failures {
            assert_eq!(
                breaker.observe_call("bash_exec", &inputs.next().unwrap(), err(failure)),
                None
            );
        }
    }

    #[test]
    fn test_error_signature_uses_trimmed_first_line_bounded() {
        assert_eq!(error_signature("  first \nsecond"), "first");
        assert_eq!(error_signature(""), "");
        let long = "x".repeat(500);
        assert_eq!(
            error_signature(&long).chars().count(),
            ERROR_SIGNATURE_MAX_CHARS
        );
    }

    #[test]
    fn test_canonical_json_sorts_nested_keys_and_preserves_arrays() {
        let value = json!({"z": [3, {"b": 1, "a": 2}], "a": null, "m": "s"});
        assert_eq!(
            canonical_json(&value),
            r#"{"a":null,"m":"s","z":[3,{"a":2,"b":1}]}"#
        );
        assert_eq!(canonical_json(&json!([2, 1])), "[2,1]");
        assert_eq!(canonical_json(&json!("q\"uote")), r#""q\"uote""#);
    }

    #[test]
    fn test_canonical_json_is_order_independent_for_permutations() {
        let keys = ["delta", "alpha", "charlie", "bravo", "echo"];
        let build = |order: &[&str]| {
            let mut map = serde_json::Map::new();
            for (i, key) in order.iter().enumerate() {
                map.insert((*key).to_string(), json!({"i": i, "k": key}));
            }
            serde_json::Value::Object(map)
        };
        let forward = build(&keys);
        let mut reversed = keys;
        reversed.reverse();
        let backward = build(&reversed);
        assert_ne!(
            forward, backward,
            "fixture must differ in value, not just order"
        );
        let mut sorted = keys;
        sorted.sort();
        let ordered = build(&sorted);
        assert_ne!(ordered, forward);
        // Same keys, same per-key value: identical canonical form regardless
        // of insertion order.
        let same_a = {
            let mut map = serde_json::Map::new();
            for key in keys {
                map.insert(key.to_string(), json!(key.len()));
            }
            serde_json::Value::Object(map)
        };
        let same_b = {
            let mut map = serde_json::Map::new();
            for key in reversed {
                map.insert(key.to_string(), json!(key.len()));
            }
            serde_json::Value::Object(map)
        };
        assert_eq!(canonical_json(&same_a), canonical_json(&same_b));
    }

    fn observation(rounds: usize, elapsed: Duration) -> LoopObservation<'static> {
        LoopObservation {
            rounds_used: rounds,
            elapsed,
            same_error: None,
        }
    }

    #[test]
    fn test_governed_builder_contract_validates() {
        let contract = LoopContract::governed_builder();
        assert_eq!(contract.name, "governed_builder");
        assert_eq!(
            contract.budget.max_rounds,
            GOVERNED_BUILDER_MAX_CLAIM_CYCLES
        );
        assert_eq!(contract.budget.wall_clock, GOVERNED_BUILDER_WALL_CLOCK);
        assert_eq!(contract.budget.max_repeated_call_streak, None);
        assert_eq!(
            contract.budget.max_same_error_streak,
            Some(GOVERNED_BUILDER_SAME_FAILURE_STREAK)
        );
        contract.validate().unwrap();
    }

    #[test]
    fn test_governed_builder_budget_round_trips_through_serde() {
        let budget = LoopBudget::governed_builder();
        let recovered: LoopBudget =
            serde_json::from_str(&serde_json::to_string(&budget).unwrap()).unwrap();
        assert_eq!(recovered, budget);
    }

    #[test]
    fn test_evaluate_observed_admits_a_round_inside_every_budget() {
        let budget = LoopBudget::governed_builder();
        assert_eq!(
            budget.evaluate_observed(&observation(0, Duration::ZERO)),
            None
        );
        assert_eq!(
            budget.evaluate_observed(&observation(
                GOVERNED_BUILDER_MAX_CLAIM_CYCLES - 1,
                GOVERNED_BUILDER_WALL_CLOCK - Duration::from_secs(1)
            )),
            None
        );
    }

    #[test]
    fn test_evaluate_observed_trips_the_round_cap() {
        let budget = LoopBudget::governed_builder();
        assert_eq!(
            budget.evaluate_observed(&observation(
                GOVERNED_BUILDER_MAX_CLAIM_CYCLES,
                Duration::ZERO
            )),
            Some(LoopTrip::RoundCap {
                rounds: GOVERNED_BUILDER_MAX_CLAIM_CYCLES
            })
        );
    }

    #[test]
    fn test_evaluate_observed_trips_the_wall_clock() {
        let budget = LoopBudget::governed_builder();
        assert_eq!(
            budget.evaluate_observed(&observation(0, GOVERNED_BUILDER_WALL_CLOCK)),
            Some(LoopTrip::WallClock {
                millis: u64::try_from(GOVERNED_BUILDER_WALL_CLOCK.as_millis()).unwrap()
            })
        );
    }

    #[test]
    fn test_evaluate_observed_trips_a_same_failure_streak() {
        let budget = LoopBudget::governed_builder();
        let observed = LoopObservation {
            rounds_used: 1,
            elapsed: Duration::from_secs(1),
            same_error: Some(SameErrorObservation {
                tool: "governed_verification",
                streak: GOVERNED_BUILDER_SAME_FAILURE_STREAK,
                signature: "cargo test\nsecond line",
            }),
        };
        assert_eq!(
            budget.evaluate_observed(&observed),
            Some(LoopTrip::SameError {
                tool: "governed_verification".to_string(),
                streak: GOVERNED_BUILDER_SAME_FAILURE_STREAK,
                signature: "cargo test".to_string(),
            })
        );
    }

    #[test]
    fn test_evaluate_observed_ignores_a_short_failure_streak() {
        let budget = LoopBudget::governed_builder();
        let observed = LoopObservation {
            rounds_used: 1,
            elapsed: Duration::from_secs(1),
            same_error: Some(SameErrorObservation {
                tool: "governed_verification",
                streak: GOVERNED_BUILDER_SAME_FAILURE_STREAK - 1,
                signature: "cargo test",
            }),
        };
        assert_eq!(budget.evaluate_observed(&observed), None);
    }

    #[test]
    fn test_evaluate_observed_ignores_streaks_when_the_detector_is_disabled() {
        let budget = LoopBudget {
            max_rounds: 5,
            wall_clock: Duration::from_secs(60),
            max_repeated_call_streak: None,
            max_same_error_streak: None,
            max_context_chars: None,
            max_tool_calls: None,
            max_tokens: None,
            max_cost_micro_usd: None,
        };
        let observed = LoopObservation {
            rounds_used: 1,
            elapsed: Duration::ZERO,
            same_error: Some(SameErrorObservation {
                tool: "governed_verification",
                streak: 99,
                signature: "cargo test",
            }),
        };
        assert_eq!(budget.evaluate_observed(&observed), None);
    }

    #[test]
    fn test_evaluate_observed_is_pure_and_repeatable() {
        let budget = LoopBudget::governed_builder();
        let observed = observation(GOVERNED_BUILDER_MAX_CLAIM_CYCLES, Duration::from_secs(3));
        let first = budget.evaluate_observed(&observed);
        let second = budget.evaluate_observed(&observed);
        assert_eq!(first, second);
    }

    // ---------------------------------------------------------------
    // Context budget (Stage 1b-A)
    // ---------------------------------------------------------------

    #[test]
    fn test_ion_default_budget_sets_the_documented_context_budget() {
        let budget = LoopBudget::ion_default();
        assert_eq!(
            budget.max_context_chars,
            Some(ION_DEFAULT_MAX_CONTEXT_CHARS),
            "the Ion contract must carry the documented default context budget"
        );
        assert_eq!(ION_DEFAULT_MAX_CONTEXT_CHARS, 200_000);
    }

    #[test]
    fn test_governed_builder_budget_leaves_the_context_budget_unset() {
        // The daemon holds claim records, not a conversation: there is
        // nothing for it to measure or compact.
        assert_eq!(LoopBudget::governed_builder().max_context_chars, None);
    }

    #[test]
    fn test_validate_rejects_a_zero_context_budget() {
        let mut contract = LoopContract::ion_tool_loop();
        contract.budget.max_context_chars = Some(0);
        assert_eq!(
            contract.validate(),
            Err(LoopContractError::ZeroContextBudget {
                name: "ion_tool_loop".to_string()
            })
        );
    }

    #[test]
    fn test_validate_accepts_a_one_character_context_budget() {
        // Non-zero is the whole requirement; an absurdly small budget is a
        // budget that trips immediately, not an invalid contract.
        let mut contract = LoopContract::ion_tool_loop();
        contract.budget.max_context_chars = Some(1);
        assert!(contract.validate().is_ok());
    }

    #[test]
    fn test_report_counts_calls_per_tool_and_omits_the_map_when_empty() {
        let mut breaker = LoopBreaker::new(contract(10, None, None));
        breaker.begin_round().unwrap();
        for (tool, n) in [("file_read", 1), ("file_read", 2), ("blackboard_fetch", 3)] {
            breaker.admit_call().unwrap();
            breaker.observe_call(tool, &json!(n), OK);
        }
        let report = breaker.report(LoopTermination::Completed);
        assert_eq!(report.calls_by_tool.get("file_read"), Some(&2));
        assert_eq!(report.calls_by_tool.get("blackboard_fetch"), Some(&1));
        assert_eq!(
            report.calls_by_tool.values().sum::<usize>(),
            report.tool_calls
        );

        // A report with no observed calls (the governed Builder's) keeps the
        // field out of its JSON, so stored digests over it do not change.
        let empty = LoopBreaker::new(contract(10, None, None)).report(LoopTermination::Completed);
        let json = serde_json::to_value(&empty).unwrap();
        assert!(json.get("calls_by_tool").is_none(), "{json}");
    }

    #[test]
    fn test_admit_call_trips_once_the_tool_call_budget_is_spent() {
        let mut contract = contract(10, None, None);
        contract.budget.max_tool_calls = Some(2);
        let mut breaker = LoopBreaker::new(contract);
        breaker.begin_round().unwrap();
        for n in 0..2 {
            breaker.admit_call().unwrap();
            assert_eq!(breaker.observe_call("t", &json!(n), OK), None);
        }
        assert_eq!(
            breaker.admit_call(),
            Err(LoopTrip::ToolCallBudget { calls: 2 })
        );
        // The refused call was never dispatched, so nothing reads as
        // interrupted.
        let report = breaker.report(LoopTermination::Tripped {
            trip: LoopTrip::ToolCallBudget { calls: 2 },
        });
        assert_eq!(report.tool_calls, 2);
        assert_eq!(report.tool_calls_interrupted, 0);
    }

    #[test]
    fn test_admit_call_is_unbounded_without_a_tool_call_budget() {
        let mut breaker = LoopBreaker::new(contract(1, None, None));
        breaker.begin_round().unwrap();
        for _ in 0..1_000 {
            breaker.admit_call().unwrap();
        }
    }

    #[test]
    fn test_ion_default_caps_tool_calls_and_governed_builder_does_not() {
        assert_eq!(
            LoopBudget::ion_default().max_tool_calls,
            Some(ION_DEFAULT_MAX_TOOL_CALLS)
        );
        assert_eq!(LoopBudget::governed_builder().max_tool_calls, None);
        // Absent from the governed budget's JSON, so stored loop-report
        // digests computed before the field existed still match.
        let json = serde_json::to_value(LoopBudget::governed_builder()).unwrap();
        assert!(json.get("max_tool_calls").is_none(), "{json}");
    }

    #[test]
    fn test_loop_budget_without_max_tool_calls_deserializes_as_uncapped() {
        let json = serde_json::json!({
            "max_rounds": 3,
            "wall_clock": {"secs": 1, "nanos": 0},
        });
        let budget: LoopBudget = serde_json::from_value(json).unwrap();
        assert_eq!(budget.max_tool_calls, None);
    }

    #[test]
    fn test_validate_rejects_a_zero_tool_call_budget() {
        let mut contract = LoopContract::ion_tool_loop();
        contract.budget.max_tool_calls = Some(0);
        assert_eq!(
            contract.validate(),
            Err(LoopContractError::ZeroToolCallBudget {
                name: "ion_tool_loop".to_string()
            })
        );
        let rendered = format!(
            "{}",
            LoopContractError::ZeroToolCallBudget {
                name: "ion_tool_loop".to_string()
            }
        );
        assert!(rendered.contains("tool-call budget"), "got: {rendered}");
    }

    #[test]
    fn test_tool_call_budget_trip_round_trips_and_displays() {
        let trip = LoopTrip::ToolCallBudget { calls: 50 };
        let json = serde_json::to_string(&trip).unwrap();
        let recovered: LoopTrip = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, trip);
        assert!(trip.to_string().contains("tool-call budget of 50"));
    }

    #[test]
    fn test_zero_context_budget_error_display_names_the_contract() {
        let err = LoopContractError::ZeroContextBudget {
            name: "ion_tool_loop".to_string(),
        };
        let rendered = format!("{err}");
        assert!(rendered.contains("ion_tool_loop"), "got: {rendered}");
        assert!(rendered.contains("context budget"), "got: {rendered}");
    }

    #[test]
    fn test_context_budget_trip_display_reports_both_numbers() {
        let trip = LoopTrip::ContextBudget {
            chars: 4_096,
            limit: 1_024,
        };
        let rendered = format!("{trip}");
        assert!(rendered.contains("4096"), "got: {rendered}");
        assert!(rendered.contains("1024"), "got: {rendered}");
        assert!(rendered.contains("compaction"), "got: {rendered}");
    }

    #[test]
    fn test_context_budget_trip_round_trips_through_serde() {
        let trip = LoopTrip::ContextBudget { chars: 9, limit: 4 };
        let json = serde_json::to_string(&trip).unwrap();
        assert!(json.contains("context_budget"), "got: {json}");
        let recovered: LoopTrip = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, trip);
    }

    #[test]
    fn test_budget_with_context_chars_round_trips_through_serde() {
        let original = LoopBudget::ion_default();
        let json = serde_json::to_string(&original).unwrap();
        assert!(json.contains("max_context_chars"), "got: {json}");
        let recovered: LoopBudget = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, original);
    }

    #[test]
    fn test_budget_json_without_a_context_budget_still_loads() {
        // Every budget persisted before this field existed must still load.
        let json = r#"{"max_rounds":4,"wall_clock":{"secs":30,"nanos":0}}"#;
        let recovered: LoopBudget = serde_json::from_str(json).unwrap();
        assert_eq!(recovered.max_rounds, 4);
        assert_eq!(recovered.max_context_chars, None);
    }

    #[test]
    fn test_report_with_compactions_round_trips_through_serde() {
        let breaker = LoopBreaker::new(LoopContract::ion_tool_loop());
        let mut report = breaker.report(LoopTermination::Completed);
        report.compactions = 3;
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("compactions"), "got: {json}");
        let recovered: LoopReport = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, report);
    }

    #[test]
    fn test_report_omits_compactions_when_zero_so_stored_digests_hold() {
        // Serialized reports feed the governed `loop_report_digest`; a run
        // that never compacted must serialize exactly as it did before this
        // field existed.
        let breaker = LoopBreaker::new(LoopContract::governed_builder());
        let report = breaker.report(LoopTermination::Completed);
        assert_eq!(report.compactions, 0);
        let json = serde_json::to_string(&report).unwrap();
        assert!(
            !json.contains("compactions"),
            "a zero compaction count must not reach the wire form: {json}"
        );
        let recovered: LoopReport = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, report);
    }

    #[test]
    fn test_observe_compaction_counts_into_the_report() {
        let mut breaker = LoopBreaker::new(LoopContract::ion_tool_loop());
        assert_eq!(breaker.compactions(), 0);
        breaker.observe_compaction();
        breaker.observe_compaction();
        assert_eq!(breaker.compactions(), 2);
        assert_eq!(
            breaker.report(LoopTermination::Completed).compactions,
            2,
            "the report must carry the compactions the run performed"
        );
    }

    fn budgeted(max_tokens: Option<u64>, max_cost_micro_usd: Option<u64>) -> LoopBreaker {
        let mut contract = LoopContract::ion_tool_loop();
        contract.budget.max_tokens = max_tokens;
        contract.budget.max_cost_micro_usd = max_cost_micro_usd;
        contract.validate().expect("budgeted contract validates");
        LoopBreaker::new(contract)
    }

    fn priced(tokens: u64, cost: u64) -> RoundUsage {
        RoundUsage {
            tokens,
            cost_micro_usd: Some(cost),
        }
    }

    fn unpriced(tokens: u64) -> RoundUsage {
        RoundUsage {
            tokens,
            cost_micro_usd: None,
        }
    }

    #[test]
    fn test_ion_default_caps_tokens_and_leaves_money_uncapped() {
        let ion = LoopBudget::ion_default();
        assert_eq!(ion.max_tokens, Some(ION_DEFAULT_MAX_TOKENS));
        assert_eq!(ion.max_cost_micro_usd, None);
        let governed = LoopBudget::governed_builder();
        assert_eq!(governed.max_tokens, None);
        assert_eq!(governed.max_cost_micro_usd, None);
    }

    #[test]
    fn test_validate_rejects_zero_token_and_money_budgets() {
        let mut contract = LoopContract::ion_tool_loop();
        contract.budget.max_tokens = Some(0);
        assert_eq!(
            contract.validate(),
            Err(LoopContractError::ZeroTokenBudget {
                name: "ion_tool_loop".into()
            })
        );
        let mut contract = LoopContract::ion_tool_loop();
        contract.budget.max_cost_micro_usd = Some(0);
        assert_eq!(
            contract.validate(),
            Err(LoopContractError::ZeroSpendBudget {
                name: "ion_tool_loop".into()
            })
        );
    }

    #[test]
    fn test_token_budget_trips_once_reached_and_not_before() {
        let mut breaker = budgeted(Some(1_000), None);
        assert_eq!(breaker.observe_usage("m", unpriced(999)), None);
        assert_eq!(breaker.tokens_used(), 999);
        assert_eq!(
            breaker.observe_usage("m", unpriced(1)),
            Some(LoopTrip::TokenBudget {
                tokens: 1_000,
                limit: 1_000
            })
        );
    }

    #[test]
    fn test_spend_budget_trips_once_reached_and_not_before() {
        let mut breaker = budgeted(None, Some(50_000));
        assert_eq!(breaker.observe_usage("m", priced(10, 49_999)), None);
        assert_eq!(
            breaker.observe_usage("m", priced(10, 1)),
            Some(LoopTrip::SpendBudget {
                micro_usd: 50_000,
                limit: 50_000
            })
        );
        assert_eq!(breaker.cost_micro_usd(), 50_000);
    }

    #[test]
    fn test_unpriced_round_trips_only_when_a_money_cap_is_set() {
        let mut uncapped = budgeted(None, None);
        assert_eq!(uncapped.observe_usage("local", unpriced(500)), None);
        let report = uncapped.report(LoopTermination::Completed);
        assert_eq!(report.unpriced_rounds, 1);
        assert_eq!(report.tokens_used, 500);
        assert_eq!(uncapped.admit_model("local", false), Ok(()));

        let mut capped = budgeted(None, Some(1_000_000));
        assert_eq!(
            capped.admit_model("local", false),
            Err(LoopTrip::UnpricedModel {
                model: "local".into()
            })
        );
        assert_eq!(capped.admit_model("claude-sonnet-4-6", true), Ok(()));
        assert_eq!(
            capped.observe_usage("local", unpriced(10)),
            Some(LoopTrip::UnpricedModel {
                model: "local".into()
            })
        );
    }

    #[test]
    fn test_token_trip_wins_over_spend_trip_in_the_same_round() {
        let mut breaker = budgeted(Some(100), Some(100));
        assert_eq!(
            breaker.observe_usage("m", priced(100, 100)),
            Some(LoopTrip::TokenBudget {
                tokens: 100,
                limit: 100
            })
        );
    }

    #[test]
    fn test_report_carries_usage_totals_and_omits_them_when_zero() {
        let mut breaker = budgeted(None, None);
        breaker.observe_usage("m", priced(1_200, 3_400));
        let report = breaker.report(LoopTermination::Completed);
        assert_eq!(report.tokens_used, 1_200);
        assert_eq!(report.cost_micro_usd, 3_400);
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"tokens_used\":1200"), "{json}");
        assert!(json.contains("\"cost_micro_usd\":3400"), "{json}");
        assert!(!json.contains("unpriced_rounds"), "{json}");
        let recovered: LoopReport = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, report);

        // A run that saw no usage (every governed run) serializes exactly as
        // before these fields existed, so stored digests still hold.
        let quiet =
            LoopBreaker::new(LoopContract::governed_builder()).report(LoopTermination::Completed);
        let json = serde_json::to_string(&quiet).unwrap();
        for field in ["tokens_used", "cost_micro_usd", "unpriced_rounds"] {
            assert!(!json.contains(field), "{field} leaked into {json}");
        }
    }

    #[test]
    fn test_budget_json_without_token_or_money_caps_still_loads() {
        let mut budget = LoopBudget::ion_default();
        budget.max_tokens = None;
        let json = serde_json::to_string(&budget).unwrap();
        assert!(!json.contains("max_tokens"), "{json}");
        assert!(!json.contains("max_cost_micro_usd"), "{json}");
        let recovered: LoopBudget = serde_json::from_str(&json).unwrap();
        assert_eq!(recovered, budget);
    }

    #[test]
    fn test_budget_trip_messages_name_amounts_in_dollars() {
        let spend = LoopTrip::SpendBudget {
            micro_usd: 1_500_250,
            limit: 1_500_000,
        }
        .to_string();
        assert!(spend.contains("$1.50"), "{spend}");
        assert!(spend.contains("$1.51"), "{spend}");
        let tokens = LoopTrip::TokenBudget {
            tokens: 2_000_100,
            limit: 2_000_000,
        }
        .to_string();
        assert!(tokens.contains("2000000"), "{tokens}");
        let unpriced = LoopTrip::UnpricedModel {
            model: "local-llama".into(),
        }
        .to_string();
        assert!(unpriced.contains("local-llama"), "{unpriced}");
    }

    #[test]
    fn test_format_micro_usd_rounds_up_and_never_shows_zero_for_spend() {
        assert_eq!(format_micro_usd(0), "$0.0000");
        assert_eq!(format_micro_usd(1), "$0.0001");
        assert_eq!(format_micro_usd(9_999), "$0.0100");
        assert_eq!(format_micro_usd(10_000), "$0.01");
        assert_eq!(format_micro_usd(10_001), "$0.02");
        assert_eq!(format_micro_usd(1_500_000), "$1.50");
        assert_eq!(format_micro_usd(123_456_789), "$123.46");
    }

    #[test]
    fn test_evaluate_observed_ignores_the_context_budget() {
        // `evaluate_observed` reads durable counts, never message content, so
        // a context budget it cannot measure must not change its verdict.
        let mut budget = LoopBudget::governed_builder();
        budget.max_context_chars = Some(1);
        let observed = observation(1, Duration::from_secs(1));
        assert_eq!(budget.evaluate_observed(&observed), None);
    }
}

/// Property-based / fuzz-style tests over [`error_signature`] -- see
/// `docs/superpowers/specs/2026-09-12-governed-parser-property-tests.md`.
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn error_signature_never_panics(content in ".{0,4096}") {
            let _ = error_signature(&content);
        }

        #[test]
        fn error_signature_is_bounded_by_the_max_char_constant(content in "(?s).{0,4096}") {
            prop_assert!(error_signature(&content).chars().count() <= ERROR_SIGNATURE_MAX_CHARS);
        }
    }

    fn no_alnum_strategy() -> impl Strategy<Value = String> {
        "[ \t!@#.,;:_=-]{0,10}"
    }

    /// Guarantees at least one alphanumeric character lands in the line, by
    /// construction (the middle segment is drawn from `[a-zA-Z0-9]{1,10}`).
    fn has_alnum_strategy() -> impl Strategy<Value = String> {
        ("[ \t!@#]{0,5}", "[a-zA-Z0-9]{1,10}", "[ \t!@#]{0,5}")
            .prop_map(|(a, b, c)| format!("{a}{b}{c}"))
    }

    #[derive(Clone, Debug)]
    enum LineSpec {
        NoAlnum(String),
        HasAlnum(String),
    }

    fn line_spec_strategy() -> impl Strategy<Value = LineSpec> {
        prop_oneof![
            no_alnum_strategy().prop_map(LineSpec::NoAlnum),
            has_alnum_strategy().prop_map(LineSpec::HasAlnum),
        ]
    }

    proptest! {
        /// Builds multi-line content from a mix of alnum-free and
        /// alnum-carrying lines and checks `error_signature` picks exactly
        /// the documented source: the first (trimmed) line containing an
        /// alphanumeric character when one exists, else the whole trimmed
        /// content -- capped at [`ERROR_SIGNATURE_MAX_CHARS`] either way.
        #[test]
        fn error_signature_selects_the_first_alnum_bearing_line_or_falls_back_to_the_whole_trim(
            specs in proptest::collection::vec(line_spec_strategy(), 0..8),
        ) {
            let lines: Vec<String> = specs
                .iter()
                .map(|spec| match spec {
                    LineSpec::NoAlnum(s) => s.clone(),
                    LineSpec::HasAlnum(s) => s.clone(),
                })
                .collect();
            let content = lines.join("\n");

            let expected_source: String = {
                let mut found = None;
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed.chars().any(char::is_alphanumeric) {
                        found = Some(trimmed.to_string());
                        break;
                    }
                }
                found.unwrap_or_else(|| content.trim().to_string())
            };
            let expected: String = expected_source.chars().take(ERROR_SIGNATURE_MAX_CHARS).collect();

            prop_assert_eq!(error_signature(&content), expected);
        }
    }
}
