use harness_core::Event;
use thiserror::Error;

/// The result of reading an append-only JSONL event journal.
///
/// Events after the first damaged record are not read. When `recovery` is set,
/// `valid_prefix_len` is the byte length that can be retained by an explicit
/// repair operation. Reading a journal never performs that repair itself.
#[derive(Clone, Debug, PartialEq)]
#[must_use = "journal recovery information must be inspected"]
pub struct JournalRead {
    pub events: Vec<Event>,
    pub valid_prefix_len: usize,
    pub recovery: Option<JournalIssue>,
}

impl JournalRead {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.recovery.is_none()
    }
}

/// The first issue that prevented a journal from being read in full.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum JournalIssue {
    #[error("truncated final journal line {line} at byte offset {offset}")]
    TruncatedFinalLine { line: usize, offset: usize },
    #[error("invalid JSON in journal line {line} at byte offset {offset}: {message}")]
    InvalidJson { line: usize, offset: usize, message: String },
}

impl JournalIssue {
    /// Zero-based byte offset of the rejected record.
    #[must_use]
    pub fn offset(&self) -> usize {
        match *self {
            Self::TruncatedFinalLine { offset, .. } | Self::InvalidJson { offset, .. } => offset,
        }
    }

    /// One-based line number of the rejected record.
    #[must_use]
    pub fn line(&self) -> usize {
        match *self {
            Self::TruncatedFinalLine { line, .. } | Self::InvalidJson { line, .. } => line,
        }
    }
}

/// Reads the complete prefix of a newline-delimited JSON event journal.
///
/// Records must end in a newline, including the last record. This makes an
/// unterminated tail conservatively recoverable as an interrupted append, even
/// when its bytes happen to contain valid JSON. Empty lines are not skipped.
#[must_use = "journal recovery information must be inspected"]
pub fn read_journal(bytes: &[u8]) -> JournalRead {
    let mut events = Vec::new();
    let mut offset = 0;
    let mut line_number = 1;
    let mut recovery = None;

    while offset < bytes.len() {
        let Some(relative_newline) = bytes[offset..].iter().position(|byte| *byte == b'\n') else {
            recovery = Some(JournalIssue::TruncatedFinalLine { line: line_number, offset });
            break;
        };
        let newline = offset + relative_newline;
        let line = &bytes[offset..newline];

        match serde_json::from_slice::<Event>(line) {
            Ok(event) => events.push(event),
            Err(error) => {
                recovery = Some(JournalIssue::InvalidJson {
                    line: line_number,
                    offset,
                    message: error.to_string(),
                });
                break;
            }
        }

        offset = newline + 1;
        line_number += 1;
    }

    JournalRead { events, valid_prefix_len: offset, recovery }
}

#[cfg(test)]
mod tests {
    use harness_core::{EventKind, SessionId};

    use super::*;

    fn event_line(sequence: u64) -> Vec<u8> {
        let event = Event::new(SessionId::new(), sequence, EventKind::RunCancelled);
        let mut line = serde_json::to_vec(&event).unwrap();
        line.push(b'\n');
        line
    }

    #[test]
    fn reads_a_complete_journal() {
        let mut bytes = event_line(1);
        bytes.extend(event_line(2));

        let journal = read_journal(&bytes);

        assert!(journal.is_complete());
        assert_eq!(journal.valid_prefix_len, bytes.len());
        assert_eq!(journal.events.len(), 2);
        assert_eq!(journal.recovery, None);
    }

    #[test]
    fn recovers_the_complete_prefix_before_invalid_json() {
        let first = event_line(1);
        let mut bytes = first.clone();
        bytes.extend(b"{not json}\n");
        bytes.extend(event_line(3));

        let journal = read_journal(&bytes);

        assert_eq!(journal.events.len(), 1);
        assert_eq!(journal.valid_prefix_len, first.len());
        assert!(matches!(
            journal.recovery,
            Some(JournalIssue::InvalidJson { line: 2, offset, .. }) if offset == first.len()
        ));
    }

    #[test]
    fn classifies_an_unterminated_final_line_as_truncated() {
        let first = event_line(1);
        let mut bytes = first.clone();
        bytes.extend(b"{\"sequence\":");

        let journal = read_journal(&bytes);

        assert_eq!(journal.events.len(), 1);
        assert_eq!(journal.valid_prefix_len, first.len());
        assert_eq!(
            journal.recovery,
            Some(JournalIssue::TruncatedFinalLine { line: 2, offset: first.len() })
        );
    }

    #[test]
    fn does_not_commit_valid_json_without_its_record_delimiter() {
        let mut bytes = event_line(1);
        bytes.pop();

        let journal = read_journal(&bytes);

        assert!(journal.events.is_empty());
        assert_eq!(journal.valid_prefix_len, 0);
        assert_eq!(journal.recovery, Some(JournalIssue::TruncatedFinalLine { line: 1, offset: 0 }));
    }

    #[test]
    fn an_empty_journal_is_complete() {
        let journal = read_journal(&[]);

        assert!(journal.is_complete());
        assert!(journal.events.is_empty());
        assert_eq!(journal.valid_prefix_len, 0);
    }
}
