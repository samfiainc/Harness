//! Retry execution for transient provider failures.
//!
//! Retries use decorrelated jitter: each delay is sampled between the configured
//! base delay and three times the previous delay, capped at the maximum delay.
//! A server's `Retry-After` value is a lower bound and is never shortened by
//! jitter or the backoff cap. The overall deadline still takes precedence.

use std::{future::Future, time::Duration};

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::ProviderError;

/// Whether repeating an operation is safe after its outcome becomes unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetrySafety {
    /// Repeating the complete operation has no additional externally visible effects.
    Idempotent,
    /// The operation may have performed an effect that must not be repeated automatically.
    NonIdempotent,
}

/// Attempt, timing, and deadline limits for provider retries.
///
/// `max_attempts` includes the initial attempt. `max_elapsed` is measured from
/// the start of the initial attempt and includes time spent inside attempts and
/// sleeping. The first attempt always runs unless cancelled; the deadline only
/// gates subsequent attempts. Callers should apply a per-attempt timeout when an
/// individual attempt must also be bounded.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetryPolicy {
    max_attempts: u32,
    initial_delay: Duration,
    max_delay: Duration,
    max_elapsed: Option<Duration>,
}

impl RetryPolicy {
    /// Creates a retry policy.
    ///
    /// # Panics
    ///
    /// Panics if `max_attempts` is zero or `initial_delay` exceeds `max_delay`.
    #[must_use]
    pub fn new(
        max_attempts: u32,
        initial_delay: Duration,
        max_delay: Duration,
        max_elapsed: Option<Duration>,
    ) -> Self {
        assert!(max_attempts > 0, "retry policy must allow at least one attempt");
        assert!(
            initial_delay <= max_delay,
            "initial retry delay must not exceed the maximum delay"
        );
        Self { max_attempts, initial_delay, max_delay, max_elapsed }
    }

    /// Maximum number of attempts, including the initial attempt.
    #[must_use]
    pub const fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// Lower bound used for every jittered backoff delay.
    #[must_use]
    pub const fn initial_delay(&self) -> Duration {
        self.initial_delay
    }

    /// Upper bound for jittered backoff, but not for server-directed delays.
    #[must_use]
    pub const fn max_delay(&self) -> Duration {
        self.max_delay
    }

    /// Total retry budget, or `None` for no overall deadline.
    #[must_use]
    pub const fn max_elapsed(&self) -> Option<Duration> {
        self.max_elapsed
    }

    /// Runs an operation, retrying transient failures according to this policy.
    ///
    /// Cancellation interrupts both an in-flight attempt and a backoff sleep.
    /// The operation receives a clone of the token so it can also clean up its
    /// own resources. Non-idempotent operations are always attempted at most
    /// once. Invalid requests, including context-window overflow, are not
    /// retryable and are returned immediately.
    pub async fn execute<T, F, Fut>(
        &self,
        safety: RetrySafety,
        cancellation: CancellationToken,
        operation: F,
    ) -> Result<T, ProviderError>
    where
        F: FnMut(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T, ProviderError>>,
    {
        self.execute_with_jitter(safety, cancellation, operation, fastrand::f64).await
    }

    /// Runs an operation with an injected source of uniformly distributed jitter.
    ///
    /// Each jitter sample should be in `0.0..=1.0`. Finite samples are clamped
    /// to that range; non-finite samples use the lower bound. This entry point
    /// makes delay sequences deterministic in tests and simulations.
    pub async fn execute_with_jitter<T, F, Fut, J>(
        &self,
        safety: RetrySafety,
        cancellation: CancellationToken,
        operation: F,
        jitter: J,
    ) -> Result<T, ProviderError>
    where
        F: FnMut(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T, ProviderError>>,
        J: FnMut() -> f64,
    {
        self.execute_observed(safety, cancellation, operation, jitter, |_| {}).await
    }

    /// Runs an operation like [`Self::execute_with_jitter`] and reports every
    /// retry to `on_retry` after its delay is chosen and before sleeping.
    ///
    /// The observer is not called for the final failure, which is returned.
    pub async fn execute_observed<T, F, Fut, J, O>(
        &self,
        safety: RetrySafety,
        cancellation: CancellationToken,
        mut operation: F,
        mut jitter: J,
        mut on_retry: O,
    ) -> Result<T, ProviderError>
    where
        F: FnMut(CancellationToken) -> Fut,
        Fut: Future<Output = Result<T, ProviderError>>,
        J: FnMut() -> f64,
        O: FnMut(RetryNotice<'_>),
    {
        let deadline = self.max_elapsed.and_then(|elapsed| Instant::now().checked_add(elapsed));
        let mut backoff = DecorrelatedBackoff::new(self.initial_delay, self.max_delay);
        let mut attempt = 1_u32;

        loop {
            if cancellation.is_cancelled() {
                return Err(ProviderError::cancelled());
            }

            let result = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                result = operation(cancellation.clone()) => result,
            };
            let error = match result {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };

            if safety == RetrySafety::NonIdempotent
                || !error.retryable()
                || attempt >= self.max_attempts
                || deadline.is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Err(error);
            }

            let backoff_delay = backoff.next_delay(jitter());
            let delay = error.retry_after.map_or(backoff_delay, |after| after.max(backoff_delay));
            let now = Instant::now();
            if deadline.is_some_and(|deadline| {
                now.checked_add(delay).is_none_or(|retry_at| retry_at >= deadline)
            }) {
                return Err(error);
            }

            on_retry(RetryNotice {
                attempt,
                max_attempts: self.max_attempts,
                delay,
                error: &error,
            });
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                () = tokio::time::sleep(delay) => {}
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(error);
            }
            attempt += 1;
        }
    }
}

/// A retry that is about to happen, as reported to a retry observer.
#[derive(Clone, Copy, Debug)]
pub struct RetryNotice<'a> {
    /// The attempt that just failed, counted from one.
    pub attempt: u32,
    /// The most attempts the policy allows, including the first.
    pub max_attempts: u32,
    /// How long the policy will wait before the next attempt.
    pub delay: Duration,
    /// The failure that caused the retry.
    pub error: &'a ProviderError,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::new(
            3,
            Duration::from_millis(200),
            Duration::from_secs(10),
            Some(Duration::from_secs(30)),
        )
    }
}

struct DecorrelatedBackoff {
    initial_delay: Duration,
    max_delay: Duration,
    previous_delay: Option<Duration>,
}

impl DecorrelatedBackoff {
    const fn new(initial_delay: Duration, max_delay: Duration) -> Self {
        Self { initial_delay, max_delay, previous_delay: None }
    }

    fn next_delay(&mut self, jitter: f64) -> Duration {
        let upper =
            self.previous_delay.unwrap_or(self.initial_delay).saturating_mul(3).min(self.max_delay);
        let delay = sample_duration(self.initial_delay, upper, jitter);
        self.previous_delay = Some(delay);
        delay
    }
}

fn sample_duration(lower: Duration, upper: Duration, jitter: f64) -> Duration {
    debug_assert!(lower <= upper);
    let jitter = if jitter.is_finite() { jitter.clamp(0.0, 1.0) } else { 0.0 };
    let lower_nanos = lower.as_nanos();
    let span_nanos = upper.as_nanos() - lower_nanos;
    let sampled_nanos = lower_nanos + (span_nanos as f64 * jitter) as u128;
    let seconds = u64::try_from(sampled_nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let nanos = (sampled_nanos % 1_000_000_000) as u32;
    Duration::new(seconds, nanos)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::ProviderErrorKind;

    const BASE: Duration = Duration::from_millis(100);

    fn error(kind: ProviderErrorKind) -> ProviderError {
        ProviderError::new(kind, "test failure")
    }

    #[test]
    fn decorrelated_backoff_tracks_previous_delay_and_respects_cap() {
        let mut backoff = DecorrelatedBackoff::new(BASE, Duration::from_secs(1));

        assert_eq!(backoff.next_delay(0.5), Duration::from_millis(200));
        assert_eq!(backoff.next_delay(0.5), Duration::from_millis(350));
        assert_eq!(backoff.next_delay(0.5), Duration::from_millis(550));
        assert_eq!(backoff.next_delay(1.0), Duration::from_secs(1));
    }

    #[test]
    fn injected_jitter_is_bounded_without_panicking() {
        let mut backoff = DecorrelatedBackoff::new(BASE, Duration::from_secs(1));
        assert_eq!(backoff.next_delay(f64::NAN), BASE);
        assert_eq!(backoff.next_delay(-1.0), BASE);
        assert_eq!(backoff.next_delay(2.0), Duration::from_millis(300));
    }

    #[tokio::test(start_paused = true)]
    async fn retries_transient_errors_until_success() {
        let policy =
            RetryPolicy::new(4, BASE, Duration::from_secs(1), Some(Duration::from_secs(1)));
        let started = Instant::now();
        let mut calls = 0;

        let result =
            policy
                .execute_with_jitter(
                    RetrySafety::Idempotent,
                    CancellationToken::new(),
                    |_| {
                        calls += 1;
                        let call = calls;
                        async move {
                            if call < 3 { Err(error(ProviderErrorKind::Network)) } else { Ok(42) }
                        }
                    },
                    || 0.0,
                )
                .await;

        assert_eq!(result.unwrap(), 42);
        assert_eq!(calls, 3);
        assert_eq!(started.elapsed(), BASE * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn attempt_cap_returns_the_last_error() {
        let policy = RetryPolicy::new(2, BASE, Duration::from_secs(1), None);
        let mut calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    let call = calls;
                    async move {
                        Err::<(), _>(error(if call == 1 {
                            ProviderErrorKind::Network
                        } else {
                            ProviderErrorKind::Server
                        }))
                    }
                },
                || 0.0,
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Server);
        assert_eq!(calls, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_is_a_server_directed_lower_bound() {
        let policy = RetryPolicy::new(2, BASE, Duration::from_secs(1), None);
        let started = Instant::now();
        let mut calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    let call = calls;
                    async move {
                        if call == 1 {
                            Err(error(ProviderErrorKind::RateLimited)
                                .with_retry_after(Duration::from_secs(5)))
                        } else {
                            Ok(())
                        }
                    }
                },
                || 1.0,
            )
            .await;

        result.unwrap();
        assert_eq!(calls, 2);
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn short_retry_after_does_not_shorten_backoff() {
        let policy = RetryPolicy::new(2, BASE, Duration::from_secs(1), None);
        let started = Instant::now();
        let mut calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    let call = calls;
                    async move {
                        if call == 1 {
                            Err(error(ProviderErrorKind::RateLimited)
                                .with_retry_after(Duration::from_millis(1)))
                        } else {
                            Ok(())
                        }
                    }
                },
                || 0.0,
            )
            .await;

        result.unwrap();
        assert_eq!(started.elapsed(), BASE);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_includes_attempt_time_and_backoff() {
        let policy =
            RetryPolicy::new(4, BASE, Duration::from_secs(1), Some(Duration::from_millis(150)));
        let started = Instant::now();
        let mut calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    async move {
                        tokio::time::sleep(BASE).await;
                        Err::<(), _>(error(ProviderErrorKind::Network))
                    }
                },
                || 0.0,
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Network);
        assert_eq!(calls, 1);
        assert_eq!(started.elapsed(), BASE);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_allows_only_retries_that_fit_before_it() {
        let policy =
            RetryPolicy::new(4, BASE, Duration::from_secs(1), Some(Duration::from_millis(150)));
        let started = Instant::now();
        let mut calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    async move { Err::<(), _>(error(ProviderErrorKind::Network)) }
                },
                || 0.0,
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Network);
        assert_eq!(calls, 2);
        assert_eq!(started.elapsed(), BASE);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_overrides_a_late_retry_after() {
        let policy =
            RetryPolicy::new(3, BASE, Duration::from_secs(1), Some(Duration::from_secs(1)));
        let started = Instant::now();
        let mut calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    async move {
                        Err::<(), _>(
                            error(ProviderErrorKind::RateLimited)
                                .with_retry_after(Duration::from_secs(5)),
                        )
                    }
                },
                || 0.0,
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::RateLimited);
        assert_eq!(calls, 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn observer_sees_each_retry_but_not_the_final_failure() {
        let policy = RetryPolicy::new(3, BASE, Duration::from_secs(1), None);
        let mut notices = Vec::new();

        let result = policy
            .execute_observed(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| async {
                    Err::<(), _>(
                        error(ProviderErrorKind::RateLimited)
                            .with_retry_after(Duration::from_secs(2)),
                    )
                },
                || 0.0,
                |notice: RetryNotice<'_>| {
                    notices.push((
                        notice.attempt,
                        notice.max_attempts,
                        notice.delay,
                        notice.error.kind,
                    ));
                },
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::RateLimited);
        assert_eq!(
            notices,
            vec![
                (1, 3, Duration::from_secs(2), ProviderErrorKind::RateLimited),
                (2, 3, Duration::from_secs(2), ProviderErrorKind::RateLimited),
            ]
        );
    }

    #[tokio::test]
    async fn context_overflow_is_not_retried() {
        let policy = RetryPolicy::default();
        let mut calls = 0;
        let mut jitter_calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::Idempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    async move {
                        Err::<(), _>(ProviderError::new(
                            ProviderErrorKind::InvalidRequest,
                            "context window overflow: input exceeds the model context length",
                        ))
                    }
                },
                || {
                    jitter_calls += 1;
                    0.0
                },
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::InvalidRequest);
        assert_eq!(calls, 1);
        assert_eq!(jitter_calls, 0);
    }

    #[tokio::test]
    async fn non_idempotent_side_effects_are_not_retried() {
        let policy = RetryPolicy::default();
        let mut calls = 0;
        let mut jitter_calls = 0;

        let result = policy
            .execute_with_jitter(
                RetrySafety::NonIdempotent,
                CancellationToken::new(),
                |_| {
                    calls += 1;
                    async move { Err::<(), _>(error(ProviderErrorKind::Network)) }
                },
                || {
                    jitter_calls += 1;
                    0.0
                },
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Network);
        assert_eq!(calls, 1);
        assert_eq!(jitter_calls, 0);
    }

    #[tokio::test]
    async fn pre_cancelled_operation_is_not_attempted() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let mut calls = 0;

        let result = RetryPolicy::default()
            .execute_with_jitter(
                RetrySafety::Idempotent,
                cancellation,
                |_| {
                    calls += 1;
                    async move { Ok(()) }
                },
                || 0.0,
            )
            .await;

        assert_eq!(result.unwrap_err().kind, ProviderErrorKind::Cancelled);
        assert_eq!(calls, 0);
    }

    #[tokio::test]
    async fn cancellation_interrupts_backoff() {
        let policy = RetryPolicy::new(3, Duration::from_secs(60), Duration::from_secs(60), None);
        let cancellation = CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let task = {
            let cancellation = cancellation.clone();
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                policy
                    .execute_with_jitter(
                        RetrySafety::Idempotent,
                        cancellation,
                        move |_| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            async move { Err::<(), _>(error(ProviderErrorKind::Network)) }
                        },
                        || 0.0,
                    )
                    .await
            })
        };

        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cancellation.cancel();

        assert_eq!(task.await.unwrap().unwrap_err().kind, ProviderErrorKind::Cancelled);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_in_flight_attempt() {
        let cancellation = CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let task = {
            let cancellation = cancellation.clone();
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                RetryPolicy::default()
                    .execute_with_jitter(
                        RetrySafety::Idempotent,
                        cancellation,
                        move |_| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            std::future::pending::<Result<(), ProviderError>>()
                        },
                        || 0.0,
                    )
                    .await
            })
        };

        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cancellation.cancel();

        assert_eq!(task.await.unwrap().unwrap_err().kind, ProviderErrorKind::Cancelled);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn production_entry_point_retries_with_random_jitter() {
        let policy = RetryPolicy::new(2, Duration::ZERO, Duration::ZERO, None);
        let mut calls = 0;

        let result = policy
            .execute(RetrySafety::Idempotent, CancellationToken::new(), |_| {
                calls += 1;
                let call = calls;
                async move { if call == 1 { Err(error(ProviderErrorKind::Server)) } else { Ok(7) } }
            })
            .await;

        assert_eq!(result.unwrap(), 7);
        assert_eq!(calls, 2);
    }
}
