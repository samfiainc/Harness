//! HTTP plumbing shared by the provider adapters.

use std::time::Duration;

use chrono::Utc;
use reqwest::{StatusCode, header::HeaderMap};

use crate::{
    ProviderError, ProviderErrorKind, RateLimitSnapshot, RateLimitTracker,
    rate_limit::parse_retry_after,
};

/// Most bytes of an error response body that are read into memory.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Most characters of an error body quoted in a [`ProviderError`] message.
const MAX_ERROR_EXCERPT_CHARS: usize = 4_096;

/// Classifies an HTTP status when the body carries no more specific error type.
pub(crate) fn kind_for_status(status: StatusCode) -> ProviderErrorKind {
    match status.as_u16() {
        401..=403 => ProviderErrorKind::Authentication,
        429 => ProviderErrorKind::RateLimited,
        // A request timeout says nothing about the request itself; retry it.
        408 => ProviderErrorKind::Network,
        // The resource was busy; the vendor SDKs retry conflicts as well.
        409 => ProviderErrorKind::Server,
        400..=499 => ProviderErrorKind::InvalidRequest,
        500..=599 => ProviderErrorKind::Server,
        _ => ProviderErrorKind::Protocol,
    }
}

/// Reads an error body without letting a hostile or broken server exhaust memory.
pub(crate) async fn read_error_body(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let room = MAX_ERROR_BODY_BYTES - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// Bounds text taken from a server before it is embedded in an error message.
pub(crate) fn excerpt(text: &str) -> String {
    text.chars().take(MAX_ERROR_EXCERPT_CHARS).collect()
}

/// The server-directed retry delay from `retry-after-ms` or `retry-after`.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|millis| millis.is_finite() && *millis >= 0.0)
        .map(|millis| Duration::from_secs_f64(millis.min(86_400_000.0) / 1_000.0))
        .or_else(|| parse_retry_after(headers, Utc::now()))
}

/// Request header for a caller-chosen request ID on the OpenAI API.
///
/// OpenAI logs the value and can look a request up by it when no response,
/// and so no `x-request-id`, ever arrived. It must be ASCII and at most 512
/// characters, or the request fails with a 400.
/// <https://developers.openai.com/api/reference/overview>
pub(crate) const OPENAI_CLIENT_REQUEST_ID: &str = "X-Client-Request-Id";

/// Longest client request ID this crate sends.
const MAX_CLIENT_REQUEST_ID_CHARS: usize = 128;

/// A stable ID for one logical request, derived from `run_id` and `step` in
/// [`CompletionRequest::metadata`](crate::CompletionRequest::metadata).
///
/// Every attempt of the same step gets the same ID, so a retry after a
/// network failure can be matched to the attempt the provider may already
/// have received. `None` when the metadata names no run.
pub(crate) fn client_request_id(metadata: &serde_json::Value) -> Option<String> {
    let field = |name: &str| match metadata.get(name)? {
        serde_json::Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    let run_id = field("run_id")?;
    let mut id = format!("harness-{run_id}");
    if let Some(step) = field("step") {
        id.push('-');
        id.push_str(&step);
    }
    // Header-safe by construction: anything else becomes `_`.
    let id = id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .take(MAX_CLIENT_REQUEST_ID_CHARS)
        .collect();
    Some(id)
}

/// The provider's own ID for a response, for error messages.
pub(crate) fn response_request_id(headers: &HeaderMap) -> Option<String> {
    ["x-request-id", "request-id"]
        .into_iter()
        .find_map(|name| headers.get(name)?.to_str().ok())
        .map(|id| excerpt(id).chars().take(128).collect())
}

/// Which vendor's rate-limit header names a response uses.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RateLimitHeaders {
    Anthropic,
    OpenAi,
}

/// Records a response's rate-limit headers, when a tracker is attached.
pub(crate) fn record_rate_limits(
    tracker: Option<&RateLimitTracker>,
    format: RateLimitHeaders,
    provider: &str,
    model: &str,
    headers: &HeaderMap,
) {
    let Some(tracker) = tracker else { return };
    let now = Utc::now();
    let snapshot = match format {
        RateLimitHeaders::Anthropic => RateLimitSnapshot::from_anthropic_headers(headers, now),
        RateLimitHeaders::OpenAi => RateLimitSnapshot::from_openai_headers(headers, now),
    };
    if let Some(snapshot) = snapshot {
        tracker.record(provider, model, snapshot, now);
    }
}

/// Maps a failed request send to a retryable network error.
pub(crate) fn transport_error(error: &reqwest::Error) -> ProviderError {
    let cause = if error.is_timeout() {
        "request timed out"
    } else if error.is_connect() {
        "could not connect"
    } else {
        "request failed"
    };
    ProviderError::new(ProviderErrorKind::Network, format!("{cause}: {error}"))
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderName, HeaderValue};

    use super::*;

    fn headers(entries: &[(&'static str, &'static str)]) -> HeaderMap {
        entries
            .iter()
            .map(|(name, value)| (HeaderName::from_static(name), HeaderValue::from_static(value)))
            .collect()
    }

    #[test]
    fn classifies_statuses_by_whether_a_retry_can_help() {
        let kind = |status: u16| kind_for_status(StatusCode::from_u16(status).unwrap());
        assert_eq!(kind(401), ProviderErrorKind::Authentication);
        assert_eq!(kind(402), ProviderErrorKind::Authentication);
        assert_eq!(kind(403), ProviderErrorKind::Authentication);
        assert_eq!(kind(400), ProviderErrorKind::InvalidRequest);
        assert_eq!(kind(404), ProviderErrorKind::InvalidRequest);
        assert_eq!(kind(413), ProviderErrorKind::InvalidRequest);
        assert_eq!(kind(418), ProviderErrorKind::InvalidRequest);
        assert_eq!(kind(408), ProviderErrorKind::Network);
        assert_eq!(kind(409), ProviderErrorKind::Server);
        assert_eq!(kind(429), ProviderErrorKind::RateLimited);
        assert_eq!(kind(500), ProviderErrorKind::Server);
        assert_eq!(kind(503), ProviderErrorKind::Server);
        assert_eq!(kind(529), ProviderErrorKind::Server);
        assert_eq!(kind(302), ProviderErrorKind::Protocol);
    }

    #[test]
    fn millisecond_retry_after_takes_precedence() {
        let both = headers(&[("retry-after-ms", "1500"), ("retry-after", "9")]);
        assert_eq!(retry_after(&both), Some(Duration::from_millis(1500)));
        assert_eq!(retry_after(&headers(&[("retry-after", "9")])), Some(Duration::from_secs(9)));
        let invalid = headers(&[("retry-after-ms", "soon"), ("retry-after", "2")]);
        assert_eq!(retry_after(&invalid), Some(Duration::from_secs(2)));
        assert_eq!(retry_after(&headers(&[("retry-after-ms", "-5")])), None);
        assert_eq!(retry_after(&HeaderMap::new()), None);
    }

    #[test]
    fn records_vendor_rate_limit_headers_into_the_tracker() {
        let tracker = RateLimitTracker::new();
        record_rate_limits(
            Some(&tracker),
            RateLimitHeaders::Anthropic,
            "anthropic",
            "claude",
            &headers(&[
                ("anthropic-ratelimit-requests-limit", "50"),
                ("anthropic-ratelimit-requests-remaining", "0"),
                ("anthropic-ratelimit-requests-reset", "2999-01-01T00:00:00Z"),
            ]),
        );
        let snapshot = tracker.snapshot("anthropic", "claude").unwrap();
        assert_eq!(snapshot.requests.unwrap().remaining, Some(0));
        assert!(tracker.blocked_for("anthropic", "claude", Utc::now()).is_some());

        record_rate_limits(
            Some(&tracker),
            RateLimitHeaders::OpenAi,
            "groq",
            "llama",
            &headers(&[("x-ratelimit-remaining-tokens", "1200"), ("retry-after", "30")]),
        );
        assert_eq!(
            tracker.snapshot("groq", "llama").unwrap().tokens.unwrap().remaining,
            Some(1200)
        );
        assert!(tracker.blocked_for("groq", "llama", Utc::now()).is_some());

        // Headers in the other vendor's format, and a missing tracker, record nothing.
        record_rate_limits(
            Some(&tracker),
            RateLimitHeaders::OpenAi,
            "openai",
            "gpt",
            &headers(&[("anthropic-ratelimit-requests-remaining", "0")]),
        );
        assert!(tracker.snapshot("openai", "gpt").is_none());
        record_rate_limits(None, RateLimitHeaders::OpenAi, "openai", "gpt", &HeaderMap::new());
        assert_eq!(tracker.len(), 2);
    }

    #[test]
    fn client_request_id_is_stable_safe_and_absent_without_a_run() {
        use serde_json::json;

        let id = |metadata| client_request_id(&metadata);
        assert_eq!(id(json!({"run_id": "run-42", "step": 3})).as_deref(), Some("harness-run-42-3"));
        // Same step, same ID: that is what makes a retry recognisable.
        assert_eq!(
            id(json!({"run_id": "run-42", "step": 3})),
            id(json!({"step": 3, "run_id": "run-42"}))
        );
        assert_ne!(
            id(json!({"run_id": "run-42", "step": 3})),
            id(json!({"run_id": "run-42", "step": 4}))
        );
        assert_eq!(id(json!({"run_id": "run-42"})).as_deref(), Some("harness-run-42"));
        assert_eq!(id(json!({"run_id": 7, "step": "2"})).as_deref(), Some("harness-7-2"));

        // Nothing identifies the request.
        for metadata in [
            json!(null),
            json!({}),
            json!({"step": 3}),
            json!({"run_id": "  "}),
            json!({"run_id": null}),
            json!({"run_id": ["a"]}),
            json!({"purpose": "context_compaction", "part": 1}),
        ] {
            assert_eq!(id(metadata.clone()), None, "{metadata}");
        }

        // Header-unsafe input cannot produce a header-unsafe value.
        let hostile = id(json!({"run_id": "a b\r\nX-Evil: 1\u{e9}", "step": "s/1"})).unwrap();
        assert_eq!(hostile, "harness-a_b__X-Evil__1_-s_1");
        assert!(hostile.is_ascii());
        let long = id(json!({"run_id": "r".repeat(2_000)})).unwrap();
        assert_eq!(long.len(), 128);
    }

    #[test]
    fn response_request_id_reads_either_vendor_header() {
        assert_eq!(
            response_request_id(&headers(&[("x-request-id", "req_abc")])).as_deref(),
            Some("req_abc")
        );
        assert_eq!(
            response_request_id(&headers(&[("request-id", "req_011")])).as_deref(),
            Some("req_011")
        );
        assert_eq!(response_request_id(&HeaderMap::new()), None);
    }

    #[test]
    fn excerpt_is_bounded() {
        assert_eq!(excerpt(&"é".repeat(10_000)).chars().count(), MAX_ERROR_EXCERPT_CHARS);
    }
}
