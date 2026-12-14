//! Resolving `--provider` / `--model` into a concrete model provider.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use harness_core::{ToolCall, Usage};
use harness_provider::{
    AnthropicProvider, GeminiProvider, ModelProvider, OllamaProvider, OpenAiProvider,
    OpenAiResponsesProvider, ScriptedProvider, StopReason, StreamEvent,
};
use serde::Deserialize;

/// Names a JSON file of scripted turns for the offline `mock` provider.
pub const MOCK_SCRIPT_VARIABLE: &str = "HARNESS_MOCK_SCRIPT";

/// Providers the CLI can construct, with the environment variable that
/// configures each and the model used when none is named.
pub const PROVIDERS: &[ProviderInfo] = &[
    ProviderInfo {
        name: "anthropic",
        key_variable: Some("ANTHROPIC_API_KEY"),
        default_model: Some("claude-fable-5-2"),
    },
    ProviderInfo { name: "openai", key_variable: Some("OPENAI_API_KEY"), default_model: None },
    ProviderInfo {
        name: "openai-responses",
        key_variable: Some("OPENAI_API_KEY"),
        default_model: None,
    },
    ProviderInfo { name: "gemini", key_variable: Some("GEMINI_API_KEY"), default_model: None },
    ProviderInfo { name: "ollama", key_variable: None, default_model: None },
    ProviderInfo { name: "mock", key_variable: None, default_model: Some("mock") },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderInfo {
    pub name: &'static str,
    pub key_variable: Option<&'static str>,
    pub default_model: Option<&'static str>,
}

/// A provider name and the model identifier to send to it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelSelection {
    pub provider: &'static str,
    pub model: String,
}

impl ModelSelection {
    /// The `provider/model` form shown to users and stored in sessions.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

fn info(name: &str) -> Result<&'static ProviderInfo> {
    let normalized = name.trim().to_ascii_lowercase().replace('_', "-");
    let normalized = match normalized.as_str() {
        "claude" => "anthropic",
        "google" => "gemini",
        "scripted" | "offline" => "mock",
        other => other,
    };
    PROVIDERS.iter().find(|provider| provider.name == normalized).ok_or_else(|| {
        let known: Vec<_> = PROVIDERS.iter().map(|provider| provider.name).collect();
        anyhow!("unknown provider `{name}` (expected one of: {})", known.join(", "))
    })
}

/// Decide which provider and model to use.
///
/// `model` may be `provider/model`; an explicit `provider` must then agree.
/// With neither, the first provider whose API key is set in `env` is used.
pub fn select(
    provider: Option<&str>,
    model: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ModelSelection> {
    let (model_provider, model) = match model.map(str::trim).filter(|model| !model.is_empty()) {
        Some(model) => match model.split_once('/') {
            // Only treat the prefix as a provider when it names one, so model
            // identifiers that contain slashes still work with --provider.
            Some((prefix, rest)) if info(prefix).is_ok() && !rest.is_empty() => {
                (Some(info(prefix)?), Some(rest.to_owned()))
            }
            _ => (None, Some(model.to_owned())),
        },
        None => (None, None),
    };
    let explicit = provider.map(info).transpose()?;
    let chosen = match (explicit, model_provider) {
        (Some(explicit), Some(from_model)) if explicit.name != from_model.name => bail!(
            "--provider {} conflicts with the provider in --model ({})",
            explicit.name,
            from_model.name
        ),
        (Some(provider), _) | (None, Some(provider)) => provider,
        (None, None) => PROVIDERS
            .iter()
            .find(|provider| {
                provider.key_variable.is_some_and(|variable| {
                    env(variable).is_some_and(|value| !value.trim().is_empty())
                })
            })
            .ok_or_else(|| {
                anyhow!(
                    "no model provider is configured. Set ANTHROPIC_API_KEY, OPENAI_API_KEY, or \
                     GEMINI_API_KEY, or choose one explicitly, e.g. `--model ollama/qwen2.5-coder` \
                     or `--provider mock` for an offline dry run"
                )
            })?,
    };
    let model = match model.or_else(|| chosen.default_model.map(str::to_owned)) {
        Some(model) => model,
        None => bail!(
            "provider `{0}` needs a model: pass `--model {0}/<model-id>` or set HARNESS_MODEL",
            chosen.name
        ),
    };
    Ok(ModelSelection { provider: chosen.name, model })
}

/// Construct the provider for `selection` from the process environment.
pub fn build(selection: &ModelSelection) -> Result<Arc<dyn ModelProvider>> {
    let provider: Arc<dyn ModelProvider> = match selection.provider {
        "anthropic" => Arc::new(AnthropicProvider::from_env().map_err(|error| anyhow!(error))?),
        "openai" => Arc::new(OpenAiProvider::from_env().map_err(|error| anyhow!(error))?),
        "openai-responses" => {
            Arc::new(OpenAiResponsesProvider::from_env().map_err(|error| anyhow!(error))?)
        }
        "gemini" => Arc::new(GeminiProvider::from_env().map_err(|error| anyhow!(error))?),
        "ollama" => Arc::new(OllamaProvider::from_env().map_err(|error| anyhow!(error))?),
        "mock" => Arc::new(match std::env::var_os(MOCK_SCRIPT_VARIABLE) {
            Some(path) => {
                let path = std::path::PathBuf::from(path);
                let script = std::fs::read_to_string(&path)
                    .with_context(|| format!("read mock script {}", path.display()))?;
                scripted(&script)
                    .with_context(|| format!("parse mock script {}", path.display()))?
            }
            None => ScriptedProvider::text(
                "Harness is operational. This is the deterministic offline provider; configure \
                 a real provider (for example ANTHROPIC_API_KEY) for live coding runs.",
            ),
        }),
        other => bail!("provider `{other}` cannot be constructed"),
    };
    Ok(provider)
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

    fn env_with(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned())
    }

    #[test]
    fn provider_prefix_in_model_selects_the_provider() {
        let selection = select(None, Some("openai/gpt-x"), &env_with(&[])).unwrap();
        assert_eq!(selection, ModelSelection { provider: "openai", model: "gpt-x".into() });
        assert_eq!(selection.label(), "openai/gpt-x");
    }

    #[test]
    fn model_ids_containing_slashes_survive_with_an_explicit_provider() {
        let selection = select(Some("ollama"), Some("hf.co/org/model:q4"), &env_with(&[])).unwrap();
        assert_eq!(selection.provider, "ollama");
        assert_eq!(selection.model, "hf.co/org/model:q4");
    }

    #[test]
    fn first_configured_key_wins_and_blank_keys_are_ignored() {
        let env = env_with(&[("ANTHROPIC_API_KEY", "  "), ("GEMINI_API_KEY", "set")]);
        let error = select(None, None, &env).unwrap_err().to_string();
        assert!(error.contains("provider `gemini` needs a model"), "{error}");

        let env = env_with(&[("ANTHROPIC_API_KEY", "set"), ("OPENAI_API_KEY", "set")]);
        let selection = select(None, None, &env).unwrap();
        assert_eq!(selection.provider, "anthropic");
        assert_eq!(selection.model, "claude-fable-5-2");
    }

    #[test]
    fn nothing_configured_is_an_actionable_error() {
        let error = select(None, None, &env_with(&[])).unwrap_err().to_string();
        assert!(error.contains("ANTHROPIC_API_KEY"));
        assert!(error.contains("--provider mock"));
    }

    #[test]
    fn conflicting_and_unknown_providers_are_rejected() {
        let conflict = select(Some("openai"), Some("anthropic/claude"), &env_with(&[]));
        assert!(conflict.unwrap_err().to_string().contains("conflicts"));
        let unknown = select(Some("nope"), None, &env_with(&[]));
        assert!(unknown.unwrap_err().to_string().contains("expected one of"));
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

    #[test]
    fn aliases_resolve_and_mock_needs_no_credentials() {
        assert_eq!(select(Some("Claude"), None, &env_with(&[])).unwrap().provider, "anthropic");
        let mock = select(Some("mock"), None, &env_with(&[])).unwrap();
        assert_eq!(mock.model, "mock");
        assert!(build(&mock).is_ok());
    }
}
