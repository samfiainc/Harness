//! Provider-neutral reasoning ("extended thinking") request options.

/// How much the model should reason before and between its answers.
///
/// Each adapter maps the level onto its provider's own control and clamps it
/// to what the model accepts, so `Max` never fails on a model whose scale
/// stops lower.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ReasoningEffort {
    Low,
    #[default]
    Medium,
    High,
    /// The most the model offers, whatever the provider calls it.
    Max,
}

impl ReasoningEffort {
    /// The lower-case name used in configuration files and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    /// Parses a configuration value; `None` for anything unrecognised.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    /// The thinking-token budget used for models that take a budget and not a
    /// level, when the request names none.
    #[must_use]
    pub const fn default_budget_tokens(self) -> u32 {
        match self {
            Self::Low => 2_048,
            Self::Medium => 8_192,
            Self::High => 16_384,
            Self::Max => 32_000,
        }
    }
}

impl std::fmt::Display for ReasoningEffort {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A request for model reasoning, set on
/// [`CompletionRequest::reasoning`](crate::CompletionRequest::reasoning).
///
/// Leaving the request's field `None` sends no reasoning option at all, so the
/// model runs at its provider's default. A model that cannot reason ignores
/// the option; the adapter logs that at `debug` and sends the request without
/// it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReasoningConfig {
    pub effort: ReasoningEffort,
    /// An explicit thinking-token budget.
    ///
    /// Only models that are steered by a budget use it (Claude Haiku 4.5,
    /// Gemini 2.5). Models steered by a level reject or deprecate budgets, so
    /// adapters send `effort` there and ignore this field.
    pub budget_tokens: Option<u32>,
}

impl ReasoningConfig {
    #[must_use]
    pub const fn new(effort: ReasoningEffort) -> Self {
        Self { effort, budget_tokens: None }
    }

    #[must_use]
    pub const fn with_budget_tokens(mut self, budget_tokens: u32) -> Self {
        self.budget_tokens = Some(budget_tokens);
        self
    }

    /// The budget to request from a budget-steered model.
    #[must_use]
    pub fn budget(&self) -> u32 {
        self.budget_tokens.unwrap_or_else(|| self.effort.default_budget_tokens())
    }
}

impl From<ReasoningEffort> for ReasoningConfig {
    fn from(effort: ReasoningEffort) -> Self {
        Self::new(effort)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_names_round_trip_and_reject_unknown_values() {
        for effort in [
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Max,
        ] {
            assert_eq!(ReasoningEffort::parse(effort.as_str()), Some(effort));
            assert_eq!(effort.to_string(), effort.as_str());
        }
        assert_eq!(ReasoningEffort::parse(" HIGH "), Some(ReasoningEffort::High));
        assert_eq!(ReasoningEffort::parse("xhigh"), None);
        assert_eq!(ReasoningEffort::parse(""), None);
    }

    #[test]
    fn budget_defaults_follow_the_effort_and_yield_to_an_explicit_value() {
        let config = ReasoningConfig::new(ReasoningEffort::High);
        assert_eq!(config.budget(), 16_384);
        assert_eq!(config.with_budget_tokens(5_000).budget(), 5_000);
        assert!(
            ReasoningEffort::Low.default_budget_tokens()
                < ReasoningEffort::Max.default_budget_tokens()
        );
        assert_eq!(ReasoningConfig::from(ReasoningEffort::Max).effort, ReasoningEffort::Max);
        assert_eq!(ReasoningConfig::default().effort, ReasoningEffort::Medium);
    }
}
