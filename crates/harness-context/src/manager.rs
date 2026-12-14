//! [`ContextManager`]: the façade an agent loop drives.

use harness_core::{Message, ToolSpec, Usage};
use harness_provider::ModelProvider;
use tokio_util::sync::CancellationToken;

use crate::{
    budget::{ContextBudget, ContextStatus},
    compact::{CompactionConfig, ContextError, SummaryStrategy, compact_messages},
    files::{FileTracker, RestorationPlan},
    prune::{PruneConfig, PruneReport, prune_tool_results},
    tokens::{TokenLedger, UsageAccounting, estimate_messages, estimate_tools},
    transcript::validate_transcript,
    truncate::truncate_tool_results,
};

/// Everything that configures a [`ContextManager`].
#[derive(Clone, Debug, PartialEq)]
pub struct ContextConfig {
    /// Window size and thresholds.
    pub budget: ContextBudget,
    /// Tool-result pruning policy.
    pub prune: PruneConfig,
    /// Summarising-compaction policy.
    pub compaction: CompactionConfig,
    /// How the provider reports cached prompt tokens.
    pub usage_accounting: UsageAccounting,
    /// Prompt size a prune pass aims for. `None` (the default) prunes every
    /// eligible result in one pass, which frees the most and therefore
    /// rewrites the cached prefix least often; `Some` prunes largest-first
    /// only until the prompt is at or below the target, keeping more old
    /// output at the cost of more frequent passes.
    pub prune_target_tokens: Option<u64>,
    /// Most files a post-compaction restoration plan lists.
    pub restore_max_files: usize,
    /// Most tokens a post-compaction restoration plan spends.
    pub restore_max_tokens: u64,
}

impl ContextConfig {
    /// Defaults scaled to the budget, so small-window models still prune and
    /// compact sensibly: the protected windows shrink with the usable window
    /// and the summariser is given the whole window of the same model.
    #[must_use]
    pub fn new(budget: ContextBudget) -> Self {
        let usable = budget.usable();
        let mut prune = PruneConfig::default();
        prune.protect_recent_tokens = prune.protect_recent_tokens.min(usable / 4);
        prune.min_savings_tokens = prune.min_savings_tokens.min(usable / 8);
        let mut compaction = CompactionConfig::default();
        compaction.keep_recent_tokens = compaction.keep_recent_tokens.min(usable / 5);
        let summary_output = u64::from(compaction.summary_max_output_tokens)
            .min(budget.max_output_tokens.max(1_024))
            .min((budget.context_window / 8).max(512));
        compaction.summary_max_output_tokens = u32::try_from(summary_output).unwrap_or(u32::MAX);
        compaction.summarizer_input_tokens = budget
            .context_window
            .saturating_sub(summary_output)
            .saturating_sub(budget.reserve)
            .min(200_000);
        Self {
            budget,
            prune,
            compaction,
            usage_accounting: UsageAccounting::Auto,
            prune_target_tokens: None,
            restore_max_files: 5,
            restore_max_tokens: 25_000.min(usable / 8),
        }
    }
}

/// What [`ContextManager::compact`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionReport {
    /// Number of messages the summary replaced.
    pub removed_count: usize,
    /// Estimated transcript tokens before compaction.
    pub tokens_before: u64,
    /// Estimated transcript tokens after compaction (and any truncation).
    pub tokens_after: u64,
    /// How the summary was produced.
    pub strategy: SummaryStrategy,
    /// How many compactions the summary has been through.
    pub generation: u32,
    /// Tokens the summariser calls consumed; bill them to the session.
    pub summarizer_usage: Usage,
    /// Recent tool results that had to be shortened because the compacted
    /// transcript was still over the limit.
    pub truncated_results: usize,
    /// Files worth re-reading now that their earlier content is gone.
    pub restoration: RestorationPlan,
    /// Where the compacted transcript stands against the budget.
    pub status: ContextStatus,
}

/// Keeps a session inside its model's context window.
///
/// One manager belongs to one session and one model. A typical loop:
///
/// 1. Before each request, call [`status`](Self::status). When
///    `should_prune`, call [`prune`](Self::prune); when it still reports
///    `should_compact`, call [`compact`](Self::compact).
/// 2. After each response, call [`record_usage`](Self::record_usage) with the
///    usage the provider reported and the request that produced it.
/// 3. When a request fails and [`crate::is_context_overflow`] is true, call
///    [`record_overflow`](Self::record_overflow), compact, and retry once.
///
/// # Prompt-cache behaviour
///
/// Providers cache request prefixes, so a transformation that rewrites early
/// messages makes every later request re-pay for everything after the first
/// changed byte. The manager therefore never edits on its own initiative:
///
/// * [`prune`](Self::prune) does nothing below the prune threshold, skips
///   passes that would free less than
///   [`PruneConfig::min_savings_tokens`], and by default clears everything
///   eligible in one pass, so the prefix is rewritten once per threshold
///   crossing rather than a little on every turn.
/// * [`compact`](Self::compact) replaces the head exactly once; afterwards
///   the system prompt and the summary form a stable prefix until the next
///   compaction.
/// * Both are deterministic: identical transcripts and configuration produce
///   byte-identical output (pruning) and byte-identical summariser requests
///   (compaction), and messages outside the reported range keep their ids,
///   order and content.
#[derive(Clone, Debug)]
pub struct ContextManager {
    config: ContextConfig,
    ledger: TokenLedger,
    files: FileTracker,
    tool_tokens: u64,
    compactions: u32,
}

impl ContextManager {
    /// A manager with the given configuration.
    #[must_use]
    pub const fn new(config: ContextConfig) -> Self {
        Self {
            config,
            ledger: TokenLedger::new(),
            files: FileTracker::new(),
            tool_tokens: 0,
            compactions: 0,
        }
    }

    /// A manager with defaults derived from `budget`.
    #[must_use]
    pub fn with_budget(budget: ContextBudget) -> Self {
        Self::new(ContextConfig::new(budget))
    }

    /// The active configuration.
    #[must_use]
    pub const fn config(&self) -> &ContextConfig {
        &self.config
    }

    /// Mutable access to the configuration, e.g. to set compaction
    /// instructions for a user-requested compaction.
    pub const fn config_mut(&mut self) -> &mut ContextConfig {
        &mut self.config
    }

    /// The estimate calibration learned so far.
    #[must_use]
    pub const fn ledger(&self) -> &TokenLedger {
        &self.ledger
    }

    /// File activity of the messages already compacted away.
    #[must_use]
    pub const fn files(&self) -> &FileTracker {
        &self.files
    }

    /// Number of compactions performed by this manager.
    #[must_use]
    pub const fn compactions(&self) -> u32 {
        self.compactions
    }

    /// Calibrated estimate of the prompt tokens a request with these
    /// messages and tools would use.
    #[must_use]
    pub fn estimate(&self, messages: &[Message], tools: &[ToolSpec]) -> u64 {
        self.ledger.calibrate(estimate_messages(messages).saturating_add(estimate_tools(tools)))
    }

    /// Where a request with these messages and tools stands against the
    /// budget.
    #[must_use]
    pub fn status(&self, messages: &[Message], tools: &[ToolSpec]) -> ContextStatus {
        self.config.budget.status(self.estimate(messages, tools))
    }

    /// Remembers the size of the tool definitions sent with every request, so
    /// [`prune`](Self::prune) can account for them. Also done by
    /// [`record_usage`](Self::record_usage).
    pub fn set_tools(&mut self, tools: &[ToolSpec]) {
        self.tool_tokens = estimate_tools(tools);
    }

    /// Feeds one provider usage report into the calibration.
    ///
    /// `messages` and `tools` must be the ones sent in the request that
    /// produced `usage` — not the transcript after the reply was appended.
    pub fn record_usage(&mut self, usage: Usage, messages: &[Message], tools: &[ToolSpec]) {
        self.tool_tokens = estimate_tools(tools);
        let estimated = estimate_messages(messages).saturating_add(self.tool_tokens);
        self.ledger.observe(estimated, self.config.usage_accounting.prompt_tokens(&usage));
    }

    /// Teaches the calibration that a request the manager believed would fit
    /// was rejected as too large: the ratio is raised until the same request
    /// is estimated to fill the prompt window.
    pub fn record_overflow(&mut self, messages: &[Message], tools: &[ToolSpec]) {
        let estimated = estimate_messages(messages).saturating_add(estimate_tools(tools));
        let limit =
            self.config.budget.context_window.saturating_sub(self.config.budget.max_output_tokens);
        self.ledger.raise_to(estimated, limit);
    }

    /// Forgets the learned calibration; call when the session switches model.
    pub fn reset_calibration(&mut self) {
        self.ledger.reset();
    }

    fn message_status(&self, messages: &[Message]) -> ContextStatus {
        let raw = estimate_messages(messages).saturating_add(self.tool_tokens);
        self.config.budget.status(self.ledger.calibrate(raw))
    }

    /// Converts a prompt-token figure into the raw estimate of the messages
    /// that would produce it.
    fn raw_message_tokens(&self, prompt_tokens: u64) -> u64 {
        self.ledger.uncalibrate(prompt_tokens).saturating_sub(self.tool_tokens)
    }

    /// Prunes old tool results if the prompt has crossed the prune
    /// threshold; otherwise does nothing and returns an empty report.
    ///
    /// The tool-definition size used is the one last seen by
    /// [`set_tools`](Self::set_tools) or [`record_usage`](Self::record_usage).
    pub fn prune(&mut self, messages: &mut [Message]) -> PruneReport {
        if !self.message_status(messages).should_prune {
            let tokens = estimate_messages(messages);
            return PruneReport {
                tokens_before: tokens,
                tokens_after: tokens,
                ..Default::default()
            };
        }
        self.prune_now(messages)
    }

    /// Prunes old tool results regardless of the threshold.
    pub fn prune_now(&mut self, messages: &mut [Message]) -> PruneReport {
        let valid_before = cfg!(debug_assertions) && validate_transcript(messages).is_ok();
        let target = self.config.prune_target_tokens.map(|target| self.raw_message_tokens(target));
        let report = prune_tool_results(messages, &self.config.prune, target);
        debug_assert!(!valid_before || validate_transcript(messages).is_ok());
        report
    }

    /// Summarises the older part of the transcript and replaces `messages`
    /// with the compacted transcript.
    ///
    /// Compaction is unconditional: decide with [`status`](Self::status)
    /// first, and compact at most once per request — if
    /// [`CompactionReport::status`] still asks for compaction, the remaining
    /// content (a huge user message, say) cannot be reduced further here. On
    /// any error `messages` is left untouched. See
    /// [`compact_messages`] for the guarantees; on top of them the manager
    ///
    /// * lists the whole session's file activity in the summary, including
    ///   files from earlier compactions,
    /// * shortens oversized recent tool results if the compacted transcript
    ///   would still be over the compaction threshold, and
    /// * returns a plan for re-reading the most recently edited files.
    ///
    /// # Errors
    ///
    /// See [`compact_messages`].
    pub async fn compact(
        &mut self,
        messages: &mut Vec<Message>,
        provider: &dyn ModelProvider,
        model: &str,
        cancellation: CancellationToken,
    ) -> Result<CompactionReport, ContextError> {
        let valid_before = cfg!(debug_assertions) && validate_transcript(messages).is_ok();
        let mut session_files = self.files.clone();
        session_files.absorb(messages);
        let result = compact_messages(
            messages,
            &session_files,
            provider,
            model,
            &self.config.compaction,
            cancellation,
        )
        .await?;

        // Only the removed head leaves the transcript; the tail is absorbed
        // when a later compaction removes it.
        let head_start = result.pinned_prefix.len();
        self.files.absorb(&messages[head_start..head_start + result.removed_count]);
        self.compactions = self.compactions.saturating_add(1);

        let removed_count = result.removed_count;
        let tokens_before = result.tokens_before;
        let strategy = result.strategy.clone();
        let generation = result.generation;
        let summarizer_usage = result.summarizer_usage;
        let mut compacted = result.into_messages();

        let mut truncated_results = 0;
        if self.message_status(&compacted).should_compact {
            // The summary and the mandatory tail alone are still over the
            // compaction threshold: a recent tool output is too large for
            // this window. Shorten the largest results until there is real
            // headroom again, otherwise the very next turn would ask for
            // another compaction that has nothing left to remove.
            let budget = &self.config.budget;
            let cap = self.ledger.uncalibrate(budget.usable() / 8).max(256);
            let target = self.raw_message_tokens(budget.prune_threshold);
            truncated_results = truncate_tool_results(&mut compacted, cap, Some(target)).truncated;
        }
        debug_assert!(!valid_before || validate_transcript(&compacted).is_ok());

        let report = CompactionReport {
            removed_count,
            tokens_before,
            tokens_after: estimate_messages(&compacted),
            strategy,
            generation,
            summarizer_usage,
            truncated_results,
            restoration: session_files
                .restoration_plan(self.config.restore_max_files, self.config.restore_max_tokens),
            status: self.message_status(&compacted),
        };
        *messages = compacted;
        Ok(report)
    }

    /// Files worth re-reading given the whole session's history: activity
    /// already compacted away plus what `messages` still shows.
    #[must_use]
    pub fn restoration_plan(&self, messages: &[Message]) -> RestorationPlan {
        let mut files = self.files.clone();
        files.absorb(messages);
        files.restoration_plan(self.config.restore_max_files, self.config.restore_max_tokens)
    }
}

#[cfg(test)]
mod tests {
    use harness_core::Role;
    use harness_provider::ScriptedProvider;
    use serde_json::json;

    use super::*;
    use crate::{
        prune::is_pruned,
        summary::parse_summary_message,
        testkit::{call, result},
        testprovider::{RecordingProvider, Reply},
        tokens::estimate_message,
    };

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file from the workspace.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }]
    }

    /// `steps` read/edit steps over a rotating set of files.
    fn session(steps: usize, lines: usize) -> Vec<Message> {
        let mut messages = vec![Message::user("Refactor the crate. Do NOT rename modules.")];
        for step in 0..steps {
            let path = format!("src/module_{}.rs", step % 7);
            let (read, edit) = (format!("r{step}"), format!("e{step}"));
            messages.push(Message::assistant("").with_tool_calls(vec![call(
                &read,
                "read_file",
                json!({"path": path}),
            )]));
            messages.push(result(
                &read,
                "read_file",
                "    let x = compute(y)?;\n".repeat(lines),
                false,
            ));
            messages.push(Message::assistant("").with_tool_calls(vec![call(
                &edit,
                "edit_file",
                json!({"path": path, "old_string": "x", "new_string": "z"}),
            )]));
            messages.push(result(&edit, "edit_file", "ok", false));
        }
        messages
    }

    fn small_manager() -> ContextManager {
        ContextManager::with_budget(ContextBudget::new(32_000, 4_000))
    }

    #[test]
    fn defaults_scale_with_the_window() {
        let large = ContextConfig::new(ContextBudget::new(200_000, 16_000));
        assert_eq!(large.prune.protect_recent_tokens, 40_000);
        assert_eq!(large.compaction.keep_recent_tokens, 20_000);
        assert_eq!(large.compaction.summary_max_output_tokens, 8_192);
        assert_eq!(large.compaction.summarizer_input_tokens, 200_000 - 8_192 - 10_000);
        assert_eq!(large.restore_max_tokens, 21_750);

        let small = ContextConfig::new(ContextBudget::new(32_000, 4_000));
        let usable = small.budget.usable();
        assert_eq!(usable, 26_400);
        assert_eq!(small.prune.protect_recent_tokens, usable / 4);
        assert_eq!(small.prune.min_savings_tokens, usable / 8);
        assert_eq!(small.compaction.keep_recent_tokens, usable / 5);
        assert_eq!(small.compaction.summary_max_output_tokens, 4_000);
        assert_eq!(small.compaction.summarizer_input_tokens, 32_000 - 4_000 - 1_600);

        let huge = ContextConfig::new(ContextBudget::new(1_000_000, 64_000));
        assert_eq!(huge.compaction.summarizer_input_tokens, 200_000);
        let tiny = ContextConfig::new(ContextBudget::new(2_000, 100));
        assert_eq!(tiny.compaction.summary_max_output_tokens, 512);
    }

    #[test]
    fn status_counts_messages_and_tools_through_the_ledger() {
        let mut manager = small_manager();
        let messages = session(4, 40);
        let raw = estimate_messages(&messages) + estimate_tools(&tools());
        assert_eq!(manager.estimate(&messages, &tools()), raw);
        assert_eq!(manager.status(&messages, &tools()).used, raw);
        assert!(manager.status(&messages, &[]).used < raw);

        // The provider reports 25% more than estimated; estimates follow.
        let reported = Usage { input_tokens: raw + raw / 4, output_tokens: 50, ..Usage::default() };
        manager.record_usage(reported, &messages, &tools());
        assert!((manager.ledger().ratio() - 1.25).abs() < 0.001);
        let calibrated = manager.estimate(&messages, &tools());
        assert!(calibrated.abs_diff(raw + raw / 4) <= 1);

        manager.reset_calibration();
        assert_eq!(manager.estimate(&messages, &tools()), raw);
    }

    #[test]
    fn usage_accounting_is_configurable() {
        let messages = session(4, 40);
        let raw = estimate_messages(&messages);
        let usage = Usage {
            input_tokens: raw,
            output_tokens: 1,
            cache_read_tokens: raw / 2,
            cache_write_tokens: 0,
        };
        let mut inclusive = small_manager();
        inclusive.record_usage(usage, &messages, &[]);
        assert!((inclusive.ledger().ratio() - 1.0).abs() < 0.001);

        let mut exclusive = small_manager();
        exclusive.config_mut().usage_accounting = UsageAccounting::CacheExclusive;
        exclusive.record_usage(usage, &messages, &[]);
        assert!((exclusive.ledger().ratio() - 1.5).abs() < 0.001);
    }

    #[test]
    fn overflow_raises_the_calibration_until_the_request_no_longer_fits() {
        let mut manager = small_manager();
        let messages = session(26, 60);
        let before = manager.status(&messages, &tools());
        assert!(before.used > 15_000 && !before.must_compact, "{before:?}");
        manager.record_overflow(&messages, &tools());
        let status = manager.status(&messages, &tools());
        assert!(status.must_compact, "{status:?}");
        assert!(status.used >= 28_000);
        // A second identical report changes nothing further.
        let ratio = manager.ledger().ratio();
        manager.record_overflow(&messages, &tools());
        assert!((manager.ledger().ratio() - ratio).abs() < 1e-9);
    }

    #[test]
    fn prune_waits_for_the_threshold() {
        let mut manager = small_manager();
        let mut below = session(4, 40);
        let untouched = below.clone();
        let report = manager.prune(&mut below);
        assert!(report.is_noop());
        assert_eq!(report.tokens_before, estimate_messages(&untouched));
        assert_eq!(report.tokens_after, report.tokens_before);
        assert_eq!(below, untouched);

        let mut above = session(40, 40);
        assert!(manager.status(&above, &[]).should_prune);
        let report = manager.prune(&mut above);
        assert!(report.pruned + report.deduplicated > 0);
        assert!(!manager.status(&above, &[]).should_prune);
        assert_eq!(validate_transcript(&above), Ok(()));
        // Nothing left to do: the next call leaves the cached prefix alone.
        let settled = above.clone();
        assert!(manager.prune_now(&mut above).is_noop());
        assert_eq!(above, settled);
    }

    #[test]
    fn prune_now_ignores_the_threshold() {
        let mut manager = small_manager();
        manager.config_mut().prune.min_savings_tokens = 0;
        manager.config_mut().prune.protect_recent_tokens = 0;
        let mut messages = session(6, 40);
        assert!(!manager.status(&messages, &[]).should_prune);
        let report = manager.prune_now(&mut messages);
        assert!(report.deduplicated > 0);
    }

    #[test]
    fn prune_target_stops_early_and_accounts_for_tools_and_calibration() {
        let mut manager = small_manager();
        manager.config_mut().prune.deduplicate = false;
        manager.config_mut().prune.min_savings_tokens = 0;
        let mut all = session(40, 40);
        let mut some = all.clone();
        let everything = manager.prune(&mut all);

        let before = manager.status(&some, &[]).used;
        manager.config_mut().prune_target_tokens = Some(before - 1_000);
        let partial = manager.prune(&mut some);
        assert!(partial.pruned >= 1 && partial.pruned < everything.pruned);
        assert!(manager.status(&some, &[]).used <= before - 1_000);

        // With tools and a ratio of 2, the same target leaves half the room.
        let mut calibrated = small_manager();
        calibrated.config_mut().prune.deduplicate = false;
        calibrated.config_mut().prune.min_savings_tokens = 0;
        let mut messages = session(40, 40);
        let raw = estimate_messages(&messages) + estimate_tools(&tools());
        calibrated.record_usage(
            Usage { input_tokens: raw * 2, ..Usage::default() },
            &messages,
            &tools(),
        );
        let before = calibrated.status(&messages, &tools()).used;
        assert!(before > 30_000, "before = {before}");
        calibrated.config_mut().prune_target_tokens = Some(before - 6_000);
        let report = calibrated.prune(&mut messages);
        assert!(report.pruned >= 1 && report.pruned < everything.pruned);
        let used = calibrated.status(&messages, &tools()).used;
        assert!(used <= before - 6_000, "used = {used}");
        // Largest-first stops as soon as the target is met: one more result
        // (about 700 calibrated tokens) would have been unnecessary.
        assert!(used > before - 6_000 - 800, "used = {used}");
    }

    #[tokio::test]
    async fn compact_replaces_the_transcript_and_reports() {
        let mut manager = small_manager();
        let mut messages = session(40, 40);
        let original = messages.clone();
        let provider = ScriptedProvider::text("<summary>## 1. goals\nRefactor.</summary>");
        let report = manager
            .compact(&mut messages, &provider, "model", CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(manager.compactions(), 1);
        assert_eq!(report.generation, 1);
        assert_eq!(report.strategy, SummaryStrategy::Model { calls: 1, digested_chunks: 0 });
        assert_eq!(report.tokens_before, estimate_messages(&original));
        assert_eq!(report.tokens_after, estimate_messages(&messages));
        assert_eq!(messages.len(), original.len() - report.removed_count + 1);
        assert_eq!(report.truncated_results, 0);
        assert!(!report.status.should_compact, "{:?}", report.status);
        assert_eq!(report.status, manager.status(&messages, &[]));
        assert!(parse_summary_message(&messages[0]).is_some());
        assert_eq!(validate_transcript(&messages), Ok(()));
        // The verbatim tail fits its budget.
        let tail = estimate_messages(&messages[1..]);
        assert!(tail <= manager.config().compaction.keep_recent_tokens);
    }

    #[tokio::test]
    async fn file_history_survives_repeated_compaction() {
        let mut manager = small_manager();
        manager.config_mut().compaction.keep_recent_tokens = 0;
        let mut messages = session(10, 10);
        let provider = RecordingProvider::new([
            Reply::text("<summary>one</summary>"),
            Reply::text("<summary>two</summary>"),
        ]);
        let first = manager
            .compact(&mut messages, &provider, "model", CancellationToken::new())
            .await
            .unwrap();
        // Seven files were edited; the plan lists the five most recent.
        let restored: Vec<&str> =
            first.restoration.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(
            restored,
            [
                "src/module_2.rs",
                "src/module_1.rs",
                "src/module_0.rs",
                "src/module_6.rs",
                "src/module_5.rs"
            ]
        );
        assert!(first.restoration.total_tokens <= manager.config().restore_max_tokens);
        // The last step is still in the transcript, so its file is not yet
        // part of the compacted history.
        assert_eq!(manager.files().len(), 7);
        assert_eq!(manager.files().get("src/module_2.rs").unwrap().writes, 1);

        messages.push(Message::assistant("").with_tool_calls(vec![call(
            "new",
            "write_file",
            json!({"path": "src/new.rs", "content": "x"}),
        )]));
        messages.push(result("new", "write_file", "ok", false));
        messages.push(Message::assistant("Created src/new.rs."));
        assert_eq!(manager.restoration_plan(&messages).files[0].path, "src/new.rs");

        let second = manager
            .compact(&mut messages, &provider, "model", CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(second.generation, 2);
        assert_eq!(manager.compactions(), 2);
        assert_eq!(second.restoration.files[0].path, "src/new.rs");
        // The second summary prompt still lists files that only appear in
        // messages removed by the first compaction.
        let prompt = provider.prompt(1);
        assert!(prompt.starts_with("<previous_summary>\none\n"));
        assert!(prompt.contains("- src/new.rs\n"));
        assert!(prompt.contains("- src/module_3.rs\n"));
        assert_eq!(manager.files().get("src/module_2.rs").unwrap().writes, 2);
    }

    #[tokio::test]
    async fn failed_or_cancelled_compaction_leaves_everything_untouched() {
        let mut manager = small_manager();
        manager.config_mut().compaction.fallback_on_error = false;
        manager.config_mut().compaction.keep_recent_tokens = 0;
        let mut messages = session(10, 10);
        let original = messages.clone();
        let provider = RecordingProvider::new([Reply::server_error()]);
        let error = manager
            .compact(&mut messages, &provider, "model", CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(error, ContextError::Summarizer(_)));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let error =
            manager.compact(&mut messages, &provider, "model", cancelled).await.unwrap_err();
        assert_eq!(error, ContextError::Cancelled);

        assert_eq!(messages, original);
        assert_eq!(manager.compactions(), 0);
        assert!(manager.files().is_empty());
    }

    #[tokio::test]
    async fn provider_outage_still_compacts_through_the_digest() {
        let mut manager = small_manager();
        let mut messages = session(40, 40);
        let provider = RecordingProvider::new([Reply::server_error()]);
        let report = manager
            .compact(&mut messages, &provider, "model", CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(report.strategy, SummaryStrategy::Fallback { .. }));
        assert!(!report.status.must_compact);
        assert!(messages[0].text().contains("  > Refactor the crate. Do NOT rename modules."));
        assert_eq!(validate_transcript(&messages), Ok(()));
    }

    #[tokio::test]
    async fn oversized_recent_output_is_truncated_after_compaction() {
        let mut manager = small_manager();
        let mut messages = session(5, 10);
        messages.push(Message::assistant("").with_tool_calls(vec![call(
            "big",
            "run_command",
            json!({"command": "cat huge.log"}),
        )]));
        messages.push(result(
            "big",
            "run_command",
            "log line with some detail\n".repeat(20_000),
            false,
        ));
        assert!(manager.status(&messages, &[]).must_compact);
        let provider = ScriptedProvider::text("<summary>s</summary>");
        let report = manager
            .compact(&mut messages, &provider, "model", CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(report.truncated_results, 1);
        assert!(!report.status.should_compact, "{:?}", report.status);
        let last = messages.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert!(!is_pruned(last));
        assert!(last.text().starts_with("log line with some detail\n"));
        assert!(last.text().contains("omitted …]"));
        assert!(estimate_message(last) <= manager.config().budget.usable() / 8);
        assert_eq!(validate_transcript(&messages), Ok(()));
    }
}
