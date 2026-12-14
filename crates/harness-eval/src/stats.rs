//! Small, dependency-free statistics used by reports and comparisons.
//!
//! Everything here is exact or closed-form so results are reproducible and
//! can be checked by hand: Wilson score intervals for a pass rate,
//! nearest-rank percentiles, and the exact (binomial) McNemar test for paired
//! pass/fail outcomes.

use serde::{Deserialize, Serialize};

/// The z value of a two-sided 95% normal interval.
pub const Z_95: f64 = 1.959_963_984_540_054;

/// A two-sided confidence interval for a proportion.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interval {
    pub low: f64,
    pub high: f64,
}

/// The Wilson score interval for `successes` out of `trials`.
///
/// Returns `None` for zero trials, where no proportion exists. Unlike the
/// normal approximation, the Wilson interval stays inside `[0, 1]` and is
/// meaningful for the small samples and extreme rates a smoke suite has.
#[must_use]
pub fn wilson_interval(successes: u64, trials: u64, z: f64) -> Option<Interval> {
    if trials == 0 || successes > trials {
        return None;
    }
    let n = trials as f64;
    let p = successes as f64 / n;
    let z2 = z * z;
    let denominator = 1.0 + z2 / n;
    let centre = (p + z2 / (2.0 * n)) / denominator;
    let margin = z * ((p * (1.0 - p) / n) + z2 / (4.0 * n * n)).sqrt() / denominator;
    // The closed form is exact at the boundaries; clamp away rounding noise.
    let low = if successes == 0 { 0.0 } else { (centre - margin).max(0.0) };
    let high = if successes == trials { 1.0 } else { (centre + margin).min(1.0) };
    Some(Interval { low, high })
}

/// The nearest-rank percentile of `values` (which need not be sorted).
///
/// `percentile` is in `[0, 100]`. Non-finite values are ignored. Returns
/// `None` when nothing remains. Nearest-rank always returns an observed
/// value, which keeps small-sample reports honest: no interpolated latency
/// that never happened.
#[must_use]
pub fn percentile(values: &[f64], percentile: f64) -> Option<f64> {
    let mut finite: Vec<f64> = values.iter().copied().filter(|value| value.is_finite()).collect();
    if finite.is_empty() || !(0.0..=100.0).contains(&percentile) {
        return None;
    }
    finite.sort_by(f64::total_cmp);
    let rank = ((percentile / 100.0) * finite.len() as f64).ceil() as usize;
    Some(finite[rank.clamp(1, finite.len()) - 1])
}

/// Percentiles of one measured quantity.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Distribution {
    /// How many observations the percentiles are computed from.
    pub count: usize,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
    pub total: f64,
}

impl Distribution {
    /// Summarise `values`; `None` when there are no finite observations.
    #[must_use]
    pub fn from_values(values: &[f64]) -> Option<Self> {
        let finite: Vec<f64> = values.iter().copied().filter(|value| value.is_finite()).collect();
        let total: f64 = finite.iter().sum();
        Some(Self {
            count: finite.len(),
            min: percentile(&finite, 0.0)?,
            p50: percentile(&finite, 50.0)?,
            p90: percentile(&finite, 90.0)?,
            p99: percentile(&finite, 99.0)?,
            max: percentile(&finite, 100.0)?,
            mean: total / finite.len() as f64,
            total,
        })
    }
}

/// The smallest number of discordant pairs for which an exact two-sided
/// McNemar test can reach p < 0.05 at all (with 5 pairs the minimum is 0.0625).
pub const MIN_DISCORDANT_PAIRS_FOR_SIGNIFICANCE: u64 = 6;

/// The exact two-sided McNemar p-value for paired binary outcomes.
///
/// `only_first` counts pairs where only the first side passed and
/// `only_second` pairs where only the second did; concordant pairs carry no
/// information and are not arguments. Under the null hypothesis each
/// discordant pair favours either side with probability one half, so the
/// p-value is a two-sided binomial tail. Returns `None` when there are no
/// discordant pairs.
#[must_use]
pub fn mcnemar_exact_p(only_first: u64, only_second: u64) -> Option<f64> {
    let n = only_first.checked_add(only_second)?;
    if n == 0 {
        return None;
    }
    let k = only_first.min(only_second);
    // Sum C(n, i) / 2^n for i <= k in log space so large n cannot overflow.
    let ln_half_n = -(n as f64) * std::f64::consts::LN_2;
    let mut ln_choose = 0.0_f64;
    let mut tail = 0.0_f64;
    for i in 0..=k {
        if i > 0 {
            ln_choose += ((n - i + 1) as f64).ln() - (i as f64).ln();
        }
        tail += (ln_choose + ln_half_n).exp();
    }
    Some((2.0 * tail).min(1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-4, "{actual} is not close to {expected}");
    }

    #[test]
    fn wilson_matches_published_values() {
        // 8 of 10 at 95%: the textbook Wilson interval is (0.4902, 0.9433).
        let interval = wilson_interval(8, 10, Z_95).unwrap();
        close(interval.low, 0.4902);
        close(interval.high, 0.9433);
        // 50 of 100: (0.4038, 0.5962).
        let interval = wilson_interval(50, 100, Z_95).unwrap();
        close(interval.low, 0.4038);
        close(interval.high, 0.5962);
    }

    #[test]
    fn wilson_boundaries_stay_inside_the_unit_interval() {
        let all = wilson_interval(12, 12, Z_95).unwrap();
        assert_eq!(all.high, 1.0);
        close(all.low, 0.7575);
        let none = wilson_interval(0, 12, Z_95).unwrap();
        assert_eq!(none.low, 0.0);
        close(none.high, 0.2425);
        assert!(wilson_interval(0, 0, Z_95).is_none());
        assert!(wilson_interval(3, 2, Z_95).is_none());
    }

    #[test]
    fn percentiles_use_nearest_rank_and_ignore_non_finite_values() {
        let values = [5.0, 1.0, f64::NAN, 3.0, 2.0, 4.0, f64::INFINITY];
        assert_eq!(percentile(&values, 0.0), Some(1.0));
        assert_eq!(percentile(&values, 50.0), Some(3.0));
        assert_eq!(percentile(&values, 90.0), Some(5.0));
        assert_eq!(percentile(&values, 100.0), Some(5.0));
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(percentile(&values, 101.0), None);
        assert_eq!(percentile(&[7.0], 99.0), Some(7.0));
    }

    #[test]
    fn distributions_summarise_observations() {
        let distribution = Distribution::from_values(&[10.0, 20.0, 30.0, 40.0]).unwrap();
        assert_eq!(distribution.count, 4);
        assert_eq!(distribution.min, 10.0);
        assert_eq!(distribution.p50, 20.0);
        assert_eq!(distribution.p90, 40.0);
        assert_eq!(distribution.max, 40.0);
        assert_eq!(distribution.mean, 25.0);
        assert_eq!(distribution.total, 100.0);
        assert!(Distribution::from_values(&[f64::NAN]).is_none());
    }

    #[test]
    fn mcnemar_matches_hand_computed_binomial_tails() {
        assert_eq!(mcnemar_exact_p(0, 0), None);
        // n = 5, k = 0: 2 * (1/32).
        close(mcnemar_exact_p(0, 5).unwrap(), 0.0625);
        // n = 6, k = 0: 2 * (1/64): the first sample size that can be significant.
        close(mcnemar_exact_p(6, 0).unwrap(), 0.03125);
        // n = 10, k = 2: 2 * (1 + 10 + 45) / 1024.
        close(mcnemar_exact_p(2, 8).unwrap(), 0.109_375);
        // A balanced split is never evidence of a difference.
        assert_eq!(mcnemar_exact_p(4, 4), Some(1.0));
        // Large counts neither overflow nor leave [0, 1].
        let large = mcnemar_exact_p(400, 600).unwrap();
        assert!(large > 0.0 && large < 1e-6);
    }
}
