use std::io::{self, Read, Seek, SeekFrom};

use harness_core::Event;
use serde::Deserialize;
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
    #[error(
        "event sequence conflict in journal line {line} at byte offset {offset}: expected {expected}, got {actual}"
    )]
    SequenceMismatch { line: usize, offset: usize, expected: u64, actual: u64 },
}

impl JournalIssue {
    /// Zero-based byte offset of the rejected record.
    #[must_use]
    pub fn offset(&self) -> usize {
        match *self {
            Self::TruncatedFinalLine { offset, .. }
            | Self::InvalidJson { offset, .. }
            | Self::SequenceMismatch { offset, .. } => offset,
        }
    }

    /// One-based line number of the rejected record.
    #[must_use]
    pub fn line(&self) -> usize {
        match *self {
            Self::TruncatedFinalLine { line, .. }
            | Self::InvalidJson { line, .. }
            | Self::SequenceMismatch { line, .. } => line,
        }
    }
}

/// Reads the complete prefix of a newline-delimited JSON event journal.
///
/// Records must end in a newline, including the last record. This makes an
/// unterminated tail conservatively recoverable as an interrupted append, even
/// when its bytes happen to contain valid JSON. Empty lines are not skipped.
/// Event sequences must be contiguous and start at 1.
#[must_use = "journal recovery information must be inspected"]
pub fn read_journal(bytes: &[u8]) -> JournalRead {
    scan(bytes, SequenceCheck::Contiguous)
}

/// Reads every complete record of a journal without validating sequences.
///
/// This is [`read_journal`] for callers that validate ordering themselves
/// (replay and verification report sequence problems with more context). A
/// truncated final line or an unparseable record still ends the read and is
/// reported through [`JournalRead::recovery`];
/// [`JournalIssue::SequenceMismatch`] is never returned.
#[must_use = "journal recovery information must be inspected"]
pub fn read_journal_records(bytes: &[u8]) -> JournalRead {
    scan(bytes, SequenceCheck::Unchecked)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SequenceCheck {
    Contiguous,
    Unchecked,
}

fn scan(bytes: &[u8], check: SequenceCheck) -> JournalRead {
    let mut events = Vec::new();
    let mut offset = 0;
    let mut line_number = 1;
    let mut expected_sequence = 1;
    let mut recovery = None;

    while offset < bytes.len() {
        let Some(relative_newline) = bytes[offset..].iter().position(|byte| *byte == b'\n') else {
            recovery = Some(JournalIssue::TruncatedFinalLine { line: line_number, offset });
            break;
        };
        let newline = offset + relative_newline;
        let line = &bytes[offset..newline];

        match serde_json::from_slice::<Event>(line) {
            Ok(event)
                if check == SequenceCheck::Unchecked || event.sequence == expected_sequence =>
            {
                events.push(event);
                expected_sequence += 1;
            }
            Ok(event) => {
                recovery = Some(JournalIssue::SequenceMismatch {
                    line: line_number,
                    offset,
                    expected: expected_sequence,
                    actual: event.sequence,
                });
                break;
            }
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

/// What the end of a journal file looks like, without reading the whole file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the file store adopts this next"))]
pub(crate) struct JournalTail {
    /// Byte length of the newline-terminated prefix.
    pub valid_len: u64,
    /// Bytes after the last newline: an append that was interrupted mid-record.
    pub torn_len: u64,
    pub last_record: LastRecord,
}

/// The last newline-terminated record of a journal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(test), expect(dead_code, reason = "the file store adopts this next"))]
pub(crate) enum LastRecord {
    /// The journal holds no complete record.
    None,
    Sequence(u64),
    /// The record is not a JSON object with a `sequence`; the journal is
    /// damaged in a way a torn append cannot explain.
    Invalid,
}

#[derive(Deserialize)]
#[cfg_attr(not(test), expect(dead_code, reason = "the file store adopts this next"))]
struct SequenceOnly {
    sequence: u64,
}

/// The first backwards read; large enough to hold almost every final record.
#[cfg_attr(not(test), expect(dead_code, reason = "the file store adopts this next"))]
const TAIL_CHUNK: u64 = 64 * 1024;

/// Finds the last complete record of a journal by reading backwards from its end.
///
/// Memory use is bounded by the final record plus any torn bytes after it, not
/// by the length of the journal.
#[cfg_attr(not(test), expect(dead_code, reason = "the file store adopts this next"))]
pub(crate) fn inspect_tail<R: Read + Seek>(reader: &mut R) -> io::Result<JournalTail> {
    let len = reader.seek(SeekFrom::End(0))?;
    let mut start = len;
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = TAIL_CHUNK;

    loop {
        // `buffer` holds the bytes in `start..len`.
        let last_newline = buffer.iter().rposition(|byte| *byte == b'\n');
        if let Some(last_newline) = last_newline {
            let previous_newline = buffer[..last_newline].iter().rposition(|byte| *byte == b'\n');
            let record_start = match previous_newline {
                Some(previous) => Some(previous + 1),
                None if start == 0 => Some(0),
                None => None,
            };
            if let Some(record_start) = record_start {
                let valid_len = start + last_newline as u64 + 1;
                let record = &buffer[record_start..last_newline];
                let last_record = match serde_json::from_slice::<SequenceOnly>(record) {
                    Ok(record) => LastRecord::Sequence(record.sequence),
                    Err(_) => LastRecord::Invalid,
                };
                return Ok(JournalTail { valid_len, torn_len: len - valid_len, last_record });
            }
        } else if start == 0 {
            return Ok(JournalTail { valid_len: 0, torn_len: len, last_record: LastRecord::None });
        }

        let read = chunk.min(start);
        start -= read;
        chunk = chunk.saturating_mul(2);
        let read_len = usize::try_from(read)
            .map_err(|_| io::Error::other("journal tail does not fit in memory"))?;
        let mut extended = vec![0; read_len];
        reader.seek(SeekFrom::Start(start))?;
        reader.read_exact(&mut extended)?;
        extended.extend_from_slice(&buffer);
        buffer = extended;
    }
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
    fn recovers_only_the_prefix_before_a_sequence_gap() {
        let first = event_line(1);
        let mut bytes = first.clone();
        bytes.extend(event_line(3));
        bytes.extend(event_line(4));

        let journal = read_journal(&bytes);

        assert_eq!(journal.events.len(), 1);
        assert_eq!(journal.valid_prefix_len, first.len());
        let issue = journal.recovery.unwrap();
        assert_eq!(
            issue,
            JournalIssue::SequenceMismatch { line: 2, offset: first.len(), expected: 2, actual: 3 }
        );
        assert_eq!(issue.line(), 2);
        assert_eq!(issue.offset(), first.len());
    }

    #[test]
    fn requires_the_first_event_sequence_to_be_one() {
        let journal = read_journal(&event_line(2));

        assert!(journal.events.is_empty());
        assert_eq!(journal.valid_prefix_len, 0);
        assert_eq!(
            journal.recovery,
            Some(JournalIssue::SequenceMismatch { line: 1, offset: 0, expected: 1, actual: 2 })
        );
    }

    #[test]
    fn rejects_duplicate_sequences() {
        let first = event_line(1);
        let mut bytes = first.clone();
        bytes.extend(event_line(1));

        let journal = read_journal(&bytes);

        assert_eq!(journal.events.len(), 1);
        assert_eq!(journal.valid_prefix_len, first.len());
        assert!(matches!(
            journal.recovery,
            Some(JournalIssue::SequenceMismatch { expected: 2, actual: 1, .. })
        ));
    }

    #[test]
    fn an_empty_journal_is_complete() {
        let journal = read_journal(&[]);

        assert!(journal.is_complete());
        assert!(journal.events.is_empty());
        assert_eq!(journal.valid_prefix_len, 0);
    }

    #[test]
    fn record_reads_keep_events_whose_sequences_are_not_contiguous() {
        let mut bytes = event_line(1);
        bytes.extend(event_line(1));
        bytes.extend(event_line(5));
        let complete_len = bytes.len();
        bytes.extend(b"{\"torn");

        let journal = read_journal_records(&bytes);

        assert_eq!(
            journal.events.iter().map(|event| event.sequence).collect::<Vec<_>>(),
            [1, 1, 5]
        );
        assert_eq!(journal.valid_prefix_len, complete_len);
        assert_eq!(
            journal.recovery,
            Some(JournalIssue::TruncatedFinalLine { line: 4, offset: complete_len })
        );
    }

    #[test]
    fn record_reads_still_stop_at_invalid_json() {
        let first = event_line(1);
        let mut bytes = first.clone();
        bytes.extend(b"garbage\n");
        bytes.extend(event_line(2));

        let journal = read_journal_records(&bytes);

        assert_eq!(journal.events.len(), 1);
        assert!(matches!(
            journal.recovery,
            Some(JournalIssue::InvalidJson { line: 2, offset, .. }) if offset == first.len()
        ));
    }

    fn tail(bytes: &[u8]) -> JournalTail {
        inspect_tail(&mut std::io::Cursor::new(bytes)).unwrap()
    }

    #[test]
    fn the_tail_of_an_empty_journal_has_no_record() {
        assert_eq!(
            tail(b""),
            JournalTail { valid_len: 0, torn_len: 0, last_record: LastRecord::None }
        );
    }

    #[test]
    fn the_tail_reports_the_last_complete_sequence() {
        let mut bytes = event_line(1);
        bytes.extend(event_line(2));

        assert_eq!(
            tail(&bytes),
            JournalTail {
                valid_len: bytes.len() as u64,
                torn_len: 0,
                last_record: LastRecord::Sequence(2)
            }
        );
    }

    #[test]
    fn the_tail_agrees_with_a_full_read_at_every_truncation_point() {
        let mut bytes = event_line(1);
        bytes.extend(event_line(2));
        bytes.extend(event_line(3));

        for len in 0..=bytes.len() {
            let truncated = &bytes[..len];
            let full = read_journal(truncated);
            let tail = tail(truncated);

            assert_eq!(tail.valid_len, full.valid_prefix_len as u64, "truncated at {len}");
            assert_eq!(tail.torn_len, (len - full.valid_prefix_len) as u64, "truncated at {len}");
            let expected = full
                .events
                .last()
                .map_or(LastRecord::None, |event| LastRecord::Sequence(event.sequence));
            assert_eq!(tail.last_record, expected, "truncated at {len}");
        }
    }

    #[test]
    fn the_tail_finds_a_final_record_larger_than_one_chunk() {
        let mut bytes = event_line(1);
        let large = Event::new(
            SessionId::new(),
            2,
            EventKind::Warning { message: "x".repeat(3 * TAIL_CHUNK as usize) },
        );
        bytes.extend(serde_json::to_vec(&large).unwrap());
        bytes.push(b'\n');
        let complete_len = bytes.len() as u64;
        bytes.extend(vec![b'y'; 2 * TAIL_CHUNK as usize]);

        assert_eq!(
            tail(&bytes),
            JournalTail {
                valid_len: complete_len,
                torn_len: 2 * TAIL_CHUNK,
                last_record: LastRecord::Sequence(2)
            }
        );
    }

    #[test]
    fn the_tail_flags_a_complete_but_unparseable_final_record() {
        let first = event_line(1);
        let mut bytes = first.clone();
        bytes.extend(b"not json\n");

        assert_eq!(
            tail(&bytes),
            JournalTail {
                valid_len: bytes.len() as u64,
                torn_len: 0,
                last_record: LastRecord::Invalid
            }
        );
        assert_eq!(tail(b"\n").last_record, LastRecord::Invalid);
    }
}
