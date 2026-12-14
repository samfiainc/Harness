//! Recognising "the prompt does not fit" provider errors.

use harness_provider::{ProviderError, ProviderErrorKind};

/// Lower-case fragments that identify a context-window overflow.
///
/// Sources: Anthropic (`prompt is too long: N tokens > M maximum`, `input
/// length and max_tokens exceed context limit`, HTTP 413 `request_too_large`),
/// OpenAI and compatible servers (`context_length_exceeded`, `maximum context
/// length is N tokens`, `exceeds the context window`), Gemini (`input token
/// count exceeds the maximum number of tokens allowed`), Bedrock / Vertex
/// wrappers (`input is too long for requested model`), and local servers such
/// as Ollama, llama.cpp and vLLM (`exceeds the available context size`,
/// `context length exceeded`, `prompt too long`).
const OVERFLOW_PATTERNS: [&str; 22] = [
    "prompt is too long",
    "prompt too long",
    "exceed context limit",
    "exceeds context limit",
    "request_too_large",
    "request too large",
    "context_length_exceeded",
    "context length exceeded",
    "maximum context length",
    "context window",
    "context_window_exceeded",
    "exceeds the maximum number of tokens",
    "exceeds the maximum allowed number of tokens",
    "input token count",
    "input is too long",
    "input too long",
    "too many input tokens",
    "too many tokens in",
    "exceeds the available context size",
    "exceeds the model's context",
    "reduce the length of the",
    "tokens exceeds the limit",
];

/// Whether a provider error means the request was larger than the model's
/// context window.
///
/// The agent loop should respond by compacting the transcript and retrying
/// the request **once**; retrying an overflow unchanged can never succeed.
///
/// Matching is on the error message, case-insensitively, across the wording
/// used by Anthropic, OpenAI, Gemini and common local or proxy servers.
/// Authentication, rate-limit, network and cancellation errors never match,
/// so a "tokens per minute" rate limit is not mistaken for an overflow.
#[must_use]
pub fn is_context_overflow(error: &ProviderError) -> bool {
    match error.kind {
        ProviderErrorKind::InvalidRequest
        | ProviderErrorKind::Server
        | ProviderErrorKind::Protocol => {}
        ProviderErrorKind::Authentication
        | ProviderErrorKind::RateLimited
        | ProviderErrorKind::Network
        | ProviderErrorKind::Cancelled => return false,
    }
    OVERFLOW_PATTERNS.iter().any(|pattern| contains_ignore_ascii_case(&error.message, pattern))
}

/// Allocation-free, ASCII-case-insensitive substring search. `needle` must be
/// lower case.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    haystack.as_bytes().windows(needle.len()).any(|window| {
        window.iter().zip(needle).all(|(byte, expected)| byte.to_ascii_lowercase() == *expected)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid(message: &str) -> ProviderError {
        ProviderError::new(ProviderErrorKind::InvalidRequest, message)
    }

    #[test]
    fn recognises_anthropic_messages() {
        for message in [
            "invalid_request_error: prompt is too long: 213462 tokens > 200000 maximum",
            "input length and `max_tokens` exceed context limit: 198000 + 16384 > 200000",
            "HTTP 413 request_too_large: Request exceeds the maximum size",
            "Input is too long for requested model.",
        ] {
            assert!(is_context_overflow(&invalid(message)), "{message}");
        }
    }

    #[test]
    fn recognises_openai_messages() {
        for message in [
            "This model's maximum context length is 128000 tokens. However, your messages \
             resulted in 131072 tokens. Please reduce the length of the messages.",
            "{\"error\":{\"code\":\"context_length_exceeded\",\"type\":\"invalid_request_error\"}}",
            "Your input exceeds the context window of this model. Please adjust your input.",
            "Request too large for gpt-4o: input too long",
        ] {
            assert!(is_context_overflow(&invalid(message)), "{message}");
        }
    }

    #[test]
    fn recognises_gemini_and_local_server_messages() {
        for message in [
            "The input token count (1250000) exceeds the maximum number of tokens allowed (1048576).",
            "INVALID_ARGUMENT: input token count exceeds limit",
            "the request exceeds the available context size, try increasing it",
            "Context Length Exceeded",
            "context window overflow: input exceeds the model context length",
            "This model's maximum prompt length is 8192 but the request contains 9000 tokens: \
             prompt too long",
        ] {
            assert!(is_context_overflow(&invalid(message)), "{message}");
        }
        let proxied = ProviderError::new(ProviderErrorKind::Server, "upstream: prompt is too long");
        assert!(is_context_overflow(&proxied));
    }

    #[test]
    fn ignores_unrelated_errors() {
        for message in [
            "invalid_request_error: messages.3: tool_use ids must be unique",
            "max_tokens: 100000 > 64000, which is the maximum allowed number of output tokens",
            "model not found",
            "",
        ] {
            assert!(!is_context_overflow(&invalid(message)), "{message}");
        }
    }

    #[test]
    fn ignores_overflow_wording_on_other_error_kinds() {
        for kind in [
            ProviderErrorKind::RateLimited,
            ProviderErrorKind::Authentication,
            ProviderErrorKind::Network,
            ProviderErrorKind::Cancelled,
        ] {
            let error =
                ProviderError::new(kind, "prompt is too long for your tokens per minute limit");
            assert!(!is_context_overflow(&error), "{kind:?}");
        }
        let rate = ProviderError::new(
            ProviderErrorKind::RateLimited,
            "Request too large for model: limit 30000 tokens per minute, requested 45000",
        );
        assert!(!is_context_overflow(&rate));
    }

    #[test]
    fn substring_search_handles_edges() {
        assert!(contains_ignore_ascii_case("PROMPT TOO LONG", "prompt too long"));
        assert!(!contains_ignore_ascii_case("short", "much longer needle"));
        assert!(!contains_ignore_ascii_case("", "x"));
        assert!(contains_ignore_ascii_case("日本語 Context Window 超過", "context window"));
    }
}
