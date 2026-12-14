//! The model's view of a session.
//!
//! A session's transcript is append-only and complete: nothing the user or
//! the agent did is ever removed from it. What is *sent to the model* is a
//! view of that transcript that fits the context window. Old tool output is
//! pruned from the view, and when that is not enough the oldest part of the
//! view is replaced by a summary.
//!
//! A summary is persisted by appending it to the transcript as a marker
//! message that records where the verbatim tail it kept begins. Rebuilding
//! the view from a transcript therefore needs no extra state, so a resumed
//! session continues from its last compaction instead of repeating it.

use harness_context::{
    CompactionReport, ContextBudget, ContextConfig, ContextError, ContextManager, PruneReport,
    parse_summary_message,
};
use harness_core::{Message, MessageId, ToolSpec, Usage};
use harness_provider::{ModelProvider, strip_provider_state};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Metadata key that marks a message as a persisted compaction summary.
pub const COMPACTION_METADATA_KEY: &str = "compaction";

/// Context-window management for an agent.
#[derive(Clone, Debug)]
pub struct ContextSettings {
    pub(crate) config: ContextConfig,
}

impl ContextSettings {
    /// Manage a context window of `context_window` tokens, reserving
    /// `max_output_tokens` of it for each reply.
    #[must_use]
    pub fn for_window(context_window: u64, max_output_tokens: u64) -> Self {
        let mut config = ContextConfig::new(ContextBudget::new(context_window, max_output_tokens));
        // Every adapter in harness-provider reports input tokens exclusive of
        // cached tokens, whatever the provider's own wire format does.
        config.usage_accounting = harness_context::UsageAccounting::CacheExclusive;
        Self { config }
    }

    /// Use an explicit configuration.
    #[must_use]
    pub fn new(config: ContextConfig) -> Self {
        Self { config }
    }

    #[must_use]
    pub fn config(&self) -> &ContextConfig {
        &self.config
    }
}

/// What one maintenance pass did to the view.
#[derive(Debug, Default)]
pub(crate) struct Maintenance {
    /// Old tool output was replaced by stubs.
    pub pruned: Option<PruneReport>,
    /// The head of the view was summarised. The message is the marker to
    /// append to the transcript so the compaction survives a resume.
    pub compaction: Option<(CompactionReport, Option<Message>)>,
}

/// The run-local, model-facing copy of a session's transcript.
pub(crate) struct ModelView {
    messages: Vec<Message>,
    /// How many transcript messages are already reflected in `messages`.
    synced: usize,
    manager: Option<ContextManager>,
}

impl ModelView {
    /// `keep_provider_state` says whether opaque reasoning state stored on
    /// earlier assistant turns may be replayed. It is only valid against the
    /// exact history it was produced for, so it is dropped when this run does
    /// not use reasoning and whenever the view differs from the transcript.
    pub fn new(
        transcript: &[Message],
        settings: Option<&ContextSettings>,
        keep_provider_state: bool,
    ) -> Self {
        let mut messages = context_view(transcript);
        if !keep_provider_state || messages.len() != transcript.len() {
            strip_provider_state(&mut messages);
        }
        Self {
            messages,
            synced: transcript.len(),
            manager: settings.map(|settings| ContextManager::new(settings.config.clone())),
        }
    }

    /// Pick up messages appended to the transcript since the last sync.
    pub fn sync(&mut self, transcript: &[Message]) {
        if let Some(new) = transcript.get(self.synced..) {
            self.messages.extend(new.iter().cloned());
        }
        self.synced = transcript.len();
    }

    /// The transcript gained a message that the view already accounts for
    /// (the persisted form of a summary the view holds).
    pub fn skip_transcript_message(&mut self) {
        self.synced += 1;
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn is_managed(&self) -> bool {
        self.manager.is_some()
    }

    /// Keep the view inside the context window: prune old tool output when
    /// the prune threshold is crossed, and summarise the head when that is
    /// not enough (or unconditionally with `force`, after a provider
    /// rejected the prompt as too large).
    pub async fn maintain(
        &mut self,
        tools: &[ToolSpec],
        provider: &dyn ModelProvider,
        model: &str,
        cancellation: &CancellationToken,
        force: bool,
    ) -> Result<Maintenance, ContextError> {
        let Some(manager) = &mut self.manager else { return Ok(Maintenance::default()) };
        manager.set_tools(tools);
        let mut maintenance = Maintenance::default();
        if manager.status(&self.messages, tools).should_prune {
            let report = manager.prune(&mut self.messages);
            if report.pruned + report.deduplicated + report.truncated > 0 {
                maintenance.pruned = Some(report);
            }
        }
        if force || manager.status(&self.messages, tools).should_compact {
            match manager.compact(&mut self.messages, provider, model, cancellation.clone()).await {
                Ok(report) => {
                    let marker = compaction_marker(&self.messages);
                    maintenance.compaction = Some((report, marker));
                }
                // Everything left is the protected recent tail.
                Err(ContextError::NothingToCompact) => {}
                Err(error) => return Err(error),
            }
        }
        if maintenance.pruned.is_some() || maintenance.compaction.is_some() {
            // Reasoning state is bound to the history it was produced for;
            // replaying it against a rewritten history is rejected upstream.
            strip_provider_state(&mut self.messages);
        }
        Ok(maintenance)
    }

    /// Calibrate token estimates against what the provider reported for the
    /// request that was just sent. Call before syncing the reply.
    pub fn record_usage(&mut self, usage: Usage, tools: &[ToolSpec]) {
        if let Some(manager) = &mut self.manager {
            manager.record_usage(usage, &self.messages, tools);
        }
    }

    /// The provider rejected the current view as too large.
    pub fn record_overflow(&mut self, tools: &[ToolSpec]) {
        if let Some(manager) = &mut self.manager {
            manager.record_overflow(&self.messages, tools);
        }
    }
}

/// The messages to send to the model for a transcript: everything, or, after
/// a compaction, the latest summary followed by the tail it kept verbatim and
/// whatever came after it.
#[must_use]
pub fn context_view(transcript: &[Message]) -> Vec<Message> {
    let Some(marker) = transcript.iter().rposition(is_compaction_marker) else {
        return transcript.to_vec();
    };
    let summary = &transcript[marker];
    let tail_start = summary.metadata[COMPACTION_METADATA_KEY]
        .get("kept_from")
        .filter(|id| !id.is_null())
        .and_then(|id| transcript[..marker].iter().position(|message| id_value(message.id) == *id))
        // An unknown anchor means the tail cannot be located; the summary
        // alone is still a correct, if smaller, view.
        .unwrap_or(marker);
    let mut view = Vec::with_capacity(transcript.len() - tail_start);
    view.push(summary.clone());
    view.extend(
        transcript[tail_start..marker]
            .iter()
            // An older summary inside the kept range is already folded into
            // the newer one.
            .filter(|message| !is_compaction_marker(message))
            .cloned(),
    );
    view.extend(transcript[marker + 1..].iter().cloned());
    view
}

/// Whether `message` is a persisted compaction summary.
#[must_use]
pub fn is_compaction_marker(message: &Message) -> bool {
    message.metadata.get(COMPACTION_METADATA_KEY).is_some()
}

/// Turn the summary a compaction placed in `view` into the marker message to
/// append to the transcript. Returns `None` if the view holds no summary.
pub(crate) fn compaction_marker(view: &[Message]) -> Option<Message> {
    let position = view.iter().position(|message| parse_summary_message(message).is_some())?;
    let mut marker = view[position].clone();
    let kept_from = view.get(position + 1).map(|message| id_value(message.id));
    let mut metadata = match marker.metadata.take() {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    metadata.insert(COMPACTION_METADATA_KEY.into(), json!({ "kept_from": kept_from }));
    marker.metadata = Value::Object(metadata);
    Some(marker)
}

fn id_value(id: MessageId) -> Value {
    serde_json::to_value(id).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use harness_core::Role;

    use super::*;

    fn marker(text: &str, kept_from: Option<MessageId>) -> Message {
        let mut message = Message::user(text);
        message.metadata =
            json!({ COMPACTION_METADATA_KEY: { "kept_from": kept_from.map(id_value) } });
        message
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(Message::text).collect()
    }

    #[test]
    fn an_uncompacted_transcript_is_its_own_view() {
        let transcript = vec![Message::user("a"), Message::assistant("b")];
        assert_eq!(context_view(&transcript), transcript);
        assert!(context_view(&[]).is_empty());
    }

    #[test]
    fn the_view_is_summary_then_kept_tail_then_later_messages() {
        let old = vec![Message::user("old 1"), Message::assistant("old 2")];
        let kept = vec![Message::user("kept 1"), Message::assistant("kept 2")];
        let mut transcript = old;
        transcript.extend(kept.clone());
        transcript.push(marker("SUMMARY", Some(kept[0].id)));
        transcript.push(Message::user("after"));

        assert_eq!(texts(&context_view(&transcript)), ["SUMMARY", "kept 1", "kept 2", "after"]);
    }

    #[test]
    fn only_the_latest_compaction_applies_and_older_summaries_are_dropped() {
        let first_kept = Message::user("kept by first");
        let second_kept = Message::assistant("kept by second");
        let transcript = vec![
            Message::user("ancient"),
            first_kept.clone(),
            marker("FIRST SUMMARY", Some(first_kept.id)),
            second_kept.clone(),
            marker("SECOND SUMMARY", Some(first_kept.id)),
            Message::user("latest"),
        ];
        assert_eq!(
            texts(&context_view(&transcript)),
            ["SECOND SUMMARY", "kept by first", "kept by second", "latest"]
        );
    }

    #[test]
    fn a_missing_or_unknown_anchor_keeps_only_the_summary_and_what_follows() {
        for anchor in [None, Some(MessageId::new())] {
            let transcript =
                vec![Message::user("old"), marker("SUMMARY", anchor), Message::user("after")];
            assert_eq!(texts(&context_view(&transcript)), ["SUMMARY", "after"]);
        }
    }

    #[test]
    fn markers_record_where_the_kept_tail_begins() {
        assert!(compaction_marker(&[Message::user("no summary here")]).is_none());
        let mut session = vec![
            Message::user("one"),
            Message::assistant("two"),
            Message::user("three"),
            Message::assistant("four"),
        ];
        // Produce a real summary message through the public API of the
        // context crate, then check the marker built from it.
        let summary = harness_context::summary_message("Earlier work.", 1, "model");
        let kept = session.split_off(2);
        let mut view = vec![summary];
        view.extend(kept.clone());
        let marker = compaction_marker(&view).expect("the view holds a summary");
        assert_eq!(marker.role, Role::User);
        assert_eq!(marker.metadata[COMPACTION_METADATA_KEY]["kept_from"], id_value(kept[0].id));
        assert!(parse_summary_message(&marker).is_some(), "it is still a readable summary");

        let mut transcript = session;
        transcript.extend(kept);
        transcript.push(marker);
        assert_eq!(context_view(&transcript).len(), 3);
    }
}
