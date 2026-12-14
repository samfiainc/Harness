//! Model identity, capabilities, and request validation.
//!
//! Catalog IDs are stable Harness configuration values. They are deliberately distinct from the
//! provider that serves a model and the wire ID sent to that provider, so aliases can change their
//! backing deployment without changing persisted configuration.

use std::{collections::BTreeSet, fmt};

use harness_core::ContentPart;
use thiserror::Error;

use crate::CompletionRequest;

/// Stable model identifier used by Harness configuration and persisted state.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CatalogModelId(String);

impl CatalogModelId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CatalogModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<&str> for CatalogModelId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

/// Provider API that serves a catalog model.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ProviderId {
    OpenAi,
    Anthropic,
}

impl ProviderId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Model identifier serialized in a provider request.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WireModelId(String);

impl WireModelId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WireModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<&str> for WireModelId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

/// Features that a model can accept or emit through the provider abstraction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelCapabilities {
    pub tools: bool,
    pub vision: bool,
    pub reasoning: bool,
    pub streaming_usage: bool,
}

/// Token limits advertised for a model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModelLimits {
    pub context_tokens: u32,
    pub max_output_tokens: u32,
}

/// A request option whose support can be checked before calling a provider.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ModelOption {
    Tools,
    Vision,
    Reasoning,
    StreamingUsage,
    Temperature,
}

impl fmt::Display for ModelOption {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let option = match self {
            Self::Tools => "tools",
            Self::Vision => "vision",
            Self::Reasoning => "reasoning",
            Self::StreamingUsage => "streaming usage",
            Self::Temperature => "temperature",
        };
        formatter.write_str(option)
    }
}

/// A catalog model and its provider-specific deployment metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelSpec {
    pub id: CatalogModelId,
    pub provider: ProviderId,
    pub wire_model: WireModelId,
    pub capabilities: ModelCapabilities,
    pub limits: ModelLimits,
    /// Options rejected even though they do not have a corresponding capability flag.
    pub unsupported_options: Vec<ModelOption>,
}

impl ModelSpec {
    #[must_use]
    pub fn new(
        id: impl Into<CatalogModelId>,
        provider: ProviderId,
        wire_model: impl Into<WireModelId>,
        capabilities: ModelCapabilities,
        limits: ModelLimits,
    ) -> Self {
        Self {
            id: id.into(),
            provider,
            wire_model: wire_model.into(),
            capabilities,
            limits,
            unsupported_options: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_unsupported_options(
        mut self,
        options: impl IntoIterator<Item = ModelOption>,
    ) -> Self {
        self.unsupported_options = options.into_iter().collect();
        self
    }

    #[must_use]
    pub fn supports(&self, option: ModelOption) -> bool {
        if self.unsupported_options.contains(&option) {
            return false;
        }
        match option {
            ModelOption::Tools => self.capabilities.tools,
            ModelOption::Vision => self.capabilities.vision,
            ModelOption::Reasoning => self.capabilities.reasoning,
            ModelOption::StreamingUsage => self.capabilities.streaming_usage,
            ModelOption::Temperature => true,
        }
    }

    /// Reject the first requested option that this model does not support.
    pub fn validate_options(
        &self,
        options: impl IntoIterator<Item = ModelOption>,
    ) -> Result<(), ModelCatalogError> {
        for option in options {
            if !self.supports(option) {
                return Err(ModelCatalogError::UnsupportedOption {
                    model: self.id.clone(),
                    option,
                });
            }
        }
        Ok(())
    }

    /// Validate model-dependent parts of a completion before any network request is made.
    pub fn validate_request(&self, request: &CompletionRequest) -> Result<(), ModelCatalogError> {
        let mut options = Vec::with_capacity(3);
        if !request.tools.is_empty() {
            options.push(ModelOption::Tools);
        }
        if request
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|part| matches!(part, ContentPart::Image { .. }))
        {
            options.push(ModelOption::Vision);
        }
        if request.temperature.is_some() {
            options.push(ModelOption::Temperature);
        }
        self.validate_options(options)?;
        self.validate_output_tokens(request.max_output_tokens)
    }

    pub fn validate_output_tokens(&self, requested: u32) -> Result<(), ModelCatalogError> {
        if requested > self.limits.max_output_tokens {
            return Err(ModelCatalogError::OutputTokenLimitExceeded {
                model: self.id.clone(),
                requested,
                maximum: self.limits.max_output_tokens,
            });
        }
        Ok(())
    }
}

/// An immutable collection of models keyed only by their catalog identity.
#[derive(Clone, Debug, Default)]
pub struct ModelCatalog {
    models: Vec<ModelSpec>,
}

impl ModelCatalog {
    /// Construct a catalog, rejecting duplicate catalog IDs.
    pub fn new(models: impl IntoIterator<Item = ModelSpec>) -> Result<Self, ModelCatalogError> {
        let models = models.into_iter().collect::<Vec<_>>();
        let mut ids = BTreeSet::new();
        for model in &models {
            if !ids.insert(model.id.clone()) {
                return Err(ModelCatalogError::DuplicateModel(model.id.clone()));
            }
        }
        Ok(Self { models })
    }

    /// Built-in OpenAI and Anthropic models supported by the native adapters.
    #[must_use]
    pub fn built_in() -> Self {
        // The static entries are unique by construction; keep construction fallible for custom
        // catalogs while making the built-in catalog infallible for callers.
        Self::new(built_in_models()).expect("built-in model IDs must be unique")
    }

    #[must_use]
    pub fn get(&self, id: &CatalogModelId) -> Option<&ModelSpec> {
        self.models.iter().find(|model| &model.id == id)
    }

    pub fn resolve(&self, id: &CatalogModelId) -> Result<&ModelSpec, ModelCatalogError> {
        self.get(id).ok_or_else(|| ModelCatalogError::UnknownModel(id.clone()))
    }

    pub fn validate_request(
        &self,
        id: &CatalogModelId,
        request: &CompletionRequest,
    ) -> Result<(), ModelCatalogError> {
        self.resolve(id)?.validate_request(request)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ModelSpec> {
        self.models.iter()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.models.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ModelCatalogError {
    #[error("unknown catalog model `{0}`")]
    UnknownModel(CatalogModelId),
    #[error("duplicate catalog model `{0}`")]
    DuplicateModel(CatalogModelId),
    #[error("model `{model}` does not support {option}")]
    UnsupportedOption { model: CatalogModelId, option: ModelOption },
    #[error(
        "model `{model}` requested {requested} output tokens, exceeding its {maximum}-token limit"
    )]
    OutputTokenLimitExceeded { model: CatalogModelId, requested: u32, maximum: u32 },
}

fn built_in_models() -> Vec<ModelSpec> {
    vec![
        ModelSpec::new(
            "gpt-4o",
            ProviderId::OpenAi,
            "gpt-4o",
            ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 128_000, max_output_tokens: 16_384 },
        ),
        ModelSpec::new(
            "gpt-4o-mini",
            ProviderId::OpenAi,
            "gpt-4o-mini",
            ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 128_000, max_output_tokens: 16_384 },
        ),
        ModelSpec::new(
            "gpt-4.1",
            ProviderId::OpenAi,
            "gpt-4.1",
            ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 1_047_576, max_output_tokens: 32_768 },
        ),
        ModelSpec::new(
            "o3",
            ProviderId::OpenAi,
            "o3",
            ModelCapabilities { tools: true, vision: true, reasoning: true, streaming_usage: true },
            ModelLimits { context_tokens: 200_000, max_output_tokens: 100_000 },
        )
        .with_unsupported_options([ModelOption::Temperature]),
        ModelSpec::new(
            "o4-mini",
            ProviderId::OpenAi,
            "o4-mini",
            ModelCapabilities { tools: true, vision: true, reasoning: true, streaming_usage: true },
            ModelLimits { context_tokens: 200_000, max_output_tokens: 100_000 },
        )
        .with_unsupported_options([ModelOption::Temperature]),
        ModelSpec::new(
            "claude-sonnet-4",
            ProviderId::Anthropic,
            "claude-sonnet-4-20250514",
            ModelCapabilities { tools: true, vision: true, reasoning: true, streaming_usage: true },
            ModelLimits { context_tokens: 200_000, max_output_tokens: 64_000 },
        ),
        ModelSpec::new(
            "claude-opus-4",
            ProviderId::Anthropic,
            "claude-opus-4-20250514",
            ModelCapabilities { tools: true, vision: true, reasoning: true, streaming_usage: true },
            ModelLimits { context_tokens: 200_000, max_output_tokens: 32_000 },
        ),
        ModelSpec::new(
            "claude-3.5-haiku",
            ProviderId::Anthropic,
            "claude-3-5-haiku-latest",
            ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 200_000, max_output_tokens: 8_192 },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use harness_core::{Message, ToolSpec};
    use serde_json::json;

    use super::*;

    fn no_tool_capabilities() -> ModelCapabilities {
        ModelCapabilities { tools: false, vision: false, reasoning: false, streaming_usage: false }
    }

    fn test_spec() -> ModelSpec {
        ModelSpec::new(
            "test-model",
            ProviderId::OpenAi,
            "deployment-v1",
            no_tool_capabilities(),
            ModelLimits { context_tokens: 8_000, max_output_tokens: 1_024 },
        )
    }

    fn tool() -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    #[test]
    fn separates_catalog_provider_and_wire_identity() {
        let catalog = ModelCatalog::built_in();
        let model = catalog.resolve(&CatalogModelId::from("claude-sonnet-4")).unwrap();

        assert_eq!(model.id.as_str(), "claude-sonnet-4");
        assert_eq!(model.provider, ProviderId::Anthropic);
        assert_eq!(model.wire_model.as_str(), "claude-sonnet-4-20250514");
        assert!(model.capabilities.reasoning);
        assert_eq!(model.limits.max_output_tokens, 64_000);
    }

    #[test]
    fn built_in_models_declare_capabilities_and_limits() {
        let catalog = ModelCatalog::built_in();
        let gpt = catalog.resolve(&CatalogModelId::from("gpt-4o")).unwrap();
        assert_eq!(
            gpt.capabilities,
            ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: false,
                streaming_usage: true
            }
        );
        assert_eq!(gpt.limits, ModelLimits { context_tokens: 128_000, max_output_tokens: 16_384 });
        assert!(catalog.iter().all(|model| model.limits.context_tokens > 0));
        assert!(catalog.iter().all(|model| model.limits.max_output_tokens > 0));
    }

    #[test]
    fn rejects_unknown_and_duplicate_catalog_ids() {
        let catalog = ModelCatalog::built_in();
        let unknown = CatalogModelId::from("claude-sonnet-4-20250514");
        assert_eq!(
            catalog.resolve(&unknown).unwrap_err(),
            ModelCatalogError::UnknownModel(unknown)
        );

        let duplicate = ModelCatalog::new([test_spec(), test_spec()]).unwrap_err();
        assert_eq!(
            duplicate,
            ModelCatalogError::DuplicateModel(CatalogModelId::from("test-model"))
        );
    }

    #[test]
    fn rejects_every_unsupported_capability_and_explicit_option() {
        let model = test_spec().with_unsupported_options([ModelOption::Temperature]);
        for option in [
            ModelOption::Tools,
            ModelOption::Vision,
            ModelOption::Reasoning,
            ModelOption::StreamingUsage,
            ModelOption::Temperature,
        ] {
            assert_eq!(
                model.validate_options([option]).unwrap_err(),
                ModelCatalogError::UnsupportedOption {
                    model: CatalogModelId::from("test-model"),
                    option,
                }
            );
        }

        let catalog = ModelCatalog::built_in();
        let o3 = catalog.resolve(&CatalogModelId::from("o3")).unwrap();
        assert_eq!(
            o3.validate_options([ModelOption::Temperature]).unwrap_err(),
            ModelCatalogError::UnsupportedOption {
                model: CatalogModelId::from("o3"),
                option: ModelOption::Temperature,
            }
        );
    }

    #[test]
    fn explicit_option_rejection_overrides_a_capability_flag() {
        let mut model = test_spec();
        model.capabilities.tools = true;
        let model = model.with_unsupported_options([ModelOption::Tools]);

        assert!(!model.supports(ModelOption::Tools));
        assert_eq!(
            model.validate_options([ModelOption::Tools]).unwrap_err(),
            ModelCatalogError::UnsupportedOption {
                model: CatalogModelId::from("test-model"),
                option: ModelOption::Tools,
            }
        );
    }

    #[test]
    fn validates_tools_vision_temperature_and_output_limit() {
        let model = test_spec().with_unsupported_options([ModelOption::Temperature]);
        let mut image = Message::user("describe this");
        image
            .content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });

        let request = CompletionRequest::new("deployment-v1", vec![image]);
        assert_eq!(
            model.validate_request(&request).unwrap_err(),
            ModelCatalogError::UnsupportedOption {
                model: CatalogModelId::from("test-model"),
                option: ModelOption::Vision,
            }
        );

        let mut request = CompletionRequest::new("deployment-v1", vec![Message::user("hello")]);
        request.tools.push(tool());
        assert!(matches!(
            model.validate_request(&request),
            Err(ModelCatalogError::UnsupportedOption { option: ModelOption::Tools, .. })
        ));

        request.tools.clear();
        request.temperature = Some(0.2);
        assert!(matches!(
            model.validate_request(&request),
            Err(ModelCatalogError::UnsupportedOption { option: ModelOption::Temperature, .. })
        ));

        request.temperature = None;
        request.max_output_tokens = 1_024;
        model.validate_request(&request).unwrap();
        request.max_output_tokens = 1_025;
        assert_eq!(
            model.validate_request(&request).unwrap_err(),
            ModelCatalogError::OutputTokenLimitExceeded {
                model: CatalogModelId::from("test-model"),
                requested: 1_025,
                maximum: 1_024,
            }
        );
    }
}
