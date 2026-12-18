//! Model prices for run budgets (ADR-0017 addendum, 2026-12-17).
//!
//! A run's money budget is enforced in micro-dollars against an *estimate*:
//! the provider's reported token counts times a list price. This module owns
//! the list prices and the arithmetic; [`crate::loop_contract`] only sums
//! what it is told (ADR-0017 rule 6).
//!
//! Three rules keep the estimate on the safe side of the real bill:
//!
//! - Every round's cost is rounded *up* to the next micro-dollar.
//! - Cached input is priced at the conservative end: a cache write at 1.25x
//!   the input price (Anthropic's five-minute cache) and a cache read at a
//!   tenth of it, which is at or above the list read price of every model in
//!   the built-in table.
//! - A model is priced only when its name matches an entry exactly, or as
//!   that entry plus a dated snapshot suffix (`-YYYYMMDD` or `@YYYYMMDD`),
//!   after an optional cloud-provider prefix (`anthropic.`, `us.anthropic.`,
//!   ...). A name that merely *starts* like a known model is not guessed at:
//!   `claude-opus-5-6` is unpriced, not priced as `claude-opus-5`. With a
//!   money cap set, an unpriced model stops the run rather than running
//!   uncounted.
//!
//! The built-in table holds Anthropic first-party list prices. Every other
//! model, including a local one that costs nothing, gets its price from the
//! `budgets.prices` section of `config.json`, which also overrides a
//! built-in entry.

use std::collections::BTreeMap;

use super::Usage;

/// Tokens in the "per million tokens" unit list prices are quoted in.
const TOKENS_PER_PRICE_UNIT: u64 = 1_000_000;

/// A model's list price, in micro-dollars per million tokens (so $3.00 per
/// million tokens is `3_000_000`). Integers keep every computation exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelPrice {
    pub input: u64,
    pub output: u64,
    /// A higher rate for the whole request once its input passes
    /// `threshold` tokens, for models priced by prompt length.
    pub long_prompt: Option<LongPromptPrice>,
}

/// The rate a model charges for a request whose input is over `threshold`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LongPromptPrice {
    pub threshold: u64,
    pub input: u64,
    pub output: u64,
}

impl ModelPrice {
    /// A flat price, in dollars per million tokens. For the built-in table
    /// and tests; `config.json` prices go through [`usd_to_micro`].
    pub const fn flat(input: u64, output: u64) -> Self {
        Self {
            input,
            output,
            long_prompt: None,
        }
    }

    /// Estimated cost of one round, in micro-dollars, rounded up.
    pub fn cost_micro_usd(&self, usage: &Usage) -> u64 {
        let total_input = usage.total_input_tokens();
        let (input_rate, output_rate) = match self.long_prompt {
            Some(long) if total_input > long.threshold => (long.input, long.output),
            _ => (self.input, self.output),
        };
        // Sum in rate-tokens (micro-dollars times a million) and divide once,
        // so rounding happens a single time per round and always upward.
        let cache_write_rate = input_rate.saturating_mul(5) / 4;
        let cache_read_rate = input_rate / 10;
        let scaled = u128::from(usage.input_tokens) * u128::from(input_rate)
            + u128::from(usage.cache_creation_input_tokens) * u128::from(cache_write_rate)
            + u128::from(usage.cache_read_input_tokens) * u128::from(cache_read_rate)
            + u128::from(usage.output_tokens) * u128::from(output_rate);
        let micro = scaled.div_ceil(u128::from(TOKENS_PER_PRICE_UNIT));
        u64::try_from(micro).unwrap_or(u64::MAX)
    }
}

/// Converts a dollar amount from configuration into micro-dollars, rounding
/// to the nearest micro-dollar. Rejects negative, non-finite, and absurdly
/// large values rather than letting them wrap or saturate silently.
pub fn usd_to_micro(usd: f64) -> Result<u64, String> {
    if !usd.is_finite() || usd < 0.0 {
        return Err(format!(
            "{usd} is not a dollar amount (must be zero or more)"
        ));
    }
    let micro = (usd * 1_000_000.0).round();
    if micro > 1e15 {
        return Err(format!("{usd} dollars is too large"));
    }
    // In range and non-negative, so the cast is exact.
    Ok(micro as u64)
}

/// Dollars per million tokens, written as micro-dollars per million tokens.
const fn usd(dollars: u64, cents: u64) -> u64 {
    dollars * 1_000_000 + cents * 10_000
}

/// Anthropic first-party list prices (input, output) per million tokens.
/// Bedrock and Vertex price Claude separately; override those in
/// `config.json` when they differ.
const BUILTIN_PRICES: &[(&str, ModelPrice)] = &[
    ("claude-fable-5-2", ModelPrice::flat(usd(8, 0), usd(40, 0))),
    ("claude-fable-5-1", ModelPrice::flat(usd(10, 0), usd(50, 0))),
    ("claude-fable-5", ModelPrice::flat(usd(10, 0), usd(50, 0))),
    ("claude-opus-5-5", ModelPrice::flat(usd(4, 0), usd(20, 0))),
    ("claude-opus-5", ModelPrice::flat(usd(5, 0), usd(25, 0))),
    ("claude-opus-4-8", ModelPrice::flat(usd(5, 0), usd(25, 0))),
    ("claude-opus-4-7", ModelPrice::flat(usd(5, 0), usd(25, 0))),
    ("claude-opus-4-6", ModelPrice::flat(usd(5, 0), usd(25, 0))),
    ("claude-sonnet-5-5", ModelPrice::flat(usd(2, 0), usd(10, 0))),
    ("claude-sonnet-5", ModelPrice::flat(usd(2, 0), usd(10, 0))),
    ("claude-sonnet-4-6", ModelPrice::flat(usd(3, 0), usd(15, 0))),
    (
        "claude-haiku-5-5",
        ModelPrice {
            input: usd(0, 10),
            output: usd(0, 50),
            long_prompt: Some(LongPromptPrice {
                threshold: 100_000,
                input: usd(0, 50),
                output: usd(2, 50),
            }),
        },
    ),
    ("claude-haiku-4-5", ModelPrice::flat(usd(1, 0), usd(5, 0))),
];

/// Cloud-provider prefixes stripped before a model name is looked up.
const MODEL_PREFIXES: &[&str] = &[
    "global.anthropic.",
    "us.anthropic.",
    "eu.anthropic.",
    "apac.anthropic.",
    "anthropic.",
    "anthropic/",
];

/// The prices one run is estimated against: the built-in table plus any
/// `config.json` overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceTable {
    entries: BTreeMap<String, ModelPrice>,
}

impl Default for PriceTable {
    fn default() -> Self {
        Self::builtin()
    }
}

impl PriceTable {
    /// The built-in Anthropic list prices.
    pub fn builtin() -> Self {
        Self {
            entries: BUILTIN_PRICES
                .iter()
                .map(|(name, price)| ((*name).to_string(), *price))
                .collect(),
        }
    }

    /// An empty table: every model is unpriced.
    pub fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Adds or replaces the price for `model` (matched like a built-in name).
    pub fn with_price(mut self, model: impl Into<String>, price: ModelPrice) -> Self {
        self.entries.insert(model.into(), price);
        self
    }

    /// The price for `model`, or `None` when no entry matches. See the module
    /// docs for exactly what matches.
    pub fn price_for(&self, model: &str) -> Option<ModelPrice> {
        if let Some(price) = self.entries.get(model) {
            return Some(*price);
        }
        let bare = MODEL_PREFIXES
            .iter()
            .find_map(|prefix| model.strip_prefix(prefix))
            .unwrap_or(model);
        if let Some(price) = self.entries.get(bare) {
            return Some(*price);
        }
        if let Some(base) = strip_iso_date_suffix(bare) {
            return self.entries.get(base).copied();
        }
        let (base, suffix) = bare.rsplit_once(['-', '@'])?;
        let is_date = suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_digit());
        if !is_date {
            return None;
        }
        self.entries.get(base).copied()
    }

    /// Every model this table names, with its price, in name order.
    pub fn models(&self) -> impl Iterator<Item = (&str, ModelPrice)> {
        self.entries
            .iter()
            .map(|(name, price)| (name.as_str(), *price))
    }

    /// One round's estimated cost, priced by the model the provider reports.
    /// The requested model's price stands in only when the provider names
    /// no model. A reported model with no price is `None`, even when the
    /// requested one has a price: a fallback endpoint may have served the
    /// round, and pricing it as the request would undercount real spend.
    pub fn round_cost(
        &self,
        reported_model: &str,
        requested_model: &str,
        usage: &Usage,
    ) -> Option<u64> {
        let model = if reported_model.trim().is_empty() {
            requested_model
        } else {
            reported_model
        };
        self.price_for(model)
            .map(|price| price.cost_micro_usd(usage))
    }
}

/// `name` without a trailing `-YYYY-MM-DD` snapshot date (the form OpenAI
/// reports, as in `gpt-4o-2024-08-06`), or `None` when it has none.
fn strip_iso_date_suffix(name: &str) -> Option<&str> {
    let split = name.len().checked_sub(11)?;
    let (base, suffix) = name.split_at_checked(split)?;
    let bytes = suffix.as_bytes();
    let shaped = bytes[0] == b'-'
        && bytes[5] == b'-'
        && bytes[8] == b'-'
        && [1, 2, 3, 4, 6, 7, 9, 10]
            .iter()
            .all(|&i| bytes[i].is_ascii_digit());
    (shaped && !base.is_empty()).then_some(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u32, output: u32) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        }
    }

    #[test]
    fn test_price_for_matches_exact_names_and_dated_snapshots_only() {
        let table = PriceTable::builtin();
        let sonnet = table.price_for("claude-sonnet-4-6").expect("built in");
        assert_eq!(sonnet, ModelPrice::flat(3_000_000, 15_000_000));
        assert_eq!(table.price_for("claude-sonnet-4-6-20260101"), Some(sonnet));
        assert_eq!(table.price_for("claude-sonnet-4-6@20260101"), Some(sonnet));
        assert_eq!(table.price_for("anthropic.claude-sonnet-4-6"), Some(sonnet));
        assert_eq!(
            table.price_for("us.anthropic.claude-sonnet-4-6"),
            Some(sonnet)
        );
        // Longest name wins: Opus 5.5 is not priced as Opus 5.
        assert_eq!(
            table.price_for("claude-opus-5-5"),
            Some(ModelPrice::flat(4_000_000, 20_000_000))
        );
        // A name that only starts like a known model is not guessed at.
        assert_eq!(table.price_for("claude-opus-5-6"), None);
        assert_eq!(table.price_for("claude-sonnet-4-6-preview"), None);
        assert_eq!(table.price_for("gpt-4o"), None);
        assert_eq!(table.price_for(""), None);
    }

    #[test]
    fn test_price_for_matches_an_iso_dated_snapshot() {
        let gpt = ModelPrice::flat(2_500_000, 10_000_000);
        let table = PriceTable::empty().with_price("gpt-4o", gpt);
        assert_eq!(table.price_for("gpt-4o-2024-08-06"), Some(gpt));
        // Only a whole YYYY-MM-DD date is stripped.
        assert_eq!(table.price_for("gpt-4o-2024-08"), None);
        assert_eq!(table.price_for("gpt-4o-2024-08-0x"), None);
        assert_eq!(table.price_for("gpt-4o-mini-2024-07-18"), None);
        assert_eq!(table.price_for("-2024-08-06"), None);
    }

    #[test]
    fn test_cost_rounds_up_to_the_next_micro_dollar() {
        // 1 token at $3 per million is 3 micro-dollars exactly.
        let price = ModelPrice::flat(3_000_000, 15_000_000);
        assert_eq!(price.cost_micro_usd(&usage(1, 0)), 3);
        // 1 token at $0.10 per million is 0.1 micro-dollars: rounds up to 1.
        let cheap = ModelPrice::flat(100_000, 500_000);
        assert_eq!(cheap.cost_micro_usd(&usage(1, 0)), 1);
        assert_eq!(cheap.cost_micro_usd(&usage(0, 0)), 0);
        // A realistic round: 50k in, 2k out on Sonnet 4.6 = $0.15 + $0.03.
        assert_eq!(price.cost_micro_usd(&usage(50_000, 2_000)), 180_000);
    }

    #[test]
    fn test_cost_prices_cached_input_conservatively() {
        let price = ModelPrice::flat(4_000_000, 20_000_000);
        let cached = Usage {
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_input_tokens: 1_000_000,
            cache_read_input_tokens: 1_000_000,
        };
        // Write at 1.25x ($5) plus read at 0.1x ($0.40).
        assert_eq!(price.cost_micro_usd(&cached), 5_400_000);
    }

    #[test]
    fn test_long_prompt_rate_applies_above_the_threshold() {
        let haiku = PriceTable::builtin()
            .price_for("claude-haiku-5-5")
            .expect("built in");
        assert_eq!(haiku.cost_micro_usd(&usage(100_000, 0)), 10_000);
        // One token over: the whole request moves to the higher rate.
        assert_eq!(haiku.cost_micro_usd(&usage(100_001, 0)), 50_001);
        assert_eq!(haiku.cost_micro_usd(&usage(200_000, 1_000)), 102_500);
    }

    #[test]
    fn test_overrides_add_and_replace_prices() {
        let table = PriceTable::builtin()
            .with_price("qwen3", ModelPrice::flat(0, 0))
            .with_price("claude-sonnet-4-6", ModelPrice::flat(1, 1));
        assert_eq!(table.price_for("qwen3"), Some(ModelPrice::flat(0, 0)));
        assert_eq!(
            table.price_for("claude-sonnet-4-6"),
            Some(ModelPrice::flat(1, 1))
        );
        assert_eq!(PriceTable::empty().price_for("claude-sonnet-4-6"), None);
    }

    #[test]
    fn test_round_cost_prices_the_model_that_served_the_round() {
        let table = PriceTable::builtin();
        let round = usage(1_000_000, 0);
        // A fallback endpoint served the round: its price counts, not the request's.
        assert_eq!(
            table.round_cost("claude-haiku-4-5", "claude-sonnet-4-6", &round),
            Some(1_000_000)
        );
        // A served model with no price is unpriced, whatever was requested.
        assert_eq!(
            table.round_cost("some-cloud-model", "claude-sonnet-4-6", &round),
            None
        );
        // Only a response that names no model falls back to the request.
        assert_eq!(
            table.round_cost("", "claude-sonnet-4-6", &round),
            Some(3_000_000)
        );
        assert_eq!(table.round_cost("a", "b", &round), None);
    }

    #[test]
    fn test_usd_to_micro_rejects_bad_amounts() {
        assert_eq!(usd_to_micro(1.5), Ok(1_500_000));
        assert_eq!(usd_to_micro(0.0), Ok(0));
        assert_eq!(usd_to_micro(0.000_000_4), Ok(0));
        assert!(usd_to_micro(-0.01).is_err());
        assert!(usd_to_micro(f64::NAN).is_err());
        assert!(usd_to_micro(f64::INFINITY).is_err());
        assert!(usd_to_micro(1e12).is_err());
    }
}
