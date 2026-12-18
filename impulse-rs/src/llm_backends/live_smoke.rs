//! An opt-in, spend-capped smoke test against a real model provider.
//!
//! The default test suite never reaches a provider. This module is the one
//! place that does, and only when an operator asks for it explicitly:
//!
//! ```text
//! IMPULSE_RUN_LIVE_PROVIDER_TEST=1 cargo test --lib live_smoke -- --ignored
//! ```
//!
//! The run is one user turn with no tools, under a loop contract that allows
//! one model round, [`LIVE_SMOKE_MAX_TOKENS`] tokens and
//! [`LIVE_SMOKE_MAX_COST_MICRO_USD`] of estimated spend. The request asks for
//! at most [`LIVE_SMOKE_MAX_OUTPUT_TOKENS`] output tokens. Before anything is
//! sent, the worst case for that request is priced against the model's list
//! price, and the run refuses if the model has no price or the worst case
//! exceeds the cap. So the cap bounds what is spent, not only what is
//! reported afterwards.
//!
//! Provider and model come from the environment the rest of the harness
//! reads (`IMPULSE_PROVIDER`, `IMPULSE_MODEL` and the provider's own key).
//! The live test adds any `budgets.prices` from `config.json`, so a
//! provider without a built-in price can be smoke-tested once the operator
//! gives it one; without a price it is refused before any call. A config
//! price never lowers a built-in list price here (see
//! [`live_smoke_prices`]).

use std::time::Duration;

use async_trait::async_trait;

use super::{Agent, LlmProvider, PriceTable, ToolExecutionResult, ToolExecutor, Usage};
use crate::loop_contract::{format_micro_usd, LoopContract, LoopTermination};

/// Environment variable that must equal `1` before the live test runs.
pub const LIVE_SMOKE_GATE_ENV: &str = "IMPULSE_RUN_LIVE_PROVIDER_TEST";

/// Output tokens the smoke request may ask the model for.
pub const LIVE_SMOKE_MAX_OUTPUT_TOKENS: u32 = 16;

/// Tokens (input and output) the whole smoke run may spend.
pub const LIVE_SMOKE_MAX_TOKENS: u64 = 2_000;

/// Estimated spend the whole smoke run may reach: one US cent.
pub const LIVE_SMOKE_MAX_COST_MICRO_USD: u64 = 10_000;

/// The one message the smoke run sends.
pub const LIVE_SMOKE_PROMPT: &str = "Reply with the single word: pong";

/// Input tokens allowed for provider framing around the prompt when the
/// worst case is priced. Tokenizers produce at most about one token per byte
/// of plain text, so the prompt's byte length plus this allowance bounds the
/// input side.
const INPUT_FRAMING_ALLOWANCE: u32 = 64;

/// Wall clock for the whole smoke run.
const LIVE_SMOKE_WALL_CLOCK: Duration = Duration::from_secs(60);

/// What a smoke run observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSmokeOutcome {
    pub provider: String,
    pub model: String,
    pub reply: String,
    pub tokens_used: u64,
    pub cost_micro_usd: u64,
}

/// True only when the operator set [`LIVE_SMOKE_GATE_ENV`] to exactly `1`.
pub fn live_smoke_gate_open() -> bool {
    gate_value_opens(std::env::var(LIVE_SMOKE_GATE_ENV).ok().as_deref())
}

/// The gate rule on its own: only the exact value `1` opens it.
fn gate_value_opens(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The contract a smoke run is bounded by: one round, no tools, and the
/// token and money caps above.
pub fn live_smoke_contract() -> LoopContract {
    let mut contract = LoopContract::ion_tool_loop();
    contract.name = "live_provider_smoke".to_string();
    contract.budget.max_rounds = 1;
    contract.budget.wall_clock = LIVE_SMOKE_WALL_CLOCK;
    contract.budget.max_tool_calls = Some(1);
    contract.budget.max_tokens = Some(LIVE_SMOKE_MAX_TOKENS);
    contract.budget.max_cost_micro_usd = Some(LIVE_SMOKE_MAX_COST_MICRO_USD);
    contract
}

/// The most the smoke request could cost on `model`, from its list price,
/// or `None` when the model has no price.
pub fn live_smoke_worst_case_micro_usd(prices: &PriceTable, model: &str) -> Option<u64> {
    prices.price_for(model).map(|price| worst_case_cost(&price))
}

/// The prices a smoke run is checked against: `configured`, except that a
/// model with a built-in list price is never priced below it. A low or zero
/// price in `config.json` could otherwise make the cap meaningless for a
/// model whose real cost is known.
pub fn live_smoke_prices(configured: PriceTable) -> PriceTable {
    let builtin = PriceTable::builtin();
    let mut prices = configured.clone();
    let names: Vec<String> = builtin
        .models()
        .chain(configured.models())
        .map(|(name, _)| name.to_string())
        .collect();
    for name in names {
        let Some(list) = builtin.price_for(&name) else {
            continue;
        };
        let lower = match configured.price_for(&name) {
            Some(set) => worst_case_cost(&set) < worst_case_cost(&list),
            None => true,
        };
        if lower {
            prices = prices.with_price(name, list);
        }
    }
    prices
}

fn worst_case_usage() -> Usage {
    Usage {
        input_tokens: LIVE_SMOKE_PROMPT.len() as u32 + INPUT_FRAMING_ALLOWANCE,
        output_tokens: LIVE_SMOKE_MAX_OUTPUT_TOKENS,
        ..Usage::default()
    }
}

fn worst_case_cost(price: &crate::llm_backends::ModelPrice) -> u64 {
    price.cost_micro_usd(&worst_case_usage())
}

/// Sends the smoke prompt through `provider` and checks the result.
///
/// Refuses before any call when the model has no price in `prices` or its
/// worst case exceeds the cap. After the call, fails unless the round
/// completed, the provider reported usage, and the estimate stayed inside
/// the cap.
pub async fn run_live_smoke(
    provider: Box<dyn LlmProvider>,
    model: Option<String>,
    prices: PriceTable,
) -> Result<LiveSmokeOutcome, String> {
    let provider_name = provider.name().to_string();
    let mut agent = Agent::new(
        "live-smoke".to_string(),
        "Live provider smoke".to_string(),
        provider,
        model,
        None,
    )
    .with_loop_contract(live_smoke_contract())
    .map_err(|err| format!("smoke contract rejected: {err}"))?
    .with_price_table(prices);
    agent.max_tokens = Some(LIVE_SMOKE_MAX_OUTPUT_TOKENS);
    agent.temperature = 0.0;
    // Price the model the first round will actually request, which the
    // step-model resolver may choose differently from the configured one.
    let model = agent.request_model(0);

    let worst = live_smoke_worst_case_micro_usd(agent.price_table(), &model).ok_or_else(|| {
        format!(
            "refused before any call: model '{model}' has no price, so the {} cap cannot be \
             enforced; add it under budgets.prices in config.json",
            format_micro_usd(LIVE_SMOKE_MAX_COST_MICRO_USD)
        )
    })?;
    if worst > LIVE_SMOKE_MAX_COST_MICRO_USD {
        return Err(format!(
            "refused before any call: one smoke request on '{model}' could cost up to {}, \
             over the {} cap",
            format_micro_usd(worst),
            format_micro_usd(LIVE_SMOKE_MAX_COST_MICRO_USD)
        ));
    }

    let result = agent
        .chat_with_tools(LIVE_SMOKE_PROMPT, &[], &NoTools)
        .await;
    let report = agent
        .last_loop_report()
        .cloned()
        .ok_or_else(|| "the run left no loop report".to_string())?;
    let reply = result.map_err(|err| format!("{provider_name} call failed: {err}"))?;

    if report.termination != LoopTermination::Completed {
        return Err(format!("run did not complete: {:?}", report.termination));
    }
    if report.rounds_used != 1 {
        return Err(format!("expected one round, saw {}", report.rounds_used));
    }
    if report.tokens_used == 0 {
        return Err(format!("{provider_name} reported no token usage"));
    }
    // At or over, as the loop's own budget counts a reached cap as spent.
    if report.tokens_used >= LIVE_SMOKE_MAX_TOKENS {
        return Err(format!(
            "{provider_name} reported {} tokens, reaching the {LIVE_SMOKE_MAX_TOKENS} token cap",
            report.tokens_used
        ));
    }
    if report.unpriced_rounds != 0 {
        return Err("the round was served by a model with no price".to_string());
    }
    if report.cost_micro_usd >= LIVE_SMOKE_MAX_COST_MICRO_USD {
        return Err(format!(
            "estimated spend {} reached the {} cap",
            format_micro_usd(report.cost_micro_usd),
            format_micro_usd(LIVE_SMOKE_MAX_COST_MICRO_USD)
        ));
    }
    if reply.trim().is_empty() {
        return Err(format!("{provider_name} returned an empty reply"));
    }

    Ok(LiveSmokeOutcome {
        provider: provider_name,
        model,
        reply,
        tokens_used: report.tokens_used,
        cost_micro_usd: report.cost_micro_usd,
    })
}

/// The smoke run offers no tools, so nothing should ever reach this.
struct NoTools;

#[async_trait]
impl ToolExecutor for NoTools {
    async fn execute(&self, name: &str, _input: serde_json::Value) -> ToolExecutionResult {
        ToolExecutionResult {
            content: format!("the smoke run offers no tools; '{name}' was not run"),
            is_error: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::error::AgentResult;
    use crate::llm_backends::{ChatRequest, ChatResponse, ModelPrice, StopReason};

    /// Records every request and answers with a fixed reply and usage.
    struct RecordingProvider {
        requests: Arc<Mutex<Vec<ChatRequest>>>,
        reply: &'static str,
        usage: Usage,
        /// The model the response names; the requested one when `None`.
        serving: Option<&'static str>,
    }

    impl RecordingProvider {
        fn new(reply: &'static str, usage: Usage) -> (Self, Arc<Mutex<Vec<ChatRequest>>>) {
            let requests = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    requests: Arc::clone(&requests),
                    reply,
                    usage,
                    serving: None,
                },
                requests,
            )
        }
    }

    #[async_trait]
    impl LlmProvider for RecordingProvider {
        fn name(&self) -> &str {
            "recording"
        }
        fn default_model(&self) -> &str {
            "smoke-model"
        }
        async fn chat(&self, request: ChatRequest) -> AgentResult<ChatResponse> {
            let model = self
                .serving
                .map_or_else(|| request.model.clone(), str::to_string);
            self.requests.lock().unwrap().push(request);
            Ok(ChatResponse {
                content: self.reply.to_string(),
                model,
                usage: self.usage.clone(),
                stop_reason: StopReason::EndTurn,
                tool_calls: Vec::new(),
            })
        }
        fn supported_models(&self) -> Vec<&str> {
            vec!["smoke-model"]
        }
    }

    fn usage(input: u32, output: u32) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        }
    }

    /// $1 in and $5 out per million tokens.
    fn priced() -> PriceTable {
        PriceTable::empty().with_price("smoke-model", ModelPrice::flat(1_000_000, 5_000_000))
    }

    #[test]
    fn test_gate_opens_only_for_exactly_one() {
        assert!(gate_value_opens(Some("1")));
        for closed in [
            None,
            Some(""),
            Some("0"),
            Some("true"),
            Some("yes"),
            Some(" 1"),
        ] {
            assert!(
                !gate_value_opens(closed),
                "{closed:?} must not open the gate"
            );
        }
    }

    #[test]
    fn test_smoke_contract_allows_one_round_under_both_caps() {
        let contract = live_smoke_contract();
        contract.validate().expect("valid contract");
        assert_eq!(contract.budget.max_rounds, 1);
        assert_eq!(contract.budget.max_tokens, Some(LIVE_SMOKE_MAX_TOKENS));
        assert_eq!(
            contract.budget.max_cost_micro_usd,
            Some(LIVE_SMOKE_MAX_COST_MICRO_USD)
        );
    }

    #[test]
    fn test_every_built_in_model_fits_the_cap_in_the_worst_case() {
        let prices = PriceTable::builtin();
        assert!(prices.models().count() > 10, "the whole table is checked");
        for (model, _) in prices.models() {
            let worst = live_smoke_worst_case_micro_usd(&prices, model).expect("priced");
            assert!(
                worst <= LIVE_SMOKE_MAX_COST_MICRO_USD,
                "{model} worst case {worst} is over the cap"
            );
        }
    }

    #[tokio::test]
    async fn test_smoke_sends_one_small_request_and_reports_spend() {
        let (provider, requests) = RecordingProvider::new("pong", usage(20, 2));

        let outcome = run_live_smoke(Box::new(provider), None, priced())
            .await
            .expect("smoke passes");

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "exactly one call");
        let request = &requests[0];
        assert_eq!(request.model, "smoke-model", "the priced model is sent");
        assert_eq!(request.max_tokens, Some(LIVE_SMOKE_MAX_OUTPUT_TOKENS));
        assert!(request.tools.is_empty(), "no tools are offered");
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].content, LIVE_SMOKE_PROMPT);
        assert_eq!(outcome.reply, "pong");
        assert_eq!(outcome.model, "smoke-model");
        assert_eq!(outcome.tokens_used, 22);
        // 20 in at $1/M plus 2 out at $5/M is $0.00003.
        assert_eq!(outcome.cost_micro_usd, 30);
    }

    #[tokio::test]
    async fn test_an_unpriced_model_is_refused_before_any_call() {
        let (provider, requests) = RecordingProvider::new("pong", usage(20, 2));

        let err = run_live_smoke(Box::new(provider), None, PriceTable::empty())
            .await
            .expect_err("refused");

        assert!(err.contains("has no price"), "{err}");
        assert!(err.contains("budgets.prices"), "{err}");
        assert!(requests.lock().unwrap().is_empty(), "provider never called");
    }

    #[tokio::test]
    async fn test_a_model_too_expensive_for_the_cap_is_refused_before_any_call() {
        // $1,000 per million output tokens: 16 tokens alone is $0.016.
        let prices =
            PriceTable::empty().with_price("smoke-model", ModelPrice::flat(0, 1_000_000_000));
        let (provider, requests) = RecordingProvider::new("pong", usage(20, 2));

        let err = run_live_smoke(Box::new(provider), None, prices)
            .await
            .expect_err("refused");

        assert!(err.contains("over the"), "{err}");
        assert!(requests.lock().unwrap().is_empty(), "provider never called");
    }

    #[tokio::test]
    async fn test_a_reply_that_reports_spend_over_the_cap_fails() {
        // A provider that ignores max_tokens and bills 3,000 output tokens.
        let (provider, _requests) = RecordingProvider::new("pong", usage(20, 3_000));

        let err = run_live_smoke(Box::new(provider), None, priced())
            .await
            .expect_err("fails");

        assert!(err.contains("token cap"), "{err}");
    }

    #[tokio::test]
    async fn test_a_reply_whose_spend_reaches_the_money_cap_fails() {
        // $50 per million input tokens: the worst case (96 in) is $0.0048,
        // inside the cap, but a reply billing 300 input tokens is $0.015.
        let prices = PriceTable::empty().with_price("smoke-model", ModelPrice::flat(50_000_000, 0));
        let (provider, _requests) = RecordingProvider::new("pong", usage(300, 2));

        let err = run_live_smoke(Box::new(provider), None, prices)
            .await
            .expect_err("fails");

        assert!(err.contains("estimated spend"), "{err}");
    }

    #[tokio::test]
    async fn test_a_round_served_by_an_unpriced_model_fails() {
        let (mut provider, requests) = RecordingProvider::new("pong", usage(20, 2));
        provider.serving = Some("someone-elses-model");

        let err = run_live_smoke(Box::new(provider), None, priced())
            .await
            .expect_err("fails");

        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(
            err.contains("someone-elses-model") || err.contains("no price"),
            "{err}"
        );
    }

    #[test]
    fn test_config_prices_cannot_lower_a_built_in_price() {
        let list = PriceTable::builtin()
            .price_for("claude-sonnet-4-6")
            .expect("built in");
        let higher = ModelPrice::flat(list.input * 2, list.output * 2);
        let local = ModelPrice::flat(0, 0);
        let configured = PriceTable::builtin()
            .with_price("claude-sonnet-4-6", ModelPrice::flat(0, 0))
            .with_price("claude-opus-5-5", higher)
            .with_price("qwen3:32b", local);

        let prices = live_smoke_prices(configured);

        assert_eq!(prices.price_for("claude-sonnet-4-6"), Some(list));
        assert_eq!(prices.price_for("claude-opus-5-5"), Some(higher));
        assert_eq!(prices.price_for("qwen3:32b"), Some(local));
    }

    #[tokio::test]
    async fn test_a_reply_without_usage_fails() {
        let (provider, _requests) = RecordingProvider::new("pong", usage(0, 0));

        let err = run_live_smoke(Box::new(provider), None, priced())
            .await
            .expect_err("fails");

        assert!(err.contains("no token usage"), "{err}");
    }

    /// The live check. Spends real money (well under one cent) on the
    /// provider named by `IMPULSE_PROVIDER`; never part of the default suite
    /// or CI. Run only with the operator's approval:
    /// `IMPULSE_RUN_LIVE_PROVIDER_TEST=1 cargo test --lib live_smoke -- --ignored`.
    #[tokio::test]
    #[ignore = "live provider call that spends money; set IMPULSE_RUN_LIVE_PROVIDER_TEST=1 and run only with approval"]
    async fn live_provider_smoke_round_trip_under_spend_cap() {
        assert!(
            live_smoke_gate_open(),
            "explicit approval requires {LIVE_SMOKE_GATE_ENV}=1"
        );
        let provider = crate::llm_backends::provider_from_env().expect("IMPULSE_PROVIDER");
        // Built-in list prices plus any budgets.prices from config.json.
        let impulse_dir = crate::ion_repl::history::impulse_home();
        let prices = live_smoke_prices(
            crate::ion_repl::budgets::load(&impulse_dir)
                .unwrap_or_else(|reason| panic!("config.json budgets section is invalid: {reason}"))
                .prices,
        );

        let outcome = run_live_smoke(
            crate::llm_backends::build_provider(provider),
            Some(provider.default_model()),
            prices,
        )
        .await
        .unwrap_or_else(|err| panic!("live smoke failed: {err}"));

        eprintln!(
            "live smoke passed: {} {} used {} tokens, estimated {}",
            outcome.provider,
            outcome.model,
            outcome.tokens_used,
            format_micro_usd(outcome.cost_micro_usd)
        );
    }
}
