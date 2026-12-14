//! Retrying decorator for any [`ModelProvider`].

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::{StreamExt, future, stream};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderStream, RateLimitTracker, RetryNotice,
    RetryPolicy, RetrySafety,
};

type Jitter = Arc<dyn Fn() -> f64 + Send + Sync>;
type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Wraps a provider and retries transient failures that happen before any
/// output has been produced.
///
/// An attempt covers the request and the wait for the stream's first item. If
/// either fails with a retryable error ([`ProviderError::retryable`]), the
/// request is sent again after a jittered exponential backoff, never sooner
/// than the server's `retry-after`. Once one event has been handed downstream
/// the stream is passed through untouched: an error after partial output is
/// returned to the caller, because replaying the request would duplicate text
/// and tool calls the caller has already seen.
///
/// Before the first attempt the decorator consults its [`RateLimitTracker`].
/// If the provider has said the model is rate limited, it waits for the limit
/// to reset, for at most the policy's maximum delay, instead of spending an
/// attempt on a request that is known to fail.
///
/// Cancellation interrupts the rate-limit wait, an in-flight attempt, and
/// every backoff sleep.
pub struct RetryingProvider {
    inner: Arc<dyn ModelProvider>,
    policy: RetryPolicy,
    rate_limits: RateLimitTracker,
    jitter: Jitter,
    clock: Clock,
}

impl RetryingProvider {
    #[must_use]
    pub fn new(inner: Arc<dyn ModelProvider>, policy: RetryPolicy) -> Self {
        Self {
            inner,
            policy,
            rate_limits: RateLimitTracker::new(),
            jitter: Arc::new(fastrand::f64),
            clock: Arc::new(Utc::now),
        }
    }

    /// Shares rate-limit state with adapters and other decorators.
    #[must_use]
    pub fn with_rate_limits(mut self, rate_limits: RateLimitTracker) -> Self {
        self.rate_limits = rate_limits;
        self
    }

    /// Replaces the jitter source; samples should be in `0.0..=1.0`.
    #[must_use]
    pub fn with_jitter(mut self, jitter: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.jitter = Arc::new(jitter);
        self
    }

    /// Replaces the wall clock used to interpret rate-limit reset times.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    #[must_use]
    pub const fn policy(&self) -> &RetryPolicy {
        &self.policy
    }

    #[must_use]
    pub const fn rate_limits(&self) -> &RateLimitTracker {
        &self.rate_limits
    }

    /// Waits out a rate limit the provider has already announced.
    async fn wait_for_rate_limit(
        &self,
        model: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), ProviderError> {
        let Some(blocked) = self.rate_limits.blocked_for(self.inner.id(), model, (self.clock)())
        else {
            return Ok(());
        };
        // A reset far in the future, or a skewed clock, must not stall the
        // caller indefinitely: wait a bounded time, then let the request speak.
        let wait = blocked.min(self.policy.max_delay());
        tracing::info!(
            provider = self.inner.id(),
            model,
            wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "provider is rate limited; waiting before sending the request"
        );
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(ProviderError::cancelled()),
            () = tokio::time::sleep(wait) => Ok(()),
        }
    }
}

#[async_trait]
impl ModelProvider for RetryingProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        let provider = self.inner.id();
        let model = request.model.clone();
        self.wait_for_rate_limit(&model, &cancellation).await?;

        let attempt = |token: CancellationToken| {
            let request = request.clone();
            async {
                let result = match self.inner.complete(request, token).await {
                    Ok(stream) => await_first_event(stream).await,
                    Err(error) => Err(error),
                };
                if let Err(ProviderError { retry_after: Some(retry_after), .. }) = &result {
                    self.rate_limits.record_retry_after(
                        provider,
                        &model,
                        *retry_after,
                        (self.clock)(),
                    );
                }
                result
            }
        };
        let on_retry = |notice: RetryNotice<'_>| {
            tracing::warn!(
                provider,
                model = %model,
                attempt = notice.attempt,
                max_attempts = notice.max_attempts,
                delay_ms = u64::try_from(notice.delay.as_millis()).unwrap_or(u64::MAX),
                kind = ?notice.error.kind,
                error = %notice.error.message,
                "model request failed before any output; retrying"
            );
        };
        let result = self
            .policy
            .execute_observed(
                RetrySafety::Idempotent,
                cancellation,
                attempt,
                || (self.jitter)(),
                on_retry,
            )
            .await;
        if let Err(error) = &result {
            tracing::debug!(
                provider,
                model = %model,
                kind = ?error.kind,
                retryable = error.retryable(),
                error = %error.message,
                "model request failed"
            );
        }
        result
    }
}

/// Waits for a stream's first item so a failure there can still be handled by
/// retrying or failing over, then returns an equivalent stream.
///
/// An error as the first item becomes the returned error. Nothing is consumed
/// beyond that item, so later errors stay in the stream.
pub(crate) async fn await_first_event(
    mut stream: ProviderStream,
) -> Result<ProviderStream, ProviderError> {
    match stream.next().await {
        None => Ok(Box::pin(stream::empty())),
        Some(Err(error)) => Err(error),
        Some(Ok(first)) => Ok(Box::pin(stream::once(future::ready(Ok(first))).chain(stream))),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::Instant;

    use super::*;
    use crate::{
        ProviderErrorKind, RateLimitSnapshot, RateLimitWindow, ScriptedProvider, StopReason,
        StreamEvent,
    };

    const BASE: Duration = Duration::from_millis(100);

    fn policy(max_attempts: u32) -> RetryPolicy {
        RetryPolicy::new(max_attempts, BASE, Duration::from_secs(10), None)
    }

    fn error(kind: ProviderErrorKind) -> ProviderError {
        ProviderError::new(kind, "scripted failure")
    }

    fn answer() -> Vec<StreamEvent> {
        vec![StreamEvent::TextDelta("ok".into()), StreamEvent::Done(StopReason::EndTurn)]
    }

    /// A decorator around `inner` with no jitter, so every delay is the base delay.
    fn retrying(inner: &Arc<ScriptedProvider>, max_attempts: u32) -> RetryingProvider {
        let provider: Arc<dyn ModelProvider> = inner.clone();
        RetryingProvider::new(provider, policy(max_attempts)).with_jitter(|| 0.0)
    }

    fn request() -> CompletionRequest {
        CompletionRequest::new("model-a", vec![])
    }

    async fn run(
        provider: &RetryingProvider,
    ) -> Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError> {
        Ok(provider.complete(request(), CancellationToken::new()).await?.collect().await)
    }

    #[tokio::test(start_paused = true)]
    async fn retries_request_failures_until_success() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push_error(error(ProviderErrorKind::Network));
        inner.push_error(error(ProviderErrorKind::Server));
        inner.push(answer());
        let provider = retrying(&inner, 4);
        let started = Instant::now();

        let events = run(&provider).await.unwrap();

        assert_eq!(events, answer().into_iter().map(Ok).collect::<Vec<_>>());
        assert_eq!(inner.requests(), 3);
        assert_eq!(started.elapsed(), BASE * 2);
        // Every attempt sends the same request.
        assert!(inner.request_log().iter().all(|request| request.model == "model-a"));
        assert_eq!(provider.id(), "scripted");
    }

    #[tokio::test(start_paused = true)]
    async fn retries_when_the_stream_fails_before_its_first_event() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push_stream(vec![Err(error(ProviderErrorKind::Server))]);
        inner.push(answer());
        let provider = retrying(&inner, 3);

        let events = run(&provider).await.unwrap();

        assert_eq!(events.len(), 2);
        assert!(events.iter().all(Result::is_ok));
        assert_eq!(inner.requests(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn never_replays_after_an_event_has_been_yielded() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push_stream(vec![
            Ok(StreamEvent::TextDelta("partial".into())),
            Err(error(ProviderErrorKind::Network)),
        ]);
        inner.push(answer());
        let provider = retrying(&inner, 3);
        let started = Instant::now();

        let events = run(&provider).await.unwrap();

        assert_eq!(events[0], Ok(StreamEvent::TextDelta("partial".into())));
        assert_eq!(events[1].as_ref().unwrap_err().kind, ProviderErrorKind::Network);
        assert_eq!(events.len(), 2);
        assert_eq!(inner.requests(), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn non_retryable_errors_are_returned_immediately() {
        for kind in [
            ProviderErrorKind::Authentication,
            ProviderErrorKind::InvalidRequest,
            ProviderErrorKind::Protocol,
            ProviderErrorKind::Cancelled,
        ] {
            let inner = Arc::new(ScriptedProvider::default());
            inner.push_error(error(kind));
            inner.push(answer());
            let provider = retrying(&inner, 3);

            assert_eq!(run(&provider).await.unwrap_err().kind, kind);
            assert_eq!(inner.requests(), 1, "{kind:?}");

            // The same holds when the error is the stream's first item.
            let inner = Arc::new(ScriptedProvider::default());
            inner.push_stream(vec![Err(error(kind))]);
            inner.push(answer());
            assert_eq!(run(&retrying(&inner, 3)).await.unwrap_err().kind, kind);
            assert_eq!(inner.requests(), 1, "{kind:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_the_attempt_limit_with_the_last_error() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push_error(error(ProviderErrorKind::Network));
        inner.push_error(error(ProviderErrorKind::Network));
        inner.push_error(ProviderError::new(ProviderErrorKind::Server, "last"));
        inner.push(answer());
        let provider = retrying(&inner, 3);

        let failure = run(&provider).await.unwrap_err();

        assert_eq!(failure.message, "last");
        assert_eq!(inner.requests(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn honours_retry_after_and_records_it() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push_error(
            error(ProviderErrorKind::RateLimited).with_retry_after(Duration::from_secs(5)),
        );
        inner.push(answer());
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let provider = retrying(&inner, 3).with_clock(move || now);
        let started = Instant::now();

        run(&provider).await.unwrap();

        assert_eq!(started.elapsed(), Duration::from_secs(5));
        assert_eq!(inner.requests(), 2);
        assert_eq!(
            provider.rate_limits().snapshot("scripted", "model-a").unwrap().retry_after,
            Some(Duration::from_secs(5))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_grows_with_jitter_and_respects_the_cap() {
        let inner = Arc::new(ScriptedProvider::default());
        for _ in 0..4 {
            inner.push_error(error(ProviderErrorKind::Server));
        }
        inner.push(answer());
        let provider: Arc<dyn ModelProvider> = inner.clone();
        let policy = RetryPolicy::new(5, BASE, Duration::from_millis(500), None);
        // Full jitter: each delay is three times the previous one, up to the cap.
        let provider = RetryingProvider::new(provider, policy).with_jitter(|| 1.0);
        let started = Instant::now();

        let _stream = provider.complete(request(), CancellationToken::new()).await.unwrap();

        assert_eq!(started.elapsed(), Duration::from_millis(300 + 500 + 500 + 500));
        assert_eq!(inner.requests(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_interrupts_backoff() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push_error(
            error(ProviderErrorKind::RateLimited).with_retry_after(Duration::from_secs(60)),
        );
        inner.push(answer());
        let provider = retrying(&inner, 3);
        let cancellation = CancellationToken::new();
        let started = Instant::now();
        let canceller = {
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                cancellation.cancel();
            })
        };

        let failure = match provider.complete(request(), cancellation).await {
            Err(error) => error,
            Ok(_) => panic!("a cancelled retry must not produce a stream"),
        };
        canceller.await.unwrap();

        assert_eq!(failure.kind, ProviderErrorKind::Cancelled);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert_eq!(inner.requests(), 1);
    }

    #[tokio::test]
    async fn cancelled_before_start_sends_nothing() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push(answer());
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let failure = match retrying(&inner, 3).complete(request(), cancellation).await {
            Err(error) => error,
            Ok(_) => panic!("a cancelled request must not produce a stream"),
        };

        assert_eq!(failure.kind, ProviderErrorKind::Cancelled);
        assert_eq!(inner.requests(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_an_announced_rate_limit_before_the_first_attempt() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let tracker = RateLimitTracker::new();
        let exhausted = |seconds: i64| RateLimitSnapshot {
            requests: Some(RateLimitWindow {
                limit: Some(50),
                remaining: Some(0),
                resets_at: Some(now + chrono::Duration::seconds(seconds)),
            }),
            ..RateLimitSnapshot::default()
        };
        tracker.record("scripted", "model-a", exhausted(2), now);

        let inner = Arc::new(ScriptedProvider::default());
        inner.push(answer());
        inner.push(answer());
        let provider =
            retrying(&inner, 3).with_rate_limits(tracker.clone()).with_clock(move || now);
        let started = Instant::now();
        run(&provider).await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(2));
        assert_eq!(inner.requests(), 1);

        // A reset beyond the policy's maximum delay is waited for only that long.
        tracker.record("scripted", "model-a", exhausted(3_600), now);
        let started = Instant::now();
        run(&provider).await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert_eq!(inner.requests(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_wait_is_cancellable_and_scoped_to_the_model() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let tracker = RateLimitTracker::new();
        tracker.record_retry_after("scripted", "model-a", Duration::from_secs(9), now);
        let inner = Arc::new(ScriptedProvider::default());
        inner.push(answer());
        let provider = retrying(&inner, 3).with_rate_limits(tracker).with_clock(move || now);

        // Another model is not held back.
        let started = Instant::now();
        let _stream = provider
            .complete(CompletionRequest::new("model-b", vec![]), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(started.elapsed(), Duration::ZERO);

        let cancellation = CancellationToken::new();
        let canceller = {
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                cancellation.cancel();
            })
        };
        let failure = match provider.complete(request(), cancellation).await {
            Err(error) => error,
            Ok(_) => panic!("a cancelled wait must not produce a stream"),
        };
        canceller.await.unwrap();
        assert_eq!(failure.kind, ProviderErrorKind::Cancelled);
        assert_eq!(inner.requests(), 1);
    }

    #[tokio::test]
    async fn empty_streams_pass_through() {
        let inner = Arc::new(ScriptedProvider::default());
        inner.push(Vec::new());
        assert!(run(&retrying(&inner, 3)).await.unwrap().is_empty());
        assert_eq!(inner.requests(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn overall_deadline_stops_retrying() {
        let inner = Arc::new(ScriptedProvider::default());
        for _ in 0..5 {
            inner.push_error(error(ProviderErrorKind::Server));
        }
        let provider: Arc<dyn ModelProvider> = inner.clone();
        let policy =
            RetryPolicy::new(10, BASE, Duration::from_secs(1), Some(Duration::from_millis(250)));
        let provider = RetryingProvider::new(provider, policy).with_jitter(|| 0.0);

        let failure = match provider.complete(request(), CancellationToken::new()).await {
            Err(error) => error,
            Ok(_) => panic!("every attempt was scripted to fail"),
        };

        assert_eq!(failure.kind, ProviderErrorKind::Server);
        // Attempts at 0 ms, 100 ms and 200 ms fit; a fourth would start at the deadline.
        assert_eq!(inner.requests(), 3);
    }
}
