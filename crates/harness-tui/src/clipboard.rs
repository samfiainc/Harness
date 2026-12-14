//! Clipboard access through the OSC 52 terminal escape sequence.
//!
//! OSC 52 asks the terminal emulator itself to set the system clipboard, so it works over
//! SSH and needs no platform clipboard library.

/// Terminals commonly reject OSC 52 payloads above roughly 100 kB.
pub(crate) const MAX_CLIPBOARD_BYTES: usize = 74_000;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let group = u32::from(chunk[0]) << 16
            | u32::from(chunk.get(1).copied().unwrap_or(0)) << 8
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if index <= chunk.len() {
                encoded.push(char::from(ALPHABET[(group >> shift & 0x3f) as usize]));
            } else {
                encoded.push('=');
            }
        }
    }
    encoded
}

/// The escape sequence that copies `text`, or `None` when it is too large for terminals
/// to accept.
pub(crate) fn osc52(text: &str) -> Option<String> {
    (text.len() <= MAX_CLIPBOARD_BYTES)
        .then(|| format!("\u{1b}]52;c;{}\u{7}", base64(text.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn sequences_are_framed_and_bounded() {
        assert_eq!(osc52("hi 界").unwrap(), "\u{1b}]52;c;aGkg55WM\u{7}");
        assert!(osc52(&"x".repeat(MAX_CLIPBOARD_BYTES)).is_some());
        assert!(osc52(&"x".repeat(MAX_CLIPBOARD_BYTES + 1)).is_none());
    }
}
