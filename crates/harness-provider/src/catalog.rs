//! Model identity, capabilities, and request validation.
//!
//! Catalog IDs are stable Harness configuration values. They are deliberately distinct from the
//! provider that serves a model and the wire ID sent to that provider, so aliases can change their
//! backing deployment without changing persisted configuration.

use std::{collections::BTreeSet, fmt};

use harness_core::{ContentPart, ModelPricing};
use thiserror::Error;

use crate::{CompletionRequest, ReasoningEffort};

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
    Gemini,
}

impl ProviderId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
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

/// The highest named reasoning level a model accepts.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum TopEffort {
    High,
    XHigh,
    Max,
}

impl TopEffort {
    /// The wire name of `effort` on a model whose scale ends at this level.
    ///
    /// `low`, `medium` and `high` are spelled the same by Anthropic, OpenAI
    /// and Gemini. [`ReasoningEffort::Max`] becomes the top of the model's
    /// own scale, so it never names a level the model rejects.
    #[must_use]
    pub const fn wire_name(self, effort: ReasoningEffort) -> &'static str {
        match (effort, self) {
            (ReasoningEffort::Low, _) => "low",
            (ReasoningEffort::Medium, _) => "medium",
            (ReasoningEffort::High, _) | (ReasoningEffort::Max, Self::High) => "high",
            (ReasoningEffort::Max, Self::XHigh) => "xhigh",
            (ReasoningEffort::Max, Self::Max) => "max",
        }
    }
}

/// How a model's reasoning is steered through its provider's API.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningControl {
    /// The model does not reason, or offers no control over it.
    None,
    /// A named level: Anthropic `output_config.effort` with adaptive
    /// thinking, OpenAI `reasoning.effort`, Gemini `thinkingLevel`.
    Effort {
        top: TopEffort,
        /// Whether the model reasons when the request does not ask for it.
        on_by_default: bool,
    },
    /// A thinking-token budget: Anthropic `thinking.budget_tokens`, Gemini
    /// `thinkingBudget`.
    Budget,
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
    /// List price for the model's base tier, when known.
    ///
    /// Providers that charge more above a prompt-size threshold or for
    /// longer-lived cache entries are priced at their base rate here.
    pub pricing: Option<ModelPricing>,
    /// Other names the provider accepts for this model, such as dated snapshots.
    pub aliases: Vec<WireModelId>,
    /// How reasoning is requested from this model.
    pub reasoning_control: ReasoningControl,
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
            pricing: None,
            aliases: Vec::new(),
            // A reasoning model whose scale is unknown is assumed to accept
            // the three levels every provider has.
            reasoning_control: if capabilities.reasoning {
                ReasoningControl::Effort { top: TopEffort::High, on_by_default: true }
            } else {
                ReasoningControl::None
            },
        }
    }

    /// States how reasoning is requested from this model.
    ///
    /// The `reasoning` capability flag follows: it is set unless `control` is
    /// [`ReasoningControl::None`].
    #[must_use]
    pub fn with_reasoning_control(mut self, control: ReasoningControl) -> Self {
        self.capabilities.reasoning = control != ReasoningControl::None;
        self.reasoning_control = control;
        self
    }

    #[must_use]
    pub fn with_pricing(mut self, pricing: ModelPricing) -> Self {
        self.pricing = Some(pricing);
        self
    }

    #[must_use]
    pub fn with_aliases<A: Into<WireModelId>>(
        mut self,
        aliases: impl IntoIterator<Item = A>,
    ) -> Self {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }

    /// Whether `name` is this model's catalog ID, wire ID, or an alias.
    #[must_use]
    pub fn is_named(&self, name: &str) -> bool {
        self.id.as_str() == name
            || self.wire_model.as_str() == name
            || self.aliases.iter().any(|alias| alias.as_str() == name)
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

    /// Built-in Anthropic, OpenAI and Gemini models supported by the native adapters.
    ///
    /// The entries are a snapshot of each provider's published limits and list
    /// prices. Extend or replace them with [`Self::with_models`] or [`Self::new`].
    #[must_use]
    pub fn built_in() -> Self {
        // Uniqueness of the static entries is asserted by a unit test, so the
        // built-in catalog can be infallible for callers.
        Self { models: built_in_models() }
    }

    /// Returns a catalog with `models` added, replacing entries with the same ID.
    #[must_use]
    pub fn with_models(mut self, models: impl IntoIterator<Item = ModelSpec>) -> Self {
        for model in models {
            match self.models.iter_mut().find(|existing| existing.id == model.id) {
                Some(existing) => *existing = model,
                None => self.models.push(model),
            }
        }
        self
    }

    #[must_use]
    pub fn get(&self, id: &CatalogModelId) -> Option<&ModelSpec> {
        self.models.iter().find(|model| &model.id == id)
    }

    pub fn resolve(&self, id: &CatalogModelId) -> Result<&ModelSpec, ModelCatalogError> {
        self.get(id).ok_or_else(|| ModelCatalogError::UnknownModel(id.clone()))
    }

    /// Finds a model by the name a user or a provider would use for it.
    ///
    /// `name` may be a catalog ID, a wire ID or an alias, optionally prefixed
    /// with `<provider>/`. A catalog ID wins over other matches. A name that
    /// matches models from more than one provider is ambiguous rather than
    /// resolved to an arbitrary one.
    pub fn find(&self, name: &str) -> Result<&ModelSpec, ModelCatalogError> {
        let name = name.trim();
        let (provider, bare) = match name.split_once('/') {
            Some((prefix, rest))
                if self.models.iter().any(|model| model.provider.as_str() == prefix) =>
            {
                (Some(prefix), rest)
            }
            _ => (None, name),
        };
        let in_scope = |model: &&ModelSpec| {
            provider.is_none_or(|provider| model.provider.as_str() == provider)
        };
        if let Some(model) =
            self.models.iter().filter(in_scope).find(|model| model.id.as_str() == bare)
        {
            return Ok(model);
        }
        let matches = self
            .models
            .iter()
            .filter(in_scope)
            .filter(|model| model.is_named(bare))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [] => Err(ModelCatalogError::UnknownModel(CatalogModelId::new(name))),
            [model] => Ok(model),
            _ => Err(ModelCatalogError::AmbiguousModel {
                model: name.to_owned(),
                candidates: matches
                    .iter()
                    .map(|model| format!("{}/{}", model.provider, model.id))
                    .collect(),
            }),
        }
    }

    /// The model's context window in tokens, for context-aware compaction.
    ///
    /// Accepts the same names as [`Self::find`]; unknown or ambiguous names
    /// return `None`.
    #[must_use]
    pub fn context_window(&self, model: &str) -> Option<u32> {
        self.find(model).ok().map(|model| model.limits.context_tokens)
    }

    /// The most output tokens the model can produce in one response.
    #[must_use]
    pub fn max_output_tokens(&self, model: &str) -> Option<u32> {
        self.find(model).ok().map(|model| model.limits.max_output_tokens)
    }

    /// The model's list price, for [`harness_core::RunCost::record`].
    #[must_use]
    pub fn pricing(&self, model: &str) -> Option<ModelPricing> {
        self.find(model).ok().and_then(|model| model.pricing)
    }

    /// Finds one provider's model by catalog ID, wire ID or alias.
    ///
    /// Adapters use it to decide how to phrase a request for the model they
    /// were asked for. Unlike [`Self::find`] the name is never split on `/`,
    /// because wire IDs may contain one.
    #[must_use]
    pub fn find_for_provider(&self, provider: ProviderId, name: &str) -> Option<&ModelSpec> {
        let name = name.trim();
        self.for_provider(provider).find(|model| model.is_named(name))
    }

    /// The models served by one provider.
    pub fn for_provider(&self, provider: ProviderId) -> impl Iterator<Item = &ModelSpec> {
        self.models.iter().filter(move |model| model.provider == provider)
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
    #[error("model name `{model}` is ambiguous; use one of: {}", candidates.join(", "))]
    AmbiguousModel { model: String, candidates: Vec<String> },
    #[error("model `{model}` does not support {option}")]
    UnsupportedOption { model: CatalogModelId, option: ModelOption },
    #[error(
        "model `{model}` requested {requested} output tokens, exceeding its {maximum}-token limit"
    )]
    OutputTokenLimitExceeded { model: CatalogModelId, requested: u32, maximum: u32 },
}

/// Micro-minor units in one thousandth of a US dollar (a tenth of a cent).
const MICROS_PER_MILLIDOLLAR: u128 = 100_000;

/// Builds a price from thousandths of a dollar per million tokens, in the
/// order input, output, cache read, cache write.
const fn usd_millis(
    input: u128,
    output: u128,
    cache_read: u128,
    cache_write: u128,
) -> ModelPricing {
    ModelPricing::new(
        input * MICROS_PER_MILLIDOLLAR,
        output * MICROS_PER_MILLIDOLLAR,
        cache_read * MICROS_PER_MILLIDOLLAR,
        cache_write * MICROS_PER_MILLIDOLLAR,
    )
}

const FULL: ModelCapabilities =
    ModelCapabilities { tools: true, vision: true, reasoning: true, streaming_usage: true };
const NO_REASONING: ModelCapabilities =
    ModelCapabilities { tools: true, vision: true, reasoning: false, streaming_usage: true };

fn limits(context_tokens: u32, max_output_tokens: u32) -> ModelLimits {
    ModelLimits { context_tokens, max_output_tokens }
}

/// A model whose catalog ID is also its wire ID.
fn model(
    provider: ProviderId,
    id: &str,
    capabilities: ModelCapabilities,
    limits: ModelLimits,
    pricing: ModelPricing,
) -> ModelSpec {
    ModelSpec::new(id, provider, id, capabilities, limits).with_pricing(pricing)
}

/// A reasoning model steered by a named level.
fn effort(spec: ModelSpec, top: TopEffort, on_by_default: bool) -> ModelSpec {
    spec.with_reasoning_control(ReasoningControl::Effort { top, on_by_default })
}

/// A model that rejects a caller-chosen sampling temperature.
fn fixed_sampling(spec: ModelSpec) -> ModelSpec {
    spec.with_unsupported_options([ModelOption::Temperature])
}

// Limits and list prices as published by each provider. Prices are for the
// base tier: cache writes at the shortest lifetime (five minutes on Anthropic,
// thirty on OpenAI), and the lowest prompt-size tier where a provider charges
// more for long prompts. Each provider's function names the pages its entries
// were last checked against and the date.
fn built_in_models() -> Vec<ModelSpec> {
    let mut models = anthropic_models();
    models.extend(openai_models());
    models.extend(gemini_models());
    models
}

// Verified 2026-12-14 against:
//   https://platform.claude.com/docs/en/about-claude/models/overview
//   https://platform.claude.com/docs/en/about-claude/pricing
//   https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting
//     (thinking mode and default per model)
//   https://platform.claude.com/docs/en/build-with-claude/thinking#sampling-parameters
//     (which models reject a non-default temperature)
// Not listed: the Mythos models (verified organizations only) and Claude Opus
// 4.5 (deprecated, retires 2027-01-22).
fn anthropic_models() -> Vec<ModelSpec> {
    use ProviderId::Anthropic;
    let large = limits(1_000_000, 128_000);
    // Every model from Claude Opus 4.6 on takes adaptive thinking steered by
    // `output_config.effort`, whose scale ends at `max`. The models from 4.7
    // on also reject a non-default sampling temperature.
    let adaptive = |id: &str, pricing: ModelPricing, on_by_default: bool| {
        effort(model(Anthropic, id, FULL, large, pricing), TopEffort::Max, on_by_default)
    };
    let current = |id: &str, pricing: ModelPricing, on_by_default: bool| {
        fixed_sampling(adaptive(id, pricing, on_by_default))
    };
    vec![
        current("claude-fable-5-2", usd_millis(8_000, 40_000, 200, 10_000), true),
        current("claude-fable-5-1", usd_millis(10_000, 50_000, 250, 12_500), true),
        current("claude-fable-5", usd_millis(10_000, 50_000, 1_000, 12_500), true),
        current("claude-opus-5-5", usd_millis(4_000, 20_000, 200, 5_000), true),
        current("claude-opus-5", usd_millis(5_000, 25_000, 500, 6_250), true),
        // Thinking is off on Opus 4.8, 4.7 and the 4.6 models unless requested.
        current("claude-opus-4-8", usd_millis(5_000, 25_000, 500, 6_250), false),
        current("claude-opus-4-7", usd_millis(5_000, 25_000, 500, 6_250), false),
        adaptive("claude-opus-4-6", usd_millis(5_000, 25_000, 500, 6_250), false),
        current("claude-sonnet-5-5", usd_millis(2_000, 10_000, 100, 2_500), true),
        current("claude-sonnet-5", usd_millis(2_000, 10_000, 200, 2_500), true),
        adaptive("claude-sonnet-4-6", usd_millis(3_000, 15_000, 300, 3_750), false),
        // Priced for prompts up to 100K tokens; longer prompts cost more.
        current("claude-haiku-5-5", usd_millis(100, 500, 10, 125), true),
        // The last model steered by `thinking.budget_tokens`.
        model(
            Anthropic,
            "claude-haiku-4-5",
            FULL,
            limits(200_000, 64_000),
            usd_millis(1_000, 5_000, 100, 1_250),
        )
        .with_reasoning_control(ReasoningControl::Budget)
        .with_aliases(["claude-haiku-4-5-20251001"]),
    ]
}

// Verified 2026-12-14 against the per-model pages under
//   https://developers.openai.com/api/docs/models/<model>
// (context window, max output, prices, supported `reasoning.effort` values)
// and https://developers.openai.com/api/docs/guides/reasoning.
// From GPT-5.6 on, cache writes are billed at 1.25x the input rate and are
// reported in `usage.input_tokens_details.cache_write_tokens`; earlier models
// publish no cache-write price, so theirs equals the input price.
// The pages do not say which models reject `temperature`; the reasoning
// models are marked as rejecting it, as OpenAI's reasoning models have since
// o1. That marking is carried over, not re-verified.
// Chat Completions limits: GPT-6 Astra and GPT-6.1 Sol do no function calling
// there, and GPT-6 Sol and GPT-6 Luna only with `reasoning_effort: "none"`.
// Use the `openai-responses` provider for tool use on GPT-6 models.
fn openai_models() -> Vec<ModelSpec> {
    use ProviderId::OpenAi;
    let large = limits(1_050_000, 128_000);
    let medium = limits(400_000, 128_000);
    let reasoning = |id: &str,
                     limits: ModelLimits,
                     pricing: ModelPricing,
                     top: TopEffort,
                     on_by_default: bool| {
        fixed_sampling(effort(model(OpenAi, id, FULL, limits, pricing), top, on_by_default))
    };
    let plain = |id: &str, limits: ModelLimits, pricing: ModelPricing| {
        model(OpenAi, id, NO_REASONING, limits, pricing)
    };
    vec![
        reasoning(
            "gpt-6.3-astra",
            large,
            usd_millis(8_000, 40_000, 400, 10_000),
            TopEffort::Max,
            true,
        ),
        reasoning(
            "gpt-6.2-sol",
            large,
            usd_millis(2_000, 10_000, 100, 2_500),
            TopEffort::Max,
            true,
        ),
        reasoning(
            "gpt-6.1-terra",
            large,
            usd_millis(1_000, 5_000, 50, 1_250),
            TopEffort::Max,
            true,
        ),
        reasoning("gpt-6-luna", large, usd_millis(100, 500, 10, 125), TopEffort::Max, true),
        reasoning(
            "gpt-5.6-sol",
            large,
            usd_millis(5_000, 30_000, 500, 6_250),
            TopEffort::Max,
            true,
        ),
        // Priced for prompts under 272K tokens; longer prompts cost more.
        reasoning("gpt-5.5", large, usd_millis(5_000, 30_000, 500, 5_000), TopEffort::XHigh, true),
        // GPT-5.4 and earlier default to no reasoning.
        reasoning("gpt-5.4", large, usd_millis(2_500, 15_000, 250, 2_500), TopEffort::XHigh, false),
        reasoning("gpt-5.4-mini", medium, usd_millis(750, 4_500, 75, 750), TopEffort::XHigh, false),
        reasoning(
            "gpt-5.2",
            medium,
            usd_millis(1_750, 14_000, 175, 1_750),
            TopEffort::XHigh,
            false,
        ),
        reasoning("gpt-5.1", medium, usd_millis(1_250, 10_000, 125, 1_250), TopEffort::High, false),
        plain("gpt-4.1", limits(1_047_576, 32_768), usd_millis(2_000, 8_000, 500, 2_000)),
        plain("gpt-4.1-mini", limits(1_047_576, 32_768), usd_millis(400, 1_600, 100, 400)),
        plain("gpt-4o", limits(128_000, 16_384), usd_millis(2_500, 10_000, 1_250, 2_500)),
        plain("gpt-4o-mini", limits(128_000, 16_384), usd_millis(150, 600, 75, 150)),
    ]
}

// Verified 2026-12-14 against:
//   https://aistudio.google.com/docs/models/<model> (token limits)
//   https://aistudio.google.com/docs/pricing (prices)
//   https://aistudio.google.com/docs/thinking?generate-content=true
//     (supported `thinkingLevel` values per model)
// The cache-write price equals the input price: Gemini bills implicit cache
// misses as ordinary input.
fn gemini_models() -> Vec<ModelSpec> {
    use ProviderId::Gemini;
    // Gemini 4 shares one 1,048,576-token window between input and output and
    // returns at most 65,536 tokens per request without long decode.
    let gemini_4 = limits(1_048_576, 65_536);
    let gemini_3 = limits(1_048_576, 65_536);
    // Gemini 3 and 4 think by default and are steered by `thinkingLevel`.
    let thinking = |id: &str, limits: ModelLimits, pricing: ModelPricing, top: TopEffort| {
        effort(model(Gemini, id, FULL, limits, pricing), top, true)
    };
    vec![
        thinking(
            "gemini-4-carbon",
            gemini_4,
            usd_millis(4_000, 20_000, 200, 4_000),
            TopEffort::High,
        ),
        thinking(
            "gemini-4-neon",
            gemini_4,
            usd_millis(3_000, 15_000, 150, 3_000),
            TopEffort::XHigh,
        ),
        thinking(
            "gemini-4-hydrogen",
            gemini_4,
            usd_millis(1_500, 7_500, 75, 1_500),
            TopEffort::XHigh,
        ),
        // The published price doubles on 2027-01-01.
        thinking("gemini-3.8-flash", gemini_3, usd_millis(750, 3_750, 75, 750), TopEffort::High),
        // Priced for prompts up to 200K tokens; longer prompts cost more.
        thinking(
            "gemini-3.1-pro-preview",
            gemini_3,
            usd_millis(2_000, 12_000, 200, 2_000),
            TopEffort::High,
        ),
        thinking(
            "gemini-3-flash-preview",
            gemini_3,
            usd_millis(500, 3_000, 50, 500),
            TopEffort::High,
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
        let catalog = ModelCatalog::new([ModelSpec::new(
            "fast",
            ProviderId::Anthropic,
            "claude-haiku-4-5",
            no_tool_capabilities(),
            ModelLimits { context_tokens: 200_000, max_output_tokens: 64_000 },
        )])
        .unwrap();
        let model = catalog.resolve(&CatalogModelId::from("fast")).unwrap();

        assert_eq!(model.id.as_str(), "fast");
        assert_eq!(model.provider, ProviderId::Anthropic);
        assert_eq!(model.wire_model.as_str(), "claude-haiku-4-5");
        assert_eq!(model.pricing, None);
    }

    #[test]
    fn built_in_models_are_unique_consistent_and_priced() {
        let catalog = ModelCatalog::built_in();
        // `built_in` skips the fallible constructor, so check its invariant here.
        assert_eq!(ModelCatalog::new(built_in_models()).unwrap().len(), catalog.len());
        for provider in [ProviderId::Anthropic, ProviderId::OpenAi, ProviderId::Gemini] {
            assert!(catalog.for_provider(provider).count() >= 3, "{provider}");
        }
        for model in catalog.iter() {
            assert!(model.limits.context_tokens >= 128_000, "{}", model.id);
            assert!(model.limits.max_output_tokens > 0, "{}", model.id);
            assert!(model.limits.max_output_tokens < model.limits.context_tokens, "{}", model.id);
            assert!(model.capabilities.tools && model.capabilities.vision, "{}", model.id);
            let pricing = model.pricing.unwrap_or_else(|| panic!("{} has no price", model.id));
            assert!(pricing.input_micros_per_million > 0, "{}", model.id);
            assert!(
                pricing.output_micros_per_million > pricing.input_micros_per_million,
                "{}",
                model.id
            );
            // Reading from the cache is always cheaper than fresh input.
            assert!(
                pricing.cache_read_micros_per_million < pricing.input_micros_per_million,
                "{}",
                model.id
            );
            assert!(
                pricing.cache_write_micros_per_million >= pricing.input_micros_per_million,
                "{}",
                model.id
            );
        }
    }

    #[test]
    fn built_in_entries_match_published_limits_and_prices() {
        let catalog = ModelCatalog::built_in();

        let sonnet = catalog.find("claude-sonnet-5-5").unwrap();
        assert_eq!(sonnet.provider, ProviderId::Anthropic);
        assert_eq!(
            sonnet.limits,
            ModelLimits { context_tokens: 1_000_000, max_output_tokens: 128_000 }
        );
        assert!(sonnet.capabilities.reasoning);
        assert!(!sonnet.supports(ModelOption::Temperature));
        // $2 in, $10 out, $0.10 cache read, $2.50 cache write per million tokens,
        // where one dollar is 100 minor units of a million micros each.
        assert_eq!(
            sonnet.pricing,
            Some(ModelPricing::new(200_000_000, 1_000_000_000, 10_000_000, 250_000_000))
        );

        let haiku = catalog.find("claude-haiku-4-5").unwrap();
        assert_eq!(
            haiku.limits,
            ModelLimits { context_tokens: 200_000, max_output_tokens: 64_000 }
        );
        assert!(haiku.supports(ModelOption::Temperature));

        let gpt = catalog.find("gpt-6.2-sol").unwrap();
        assert_eq!(gpt.provider, ProviderId::OpenAi);
        assert_eq!(
            gpt.limits,
            ModelLimits { context_tokens: 1_050_000, max_output_tokens: 128_000 }
        );
        assert_eq!(gpt.pricing.unwrap().cache_read_micros_per_million, 10_000_000);
        // Cache writes cost 1.25x input from GPT-5.6 on.
        assert_eq!(gpt.pricing.unwrap().cache_write_micros_per_million, 250_000_000);
        assert_eq!(catalog.pricing("gpt-6-luna"), Some(usd_millis(100, 500, 10, 125)));
        assert_eq!(catalog.pricing("gpt-5.5"), Some(usd_millis(5_000, 30_000, 500, 5_000)));

        let gemini = catalog.find("gemini-4-hydrogen").unwrap();
        assert_eq!(
            gemini.limits,
            ModelLimits { context_tokens: 1_048_576, max_output_tokens: 65_536 }
        );

        let legacy = catalog.find("gpt-4.1").unwrap();
        assert_eq!(
            legacy.limits,
            ModelLimits { context_tokens: 1_047_576, max_output_tokens: 32_768 }
        );
        assert!(!legacy.capabilities.reasoning);
        assert!(legacy.supports(ModelOption::Temperature));

        let gemini = catalog.find("gemini-3.8-flash").unwrap();
        assert_eq!(gemini.provider, ProviderId::Gemini);
        assert_eq!(
            gemini.limits,
            ModelLimits { context_tokens: 1_048_576, max_output_tokens: 65_536 }
        );
        assert_eq!(gemini.pricing.unwrap().input_micros_per_million, 75_000_000);
    }

    #[test]
    fn reasoning_control_names_the_api_and_the_top_of_each_scale() {
        let catalog = ModelCatalog::built_in();
        let control = |name: &str| catalog.find(name).unwrap().reasoning_control;
        let effort = |top, on_by_default| ReasoningControl::Effort { top, on_by_default };

        assert_eq!(control("claude-opus-5-5"), effort(TopEffort::Max, true));
        assert_eq!(control("claude-opus-4-8"), effort(TopEffort::Max, false));
        assert_eq!(control("claude-haiku-4-5"), ReasoningControl::Budget);
        assert_eq!(control("gpt-6.3-astra"), effort(TopEffort::Max, true));
        assert_eq!(control("gpt-5.5"), effort(TopEffort::XHigh, true));
        assert_eq!(control("gpt-5.1"), effort(TopEffort::High, false));
        assert_eq!(control("gpt-4.1"), ReasoningControl::None);
        assert_eq!(control("gemini-4-carbon"), effort(TopEffort::High, true));
        assert_eq!(control("gemini-4-neon"), effort(TopEffort::XHigh, true));

        // The capability flag and the control never disagree.
        for model in catalog.iter() {
            assert_eq!(
                model.capabilities.reasoning,
                model.reasoning_control != ReasoningControl::None,
                "{}",
                model.id
            );
            assert_eq!(model.supports(ModelOption::Reasoning), model.capabilities.reasoning);
        }
    }

    #[test]
    fn max_effort_is_clamped_to_the_top_of_the_scale() {
        use ReasoningEffort::{High, Low, Max, Medium};
        for top in [TopEffort::High, TopEffort::XHigh, TopEffort::Max] {
            assert_eq!(top.wire_name(Low), "low");
            assert_eq!(top.wire_name(Medium), "medium");
            assert_eq!(top.wire_name(High), "high");
        }
        assert_eq!(TopEffort::High.wire_name(Max), "high");
        assert_eq!(TopEffort::XHigh.wire_name(Max), "xhigh");
        assert_eq!(TopEffort::Max.wire_name(Max), "max");
    }

    #[test]
    fn reasoning_control_keeps_the_capability_flag_in_step() {
        let spec = test_spec();
        assert_eq!(spec.reasoning_control, ReasoningControl::None);
        let budget = spec.clone().with_reasoning_control(ReasoningControl::Budget);
        assert!(budget.capabilities.reasoning);
        assert!(budget.supports(ModelOption::Reasoning));
        let off = budget.with_reasoning_control(ReasoningControl::None);
        assert!(!off.capabilities.reasoning);

        let assumed = ModelSpec::new("r", ProviderId::OpenAi, "r", FULL, limits(1, 1));
        assert_eq!(
            assumed.reasoning_control,
            ReasoningControl::Effort { top: TopEffort::High, on_by_default: true }
        );
    }

    #[test]
    fn find_for_provider_matches_ids_and_aliases_without_splitting_on_slashes() {
        let catalog = ModelCatalog::built_in().with_models([ModelSpec::new(
            "router",
            ProviderId::OpenAi,
            "vendor/model-x",
            NO_REASONING,
            limits(8, 4),
        )]);
        let find = |provider, name| {
            catalog.find_for_provider(provider, name).map(|model: &ModelSpec| model.id.to_string())
        };
        assert_eq!(
            find(ProviderId::Anthropic, " claude-haiku-4-5-20251001 ").unwrap(),
            "claude-haiku-4-5"
        );
        assert_eq!(find(ProviderId::OpenAi, "vendor/model-x").unwrap(), "router");
        assert_eq!(find(ProviderId::OpenAi, "claude-opus-5-5"), None);
        assert_eq!(find(ProviderId::Gemini, "gemini-9"), None);
    }

    #[test]
    fn pricing_hook_costs_a_usage_record() {
        let catalog = ModelCatalog::built_in();
        let usage = harness_core::Usage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cache_read_tokens: 2_000_000,
            cache_write_tokens: 400_000,
        };
        let cost = catalog.pricing("anthropic/claude-opus-5-5").unwrap().cost(usage);
        // $4 input + $2 output + $0.40 cache reads + $2 cache writes = $8.40.
        assert_eq!(cost.total_micros(), 840_000_000);
        assert_eq!(catalog.pricing("no-such-model"), None);
    }

    #[test]
    fn context_window_resolves_ids_aliases_and_provider_prefixes() {
        let catalog = ModelCatalog::built_in();
        assert_eq!(catalog.context_window("claude-opus-5-5"), Some(1_000_000));
        assert_eq!(catalog.context_window(" anthropic/claude-haiku-4-5 "), Some(200_000));
        assert_eq!(catalog.context_window("claude-haiku-4-5-20251001"), Some(200_000));
        assert_eq!(catalog.context_window("openai/gpt-4o"), Some(128_000));
        assert_eq!(catalog.context_window("gemini/gemini-4-neon"), Some(1_048_576));
        assert_eq!(catalog.max_output_tokens("gpt-4o"), Some(16_384));
        // The wrong provider prefix does not match another provider's model.
        assert_eq!(catalog.context_window("openai/claude-opus-5-5"), None);
        assert_eq!(catalog.context_window("qwen2.5-coder"), None);
        assert_eq!(catalog.context_window(""), None);
    }

    #[test]
    fn find_prefers_catalog_ids_and_reports_ambiguity() {
        let spec = |id: &str, provider, wire: &str| {
            ModelSpec::new(
                id,
                provider,
                wire,
                no_tool_capabilities(),
                ModelLimits { context_tokens: 8_000, max_output_tokens: 1_024 },
            )
        };
        let catalog = ModelCatalog::new([
            spec("fast", ProviderId::OpenAi, "shared-wire"),
            spec("smart", ProviderId::Anthropic, "shared-wire"),
            spec("shared-id", ProviderId::Gemini, "gemini-wire"),
            spec("other", ProviderId::OpenAi, "shared-id"),
        ])
        .unwrap();

        assert_eq!(catalog.find("fast").unwrap().provider, ProviderId::OpenAi);
        // A catalog ID beats another model's wire ID of the same name.
        assert_eq!(catalog.find("shared-id").unwrap().provider, ProviderId::Gemini);
        assert_eq!(catalog.find("gemini-wire").unwrap().id.as_str(), "shared-id");
        assert_eq!(
            catalog.find("shared-wire").unwrap_err(),
            ModelCatalogError::AmbiguousModel {
                model: "shared-wire".into(),
                candidates: vec!["openai/fast".into(), "anthropic/smart".into()],
            }
        );
        // A provider prefix removes the ambiguity.
        assert_eq!(catalog.find("anthropic/shared-wire").unwrap().id.as_str(), "smart");
        assert_eq!(
            catalog.find("missing").unwrap_err(),
            ModelCatalogError::UnknownModel(CatalogModelId::from("missing"))
        );
        // An unknown prefix is part of the name, as in `org/model` identifiers.
        assert!(matches!(
            catalog.find("meta-llama/llama"),
            Err(ModelCatalogError::UnknownModel(_))
        ));
    }

    #[test]
    fn with_models_adds_and_replaces_entries() {
        let custom = ModelSpec::new(
            "gpt-4o",
            ProviderId::OpenAi,
            "my-gpt-4o-deployment",
            no_tool_capabilities(),
            ModelLimits { context_tokens: 64_000, max_output_tokens: 4_096 },
        );
        let before = ModelCatalog::built_in().len();
        let catalog = ModelCatalog::built_in().with_models([custom, test_spec()]);
        assert_eq!(catalog.len(), before + 1);
        assert_eq!(catalog.context_window("gpt-4o"), Some(64_000));
        assert_eq!(catalog.context_window("my-gpt-4o-deployment"), Some(64_000));
        assert_eq!(catalog.context_window("test-model"), Some(8_000));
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
        let reasoning = catalog.resolve(&CatalogModelId::from("gpt-5.4")).unwrap();
        assert_eq!(
            reasoning.validate_options([ModelOption::Temperature]).unwrap_err(),
            ModelCatalogError::UnsupportedOption {
                model: CatalogModelId::from("gpt-5.4"),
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
