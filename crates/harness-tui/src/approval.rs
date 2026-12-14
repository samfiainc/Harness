//! Tool approval: the modal's state and the seam that delivers the user's decision.

use std::fmt;

use harness_core::{SessionId, ToolCallId};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::InputState;

/// What the user decided about one tool call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApprovalChoice {
    /// Run this call; ask again next time.
    AllowOnce,
    /// Run this call and equivalent ones for the rest of the session.
    AllowSession,
    /// Do not run this call.
    Deny,
    /// Do not run this call, and tell the model why or what to do instead.
    DenyWithFeedback(String),
}

impl ApprovalChoice {
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowSession)
    }
}

/// A decision addressed to the run that asked for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalResponse {
    pub session_id: SessionId,
    pub call_id: ToolCallId,
    pub choice: ApprovalChoice,
}

/// Why a decision could not be handed to the runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalDeliveryError {
    /// No responder was wired into [`crate::TuiOptions`].
    NotConfigured,
    /// The receiving side has gone away.
    Closed,
}

impl fmt::Display for ApprovalDeliveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotConfigured => "approvals are not connected to the runtime in this build",
            Self::Closed => "the runtime is no longer listening for approval decisions",
        })
    }
}

impl std::error::Error for ApprovalDeliveryError {}

/// The seam through which approval decisions reach the runtime. `respond` must not block:
/// it is called on the interface's event loop.
pub trait ApprovalResponder: Send + Sync {
    fn respond(&self, response: ApprovalResponse) -> Result<(), ApprovalDeliveryError>;
}

/// The default responder, which reports that approvals are not wired up.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnconfiguredApprovals;

impl ApprovalResponder for UnconfiguredApprovals {
    fn respond(&self, _response: ApprovalResponse) -> Result<(), ApprovalDeliveryError> {
        Err(ApprovalDeliveryError::NotConfigured)
    }
}

/// Delivers decisions over an unbounded channel. Create a connected pair with
/// [`ChannelApprovalResponder::channel`] and hand the receiver to the runtime.
#[derive(Clone, Debug)]
pub struct ChannelApprovalResponder(mpsc::UnboundedSender<ApprovalResponse>);

impl ChannelApprovalResponder {
    #[must_use]
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<ApprovalResponse>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (Self(sender), receiver)
    }
}

impl ApprovalResponder for ChannelApprovalResponder {
    fn respond(&self, response: ApprovalResponse) -> Result<(), ApprovalDeliveryError> {
        self.0.send(response).map_err(|_| ApprovalDeliveryError::Closed)
    }
}

/// A tool call waiting for the user's permission.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalRequest {
    pub call_id: ToolCallId,
    /// Why the runtime is asking.
    pub reason: String,
    /// The tool's name, when the call has been announced.
    pub tool_name: Option<String>,
    pub arguments: Value,
}

/// Labels of the modal's choices, in display order.
pub const APPROVAL_OPTIONS: [&str; 4] =
    ["Allow once", "Allow for this session", "Deny", "Deny and tell the model what to do instead"];

/// Interaction state of the approval modal for one request.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalModal {
    request: ApprovalRequest,
    selected: usize,
    feedback: Option<InputState>,
}

impl ApprovalModal {
    #[must_use]
    pub fn new(request: ApprovalRequest) -> Self {
        Self { request, selected: 0, feedback: None }
    }

    #[must_use]
    pub const fn request(&self) -> &ApprovalRequest {
        &self.request
    }

    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    /// The feedback editor, while the user is typing a reason for denying.
    #[must_use]
    pub const fn feedback(&self) -> Option<&InputState> {
        self.feedback.as_ref()
    }

    pub fn feedback_mut(&mut self) -> Option<&mut InputState> {
        self.feedback.as_mut()
    }

    pub fn select_previous(&mut self) {
        self.selected = self.selected.checked_sub(1).unwrap_or(APPROVAL_OPTIONS.len() - 1);
    }

    pub fn select_next(&mut self) {
        self.selected = (self.selected + 1) % APPROVAL_OPTIONS.len();
    }

    /// Selects an option by index and confirms it, as the digit shortcuts do.
    pub fn choose(&mut self, index: usize) -> Option<ApprovalChoice> {
        if index >= APPROVAL_OPTIONS.len() {
            return None;
        }
        self.selected = index;
        self.confirm()
    }

    /// Confirms the selection. Returns `None` when more input is needed: choosing "deny
    /// with feedback" first opens the feedback editor, and empty feedback is not sent.
    pub fn confirm(&mut self) -> Option<ApprovalChoice> {
        if let Some(feedback) = &self.feedback {
            let text = feedback.value().trim();
            return (!text.is_empty()).then(|| ApprovalChoice::DenyWithFeedback(text.to_owned()));
        }
        match self.selected {
            0 => Some(ApprovalChoice::AllowOnce),
            1 => Some(ApprovalChoice::AllowSession),
            2 => Some(ApprovalChoice::Deny),
            _ => {
                self.feedback = Some(InputState::default());
                None
            }
        }
    }

    /// Handles Escape: leaves the feedback editor if open, otherwise denies.
    pub fn cancel(&mut self) -> Option<ApprovalChoice> {
        if self.feedback.take().is_some() { None } else { Some(ApprovalChoice::Deny) }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn modal() -> ApprovalModal {
        ApprovalModal::new(ApprovalRequest {
            call_id: "call-1".into(),
            reason: "writes outside the workspace".into(),
            tool_name: Some("write_file".into()),
            arguments: json!({"path": "/etc/hosts"}),
        })
    }

    #[test]
    fn selection_wraps_and_confirms_the_highlighted_option() {
        let mut modal = modal();
        assert_eq!(modal.confirm(), Some(ApprovalChoice::AllowOnce));
        modal.select_next();
        assert_eq!(modal.confirm(), Some(ApprovalChoice::AllowSession));
        modal.select_previous();
        modal.select_previous();
        assert_eq!(modal.selected(), APPROVAL_OPTIONS.len() - 1);
        modal.select_next();
        assert_eq!(modal.selected(), 0);
        assert_eq!(modal.choose(2), Some(ApprovalChoice::Deny));
        assert_eq!(modal.choose(9), None);
        assert_eq!(modal.selected(), 2);
    }

    #[test]
    fn deny_with_feedback_requires_non_empty_text() {
        let mut modal = modal();
        assert_eq!(modal.choose(3), None);
        assert!(modal.feedback().is_some());
        assert_eq!(modal.confirm(), None, "empty feedback is not sent");
        modal.feedback_mut().unwrap().insert_str("  use the staging config  ");
        assert_eq!(
            modal.confirm(),
            Some(ApprovalChoice::DenyWithFeedback("use the staging config".into()))
        );
    }

    #[test]
    fn escape_leaves_feedback_first_and_then_denies() {
        let mut modal = modal();
        modal.choose(3);
        assert_eq!(modal.cancel(), None);
        assert!(modal.feedback().is_none());
        assert_eq!(modal.cancel(), Some(ApprovalChoice::Deny));
    }

    #[test]
    fn responders_deliver_or_report_why_not() {
        let response = ApprovalResponse {
            session_id: SessionId::new(),
            call_id: "call-1".into(),
            choice: ApprovalChoice::AllowSession,
        };
        assert!(response.choice.is_allowed());
        assert!(!ApprovalChoice::DenyWithFeedback("no".into()).is_allowed());

        let error = UnconfiguredApprovals.respond(response.clone()).unwrap_err();
        assert_eq!(error, ApprovalDeliveryError::NotConfigured);
        assert!(error.to_string().contains("not connected"));

        let (responder, mut receiver) = ChannelApprovalResponder::channel();
        responder.respond(response.clone()).unwrap();
        assert_eq!(receiver.try_recv().unwrap(), response);
        drop(receiver);
        assert_eq!(responder.respond(response), Err(ApprovalDeliveryError::Closed));
    }
}
