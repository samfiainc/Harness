use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use futures::stream;
use harness_core::Usage;
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream, StopReason,
    StreamEvent,
};

/// The items of one scripted stream, or the error `complete` itself returns.
type ScriptedResponse = Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError>;

/// A deterministic provider used for tests, examples, and offline development.
#[derive(Debug, Default)]
pub struct ScriptedProvider {
    responses: Mutex<VecDeque<ScriptedResponse>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl ScriptedProvider {
    #[must_use]
    pub fn new(responses: impl IntoIterator<Item = Vec<StreamEvent>>) -> Self {
        Self {
            responses: Mutex::new(
                responses
                    .into_iter()
                    .map(|events| Ok(events.into_iter().map(Ok).collect()))
                    .collect(),
            ),
            requests: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::new([vec![
            StreamEvent::TextDelta(text.into()),
            StreamEvent::Done(StopReason::EndTurn),
        ]])
    }

    pub fn push(&self, events: Vec<StreamEvent>) {
        self.push_stream(events.into_iter().map(Ok).collect());
    }

    /// Queues a stream whose items may include errors, to script a failure
    /// that happens after `complete` has returned.
    pub fn push_stream(&self, items: Vec<Result<StreamEvent, ProviderError>>) {
        self.responses.lock().expect("scripted provider lock poisoned").push_back(Ok(items));
    }

    pub fn push_error(&self, error: ProviderError) {
        self.responses.lock().expect("scripted provider lock poisoned").push_back(Err(error));
    }

    #[must_use]
    pub fn requests(&self) -> usize {
        self.requests.lock().expect("scripted provider lock poisoned").len()
    }

    /// Every request received so far, oldest first.
    #[must_use]
    pub fn request_log(&self) -> Vec<CompletionRequest> {
        self.requests.lock().expect("scripted provider lock poisoned").clone()
    }
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    fn id(&self) -> &str {
        "scripted"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        self.requests.lock().expect("scripted provider lock poisoned").push(request);
        let response = self
            .responses
            .lock()
            .expect("scripted provider lock poisoned")
            .pop_front()
            .unwrap_or_else(|| {
                Err(ProviderError::new(
                    ProviderErrorKind::Protocol,
                    "scripted provider has no response remaining",
                ))
            })?;
        Ok(Box::pin(stream::iter(response)))
    }
}

/// Convenience events for a complete usage-bearing text response.
#[must_use]
pub fn text_response(text: impl Into<String>, usage: Usage) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.into()),
        StreamEvent::Usage(usage),
        StreamEvent::Done(StopReason::EndTurn),
    ]
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;

    #[tokio::test]
    async fn records_requests_and_replays_scripted_events() {
        let provider = ScriptedProvider::text("done");
        let request = CompletionRequest::new("test", vec![]);
        let mut stream = provider.complete(request, CancellationToken::new()).await.unwrap();
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first, StreamEvent::TextDelta("done".into()));
        assert_eq!(provider.requests(), 1);
    }

    #[tokio::test]
    async fn scripted_streams_can_fail_part_way_and_requests_are_logged() {
        let provider = ScriptedProvider::default();
        provider.push_stream(vec![
            Ok(StreamEvent::TextDelta("partial".into())),
            Err(ProviderError::new(ProviderErrorKind::Network, "reset")),
        ]);
        let stream = provider
            .complete(CompletionRequest::new("model-a", vec![]), CancellationToken::new())
            .await
            .unwrap();
        let items = stream.collect::<Vec<_>>().await;
        assert_eq!(items[0], Ok(StreamEvent::TextDelta("partial".into())));
        assert_eq!(items[1].as_ref().unwrap_err().kind, ProviderErrorKind::Network);
        assert_eq!(provider.request_log()[0].model, "model-a");
    }

    #[tokio::test]
    async fn cancellation_prevents_consuming_a_response() {
        let provider = ScriptedProvider::text("not used");
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let error =
            match provider.complete(CompletionRequest::new("test", vec![]), cancellation).await {
                Err(error) => error,
                Ok(_) => panic!("cancelled completion unexpectedly succeeded"),
            };
        assert_eq!(error.kind, ProviderErrorKind::Cancelled);
        assert_eq!(provider.requests(), 0);
        provider.push(vec![StreamEvent::Done(StopReason::EndTurn)]);
    }
}
