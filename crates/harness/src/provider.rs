//! Resolving `--provider` / `--model` into a concrete model provider.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use harness_core::{ModelPricing, ToolCall, Usage};
use harness_provider::{
    ModelProvider, ProviderDescription, ProviderRegistry, ScriptedProvider, StopReason, StreamEvent,
};
use serde::Deserialize;

/// Names a JSON file of scripted turns for the offline `mock` provider.
pub const MOCK_SCRIPT_VARIABLE: &str = "HARNESS_MOCK_SCRIPT";

/// The offline provider, which the registry does not know about.
pub const MOCK: &str = "mock";

/// A resolved model: the provider to call and what is known about the model.
#[derive(Clone)]
pub struct ModelSelection {
    /// Registry name of the provider, e.g. `anthropic`.
    pub provider_name: String,
    /// The identifier sent to the provider.
    pub model: String,
    pub provider: Arc<dyn ModelProvider>,
    /// Size of the model's context window in tokens, when the catalog knows it.
    pub context_window: Option<u32>,
    /// List price, when the catalog knows it.
    pub pricing: Option<ModelPricing>,
}

impl ModelSelection {
    /// The `provider/model` form shown to users.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider_name, self.model)
    }
}

fn is_mock(name: &str) -> bool {
    matches!(name.trim().to_ascii_lowercase().as_str(), "mock" | "scripted" | "offline")
}

/// Work out the `provider/model` spec to resolve.
///
/// `model` may already be a full spec; an explicit `provider` must then agree.
/// With neither, the first provider whose API key is configured is used with
/// its flagship model.
pub fn spec_for(
    provider: Option<&str>,
    model: Option<&str>,
    registry: &ProviderRegistry,
) -> Result<String> {
    let model = model.map(str::trim).filter(|model| !model.is_empty());
    let provider = provider.map(str::trim).filter(|provider| !provider.is_empty());
    let descriptions = registry.describe();
    let find = |name: &str| {
        let name = name.to_ascii_lowercase();
        descriptions.iter().find(|entry| entry.name == name || entry.aliases.contains(&name))
    };

    if provider.is_some_and(is_mock) || (provider.is_none() && model.is_some_and(is_mock)) {
        return Ok(MOCK.to_owned());
    }
    match (provider, model) {
        (Some(provider), Some(model)) => {
            let entry = find(provider).ok_or_else(|| unknown_provider(provider, &descriptions))?;
            match model.split_once('/') {
                Some((prefix, rest)) => match find(prefix) {
                    Some(named) if named.name == entry.name => Ok(format!("{}/{rest}", entry.name)),
                    Some(named) => bail!(
                        "--provider {} conflicts with the provider in --model ({})",
                        entry.name,
                        named.name
                    ),
                    // The model's own name contains a slash.
                    None => Ok(format!("{}/{model}", entry.name)),
                },
                None => Ok(format!("{}/{model}", entry.name)),
            }
        }
        // The registry understands both full specs and bare catalog names.
        (None, Some(model)) => Ok(model.to_owned()),
        (Some(provider), None) => {
            let entry = find(provider).ok_or_else(|| unknown_provider(provider, &descriptions))?;
            default_spec(entry, registry)
        }
        (None, None) => {
            let entry = descriptions
                .iter()
                .find(|entry| {
                    entry.key_required && entry.configured && entry.catalog_provider.is_some()
                })
                .or_else(|| {
                    descriptions.iter().find(|entry| entry.key_required && entry.configured)
                })
                .ok_or_else(|| {
                    anyhow!(
                        "no model provider is configured. Set ANTHROPIC_API_KEY, OPENAI_API_KEY, \
                         or GEMINI_API_KEY, or choose one explicitly, e.g. \
                         `--model ollama/qwen2.5-coder`, or `--provider mock` for an offline dry \
                         run. `harness doctor` lists every provider"
                    )
                })?;
            default_spec(entry, registry)
        }
    }
}

fn unknown_provider(name: &str, descriptions: &[ProviderDescription]) -> anyhow::Error {
    let mut known: Vec<&str> = descriptions.iter().map(|entry| entry.name.as_str()).collect();
    known.push(MOCK);
    anyhow!("unknown provider `{name}` (expected one of: {})", known.join(", "))
}

/// A provider's flagship model: the first one the catalog lists for it.
fn default_spec(entry: &ProviderDescription, registry: &ProviderRegistry) -> Result<String> {
    let flagship = entry
        .catalog_provider
        .and_then(|provider| registry.catalog().for_provider(provider).next())
        .ok_or_else(|| {
            anyhow!(
                "provider `{0}` needs a model: pass `--model {0}/<model-id>` or set HARNESS_MODEL",
                entry.name
            )
        })?;
    // Current OpenAI flagship models only call tools through the Responses
    // API, so that is the adapter to use when the user did not pick one.
    let provider = if entry.name == "openai" { "openai-responses" } else { entry.name.as_str() };
    Ok(format!("{provider}/{}", flagship.id.as_str()))
}

/// Resolve `--provider` / `--model` into a provider ready to call.
pub fn select(
    provider: Option<&str>,
    model: Option<&str>,
    registry: &ProviderRegistry,
) -> Result<ModelSelection> {
    let spec = spec_for(provider, model, registry)?;
    if spec == MOCK {
        return Ok(ModelSelection {
            provider_name: MOCK.to_owned(),
            model: MOCK.to_owned(),
            provider: Arc::new(mock()?),
            context_window: None,
            pricing: None,
        });
    }
    let resolved = registry.resolve(&spec).map_err(|error| anyhow!(error))?;
    let catalog = resolved.catalog_model.as_ref();
    Ok(ModelSelection {
        provider_name: resolved.provider_name.clone(),
        model: resolved.model.as_str().to_owned(),
        context_window: catalog.map(|model| model.limits.context_tokens),
        pricing: catalog.and_then(|model| model.pricing),
        provider: resolved.provider,
    })
}

fn mock() -> Result<ScriptedProvider> {
    match std::env::var_os(MOCK_SCRIPT_VARIABLE) {
        Some(path) => {
            let path = std::path::PathBuf::from(path);
            let script = std::fs::read_to_string(&path)
                .with_context(|| format!("read mock script {}", path.display()))?;
            scripted(&script).with_context(|| format!("parse mock script {}", path.display()))
        }
        None => Ok(ScriptedProvider::text(
            "Harness is operational. This is the deterministic offline provider; configure a \
             real provider (for example ANTHROPIC_API_KEY) for live coding runs.",
        )),
    }
}

/// One scripted model turn: optional text, then optional tool calls.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedTurn {
    #[serde(default)]
    text: String,
    #[serde(default)]
    tool_calls: Vec<ScriptedCall>,
    #[serde(default)]
    usage: Usage,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptedCall {
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

/// Build the offline provider from a JSON array of turns:
/// `[{"text": "...", "tool_calls": [{"name": "read_file", "arguments": {...}}]}]`.
///
/// This makes whole agent runs reproducible without a network, for demos,
/// bug reports, and end-to-end tests.
pub fn scripted(script: &str) -> Result<ScriptedProvider> {
    let turns: Vec<ScriptedTurn> = serde_json::from_str(script)?;
    if turns.is_empty() {
        bail!("the script has no turns");
    }
    Ok(ScriptedProvider::new(turns.into_iter().map(|turn| {
        let mut events = Vec::with_capacity(turn.tool_calls.len() + 3);
        if !turn.text.is_empty() {
            events.push(StreamEvent::TextDelta(turn.text));
        }
        let stop =
            if turn.tool_calls.is_empty() { StopReason::EndTurn } else { StopReason::ToolUse };
        events.extend(turn.tool_calls.into_iter().map(|call| {
            let arguments = if call.arguments.is_null() {
                serde_json::Value::Object(serde_json::Map::new())
            } else {
                call.arguments
            };
            StreamEvent::ToolCall(ToolCall::new(call.name, arguments))
        }));
        events.push(StreamEvent::Usage(turn.usage));
        events.push(StreamEvent::Done(stop));
        events
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(pairs: &'static [(&'static str, &'static str)]) -> ProviderRegistry {
        ProviderRegistry::new(move |name| {
            pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned())
        })
    }

    fn fake_key() -> &'static str {
        // Not a credential: any non-empty value marks a provider as configured.
        "configured"
    }

    #[test]
    fn full_specs_and_bare_catalog_names_pass_through_to_the_registry() {
        let registry = registry(&[]);
        assert_eq!(spec_for(None, Some("openai/gpt-x"), &registry).unwrap(), "openai/gpt-x");
        assert_eq!(
            spec_for(None, Some(" claude-sonnet-5-5 "), &registry).unwrap(),
            "claude-sonnet-5-5"
        );
    }

    #[test]
    fn an_explicit_provider_prefixes_the_model_even_when_it_contains_slashes() {
        let registry = registry(&[]);
        assert_eq!(
            spec_for(Some("ollama"), Some("hf.co/org/model:q4"), &registry).unwrap(),
            "ollama/hf.co/org/model:q4"
        );
        assert_eq!(
            spec_for(Some("openai"), Some("openai/gpt-x"), &registry).unwrap(),
            "openai/gpt-x"
        );
        let conflict = spec_for(Some("openai"), Some("anthropic/claude"), &registry);
        assert!(conflict.unwrap_err().to_string().contains("conflicts"));
        let unknown = spec_for(Some("nope"), None, &registry).unwrap_err().to_string();
        assert!(unknown.contains("expected one of"), "{unknown}");
        assert!(unknown.contains("mock"), "{unknown}");
    }

    #[test]
    fn a_provider_alone_uses_its_flagship_model() {
        let registry = registry(&[]);
        assert_eq!(
            spec_for(Some("anthropic"), None, &registry).unwrap(),
            "anthropic/claude-fable-5-2"
        );
        let needs_model = spec_for(Some("ollama"), None, &registry).unwrap_err().to_string();
        assert!(needs_model.contains("needs a model"), "{needs_model}");
    }

    #[test]
    fn the_first_configured_provider_is_detected() {
        static ANTHROPIC: &[(&str, &str)] = &[("ANTHROPIC_API_KEY", "configured")];
        static OPENAI: &[(&str, &str)] = &[("OPENAI_API_KEY", "configured")];
        assert_eq!(fake_key(), ANTHROPIC[0].1);
        let spec = spec_for(None, None, &registry(ANTHROPIC)).unwrap();
        assert_eq!(spec, "anthropic/claude-fable-5-2");
        let openai = spec_for(None, None, &registry(OPENAI)).unwrap();
        assert!(openai.starts_with("openai-responses/"), "{openai}");
        assert!(select(None, None, &registry(OPENAI)).is_ok(), "the default must resolve");
        // An explicit choice of adapter is respected.
        assert_eq!(
            spec_for(None, Some("openai/gpt-x"), &registry(OPENAI)).unwrap(),
            "openai/gpt-x"
        );

        let error = spec_for(None, None, &registry(&[])).unwrap_err().to_string();
        assert!(error.contains("ANTHROPIC_API_KEY"), "{error}");
        assert!(error.contains("--provider mock"), "{error}");
    }

    #[test]
    fn selections_carry_catalog_facts_and_missing_keys_are_actionable() {
        static ANTHROPIC: &[(&str, &str)] = &[("ANTHROPIC_API_KEY", "configured")];
        let selection = select(None, Some("claude-sonnet-5-5"), &registry(ANTHROPIC)).unwrap();
        assert_eq!(selection.label(), "anthropic/claude-sonnet-5-5");
        assert!(selection.context_window.is_some_and(|window| window >= 200_000));
        assert!(selection.pricing.is_some());

        let Err(error) = select(Some("anthropic"), None, &registry(&[])) else {
            panic!("an unconfigured provider must not resolve")
        };
        assert!(error.to_string().contains("ANTHROPIC_API_KEY"), "{error}");
    }

    #[test]
    fn the_mock_provider_needs_no_credentials() {
        let registry = registry(&[]);
        for (provider, model) in
            [(Some("mock"), None), (Some("Offline"), None), (None, Some("mock"))]
        {
            let selection = select(provider, model, &registry).unwrap();
            assert_eq!(selection.label(), "mock/mock");
            assert_eq!(selection.context_window, None);
        }
    }

    #[tokio::test]
    async fn scripts_become_text_and_tool_turns() {
        use futures::StreamExt as _;
        use harness_provider::CompletionRequest;
        use tokio_util::sync::CancellationToken;

        let provider = scripted(
            r#"[
                {"text": "Reading.", "tool_calls": [{"name": "read_file", "arguments": {"path": "a"}}, {"name": "git_status"}]},
                {"text": "Done.", "usage": {"input_tokens": 7, "output_tokens": 2}}
            ]"#,
        )
        .unwrap();
        let mut turns = Vec::new();
        for _ in 0..2 {
            let request = CompletionRequest::new("mock", Vec::new());
            let stream = provider.complete(request, CancellationToken::new()).await.unwrap();
            turns.push(stream.map(Result::unwrap).collect::<Vec<_>>().await);
        }
        assert!(matches!(&turns[0][0], StreamEvent::TextDelta(text) if text == "Reading."));
        let calls: Vec<_> = turns[0]
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ToolCall(call) => Some((call.name.as_str(), call.arguments.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(calls[0], ("read_file", serde_json::json!({"path": "a"})));
        assert_eq!(calls[1], ("git_status", serde_json::json!({})));
        assert_eq!(turns[0].last(), Some(&StreamEvent::Done(StopReason::ToolUse)));
        assert!(turns[1].contains(&StreamEvent::Usage(Usage {
            input_tokens: 7,
            output_tokens: 2,
            ..Usage::default()
        })));
        assert_eq!(turns[1].last(), Some(&StreamEvent::Done(StopReason::EndTurn)));
    }

    #[test]
    fn malformed_scripts_are_rejected() {
        assert!(scripted("[]").is_err());
        assert!(scripted("{").is_err());
        assert!(scripted(r#"[{"txt": "typo"}]"#).is_err());
    }
}
