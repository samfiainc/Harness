use serde::{Deserialize, Serialize};

use crate::Usage;

/// The number of micro-minor units in one currency minor unit.
///
/// For example, if the minor unit is a US cent, one dollar is 100,000,000
/// micro-minor units. Fixed-point integers avoid floating-point rounding in
/// prices and account for fractions of a minor unit at per-token prices.
pub const MICROS_PER_MINOR_UNIT: u128 = 1_000_000;

/// The token denominator used by [`ModelPricing`].
pub const TOKENS_PER_PRICE_UNIT: u128 = 1_000_000;

/// Fixed-point prices for one million tokens of each usage category.
///
/// Every price is expressed in micro-minor units; see
/// [`MICROS_PER_MINOR_UNIT`]. Cache prices are explicit so callers cannot
/// accidentally bill cache traffic at the regular input rate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_micros_per_million: u128,
    pub output_micros_per_million: u128,
    pub cache_read_micros_per_million: u128,
    pub cache_write_micros_per_million: u128,
}

impl ModelPricing {
    #[must_use]
    pub const fn new(
        input_micros_per_million: u128,
        output_micros_per_million: u128,
        cache_read_micros_per_million: u128,
        cache_write_micros_per_million: u128,
    ) -> Self {
        Self {
            input_micros_per_million,
            output_micros_per_million,
            cache_read_micros_per_million,
            cache_write_micros_per_million,
        }
    }

    /// Calculates the cost of a usage record, rounding each category down to a
    /// whole micro-minor unit. Arithmetic saturates if the final cost overflows.
    #[must_use]
    pub fn cost(self, usage: Usage) -> Cost {
        Cost {
            input_micros: component_cost(usage.input_tokens, self.input_micros_per_million),
            output_micros: component_cost(usage.output_tokens, self.output_micros_per_million),
            cache_read_micros: component_cost(
                usage.cache_read_tokens,
                self.cache_read_micros_per_million,
            ),
            cache_write_micros: component_cost(
                usage.cache_write_tokens,
                self.cache_write_micros_per_million,
            ),
        }
    }
}

/// A cost broken down by usage category, in micro-minor units.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Cost {
    pub input_micros: u128,
    pub output_micros: u128,
    pub cache_read_micros: u128,
    pub cache_write_micros: u128,
}

impl Cost {
    pub const ZERO: Self =
        Self { input_micros: 0, output_micros: 0, cache_read_micros: 0, cache_write_micros: 0 };

    /// Returns the total cost, saturating instead of overflowing.
    #[must_use]
    pub const fn total_micros(self) -> u128 {
        self.input_micros
            .saturating_add(self.output_micros)
            .saturating_add(self.cache_read_micros)
            .saturating_add(self.cache_write_micros)
    }

    /// Adds another cost to this one, saturating each category independently.
    pub fn accumulate(&mut self, other: Self) {
        self.input_micros = self.input_micros.saturating_add(other.input_micros);
        self.output_micros = self.output_micros.saturating_add(other.output_micros);
        self.cache_read_micros = self.cache_read_micros.saturating_add(other.cache_read_micros);
        self.cache_write_micros = self.cache_write_micros.saturating_add(other.cache_write_micros);
    }
}

/// Aggregates priced and unpriced usage for a single run.
///
/// Known costs remain available when some model prices are unknown, but a
/// complete total is withheld until every recorded usage record has a price.
/// Unpriced usage is retained so callers can report or price it separately.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunCost {
    cost: Cost,
    unpriced_usage: Usage,
}

impl RunCost {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cost: Cost::ZERO,
            unpriced_usage: Usage {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
        }
    }

    /// Records one model response. `None` means that its price is unknown; it
    /// does not mean that the response was free.
    pub fn record(&mut self, usage: Usage, pricing: Option<ModelPricing>) {
        if let Some(pricing) = pricing {
            self.cost.accumulate(pricing.cost(usage));
        } else {
            self.unpriced_usage.accumulate(usage);
        }
    }

    /// Returns the accumulated cost of all responses with known prices.
    #[must_use]
    pub const fn known_cost(self) -> Cost {
        self.cost
    }

    #[must_use]
    pub const fn unpriced_usage(self) -> Usage {
        self.unpriced_usage
    }

    #[must_use]
    pub fn is_fully_priced(self) -> bool {
        self.unpriced_usage == Usage::default()
    }

    /// Returns a complete run total, or `None` if any usage had no price.
    #[must_use]
    pub fn total_micros(self) -> Option<u128> {
        self.is_fully_priced().then(|| self.cost.total_micros())
    }
}

fn component_cost(tokens: u64, micros_per_million: u128) -> u128 {
    let tokens = u128::from(tokens);
    let whole_units = micros_per_million / TOKENS_PER_PRICE_UNIT;
    let remainder = micros_per_million % TOKENS_PER_PRICE_UNIT;

    // Splitting the price keeps the remainder product within u128 (its factors
    // are bounded by u64::MAX and 999,999) and avoids overflowing before the
    // division. Only a cost that actually exceeds u128::MAX will saturate.
    tokens.saturating_mul(whole_units).saturating_add(tokens * remainder / TOKENS_PER_PRICE_UNIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_each_usage_category_independently() {
        let pricing = ModelPricing::new(2_000_000, 10_000_000, 200_000, 1_000_000);
        let cost = pricing.cost(Usage {
            input_tokens: 2_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: 3_000_000,
            cache_write_tokens: 500_000,
        });

        assert_eq!(
            cost,
            Cost {
                input_micros: 4_000_000,
                output_micros: 10_000_000,
                cache_read_micros: 600_000,
                cache_write_micros: 500_000,
            }
        );
        assert_eq!(cost.total_micros(), 15_100_000);
    }

    #[test]
    fn calculation_rounds_down_to_the_smallest_accounting_unit() {
        let pricing = ModelPricing::new(1, 2, 3, 4);
        let cost = pricing.cost(Usage {
            input_tokens: 999_999,
            output_tokens: 500_000,
            cache_read_tokens: 333_334,
            cache_write_tokens: 250_000,
        });

        assert_eq!(cost.input_micros, 0);
        assert_eq!(cost.output_micros, 1);
        assert_eq!(cost.cache_read_micros, 1);
        assert_eq!(cost.cache_write_micros, 1);
    }

    #[test]
    fn calculation_and_totals_saturate_instead_of_overflowing() {
        let pricing = ModelPricing::new(u128::MAX, u128::MAX, u128::MAX, u128::MAX);
        let cost = pricing.cost(Usage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cache_read_tokens: u64::MAX,
            cache_write_tokens: u64::MAX,
        });

        assert_eq!(cost.input_micros, u128::MAX);
        assert_eq!(cost.total_micros(), u128::MAX);
    }

    #[test]
    fn large_prices_do_not_overflow_before_division() {
        let pricing = ModelPricing::new(u128::MAX / 2, 0, 0, 0);
        let cost = pricing.cost(Usage { input_tokens: 2_000_000, ..Usage::default() });

        assert_eq!(cost.input_micros, u128::MAX - 1);
    }

    #[test]
    fn accumulation_saturates_each_category() {
        let mut cost = Cost {
            input_micros: u128::MAX,
            output_micros: 4,
            cache_read_micros: u128::MAX - 1,
            cache_write_micros: 0,
        };
        cost.accumulate(Cost {
            input_micros: 1,
            output_micros: 3,
            cache_read_micros: 2,
            cache_write_micros: 8,
        });

        assert_eq!(cost.input_micros, u128::MAX);
        assert_eq!(cost.output_micros, 7);
        assert_eq!(cost.cache_read_micros, u128::MAX);
        assert_eq!(cost.cache_write_micros, 8);
    }

    #[test]
    fn run_aggregates_all_known_costs() {
        let pricing = ModelPricing::new(1_000_000, 2_000_000, 100_000, 500_000);
        let mut run = RunCost::new();
        run.record(
            Usage { input_tokens: 1_000_000, output_tokens: 500_000, ..Usage::default() },
            Some(pricing),
        );
        run.record(
            Usage {
                cache_read_tokens: 2_000_000,
                cache_write_tokens: 1_000_000,
                ..Usage::default()
            },
            Some(pricing),
        );

        assert_eq!(run.known_cost().total_micros(), 2_700_000);
        assert_eq!(run.total_micros(), Some(2_700_000));
        assert!(run.is_fully_priced());
    }

    #[test]
    fn unknown_prices_are_not_treated_as_zero_cost() {
        let unpriced = Usage { input_tokens: 10, cache_read_tokens: 20, ..Usage::default() };
        let mut run = RunCost::new();
        run.record(unpriced, None);

        assert_eq!(run.known_cost(), Cost::ZERO);
        assert_eq!(run.unpriced_usage(), unpriced);
        assert_eq!(run.total_micros(), None);
        assert!(!run.is_fully_priced());
    }

    #[test]
    fn run_retains_known_and_unknown_portions_separately() {
        let priced = Usage { output_tokens: 1_000_000, ..Usage::default() };
        let first_unpriced = Usage { input_tokens: 5, ..Usage::default() };
        let second_unpriced =
            Usage { output_tokens: 7, cache_write_tokens: 11, ..Usage::default() };
        let mut run = RunCost::new();
        run.record(priced, Some(ModelPricing::new(0, 3_000_000, 0, 0)));
        run.record(first_unpriced, None);
        run.record(second_unpriced, None);

        assert_eq!(run.known_cost().output_micros, 3_000_000);
        assert_eq!(
            run.unpriced_usage(),
            Usage { input_tokens: 5, output_tokens: 7, cache_write_tokens: 11, ..Usage::default() }
        );
        assert_eq!(run.total_micros(), None);
    }

    #[test]
    fn run_aggregation_saturates() {
        let pricing = ModelPricing::new(u128::MAX, 0, 0, 0);
        let usage = Usage { input_tokens: u64::MAX, ..Usage::default() };
        let mut run =
            RunCost { cost: Cost { input_micros: u128::MAX, ..Cost::ZERO }, ..RunCost::new() };

        run.record(usage, Some(pricing));

        assert_eq!(run.known_cost().input_micros, u128::MAX);
        assert_eq!(run.total_micros(), Some(u128::MAX));
    }
}
