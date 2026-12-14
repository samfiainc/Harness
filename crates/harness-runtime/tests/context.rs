//! Context-window management inside the agent loop.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use futures::stream;
use harness_context::SUMMARY_SYSTEM_PROMPT;
use harness_core::{EventKind, Role, RuntimeConfig, Usage};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream,
    text_response,
};
use harness_runtime::{
    Agent, ContextSettings, MemoryStore, RuntimeError, SessionStore, context_view,
    is_compaction_marker,
};
use harness_tools::ToolRegistry;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

/// A context window small enough that a handful of long replies fills it.
const WINDOW: u64 = 4_000;
const MAX_OUTPUT: u64 = 400;

fn long_reply(turn: usize) -> String {
    format!("reply {turn}: {}", "the quick brown fox jumps over the lazy dog. ".repeat(60))
}

/// Answers ordinary requests with long replies and summariser requests with a
/// summary, recording both.
#[derive(Default)]
struct Model {
    requests: Mutex<Vec<CompletionRequest>>,
    summaries: AtomicUsize,
    turns: AtomicUsize,
    /// Reject this many ordinary requests as too large before answering.
    overflows: Mutex<usize>,
}

impl Model {
    fn ordinary_requests(&self) -> Vec<CompletionRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| !is_summariser(request))
            .cloned()
            .collect()
    }
}

fn is_summariser(request: &CompletionRequest) -> bool {
    request.messages.first().is_some_and(|message| message.text() == SUMMARY_SYSTEM_PROMPT)
}

#[async_trait]
impl ModelProvider for Model {
    fn id(&self) -> &str {
        "model"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let summariser = is_summariser(&request);
        self.requests.lock().unwrap().push(request);
        let events = if summariser {
            self.summaries.fetch_add(1, Ordering::SeqCst);
            text_response(
                "<summary>\n## 1. User goals\nKeep talking about foxes.\n</summary>",
                Usage { input_tokens: 900, output_tokens: 30, ..Usage::default() },
            )
        } else {
            let rejected = {
                let mut overflows = self.overflows.lock().unwrap();
                let rejected = *overflows > 0;
                *overflows = overflows.saturating_sub(1);
                rejected
            };
            if rejected {
                return Err(ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "invalid_request_error: prompt is too long: 213462 tokens > 200000 maximum",
                ));
            }
            let turn = self.turns.fetch_add(1, Ordering::SeqCst);
            text_response(
                long_reply(turn),
                Usage { input_tokens: 10, output_tokens: 5, ..Usage::default() },
            )
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

fn managed_agent(model: Arc<Model>, store: Arc<MemoryStore>) -> Agent {
    Agent::new(model, store, ToolRegistry::new(), RuntimeConfig::default())
        .with_context(ContextSettings::for_window(WINDOW, MAX_OUTPUT))
}

#[tokio::test]
async fn long_sessions_are_compacted_and_the_transcript_stays_complete() {
    let temp = tempdir().unwrap();
    let model = Arc::new(Model::default());
    let store = Arc::new(MemoryStore::new());
    let agent = managed_agent(model.clone(), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let mut compacted_at = None;
    let mut summariser_usage_seen = false;
    for turn in 0..12 {
        let report = agent
            .run(&mut session, format!("question {turn}"), CancellationToken::new())
            .await
            .unwrap();
        if model.summaries.load(Ordering::SeqCst) > 0 && compacted_at.is_none() {
            compacted_at = Some(turn);
            summariser_usage_seen = report.usage.input_tokens >= 900;
        }
    }
    let compacted_at = compacted_at.expect("twelve long turns overflow a 4k window");
    assert!(compacted_at > 0, "the first turn fits");
    assert!(summariser_usage_seen, "summariser tokens are billed to the run that compacted");

    // The transcript is append-only: every question and reply is still there.
    let questions = session
        .messages
        .iter()
        .filter(|message| message.role == Role::User && message.text().starts_with("question"))
        .count();
    assert_eq!(questions, 12);
    assert!(session.messages.iter().any(is_compaction_marker));

    // The model, however, is sent a bounded view that starts from a summary.
    let last = model.ordinary_requests().pop().unwrap();
    assert_eq!(last.messages[0].role, Role::System);
    assert!(last.messages[1].text().contains("Keep talking about foxes."));
    assert!(last.messages.len() < session.messages.len());
    assert_eq!(last.messages.last().unwrap().text(), "question 11");
    for request in model.ordinary_requests() {
        let size: usize = request.messages.iter().map(|message| message.text().len()).sum();
        assert!(size < (WINDOW as usize) * 4, "no request may exceed the window: {size} bytes");
    }

    let events = store.events(session.id).await.unwrap();
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Warning { message } if message.starts_with("context compacted")
    )));
    assert_eq!(store.load(session.id).await.unwrap(), session);
}

#[tokio::test]
async fn a_resumed_session_continues_from_its_last_compaction() {
    let temp = tempdir().unwrap();
    let model = Arc::new(Model::default());
    let store = Arc::new(MemoryStore::new());
    let agent = managed_agent(model.clone(), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let mut turn = 0;
    while model.summaries.load(Ordering::SeqCst) == 0 {
        agent
            .run(&mut session, format!("question {turn}"), CancellationToken::new())
            .await
            .unwrap();
        turn += 1;
        assert!(turn < 20, "compaction never happened");
    }
    let summaries = model.summaries.load(Ordering::SeqCst);

    // A fresh agent and a session reloaded from the store, as after a restart.
    let resumed_agent = managed_agent(model.clone(), store.clone());
    let mut resumed = store.load(session.id).await.unwrap();
    resumed_agent.run(&mut resumed, "after restart", CancellationToken::new()).await.unwrap();

    assert_eq!(model.summaries.load(Ordering::SeqCst), summaries, "no repeated summarisation");
    let request = model.ordinary_requests().pop().unwrap();
    assert!(request.messages[1].text().contains("Keep talking about foxes."));
    let view = context_view(&resumed.messages);
    assert!(view.len() < resumed.messages.len());
    assert_eq!(view.last().unwrap().role, Role::Assistant);
}

#[tokio::test]
async fn a_provider_overflow_error_triggers_compaction_and_one_retry() {
    let temp = tempdir().unwrap();
    let model = Arc::new(Model::default());
    let store = Arc::new(MemoryStore::new());
    // A window so large that the estimate never asks for compaction, with a
    // small protected tail so there is something to summarise when the
    // provider disagrees with the estimate.
    let mut config = ContextSettings::for_window(1_000_000, 1_000).config().clone();
    config.compaction.keep_recent_tokens = 600;
    let agent = Agent::new(model.clone(), store, ToolRegistry::new(), RuntimeConfig::default())
        .with_context(ContextSettings::new(config));
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    for turn in 0..6 {
        agent
            .run(&mut session, format!("question {turn}"), CancellationToken::new())
            .await
            .unwrap();
    }
    assert_eq!(model.summaries.load(Ordering::SeqCst), 0);

    *model.overflows.lock().unwrap() = 1;
    let report = agent.run(&mut session, "one more", CancellationToken::new()).await.unwrap();
    assert!(report.response.starts_with("reply 6"));
    assert_eq!(model.summaries.load(Ordering::SeqCst), 1);
    assert!(session.messages.iter().any(is_compaction_marker));

    // A provider that keeps rejecting the prompt fails the run instead of looping.
    *model.overflows.lock().unwrap() = 5;
    let error = agent.run(&mut session, "again", CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Provider(_)), "{error}");
    assert_eq!(*model.overflows.lock().unwrap(), 3, "exactly one retry was attempted");
}

#[tokio::test]
async fn without_context_settings_the_whole_transcript_is_sent_and_overflow_is_fatal() {
    let temp = tempdir().unwrap();
    let model = Arc::new(Model::default());
    let agent = Agent::new(
        model.clone(),
        Arc::new(MemoryStore::new()),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    for turn in 0..8 {
        agent
            .run(&mut session, format!("question {turn}"), CancellationToken::new())
            .await
            .unwrap();
    }
    assert_eq!(model.summaries.load(Ordering::SeqCst), 0);
    let last = model.ordinary_requests().pop().unwrap();
    assert_eq!(last.messages.len(), session.messages.len(), "system + transcript minus the reply");

    *model.overflows.lock().unwrap() = 1;
    assert!(agent.run(&mut session, "too big", CancellationToken::new()).await.is_err());
    assert_eq!(model.summaries.load(Ordering::SeqCst), 0);
}
