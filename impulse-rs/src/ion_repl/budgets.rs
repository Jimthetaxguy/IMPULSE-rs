//! Ion's run budgets from `<impulse_dir>/config.json` (ADR-0017 addendum,
//! 2026-12-17).
//!
//! ```json
//! {
//!   "budgets": {
//!     "ion": { "max_tokens": 500000, "max_usd": 1.50 },
//!     "prices": {
//!       "qwen3:32b": { "input_usd_per_mtok": 0, "output_usd_per_mtok": 0 }
//!     }
//!   }
//! }
//! ```
//!
//! Every field is optional. Each budget bounds one chat exchange (one
//! `turn()`), like the round and wall-clock caps beside it.
//!
//! - `ion.max_tokens` replaces the default token cap
//!   ([`ION_DEFAULT_MAX_TOKENS`]); `null` removes it.
//! - `ion.max_usd` turns on a money cap, counted against the built-in
//!   Anthropic list prices plus `prices`. With it on, a model that has no
//!   price stops the exchange before its first call instead of running
//!   uncounted.
//! - `prices` adds or overrides a model's price in dollars per million
//!   tokens, for a local model, a gateway, or a cloud provider whose price
//!   differs from Anthropic's own.
//!
//! A file that is missing, unreadable, or not JSON leaves the defaults in
//! place, as it does for `model_endpoints`. A `budgets` section that is
//! present but wrong fails closed: Ion refuses chat turns and names the
//! problem, rather than running with a cap the user believes is set.
//!
//! [`ION_DEFAULT_MAX_TOKENS`]: crate::loop_contract::ION_DEFAULT_MAX_TOKENS

use std::path::Path;

use serde_json::{Map, Value};

use crate::llm_backends::pricing::{usd_to_micro, ModelPrice, PriceTable};
use crate::loop_contract::LoopContract;

/// The contract and prices Ion runs under.
#[derive(Debug, Clone, PartialEq)]
pub struct IonBudgetConfig {
    pub contract: LoopContract,
    pub prices: PriceTable,
}

impl Default for IonBudgetConfig {
    fn default() -> Self {
        Self {
            contract: LoopContract::ion_tool_loop(),
            prices: PriceTable::builtin(),
        }
    }
}

/// Reads Ion's budgets from `<impulse_dir>/config.json`. `Err` carries a
/// one-line reason for a `budgets` section that is present but invalid.
pub fn load(impulse_dir: &Path) -> Result<IonBudgetConfig, String> {
    let path = impulse_dir.join("config.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(IonBudgetConfig::default());
    };
    let value = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value) => value,
        // A file that is not JSON can't be trusted to hold no cap: if it
        // mentions budgets at all, refuse rather than run uncapped.
        Err(err) if raw.contains("\"budgets\"") => {
            return Err(format!(
                "cannot use budgets in {}: the file is not valid JSON ({err})",
                path.display()
            ));
        }
        Err(_) => return Ok(IonBudgetConfig::default()),
    };
    match value.get("budgets") {
        None => Ok(IonBudgetConfig::default()),
        Some(section) => parse(section.clone())
            .map_err(|err| format!("cannot use budgets in {}: {err}", path.display())),
    }
}

/// Builds the budget config from a `budgets` section's JSON. Every error
/// names the key it is about.
pub fn parse(section: Value) -> Result<IonBudgetConfig, String> {
    let section = object(&section, "budgets")?;
    let mut config = IonBudgetConfig::default();
    for (key, value) in section {
        match key.as_str() {
            "ion" => apply_ion(&mut config.contract, value)?,
            "prices" => {
                for (model, entry) in object(value, "budgets.prices")? {
                    let price = parse_price(model, entry)?;
                    config.prices = config.prices.with_price(model.clone(), price);
                }
            }
            other => return Err(format!("unknown key budgets.{other}")),
        }
    }
    config.contract.validate().map_err(|err| err.to_string())?;
    Ok(config)
}

fn object<'a>(value: &'a Value, name: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{name} must be an object"))
}

fn dollars(value: &Value, name: &str) -> Result<u64, String> {
    let usd = value
        .as_f64()
        .ok_or_else(|| format!("{name} must be a number of dollars"))?;
    usd_to_micro(usd).map_err(|err| format!("{name}: {err}"))
}

fn apply_ion(contract: &mut LoopContract, value: &Value) -> Result<(), String> {
    for (key, value) in object(value, "budgets.ion")? {
        match key.as_str() {
            // `null` removes the cap; a missing key keeps the default.
            "max_tokens" if value.is_null() => contract.budget.max_tokens = None,
            "max_tokens" => {
                let tokens = value.as_u64().ok_or_else(|| {
                    "budgets.ion.max_tokens must be a whole number of tokens, or null".to_string()
                })?;
                contract.budget.max_tokens = Some(tokens);
            }
            "max_usd" => {
                contract.budget.max_cost_micro_usd = Some(dollars(value, "budgets.ion.max_usd")?);
            }
            other => return Err(format!("unknown key budgets.ion.{other}")),
        }
    }
    Ok(())
}

fn parse_price(model: &str, value: &Value) -> Result<ModelPrice, String> {
    if model.trim().is_empty() {
        return Err("budgets.prices names an empty model".to_string());
    }
    let name = format!("budgets.prices.{model}");
    let entry = object(value, &name)?;
    if let Some(other) = entry
        .keys()
        .find(|key| !matches!(key.as_str(), "input_usd_per_mtok" | "output_usd_per_mtok"))
    {
        return Err(format!("unknown key {name}.{other}"));
    }
    let field = |key: &str| {
        let full = format!("{name}.{key}");
        let value = entry
            .get(key)
            .ok_or_else(|| format!("{full} is required"))?;
        dollars(value, &full)
    };
    Ok(ModelPrice::flat(
        field("input_usd_per_mtok")?,
        field("output_usd_per_mtok")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_contract::ION_DEFAULT_MAX_TOKENS;
    use serde_json::json;

    #[test]
    fn test_missing_or_unreadable_config_keeps_the_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(load(dir.path()), Ok(IonBudgetConfig::default()));
        std::fs::write(dir.path().join("config.json"), "not json").expect("write");
        assert_eq!(load(dir.path()), Ok(IonBudgetConfig::default()));
        std::fs::write(dir.path().join("config.json"), r#"{"model_endpoints":{}}"#).expect("write");
        assert_eq!(load(dir.path()), Ok(IonBudgetConfig::default()));
        let defaults = IonBudgetConfig::default();
        assert_eq!(
            defaults.contract.budget.max_tokens,
            Some(ION_DEFAULT_MAX_TOKENS)
        );
        assert_eq!(defaults.contract.budget.max_cost_micro_usd, None);
    }

    #[test]
    fn test_budgets_set_token_and_money_caps_and_prices() {
        let config = parse(json!({
            "ion": {"max_tokens": 500000, "max_usd": 1.5},
            "prices": {"qwen3:32b": {"input_usd_per_mtok": 0, "output_usd_per_mtok": 0.25}}
        }))
        .expect("valid");
        assert_eq!(config.contract.budget.max_tokens, Some(500_000));
        assert_eq!(config.contract.budget.max_cost_micro_usd, Some(1_500_000));
        assert_eq!(
            config.prices.price_for("qwen3:32b"),
            Some(ModelPrice::flat(0, 250_000))
        );
        // Built-in prices stay alongside the added ones.
        assert!(config.prices.price_for("claude-sonnet-4-6").is_some());
    }

    #[test]
    fn test_null_max_tokens_removes_the_token_cap() {
        let config = parse(json!({"ion": {"max_tokens": null}})).expect("valid");
        assert_eq!(config.contract.budget.max_tokens, None);
        let config = parse(json!({"ion": {}})).expect("valid");
        assert_eq!(
            config.contract.budget.max_tokens,
            Some(ION_DEFAULT_MAX_TOKENS)
        );
    }

    #[test]
    fn test_invalid_budgets_fail_closed_with_a_reason() {
        let cases = [
            json!({"ion": {"max_usd": -1}}),
            json!({"ion": {"max_usd": 0}}),
            json!({"ion": {"max_tokens": 0}}),
            json!({"ion": {"max_tokens": -5}}),
            json!({"ion": {"max_dollars": 2}}),
            json!({"photon": {}}),
            json!({"prices": {"m": {"input_usd_per_mtok": 1}}}),
            json!({"prices": {"m": {"input_usd_per_mtok": -1, "output_usd_per_mtok": 1}}}),
            json!({"prices": {"": {"input_usd_per_mtok": 1, "output_usd_per_mtok": 1}}}),
            json!("1.50"),
        ];
        for case in cases {
            assert!(parse(case.clone()).is_err(), "{case} should be rejected");
        }
        let err = parse(json!({"ion": {"max_usd": "lots"}})).expect_err("string");
        assert!(err.contains("budgets.ion.max_usd"), "{err}");
        let err = parse(json!({"prices": {"m": {"input_usd_per_mtok": 1}}})).expect_err("missing");
        assert!(
            err.contains("budgets.prices.m.output_usd_per_mtok"),
            "{err}"
        );
    }

    #[test]
    fn test_load_names_the_file_when_budgets_are_invalid() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"budgets": {"ion": {"max_usd": -1}}}"#,
        )
        .expect("write");
        let err = load(dir.path()).expect_err("negative money cap");
        assert!(err.contains("config.json"), "{err}");
        assert!(err.contains("max_usd"), "{err}");
    }

    #[test]
    fn test_broken_json_that_mentions_budgets_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A trailing comma anywhere in the file must not drop the money cap.
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"budgets": {"ion": {"max_usd": 2}}, "model_endpoints": {},}"#,
        )
        .expect("write");
        let err = load(dir.path()).expect_err("unparseable file with budgets");
        assert!(err.contains("not valid JSON"), "{err}");
    }
}
