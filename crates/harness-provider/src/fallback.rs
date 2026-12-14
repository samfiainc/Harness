//! Failover across an ordered list of providers.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderStream, retrying::await_first_event,
};

type FailoverPredicate = Arc<dyn Fn(&ProviderError) -> bool + Send + Sync>;

/// One provider in a [`FallbackProvider`] chain.
#[derive(Clone)]
pub struct FallbackTarget {
    provider: Arc<dyn ModelProvider>,
    model: Option<String>,
}

impl FallbackTarget {
    /// A target that receives the request's model name unchanged.
    #[must_use]
    pub fn new(provider: Arc<dyn ModelProvider>) -> Self {
        Self { provider, model: None }
    }

    /// Sends `model` to this target instead of the request's model.
    ///
    /// Providers name their models differently, so every target after the
    /// first normally needs this.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    #[must_use]
    pub fn provider(&self) -> &Arc<dyn ModelProvider> {
        &self.provider
    }

    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
}

/// Tries providers in order until one starts answering.
///
/// A request moves to the next target only when the current one fails with a
/// retryable error ([`ProviderError::retryable`]: network failure, rate limit,
/// or server error) before its first stream event. Once a target has produced
/// an event its stream is returned as is; a later error is the caller's to
/// handle, because another provider would start the answer over and duplicate
/// what was already delivered. Errors that another provider would not fix by
/// being asked the same thing, such as an invalid request or a refusal, are
/// returned immediately.
///
/// When every target fails, the last error is returned with a summary of the
/// earlier failures appended to its message.
///
/// To retry each provider before moving on, wrap the targets in
/// [`crate::RetryingProvider`]; to retry the whole chain, wrap this provider.
pub struct FallbackProvider {
    targets: Vec<FallbackTarget>,
    should_fail_over: FailoverPredicate,
}

impl FallbackProvider {
    /// Creates a chain from targets in priority order.
    pub fn new(targets: impl IntoIterator<Item = FallbackTarget>) -> Result<Self, ProviderError> {
        let targets = targets.into_iter().collect::<Vec<_>>();
        if targets.is_empty() {
            return Err(ProviderError::new(
                crate::ProviderErrorKind::InvalidRequest,
                "a fallback provider needs at least one target",
            ));
        }
        Ok(Self { targets, should_fail_over: Arc::new(ProviderError::retryable) })
    }

    /// Replaces the rule that decides whether an error moves to the next target.
    ///
    /// The default fails over on retryable errors. A deployment that treats a
    /// misconfigured primary as unavailable can also fail over on
    /// authentication errors. Cancellation never fails over.
    #[must_use]
    pub fn with_failover_on(
        mut self,
        predicate: impl Fn(&ProviderError) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.should_fail_over = Arc::new(predicate);
        self
    }

    #[must_use]
    pub fn targets(&self) -> &[FallbackTarget] {
        &self.targets
    }
}

#[async_trait]
impl ModelProvider for FallbackProvider {
    /// The primary target's provider ID.
    fn id(&self) -> &str {
        // `new` guarantees at least one target.
        self.targets.first().map_or("fallback", |target| target.provider.id())
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let mut failures: Vec<String> = Vec::new();
        let last = self.targets.len() - 1;
        for (position, target) in self.targets.iter().enumerate() {
            if cancellation.is_cancelled() {
                return Err(ProviderError::cancelled());
            }
            let mut attempt = request.clone();
            if let Some(model) = &target.model {
                attempt.model.clone_from(model);
            }
            let provider = target.provider.id();
            let model = attempt.model.clone();
            let result = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                result = async {
                    let stream = target.provider.complete(attempt, cancellation.clone()).await?;
                    await_first_event(stream).await
                } => result,
            };
            let error = match result {
                Ok(stream) => {
                    if position > 0 {
                        tracing::info!(provider, model = %model, "fallback provider answered");
                    }
                    return Ok(stream);
                }
                Err(error) => error,
            };
            let cancelled = error.kind == crate::ProviderErrorKind::Cancelled;
            if position == last || cancelled || !(self.should_fail_over)(&error) {
                return Err(with_earlier_failures(error, &failures));
            }
            tracing::warn!(
                provider,
                model = %model,
                kind = ?error.kind,
                error = %error.message,
                next = self.targets[position + 1].provider.id(),
                "provider unavailable before any output; failing over"
            );
            failures.push(format!("{provider}/{model}: {error}"));
        }
        // The loop returns on its last iteration; an empty chain cannot be built.
        Err(ProviderError::new(
            crate::ProviderErrorKind::InvalidRequest,
            "fallback provider has no targets",
        ))
    }
}

/// Longest failure summary appended to an error message.
const MAX_FAILURE_SUMMARY_CHARS: usize = 2_048;

fn with_earlier_failures(mut error: ProviderError, failures: &[String]) -> ProviderError {
    if !failures.is_empty() {
        let summary =
            failures.join("; ").chars().take(MAX_FAILURE_SUMMARY_CHARS).collect::<String>();
        error.message = format!("{} (earlier providers failed: {summary})", error.message);
    }
    error
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;
    use crate::{ProviderErrorKind, ScriptedProvider, StreamEvent};

    fn error(kind: ProviderErrorKind, message: &str) -> ProviderError {
        ProviderError::new(kind, message)
    }

    fn chain(providers: &[&Arc<ScriptedProvider>]) -> FallbackProvider {
        FallbackProvider::new(providers.iter().enumerate().map(|(index, provider)| {
            let provider: Arc<dyn ModelProvider> = Arc::clone(provider) as _;
            let target = FallbackTarget::new(provider);
            if index == 0 { target } else { target.with_model(format!("backup-{index}")) }
        }))
        .unwrap()
    }

    async fn run(
        provider: &FallbackProvider,
    ) -> Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError> {
        let request = CompletionRequest::new("primary-model", vec![]);
        Ok(provider.complete(request, CancellationToken::new()).await?.collect().await)
    }

    fn text(events: &[Result<StreamEvent, ProviderError>]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                Ok(StreamEvent::TextDelta(text)) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn healthy_primary_is_the_only_provider_called() {
        let primary = Arc::new(ScriptedProvider::text("primary"));
        let backup = Arc::new(ScriptedProvider::text("backup"));
        let provider = chain(&[&primary, &backup]);

        assert_eq!(text(&run(&provider).await.unwrap()), "primary");
        assert_eq!(primary.requests(), 1);
        assert_eq!(backup.requests(), 0);
        assert_eq!(primary.request_log()[0].model, "primary-model");
        assert_eq!(provider.id(), "scripted");
        assert_eq!(provider.targets().len(), 2);
        assert_eq!(provider.targets()[1].model(), Some("backup-1"));
    }

    #[tokio::test]
    async fn fails_over_on_each_retryable_kind_with_the_target_model() {
        for kind in
            [ProviderErrorKind::Network, ProviderErrorKind::RateLimited, ProviderErrorKind::Server]
        {
            let primary = Arc::new(ScriptedProvider::default());
            primary.push_error(error(kind, "down"));
            let backup = Arc::new(ScriptedProvider::text("backup"));
            let provider = chain(&[&primary, &backup]);

            assert_eq!(text(&run(&provider).await.unwrap()), "backup", "{kind:?}");
            assert_eq!(backup.request_log()[0].model, "backup-1");
        }
    }

    #[tokio::test]
    async fn fails_over_when_the_first_stream_item_is_an_error() {
        let primary = Arc::new(ScriptedProvider::default());
        primary.push_stream(vec![Err(error(ProviderErrorKind::Server, "overloaded"))]);
        let backup = Arc::new(ScriptedProvider::text("backup"));

        assert_eq!(text(&run(&chain(&[&primary, &backup])).await.unwrap()), "backup");
    }

    #[tokio::test]
    async fn never_fails_over_after_partial_output() {
        let primary = Arc::new(ScriptedProvider::default());
        primary.push_stream(vec![
            Ok(StreamEvent::TextDelta("partial".into())),
            Err(error(ProviderErrorKind::Network, "reset")),
        ]);
        let backup = Arc::new(ScriptedProvider::text("backup"));

        let events = run(&chain(&[&primary, &backup])).await.unwrap();

        assert_eq!(text(&events), "partial");
        assert_eq!(events[1].as_ref().unwrap_err().kind, ProviderErrorKind::Network);
        assert_eq!(backup.requests(), 0);
    }

    #[tokio::test]
    async fn non_retryable_errors_do_not_fail_over() {
        for kind in [
            ProviderErrorKind::InvalidRequest,
            ProviderErrorKind::Authentication,
            ProviderErrorKind::Protocol,
            ProviderErrorKind::Cancelled,
        ] {
            let primary = Arc::new(ScriptedProvider::default());
            primary.push_error(error(kind, "no"));
            let backup = Arc::new(ScriptedProvider::text("backup"));

            let failure = run(&chain(&[&primary, &backup])).await.unwrap_err();

            assert_eq!(failure.kind, kind);
            assert_eq!(failure.message, "no");
            assert_eq!(backup.requests(), 0, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn exhausting_the_chain_returns_the_last_error_with_history() {
        let primary = Arc::new(ScriptedProvider::default());
        primary.push_error(error(ProviderErrorKind::Server, "first down"));
        let second = Arc::new(ScriptedProvider::default());
        second.push_error(error(ProviderErrorKind::RateLimited, "second limited"));
        let third = Arc::new(ScriptedProvider::default());
        third.push_error(
            error(ProviderErrorKind::Network, "third unreachable")
                .with_retry_after(std::time::Duration::from_secs(3)),
        );

        let failure = run(&chain(&[&primary, &second, &third])).await.unwrap_err();

        assert_eq!(failure.kind, ProviderErrorKind::Network);
        assert_eq!(failure.retry_after, Some(std::time::Duration::from_secs(3)));
        assert_eq!(
            failure.message,
            "third unreachable (earlier providers failed: \
             scripted/primary-model: Server: first down; \
             scripted/backup-1: RateLimited: second limited)"
        );
        assert_eq!((primary.requests(), second.requests(), third.requests()), (1, 1, 1));
    }

    #[tokio::test]
    async fn custom_predicate_can_fail_over_on_authentication_but_not_cancellation() {
        let fail_over_always = |_: &ProviderError| true;

        let primary = Arc::new(ScriptedProvider::default());
        primary.push_error(error(ProviderErrorKind::Authentication, "bad key"));
        let backup = Arc::new(ScriptedProvider::text("backup"));
        let provider = chain(&[&primary, &backup]).with_failover_on(fail_over_always);
        assert_eq!(text(&run(&provider).await.unwrap()), "backup");

        let primary = Arc::new(ScriptedProvider::default());
        primary.push_error(ProviderError::cancelled());
        let backup = Arc::new(ScriptedProvider::text("backup"));
        let provider = chain(&[&primary, &backup]).with_failover_on(fail_over_always);
        assert_eq!(run(&provider).await.unwrap_err().kind, ProviderErrorKind::Cancelled);
        assert_eq!(backup.requests(), 0);
    }

    #[tokio::test]
    async fn cancellation_before_start_calls_no_provider() {
        let primary = Arc::new(ScriptedProvider::text("primary"));
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let request = CompletionRequest::new("primary-model", vec![]);

        let failure = match chain(&[&primary]).complete(request, cancellation).await {
            Err(error) => error,
            Ok(_) => panic!("a cancelled request must not produce a stream"),
        };

        assert_eq!(failure.kind, ProviderErrorKind::Cancelled);
        assert_eq!(primary.requests(), 0);
    }

    #[tokio::test]
    async fn single_target_returns_its_error_unchanged_and_empty_chain_is_rejected() {
        let only = Arc::new(ScriptedProvider::default());
        only.push_error(error(ProviderErrorKind::Server, "down"));
        assert_eq!(run(&chain(&[&only])).await.unwrap_err().message, "down");

        let failure = match FallbackProvider::new([]) {
            Err(error) => error,
            Ok(_) => panic!("an empty chain must be rejected"),
        };
        assert_eq!(failure.kind, ProviderErrorKind::InvalidRequest);
    }
}
