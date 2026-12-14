use std::{collections::BTreeMap, time::Duration};

use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::header::{HeaderMap, RETRY_AFTER};

/// The limit, remaining capacity, and reset time for one provider rate-limit window.
///
/// Every field is optional because providers may omit individual headers or send a
/// value that cannot be parsed. Values are preserved as reported; in particular,
/// `remaining` is not clamped to `limit`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RateLimitWindow {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub resets_at: Option<DateTime<Utc>>,
}

/// Rate-limit information normalized from a provider response.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RateLimitSnapshot {
    pub requests: Option<RateLimitWindow>,
    /// The provider's combined token window, when it reports one.
    pub tokens: Option<RateLimitWindow>,
    /// Anthropic's input-token window, when reported separately.
    pub input_tokens: Option<RateLimitWindow>,
    /// Anthropic's output-token window, when reported separately.
    pub output_tokens: Option<RateLimitWindow>,
    pub retry_after: Option<Duration>,
}

impl RateLimitSnapshot {
    /// Parses OpenAI `x-ratelimit-*` headers and the standard `retry-after` header.
    ///
    /// OpenAI reset durations are made absolute relative to `now`. Invalid or
    /// non-ASCII header values are ignored without discarding other valid fields.
    /// Returns `None` when no supported valid values are present.
    #[must_use]
    pub fn from_openai_headers(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Self> {
        let snapshot = Self {
            requests: parse_window(
                headers,
                "x-ratelimit-limit-requests",
                "x-ratelimit-remaining-requests",
                "x-ratelimit-reset-requests",
                now,
                ResetFormat::Duration,
            ),
            tokens: parse_window(
                headers,
                "x-ratelimit-limit-tokens",
                "x-ratelimit-remaining-tokens",
                "x-ratelimit-reset-tokens",
                now,
                ResetFormat::Duration,
            ),
            retry_after: parse_retry_after(headers, now),
            ..Self::default()
        };
        (!snapshot.is_empty()).then_some(snapshot)
    }

    /// Parses Anthropic `anthropic-ratelimit-*` headers and `retry-after`.
    ///
    /// Both Anthropic's combined token headers and its separate input/output
    /// token headers are supported. RFC 3339 reset timestamps are normalized to
    /// UTC. Invalid values are ignored independently.
    #[must_use]
    pub fn from_anthropic_headers(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Self> {
        let snapshot = Self {
            requests: parse_window(
                headers,
                "anthropic-ratelimit-requests-limit",
                "anthropic-ratelimit-requests-remaining",
                "anthropic-ratelimit-requests-reset",
                now,
                ResetFormat::Timestamp,
            ),
            tokens: parse_window(
                headers,
                "anthropic-ratelimit-tokens-limit",
                "anthropic-ratelimit-tokens-remaining",
                "anthropic-ratelimit-tokens-reset",
                now,
                ResetFormat::Timestamp,
            ),
            input_tokens: parse_window(
                headers,
                "anthropic-ratelimit-input-tokens-limit",
                "anthropic-ratelimit-input-tokens-remaining",
                "anthropic-ratelimit-input-tokens-reset",
                now,
                ResetFormat::Timestamp,
            ),
            output_tokens: parse_window(
                headers,
                "anthropic-ratelimit-output-tokens-limit",
                "anthropic-ratelimit-output-tokens-remaining",
                "anthropic-ratelimit-output-tokens-reset",
                now,
                ResetFormat::Timestamp,
            ),
            retry_after: parse_retry_after(headers, now),
        };
        (!snapshot.is_empty()).then_some(snapshot)
    }

    /// Merges values from a newer partial snapshot without erasing known fields.
    pub fn merge(&mut self, newer: Self) {
        merge_window(&mut self.requests, newer.requests);
        merge_window(&mut self.tokens, newer.tokens);
        merge_window(&mut self.input_tokens, newer.input_tokens);
        merge_window(&mut self.output_tokens, newer.output_tokens);
        if newer.retry_after.is_some() {
            self.retry_after = newer.retry_after;
        }
    }

    /// Returns whether no supported rate-limit values were parsed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.requests.is_none()
            && self.tokens.is_none()
            && self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.retry_after.is_none()
    }
}

/// The latest rate-limit snapshots, partitioned by provider and model.
///
/// Provider names are trimmed and matched ASCII-case-insensitively. Model IDs
/// are trimmed but remain case-sensitive. An empty model key can be used for a
/// provider-wide snapshot. Empty snapshots are not inserted.
#[derive(Clone, Debug, Default)]
pub struct RateLimitCache {
    snapshots: BTreeMap<CacheKey, RateLimitSnapshot>,
}

impl RateLimitCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or merges a snapshot and returns the cached result.
    pub fn update(
        &mut self,
        provider: &str,
        model: &str,
        snapshot: RateLimitSnapshot,
    ) -> Option<&RateLimitSnapshot> {
        if snapshot.is_empty() {
            return self.get(provider, model);
        }
        let key = CacheKey::new(provider, model);
        Some(
            self.snapshots
                .entry(key)
                .and_modify(|current| current.merge(snapshot))
                .or_insert(snapshot),
        )
    }

    #[must_use]
    pub fn get(&self, provider: &str, model: &str) -> Option<&RateLimitSnapshot> {
        self.snapshots.get(&CacheKey::new(provider, model))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.snapshots.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.snapshots.is_empty()
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct CacheKey {
    provider: String,
    model: String,
}

impl CacheKey {
    fn new(provider: &str, model: &str) -> Self {
        Self { provider: provider.trim().to_ascii_lowercase(), model: model.trim().to_owned() }
    }
}

fn merge_window(current: &mut Option<RateLimitWindow>, newer: Option<RateLimitWindow>) {
    let Some(newer) = newer else { return };
    let Some(current) = current else {
        *current = Some(newer);
        return;
    };
    if newer.limit.is_some() {
        current.limit = newer.limit;
    }
    if newer.remaining.is_some() {
        current.remaining = newer.remaining;
    }
    if newer.resets_at.is_some() {
        current.resets_at = newer.resets_at;
    }
}

#[derive(Clone, Copy)]
enum ResetFormat {
    Duration,
    Timestamp,
}

fn parse_window(
    headers: &HeaderMap,
    limit_name: &str,
    remaining_name: &str,
    reset_name: &str,
    now: DateTime<Utc>,
    reset_format: ResetFormat,
) -> Option<RateLimitWindow> {
    let limit = header_value(headers, limit_name).and_then(|value| value.parse::<u64>().ok());
    let remaining =
        header_value(headers, remaining_name).and_then(|value| value.parse::<u64>().ok());
    let reset = header_value(headers, reset_name).and_then(|value| match reset_format {
        ResetFormat::Duration => parse_openai_duration(value)
            .and_then(|duration| chrono::Duration::from_std(duration).ok())
            .and_then(|duration| now.checked_add_signed(duration)),
        ResetFormat::Timestamp => {
            DateTime::parse_from_rfc3339(value).ok().map(|reset| reset.with_timezone(&Utc))
        }
    });
    if limit.is_none() && remaining.is_none() && reset.is_none() {
        return None;
    }
    Some(RateLimitWindow { limit, remaining, resets_at: reset })
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim).filter(|value| !value.is_empty())
}

pub(crate) fn parse_retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }

    let retry_at =
        NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT").ok()?.and_utc();
    let delay = retry_at.signed_duration_since(now);
    if delay <= chrono::Duration::zero() { Some(Duration::ZERO) } else { delay.to_std().ok() }
}

/// Parses the duration syntax used by OpenAI, such as `20ms` or `1m2.5s`.
fn parse_openai_duration(value: &str) -> Option<Duration> {
    let mut rest = value.trim();
    if rest.is_empty() {
        return None;
    }

    let mut total_nanos = 0_u128;
    while !rest.is_empty() {
        let whole_end = rest.bytes().take_while(u8::is_ascii_digit).count();
        if whole_end == 0 {
            return None;
        }
        let whole = rest[..whole_end].parse::<u128>().ok()?;
        rest = &rest[whole_end..];

        let mut fraction = "";
        if let Some(after_dot) = rest.strip_prefix('.') {
            let fraction_end = after_dot.bytes().take_while(u8::is_ascii_digit).count();
            if fraction_end == 0 {
                return None;
            }
            fraction = &after_dot[..fraction_end];
            rest = &after_dot[fraction_end..];
        }

        let (unit_nanos, unit_len) = if rest.starts_with("ms") {
            (1_000_000_u128, 2)
        } else if rest.starts_with("us") {
            (1_000_u128, 2)
        } else if rest.starts_with("ns") {
            (1_u128, 2)
        } else {
            match rest.as_bytes().first().copied()? {
                b'd' => (86_400_000_000_000_u128, 1),
                b'h' => (3_600_000_000_000_u128, 1),
                b'm' => (60_000_000_000_u128, 1),
                b's' => (1_000_000_000_u128, 1),
                _ => return None,
            }
        };
        rest = &rest[unit_len..];

        let mut component_nanos = whole.checked_mul(unit_nanos)?;
        for (index, digit) in fraction.bytes().take(9).enumerate() {
            let digit = u128::from(digit - b'0');
            let scale = 10_u128.pow(8 - u32::try_from(index).ok()?);
            component_nanos = component_nanos
                .checked_add(digit.checked_mul(unit_nanos)?.checked_mul(scale)? / 1_000_000_000)?;
        }
        total_nanos = total_nanos.checked_add(component_nanos)?;
    }

    let seconds = u64::try_from(total_nanos / 1_000_000_000).ok()?;
    let nanos = u32::try_from(total_nanos % 1_000_000_000).ok()?;
    Some(Duration::new(seconds, nanos))
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderName, HeaderValue};

    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    fn headers(entries: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in entries {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn parses_openai_windows_and_retry_after() {
        let headers = headers(&[
            ("x-ratelimit-limit-requests", "1000"),
            ("x-ratelimit-remaining-requests", "995"),
            ("x-ratelimit-reset-requests", "20ms"),
            ("x-ratelimit-limit-tokens", "100000"),
            ("x-ratelimit-remaining-tokens", "98000"),
            ("x-ratelimit-reset-tokens", "1m2.5s"),
            ("retry-after", "3"),
        ]);

        let snapshot = RateLimitSnapshot::from_openai_headers(&headers, now()).unwrap();
        assert_eq!(
            snapshot.requests,
            Some(RateLimitWindow {
                limit: Some(1000),
                remaining: Some(995),
                resets_at: Some(now() + chrono::Duration::milliseconds(20)),
            })
        );
        assert_eq!(
            snapshot.tokens,
            Some(RateLimitWindow {
                limit: Some(100000),
                remaining: Some(98000),
                resets_at: Some(now() + chrono::Duration::milliseconds(62_500)),
            })
        );
        assert_eq!(snapshot.retry_after, Some(Duration::from_secs(3)));
        assert_eq!(snapshot.input_tokens, None);
        assert_eq!(snapshot.output_tokens, None);
    }

    #[test]
    fn parses_anthropic_combined_and_separate_token_windows() {
        let headers = headers(&[
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "49"),
            ("anthropic-ratelimit-requests-reset", "2023-11-14T22:14:20Z"),
            ("anthropic-ratelimit-tokens-limit", "80000"),
            ("anthropic-ratelimit-tokens-remaining", "79000"),
            ("anthropic-ratelimit-tokens-reset", "2023-11-14T22:14:30Z"),
            ("anthropic-ratelimit-input-tokens-remaining", "39000"),
            ("anthropic-ratelimit-input-tokens-reset", "2023-11-14T17:14:40-05:00"),
            ("anthropic-ratelimit-output-tokens-limit", "10000"),
            ("anthropic-ratelimit-output-tokens-reset", "2023-11-14T22:14:50Z"),
        ]);

        let snapshot = RateLimitSnapshot::from_anthropic_headers(&headers, now()).unwrap();
        assert_eq!(
            snapshot.requests,
            Some(RateLimitWindow {
                limit: Some(50),
                remaining: Some(49),
                resets_at: DateTime::from_timestamp(1_700_000_060, 0),
            })
        );
        assert_eq!(snapshot.tokens.unwrap().limit, Some(80000));
        assert_eq!(snapshot.tokens.unwrap().remaining, Some(79000));
        assert_eq!(
            snapshot.input_tokens,
            Some(RateLimitWindow {
                limit: None,
                remaining: Some(39000),
                resets_at: DateTime::from_timestamp(1_700_000_080, 0),
            })
        );
        assert_eq!(
            snapshot.output_tokens,
            Some(RateLimitWindow {
                limit: Some(10000),
                remaining: None,
                resets_at: DateTime::from_timestamp(1_700_000_090, 0),
            })
        );
    }

    #[test]
    fn retains_valid_partial_data_and_ignores_invalid_values() {
        let headers = headers(&[
            ("x-ratelimit-limit-requests", "not-a-number"),
            ("x-ratelimit-remaining-requests", "17"),
            ("x-ratelimit-reset-requests", "tomorrow"),
            ("x-ratelimit-limit-tokens", "invalid"),
        ]);

        let snapshot = RateLimitSnapshot::from_openai_headers(&headers, now()).unwrap();
        assert_eq!(
            snapshot.requests,
            Some(RateLimitWindow { limit: None, remaining: Some(17), resets_at: None })
        );
        assert_eq!(snapshot.tokens, None);
        assert!(RateLimitSnapshot::from_openai_headers(&HeaderMap::new(), now()).is_none());
        assert!(RateLimitSnapshot::from_anthropic_headers(&HeaderMap::new(), now()).is_none());
    }

    #[test]
    fn parses_compound_durations_with_checked_arithmetic() {
        let duration = parse_openai_duration("1h2m3.0040050069s").unwrap();
        assert_eq!(duration, Duration::new(3723, 4_005_006));
        assert_eq!(parse_openai_duration("0.5ms"), Some(Duration::from_micros(500)));
        assert_eq!(parse_openai_duration("2d"), Some(Duration::from_secs(172_800)));

        for invalid in ["", "1", "s", "-1s", "1..2s", "1.s", "1 s", "18446744073709551616s"] {
            assert_eq!(parse_openai_duration(invalid), None, "accepted {invalid:?}");
        }
    }

    #[test]
    fn parses_http_date_retry_after_and_clamps_past_dates() {
        let future = headers(&[("retry-after", "Tue, 14 Nov 2023 22:14:20 GMT")]);
        let past = headers(&[("retry-after", "Tue, 14 Nov 2023 22:13:00 GMT")]);

        let snapshot = RateLimitSnapshot::from_openai_headers(&future, now()).unwrap();
        assert_eq!(snapshot.retry_after, Some(Duration::from_secs(60)));
        let snapshot = RateLimitSnapshot::from_anthropic_headers(&past, now()).unwrap();
        assert_eq!(snapshot.retry_after, Some(Duration::ZERO));
    }

    #[test]
    fn cache_normalizes_keys_and_merges_partial_windows() {
        let initial_reset = now() + chrono::Duration::minutes(1);
        let newer_reset = initial_reset + chrono::Duration::minutes(1);
        let initial = RateLimitSnapshot {
            requests: Some(RateLimitWindow {
                limit: Some(100),
                remaining: Some(80),
                resets_at: Some(initial_reset),
            }),
            tokens: Some(RateLimitWindow {
                limit: Some(10_000),
                remaining: Some(8_000),
                resets_at: Some(initial_reset),
            }),
            retry_after: Some(Duration::from_secs(30)),
            ..RateLimitSnapshot::default()
        };
        let partial = RateLimitSnapshot {
            requests: Some(RateLimitWindow { limit: None, remaining: Some(79), resets_at: None }),
            tokens: Some(RateLimitWindow {
                limit: None,
                remaining: None,
                resets_at: Some(newer_reset),
            }),
            retry_after: Some(Duration::from_secs(5)),
            ..RateLimitSnapshot::default()
        };

        let mut cache = RateLimitCache::new();
        cache.update(" OpenAI ", " gpt-4o ", initial);
        let cached = *cache.update("openai", "gpt-4o", partial).unwrap();
        assert_eq!(
            cached.requests,
            Some(RateLimitWindow {
                limit: Some(100),
                remaining: Some(79),
                resets_at: Some(initial_reset),
            })
        );
        assert_eq!(
            cached.tokens,
            Some(RateLimitWindow {
                limit: Some(10_000),
                remaining: Some(8_000),
                resets_at: Some(newer_reset),
            })
        );
        assert_eq!(cached.retry_after, Some(Duration::from_secs(5)));
        assert_eq!(cache.get("OPENAI", "gpt-4o"), Some(&cached));
        assert_eq!(cache.get("openai", " gpt-4o "), Some(&cached));
        assert_eq!(cache.get("openai", "GPT-4o"), None);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn cache_ignores_empty_snapshots_and_tracks_independent_models() {
        let snapshot = RateLimitSnapshot {
            requests: Some(RateLimitWindow { remaining: Some(4), ..RateLimitWindow::default() }),
            ..RateLimitSnapshot::default()
        };
        let mut cache = RateLimitCache::new();
        assert!(cache.is_empty());
        assert_eq!(cache.update("anthropic", "claude", RateLimitSnapshot::default()), None);
        assert!(cache.is_empty());

        cache.update("anthropic", "claude", snapshot);
        cache.update("anthropic", "claude-opus", snapshot);
        assert_eq!(cache.len(), 2);
        assert!(!cache.is_empty());
    }
}
