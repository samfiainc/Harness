//! `web_fetch`: read a public web page as text, without becoming a proxy into private
//! networks.

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use reqwest::{
    StatusCode, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{ACCEPT, CONTENT_TYPE, LOCATION},
};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::time;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, html_text::html_to_text_with,
    tool::arguments,
};

/// What kind of network an IP address belongs to, for server-side request forgery checks.
///
/// Only [`AddressClass::Public`] addresses are reachable by default.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressClass {
    /// Globally routable.
    Public,
    /// `0.0.0.0/8` and `::`, which commonly reach the local host.
    Unspecified,
    /// `127.0.0.0/8` and `::1`.
    Loopback,
    /// RFC 1918 networks, IPv6 unique-local and the deprecated site-local range.
    Private,
    /// `100.64.0.0/10`, shared address space used behind carrier-grade NAT and by overlays.
    CarrierGradeNat,
    /// `169.254.0.0/16` and `fe80::/10`.
    LinkLocal,
    /// Cloud instance metadata endpoints.
    Metadata,
    /// `224.0.0.0/4` and `ff00::/8`.
    Multicast,
    /// `255.255.255.255`.
    Broadcast,
    /// Documentation, benchmarking, protocol-assignment and other ranges that are never a
    /// legitimate public destination.
    Reserved,
}

impl AddressClass {
    #[must_use]
    pub fn is_public(self) -> bool {
        self == Self::Public
    }

    /// A short lower-case description suitable for error messages.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Unspecified => "unspecified",
            Self::Loopback => "loopback",
            Self::Private => "private network",
            Self::CarrierGradeNat => "carrier-grade NAT",
            Self::LinkLocal => "link-local",
            Self::Metadata => "cloud metadata",
            Self::Multicast => "multicast",
            Self::Broadcast => "broadcast",
            Self::Reserved => "reserved",
        }
    }
}

/// Classify an address, looking through every IPv6 form that embeds an IPv4 address.
///
/// IPv4-mapped (`::ffff:a.b.c.d`), IPv4-compatible (`::a.b.c.d`), NAT64 (`64:ff9b::/96`
/// and `64:ff9b:1::/48`) and 6to4 (`2002::/16`) addresses take the class of the IPv4
/// address they carry, so they cannot be used to disguise a private destination.
#[must_use]
pub fn classify_address(address: IpAddr) -> AddressClass {
    match address {
        IpAddr::V4(address) => classify_v4(address),
        IpAddr::V6(address) => classify_v6(address),
    }
}

fn classify_v4(address: Ipv4Addr) -> AddressClass {
    let [a, b, c, d] = address.octets();
    match (a, b, c, d) {
        (169, 254, 169, 254) | (100, 100, 100, 200) | (192, 0, 0, 192) => AddressClass::Metadata,
        (255, 255, 255, 255) => AddressClass::Broadcast,
        (0, ..) => AddressClass::Unspecified,
        (127, ..) => AddressClass::Loopback,
        (10, ..) | (192, 168, ..) => AddressClass::Private,
        (172, 16..=31, ..) => AddressClass::Private,
        (100, 64..=127, ..) => AddressClass::CarrierGradeNat,
        (169, 254, ..) => AddressClass::LinkLocal,
        (224..=239, ..) => AddressClass::Multicast,
        // Protocol assignments, documentation (TEST-NET-1/2/3), 6to4 relay anycast,
        // benchmarking, and the former class E.
        (192, 0, 0, _)
        | (192, 0, 2, _)
        | (198, 51, 100, _)
        | (203, 0, 113, _)
        | (192, 88, 99, _)
        | (198, 18..=19, ..)
        | (240..=255, ..) => AddressClass::Reserved,
        _ => AddressClass::Public,
    }
}

fn classify_v6(address: Ipv6Addr) -> AddressClass {
    let segments = address.segments();
    let embedded = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        Ipv4Addr::new(a, b, c, d)
    };
    if address.is_unspecified() {
        return AddressClass::Unspecified;
    }
    if address.is_loopback() {
        return AddressClass::Loopback;
    }
    match segments {
        // IPv4-mapped and the deprecated IPv4-compatible form.
        [0, 0, 0, 0, 0, 0xffff, high, low] | [0, 0, 0, 0, 0, 0, high, low] => {
            classify_v4(embedded(high, low))
        }
        // NAT64 well-known and local-use prefixes.
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x64, 0xff9b, 1, _, _, _, high, low] => {
            classify_v4(embedded(high, low))
        }
        // 6to4 carries the IPv4 address right after the prefix.
        [0x2002, high, low, ..] => classify_v4(embedded(high, low)),
        // AWS IMDS over IPv6.
        [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] => AddressClass::Metadata,
        [first, ..] if first & 0xfe00 == 0xfc00 => AddressClass::Private,
        [first, ..] if first & 0xffc0 == 0xfe80 => AddressClass::LinkLocal,
        [first, ..] if first & 0xffc0 == 0xfec0 => AddressClass::Private,
        [first, ..] if first & 0xff00 == 0xff00 => AddressClass::Multicast,
        // Documentation, discard-only, Teredo, ORCHID and benchmarking prefixes.
        [0x2001, 0x0db8, ..] | [0x0100, 0, 0, 0, ..] | [0x2001, 0, ..] => AddressClass::Reserved,
        [0x2001, second, ..] if second & 0xfff0 == 0x0010 || second & 0xfff0 == 0x0020 => {
            AddressClass::Reserved
        }
        [0x2001, 0x0002, 0, ..] => AddressClass::Reserved,
        _ => AddressClass::Public,
    }
}

// ---------------------------------------------------------------------------
// Destination policy
// ---------------------------------------------------------------------------

/// A destination the fetch tool refuses to contact.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
#[error("{host} resolves to {address}, a {} address", .class.describe())]
pub struct BlockedAddress {
    pub host: String,
    pub address: IpAddr,
    pub class: AddressClass,
}

/// Which destinations may be contacted.
#[derive(Clone, Debug, Default)]
struct AddressPolicy {
    allow_private: bool,
    /// Host names or IP literals exempt from the address check, lower-case.
    allowed_hosts: BTreeSet<String>,
}

impl AddressPolicy {
    fn exempts(&self, host: &str) -> bool {
        self.allow_private || self.allowed_hosts.contains(&normalize_host(host))
    }

    /// Check every address a host resolved to; a single non-public one refuses the host.
    fn check(&self, host: &str, addresses: &[IpAddr]) -> Result<(), BlockedAddress> {
        if self.exempts(host) {
            return Ok(());
        }
        for address in addresses {
            let class = classify_address(*address);
            if !class.is_public() {
                return Err(BlockedAddress { host: host.to_owned(), address: *address, class });
            }
        }
        Ok(())
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Resolves names for the HTTP client and refuses hosts with non-public addresses.
///
/// Checking at connection time, on the addresses actually used, closes the gap between a
/// separate "is this host safe" lookup and the connection (DNS rebinding).
struct GuardedResolver {
    policy: Arc<AddressPolicy>,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = Arc::clone(&self.policy);
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?.collect::<Vec<_>>();
            let addresses = resolved.iter().map(SocketAddr::ip).collect::<Vec<_>>();
            policy.check(&host, &addresses)?;
            Ok(Box::new(resolved.into_iter()) as Addrs)
        })
    }
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Default cap on bytes downloaded from one URL.
pub const DEFAULT_MAX_DOWNLOAD_BYTES: usize = 5 * 1024 * 1024;
/// Default number of redirects followed.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_URL_BYTES: usize = 8 * 1024;
/// How much of a body is inspected to decide whether undeclared content is text.
const SNIFF_BYTES: usize = 8 * 1024;

/// Fetches a URL and returns its content as text.
///
/// By default only public internet addresses may be contacted. Proxies configured through
/// the environment are ignored, because a proxy would resolve names itself and bypass the
/// address check.
#[derive(Clone, Debug)]
pub struct WebFetch {
    policy: AddressPolicy,
    max_download_bytes: usize,
    max_redirects: usize,
    timeout: Duration,
    client: Arc<OnceLock<Result<reqwest::Client, String>>>,
}

impl Default for WebFetch {
    fn default() -> Self {
        Self {
            policy: AddressPolicy::default(),
            max_download_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            timeout: DEFAULT_TIMEOUT,
            client: Arc::new(OnceLock::new()),
        }
    }
}

impl WebFetch {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Permit loopback, private and other non-public destinations.
    ///
    /// This turns the tool into a way to reach anything the harness host can reach,
    /// including cloud metadata services. Enable only for trusted, local use.
    #[must_use]
    pub fn allow_private_addresses(mut self, allow: bool) -> Self {
        self.policy.allow_private = allow;
        self.reset_client()
    }

    /// Exempt one host name or IP literal (for example `localhost`) from the address check.
    #[must_use]
    pub fn allow_host(mut self, host: impl AsRef<str>) -> Self {
        self.policy.allowed_hosts.insert(normalize_host(host.as_ref()));
        self.reset_client()
    }

    /// Stop downloading a response after this many bytes.
    #[must_use]
    pub fn max_download_bytes(mut self, bytes: usize) -> Self {
        self.max_download_bytes = bytes.max(1);
        self
    }

    /// Follow at most this many redirects; zero disables redirects.
    #[must_use]
    pub fn max_redirects(mut self, redirects: usize) -> Self {
        self.max_redirects = redirects;
        self
    }

    /// Total time allowed for one fetch, including redirects and the body.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The client captures the policy, so it must be rebuilt when the policy changes.
    fn reset_client(mut self) -> Self {
        self.client = Arc::new(OnceLock::new());
        self
    }

    fn client(&self) -> Result<&reqwest::Client, ToolError> {
        self.client
            .get_or_init(|| {
                reqwest::Client::builder()
                    .user_agent(concat!("harness-web-fetch/", env!("CARGO_PKG_VERSION")))
                    // Redirects are followed by hand so every hop is validated.
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .referer(false)
                    .connect_timeout(Duration::from_secs(10))
                    .dns_resolver(Arc::new(GuardedResolver {
                        policy: Arc::new(self.policy.clone()),
                    }))
                    .build()
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|error| {
                ToolError::Denied(format!("cannot initialise the HTTP client: {error}"))
            })
    }

    /// Validate a URL before any network activity: scheme, credentials, literal addresses.
    fn check_url(&self, url: &Url) -> Result<(), ToolError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ToolError::Denied(format!(
                "web_fetch only supports http and https URLs, not {}:",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ToolError::Denied(
                "web_fetch does not send credentials embedded in a URL".into(),
            ));
        }
        let Some(host) = url.host_str() else {
            return Err(ToolError::Denied(format!("{url} has no host")));
        };
        // The URL parser has already normalised every IPv4 spelling (decimal, hex, short
        // forms) to dotted-quad and bracketed IPv6, so a literal address parses here.
        let Ok(address) = host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>()
        else {
            // Names are checked by the resolver, on the addresses actually connected to.
            return Ok(());
        };
        self.policy
            .check(&address.to_string(), &[address])
            .map_err(|blocked| refusal(url, &blocked))
    }

    async fn fetch(&self, start: Url) -> Result<Fetched, ToolError> {
        let client = self.client()?;
        let mut url = start;
        let mut redirects = Vec::new();
        let response = loop {
            self.check_url(&url)?;
            let response = client
                .get(url.clone())
                .header(ACCEPT, "text/html, text/plain, application/json, text/*;q=0.9, */*;q=0.5")
                .send()
                .await
                .map_err(|error| request_error(&url, &error))?;
            if !is_followed_redirect(response.status()) {
                break response;
            }
            let Some(location) = response.headers().get(LOCATION) else { break response };
            if redirects.len() >= self.max_redirects {
                return Err(ToolError::Denied(format!(
                    "{url} redirected more than {} times",
                    self.max_redirects
                )));
            }
            let next =
                location.to_str().ok().and_then(|location| url.join(location).ok()).ok_or_else(
                    || ToolError::Denied(format!("{url} sent an invalid redirect location")),
                )?;
            redirects.push(url.to_string());
            url = next;
        };

        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(ContentType::parse);
        let declared = content_type.as_ref().map_or(BodyKind::Unknown, ContentType::kind);
        if declared == BodyKind::Binary {
            return Err(ToolError::Denied(format!(
                "{url} is {}, not text; web_fetch cannot return binary content",
                content_type
                    .as_ref()
                    .map_or("binary", |content_type| content_type.essence.as_str())
            )));
        }

        let mut response = response;
        let mut body = Vec::new();
        let mut download_truncated = false;
        while let Some(chunk) =
            response.chunk().await.map_err(|error| request_error(&url, &error))?
        {
            let room = self.max_download_bytes - body.len();
            if chunk.len() > room {
                body.extend_from_slice(&chunk[..room]);
                download_truncated = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }

        let kind = match declared {
            BodyKind::Unknown => sniff(&body),
            declared => declared,
        };
        // Text never contains NUL; a declared text type carrying it is mislabelled binary.
        if kind == BodyKind::Binary || body.iter().take(SNIFF_BYTES).any(|byte| *byte == 0) {
            return Err(ToolError::Denied(format!(
                "{url} returned binary data; web_fetch cannot return binary content"
            )));
        }
        let charset =
            content_type.as_ref().and_then(|content_type| content_type.charset.as_deref());
        let text = decode_body(&body, charset);
        Ok(Fetched {
            url,
            status,
            content_type: content_type.map(|content_type| content_type.essence),
            is_html: kind == BodyKind::Html,
            text,
            downloaded_bytes: body.len(),
            download_truncated,
            redirects,
        })
    }
}

struct Fetched {
    url: Url,
    status: StatusCode,
    content_type: Option<String>,
    is_html: bool,
    text: String,
    downloaded_bytes: usize,
    download_truncated: bool,
    redirects: Vec<String>,
}

fn is_followed_redirect(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn refusal(url: &Url, blocked: &BlockedAddress) -> ToolError {
    ToolError::Denied(format!(
        "web_fetch refuses {url}: {blocked}; only public internet hosts may be fetched"
    ))
}

/// Turn a transport error into something actionable, surfacing an address refusal that the
/// HTTP client wrapped in its own connection error.
fn request_error(url: &Url, error: &reqwest::Error) -> ToolError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    let mut messages: Vec<String> = Vec::new();
    while let Some(current) = source {
        if let Some(blocked) = current.downcast_ref::<BlockedAddress>() {
            return refusal(url, blocked);
        }
        let message = current.to_string();
        // Wrappers often repeat their source's text; keep each distinct message once.
        if !messages.iter().any(|seen| seen.contains(&message)) {
            messages.push(message);
        }
        source = current.source();
    }
    ToolError::io(url.as_str(), std::io::Error::other(messages.join(": ")))
}

// ---------------------------------------------------------------------------
// Content handling
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BodyKind {
    Html,
    Text,
    Binary,
    /// No usable declaration; decide from the bytes.
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ContentType {
    /// `type/subtype`, lower-case, without parameters.
    essence: String,
    charset: Option<String>,
}

impl ContentType {
    fn parse(header: &str) -> Self {
        let mut parts = header.split(';');
        let essence = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let charset = parts.find_map(|parameter| {
            let (name, value) = parameter.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| value.trim().trim_matches(['"', '\'']).to_ascii_lowercase())
        });
        Self { essence, charset }
    }

    fn kind(&self) -> BodyKind {
        let essence = self.essence.as_str();
        let (kind, subtype) = essence.split_once('/').unwrap_or((essence, ""));
        match (kind, subtype) {
            ("text", "html") | ("application", "xhtml+xml") => BodyKind::Html,
            ("", _) | ("application", "octet-stream" | "unknown") | ("*", _) => BodyKind::Unknown,
            ("text", _) => BodyKind::Text,
            (_, subtype) if subtype.ends_with("+json") || subtype.ends_with("+xml") => {
                BodyKind::Text
            }
            (
                "application",
                "json"
                | "xml"
                | "javascript"
                | "x-javascript"
                | "ecmascript"
                | "yaml"
                | "x-yaml"
                | "toml"
                | "x-ndjson"
                | "ndjson"
                | "jsonl"
                | "graphql"
                | "sql"
                | "x-sh"
                | "x-www-form-urlencoded"
                | "csv"
                | "rtf",
            ) => BodyKind::Text,
            _ => BodyKind::Binary,
        }
    }
}

/// Decide whether undeclared content is HTML, plain text or binary from its first bytes.
fn sniff(body: &[u8]) -> BodyKind {
    let sample = &body[..body.len().min(SNIFF_BYTES)];
    if sample.contains(&0) {
        return BodyKind::Binary;
    }
    let text = match std::str::from_utf8(sample) {
        Ok(text) => text,
        // A sample may end in the middle of a character; anything else is not text.
        Err(error) if error.error_len().is_none() => {
            std::str::from_utf8(&sample[..error.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return BodyKind::Binary,
    };
    let start = text.trim_start().get(..15).unwrap_or(text.trim_start()).to_ascii_lowercase();
    if start.starts_with("<!doctype html") || start.starts_with("<html") {
        BodyKind::Html
    } else {
        BodyKind::Text
    }
}

fn decode_body(body: &[u8], charset: Option<&str>) -> String {
    match charset {
        // Every byte is the code point of the same value; close enough for windows-1252.
        Some("iso-8859-1" | "latin1" | "latin-1" | "windows-1252" | "cp1252") => {
            body.iter().map(|byte| char::from(*byte)).collect()
        }
        _ => String::from_utf8_lossy(body).into_owned(),
    }
}

// ---------------------------------------------------------------------------
// The tool
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchArgs {
    url: String,
    max_bytes: Option<usize>,
    #[serde(default)]
    raw: bool,
}

fn parse_url(input: &str) -> Result<Url, ToolError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(ToolError::invalid("web_fetch", "url must not be empty"));
    }
    if input.len() > MAX_URL_BYTES {
        return Err(ToolError::invalid(
            "web_fetch",
            format!("url is longer than {MAX_URL_BYTES} bytes"),
        ));
    }
    Url::parse(input).map_err(|error| {
        ToolError::invalid(
            "web_fetch",
            format!(
                "{input:?} is not an absolute URL ({error}); include the scheme, e.g. https://"
            ),
        )
    })
}

#[async_trait]
impl Tool for WebFetch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch a public http(s) URL with GET and return its content as text. HTML is converted to readable Markdown-like text (scripts, styles and navigation removed, links kept); plain text, JSON and XML are returned as-is; binary content is refused. Follows a few redirects. Cannot reach localhost, private networks or cloud metadata addresses, and sends no cookies or credentials.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["url"],
                "properties": {
                    "url": { "type": "string", "minLength": 1, "description": "Absolute http:// or https:// URL" },
                    "max_bytes": { "type": "integer", "minimum": 1, "description": "Return at most this many bytes of text; capped by the session's output limit" },
                    "raw": { "type": "boolean", "default": false, "description": "Return HTML source instead of converting it to text" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: FetchArgs = arguments(value, "web_fetch")?;
        if args.max_bytes == Some(0) {
            return Err(ToolError::invalid("web_fetch", "max_bytes must be at least 1"));
        }
        let url = parse_url(&args.url)?;
        self.check_url(&url)?;
        // Finish inside the registry's own deadline so the failure names the URL.
        let timeout = self.timeout.min(context.timeout.saturating_sub(context.timeout / 10));
        let fetched = tokio::select! {
            biased;
            () = context.cancellation.cancelled() => return Err(ToolError::Cancelled),
            () = time::sleep(timeout) => {
                return Err(ToolError::io(
                    url.as_str(),
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("no complete response within {} ms", timeout.as_millis()),
                    ),
                ));
            }
            fetched = self.fetch(url.clone()) => fetched?,
        };

        let mut title = None;
        let body = if fetched.is_html && !args.raw {
            let base = fetched.url.clone();
            let converted =
                html_to_text_with(&fetched.text, &|href| base.join(href).ok().map(String::from));
            title = converted.title;
            converted.text
        } else {
            fetched.text
        };

        let reason = fetched.status.canonical_reason().unwrap_or("");
        let mut text = format!("HTTP {} {reason}", fetched.status.as_u16()).trim_end().to_owned();
        text.push_str(&format!(" — {}", fetched.url));
        if let Some(content_type) = &fetched.content_type {
            text.push_str(&format!(" ({content_type})"));
        }
        if let Some(title) = &title {
            text.push_str(&format!("\nTitle: {title}"));
        }
        if fetched.download_truncated {
            text.push_str(&format!(
                "\n[download stopped after {} bytes; the content below is incomplete]",
                fetched.downloaded_bytes
            ));
        }
        let limit = args
            .max_bytes
            .map_or(context.max_output_bytes, |max| max.min(context.max_output_bytes));
        let (body, clipped) = truncate_utf8(body.trim(), limit);
        text.push_str("\n\n");
        text.push_str(if body.is_empty() { "(empty response body)" } else { &body });

        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "url": url.as_str(),
                "final_url": fetched.url.as_str(),
                "status": fetched.status.as_u16(),
                "ok": fetched.status.is_success(),
                "content_type": fetched.content_type,
                "title": title,
                "redirects": fetched.redirects,
                "downloaded_bytes": fetched.downloaded_bytes,
                "download_truncated": fetched.download_truncated,
            }))
            .truncated(clipped || fetched.download_truncated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ipv4_addresses() {
        use AddressClass::{
            Broadcast, CarrierGradeNat, LinkLocal, Loopback, Metadata, Multicast, Private, Public,
            Reserved, Unspecified,
        };
        for (address, expected) in [
            ("8.8.8.8", Public),
            ("1.1.1.1", Public),
            ("93.184.216.34", Public),
            ("172.15.255.255", Public),
            ("172.32.0.1", Public),
            ("100.63.255.255", Public),
            ("100.128.0.1", Public),
            ("169.253.1.1", Public),
            ("192.0.1.1", Public),
            ("198.17.255.255", Public),
            ("198.20.0.1", Public),
            ("223.255.255.255", Public),
            ("0.0.0.0", Unspecified),
            ("0.1.2.3", Unspecified),
            ("127.0.0.1", Loopback),
            ("127.255.255.254", Loopback),
            ("10.0.0.1", Private),
            ("10.255.255.255", Private),
            ("172.16.0.1", Private),
            ("172.31.255.255", Private),
            ("192.168.0.1", Private),
            ("192.168.255.255", Private),
            ("100.64.0.1", CarrierGradeNat),
            ("100.127.255.255", CarrierGradeNat),
            ("169.254.0.1", LinkLocal),
            ("169.254.170.2", LinkLocal),
            ("169.254.169.254", Metadata),
            ("100.100.100.200", Metadata),
            ("192.0.0.192", Metadata),
            ("224.0.0.1", Multicast),
            ("239.255.255.255", Multicast),
            ("255.255.255.255", Broadcast),
            ("240.0.0.1", Reserved),
            ("192.0.0.8", Reserved),
            ("192.0.2.1", Reserved),
            ("198.51.100.7", Reserved),
            ("203.0.113.9", Reserved),
            ("198.18.0.1", Reserved),
            ("198.19.255.255", Reserved),
            ("192.88.99.1", Reserved),
        ] {
            let parsed: IpAddr = address.parse().unwrap();
            assert_eq!(classify_address(parsed), expected, "{address}");
        }
    }

    #[test]
    fn classifies_ipv6_addresses() {
        use AddressClass::{
            LinkLocal, Loopback, Metadata, Multicast, Private, Public, Reserved, Unspecified,
        };
        for (address, expected) in [
            ("2606:4700:4700::1111", Public),
            ("2001:4860:4860::8888", Public),
            ("2a00:1450:4001:81b::200e", Public),
            ("::", Unspecified),
            ("::1", Loopback),
            ("fc00::1", Private),
            ("fd12:3456:789a::1", Private),
            ("fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", Private),
            ("fec0::1", Private),
            ("fe80::1", LinkLocal),
            ("febf::1", LinkLocal),
            ("ff02::1", Multicast),
            ("ff0e::1", Multicast),
            ("fd00:ec2::254", Metadata),
            ("2001:db8::1", Reserved),
            ("100::1", Reserved),
            ("2001::1", Reserved),
            ("2001:10::1", Reserved),
            ("2001:20::1", Reserved),
            ("2001:2::1", Reserved),
        ] {
            let parsed: IpAddr = address.parse().unwrap();
            assert_eq!(classify_address(parsed), expected, "{address}");
        }
    }

    #[test]
    fn ipv6_forms_embedding_ipv4_take_the_embedded_class() {
        use AddressClass::{
            CarrierGradeNat, LinkLocal, Loopback, Metadata, Private, Public, Unspecified,
        };
        for (address, expected) in [
            // IPv4-mapped.
            ("::ffff:127.0.0.1", Loopback),
            ("::ffff:7f00:1", Loopback),
            ("::ffff:10.0.0.1", Private),
            ("::ffff:192.168.1.1", Private),
            ("::ffff:169.254.169.254", Metadata),
            ("::ffff:100.64.0.1", CarrierGradeNat),
            ("::ffff:0.0.0.0", Unspecified),
            ("::ffff:8.8.8.8", Public),
            // IPv4-compatible (deprecated).
            ("::127.0.0.1", Loopback),
            ("::10.1.2.3", Private),
            ("::169.254.1.1", LinkLocal),
            // NAT64.
            ("64:ff9b::127.0.0.1", Loopback),
            ("64:ff9b::a00:1", Private),
            ("64:ff9b::808:808", Public),
            ("64:ff9b:1::169.254.169.254", Metadata),
            // 6to4.
            ("2002:7f00:1::1", Loopback),
            ("2002:c0a8:101::1", Private),
            ("2002:808:808::1", Public),
        ] {
            let parsed: IpAddr = address.parse().unwrap();
            assert_eq!(classify_address(parsed), expected, "{address}");
        }
    }

    #[test]
    fn only_public_addresses_are_public() {
        assert!(AddressClass::Public.is_public());
        for class in [
            AddressClass::Unspecified,
            AddressClass::Loopback,
            AddressClass::Private,
            AddressClass::CarrierGradeNat,
            AddressClass::LinkLocal,
            AddressClass::Metadata,
            AddressClass::Multicast,
            AddressClass::Broadcast,
            AddressClass::Reserved,
        ] {
            assert!(!class.is_public());
            assert!(!class.describe().is_empty());
        }
    }
}

#[cfg(test)]
mod fetch_tests {
    use std::sync::Mutex;

    use tempfile::tempdir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task::JoinHandle,
    };

    use super::*;
    use crate::Workspace;

    /// A minimal HTTP/1.1 server on the loopback interface that records requested paths.
    struct TestServer {
        address: SocketAddr,
        hits: Arc<Mutex<Vec<String>>>,
        task: JoinHandle<()>,
    }

    impl TestServer {
        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.address)
        }

        fn hits(&self) -> Vec<String> {
            self.hits.lock().unwrap().clone()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut head =
            format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    fn ok(content_type: &str, body: &[u8]) -> Vec<u8> {
        response("200 OK", &[("Content-Type", content_type)], body)
    }

    fn redirect(location: &str) -> Vec<u8> {
        response("302 Found", &[("Location", location)], b"")
    }

    /// Serve `handler(path)`; the path `/hang` never answers.
    async fn serve(handler: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&hits);
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { return };
                let handler = Arc::clone(&handler);
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 1024];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => request.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request).into_owned();
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    recorded.lock().unwrap().push(path.clone());
                    if path == "/hang" {
                        std::future::pending::<()>().await;
                    }
                    let _ = stream.write_all(&handler(&path)).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        TestServer { address, hits, task }
    }

    fn local() -> WebFetch {
        WebFetch::new().allow_private_addresses(true)
    }

    fn context() -> (tempfile::TempDir, ToolContext) {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        (temp, context)
    }

    fn denied(error: &ToolError) -> &str {
        match error {
            ToolError::Denied(message) => message,
            other => panic!("expected a refusal, got {other}"),
        }
    }

    #[tokio::test]
    async fn html_is_converted_with_title_and_absolute_links() {
        let server = serve(|_| {
            ok(
                "text/html; charset=utf-8",
                b"<html><head><title>Docs</title><script>track()</script></head><body>\
                  <nav><a href='/'>Home</a></nav><h1>Guide</h1>\
                  <p>Read <a href=\"intro.html\">the intro</a> or <a href=\"/api\">API</a>.</p></body></html>",
            )
        })
        .await;
        let (_temp, context) = context();
        let output = local()
            .execute(json!({"url": server.url("/docs/index.html")}), &context)
            .await
            .unwrap();
        let base = server.url("");
        assert_eq!(
            output.output,
            format!(
                "HTTP 200 OK — {base}/docs/index.html (text/html)\nTitle: Docs\n\n# Guide\n\nRead [the intro]({base}/docs/intro.html) or [API]({base}/api)."
            )
        );
        assert_eq!(output.structured["status"], 200);
        assert_eq!(output.structured["ok"], true);
        assert_eq!(output.structured["title"], "Docs");
        assert_eq!(output.structured["content_type"], "text/html");
        assert_eq!(output.structured["redirects"], json!([]));
        assert!(!output.truncated);
        assert_eq!(server.hits(), ["/docs/index.html"]);
    }

    #[tokio::test]
    async fn raw_returns_html_source() {
        let server = serve(|_| ok("text/html", b"<p>Hello <b>there</b></p>")).await;
        let (_temp, context) = context();
        let output =
            local().execute(json!({"url": server.url("/"), "raw": true}), &context).await.unwrap();
        assert!(output.output.ends_with("\n\n<p>Hello <b>there</b></p>"));
        assert_eq!(output.structured["title"], Value::Null);
    }

    #[tokio::test]
    async fn text_and_json_pass_through_unchanged() {
        let server = serve(|path| match path {
            "/data.json" => ok("application/json", br#"{"a": [1, 2], "b": "<p>"}"#),
            "/feed" => ok("application/atom+xml", b"<feed><title>x</title></feed>"),
            "/problem" => {
                ok("application/problem+json; charset=utf-8", br#"{"type":"about:blank"}"#)
            }
            _ => ok("text/plain; charset=utf-8", "plain <b>text</b> ✓".as_bytes()),
        })
        .await;
        let (_temp, context) = context();
        for (path, expected) in [
            ("/data.json", r#"{"a": [1, 2], "b": "<p>"}"#),
            ("/feed", "<feed><title>x</title></feed>"),
            ("/problem", r#"{"type":"about:blank"}"#),
            ("/readme.txt", "plain <b>text</b> ✓"),
        ] {
            let output = local().execute(json!({"url": server.url(path)}), &context).await.unwrap();
            assert_eq!(output.output.split_once("\n\n").unwrap().1, expected, "{path}");
        }
    }

    #[tokio::test]
    async fn binary_content_is_refused() {
        let server = serve(|path| match path {
            "/image" => ok("image/png", b"\x89PNG\r\n\x1a\n"),
            "/pdf" => ok("application/pdf", b"%PDF-1.7"),
            "/blob" => ok("application/octet-stream", b"\x00\x01\x02binary"),
            "/untyped" => response("200 OK", &[], b"\xff\xfe\x00\x00"),
            "/mislabelled" => ok("text/plain", b"text\x00with nul"),
            _ => ok("application/zip", b"PK\x03\x04"),
        })
        .await;
        let (_temp, context) = context();
        for (path, expected) in [
            ("/image", "is image/png, not text"),
            ("/pdf", "is application/pdf, not text"),
            ("/zip", "is application/zip, not text"),
            ("/blob", "returned binary data"),
            ("/untyped", "returned binary data"),
            ("/mislabelled", "returned binary data"),
        ] {
            let error =
                local().execute(json!({"url": server.url(path)}), &context).await.unwrap_err();
            assert!(denied(&error).contains(expected), "{path}: {error}");
        }
    }

    #[tokio::test]
    async fn undeclared_content_is_sniffed() {
        let server = serve(|path| match path {
            "/page" => response(
                "200 OK",
                &[],
                b"  <!DOCTYPE HTML><html><body><h2>Sniffed</h2></body></html>",
            ),
            "/text" => ok("application/octet-stream", b"just text"),
            _ => response("200 OK", &[], b""),
        })
        .await;
        let (_temp, context) = context();
        let page = local().execute(json!({"url": server.url("/page")}), &context).await.unwrap();
        assert!(page.output.ends_with("\n\n## Sniffed"));
        let text = local().execute(json!({"url": server.url("/text")}), &context).await.unwrap();
        assert!(text.output.ends_with("\n\njust text"));
        let empty = local().execute(json!({"url": server.url("/empty")}), &context).await.unwrap();
        assert!(empty.output.ends_with("\n\n(empty response body)"));
    }

    #[tokio::test]
    async fn error_statuses_are_reported_with_their_body() {
        let server = serve(|_| {
            response("404 Not Found", &[("Content-Type", "text/html")], b"<h1>Gone</h1>")
        })
        .await;
        let (_temp, context) = context();
        let output =
            local().execute(json!({"url": server.url("/missing")}), &context).await.unwrap();
        assert!(output.output.starts_with("HTTP 404 Not Found — "));
        assert!(output.output.ends_with("# Gone"));
        assert_eq!(output.structured["status"], 404);
        assert_eq!(output.structured["ok"], false);
    }

    #[tokio::test]
    async fn latin1_bodies_are_decoded() {
        let server = serve(|_| ok("text/plain; charset=ISO-8859-1", b"caf\xe9 \xfcber")).await;
        let (_temp, context) = context();
        let output = local().execute(json!({"url": server.url("/")}), &context).await.unwrap();
        assert!(output.output.ends_with("café über"));
    }

    #[tokio::test]
    async fn download_and_output_are_capped() {
        let server = serve(|_| ok("text/plain", "0123456789".repeat(10_000).as_bytes())).await;
        let (_temp, mut context) = context();

        let capped = local().max_download_bytes(1000);
        let output = capped.execute(json!({"url": server.url("/")}), &context).await.unwrap();
        assert!(output.truncated);
        assert_eq!(output.structured["download_truncated"], true);
        assert_eq!(output.structured["downloaded_bytes"], 1000);
        assert!(output.output.contains("[download stopped after 1000 bytes"));

        let output = local()
            .execute(json!({"url": server.url("/"), "max_bytes": 50}), &context)
            .await
            .unwrap();
        assert!(output.truncated);
        assert_eq!(output.structured["download_truncated"], false);
        let body = output.output.split_once("\n\n").unwrap().1;
        assert!(body.len() <= 50, "{body:?}");
        assert!(body.starts_with("0123456789"));

        // The session output limit wins over a larger request.
        context.max_output_bytes = 40;
        let output = local()
            .execute(json!({"url": server.url("/"), "max_bytes": 5000}), &context)
            .await
            .unwrap();
        assert!(output.output.split_once("\n\n").unwrap().1.len() <= 40);
    }

    #[tokio::test]
    async fn redirects_are_followed_and_recorded() {
        let server = serve(|path| match path {
            "/a" => redirect("/b?x=1"),
            "/b?x=1" => response("307 Temporary Redirect", &[("Location", "c/final")], b""),
            "/c/final" => ok("text/plain", b"arrived"),
            _ => response("404 Not Found", &[], b""),
        })
        .await;
        let (_temp, context) = context();
        let output = local().execute(json!({"url": server.url("/a")}), &context).await.unwrap();
        assert!(output.output.ends_with("arrived"));
        assert_eq!(output.structured["final_url"], server.url("/c/final"));
        assert_eq!(output.structured["url"], server.url("/a"));
        assert_eq!(output.structured["redirects"], json!([server.url("/a"), server.url("/b?x=1")]));
        assert_eq!(server.hits(), ["/a", "/b?x=1", "/c/final"]);
    }

    #[tokio::test]
    async fn redirect_limit_is_enforced() {
        let server = serve(|path| {
            let hop: usize = path.trim_start_matches("/hop").parse().unwrap_or(0);
            redirect(&format!("/hop{}", hop + 1))
        })
        .await;
        let (_temp, context) = context();
        let error = local()
            .max_redirects(3)
            .execute(json!({"url": server.url("/hop0")}), &context)
            .await
            .unwrap_err();
        assert!(denied(&error).contains("redirected more than 3 times"), "{error}");
        assert_eq!(server.hits().len(), 4);

        let error = local()
            .max_redirects(0)
            .execute(json!({"url": server.url("/hop0")}), &context)
            .await
            .unwrap_err();
        assert!(denied(&error).contains("more than 0 times"), "{error}");
    }

    #[tokio::test]
    async fn a_redirect_without_a_usable_location_is_not_followed() {
        let server = serve(|path| match path {
            "/none" => response("302 Found", &[("Content-Type", "text/plain")], b"no location"),
            _ => redirect("http://[not-a-host/"),
        })
        .await;
        let (_temp, context) = context();
        let output = local().execute(json!({"url": server.url("/none")}), &context).await.unwrap();
        assert_eq!(output.structured["status"], 302);
        let error =
            local().execute(json!({"url": server.url("/bad")}), &context).await.unwrap_err();
        assert!(denied(&error).contains("invalid redirect location"), "{error}");
    }

    #[tokio::test]
    async fn private_destinations_are_refused_without_any_request() {
        let server = serve(|_| ok("text/plain", b"secret")).await;
        let port = server.address.port();
        let (_temp, context) = context();
        for (url, class) in [
            (format!("http://127.0.0.1:{port}/"), "loopback"),
            (format!("http://localhost:{port}/"), "loopback"),
            (format!("http://LOCALHOST.:{port}/"), "loopback"),
            (format!("http://[::1]:{port}/"), "loopback"),
            (format!("http://[::ffff:127.0.0.1]:{port}/"), "loopback"),
            // Alternative spellings of 127.0.0.1 that the URL parser normalises.
            (format!("http://2130706433:{port}/"), "loopback"),
            (format!("http://0x7f.0.0.1:{port}/"), "loopback"),
            (format!("http://127.1:{port}/"), "loopback"),
            (format!("http://0.0.0.0:{port}/"), "unspecified"),
            ("http://10.0.0.1/".to_owned(), "private network"),
            ("http://192.168.1.1/admin".to_owned(), "private network"),
            ("http://172.16.0.1/".to_owned(), "private network"),
            ("http://100.64.0.1/".to_owned(), "carrier-grade NAT"),
            ("http://169.254.169.254/latest/meta-data/".to_owned(), "cloud metadata"),
            ("http://[fd00:ec2::254]/".to_owned(), "cloud metadata"),
            ("http://[fe80::1]/".to_owned(), "link-local"),
            ("http://[fc00::1]/".to_owned(), "private network"),
            ("http://224.0.0.1/".to_owned(), "multicast"),
            ("http://[64:ff9b::7f00:1]/".to_owned(), "loopback"),
        ] {
            let error = WebFetch::new().execute(json!({"url": url}), &context).await.unwrap_err();
            let message = denied(&error);
            assert!(message.contains("web_fetch refuses"), "{url}: {message}");
            assert!(message.contains(class), "{url}: expected {class} in {message}");
        }
        assert_eq!(server.hits(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn every_redirect_hop_is_checked() {
        let server = serve(move |path| match path {
            "/to-name" => redirect("http://localhost:1/secret"),
            "/to-v6" => redirect("http://[::1]:1/secret"),
            "/to-metadata" => redirect("http://169.254.169.254/latest/meta-data/"),
            "/to-private" => redirect("//10.0.0.5/internal"),
            "/to-file" => redirect("file:///etc/passwd"),
            "/to-ftp" => redirect("ftp://example.invalid/file"),
            "/to-credentials" => redirect("http://user:pass@127.0.0.1/"),
            _ => ok("text/plain", b"secret"),
        })
        .await;
        let (_temp, context) = context();
        // Only the literal test server address is exempt; nothing it redirects to is.
        let tool = WebFetch::new().allow_host("127.0.0.1");
        let direct = tool.execute(json!({"url": server.url("/ok")}), &context).await.unwrap();
        assert!(direct.output.ends_with("secret"));

        for (path, expected) in [
            ("/to-name", "loopback"),
            ("/to-v6", "loopback"),
            ("/to-metadata", "cloud metadata"),
            ("/to-private", "private network"),
            ("/to-file", "only supports http and https"),
            ("/to-ftp", "only supports http and https"),
            ("/to-credentials", "credentials"),
        ] {
            let error = tool.execute(json!({"url": server.url(path)}), &context).await.unwrap_err();
            assert!(denied(&error).contains(expected), "{path}: {error}");
        }
        assert!(!server.hits().iter().any(|path| path.contains("secret")));
    }

    #[tokio::test]
    async fn allow_listed_hosts_are_matched_exactly() {
        let server = serve(|_| ok("text/plain", b"dev server")).await;
        let port = server.address.port();
        let (_temp, context) = context();
        let tool = WebFetch::new().allow_host("LocalHost");
        let output = tool
            .execute(json!({"url": format!("http://localhost:{port}/")}), &context)
            .await
            .unwrap();
        assert!(output.output.ends_with("dev server"));
        let error = tool
            .execute(json!({"url": format!("http://127.0.0.1:{port}/")}), &context)
            .await
            .unwrap_err();
        assert!(denied(&error).contains("loopback"));
    }

    #[tokio::test]
    async fn only_http_urls_without_credentials_are_accepted() {
        let (_temp, context) = context();
        for (url, expected) in [
            ("file:///etc/passwd", "only supports http and https"),
            ("ftp://example.invalid/", "only supports http and https"),
            ("gopher://example.invalid/", "only supports http and https"),
            ("javascript:alert(1)", "only supports http and https"),
            ("data:text/plain,hi", "only supports http and https"),
            ("https://user:pw@example.invalid/", "credentials"),
            ("https://token@example.invalid/", "credentials"),
        ] {
            let error = local().execute(json!({"url": url}), &context).await.unwrap_err();
            assert!(denied(&error).contains(expected), "{url}: {error}");
        }
        for (arguments, expected) in [
            (json!({"url": "example.invalid/page"}), "not an absolute URL"),
            (json!({"url": "  "}), "must not be empty"),
            (
                json!({"url": format!("https://example.invalid/{}", "a".repeat(9000))}),
                "longer than",
            ),
            (json!({"url": "https://example.invalid/", "max_bytes": 0}), "at least 1"),
            (json!({"url": "https://example.invalid/", "method": "POST"}), "unknown field"),
            (json!({}), "missing field"),
        ] {
            let error = local().execute(arguments, &context).await.unwrap_err();
            assert!(matches!(error, ToolError::InvalidArguments { .. }), "{error}");
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn unresponsive_servers_time_out() {
        let server = serve(|_| ok("text/plain", b"never")).await;
        let (_temp, context) = context();
        let started = std::time::Instant::now();
        let error = local()
            .timeout(Duration::from_millis(200))
            .execute(json!({"url": server.url("/hang")}), &context)
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(error, ToolError::Io { .. }), "{error}");
        assert!(error.to_string().contains("no complete response within 200 ms"), "{error}");
    }

    #[tokio::test]
    async fn cancellation_aborts_the_request() {
        let server = serve(|_| ok("text/plain", b"never")).await;
        let (_temp, context) = context();
        let cancel = context.cancellation.clone();
        tokio::spawn(async move {
            time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });
        let error =
            local().execute(json!({"url": server.url("/hang")}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled), "{error}");
    }

    #[tokio::test]
    async fn connection_failures_name_the_url() {
        // Bind and release a port so nothing is listening on it.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let (_temp, context) = context();
        let url = format!("http://{address}/");
        let error = local().execute(json!({"url": url}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }), "{error}");
        assert!(error.to_string().contains(&url), "{error}");
    }

    #[test]
    fn content_types_are_classified() {
        for (header, expected) in [
            ("text/html", BodyKind::Html),
            ("TEXT/HTML; Charset=UTF-8", BodyKind::Html),
            ("application/xhtml+xml", BodyKind::Html),
            ("text/plain", BodyKind::Text),
            ("text/markdown", BodyKind::Text),
            ("text/csv", BodyKind::Text),
            ("application/json", BodyKind::Text),
            ("application/ld+json", BodyKind::Text),
            ("application/rss+xml", BodyKind::Text),
            ("image/svg+xml", BodyKind::Text),
            ("application/javascript", BodyKind::Text),
            ("application/x-yaml", BodyKind::Text),
            ("application/octet-stream", BodyKind::Unknown),
            ("", BodyKind::Unknown),
            ("*/*", BodyKind::Unknown),
            ("image/png", BodyKind::Binary),
            ("application/pdf", BodyKind::Binary),
            ("application/zip", BodyKind::Binary),
            ("audio/mpeg", BodyKind::Binary),
            ("video/mp4", BodyKind::Binary),
            ("font/woff2", BodyKind::Binary),
            ("application/wasm", BodyKind::Binary),
            ("garbage", BodyKind::Binary),
        ] {
            assert_eq!(ContentType::parse(header).kind(), expected, "{header:?}");
        }
        let parsed = ContentType::parse("text/plain; boundary=x; charset=\"ISO-8859-1\"");
        assert_eq!(parsed.essence, "text/plain");
        assert_eq!(parsed.charset.as_deref(), Some("iso-8859-1"));
    }

    #[test]
    fn sniffing_tolerates_a_sample_cut_inside_a_character() {
        let mut body = "é".repeat(SNIFF_BYTES).into_bytes();
        body.truncate(SNIFF_BYTES + 1);
        assert_eq!(sniff(&body[..SNIFF_BYTES - 1]), BodyKind::Text);
        assert_eq!(sniff(b"<HTML><body>"), BodyKind::Html);
        assert_eq!(sniff(b"\xff\xfe\xfd"), BodyKind::Binary);
        assert_eq!(sniff(b""), BodyKind::Text);
    }

    #[test]
    fn spec_is_a_strict_object() {
        let spec = WebFetch::new().spec();
        assert_eq!(spec.name, "web_fetch");
        assert_eq!(spec.input_schema["additionalProperties"], false);
        assert_eq!(spec.input_schema["required"], json!(["url"]));
    }
}
