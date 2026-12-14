//! Validation of image content before it is sent to a provider.
//!
//! Providers reject a whole request for one bad image, usually with an error
//! that does not say which message was at fault. Checking first turns that
//! into an error naming the message, the problem and the limit.

use harness_core::{ContentPart, Message};

use crate::{CompletionRequest, ModelOption, ModelSpec, ProviderError, ProviderErrorKind};

/// What one provider accepts as inline image input.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImageRules {
    /// Provider name for error messages.
    pub provider: &'static str,
    /// Accepted media types; empty when the provider documents none and the
    /// media type is not sent.
    pub media_types: &'static [&'static str],
    /// Largest single image, in bytes of base64 text.
    pub max_encoded_bytes: usize,
    /// Most images in one request.
    pub max_images: usize,
    /// Largest sum of all images, in bytes of base64 text.
    pub max_total_encoded_bytes: usize,
}

const MIB: usize = 1024 * 1024;

/// Anthropic Messages API on the first-party endpoint: JPEG, PNG, GIF and
/// WebP; 10 MB of base64 per image; 600 images; 128 MB per request.
/// <https://platform.claude.com/docs/en/build-with-claude/vision>
pub(crate) const ANTHROPIC: ImageRules = ImageRules {
    provider: "Anthropic",
    media_types: &["image/jpeg", "image/png", "image/gif", "image/webp"],
    max_encoded_bytes: 10 * MIB,
    max_images: 600,
    max_total_encoded_bytes: 128 * MIB,
};

/// OpenAI: PNG, JPEG, WebP and non-animated GIF; 512 MB per request. An image
/// travels as a data URL, which the API reference caps at 20,971,520
/// characters; the bound leaves room for the `data:<type>;base64,` prefix.
/// <https://developers.openai.com/api/docs/guides/images-vision#image-input-requirements>
pub(crate) const OPENAI: ImageRules = ImageRules {
    provider: "OpenAI",
    media_types: &["image/png", "image/jpeg", "image/webp", "image/gif"],
    max_encoded_bytes: 20_971_520 - 64,
    max_images: usize::MAX,
    max_total_encoded_bytes: 512 * MIB,
};

/// Gemini inline data: PNG, JPEG, WebP, HEIC and HEIF; 3,600 images; the whole
/// request, prompt included, must stay under 20 MB.
/// <https://aistudio.google.com/docs/image-understanding?generate-content=true>
pub(crate) const GEMINI: ImageRules = ImageRules {
    provider: "Gemini",
    media_types: &["image/png", "image/jpeg", "image/webp", "image/heic", "image/heif"],
    max_encoded_bytes: 20 * MIB,
    max_images: 3_600,
    max_total_encoded_bytes: 20 * MIB,
};

/// Media types Gemini accepts for images inside a function response.
/// <https://aistudio.google.com/docs/function-calling?generate-content=true#multimodal>
pub(crate) const GEMINI_FUNCTION_RESPONSE_TYPES: &[&str] =
    &["image/png", "image/jpeg", "image/webp"];

/// Ollama takes bare base64 strings and documents no formats or limits, so
/// only the encoding is checked. The bound matches the adapter's own limit on
/// one line of the response stream.
/// <https://docs.ollama.com/capabilities/vision>
pub(crate) const OLLAMA: ImageRules = ImageRules {
    provider: "Ollama",
    media_types: &[],
    max_encoded_bytes: 64 * MIB,
    max_images: usize::MAX,
    max_total_encoded_bytes: 256 * MIB,
};

/// The media type to send for an image.
///
/// The declared type is trimmed, lower-cased and `image/jpg` is spelled
/// `image/jpeg`. When the first bytes identify a format the providers accept,
/// that format wins: a screenshot tool that labels a JPEG as PNG would
/// otherwise fail the whole request.
pub(crate) fn media_type(declared: &str, data: &str) -> String {
    let declared = declared.trim().to_ascii_lowercase();
    let declared = if declared == "image/jpg" { "image/jpeg".to_owned() } else { declared };
    match sniff(data) {
        Some(actual) if actual != declared => {
            tracing::debug!(declared, actual, "image bytes do not match the declared media type");
            actual.to_owned()
        }
        _ => declared,
    }
}

/// Identifies PNG, JPEG, GIF and WebP from the first bytes of the image.
fn sniff(data: &str) -> Option<&'static str> {
    let head = decode_prefix(data.as_bytes().get(..16)?)?;
    if head.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF8") {
        Some("image/gif")
    } else if head.starts_with(b"RIFF") && head[8..12] == *b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Decodes sixteen unpadded base64 characters into twelve bytes.
fn decode_prefix(encoded: &[u8]) -> Option<[u8; 12]> {
    let mut bytes = [0_u8; 12];
    let (groups, _) = encoded.as_chunks::<4>();
    let (outputs, _) = bytes.as_chunks_mut::<3>();
    for (group, out) in groups.iter().zip(outputs) {
        let mut value = 0_u32;
        for &character in group {
            value = (value << 6) | u32::from(sextet(character)?);
        }
        let [_, high, middle, low] = value.to_be_bytes();
        *out = [high, middle, low];
    }
    Some(bytes)
}

fn sextet(character: u8) -> Option<u8> {
    match character {
        b'A'..=b'Z' => Some(character - b'A'),
        b'a'..=b'z' => Some(character - b'a' + 26),
        b'0'..=b'9' => Some(character - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Why `data` is not standard, padded base64 without line breaks.
fn base64_problem(data: &str) -> Option<&'static str> {
    if data.is_empty() {
        return Some("is empty");
    }
    if data.starts_with("data:") {
        return Some("is a data URL; pass only the base64 text after the comma");
    }
    let bytes = data.as_bytes();
    if bytes.iter().any(u8::is_ascii_whitespace) {
        return Some("contains whitespace or line breaks");
    }
    if !bytes.len().is_multiple_of(4) {
        return Some("is not padded to a multiple of four characters");
    }
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if padding > 2 {
        return Some("has too much padding");
    }
    if bytes[..bytes.len() - padding].iter().any(|&byte| sextet(byte).is_none()) {
        return Some("contains characters outside the standard base64 alphabet");
    }
    None
}

fn invalid(message: String) -> ProviderError {
    ProviderError::new(ProviderErrorKind::InvalidRequest, message)
}

fn megabytes(bytes: usize) -> String {
    // Display only; the precision loss of the conversion is irrelevant here.
    format!("{:.1} MB", bytes as f64 / MIB as f64)
}

fn images(message: &Message) -> impl Iterator<Item = (&str, &str)> {
    message.content.iter().filter_map(|part| match part {
        ContentPart::Image { media_type, data } => Some((media_type.as_str(), data.as_str())),
        ContentPart::Text { .. } => None,
    })
}

/// Checks every image of a request against `rules` and the model's vision
/// support, before any network traffic.
///
/// `spec` is the model's catalog entry, when the catalog knows the model; an
/// unknown model is assumed to accept images.
pub(crate) fn validate(
    request: &CompletionRequest,
    rules: &ImageRules,
    spec: Option<&ModelSpec>,
) -> Result<(), ProviderError> {
    let mut count = 0_usize;
    let mut total = 0_usize;
    for (index, message) in request.messages.iter().enumerate() {
        for (declared, data) in images(message) {
            count += 1;
            let place = format!("image {count} (message {index}, {:?})", message.role);
            if let Some(problem) = base64_problem(data) {
                return Err(invalid(format!("{place}: the base64 data {problem}")));
            }
            let media_type = media_type(declared, data);
            if !rules.media_types.is_empty() && !rules.media_types.contains(&media_type.as_str()) {
                return Err(invalid(format!(
                    "{place}: {} does not accept `{media_type}` images; supported types are {}",
                    rules.provider,
                    rules.media_types.join(", ")
                )));
            }
            if data.len() > rules.max_encoded_bytes {
                return Err(invalid(format!(
                    "{place}: the image is {} of base64, over the {} limit of {} per image; \
                     downscale or recompress it",
                    megabytes(data.len()),
                    rules.provider,
                    megabytes(rules.max_encoded_bytes)
                )));
            }
            total = total.saturating_add(data.len());
        }
    }
    if count == 0 {
        return Ok(());
    }
    if let Some(spec) = spec
        && !spec.supports(ModelOption::Vision)
    {
        return Err(invalid(format!(
            "model `{}` does not accept image input, and the request contains {count} image(s); \
             use a vision-capable model or remove the images",
            spec.id
        )));
    }
    if count > rules.max_images {
        return Err(invalid(format!(
            "the request contains {count} images; {} accepts at most {}",
            rules.provider, rules.max_images
        )));
    }
    if total > rules.max_total_encoded_bytes {
        return Err(invalid(format!(
            "the request's {count} images total {} of base64, over the {} request limit of {}",
            megabytes(total),
            rules.provider,
            megabytes(rules.max_total_encoded_bytes)
        )));
    }
    Ok(())
}

/// Whether the message has at least one image part.
pub(crate) fn has_images(message: &Message) -> bool {
    images(message).next().is_some()
}

#[cfg(test)]
pub(crate) mod test_images {
    /// A 1x1 PNG.
    pub(crate) const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    /// The first bytes of a JPEG file, padded to valid base64.
    pub(crate) const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAEB";
    /// The first bytes of a GIF file.
    pub(crate) const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQAB";
    /// The first bytes of a WebP file.
    pub(crate) const WEBP: &str = "UklGRhoAAABXRUJQVlA4TA0AAAAvAAAAEAcQ";
}

#[cfg(test)]
mod tests {
    use harness_core::Role;

    use super::{test_images::*, *};
    use crate::{ModelCapabilities, ModelLimits, ProviderId};

    fn image(media_type: &str, data: &str) -> ContentPart {
        ContentPart::Image { media_type: media_type.into(), data: data.into() }
    }

    fn request(parts: Vec<ContentPart>) -> CompletionRequest {
        let mut message = Message::user("look");
        message.content.extend(parts);
        CompletionRequest::new("model", vec![Message::system("s"), message])
    }

    fn error(parts: Vec<ContentPart>, rules: &ImageRules) -> String {
        let error = validate(&request(parts), rules, None).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        error.message
    }

    #[test]
    fn requests_without_images_and_with_valid_images_pass() {
        assert!(validate(&request(vec![]), &ANTHROPIC, None).is_ok());
        for rules in [&ANTHROPIC, &OPENAI, &GEMINI, &OLLAMA] {
            let parts = vec![image("image/png", PNG), image("image/jpeg", JPEG)];
            assert!(validate(&request(parts), rules, None).is_ok(), "{}", rules.provider);
        }
    }

    #[test]
    fn media_types_are_normalised_and_corrected_from_the_bytes() {
        assert_eq!(media_type(" IMAGE/JPG ", "AAAA"), "image/jpeg");
        assert_eq!(media_type("image/png", PNG), "image/png");
        // Mislabelled images are sent as what they are.
        assert_eq!(media_type("image/png", JPEG), "image/jpeg");
        assert_eq!(media_type("image/jpeg", GIF), "image/gif");
        assert_eq!(media_type("application/octet-stream", WEBP), "image/webp");
        // Unrecognised bytes keep the declared type.
        assert_eq!(media_type("image/heic", "AAAAAAAAAAAAAAAAAAAA"), "image/heic");
        assert_eq!(media_type("image/png", "AAAA"), "image/png");
        assert_eq!(media_type("image/png", "!!!!!!!!!!!!!!!!!!!!"), "image/png");
    }

    #[test]
    fn unsupported_media_types_name_the_image_and_the_alternatives() {
        let message = error(vec![image("image/png", PNG), image("image/tiff", "AAAA")], &ANTHROPIC);
        assert_eq!(
            message,
            "image 2 (message 1, User): Anthropic does not accept `image/tiff` images; \
             supported types are image/jpeg, image/png, image/gif, image/webp"
        );
        // HEIC is a Gemini format only.
        let heic = vec![image("image/heic", "AAAA")];
        assert!(validate(&request(heic.clone()), &GEMINI, None).is_ok());
        assert!(error(heic, &OPENAI).contains("does not accept `image/heic`"));
        // A GIF labelled as PNG is judged as a GIF.
        assert!(error(vec![image("image/png", GIF)], &GEMINI).contains("`image/gif`"));
        // Ollama sends no media type, so none is enforced.
        assert!(validate(&request(vec![image("image/tiff", "AAAA")]), &OLLAMA, None).is_ok());
    }

    #[test]
    fn malformed_base64_is_rejected_with_the_reason() {
        for (data, reason) in [
            ("", "is empty"),
            ("data:image/png;base64,AAAA", "is a data URL"),
            ("AAAA\nAAAA", "whitespace or line breaks"),
            ("AAA", "multiple of four"),
            ("A===", "too much padding"),
            ("AA*A", "outside the standard base64 alphabet"),
            ("AA-_", "outside the standard base64 alphabet"),
            ("A=AA", "outside the standard base64 alphabet"),
        ] {
            let message = error(vec![image("image/png", data)], &OLLAMA);
            assert!(message.contains(reason), "{data:?}: {message}");
            assert!(message.starts_with("image 1 (message 1, User)"), "{message}");
        }
        for valid in ["AAAA", "AA==", "AAA=", "ab+/"] {
            assert!(validate(&request(vec![image("image/png", valid)]), &OLLAMA, None).is_ok());
        }
    }

    #[test]
    fn size_and_count_limits_are_enforced() {
        let small = ImageRules {
            provider: "Test",
            media_types: &[],
            max_encoded_bytes: 8,
            max_images: 2,
            max_total_encoded_bytes: 12,
        };
        let message = error(vec![image("image/png", "AAAAAAAAAAAA")], &small);
        assert!(message.contains("over the Test limit of 0.0 MB per image"), "{message}");

        let three = vec![image("image/png", "AAAA"); 3];
        assert_eq!(error(three, &small), "the request contains 3 images; Test accepts at most 2");

        let heavy = vec![image("image/png", "AAAAAAAA"); 2];
        assert!(error(heavy, &small).contains("over the Test request limit"));

        assert!(validate(&request(vec![image("image/png", "AAAAAAAA")]), &small, None).is_ok());
    }

    #[test]
    fn documented_per_image_limits_apply() {
        let just_over = "A".repeat(10 * MIB + 4);
        let message = error(vec![image("image/png", &just_over)], &ANTHROPIC);
        assert!(message.contains("10.0 MB"), "{message}");
        assert!(validate(&request(vec![image("image/png", &just_over)]), &OPENAI, None).is_ok());
    }

    #[test]
    fn a_model_without_vision_is_refused_before_the_request_is_sent() {
        let spec = |vision: bool| {
            ModelSpec::new(
                "text-only",
                ProviderId::OpenAi,
                "text-only",
                ModelCapabilities { tools: true, vision, reasoning: false, streaming_usage: true },
                ModelLimits { context_tokens: 8_192, max_output_tokens: 1_024 },
            )
        };
        let with_image = request(vec![image("image/png", PNG)]);
        let error = validate(&with_image, &OPENAI, Some(&spec(false))).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert_eq!(
            error.message,
            "model `text-only` does not accept image input, and the request contains 1 image(s); \
             use a vision-capable model or remove the images"
        );
        assert!(validate(&with_image, &OPENAI, Some(&spec(true))).is_ok());
        // No images: a text-only model is fine.
        assert!(validate(&request(vec![]), &OPENAI, Some(&spec(false))).is_ok());
    }

    #[test]
    fn images_in_tool_results_are_checked_and_counted() {
        let mut tool = Message::tool("call_1".into(), "screenshot", "captured");
        tool.content.push(image("image/bmp", "AAAA"));
        let request = CompletionRequest::new("model", vec![Message::user("go"), tool.clone()]);
        let error = validate(&request, &ANTHROPIC, None).unwrap_err();
        assert!(error.message.starts_with("image 1 (message 1, Tool)"), "{error}");
        assert!(has_images(&tool));
        assert!(!has_images(&Message::user("text")));
        assert_eq!(tool.role, Role::Tool);
    }
}
