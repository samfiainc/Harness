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
    /// whole micro-minor unit. Intermediate arithmetic saturates on overflow.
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

fn component_cost(tokens: u64, micros_per_million: u128) -> u128 {
    u128::from(tokens).saturating_mul(micros_per_million) / TOKENS_PER_PRICE_UNIT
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
            ..Usage::default()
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

        assert_eq!(cost.input_micros, u128::MAX / TOKENS_PER_PRICE_UNIT);
        assert_eq!(cost.total_micros(), 4 * (u128::MAX / TOKENS_PER_PRICE_UNIT));

        let saturated = Cost { input_micros: u128::MAX, output_micros: 1, ..Cost::ZERO };
        assert_eq!(saturated.total_micros(), u128::MAX);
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
}
