//! Opaque provider continuation state.
//!
//! Some providers return data with an assistant turn that must be sent back
//! unmodified with the next request: Anthropic thinking blocks and their
//! signatures, OpenAI Responses reasoning items, Gemini thought signatures.
//! The adapters collect that data while they stream and read it again from
//! [`Message::metadata`] when the message comes back in a request. See
//! `docs/REASONING_STATE.md` in this crate for the design.

use std::sync::{Arc, Mutex, PoisonError};

use harness_core::Message;
use serde_json::{Map, Value};

/// Most bytes of serialized state kept for one assistant message.
///
/// Reasoning state is normally a few kilobytes. A value beyond this bound is
/// dropped, which costs the model that turn's reasoning and nothing else,
/// instead of growing every later request and the session store without limit.
pub const MAX_PROVIDER_STATE_BYTES: usize = 4 * 1024 * 1024;

/// Where an adapter leaves the continuation state of the turn it streamed.
///
/// [`StreamEvent`](crate::StreamEvent) cannot carry the state, so it travels
/// out of band. Put a sink in
/// [`CompletionRequest::provider_state`](crate::CompletionRequest::provider_state),
/// drain the stream, and when it has yielded
/// [`StreamEvent::Done`](crate::StreamEvent::Done) call [`Self::attach`] on the
/// assistant message built from the stream:
///
/// ```
/// use harness_core::Message;
/// use harness_provider::{CompletionRequest, ProviderStateSink};
///
/// let sink = ProviderStateSink::new();
/// let mut request = CompletionRequest::new("claude-opus-5-5", vec![Message::user("hi")]);
/// request.provider_state = Some(sink.clone());
/// // ... provider.complete(request, cancellation), drain the stream ...
/// let mut assistant = Message::assistant("hello");
/// sink.attach(&mut assistant);
/// ```
///
/// The state is written once, immediately before `Done`. A stream that fails
/// or is cancelled leaves the sink empty. Clones share one slot, which is why
/// the retry and failover wrappers need no special handling.
#[derive(Clone, Debug, Default)]
pub struct ProviderStateSink {
    slot: Arc<Mutex<Option<Value>>>,
}

impl ProviderStateSink {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores the state of the turn that is about to finish.
    ///
    /// Adapters call this; it is public so that test doubles and providers
    /// implemented outside this crate can do the same. State larger than
    /// [`MAX_PROVIDER_STATE_BYTES`] is discarded.
    pub fn set(&self, state: Value) {
        let state = bounded(state);
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }

    /// Removes and returns the state, leaving the sink ready for another turn.
    #[must_use]
    pub fn take(&self) -> Option<Value> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// Moves the state into `message.metadata` under
    /// [`Message::PROVIDER_STATE_KEY`]; returns whether there was any.
    pub fn attach(&self, message: &mut Message) -> bool {
        match self.take() {
            Some(state) => {
                message.set_provider_state(state);
                true
            }
            None => false,
        }
    }
}

fn bounded(state: Value) -> Option<Value> {
    if state.is_null() {
        return None;
    }
    // Serializing a `Value` cannot fail; an error would only mean there is
    // nothing worth keeping.
    let size = serde_json::to_vec(&state).map_or(usize::MAX, |bytes| bytes.len());
    if size > MAX_PROVIDER_STATE_BYTES {
        tracing::warn!(
            size,
            limit = MAX_PROVIDER_STATE_BYTES,
            "provider continuation state exceeds the size limit; the model will continue without it"
        );
        return None;
    }
    Some(state)
}

/// Wraps one API's state as `{api: state}`, the shape stored in a message.
#[allow(dead_code, reason = "used by the adapters that follow")]
pub(crate) fn wrap(api: &str, state: Value) -> Value {
    let mut object = Map::with_capacity(1);
    object.insert(api.to_owned(), state);
    Value::Object(object)
}

/// The state `api` stored with `message`, if any.
#[allow(dead_code, reason = "used by the adapters that follow")]
pub(crate) fn for_api<'a>(message: &'a Message, api: &str) -> Option<&'a Value> {
    message.provider_state()?.get(api).filter(|state| !state.is_null())
}

/// Removes continuation state from every message.
///
/// Use it when a transcript was rewritten in a way that invalidates the state
/// (see the crate README), or before sending a session to a party that should
/// not receive opaque provider data. Returns how many messages carried state.
pub fn strip_provider_state(messages: &mut [Message]) -> usize {
    messages.iter_mut().filter_map(Message::clear_provider_state).count()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn sink_hands_state_over_once_and_clones_share_the_slot() {
        let sink = ProviderStateSink::new();
        assert_eq!(sink.take(), None);
        let writer = sink.clone();
        writer.set(json!({"anthropic": {"content": []}}));

        let mut message = Message::assistant("answer");
        assert!(sink.attach(&mut message));
        assert_eq!(message.provider_state(), Some(&json!({"anthropic": {"content": []}})));
        // Taken exactly once.
        assert!(!sink.attach(&mut message));
        assert_eq!(writer.take(), None);
    }

    #[test]
    fn null_and_oversized_state_is_not_kept() {
        let sink = ProviderStateSink::new();
        sink.set(json!({"old": true}));
        sink.set(Value::Null);
        assert_eq!(sink.take(), None);

        sink.set(json!({"blob": "x".repeat(MAX_PROVIDER_STATE_BYTES)}));
        assert_eq!(sink.take(), None);
        sink.set(json!({"blob": "x".repeat(1024)}));
        assert!(sink.take().is_some());
    }

    #[test]
    fn state_is_read_per_api_and_stripped_in_bulk() {
        let mut messages = vec![
            Message::user("question"),
            Message::assistant("answer")
                .with_provider_state(wrap("anthropic", json!({"content": [1]}))),
            Message::assistant("other").with_provider_state(json!({"gemini": null})),
        ];
        assert_eq!(for_api(&messages[1], "anthropic"), Some(&json!({"content": [1]})));
        assert_eq!(for_api(&messages[1], "gemini"), None);
        assert_eq!(for_api(&messages[2], "gemini"), None);
        assert_eq!(for_api(&messages[0], "anthropic"), None);

        assert_eq!(strip_provider_state(&mut messages), 2);
        assert!(messages.iter().all(|message| message.provider_state().is_none()));
        assert_eq!(strip_provider_state(&mut messages), 0);
    }
}
