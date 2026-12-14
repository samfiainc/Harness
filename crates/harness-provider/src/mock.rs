use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use futures::stream;
use harness_core::Usage;
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream, StopReason,
    StreamEvent,
};

/// A deterministic provider used for tests, examples, and offline development.
#[derive(Debug, Default)]
pub struct ScriptedProvider {
    responses: Mutex<VecDeque<Result<Vec<StreamEvent>, ProviderError>>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl ScriptedProvider {
    #[must_use]
    pub fn new(responses: impl IntoIterator<Item = Vec<StreamEvent>>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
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
        self.responses.lock().expect("scripted provider lock poisoned").push_back(Ok(events));
    }

    pub fn push_error(&self, error: ProviderError) {
        self.responses.lock().expect("scripted provider lock poisoned").push_back(Err(error));
    }

    #[must_use]
    pub fn requests(&self) -> usize {
        self.requests.lock().expect("scripted provider lock poisoned").len()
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
        Ok(Box::pin(stream::iter(response.into_iter().map(Ok))))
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
