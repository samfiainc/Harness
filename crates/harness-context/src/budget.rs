//! Context-window budgeting: how much room a request has and when to act.

/// Token budget for one model's context window.
///
/// All values are tokens. `usable` — the room available for the prompt — is
/// the window minus the output reservation minus a safety `reserve` that
/// absorbs estimation error and the summariser's own framing.
///
/// The two thresholds are absolute token counts measured against the prompt:
/// crossing `prune_threshold` makes cheap tool-result pruning worthwhile,
/// crossing `compact_threshold` calls for a summarising compaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextBudget {
    /// Total tokens the model accepts (prompt plus completion).
    pub context_window: u64,
    /// Tokens reserved for the model's reply.
    pub max_output_tokens: u64,
    /// Safety margin kept free on top of the output reservation.
    pub reserve: u64,
    /// Prompt size at which the session should be compacted.
    pub compact_threshold: u64,
    /// Prompt size at which old tool results should be pruned.
    pub prune_threshold: u64,
}

impl ContextBudget {
    /// Default share of the usable window at which compaction triggers.
    pub const DEFAULT_COMPACT_PERCENT: u64 = 80;
    /// Default share of the usable window at which pruning triggers.
    pub const DEFAULT_PRUNE_PERCENT: u64 = 60;
    /// Share of the usable window beyond which a request is expected to fail.
    pub const MUST_COMPACT_PERCENT: u64 = 95;
    /// Largest default safety margin.
    pub const MAX_DEFAULT_RESERVE: u64 = 12_000;

    /// A budget with default reserve (5% of the window, at most
    /// [`Self::MAX_DEFAULT_RESERVE`]) and default thresholds.
    #[must_use]
    pub fn new(context_window: u64, max_output_tokens: u64) -> Self {
        let reserve = (context_window / 20).min(Self::MAX_DEFAULT_RESERVE);
        Self {
            context_window,
            max_output_tokens,
            reserve,
            compact_threshold: 0,
            prune_threshold: 0,
        }
        .with_threshold_percents(Self::DEFAULT_PRUNE_PERCENT, Self::DEFAULT_COMPACT_PERCENT)
    }

    /// Replaces the safety margin and re-derives both thresholds from their
    /// default percentages. Apply explicit thresholds after this call.
    #[must_use]
    pub fn with_reserve(mut self, reserve: u64) -> Self {
        self.reserve = reserve;
        self.with_threshold_percents(Self::DEFAULT_PRUNE_PERCENT, Self::DEFAULT_COMPACT_PERCENT)
    }

    /// Sets both thresholds as percentages of the usable window. Percentages
    /// are clamped to 100 and the prune threshold never exceeds the compact
    /// threshold.
    #[must_use]
    pub fn with_threshold_percents(mut self, prune: u64, compact: u64) -> Self {
        let usable = self.usable();
        self.compact_threshold = percent_of(usable, compact.min(100));
        self.prune_threshold = percent_of(usable, prune.min(100)).min(self.compact_threshold);
        self
    }

    /// Sets the compaction threshold in tokens, clamped to the usable window.
    /// The prune threshold is lowered if it would exceed it.
    #[must_use]
    pub fn with_compact_threshold(mut self, tokens: u64) -> Self {
        self.compact_threshold = tokens.min(self.usable());
        self.prune_threshold = self.prune_threshold.min(self.compact_threshold);
        self
    }

    /// Sets the pruning threshold in tokens, clamped to the compact threshold.
    #[must_use]
    pub fn with_prune_threshold(mut self, tokens: u64) -> Self {
        self.prune_threshold = tokens.min(self.compact_threshold);
        self
    }

    /// Tokens available to the prompt.
    #[must_use]
    pub const fn usable(&self) -> u64 {
        self.context_window.saturating_sub(self.max_output_tokens).saturating_sub(self.reserve)
    }

    /// Prompt size beyond which the next request is expected to be rejected.
    #[must_use]
    pub fn hard_limit(&self) -> u64 {
        percent_of(self.usable(), Self::MUST_COMPACT_PERCENT).max(self.compact_threshold)
    }

    /// Evaluates a prompt of `used` tokens against this budget.
    #[must_use]
    pub fn status(&self, used: u64) -> ContextStatus {
        let usable = self.usable();
        let percent = if usable == 0 {
            if used == 0 { 0.0 } else { 100.0 }
        } else {
            ratio_percent(used, usable)
        };
        // A window with no usable room cannot be rescued by pruning; every
        // non-empty prompt must be compacted.
        let exhausted = usable == 0 && used > 0;
        ContextStatus {
            used,
            usable,
            percent,
            should_prune: exhausted || (usable > 0 && used >= self.prune_threshold),
            should_compact: exhausted || (usable > 0 && used >= self.compact_threshold),
            must_compact: exhausted || (usable > 0 && used >= self.hard_limit()),
        }
    }
}

/// Where a prompt stands relative to a [`ContextBudget`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextStatus {
    /// Estimated prompt tokens (messages plus tool definitions).
    pub used: u64,
    /// Tokens available to the prompt.
    pub usable: u64,
    /// `used` as a percentage of `usable`; may exceed 100.
    pub percent: f32,
    /// Old tool results should be pruned before the next request.
    pub should_prune: bool,
    /// The session should be compacted before the next request.
    pub should_compact: bool,
    /// The next request is expected to overflow unless compacted first.
    pub must_compact: bool,
}

impl ContextStatus {
    /// Tokens left before the usable window is full.
    #[must_use]
    pub const fn remaining(&self) -> u64 {
        self.usable.saturating_sub(self.used)
    }
}

fn percent_of(value: u64, percent: u64) -> u64 {
    let scaled = u128::from(value) * u128::from(percent) / 100;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn ratio_percent(used: u64, usable: u64) -> f32 {
    (used as f64 / usable as f64 * 100.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_reserve_output_and_margin() {
        let budget = ContextBudget::new(200_000, 16_000);
        assert_eq!(budget.reserve, 10_000);
        assert_eq!(budget.usable(), 174_000);
        assert_eq!(budget.compact_threshold, 139_200);
        assert_eq!(budget.prune_threshold, 104_400);
        assert_eq!(budget.hard_limit(), 165_300);
        assert_eq!(ContextBudget::new(1_000_000, 32_000).reserve, 12_000);
    }

    #[test]
    fn status_reports_each_stage_in_order() {
        let budget = ContextBudget::new(200_000, 16_000);
        let idle = budget.status(50_000);
        assert!(!idle.should_prune && !idle.should_compact && !idle.must_compact);
        assert_eq!(idle.remaining(), 124_000);
        assert!((idle.percent - 28.735_632).abs() < 0.001);

        let prune = budget.status(104_400);
        assert!(prune.should_prune && !prune.should_compact && !prune.must_compact);

        let compact = budget.status(139_200);
        assert!(compact.should_prune && compact.should_compact && !compact.must_compact);

        let overflow = budget.status(180_000);
        assert!(overflow.should_prune && overflow.should_compact && overflow.must_compact);
        assert!(overflow.percent > 100.0);
        assert_eq!(overflow.remaining(), 0);
    }

    #[test]
    fn explicit_thresholds_are_clamped_and_ordered() {
        let budget = ContextBudget::new(100_000, 10_000).with_reserve(0);
        assert_eq!(budget.usable(), 90_000);
        assert_eq!(budget.compact_threshold, 72_000);

        let tight = budget.with_compact_threshold(40_000);
        assert_eq!(tight.compact_threshold, 40_000);
        assert_eq!(tight.prune_threshold, 40_000);

        let clamped = budget.with_compact_threshold(u64::MAX).with_prune_threshold(u64::MAX);
        assert_eq!(clamped.compact_threshold, 90_000);
        assert_eq!(clamped.prune_threshold, 90_000);
        assert_eq!(clamped.hard_limit(), 90_000);

        let swapped = budget.with_threshold_percents(90, 50);
        assert_eq!(swapped.compact_threshold, 45_000);
        assert_eq!(swapped.prune_threshold, 45_000);
        assert_eq!(budget.with_threshold_percents(500, 500).compact_threshold, 90_000);
    }

    #[test]
    fn degenerate_windows_never_divide_by_zero_or_underflow() {
        let none = ContextBudget::new(0, 0);
        let empty = none.status(0);
        assert!(!empty.should_prune && !empty.should_compact && !empty.must_compact);
        assert!(empty.percent.abs() < f32::EPSILON);

        let inverted = ContextBudget::new(8_000, 16_000);
        assert_eq!(inverted.usable(), 0);
        let status = inverted.status(1);
        assert!(status.should_prune && status.should_compact && status.must_compact);
        assert!((status.percent - 100.0).abs() < f32::EPSILON);

        let huge = ContextBudget::new(u64::MAX, 0).with_reserve(0);
        assert_eq!(huge.compact_threshold, percent_of(u64::MAX, 80));
        assert!(huge.status(u64::MAX).must_compact);
    }
}
