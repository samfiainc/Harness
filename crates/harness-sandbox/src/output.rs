//! Bounded capture of a child's output.

use std::collections::VecDeque;

/// Collects a byte stream in bounded memory, keeping its beginning and its end.
///
/// The start of the output usually says what was run and the end usually holds the error, so
/// once the limit is reached the middle is what gets dropped.
#[derive(Debug)]
pub(crate) struct BoundedBuffer {
    head: Vec<u8>,
    head_limit: usize,
    tail: VecDeque<u8>,
    tail_limit: usize,
    total: u64,
}

impl BoundedBuffer {
    pub(crate) fn new(limit: usize) -> Self {
        let tail_limit = limit / 2;
        Self {
            head: Vec::new(),
            head_limit: limit - tail_limit,
            tail: VecDeque::new(),
            tail_limit,
            total: 0,
        }
    }

    pub(crate) fn push(&mut self, mut bytes: &[u8]) {
        self.total += bytes.len() as u64;
        let head_room = self.head_limit - self.head.len();
        if head_room > 0 {
            let take = head_room.min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if self.tail_limit == 0 || bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.tail_limit {
            self.tail.clear();
            bytes = &bytes[bytes.len() - self.tail_limit..];
        } else {
            let overflow = (self.tail.len() + bytes.len()).saturating_sub(self.tail_limit);
            self.tail.drain(..overflow);
        }
        self.tail.extend(bytes);
    }

    pub(crate) fn finish(&mut self) -> CapturedOutput {
        CapturedOutput {
            head: std::mem::take(&mut self.head),
            tail: std::mem::take(&mut self.tail).into(),
            total_bytes: self.total,
        }
    }
}

/// What a child wrote to one of its output streams, limited to
/// [`SpawnOptions::max_output_bytes`](crate::SpawnOptions::max_output_bytes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    head: Vec<u8>,
    tail: Vec<u8>,
    total_bytes: u64,
}

impl CapturedOutput {
    /// Number of bytes the child wrote, including any that were dropped.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Number of bytes dropped from the middle of the stream.
    #[must_use]
    pub fn omitted_bytes(&self) -> u64 {
        self.total_bytes - (self.head.len() + self.tail.len()) as u64
    }

    /// Whether anything was dropped.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.omitted_bytes() > 0
    }

    /// The retained beginning of the stream (all of it when not truncated and short).
    #[must_use]
    pub fn head(&self) -> &[u8] {
        &self.head
    }

    /// The retained end of the stream.
    #[must_use]
    pub fn tail(&self) -> &[u8] {
        &self.tail
    }

    /// The retained bytes, beginning then end, with nothing marking the gap.
    #[must_use]
    pub fn bytes(&self) -> Vec<u8> {
        [self.head.as_slice(), self.tail.as_slice()].concat()
    }

    /// The retained output as text, with a marker where bytes were dropped.
    #[must_use]
    pub fn to_string_lossy(&self) -> String {
        if !self.truncated() {
            return String::from_utf8_lossy(&self.bytes()).into_owned();
        }
        format!(
            "{}\n[... {} bytes omitted ...]\n{}",
            String::from_utf8_lossy(&self.head),
            self.omitted_bytes(),
            String::from_utf8_lossy(&self.tail)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(limit: usize, chunks: &[&[u8]]) -> CapturedOutput {
        let mut buffer = BoundedBuffer::new(limit);
        for chunk in chunks {
            buffer.push(chunk);
        }
        buffer.finish()
    }

    #[test]
    fn short_output_is_kept_whole() {
        let output = capture(10, &[b"abc", b"def"]);
        assert_eq!(output.bytes(), b"abcdef");
        assert!(!output.truncated());
        assert_eq!(output.total_bytes(), 6);
        assert_eq!(output.to_string_lossy(), "abcdef");
    }

    #[test]
    fn output_exactly_at_the_limit_is_not_truncated() {
        let output = capture(6, &[b"abc", b"def"]);
        assert_eq!((output.head(), output.tail()), (&b"abc"[..], &b"def"[..]));
        assert!(!output.truncated());
    }

    #[test]
    fn long_output_keeps_head_and_tail() {
        let output = capture(6, &[b"0123", b"4567", b"89"]);
        assert_eq!((output.head(), output.tail()), (&b"012"[..], &b"789"[..]));
        assert_eq!(output.omitted_bytes(), 4);
        assert_eq!(output.total_bytes(), 10);
        assert_eq!(output.to_string_lossy(), "012\n[... 4 bytes omitted ...]\n789");
    }

    #[test]
    fn a_single_huge_chunk_is_bounded() {
        let chunk = vec![b'x'; 1_000_000];
        let output = capture(100, &[&chunk, b"end"]);
        assert_eq!(output.bytes().len(), 100);
        assert!(output.tail().ends_with(b"xend"));
        assert_eq!(output.total_bytes(), 1_000_003);
    }

    #[test]
    fn memory_stays_bounded_for_any_chunking() {
        for limit in [0, 1, 2, 7, 64] {
            let mut buffer = BoundedBuffer::new(limit);
            let mut expected = Vec::new();
            for (index, size) in [1_usize, 0, 5, 13, 2, 64, 3].into_iter().enumerate() {
                let chunk = vec![b'a' + index as u8; size];
                expected.extend_from_slice(&chunk);
                buffer.push(&chunk);
                assert!(buffer.head.len() + buffer.tail.len() <= limit);
            }
            let output = buffer.finish();
            let (head, tail) = (limit - limit / 2, limit / 2);
            assert_eq!(output.head(), &expected[..head.min(expected.len())]);
            assert_eq!(output.tail(), &expected[expected.len() - tail..]);
            assert_eq!(output.total_bytes(), expected.len() as u64);
        }
    }

    #[test]
    fn a_limit_of_one_keeps_the_first_byte() {
        let output = capture(1, &[b"abc"]);
        assert_eq!(output.bytes(), b"a");
        assert_eq!(output.omitted_bytes(), 2);
    }

    #[test]
    fn invalid_utf8_is_rendered_lossily() {
        assert_eq!(capture(10, &[b"a\xffb"]).to_string_lossy(), "a\u{fffd}b");
    }
}
