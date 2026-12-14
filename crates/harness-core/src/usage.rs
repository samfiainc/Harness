use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl Usage {
    #[must_use]
    pub const fn total(self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    /// The whole prompt in tokens, when the categories are disjoint.
    ///
    /// Every Harness provider adapter reports `input_tokens` as the part of
    /// the prompt that was neither read from nor written to a cache, so the
    /// prompt size is the sum of the three input categories.
    #[must_use]
    pub const fn prompt_tokens(self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub fn accumulate(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(other.cache_write_tokens);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_tokens_sums_the_disjoint_input_categories() {
        let usage = Usage {
            input_tokens: 12,
            output_tokens: 99,
            cache_read_tokens: 9_000,
            cache_write_tokens: 300,
        };
        assert_eq!(usage.prompt_tokens(), 9_312);
        let huge = Usage { input_tokens: u64::MAX, cache_read_tokens: 5, ..Usage::default() };
        assert_eq!(huge.prompt_tokens(), u64::MAX);
    }

    #[test]
    fn accumulation_saturates_instead_of_overflowing() {
        let mut usage = Usage { input_tokens: u64::MAX, ..Usage::default() };
        usage.accumulate(Usage { input_tokens: 1, output_tokens: 3, ..Usage::default() });
        assert_eq!(usage.input_tokens, u64::MAX);
        assert_eq!(usage.output_tokens, 3);
    }
}
