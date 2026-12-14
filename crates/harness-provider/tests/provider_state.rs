//! Provider continuation state through the retry and failover decorators.

use std::sync::Arc;

use futures::StreamExt;
use harness_core::Message;
use harness_provider::{
    CompletionRequest, FallbackProvider, FallbackTarget, ModelProvider, ProviderError,
    ProviderErrorKind, ProviderStateSink, RetryPolicy, RetryingProvider, ScriptedProvider,
    StopReason, StreamEvent, strip_provider_state,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn answer(text: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(text.into()), StreamEvent::Done(StopReason::EndTurn)]
}

async fn run(provider: &dyn ModelProvider, sink: &ProviderStateSink) -> Message {
    let request = CompletionRequest::new("model", vec![Message::user("hi")])
        .with_provider_state(sink.clone());
    let mut stream = provider.complete(request, CancellationToken::new()).await.unwrap();
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        if let StreamEvent::TextDelta(delta) = event.unwrap() {
            text.push_str(&delta);
        }
    }
    let mut message = Message::assistant(text);
    sink.attach(&mut message);
    message
}

#[tokio::test(start_paused = true)]
async fn state_survives_a_retried_attempt() {
    let scripted = Arc::new(ScriptedProvider::default());
    scripted.push_error(ProviderError::new(ProviderErrorKind::Server, "overloaded"));
    scripted.push_with_provider_state(answer("ok"), json!({"scripted": {"turn": 1}}));
    let provider = RetryingProvider::new(scripted.clone(), RetryPolicy::default());

    let sink = ProviderStateSink::new();
    let message = run(&provider, &sink).await;
    assert_eq!(scripted.requests(), 2);
    assert_eq!(message.text(), "ok");
    assert_eq!(message.provider_state(), Some(&json!({"scripted": {"turn": 1}})));
    // Every attempt was handed the same sink.
    assert!(scripted.request_log().iter().all(|request| request.provider_state.is_some()));
}

#[tokio::test]
async fn state_comes_from_the_target_that_answered() {
    let primary = Arc::new(ScriptedProvider::default());
    primary.push_error(ProviderError::new(ProviderErrorKind::Network, "connection reset"));
    let secondary = Arc::new(ScriptedProvider::default());
    secondary.push_with_provider_state(answer("from fallback"), json!({"secondary": true}));
    let provider = FallbackProvider::new([
        FallbackTarget::new(primary.clone()),
        FallbackTarget::new(secondary.clone()).with_model("other-model"),
    ])
    .unwrap();

    let sink = ProviderStateSink::new();
    let message = run(&provider, &sink).await;
    assert_eq!(message.text(), "from fallback");
    assert_eq!(message.provider_state(), Some(&json!({"secondary": true})));
}

#[tokio::test]
async fn a_failed_turn_leaves_nothing_behind_for_the_next_one() {
    let scripted = ScriptedProvider::default();
    scripted.push_stream(vec![
        Ok(StreamEvent::TextDelta("partial".into())),
        Err(ProviderError::new(ProviderErrorKind::Network, "stream interrupted")),
    ]);
    scripted.push(answer("clean"));

    let sink = ProviderStateSink::new();
    let request = CompletionRequest::new("model", vec![Message::user("hi")])
        .with_provider_state(sink.clone());
    let events = scripted
        .complete(request, CancellationToken::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(events.last().unwrap().is_err());
    assert_eq!(sink.take(), None);

    let message = run(&scripted, &sink).await;
    assert_eq!(message.provider_state(), None);
}

#[test]
fn stripping_state_restores_plain_messages() {
    let mut messages = vec![
        Message::user("hi"),
        Message::assistant("hello").with_provider_state(json!({"anthropic": {"content": []}})),
    ];
    assert_eq!(strip_provider_state(&mut messages), 1);
    assert!(messages[1].metadata.is_null());
}
