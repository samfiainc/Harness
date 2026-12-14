use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{Message, SessionId, Usage};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Running,
    WaitingForApproval,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub title: String,
    pub workspace: PathBuf,
    pub model: String,
    pub status: SessionStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub usage: Usage,
    pub next_sequence: u64,
}

impl Session {
    #[must_use]
    pub fn new(workspace: PathBuf, model: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            id: SessionId::new(),
            title: "New session".into(),
            workspace,
            model: model.into(),
            status: SessionStatus::Idle,
            created_at: now,
            updated_at: now,
            messages: Vec::new(),
            usage: Usage::default(),
            next_sequence: 1,
        }
    }

    pub fn push(&mut self, message: Message) {
        if self.title == "New session" && message.role == crate::Role::User {
            self.title = make_title(&message.text());
        }
        self.messages.push(message);
        self.updated_at = Utc::now();
    }
}

fn make_title(input: &str) -> String {
    const MAX_CHARS: usize = 64;
    let single_line = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= MAX_CHARS {
        return single_line;
    }
    let truncated = single_line.chars().take(MAX_CHARS - 1).collect::<String>();
    format!("{}…", truncated.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_user_message_creates_compact_unicode_safe_title() {
        let mut session = Session::new(PathBuf::from("/workspace"), "mock");
        session.push(Message::user("  Fix\n the   harness  "));
        assert_eq!(session.title, "Fix the harness");
        session.push(Message::user(format!("{} suffix", "界".repeat(100))));
        assert_eq!(session.title, "Fix the harness");
    }
}
