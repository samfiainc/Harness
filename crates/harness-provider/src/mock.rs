use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use harness_core::Usage;
use serde_json::Value;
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
    /// Provider state for the response at the same queue position.
    states: Mutex<VecDeque<Option<Value>>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl ScriptedProvider {
    #[must_use]
    pub fn new(responses: impl IntoIterator<Item = Vec<StreamEvent>>) -> Self {
        let responses = responses
            .into_iter()
            .map(|events| Ok(events.into_iter().map(Ok).collect()))
            .collect::<VecDeque<ScriptedResponse>>();
        Self {
            states: Mutex::new(responses.iter().map(|_| None).collect()),
            responses: Mutex::new(responses),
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
        self.enqueue(Ok(items), None);
    }

    /// Queues a response that also leaves `state` in the request's
    /// [`ProviderStateSink`](crate::ProviderStateSink), as an adapter does
    /// for a turn with reasoning: just before the stream yields `Done`.
    pub fn push_with_provider_state(&self, events: Vec<StreamEvent>, state: Value) {
        self.enqueue(Ok(events.into_iter().map(Ok).collect()), Some(state));
    }

    pub fn push_error(&self, error: ProviderError) {
        self.enqueue(Err(error), None);
    }

    fn enqueue(&self, response: ScriptedResponse, state: Option<Value>) {
        // Both queues change under the first lock so they stay aligned.
        let mut responses = self.responses.lock().expect("scripted provider lock poisoned");
        self.states.lock().expect("scripted provider lock poisoned").push_back(state);
        responses.push_back(response);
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
        let sink = request.provider_state.clone();
        self.requests.lock().expect("scripted provider lock poisoned").push(request);
        let (response, state) = {
            let mut responses = self.responses.lock().expect("scripted provider lock poisoned");
            let state =
                self.states.lock().expect("scripted provider lock poisoned").pop_front().flatten();
            (responses.pop_front(), state)
        };
        let response = response.unwrap_or_else(|| {
            Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "scripted provider has no response remaining",
            ))
        })?;
        let mut pending = state.zip(sink);
        Ok(Box::pin(stream::iter(response).inspect(move |item| {
            if matches!(item, Ok(StreamEvent::Done(_)))
                && let Some((state, sink)) = pending.take()
            {
                sink.set(state);
            }
        })))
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
    use super::*;

    #[tokio::test]
    async fn scripted_provider_state_reaches_the_sink_with_done() {
        use serde_json::json;

        use crate::ProviderStateSink;

        let provider = ScriptedProvider::text("first");
        provider.push_with_provider_state(
            vec![StreamEvent::TextDelta("second".into()), StreamEvent::Done(StopReason::EndTurn)],
            json!({"scripted": 1}),
        );
        provider.push_with_provider_state(
            vec![StreamEvent::TextDelta("cut off".into())],
            json!({"scripted": 2}),
        );
        let sink = ProviderStateSink::new();
        let request = || CompletionRequest::new("test", vec![]).with_provider_state(sink.clone());
        let token = CancellationToken::new;

        // A response scripted without state leaves the sink empty.
        provider.complete(request(), token()).await.unwrap().collect::<Vec<_>>().await;
        assert_eq!(sink.take(), None);

        let mut stream = provider.complete(request(), token()).await.unwrap();
        stream.next().await.unwrap().unwrap();
        // Not before `Done`.
        assert_eq!(sink.take(), None);
        stream.next().await.unwrap().unwrap();
        assert_eq!(sink.take(), Some(json!({"scripted": 1})));

        // A stream that never reaches `Done` delivers no state.
        provider.complete(request(), token()).await.unwrap().collect::<Vec<_>>().await;
        assert_eq!(sink.take(), None);

        // Without a sink the state is simply not delivered.
        provider.push_with_provider_state(
            vec![StreamEvent::Done(StopReason::EndTurn)],
            json!({"scripted": 3}),
        );
        let request = CompletionRequest::new("test", vec![]);
        provider
            .complete(request, CancellationToken::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
    }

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
