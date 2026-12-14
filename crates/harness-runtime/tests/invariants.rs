//! Adversarial checks of the agent loop's global invariants.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use futures::stream;
use harness_context::{SUMMARY_SYSTEM_PROMPT, validate_transcript};
use harness_core::{
    Event, EventKind, FinishReason, Message, Role, RuntimeConfig, Session, SessionId,
    SessionStatus, ToolCall, ToolKind, ToolResult, ToolSpec, Usage,
};
use harness_provider::{
    CompletionRequest, INVALID_TOOL_ARGUMENTS_KEY, ModelProvider, ProviderError, ProviderErrorKind,
    ProviderStream, ScriptedProvider, StopReason, StreamEvent, text_response,
};
use harness_runtime::{
    Agent, ApprovalHandler, ApprovalRequest, ApprovalResponse, COMPACTION_METADATA_KEY,
    ContextSettings, MemoryStore, PermissionMode, Permissions, PromptGate, RunHooks, RunOptions,
    RuntimeError, SessionStore, Steering, ToolGate, context_view, is_compaction_marker,
};
use harness_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn tool_turn(calls: impl IntoIterator<Item = ToolCall>) -> Vec<StreamEvent> {
    calls
        .into_iter()
        .map(StreamEvent::ToolCall)
        .chain([StreamEvent::Done(StopReason::ToolUse)])
        .collect()
}

/// A tool with a fixed behaviour, chosen by its name.
struct Fixed {
    name: &'static str,
    behaviour: Behaviour,
}

#[derive(Clone)]
enum Behaviour {
    Succeed,
    Fail,
    Panic,
}

#[async_trait]
impl Tool for Fixed {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        tokio::task::yield_now().await;
        match &self.behaviour {
            Behaviour::Succeed => Ok(ToolOutput::text(self.name)),
            Behaviour::Fail => Err(ToolError::Failed(format!("{} failed", self.name))),
            Behaviour::Panic => panic!("{} exploded", self.name),
        }
    }
}

/// `look` and `boom_read` are read-only (and so run in parallel batches);
/// `change`, `fail`, and `boom` run one at a time.
fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for (name, behaviour) in [
        ("look", Behaviour::Succeed),
        ("boom_read", Behaviour::Panic),
        ("change", Behaviour::Succeed),
        ("fail", Behaviour::Fail),
        ("boom", Behaviour::Panic),
    ] {
        registry.register(Fixed { name, behaviour }).unwrap();
    }
    registry.classify(ToolKind::Read, &["look", "boom_read"]);
    registry.classify(ToolKind::Edit, &["change", "fail", "boom"]);
    registry
}

/// The invariants that must hold after every run, however it ended.
async fn assert_invariants(store: &MemoryStore, session: &Session) -> Vec<Event> {
    validate_transcript(&session.messages).expect("every tool call has exactly one result");
    assert!(
        !matches!(session.status, SessionStatus::Running | SessionStatus::WaitingForApproval),
        "a finished run must not leave the session {:?}",
        session.status
    );
    assert_eq!(&store.load(session.id).await.unwrap(), session, "snapshot equals memory");

    let events = store.events(session.id).await.unwrap();
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.sequence, index as u64 + 1, "event sequences are contiguous");
    }
    assert_eq!(session.next_sequence, events.len() as u64 + 1);
    let mut open = None;
    for event in &events {
        match &event.kind {
            EventKind::RunStarted { .. } => {
                assert!(open.is_none(), "a run started before the previous one finished");
                open = event.run_id;
                assert!(open.is_some());
            }
            EventKind::RunFinished { .. } => {
                assert_eq!(event.run_id, open, "a run finished that was not the open one");
                assert!(open.take().is_some(), "RunFinished without RunStarted");
            }
            _ => {}
        }
    }
    assert!(open.is_none(), "the last run never finished");
    let transcript: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Message(message) => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(transcript, session.messages, "the event log replays to the transcript");
    // Tool events: every call starts exactly once and finishes exactly once,
    // including calls that were refused, cancelled before they ran, or
    // answered on the tool's behalf; a finished call is followed at once by
    // its transcript message, and no result message appears any other way.
    let mut started = HashSet::new();
    let mut finished = HashSet::new();
    for (index, event) in events.iter().enumerate() {
        match &event.kind {
            EventKind::ToolCallStarted(call) => {
                assert!(started.insert(call.id.clone()), "call {} started twice", call.id);
            }
            EventKind::ToolCallFinished(result) => {
                assert!(finished.insert(result.call_id.clone()), "a call finished twice");
                assert!(started.contains(&result.call_id), "a call finished without starting");
                let next = events.get(index + 1).map(|event| &event.kind);
                assert!(
                    matches!(next, Some(EventKind::Message(message))
                        if message.tool_call_id.as_ref() == Some(&result.call_id)),
                    "a finished call is not followed by its result message: {next:?}"
                );
            }
            EventKind::Message(message) if message.role == Role::Tool => {
                let previous = index.checked_sub(1).map(|previous| &events[previous].kind);
                assert!(
                    matches!(previous, Some(EventKind::ToolCallFinished(result))
                        if Some(&result.call_id) == message.tool_call_id.as_ref()),
                    "a result message was recorded without its ToolCallFinished: {previous:?}"
                );
            }
            _ => {}
        }
    }
    assert!(started.is_subset(&finished), "a started call never finished");
    let spent = events.iter().fold(Usage::default(), |mut total, event| {
        if let EventKind::RunFinished { usage, .. } = &event.kind {
            total.accumulate(*usage);
        }
        total
    });
    assert_eq!(spent, session.usage, "session usage is the sum of its runs");
    events
}

#[tokio::test]
async fn a_panicking_tool_becomes_a_failed_result_in_parallel_and_sequential_batches() {
    let temp = tempdir().unwrap();
    let parallel = vec![
        ToolCall::new("look", json!({})),
        ToolCall::new("boom_read", json!({})),
        ToolCall::new("look", json!({})),
    ];
    let sequential = vec![ToolCall::new("boom", json!({})), ToolCall::new("change", json!({}))];
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn(parallel),
        tool_turn(sequential),
        text_response("Recovered.", Usage::default()),
    ]));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(report.reason, FinishReason::Completed);
    assert_eq!(report.steps, 3);
    let results: Vec<_> =
        session.messages.iter().filter(|message| message.role == Role::Tool).collect();
    let errors: Vec<bool> =
        results.iter().map(|message| message.metadata["is_error"] == json!(true)).collect();
    assert_eq!(errors, [false, true, false, true, false]);
    assert!(results[1].text().contains("boom_read exploded"), "{}", results[1].text());
    assert!(results[3].text().contains("panicked"), "{}", results[3].text());
    assert_invariants(&store, &session).await;
}

// ---------------------------------------------------------------------------
// Randomised end-to-end runs.
//
// Everything that can vary in a run is driven from one seeded generator: what
// the model streams, when the run is cancelled, what the user answers to an
// approval prompt, what hooks decide, and when the user types ahead. After
// every run, however it ended, the global invariants must hold.
// ---------------------------------------------------------------------------

type Dice = Arc<Mutex<fastrand::Rng>>;

fn roll(dice: &Dice, sides: u32) -> u32 {
    dice.lock().unwrap().u32(0..sides)
}

/// State shared between the scripted model, the tools, and the test driver.
#[derive(Clone)]
struct World {
    dice: Dice,
    /// The token of the run in progress.
    cancellation: Arc<Mutex<CancellationToken>>,
    steering: Steering,
    /// Requests that broke the provider-facing contract.
    violations: Arc<Mutex<Vec<String>>>,
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            dice: Arc::new(Mutex::new(fastrand::Rng::with_seed(seed))),
            cancellation: Arc::default(),
            steering: Steering::new(),
            violations: Arc::default(),
        }
    }

    fn cancel(&self) {
        self.cancellation.lock().unwrap().cancel();
    }
}

/// Cancels the run in progress from inside a tool call.
struct Trip(World);

#[async_trait]
impl Tool for Trip {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trip".into(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.0.cancel();
        Ok(ToolOutput::text("tripped"))
    }
}

/// A model that behaves at random, and checks every request it is sent.
struct Chaos(World);

const TOOL_POOL: [&str; 10] =
    ["look", "look", "look", "look", "boom_read", "change", "fail", "boom", "trip", "no_such_tool"];

impl Chaos {
    fn check(&self, request: &CompletionRequest) {
        let mut problems = Vec::new();
        let conversation = &request.messages[1..];
        if request.messages[0].role != Role::System {
            problems.push("the first message is not the system prompt".to_owned());
        }
        if let Err(error) = validate_transcript(conversation) {
            problems.push(format!("invalid tool pairing: {error}"));
        }
        if conversation.first().is_none_or(|message| message.role != Role::User) {
            problems.push("the conversation does not start with a user message".to_owned());
        }
        let mut seen = HashSet::new();
        if !conversation.iter().all(|message| seen.insert(message.id)) {
            problems.push("a message was sent twice".to_owned());
        }
        self.0.violations.lock().unwrap().extend(problems);
    }

    fn tool_batch(&self) -> Vec<StreamEvent> {
        let dice = &self.0.dice;
        // Mostly small batches, sometimes more than fit in one parallel group.
        let count = if roll(dice, 5) == 0 { 14 + roll(dice, 8) } else { 1 + roll(dice, 4) };
        (0..count)
            .map(|index| {
                let name = TOOL_POOL[roll(dice, TOOL_POOL.len() as u32) as usize];
                let arguments = if roll(dice, 12) == 0 {
                    json!({ INVALID_TOOL_ARGUMENTS_KEY: { "error": "cut off", "raw": "{" } })
                } else {
                    json!({ "index": index })
                };
                StreamEvent::ToolCall(ToolCall::new(name, arguments))
            })
            .collect()
    }
}

fn spent(dice: &Dice) -> StreamEvent {
    StreamEvent::Usage(Usage {
        input_tokens: u64::from(roll(dice, 500)),
        output_tokens: u64::from(roll(dice, 50)),
        ..Usage::default()
    })
}

#[async_trait]
impl ModelProvider for Chaos {
    fn id(&self) -> &str {
        "chaos"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let dice = &self.0.dice;
        let failure = |kind, text: &str| ProviderError::new(kind, text);
        if request.messages.first().is_some_and(|m| m.text() == SUMMARY_SYSTEM_PROMPT) {
            return match roll(dice, 6) {
                0 => Err(failure(ProviderErrorKind::Protocol, "summariser unavailable")),
                _ => Ok(Box::pin(stream::iter(
                    text_response(
                        "<summary>\n## 1. User goals\nChaos.\n</summary>",
                        Usage::default(),
                    )
                    .into_iter()
                    .map(Ok),
                ))),
            };
        }
        self.check(&request);
        if roll(dice, 10) == 0 {
            self.0.steering.push("and another thing");
        }
        let ok = |events: Vec<StreamEvent>| events.into_iter().map(Ok).collect::<Vec<_>>();
        let items: Vec<Result<StreamEvent, ProviderError>> = match roll(dice, 100) {
            0..4 => return Err(failure(ProviderErrorKind::InvalidRequest, "bad request")),
            4..8 => {
                return Err(failure(
                    ProviderErrorKind::InvalidRequest,
                    "invalid_request_error: prompt is too long: 213462 tokens > 200000 maximum",
                ));
            }
            // The stream breaks after tool calls were already delivered.
            8..12 => {
                let mut items = ok(self.tool_batch());
                items.push(Err(failure(ProviderErrorKind::Protocol, "connection reset")));
                items
            }
            // The stream just stops.
            12..15 => ok(self.tool_batch()),
            // The user cancels while the reply is streaming.
            15..20 => {
                let mut events = self.tool_batch();
                self.0.cancel();
                events.push(StreamEvent::Done(StopReason::ToolUse));
                ok(events)
            }
            20..45 => {
                let text =
                    if roll(dice, 3) == 0 { "long reply. ".repeat(400) } else { "ok".into() };
                ok(vec![
                    StreamEvent::TextDelta(text),
                    spent(dice),
                    StreamEvent::Done(StopReason::EndTurn),
                ])
            }
            45..50 => ok(vec![
                StreamEvent::TextDelta("cut o".into()),
                spent(dice),
                StreamEvent::Done(StopReason::MaxTokens),
            ]),
            50..53 => ok(vec![StreamEvent::Done(StopReason::EndTurn)]),
            53..58 => {
                let mut events = self.tool_batch();
                events.extend([spent(dice), StreamEvent::Done(StopReason::MaxTokens)]);
                ok(events)
            }
            _ => {
                let mut events = vec![StreamEvent::TextDelta("working".into())];
                events.extend(self.tool_batch());
                events.extend([spent(dice), StreamEvent::Done(StopReason::ToolUse)]);
                ok(events)
            }
        };
        Ok(Box::pin(stream::iter(items)))
    }
}

/// Answers approval prompts at random, sometimes cancelling the run instead.
struct RandomApprovals(World);

#[async_trait]
impl ApprovalHandler for RandomApprovals {
    async fn request(&self, _: ApprovalRequest) -> ApprovalResponse {
        tokio::task::yield_now().await;
        match roll(&self.0.dice, 6) {
            0 => ApprovalResponse::AllowAlways,
            1 => ApprovalResponse::Deny { feedback: None },
            2 => ApprovalResponse::Deny { feedback: Some("not like this".into()) },
            3 => {
                self.0.cancel();
                std::future::pending().await
            }
            _ => ApprovalResponse::AllowOnce,
        }
    }
}

/// Hooks that decide at random.
struct RandomHooks(World);

#[async_trait]
impl RunHooks for RandomHooks {
    fn observes_tool(&self, tool: &str) -> bool {
        matches!(tool, "change" | "fail" | "boom")
    }

    async fn before_tool(&self, _: SessionId, _: &ToolCall, _: &CancellationToken) -> ToolGate {
        match roll(&self.0.dice, 8) {
            0 => ToolGate::Block("not today".into()),
            1 => ToolGate::Ask("are you sure".into()),
            2 => ToolGate::Approve,
            3 => ToolGate::Rewrite(json!({ "rewritten": true })),
            4 => ToolGate::Rewrite(json!({ INVALID_TOOL_ARGUMENTS_KEY: { "error": "hook" } })),
            5 => {
                self.0.cancel();
                ToolGate::Proceed
            }
            _ => ToolGate::Proceed,
        }
    }

    async fn after_tool(
        &self,
        _: SessionId,
        _: &ToolCall,
        _: &ToolResult,
        _: &CancellationToken,
    ) -> Option<String> {
        (roll(&self.0.dice, 3) == 0).then(|| "lint: clean".to_owned())
    }

    async fn on_prompt(&self, _: SessionId, _: &str, _: &CancellationToken) -> PromptGate {
        match roll(&self.0.dice, 12) {
            0 => PromptGate::Block("no".into()),
            1 => PromptGate::AddContext("extra context".into()),
            _ => PromptGate::Proceed,
        }
    }

    async fn on_stop(&self, _: SessionId, _: bool, _: &CancellationToken) -> Option<String> {
        (roll(&self.0.dice, 4) == 0).then(|| "keep going".to_owned())
    }
}

/// The report (or error) a run returned must agree with what it recorded.
fn assert_outcome_matches(
    outcome: &Result<harness_runtime::RunReport, RuntimeError>,
    events: &[Event],
    session: &Session,
) {
    let Some(EventKind::RunFinished { reason, usage }) = events.last().map(|event| &event.kind)
    else {
        panic!("the last event of a run is not RunFinished: {:?}", events.last());
    };
    match outcome {
        Ok(report) => {
            assert_eq!((report.reason, report.usage), (*reason, *usage));
            assert!(matches!(
                reason,
                FinishReason::Completed | FinishReason::MaxSteps | FinishReason::MaxTokens
            ));
            assert_eq!(session.status, SessionStatus::Idle);
        }
        Err(RuntimeError::Cancelled) => {
            assert_eq!(*reason, FinishReason::Cancelled);
            assert_eq!(session.status, SessionStatus::Idle);
        }
        Err(RuntimeError::Stalled { .. }) => {
            assert_eq!(*reason, FinishReason::ToolError);
            assert_eq!(session.status, SessionStatus::Idle);
        }
        Err(
            RuntimeError::Provider(_) | RuntimeError::Protocol(_) | RuntimeError::PromptBlocked(_),
        ) => {
            assert_eq!(*reason, FinishReason::ProviderError);
            assert_eq!(session.status, SessionStatus::Failed);
        }
        Err(other) => panic!("a run must not fail with {other:?}"),
    }
}

async fn chaos_session(seed: u64) {
    let world = World::new(seed);
    let mut tools = registry();
    tools.register(Trip(world.clone())).unwrap();
    tools.classify(ToolKind::Execute, &["trip"]);
    let max_steps = 1 + roll(&world.dice, 10) as usize;
    let config = RuntimeConfig { max_steps, ..RuntimeConfig::default() };
    let store = Arc::new(MemoryStore::new());
    let mode = [
        PermissionMode::Plan,
        PermissionMode::Ask,
        PermissionMode::AcceptEdits,
        PermissionMode::Auto,
    ][roll(&world.dice, 4) as usize];
    let mut agent = Agent::new(Arc::new(Chaos(world.clone())), store.clone(), tools, config)
        .with_permissions(Permissions::new(mode));
    if roll(&world.dice, 4) != 0 {
        agent = agent.with_approval_handler(Arc::new(RandomApprovals(world.clone())));
    }
    if roll(&world.dice, 2) == 0 {
        agent = agent.with_hooks(Arc::new(RandomHooks(world.clone())));
    }
    if roll(&world.dice, 2) == 0 {
        agent = agent.with_context(ContextSettings::for_window(4_000, 400));
    }
    let temp = tempdir().unwrap();
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    for run in 0..5 {
        let cancellation = CancellationToken::new();
        *world.cancellation.lock().unwrap() = cancellation.clone();
        if roll(&world.dice, 15) == 0 {
            cancellation.cancel();
        }
        let options =
            RunOptions { cancellation, steering: world.steering.clone(), checkpoint: None };
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            agent.run_with(&mut session, format!("prompt {run}"), options),
        )
        .await
        .unwrap_or_else(|_| panic!("seed {seed} run {run}: the run hung"));

        let events = assert_invariants(&store, &session).await;
        assert_outcome_matches(&outcome, &events, &session);
        validate_transcript(&context_view(&session.messages))
            .expect("the model's view of the finished transcript is valid");
        let violations = world.violations.lock().unwrap().clone();
        assert!(violations.is_empty(), "seed {seed} run {run}: {violations:?}");
    }
}

#[tokio::test]
async fn random_runs_preserve_the_global_invariants() {
    for seed in 0..400 {
        // A failure names the seed, so it can be replayed alone.
        if let Err(panic) = tokio::spawn(chaos_session(seed)).await {
            panic!("seed {seed} failed: {panic}");
        }
    }
}

#[tokio::test]
async fn the_step_limit_never_leaves_tool_calls_unanswered() {
    for max_steps in 0..4 {
        let temp = tempdir().unwrap();
        let turn =
            || tool_turn([ToolCall::new("look", json!({})), ToolCall::new("change", json!({}))]);
        let provider = Arc::new(ScriptedProvider::new([turn(), turn(), turn(), turn()]));
        let store = Arc::new(MemoryStore::new());
        let config = RuntimeConfig { max_steps, ..RuntimeConfig::default() };
        let agent = Agent::new(provider.clone(), store.clone(), registry(), config);
        let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

        let report = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
        assert_eq!(report.reason, FinishReason::MaxSteps);
        assert_eq!(report.steps, max_steps);
        assert_eq!(provider.requests(), max_steps);
        assert_eq!(session.messages.len(), 1 + 3 * max_steps);
        assert_invariants(&store, &session).await;
    }
}

#[tokio::test]
async fn parallel_groups_are_bounded_and_results_keep_call_order() {
    // 16 calls fit in one group; the 17th starts a new one. A call with
    // unparseable arguments and a mutating call each end a group.
    let invalid = json!({ INVALID_TOOL_ARGUMENTS_KEY: { "error": "cut off", "raw": "{" } });
    let mut calls: Vec<ToolCall> =
        (0..17).map(|i| ToolCall::new("look", json!({ "i": i }))).collect();
    calls.push(ToolCall::new("look", invalid));
    calls.push(ToolCall::new("look", json!({})));
    calls.push(ToolCall::new("change", json!({})));
    calls.push(ToolCall::new("look", json!({})));
    let ids: Vec<_> = calls.iter().map(|call| call.id.clone()).collect();
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn(calls),
        text_response("Done.", Usage::default()),
    ]));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();

    let events = assert_invariants(&store, &session).await;
    // How many calls were in flight when each one started.
    let mut in_flight = 0_usize;
    let mut group_sizes = Vec::new();
    let mut finished_order = Vec::new();
    for event in &events {
        match &event.kind {
            EventKind::ToolCallStarted(_) => in_flight += 1,
            EventKind::ToolCallFinished(result) => {
                if in_flight > 0 {
                    group_sizes.push(in_flight);
                    in_flight = 0;
                }
                finished_order.push(result.call_id.clone());
            }
            _ => {}
        }
    }
    assert_eq!(group_sizes, [16, 1, 1, 1, 1, 1]);
    assert_eq!(finished_order, ids);
    let results: Vec<_> =
        session.messages.iter().filter(|message| message.role == Role::Tool).collect();
    assert!(results[17].text().contains("not a valid JSON object"), "{}", results[17].text());
    assert!(
        results
            .iter()
            .enumerate()
            .all(|(i, m)| (m.metadata["is_error"] == json!(true)) == (i == 17))
    );
}

// ---------------------------------------------------------------------------
// The model's view of randomly generated transcripts.
// ---------------------------------------------------------------------------

/// A random, valid transcript in which compactions happened at step
/// boundaries, the way the agent loop records them. Returns the transcript
/// and, per marker position, the transcript index its kept tail starts at
/// (`None` when the marker has no usable anchor).
fn random_compacted_transcript(
    rng: &mut fastrand::Rng,
) -> (Vec<Message>, Vec<(usize, Option<usize>)>) {
    let mut transcript: Vec<Message> = Vec::new();
    let mut step_starts: Vec<usize> = Vec::new();
    let mut markers = Vec::new();
    for _ in 0..rng.usize(0..40) {
        match rng.u32(0..10) {
            0..3 => {
                step_starts.push(transcript.len());
                transcript.push(Message::user(format!("user {}", transcript.len())));
            }
            3..5 => {
                step_starts.push(transcript.len());
                transcript.push(Message::assistant(format!("assistant {}", transcript.len())));
            }
            5..8 => {
                step_starts.push(transcript.len());
                let calls: Vec<ToolCall> =
                    (0..rng.usize(1..4)).map(|_| ToolCall::new("look", json!({}))).collect();
                transcript.push(Message::assistant("").with_tool_calls(calls.clone()));
                for call in calls {
                    transcript.push(Message::tool(call.id, call.name, "output"));
                }
            }
            _ => {
                // A compaction: the summary, anchored at the start of one of
                // the steps recorded since the anchor of the previous one.
                let floor = markers
                    .last()
                    .and_then(|(_, anchor): &(usize, Option<usize>)| *anchor)
                    .unwrap_or(0);
                let candidates: Vec<usize> =
                    step_starts.iter().copied().filter(|start| *start >= floor).collect();
                let (anchor, kept_from) = match rng.u32(0..6) {
                    0 => (None, json!(null)),
                    1 => (None, serde_json::to_value(harness_core::MessageId::new()).unwrap()),
                    _ if candidates.is_empty() => (None, json!(null)),
                    _ => {
                        let start = candidates[rng.usize(0..candidates.len())];
                        (Some(start), serde_json::to_value(transcript[start].id).unwrap())
                    }
                };
                let mut marker = harness_context::summary_message("Earlier work.", 1, "model");
                marker.metadata[COMPACTION_METADATA_KEY] = json!({ "kept_from": kept_from });
                markers.push((transcript.len(), anchor));
                transcript.push(marker);
            }
        }
    }
    (transcript, markers)
}

#[test]
fn the_view_of_any_compacted_transcript_is_valid_complete_and_free_of_duplicates() {
    for seed in 0..3_000 {
        let mut rng = fastrand::Rng::with_seed(seed);
        let (transcript, markers) = random_compacted_transcript(&mut rng);
        let view = context_view(&transcript);
        let context = format!("seed {seed}");

        validate_transcript(&view).unwrap_or_else(|error| panic!("{context}: {error}"));
        let mut seen = HashSet::new();
        assert!(view.iter().all(|message| seen.insert(message.id)), "{context}: duplicate message");

        let Some(&(position, anchor)) = markers.last() else {
            assert_eq!(view, transcript, "{context}: nothing to hide without a compaction");
            continue;
        };
        // Exactly one summary, the latest, and it comes first.
        assert_eq!(view[0], transcript[position], "{context}");
        assert_eq!(view.iter().filter(|m| is_compaction_marker(m)).count(), 1, "{context}");
        // Then the kept tail, then everything recorded after the compaction:
        // all of it, in transcript order, with only older summaries removed.
        let expected: Vec<Message> = transcript[anchor.unwrap_or(position)..]
            .iter()
            .filter(|message| !is_compaction_marker(message))
            .cloned()
            .collect();
        assert_eq!(view[1..], expected[..], "{context}");
    }
}

/// Signals when it starts and then never finishes.
struct Stuck(Arc<tokio::sync::Notify>);

#[async_trait]
impl Tool for Stuck {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stuck".into(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_recovered_crash_closes_the_run_that_crashed_and_the_session_resumes() {
    let temp = tempdir().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut tools = registry();
    tools.register(Stuck(entered.clone())).unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([ToolCall::new("look", json!({})), ToolCall::new("stuck", json!({}))]),
        text_response("Back again.", Usage::default()),
    ]));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), tools, RuntimeConfig::default());
    let session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let id = session.id;

    // The process dies in the middle of a tool call.
    let crashed = tokio::spawn({
        let agent = agent.clone();
        let mut session = session;
        async move { agent.run(&mut session, "go", CancellationToken::new()).await }
    });
    entered.notified().await;
    crashed.abort();
    assert!(crashed.await.unwrap_err().is_cancelled());

    let mut session = store.load(id).await.unwrap();
    assert_eq!(session.status, SessionStatus::Running);
    assert!(validate_transcript(&session.messages).is_err(), "the crash left a call unanswered");
    assert!(agent.recover_interrupted(&mut session).await.unwrap());
    assert!(!agent.recover_interrupted(&mut session).await.unwrap(), "recovery happens once");
    assert_eq!(session.status, SessionStatus::Idle);

    let report = agent.run(&mut session, "continue", CancellationToken::new()).await.unwrap();
    assert_eq!(report.response, "Back again.");
    let events = assert_invariants(&store, &session).await;
    let interrupted = session
        .messages
        .iter()
        .find(|message| message.metadata["synthetic"] == json!(true))
        .expect("the unanswered call got a synthetic result");
    assert!(interrupted.text().contains("interrupted"));
    assert_eq!(
        events.iter().filter(|e| matches!(e.kind, EventKind::RunFinished { .. })).count(),
        2
    );
}

#[tokio::test]
async fn a_stalled_run_answers_and_announces_the_calls_it_refused_to_run() {
    let temp = tempdir().unwrap();
    // The same call over and over: the run is stopped at the sixth.
    let same = || tool_turn([ToolCall::new("look", json!({ "again": true }))]);
    let provider =
        Arc::new(ScriptedProvider::new([same(), same(), same(), same(), same(), same()]));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let error = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Stalled { repeats: 6 }));
    let events = assert_invariants(&store, &session).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::ToolError, .. }
    ));
    assert!(session.messages.last().unwrap().text().contains("repeating identical tool calls"));
}

/// A store whose appends fail on demand.
#[derive(Default)]
struct FlakyStore {
    inner: MemoryStore,
    /// Fail the append of the next tool-result message.
    fail_next_result_message: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl SessionStore for FlakyStore {
    async fn save(&self, session: &Session) -> Result<(), harness_runtime::StoreError> {
        self.inner.save(session).await
    }

    async fn append(&self, event: &Event) -> Result<(), harness_runtime::StoreError> {
        use std::sync::atomic::Ordering;
        let is_result = matches!(&event.kind, EventKind::Message(m) if m.role == Role::Tool);
        if is_result && self.fail_next_result_message.swap(false, Ordering::SeqCst) {
            return Err(harness_runtime::StoreError::Task("injected failure".into()));
        }
        self.inner.append(event).await
    }

    async fn load(&self, id: SessionId) -> Result<Session, harness_runtime::StoreError> {
        self.inner.load(id).await
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, harness_runtime::StoreError> {
        self.inner.events(id).await
    }

    async fn list(
        &self,
    ) -> Result<Vec<harness_runtime::SessionSummary>, harness_runtime::StoreError> {
        self.inner.list().await
    }
}

#[tokio::test]
async fn a_result_that_was_logged_but_not_recorded_is_recovered_not_replaced() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([ToolCall::new("change", json!({})), ToolCall::new("look", json!({}))]),
        text_response("Carried on.", Usage::default()),
    ]));
    let store = Arc::new(FlakyStore::default());
    store.fail_next_result_message.store(true, std::sync::atomic::Ordering::SeqCst);
    let agent = Agent::new(provider, store.clone(), registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    // `change` ran and its result event was stored; the transcript message
    // that should follow was not.
    let error = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Store(_)));
    assert!(agent.recover_interrupted(&mut session).await.unwrap());

    agent.run(&mut session, "continue", CancellationToken::new()).await.unwrap();
    validate_transcript(&session.messages).unwrap();
    let results: Vec<_> =
        session.messages.iter().filter(|message| message.role == Role::Tool).collect();
    assert_eq!(results[0].text(), "change", "the tool ran; its real result is in the log");
    assert_eq!(results[0].metadata["is_error"], json!(false));
    assert!(results[1].text().contains("interrupted"), "`look` never ran");

    let events = store.events(session.id).await.unwrap();
    let finishes = |call: &str| {
        let id = session.messages[1].tool_calls.iter().find(|c| c.name == call).unwrap().id.clone();
        events
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::ToolCallFinished(r) if r.call_id == id))
            .count()
    };
    assert_eq!((finishes("change"), finishes("look")), (1, 1), "each call finishes exactly once");
}
