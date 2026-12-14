//! Construction of providers from `provider/model` spec strings.

use std::{fmt, sync::Arc};

use secrecy::SecretString;
use thiserror::Error;

use crate::{
    AnthropicProvider, FallbackProvider, FallbackTarget, GeminiProvider, ModelCatalog,
    ModelCatalogError, ModelProvider, ModelSpec, OllamaProvider, OpenAiProvider,
    OpenAiResponsesProvider, PromptCaching, ProviderError, ProviderErrorKind, ProviderId,
    RateLimitTracker, RetryPolicy, RetryingProvider, ThinkingMismatch, WireModelId,
};

type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Wire protocol an entry in the registry speaks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderApi {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Chat Completions, also spoken by OpenAI-compatible servers.
    OpenAiChat,
    /// OpenAI Responses API.
    OpenAiResponses,
    /// Google Gemini `streamGenerateContent`.
    Gemini,
    /// Ollama's native chat API.
    Ollama,
}

impl fmt::Display for ProviderApi {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Anthropic => "Anthropic Messages",
            Self::OpenAiChat => "OpenAI Chat Completions",
            Self::OpenAiResponses => "OpenAI Responses",
            Self::Gemini => "Gemini",
            Self::Ollama => "Ollama",
        })
    }
}

/// How the [`Usage`](harness_core::Usage) events of a provider relate
/// `input_tokens` to the cached-token counts.
///
/// The adapters in this crate normalise what the provider reports, so this
/// describes the events a caller receives, not the provider's wire format.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum UsageAccounting {
    /// `input_tokens` excludes cached tokens: the prompt is
    /// `input_tokens + cache_read_tokens + cache_write_tokens`
    /// ([`Usage::prompt_tokens`](harness_core::Usage::prompt_tokens)).
    ///
    /// Anthropic reports usage this way. OpenAI, Gemini and Ollama report the
    /// whole prompt as input with the cached part as a subset, and their
    /// adapters subtract it. Every adapter in this crate therefore emits
    /// usage in this form.
    CacheExclusive,
    /// `input_tokens` is the whole prompt and the cached counts are a subset
    /// of it. No adapter in this crate emits usage in this form; the variant
    /// exists for providers implemented elsewhere.
    CacheInclusive,
    /// Not known. Nothing in this crate reports it; use it for a provider
    /// whose usage semantics have not been established.
    #[default]
    Unknown,
}

impl UsageAccounting {
    /// The size of the prompt in tokens, or `None` when the relation between
    /// the counts is not known.
    #[must_use]
    pub const fn prompt_tokens(self, usage: harness_core::Usage) -> Option<u64> {
        match self {
            Self::CacheExclusive => Some(usage.prompt_tokens()),
            Self::CacheInclusive => Some(usage.input_tokens),
            Self::Unknown => None,
        }
    }
}

impl ProviderApi {
    /// How usage reported through this API's adapter counts cached tokens.
    #[must_use]
    pub const fn usage_accounting(self) -> UsageAccounting {
        match self {
            Self::Anthropic
            | Self::OpenAiChat
            | Self::OpenAiResponses
            | Self::Gemini
            | Self::Ollama => UsageAccounting::CacheExclusive,
        }
    }
}

/// How one named provider is reached and configured.
#[derive(Clone, Debug)]
struct ProviderDefinition {
    name: String,
    aliases: Vec<String>,
    api: ProviderApi,
    /// Variables that may hold the API key, in order of preference.
    api_key_vars: Vec<String>,
    key_required: bool,
    /// Variables that may override the base URL, in order of preference.
    base_url_vars: Vec<String>,
    default_base_url: Option<String>,
    /// Catalog provider whose model IDs this entry understands.
    catalog_provider: Option<ProviderId>,
}

impl ProviderDefinition {
    fn new(name: &str, api: ProviderApi, key_vars: &[&str], url_vars: &[&str]) -> Self {
        Self {
            name: name.to_owned(),
            aliases: Vec::new(),
            api,
            api_key_vars: key_vars.iter().map(|&var| var.to_owned()).collect(),
            key_required: !key_vars.is_empty(),
            base_url_vars: url_vars.iter().map(|&var| var.to_owned()).collect(),
            default_base_url: None,
            catalog_provider: None,
        }
    }

    fn base_url(mut self, url: &str) -> Self {
        self.default_base_url = Some(url.to_owned());
        self
    }

    fn catalog(mut self, provider: ProviderId) -> Self {
        self.catalog_provider = Some(provider);
        self
    }

    fn alias(mut self, alias: &str) -> Self {
        self.aliases.push(alias.to_owned());
        self
    }

    fn optional_key(mut self) -> Self {
        self.key_required = false;
        self
    }

    /// An OpenAI-compatible service with the conventional variable names.
    fn preset(name: &str, variable_prefix: &str, base_url: &str) -> Self {
        Self::new(
            name,
            ProviderApi::OpenAiChat,
            &[&format!("{variable_prefix}_API_KEY")],
            &[&format!("{variable_prefix}_BASE_URL")],
        )
        .base_url(base_url)
    }

    fn is_named(&self, name: &str) -> bool {
        self.name == name || self.aliases.iter().any(|alias| alias == name)
    }
}

fn built_in_definitions() -> Vec<ProviderDefinition> {
    use ProviderApi::{Anthropic, Gemini, Ollama, OpenAiChat, OpenAiResponses};
    vec![
        ProviderDefinition::new(
            "anthropic",
            Anthropic,
            &["ANTHROPIC_API_KEY"],
            &["ANTHROPIC_BASE_URL"],
        )
        .base_url("https://api.anthropic.com")
        .catalog(ProviderId::Anthropic),
        ProviderDefinition::new("openai", OpenAiChat, &["OPENAI_API_KEY"], &["OPENAI_BASE_URL"])
            .base_url("https://api.openai.com/v1")
            .catalog(ProviderId::OpenAi),
        ProviderDefinition::new(
            "openai-responses",
            OpenAiResponses,
            &["OPENAI_API_KEY"],
            &["OPENAI_BASE_URL"],
        )
        .base_url("https://api.openai.com/v1")
        .catalog(ProviderId::OpenAi),
        ProviderDefinition::new(
            "gemini",
            Gemini,
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            &["GEMINI_BASE_URL"],
        )
        .base_url(crate::gemini::DEFAULT_BASE_URL)
        .catalog(ProviderId::Gemini)
        .alias("google"),
        ProviderDefinition::new("ollama", Ollama, &[], &["OLLAMA_BASE_URL", "OLLAMA_HOST"])
            .base_url(crate::ollama::DEFAULT_BASE_URL),
        ProviderDefinition::preset("openrouter", "OPENROUTER", "https://openrouter.ai/api/v1"),
        ProviderDefinition::preset("groq", "GROQ", "https://api.groq.com/openai/v1"),
        ProviderDefinition::preset("deepseek", "DEEPSEEK", "https://api.deepseek.com/v1"),
        ProviderDefinition::preset("xai", "XAI", "https://api.x.ai/v1"),
        ProviderDefinition::preset("mistral", "MISTRAL", "https://api.mistral.ai/v1"),
        ProviderDefinition::preset("together", "TOGETHER", "https://api.together.xyz/v1"),
        ProviderDefinition::preset(
            "fireworks",
            "FIREWORKS",
            "https://api.fireworks.ai/inference/v1",
        ),
        ProviderDefinition::preset("cerebras", "CEREBRAS", "https://api.cerebras.ai/v1"),
        // A server the user points at explicitly; it may need no key at all.
        ProviderDefinition::new(
            "openai-compatible",
            OpenAiChat,
            &["OPENAI_COMPATIBLE_API_KEY"],
            &["OPENAI_COMPATIBLE_BASE_URL"],
        )
        .optional_key(),
    ]
}

/// What a registry knows about one provider, for `doctor`-style commands.
///
/// It never contains a credential, only the names of the variables involved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderDescription {
    /// Name used before the `/` in a model spec.
    pub name: String,
    /// Other names accepted for the same provider.
    pub aliases: Vec<String>,
    pub api: ProviderApi,
    /// Variables that may hold the API key; empty when no key is used.
    pub api_key_vars: Vec<String>,
    /// Whether requests cannot be made without an API key.
    pub key_required: bool,
    /// The variable that currently supplies the API key, if any.
    pub api_key_source: Option<String>,
    /// Variables that may override the base URL.
    pub base_url_vars: Vec<String>,
    /// The base URL requests would be sent to, if one is known.
    pub base_url: Option<String>,
    /// Whether a model can be resolved for this provider right now.
    pub configured: bool,
    /// What to do to configure the provider, when it is not configured.
    pub problem: Option<String>,
    /// The catalog provider whose models this entry serves, if any.
    pub catalog_provider: Option<ProviderId>,
    /// How this provider's usage events count cached tokens.
    pub usage_accounting: UsageAccounting,
}

/// A provider and the model name to send it, produced from a spec string.
#[derive(Clone)]
pub struct ResolvedModel {
    pub provider: Arc<dyn ModelProvider>,
    /// The model name to put in [`crate::CompletionRequest::model`].
    pub model: WireModelId,
    /// The registry name of the provider that serves the model.
    pub provider_name: String,
    /// The catalog entry for the model, when the catalog knows it.
    pub catalog_model: Option<ModelSpec>,
    /// How the provider's usage events count cached tokens. For a failover
    /// chain it is the targets' common value, or
    /// [`UsageAccounting::Unknown`] when they differ.
    pub usage_accounting: UsageAccounting,
}

impl ResolvedModel {
    /// The provider and the wire model ID, for callers that need nothing else.
    #[must_use]
    pub fn into_parts(self) -> (Arc<dyn ModelProvider>, WireModelId) {
        (self.provider, self.model)
    }
}

impl fmt::Debug for ResolvedModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedModel")
            .field("provider_name", &self.provider_name)
            .field("model", &self.model)
            .field("catalog_model", &self.catalog_model.as_ref().map(|model| &model.id))
            .field("usage_accounting", &self.usage_accounting)
            .finish_non_exhaustive()
    }
}

/// Why a spec string could not be turned into a provider.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum RegistryError {
    #[error("model spec is empty; use `<provider>/<model>`, for example `{example}`")]
    EmptySpec { example: String },
    #[error(
        "model spec `{spec}` names provider `{provider}` but no model; use `{provider}/<model>`"
    )]
    MissingModel { spec: String, provider: String },
    #[error(
        "unknown provider `{provider}` in model spec `{spec}`; known providers: {}. \
         A model whose own name contains `/` must still be prefixed with its provider",
        known.join(", ")
    )]
    UnknownProvider { spec: String, provider: String, known: Vec<String> },
    #[error(
        "model `{model}` is not in the model catalog, so its provider is unknown; \
         write it as `<provider>/{model}` using one of: {}",
        known.join(", ")
    )]
    UnknownModel { model: String, known: Vec<String> },
    #[error("model name `{model}` matches more than one provider; use one of: {}", candidates.join(", "))]
    AmbiguousModel { model: String, candidates: Vec<String> },
    #[error("provider `{provider}` is not configured: set {} to your API key", variables.join(" or "))]
    MissingCredential { provider: String, variables: Vec<String> },
    #[error(
        "provider `{provider}` is not configured: set {} to the server's base URL, \
         for example http://localhost:8000/v1",
        variables.join(" or ")
    )]
    MissingBaseUrl { provider: String, variables: Vec<String> },
    #[error("provider `{provider}` has an invalid base URL `{value}`{}: it must start with http:// or https://", source_suffix(variable.as_deref()))]
    InvalidBaseUrl { provider: String, variable: Option<String>, value: String },
    #[error("provider name `{name}` is invalid: {reason}")]
    InvalidProviderName { name: String, reason: String },
    #[error("at least one model spec is required")]
    NoSpecs,
    #[error("could not construct provider `{provider}`: {error}")]
    Provider { provider: String, error: ProviderError },
}

fn source_suffix(variable: Option<&str>) -> String {
    variable.map(|variable| format!(" (from {variable})")).unwrap_or_default()
}

impl From<RegistryError> for ProviderError {
    fn from(error: RegistryError) -> Self {
        let kind = match &error {
            RegistryError::MissingCredential { .. } => ProviderErrorKind::Authentication,
            RegistryError::Provider { error, .. } => error.kind,
            _ => ProviderErrorKind::InvalidRequest,
        };
        Self::new(kind, error.to_string())
    }
}

/// Resolves model spec strings into ready-to-use providers.
///
/// # Spec grammar
///
/// ```text
/// spec     = provider "/" model | model
/// provider = a registered provider name or alias, case-insensitive
/// model    = the rest of the string; it may itself contain "/"
/// ```
///
/// `anthropic/claude-sonnet-5-5`, `openrouter/anthropic/claude-sonnet-5-5` and
/// `ollama/qwen2.5-coder` are provider-qualified. A bare `claude-sonnet-5-5`
/// is looked up in the [`ModelCatalog`] and resolves when exactly one provider
/// serves it. A qualified model that matches a catalog entry of that provider
/// is translated to the entry's wire ID; any other model name is sent as is.
///
/// Credentials and base URLs come from the environment lookup given to
/// [`Self::new`], so tests and embedders never depend on the process
/// environment. Empty values are treated as unset.
///
/// Every resolved provider is wrapped in a [`RetryingProvider`] unless retries
/// are turned off, and shares the registry's [`RateLimitTracker`].
#[derive(Clone)]
pub struct ProviderRegistry {
    env: EnvLookup,
    catalog: ModelCatalog,
    definitions: Vec<ProviderDefinition>,
    retry: Option<RetryPolicy>,
    rate_limits: RateLimitTracker,
    prompt_caching: PromptCaching,
    thinking_mismatch: ThinkingMismatch,
}

impl ProviderRegistry {
    /// Creates a registry of the built-in providers that reads configuration
    /// through `env`.
    #[must_use]
    pub fn new(env: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        Self {
            env: Arc::new(env),
            catalog: ModelCatalog::built_in(),
            definitions: built_in_definitions(),
            retry: Some(RetryPolicy::default()),
            rate_limits: RateLimitTracker::new(),
            prompt_caching: PromptCaching::default(),
            thinking_mismatch: ThinkingMismatch::default(),
        }
    }

    /// Creates a registry that reads the process environment.
    #[must_use]
    pub fn from_process_env() -> Self {
        Self::new(|name| std::env::var(name).ok())
    }

    /// Replaces the catalog used for bare model names and wire-ID translation.
    #[must_use]
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = catalog;
        self
    }

    /// Sets the retry policy applied to resolved providers; `None` disables retries.
    #[must_use]
    pub fn with_retry_policy(mut self, policy: Option<RetryPolicy>) -> Self {
        self.retry = policy;
        self
    }

    /// Shares rate-limit state with other registries or decorators.
    #[must_use]
    pub fn with_rate_limits(mut self, rate_limits: RateLimitTracker) -> Self {
        self.rate_limits = rate_limits;
        self
    }

    /// Sets the prompt-caching mode of Anthropic providers.
    #[must_use]
    pub fn with_prompt_caching(mut self, caching: PromptCaching) -> Self {
        self.prompt_caching = caching;
        self
    }

    /// Sets how Anthropic providers treat replayed thinking blocks whose
    /// conversation was edited; see [`ThinkingMismatch`].
    #[must_use]
    pub fn with_thinking_mismatch(mut self, behavior: ThinkingMismatch) -> Self {
        self.thinking_mismatch = behavior;
        self
    }

    /// Registers another OpenAI-compatible server under `name`.
    ///
    /// `api_key_var` names the variable that holds its key, or is `None` for a
    /// server that needs no credentials. `<NAME>_BASE_URL` overrides `base_url`.
    /// Registering an existing name replaces that provider.
    pub fn with_openai_compatible(
        mut self,
        name: &str,
        base_url: &str,
        api_key_var: Option<&str>,
    ) -> Result<Self, RegistryError> {
        let name = name.trim().to_ascii_lowercase();
        let invalid = |reason: &str| RegistryError::InvalidProviderName {
            name: name.clone(),
            reason: reason.to_owned(),
        };
        if name.is_empty() {
            return Err(invalid("it must not be empty"));
        }
        if !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
            return Err(invalid("use only ASCII letters, digits, `-` and `_`"));
        }
        let base_url = normalize_base_url(&name, None, base_url)?;
        let key_vars = api_key_var.into_iter().collect::<Vec<_>>();
        let url_var = format!("{}_BASE_URL", name.to_ascii_uppercase().replace('-', "_"));
        let definition =
            ProviderDefinition::new(&name, ProviderApi::OpenAiChat, &key_vars, &[&url_var])
                .base_url(&base_url);
        self.definitions.retain(|existing| !existing.is_named(&name));
        self.definitions.push(definition);
        Ok(self)
    }

    #[must_use]
    pub const fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    #[must_use]
    pub const fn rate_limits(&self) -> &RateLimitTracker {
        &self.rate_limits
    }

    /// Names accepted before the `/` in a spec, without aliases.
    #[must_use]
    pub fn provider_names(&self) -> Vec<String> {
        self.definitions.iter().map(|definition| definition.name.clone()).collect()
    }

    /// Resolves a spec into a provider and the model name to send it.
    pub fn resolve(&self, spec: &str) -> Result<ResolvedModel, RegistryError> {
        let (definition, model, catalog_model) = self.parse(spec)?;
        let provider = self.build(definition)?;
        Ok(ResolvedModel {
            provider,
            model,
            provider_name: definition.name.clone(),
            catalog_model,
            usage_accounting: definition.api.usage_accounting(),
        })
    }

    /// Resolves several specs into one provider that fails over in order.
    ///
    /// The result's model is the first spec's; each later target carries its
    /// own model name. Every spec must resolve: a fallback that is not
    /// configured is an error now rather than a surprise during an outage.
    pub fn resolve_with_fallbacks(&self, specs: &[&str]) -> Result<ResolvedModel, RegistryError> {
        let mut resolved =
            specs.iter().map(|spec| self.resolve(spec)).collect::<Result<Vec<_>, _>>()?;
        if resolved.len() <= 1 {
            return resolved.pop().ok_or(RegistryError::NoSpecs);
        }
        let targets = resolved.iter().map(|target| {
            FallbackTarget::new(Arc::clone(&target.provider)).with_model(target.model.as_str())
        });
        let fallback = FallbackProvider::new(targets)
            .map_err(|error| RegistryError::Provider { provider: "fallback".into(), error })?;
        // Usage comes from whichever target answered, so the chain can only
        // promise what all of its targets have in common.
        let common = resolved[0].usage_accounting;
        let usage_accounting = if resolved.iter().all(|target| target.usage_accounting == common) {
            common
        } else {
            UsageAccounting::Unknown
        };
        let primary = resolved.swap_remove(0);
        Ok(ResolvedModel { provider: Arc::new(fallback), usage_accounting, ..primary })
    }

    /// Describes every provider and whether it is ready to use.
    #[must_use]
    pub fn describe(&self) -> Vec<ProviderDescription> {
        self.definitions
            .iter()
            .map(|definition| {
                let key = self.api_key(definition);
                let base_url = self.base_url(definition);
                let problem = match (&key, &base_url) {
                    (Err(error), _) | (_, Err(error)) => Some(error.to_string()),
                    _ => None,
                };
                ProviderDescription {
                    name: definition.name.clone(),
                    aliases: definition.aliases.clone(),
                    api: definition.api,
                    api_key_vars: definition.api_key_vars.clone(),
                    key_required: definition.key_required,
                    api_key_source: key.ok().flatten().map(|(variable, _)| variable),
                    base_url_vars: definition.base_url_vars.clone(),
                    base_url: base_url.ok(),
                    configured: problem.is_none(),
                    problem,
                    catalog_provider: definition.catalog_provider,
                    usage_accounting: definition.api.usage_accounting(),
                }
            })
            .collect()
    }

    fn lookup(&self, variable: &str) -> Option<String> {
        (self.env)(variable).map(|value| value.trim().to_owned()).filter(|value| !value.is_empty())
    }

    fn definition(&self, name: &str) -> Option<&ProviderDefinition> {
        let name = name.trim().to_ascii_lowercase();
        self.definitions.iter().find(|definition| definition.is_named(&name))
    }

    fn definition_for(&self, provider: ProviderId) -> Option<&ProviderDefinition> {
        // The entry named after the catalog provider is its default API.
        self.definition(provider.as_str())
    }

    fn parse(
        &self,
        spec: &str,
    ) -> Result<(&ProviderDefinition, WireModelId, Option<ModelSpec>), RegistryError> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Err(RegistryError::EmptySpec { example: "anthropic/claude-sonnet-5-5".into() });
        }
        if let Some((prefix, model)) = spec.split_once('/') {
            let Some(definition) = self.definition(prefix) else {
                return Err(RegistryError::UnknownProvider {
                    spec: spec.to_owned(),
                    provider: prefix.to_owned(),
                    known: self.provider_names(),
                });
            };
            let model = model.trim();
            if model.is_empty() {
                return Err(RegistryError::MissingModel {
                    spec: spec.to_owned(),
                    provider: definition.name.clone(),
                });
            }
            // Translate catalog IDs of this provider; pass anything else through.
            let catalog_model = definition.catalog_provider.and_then(|provider| {
                self.catalog.for_provider(provider).find(|entry| entry.is_named(model)).cloned()
            });
            let wire = catalog_model
                .as_ref()
                .filter(|entry| entry.id.as_str() == model)
                .map_or_else(|| WireModelId::new(model), |entry| entry.wire_model.clone());
            return Ok((definition, wire, catalog_model));
        }
        // A bare provider name is a common slip; say what is missing.
        if let Some(definition) = self.definition(spec) {
            return Err(RegistryError::MissingModel {
                spec: spec.to_owned(),
                provider: definition.name.clone(),
            });
        }
        match self.catalog.find(spec) {
            Ok(entry) => {
                let definition = self.definition_for(entry.provider).ok_or_else(|| {
                    RegistryError::UnknownProvider {
                        spec: spec.to_owned(),
                        provider: entry.provider.as_str().to_owned(),
                        known: self.provider_names(),
                    }
                })?;
                // An alias such as a dated snapshot is sent as the user wrote it.
                let wire = if entry.id.as_str() == spec {
                    entry.wire_model.clone()
                } else {
                    WireModelId::new(spec)
                };
                Ok((definition, wire, Some(entry.clone())))
            }
            Err(ModelCatalogError::AmbiguousModel { model, candidates }) => {
                Err(RegistryError::AmbiguousModel { model, candidates })
            }
            Err(_) => Err(RegistryError::UnknownModel {
                model: spec.to_owned(),
                known: self.provider_names(),
            }),
        }
    }

    /// The API key and the variable it came from, or `None` when the provider
    /// works without one.
    fn api_key(
        &self,
        definition: &ProviderDefinition,
    ) -> Result<Option<(String, SecretString)>, RegistryError> {
        let found = definition.api_key_vars.iter().find_map(|variable| {
            self.lookup(variable).map(|value| (variable.clone(), SecretString::from(value)))
        });
        if found.is_none() && definition.key_required {
            return Err(RegistryError::MissingCredential {
                provider: definition.name.clone(),
                variables: definition.api_key_vars.clone(),
            });
        }
        Ok(found)
    }

    fn base_url(&self, definition: &ProviderDefinition) -> Result<String, RegistryError> {
        let overridden = definition
            .base_url_vars
            .iter()
            .find_map(|variable| self.lookup(variable).map(|value| (variable.as_str(), value)));
        match (overridden, &definition.default_base_url) {
            (Some((variable, value)), _) => {
                normalize_base_url(&definition.name, Some(variable), &value)
            }
            (None, Some(default)) => Ok(default.clone()),
            (None, None) => Err(RegistryError::MissingBaseUrl {
                provider: definition.name.clone(),
                variables: definition.base_url_vars.clone(),
            }),
        }
    }

    fn build(
        &self,
        definition: &ProviderDefinition,
    ) -> Result<Arc<dyn ModelProvider>, RegistryError> {
        let key = self.api_key(definition)?.map(|(_, key)| key);
        let base_url = self.base_url(definition)?;
        let missing_key = || RegistryError::MissingCredential {
            provider: definition.name.clone(),
            variables: definition.api_key_vars.clone(),
        };
        let failed = |error: ProviderError| RegistryError::Provider {
            provider: definition.name.clone(),
            error,
        };
        let tracker = self.rate_limits.clone();
        let provider: Arc<dyn ModelProvider> = match definition.api {
            ProviderApi::Anthropic => Arc::new(
                AnthropicProvider::new(key.ok_or_else(missing_key)?, base_url)
                    .map_err(failed)?
                    .with_prompt_caching(self.prompt_caching)
                    .with_rate_limits(tracker)
                    .with_catalog(self.catalog.clone())
                    .with_thinking_mismatch(self.thinking_mismatch),
            ),
            ProviderApi::OpenAiChat => Arc::new(
                OpenAiProvider::compatible(definition.name.as_str(), key, base_url)
                    .map_err(failed)?
                    .with_rate_limits(tracker)
                    // Only the entry that serves OpenAI's catalog models may
                    // interpret model names through the catalog.
                    .with_catalog(
                        (definition.catalog_provider == Some(ProviderId::OpenAi))
                            .then(|| self.catalog.clone()),
                    ),
            ),
            ProviderApi::OpenAiResponses => Arc::new(
                OpenAiResponsesProvider::new(key.ok_or_else(missing_key)?, base_url)
                    .map_err(failed)?
                    .with_rate_limits(tracker)
                    .with_catalog(self.catalog.clone()),
            ),
            ProviderApi::Gemini => Arc::new(
                GeminiProvider::new(key.ok_or_else(missing_key)?, base_url)
                    .map_err(failed)?
                    .with_catalog(self.catalog.clone()),
            ),
            ProviderApi::Ollama => Arc::new(OllamaProvider::new(base_url).map_err(failed)?),
        };
        Ok(match &self.retry {
            Some(policy) => Arc::new(
                RetryingProvider::new(provider, policy.clone())
                    .with_rate_limits(self.rate_limits.clone()),
            ),
            None => provider,
        })
    }
}

impl fmt::Debug for ProviderRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRegistry")
            .field("providers", &self.provider_names())
            .field("models", &self.catalog.len())
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

/// Trims a base URL and gives a bare `host:port`, as `OLLAMA_HOST` uses, a scheme.
fn normalize_base_url(
    provider: &str,
    variable: Option<&str>,
    value: &str,
) -> Result<String, RegistryError> {
    let value = value.trim();
    let invalid = || RegistryError::InvalidBaseUrl {
        provider: provider.to_owned(),
        variable: variable.map(str::to_owned),
        value: value.chars().take(256).collect(),
    };
    let (scheme, rest) = match value.split_once("://") {
        Some((scheme @ ("http" | "https"), rest)) => (scheme, rest),
        Some(_) => return Err(invalid()),
        None => ("http", value),
    };
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() || rest.starts_with('/') || rest.contains(char::is_whitespace) {
        return Err(invalid());
    }
    Ok(format!("{scheme}://{rest}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// A key assembled at run time so no credential-shaped literal is stored.
    fn fake_key(provider: &str) -> String {
        ["test", "key", "for", provider].join("-")
    }

    fn registry(vars: &[(&str, &str)]) -> ProviderRegistry {
        let vars = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect::<BTreeMap<_, _>>();
        ProviderRegistry::new(move |name| vars.get(name).cloned())
    }

    /// A registry in which every built-in provider has a key.
    fn configured() -> ProviderRegistry {
        let key = fake_key("all");
        registry(&[
            ("ANTHROPIC_API_KEY", &key),
            ("OPENAI_API_KEY", &key),
            ("GEMINI_API_KEY", &key),
            ("OPENROUTER_API_KEY", &key),
            ("GROQ_API_KEY", &key),
            ("DEEPSEEK_API_KEY", &key),
            ("XAI_API_KEY", &key),
            ("MISTRAL_API_KEY", &key),
            ("TOGETHER_API_KEY", &key),
            ("FIREWORKS_API_KEY", &key),
            ("CEREBRAS_API_KEY", &key),
            ("OPENAI_COMPATIBLE_BASE_URL", "http://localhost:8000/v1"),
        ])
    }

    fn resolve(registry: &ProviderRegistry, spec: &str) -> (String, String, String) {
        let resolved = registry.resolve(spec).unwrap_or_else(|error| panic!("{spec}: {error}"));
        (resolved.provider_name, resolved.provider.id().to_owned(), resolved.model.to_string())
    }

    #[test]
    fn usage_accounting_is_reported_per_api_resolved_model_and_description() {
        use harness_core::Usage;

        for api in [
            ProviderApi::Anthropic,
            ProviderApi::OpenAiChat,
            ProviderApi::OpenAiResponses,
            ProviderApi::Gemini,
            ProviderApi::Ollama,
        ] {
            assert_eq!(api.usage_accounting(), UsageAccounting::CacheExclusive, "{api}");
        }
        let registry = configured();
        for spec in ["anthropic/claude-opus-5-5", "openai/gpt-5.5", "ollama/qwen3", "groq/x"] {
            assert_eq!(
                registry.resolve(spec).unwrap().usage_accounting,
                UsageAccounting::CacheExclusive,
                "{spec}"
            );
        }
        let chain = registry
            .resolve_with_fallbacks(&["anthropic/claude-opus-5-5", "openai/gpt-5.5"])
            .unwrap();
        assert_eq!(chain.usage_accounting, UsageAccounting::CacheExclusive);
        assert!(
            registry
                .describe()
                .iter()
                .all(|provider| provider.usage_accounting == UsageAccounting::CacheExclusive)
        );

        let usage = Usage {
            input_tokens: 10,
            output_tokens: 1,
            cache_read_tokens: 90,
            cache_write_tokens: 5,
        };
        assert_eq!(UsageAccounting::CacheExclusive.prompt_tokens(usage), Some(105));
        assert_eq!(UsageAccounting::CacheInclusive.prompt_tokens(usage), Some(10));
        assert_eq!(UsageAccounting::Unknown.prompt_tokens(usage), None);
        assert_eq!(UsageAccounting::default(), UsageAccounting::Unknown);
    }

    #[test]
    fn resolves_every_built_in_provider_from_a_qualified_spec() {
        let registry = configured();
        for (spec, name, id, model) in [
            ("anthropic/claude-sonnet-5-5", "anthropic", "anthropic", "claude-sonnet-5-5"),
            ("openai/gpt-4.1", "openai", "openai", "gpt-4.1"),
            ("openai-responses/gpt-5.4", "openai-responses", "openai-responses", "gpt-5.4"),
            ("gemini/gemini-3.8-flash", "gemini", "gemini", "gemini-3.8-flash"),
            ("google/gemini-3.8-flash", "gemini", "gemini", "gemini-3.8-flash"),
            ("ollama/qwen2.5-coder", "ollama", "ollama", "qwen2.5-coder"),
            (
                "openrouter/anthropic/claude-sonnet-5-5",
                "openrouter",
                "openrouter",
                "anthropic/claude-sonnet-5-5",
            ),
            ("groq/llama-3.3-70b-versatile", "groq", "groq", "llama-3.3-70b-versatile"),
            ("deepseek/deepseek-chat", "deepseek", "deepseek", "deepseek-chat"),
            ("xai/grok-4", "xai", "xai", "grok-4"),
            ("mistral/codestral-latest", "mistral", "mistral", "codestral-latest"),
            (
                "together/meta-llama/Llama-3.3-70B",
                "together",
                "together",
                "meta-llama/Llama-3.3-70B",
            ),
            (
                "fireworks/accounts/fireworks/models/qwen3",
                "fireworks",
                "fireworks",
                "accounts/fireworks/models/qwen3",
            ),
            ("cerebras/qwen-3-coder-480k", "cerebras", "cerebras", "qwen-3-coder-480k"),
            (
                "openai-compatible/local-model",
                "openai-compatible",
                "openai-compatible",
                "local-model",
            ),
            ("  ANTHROPIC/claude-opus-5-5  ", "anthropic", "anthropic", "claude-opus-5-5"),
        ] {
            assert_eq!(
                resolve(&registry, spec),
                (name.to_owned(), id.to_owned(), model.to_owned()),
                "{spec}"
            );
        }
        assert_eq!(registry.provider_names().len(), 14);
    }

    #[test]
    fn bare_model_names_resolve_through_the_catalog() {
        let registry = configured();
        assert_eq!(
            resolve(&registry, "claude-sonnet-5-5"),
            ("anthropic".into(), "anthropic".into(), "claude-sonnet-5-5".into())
        );
        assert_eq!(resolve(&registry, "gpt-4.1").0, "openai");
        assert_eq!(resolve(&registry, "gemini-4-neon").0, "gemini");
        // A dated alias is sent as written.
        assert_eq!(
            resolve(&registry, "claude-haiku-4-5-20251001"),
            ("anthropic".into(), "anthropic".into(), "claude-haiku-4-5-20251001".into())
        );

        let resolved = registry.resolve("claude-opus-5-5").unwrap();
        assert_eq!(resolved.catalog_model.unwrap().limits.context_tokens, 1_000_000);
        // Models the catalog does not know carry no catalog entry.
        assert!(registry.resolve("ollama/qwen2.5-coder").unwrap().catalog_model.is_none());
        assert!(
            registry
                .resolve("openrouter/anthropic/claude-opus-5-5")
                .unwrap()
                .catalog_model
                .is_none()
        );
    }

    #[test]
    fn catalog_ids_are_translated_to_wire_ids_and_other_names_pass_through() {
        let custom = ModelSpec::new(
            "fast",
            ProviderId::Anthropic,
            "claude-haiku-5-5",
            crate::ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: true,
                streaming_usage: true,
            },
            crate::ModelLimits { context_tokens: 1_000_000, max_output_tokens: 128_000 },
        );
        let registry = configured().with_catalog(ModelCatalog::built_in().with_models([custom]));
        assert_eq!(resolve(&registry, "fast").2, "claude-haiku-5-5");
        assert_eq!(resolve(&registry, "anthropic/fast").2, "claude-haiku-5-5");
        // The alias belongs to Anthropic's catalog, so OpenAI receives it verbatim.
        assert_eq!(resolve(&registry, "openai/fast").2, "fast");
        assert_eq!(resolve(&registry, "anthropic/claude-future-9").2, "claude-future-9");
        assert_eq!(registry.catalog().context_window("fast"), Some(1_000_000));
    }

    #[test]
    fn ambiguous_and_unknown_bare_names_are_rejected_with_guidance() {
        let spec = |id: &str, provider| {
            ModelSpec::new(
                id,
                provider,
                "shared",
                crate::ModelCapabilities {
                    tools: true,
                    vision: false,
                    reasoning: false,
                    streaming_usage: true,
                },
                crate::ModelLimits { context_tokens: 8_000, max_output_tokens: 1_000 },
            )
        };
        let catalog =
            ModelCatalog::new([spec("a", ProviderId::OpenAi), spec("b", ProviderId::Anthropic)])
                .unwrap();
        let registry = configured().with_catalog(catalog);
        let error = registry.resolve("shared").unwrap_err();
        assert_eq!(
            error,
            RegistryError::AmbiguousModel {
                model: "shared".into(),
                candidates: vec!["openai/a".into(), "anthropic/b".into()],
            }
        );
        assert!(error.to_string().contains("openai/a, anthropic/b"), "{error}");

        let error = configured().resolve("qwen2.5-coder").unwrap_err();
        assert!(matches!(error, RegistryError::UnknownModel { .. }));
        let text = error.to_string();
        assert!(text.contains("`<provider>/qwen2.5-coder`"), "{text}");
        assert!(text.contains("ollama"), "{text}");
    }

    #[test]
    fn malformed_specs_are_rejected() {
        let registry = configured();
        assert!(matches!(registry.resolve("  "), Err(RegistryError::EmptySpec { .. })));
        assert_eq!(
            registry.resolve("anthropic/ ").unwrap_err(),
            RegistryError::MissingModel { spec: "anthropic/".into(), provider: "anthropic".into() }
        );
        assert_eq!(
            registry.resolve("groq").unwrap_err().to_string(),
            "model spec `groq` names provider `groq` but no model; use `groq/<model>`"
        );
        let error = registry.resolve("meta-llama/Llama-3.3").unwrap_err();
        assert!(
            matches!(&error, RegistryError::UnknownProvider { provider, .. } if provider == "meta-llama")
        );
        assert!(error.to_string().contains("known providers: anthropic, openai,"), "{error}");
        assert_eq!(registry.resolve_with_fallbacks(&[]).unwrap_err(), RegistryError::NoSpecs);
    }

    #[test]
    fn missing_credentials_name_the_variable_to_set() {
        let registry = registry(&[("GROQ_API_KEY", "   ")]);
        for (spec, expected) in [
            (
                "anthropic/claude-opus-5-5",
                "provider `anthropic` is not configured: set ANTHROPIC_API_KEY to your API key",
            ),
            (
                "claude-opus-5-5",
                "provider `anthropic` is not configured: set ANTHROPIC_API_KEY to your API key",
            ),
            (
                "openai/gpt-4.1",
                "provider `openai` is not configured: set OPENAI_API_KEY to your API key",
            ),
            (
                "openai-responses/gpt-5.4",
                "provider `openai-responses` is not configured: set OPENAI_API_KEY to your API key",
            ),
            (
                "gemini/gemini-4-neon",
                "provider `gemini` is not configured: set GEMINI_API_KEY or GOOGLE_API_KEY to your API key",
            ),
            // A blank value is the same as an unset one.
            ("groq/llama", "provider `groq` is not configured: set GROQ_API_KEY to your API key"),
            (
                "openrouter/x/y",
                "provider `openrouter` is not configured: set OPENROUTER_API_KEY to your API key",
            ),
        ] {
            let error = registry.resolve(spec).unwrap_err();
            assert!(matches!(error, RegistryError::MissingCredential { .. }), "{spec}");
            assert_eq!(error.to_string(), expected, "{spec}");
            let provider_error = ProviderError::from(error);
            assert_eq!(provider_error.kind, ProviderErrorKind::Authentication);
        }

        let error = registry.resolve("openai-compatible/local").unwrap_err();
        assert_eq!(
            error.to_string(),
            "provider `openai-compatible` is not configured: set OPENAI_COMPATIBLE_BASE_URL to \
             the server's base URL, for example http://localhost:8000/v1"
        );
        assert_eq!(ProviderError::from(error).kind, ProviderErrorKind::InvalidRequest);
    }

    #[test]
    fn keyless_providers_resolve_without_any_environment() {
        let empty = registry(&[]);
        assert_eq!(resolve(&empty, "ollama/qwen2.5-coder").0, "ollama");
        let local = registry(&[("OPENAI_COMPATIBLE_BASE_URL", "http://127.0.0.1:1234/v1/")]);
        assert_eq!(resolve(&local, "openai-compatible/any/model").2, "any/model");
    }

    #[test]
    fn base_urls_can_be_overridden_and_are_validated() {
        let key = fake_key("anthropic");
        let registry = registry(&[
            ("ANTHROPIC_API_KEY", &key),
            ("ANTHROPIC_BASE_URL", " https://proxy.internal/anthropic/ "),
            ("OLLAMA_HOST", "gpu-box:11434"),
            ("GROQ_API_KEY", &key),
            ("GROQ_BASE_URL", "ftp://example.test"),
        ]);
        let described = registry.describe();
        let url = |name: &str| {
            described.iter().find(|entry| entry.name == name).unwrap().base_url.clone()
        };
        assert_eq!(url("anthropic").as_deref(), Some("https://proxy.internal/anthropic"));
        assert_eq!(url("ollama").as_deref(), Some("http://gpu-box:11434"));
        assert_eq!(url("groq"), None);

        let error = registry.resolve("groq/llama").unwrap_err();
        assert_eq!(
            error.to_string(),
            "provider `groq` has an invalid base URL `ftp://example.test` (from GROQ_BASE_URL): \
             it must start with http:// or https://"
        );
        for bad in ["", "http://", "has space", "https:///path", "ws://host"] {
            assert!(normalize_base_url("x", None, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn describe_lists_configuration_without_exposing_keys() {
        let key = fake_key("gemini");
        let registry = registry(&[("GOOGLE_API_KEY", &key)]);
        let described = registry.describe();
        assert_eq!(
            described.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(),
            vec![
                "anthropic",
                "openai",
                "openai-responses",
                "gemini",
                "ollama",
                "openrouter",
                "groq",
                "deepseek",
                "xai",
                "mistral",
                "together",
                "fireworks",
                "cerebras",
                "openai-compatible",
            ]
        );
        assert!(!format!("{described:?}").contains(&key));

        let entry = |name: &str| described.iter().find(|entry| entry.name == name).unwrap().clone();
        assert_eq!(
            entry("gemini"),
            ProviderDescription {
                name: "gemini".into(),
                aliases: vec!["google".into()],
                api: ProviderApi::Gemini,
                api_key_vars: vec!["GEMINI_API_KEY".into(), "GOOGLE_API_KEY".into()],
                key_required: true,
                api_key_source: Some("GOOGLE_API_KEY".into()),
                base_url_vars: vec!["GEMINI_BASE_URL".into()],
                base_url: Some("https://generativelanguage.googleapis.com/v1beta".into()),
                configured: true,
                problem: None,
                catalog_provider: Some(ProviderId::Gemini),
                usage_accounting: UsageAccounting::CacheExclusive,
            }
        );

        let anthropic = entry("anthropic");
        assert!(!anthropic.configured);
        assert_eq!(anthropic.api_key_source, None);
        assert_eq!(anthropic.base_url.as_deref(), Some("https://api.anthropic.com"));
        assert!(anthropic.problem.unwrap().contains("set ANTHROPIC_API_KEY"));

        let ollama = entry("ollama");
        assert!(ollama.configured && !ollama.key_required && ollama.api_key_vars.is_empty());
        assert_eq!(ollama.base_url.as_deref(), Some("http://127.0.0.1:11434"));

        let compatible = entry("openai-compatible");
        assert!(!compatible.configured && !compatible.key_required);
        assert!(compatible.problem.unwrap().contains("OPENAI_COMPATIBLE_BASE_URL"));
        assert_eq!(entry("groq").base_url.as_deref(), Some("https://api.groq.com/openai/v1"));
        assert_eq!(entry("openai").api.to_string(), "OpenAI Chat Completions");
    }

    #[test]
    fn custom_openai_compatible_providers_can_be_registered() {
        let key = fake_key("lab");
        let base = registry(&[("LAB_KEY", &key), ("MY_LAB_BASE_URL", "http://override:9/v1")]);
        let registry = base
            .with_openai_compatible("My-Lab", "http://lab.internal/v1", Some("LAB_KEY"))
            .unwrap()
            .with_openai_compatible("keyless", "localhost:8080/v1", None)
            .unwrap();
        assert_eq!(
            resolve(&registry, "my-lab/coder-large"),
            ("my-lab".into(), "my-lab".into(), "coder-large".into())
        );
        let described = registry.describe();
        let lab = described.iter().find(|entry| entry.name == "my-lab").unwrap();
        assert_eq!(lab.base_url.as_deref(), Some("http://override:9/v1"));
        assert_eq!(lab.api_key_source.as_deref(), Some("LAB_KEY"));
        let keyless = described.iter().find(|entry| entry.name == "keyless").unwrap();
        assert!(keyless.configured);
        assert_eq!(keyless.base_url.as_deref(), Some("http://localhost:8080/v1"));

        // Re-registering a name replaces it rather than shadowing it.
        let replaced = registry.with_openai_compatible("groq", "http://mirror/v1", None).unwrap();
        assert_eq!(replaced.provider_names().iter().filter(|name| *name == "groq").count(), 1);
        assert_eq!(resolve(&replaced, "groq/llama").0, "groq");

        for (name, url) in [("", "http://x"), ("bad name", "http://x"), ("a/b", "http://x")] {
            assert!(matches!(
                configured().with_openai_compatible(name, url, None),
                Err(RegistryError::InvalidProviderName { .. })
            ));
        }
        assert!(matches!(
            configured().with_openai_compatible("ok", "ftp://x", None),
            Err(RegistryError::InvalidBaseUrl { .. })
        ));
    }

    #[test]
    fn fallback_chains_resolve_in_order_and_require_every_target() {
        let registry = configured();
        let resolved = registry
            .resolve_with_fallbacks(&[
                "anthropic/claude-sonnet-5-5",
                "openai/gpt-5.4",
                "ollama/qwen",
            ])
            .unwrap();
        assert_eq!(resolved.model.as_str(), "claude-sonnet-5-5");
        assert_eq!(resolved.provider_name, "anthropic");
        assert_eq!(resolved.provider.id(), "anthropic");
        assert!(format!("{resolved:?}").contains("claude-sonnet-5-5"));

        let single = registry.resolve_with_fallbacks(&["groq/llama"]).unwrap();
        assert_eq!(single.into_parts().1.as_str(), "llama");

        let partial = super::tests::registry(&[("ANTHROPIC_API_KEY", &fake_key("a"))]);
        let error = partial
            .resolve_with_fallbacks(&["anthropic/claude-sonnet-5-5", "openai/gpt-5.4"])
            .unwrap_err();
        assert!(error.to_string().contains("set OPENAI_API_KEY"), "{error}");
    }

    #[test]
    fn retries_and_rate_limits_are_configurable() {
        let tracker = RateLimitTracker::new();
        let registry = configured()
            .with_rate_limits(tracker.clone())
            .with_retry_policy(None)
            .with_prompt_caching(PromptCaching::OneHour);
        tracker.record_retry_after(
            "anthropic",
            "claude-opus-5-5",
            std::time::Duration::from_secs(5),
            chrono::Utc::now(),
        );
        // The registry and its providers observe the shared tracker.
        assert_eq!(registry.rate_limits().len(), 1);
        assert_eq!(resolve(&registry, "anthropic/claude-opus-5-5").1, "anthropic");
        assert!(format!("{registry:?}").contains("retry: None"));
    }
}
