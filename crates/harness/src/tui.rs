//! Hosting the full-screen terminal UI.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use async_trait::async_trait;
use harness_core::ToolCallId;
use harness_ext::CommandCatalog;
use harness_runtime::{ApprovalHandler, ApprovalRequest, ApprovalResponse};
use harness_tui::{
    ApprovalChoice, ApprovalDeliveryError, ApprovalResponder, CheckpointCommands, CustomCommands,
    ThemeName, TuiOptions,
};
use tokio::sync::oneshot;

use crate::{app::App, cli::AgentArgs};

/// One approval that is waiting for the other side.
enum Slot {
    /// The runtime is waiting for the user's choice.
    Waiting(oneshot::Sender<ApprovalChoice>),
    /// The user answered before the runtime started waiting.
    Answered(ApprovalChoice),
}

/// Connects the runtime's approval requests to the choices made in the TUI's
/// approval modal. The runtime announces a request with an event (which opens
/// the modal) and then waits here; the modal answers through the
/// [`ApprovalResponder`] side. The two sides may arrive in either order.
#[derive(Default)]
pub struct ApprovalBridge {
    slots: Mutex<HashMap<ToolCallId, Slot>>,
}

impl ApprovalBridge {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn slots(&self) -> std::sync::MutexGuard<'_, HashMap<ToolCallId, Slot>> {
        self.slots.lock().expect("approval bridge lock poisoned")
    }
}

fn to_runtime(choice: ApprovalChoice) -> ApprovalResponse {
    match choice {
        ApprovalChoice::AllowOnce => ApprovalResponse::AllowOnce,
        ApprovalChoice::AllowSession => ApprovalResponse::AllowAlways,
        ApprovalChoice::Deny => ApprovalResponse::Deny { feedback: None },
        ApprovalChoice::DenyWithFeedback(feedback) => {
            ApprovalResponse::Deny { feedback: Some(feedback) }
        }
    }
}

#[async_trait]
impl ApprovalHandler for ApprovalBridge {
    async fn request(&self, request: ApprovalRequest) -> ApprovalResponse {
        let id = request.call.id.clone();
        let receiver = {
            let mut slots = self.slots();
            if let Some(Slot::Answered(choice)) = slots.remove(&id) {
                return to_runtime(choice);
            }
            let (sender, receiver) = oneshot::channel();
            slots.insert(id.clone(), Slot::Waiting(sender));
            receiver
        };
        // If this future is dropped (the run was cancelled) the slot must not
        // linger and swallow a later answer.
        let cleanup = RemoveOnDrop { bridge: self, id };
        let choice = receiver.await;
        drop(cleanup);
        // A dropped sender means the UI went away: nobody can approve.
        choice.map_or(ApprovalResponse::Deny { feedback: None }, to_runtime)
    }

    /// The dialog opens on the session's own events, which a sub-agent's
    /// requests never appear in.
    fn serves_subagents(&self) -> bool {
        false
    }
}

struct RemoveOnDrop<'a> {
    bridge: &'a ApprovalBridge,
    id: ToolCallId,
}

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        self.bridge.slots().remove(&self.id);
    }
}

impl ApprovalResponder for ApprovalBridge {
    fn respond(
        &self,
        response: harness_tui::ApprovalResponse,
    ) -> Result<(), ApprovalDeliveryError> {
        let mut slots = self.slots();
        match slots.remove(&response.call_id) {
            Some(Slot::Waiting(sender)) => {
                sender.send(response.choice).map_err(|_| ApprovalDeliveryError::Closed)
            }
            Some(Slot::Answered(_)) | None => {
                slots.insert(response.call_id, Slot::Answered(response.choice));
                Ok(())
            }
        }
    }
}

/// The user's and project's slash commands, offered in the UI's completion
/// popup and expanded into prompts when submitted.
struct ProjectCommands {
    catalog: CommandCatalog,
    workspace: PathBuf,
}

impl CustomCommands for ProjectCommands {
    fn list(&self) -> Vec<(String, String)> {
        self.catalog
            .commands()
            .iter()
            .map(|command| (command.name.clone(), command.description.clone()))
            .collect()
    }

    fn expand(&self, line: &str) -> Option<Result<String, String>> {
        let expanded = self.catalog.expand_input(line.trim(), &self.workspace)?;
        Some(expanded.map(|command| command.prompt).map_err(|error| error.to_string()))
    }
}

/// Run the terminal UI until the user quits.
pub async fn run(
    app: &App,
    args: &AgentArgs,
    bridge: Arc<ApprovalBridge>,
    theme: Option<ThemeName>,
    mouse: bool,
) -> Result<()> {
    let session = app.open_session(args).await?;
    let options = TuiOptions::default()
        .with_theme(theme)
        .with_data_dir(app.data_dir.clone())
        .with_pricing(app.selection.pricing)
        .with_context_window(app.context_window)
        .with_mouse(mouse)
        .with_command_handler(Arc::new(CheckpointCommands::new(app.data_dir.join("checkpoints"))))
        .with_approval_responder(bridge)
        .with_custom_commands(Arc::new(ProjectCommands {
            catalog: app.commands.clone(),
            workspace: app.workspace.clone(),
        }));
    harness_tui::run(app.agent.clone(), session, options).await
}

#[cfg(test)]
mod tests {
    use harness_core::{SessionId, ToolCall, ToolKind};
    use serde_json::json;

    use super::*;

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            session_id: harness_core::SessionId::new(),
            call: ToolCall::new("write_file", json!({"path": "a"})),
            kind: ToolKind::Edit,
            reason: "edit tool requires approval".into(),
            subject: Some("a".into()),
        }
    }

    fn answer(call_id: ToolCallId, choice: ApprovalChoice) -> harness_tui::ApprovalResponse {
        harness_tui::ApprovalResponse { session_id: SessionId::new(), call_id, choice }
    }

    #[tokio::test]
    async fn a_choice_made_in_the_modal_reaches_the_waiting_runtime() {
        let bridge = ApprovalBridge::new();
        let request = request();
        let id = request.call.id.clone();
        let waiting = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.request(request).await }
        });
        // Let the runtime side register before answering.
        while bridge.slots().is_empty() {
            tokio::task::yield_now().await;
        }
        bridge.respond(answer(id, ApprovalChoice::AllowSession)).unwrap();
        assert_eq!(waiting.await.unwrap(), ApprovalResponse::AllowAlways);
        assert!(bridge.slots().is_empty());
    }

    #[tokio::test]
    async fn an_answer_that_arrives_first_is_kept_for_the_request() {
        let bridge = ApprovalBridge::new();
        let request = request();
        let feedback = ApprovalChoice::DenyWithFeedback("use staging".into());
        bridge.respond(answer(request.call.id.clone(), feedback)).unwrap();
        assert_eq!(
            bridge.request(request).await,
            ApprovalResponse::Deny { feedback: Some("use staging".into()) }
        );
        assert!(bridge.slots().is_empty());
    }

    #[tokio::test]
    async fn a_cancelled_request_leaves_nothing_behind() {
        let bridge = ApprovalBridge::new();
        let request = request();
        let waiting = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.request(request).await }
        });
        while bridge.slots().is_empty() {
            tokio::task::yield_now().await;
        }
        waiting.abort();
        let _ = waiting.await;
        assert!(bridge.slots().is_empty(), "the abandoned slot is removed");
    }

    #[test]
    fn project_commands_are_listed_and_expanded_for_the_ui() {
        let workspace = tempfile::tempdir().unwrap();
        let directory = workspace.path().join(".harness/commands");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("review.md"),
            "---\ndescription: Review a file.\n---\nReview $ARGUMENTS carefully.\n",
        )
        .unwrap();
        let (catalog, diagnostics) = CommandCatalog::discover(workspace.path(), None);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let commands = ProjectCommands { catalog, workspace: workspace.path().to_path_buf() };

        assert_eq!(commands.list(), [("review".to_owned(), "Review a file.".to_owned())]);
        assert_eq!(
            commands.expand("/review src/lib.rs").unwrap().unwrap().trim(),
            "Review src/lib.rs carefully."
        );
        assert!(commands.expand("/unknown").is_none());
        assert!(commands.expand("plain text").is_none());
    }

    #[test]
    fn every_modal_choice_maps_to_a_runtime_response() {
        assert_eq!(to_runtime(ApprovalChoice::AllowOnce), ApprovalResponse::AllowOnce);
        assert_eq!(to_runtime(ApprovalChoice::AllowSession), ApprovalResponse::AllowAlways);
        assert_eq!(to_runtime(ApprovalChoice::Deny), ApprovalResponse::Deny { feedback: None });
    }
}
