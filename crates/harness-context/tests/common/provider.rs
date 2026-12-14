//! Offline model providers for compaction tests.

#![allow(dead_code)]

use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream, StopReason,
    StreamEvent,
};
use tokio_util::sync::CancellationToken;

/// What a [`RecordingProvider`] does for one request.
pub enum Reply {
    /// Stream these events, then end.
    Events(Vec<StreamEvent>),
    /// Fail before streaming.
    Error(ProviderError),
    /// Stream these events, then fail mid-stream.
    ErrorAfter(Vec<StreamEvent>, ProviderError),
    /// Stream these events, then never finish.
    Hang(Vec<StreamEvent>),
}

impl Reply {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Events(vec![
            StreamEvent::TextDelta(text.into()),
            StreamEvent::Done(StopReason::EndTurn),
        ])
    }

    pub fn server_error() -> Self {
        Self::Error(ProviderError::new(ProviderErrorKind::Server, "upstream overloaded"))
    }
}

/// A scripted provider that also keeps every request for inspection.
#[derive(Default)]
pub struct RecordingProvider {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl RecordingProvider {
    pub fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self { replies: Mutex::new(replies.into_iter().collect()), requests: Mutex::default() }
    }

    pub fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// The user-turn text of request `index`.
    pub fn prompt(&self, index: usize) -> String {
        self.requests.lock().unwrap()[index].messages[1].text()
    }
}

#[async_trait]
impl ModelProvider for RecordingProvider {
    fn id(&self) -> &str {
        "recording"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        _cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.requests.lock().unwrap().push(request);
        let reply = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
            Reply::Error(ProviderError::new(ProviderErrorKind::Protocol, "no reply scripted"))
        });
        match reply {
            Reply::Events(events) => Ok(Box::pin(stream::iter(events.into_iter().map(Ok)))),
            Reply::Error(error) => Err(error),
            Reply::ErrorAfter(events, error) => Ok(Box::pin(
                stream::iter(events.into_iter().map(Ok)).chain(stream::iter([Err(error)])),
            )),
            Reply::Hang(events) => {
                Ok(Box::pin(stream::iter(events.into_iter().map(Ok)).chain(stream::pending())))
            }
        }
    }
}
