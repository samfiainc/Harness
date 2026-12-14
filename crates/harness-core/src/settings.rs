//! Serializable, versioned user settings.
//!
//! This module contains configuration data and validation only. Loading files,
//! merging repositories, and reading process environment variables belong to a
//! frontend so the core crate remains side-effect free.

use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::{DEFAULT_SYSTEM_PROMPT, RuntimeConfig};

/// The settings schema version written by this version of Harness.
pub const SETTINGS_VERSION: u32 = 1;
pub const DEFAULT_PROFILE_NAME: &str = "default";

pub const MIN_TOOL_TIMEOUT_SECS: u64 = 1;
pub const MAX_TOOL_TIMEOUT_SECS: u64 = 60 * 60;
pub const MIN_TOOL_OUTPUT_BYTES: usize = 1024;
pub const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// A complete settings document.
///
/// Missing fields use the same safe defaults as [`RuntimeConfig`]. Unknown
/// fields are rejected so misspelled settings cannot be silently ignored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[serde(deserialize_with = "deserialize_version")]
    pub version: u32,
    pub default_profile: String,
    pub profiles: BTreeMap<String, Profile>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            default_profile: DEFAULT_PROFILE_NAME.into(),
            profiles: BTreeMap::from([(DEFAULT_PROFILE_NAME.into(), Profile::default())]),
        }
    }
}

impl Settings {
    /// Return a named profile without implicitly selecting or modifying it.
    #[must_use]
    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.get(name)
    }

    /// Return the profile selected by `default_profile`, if it exists.
    #[must_use]
    pub fn default_profile(&self) -> Option<&Profile> {
        self.profile(&self.default_profile)
    }

    /// Check schema version, profile references, and all resource limits.
    ///
    /// Serde checks version and numeric limits while decoding as well. This
    /// method also covers values constructed or modified programmatically.
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.version != SETTINGS_VERSION {
            return Err(SettingsError::UnsupportedVersion {
                found: self.version,
                supported: SETTINGS_VERSION,
            });
        }
        if self.default_profile.trim().is_empty() {
            return Err(SettingsError::EmptyDefaultProfile);
        }
        if !self.profiles.contains_key(&self.default_profile) {
            return Err(SettingsError::MissingDefaultProfile(self.default_profile.clone()));
        }
        for (name, profile) in &self.profiles {
            if name.trim().is_empty() {
                return Err(SettingsError::EmptyProfileName);
            }
            profile.validate().map_err(|source| SettingsError::InvalidProfile {
                profile: name.clone(),
                source,
            })?;
        }
        Ok(())
    }
}

/// Provider, model, and execution settings for one named profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub provider: String,
    pub model: String,
    pub max_steps: usize,
    pub max_output_tokens: u32,
    pub temperature: Option<f32>,
    pub system_prompt: String,
    #[serde(deserialize_with = "deserialize_tool_timeout")]
    pub tool_timeout_secs: u64,
    #[serde(deserialize_with = "deserialize_tool_output_bytes")]
    pub max_tool_output_bytes: usize,
}

impl Default for Profile {
    fn default() -> Self {
        let runtime = RuntimeConfig::default();
        Self {
            provider: "mock".into(),
            model: runtime.model,
            max_steps: runtime.max_steps,
            max_output_tokens: runtime.max_output_tokens,
            temperature: runtime.temperature,
            system_prompt: DEFAULT_SYSTEM_PROMPT.into(),
            tool_timeout_secs: runtime.tool_timeout_secs,
            max_tool_output_bytes: runtime.max_tool_output_bytes,
        }
    }
}

impl Profile {
    #[must_use]
    pub fn tool_timeout(&self) -> Duration {
        Duration::from_secs(self.tool_timeout_secs)
    }

    /// Validate values after programmatic construction or environment merging.
    pub fn validate(&self) -> Result<(), ProfileError> {
        if self.provider.trim().is_empty() {
            return Err(ProfileError::EmptyProvider);
        }
        if self.model.trim().is_empty() {
            return Err(ProfileError::EmptyModel);
        }
        if self.max_steps == 0 {
            return Err(ProfileError::ZeroMaxSteps);
        }
        if self.max_output_tokens == 0 {
            return Err(ProfileError::ZeroMaxOutputTokens);
        }
        if let Some(temperature) = self.temperature {
            if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
                return Err(ProfileError::InvalidTemperature(temperature));
            }
        }
        validate_tool_timeout(self.tool_timeout_secs).map_err(|message| {
            ProfileError::InvalidValue { field: "tool_timeout_secs", message }
        })?;
        validate_tool_output_bytes(self.max_tool_output_bytes).map_err(|message| {
            ProfileError::InvalidValue { field: "max_tool_output_bytes", message }
        })?;
        Ok(())
    }
}

/// A settings field that can be overridden by a process environment variable.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SettingField {
    Profile,
    Provider,
    Model,
    MaxSteps,
    MaxOutputTokens,
    Temperature,
    SystemPrompt,
    ToolTimeoutSecs,
    MaxToolOutputBytes,
}

/// The supported environment mapping for one settings field.
///
/// Frontends should apply `Profile` first, then apply the remaining values to
/// the selected profile. These records are metadata; this module never reads or
/// changes the process environment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EnvironmentOverride {
    pub variable: &'static str,
    pub field: SettingField,
    pub description: &'static str,
}

impl EnvironmentOverride {
    /// Parse an environment value according to this mapping, including the
    /// same bounds enforced for settings files.
    pub fn parse(&self, value: &str) -> Result<EnvironmentValue, SettingsError> {
        let invalid = |message: String| SettingsError::InvalidEnvironmentValue {
            variable: self.variable,
            message,
        };
        match self.field {
            SettingField::Profile => non_empty_environment_string(value)
                .map(EnvironmentValue::Profile)
                .ok_or_else(|| invalid("profile name must not be empty".into())),
            SettingField::Provider => non_empty_environment_string(value)
                .map(EnvironmentValue::Provider)
                .ok_or_else(|| invalid("provider must not be empty".into())),
            SettingField::Model => non_empty_environment_string(value)
                .map(EnvironmentValue::Model)
                .ok_or_else(|| invalid("model must not be empty".into())),
            SettingField::MaxSteps => value
                .parse::<usize>()
                .ok()
                .filter(|value| *value > 0)
                .map(EnvironmentValue::MaxSteps)
                .ok_or_else(|| invalid("expected an integer greater than zero".into())),
            SettingField::MaxOutputTokens => value
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .map(EnvironmentValue::MaxOutputTokens)
                .ok_or_else(|| invalid("expected an integer greater than zero".into())),
            SettingField::Temperature => {
                let temperature = value
                    .parse::<f32>()
                    .map_err(|_| invalid("expected a number between 0 and 2".into()))?;
                if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
                    return Err(invalid("expected a finite number between 0 and 2".into()));
                }
                Ok(EnvironmentValue::Temperature(temperature))
            }
            SettingField::SystemPrompt => Ok(EnvironmentValue::SystemPrompt(value.to_owned())),
            SettingField::ToolTimeoutSecs => {
                let seconds = value
                    .parse::<u64>()
                    .map_err(|_| invalid("expected a whole number of seconds".into()))?;
                validate_tool_timeout(seconds).map_err(invalid)?;
                Ok(EnvironmentValue::ToolTimeoutSecs(seconds))
            }
            SettingField::MaxToolOutputBytes => {
                let bytes = value
                    .parse::<usize>()
                    .map_err(|_| invalid("expected a whole number of bytes".into()))?;
                validate_tool_output_bytes(bytes).map_err(invalid)?;
                Ok(EnvironmentValue::MaxToolOutputBytes(bytes))
            }
        }
    }
}

/// A parsed environment override, retaining its destination and Rust type.
#[derive(Clone, Debug, PartialEq)]
pub enum EnvironmentValue {
    Profile(String),
    Provider(String),
    Model(String),
    MaxSteps(usize),
    MaxOutputTokens(u32),
    Temperature(f32),
    SystemPrompt(String),
    ToolTimeoutSecs(u64),
    MaxToolOutputBytes(usize),
}

impl EnvironmentValue {
    #[must_use]
    pub const fn field(&self) -> SettingField {
        match self {
            Self::Profile(_) => SettingField::Profile,
            Self::Provider(_) => SettingField::Provider,
            Self::Model(_) => SettingField::Model,
            Self::MaxSteps(_) => SettingField::MaxSteps,
            Self::MaxOutputTokens(_) => SettingField::MaxOutputTokens,
            Self::Temperature(_) => SettingField::Temperature,
            Self::SystemPrompt(_) => SettingField::SystemPrompt,
            Self::ToolTimeoutSecs(_) => SettingField::ToolTimeoutSecs,
            Self::MaxToolOutputBytes(_) => SettingField::MaxToolOutputBytes,
        }
    }
}

/// Environment variables recognized by configuration loaders, in application
/// order. Command-line arguments should take precedence over these values.
pub const ENVIRONMENT_OVERRIDES: &[EnvironmentOverride] = &[
    EnvironmentOverride {
        variable: "HARNESS_PROFILE",
        field: SettingField::Profile,
        description: "Select the active settings profile",
    },
    EnvironmentOverride {
        variable: "HARNESS_PROVIDER",
        field: SettingField::Provider,
        description: "Override the model provider",
    },
    EnvironmentOverride {
        variable: "HARNESS_MODEL",
        field: SettingField::Model,
        description: "Override the exact model identifier",
    },
    EnvironmentOverride {
        variable: "HARNESS_MAX_STEPS",
        field: SettingField::MaxSteps,
        description: "Override the maximum model/tool iterations",
    },
    EnvironmentOverride {
        variable: "HARNESS_MAX_OUTPUT_TOKENS",
        field: SettingField::MaxOutputTokens,
        description: "Override the completion output-token limit",
    },
    EnvironmentOverride {
        variable: "HARNESS_TEMPERATURE",
        field: SettingField::Temperature,
        description: "Override the sampling temperature",
    },
    EnvironmentOverride {
        variable: "HARNESS_SYSTEM_PROMPT",
        field: SettingField::SystemPrompt,
        description: "Override the system prompt",
    },
    EnvironmentOverride {
        variable: "HARNESS_TOOL_TIMEOUT_SECS",
        field: SettingField::ToolTimeoutSecs,
        description: "Override the tool timeout in whole seconds",
    },
    EnvironmentOverride {
        variable: "HARNESS_MAX_TOOL_OUTPUT_BYTES",
        field: SettingField::MaxToolOutputBytes,
        description: "Override the retained tool-output limit in bytes",
    },
];

/// Find the specification for an environment variable name.
#[must_use]
pub fn environment_override(variable: &str) -> Option<&'static EnvironmentOverride> {
    ENVIRONMENT_OVERRIDES.iter().find(|spec| spec.variable == variable)
}

fn non_empty_environment_string(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

#[derive(Clone, Debug, Error, PartialEq)]
pub enum SettingsError {
    #[error("unsupported settings version {found}; this build supports version {supported}")]
    UnsupportedVersion { found: u32, supported: u32 },
    #[error("default profile name must not be empty")]
    EmptyDefaultProfile,
    #[error("default profile {0:?} is not defined")]
    MissingDefaultProfile(String),
    #[error("profile name must not be empty")]
    EmptyProfileName,
    #[error("profile {profile:?} is invalid: {source}")]
    InvalidProfile {
        profile: String,
        #[source]
        source: ProfileError,
    },
    #[error("invalid value for {variable}: {message}")]
    InvalidEnvironmentValue { variable: &'static str, message: String },
}

#[derive(Clone, Debug, Error, PartialEq)]
pub enum ProfileError {
    #[error("provider must not be empty")]
    EmptyProvider,
    #[error("model must not be empty")]
    EmptyModel,
    #[error("max_steps must be greater than zero")]
    ZeroMaxSteps,
    #[error("max_output_tokens must be greater than zero")]
    ZeroMaxOutputTokens,
    #[error("temperature must be finite and between 0 and 2, got {0}")]
    InvalidTemperature(f32),
    #[error("{field} {message}")]
    InvalidValue { field: &'static str, message: String },
}

fn deserialize_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: Deserializer<'de>,
{
    let version = u32::deserialize(deserializer)?;
    if version != SETTINGS_VERSION {
        return Err(serde::de::Error::custom(format!(
            "unsupported settings version {version}; this build supports version {SETTINGS_VERSION}"
        )));
    }
    Ok(version)
}

fn deserialize_tool_timeout<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let seconds = u64::deserialize(deserializer)?;
    validate_tool_timeout(seconds).map_err(serde::de::Error::custom)?;
    Ok(seconds)
}

fn deserialize_tool_output_bytes<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    let bytes = usize::deserialize(deserializer)?;
    validate_tool_output_bytes(bytes).map_err(serde::de::Error::custom)?;
    Ok(bytes)
}

fn validate_tool_timeout(seconds: u64) -> Result<(), String> {
    if (MIN_TOOL_TIMEOUT_SECS..=MAX_TOOL_TIMEOUT_SECS).contains(&seconds) {
        Ok(())
    } else {
        Err(format!(
            "must be between {MIN_TOOL_TIMEOUT_SECS} and {MAX_TOOL_TIMEOUT_SECS} seconds, got {seconds}"
        ))
    }
}

fn validate_tool_output_bytes(bytes: usize) -> Result<(), String> {
    if (MIN_TOOL_OUTPUT_BYTES..=MAX_TOOL_OUTPUT_BYTES).contains(&bytes) {
        Ok(())
    } else {
        Err(format!(
            "must be between {MIN_TOOL_OUTPUT_BYTES} and {MAX_TOOL_OUTPUT_BYTES} bytes, got {bytes}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn empty_document_has_a_valid_default_profile() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(settings.default_profile().unwrap(), &Profile::default());
        settings.validate().unwrap();
    }

    #[test]
    fn partial_profiles_use_runtime_defaults_and_round_trip() {
        let mut settings: Settings = serde_json::from_value(json!({
            "profiles": { "default": { "model": "test-model" } }
        }))
        .unwrap();
        let profile = settings.default_profile().unwrap();
        assert_eq!(profile.model, "test-model");
        assert_eq!(profile.max_steps, RuntimeConfig::default().max_steps);
        assert_eq!(profile.tool_timeout(), Duration::from_secs(120));

        settings.profiles.get_mut("default").unwrap().tool_timeout_secs = 45;
        let encoded = serde_json::to_value(&settings).unwrap();
        assert_eq!(encoded["version"], SETTINGS_VERSION);
        assert_eq!(encoded["profiles"]["default"]["tool_timeout_secs"], 45);
        assert_eq!(encoded["profiles"]["default"]["max_tool_output_bytes"], 128 * 1024);
        assert_eq!(serde_json::from_value::<Settings>(encoded).unwrap(), settings);
    }

    #[test]
    fn unknown_fields_are_rejected_at_every_level() {
        let top_level = serde_json::from_str::<Settings>(r#"{"defualt_profile":"work"}"#);
        assert!(top_level.unwrap_err().to_string().contains("unknown field `defualt_profile`"));

        let nested =
            serde_json::from_str::<Settings>(r#"{"profiles":{"default":{"max_step":10}}}"#);
        assert!(nested.unwrap_err().to_string().contains("unknown field `max_step`"));
    }

    #[test]
    fn unsupported_versions_fail_during_decoding_and_validation() {
        let error = serde_json::from_str::<Settings>(r#"{"version":2}"#).unwrap_err();
        assert!(error.to_string().contains("unsupported settings version 2"));

        let settings = Settings { version: 2, ..Settings::default() };
        assert_eq!(
            settings.validate(),
            Err(SettingsError::UnsupportedVersion { found: 2, supported: SETTINGS_VERSION })
        );
    }

    #[test]
    fn default_profile_must_be_named_and_defined() {
        let mut settings = Settings { default_profile: "missing".into(), ..Settings::default() };
        assert_eq!(
            settings.validate(),
            Err(SettingsError::MissingDefaultProfile("missing".into()))
        );

        settings.profiles.insert(" ".into(), Profile::default());
        settings.default_profile = " ".into();
        assert_eq!(settings.validate(), Err(SettingsError::EmptyDefaultProfile));

        settings.default_profile = "default".into();
        assert_eq!(settings.validate(), Err(SettingsError::EmptyProfileName));
    }

    #[test]
    fn duration_limits_are_enforced_at_decode_and_validation_boundaries() {
        for value in [0, MAX_TOOL_TIMEOUT_SECS + 1] {
            let error = serde_json::from_value::<Profile>(json!({ "tool_timeout_secs": value }))
                .unwrap_err();
            assert!(error.to_string().contains("must be between"));

            let profile = Profile { tool_timeout_secs: value, ..Profile::default() };
            assert!(matches!(profile.validate(), Err(ProfileError::InvalidValue { .. })));
        }

        for value in [MIN_TOOL_TIMEOUT_SECS, MAX_TOOL_TIMEOUT_SECS] {
            let profile: Profile =
                serde_json::from_value(json!({ "tool_timeout_secs": value })).unwrap();
            assert_eq!(profile.tool_timeout_secs, value);
            profile.validate().unwrap();
        }
    }

    #[test]
    fn byte_limits_are_enforced_at_decode_and_validation_boundaries() {
        for value in [0, MIN_TOOL_OUTPUT_BYTES - 1, MAX_TOOL_OUTPUT_BYTES + 1] {
            let error =
                serde_json::from_value::<Profile>(json!({ "max_tool_output_bytes": value }))
                    .unwrap_err();
            assert!(error.to_string().contains("must be between"));

            let profile = Profile { max_tool_output_bytes: value, ..Profile::default() };
            assert!(matches!(profile.validate(), Err(ProfileError::InvalidValue { .. })));
        }

        for value in [MIN_TOOL_OUTPUT_BYTES, MAX_TOOL_OUTPUT_BYTES] {
            let profile: Profile =
                serde_json::from_value(json!({ "max_tool_output_bytes": value })).unwrap();
            assert_eq!(profile.max_tool_output_bytes, value);
            profile.validate().unwrap();
        }
    }

    #[test]
    fn profile_validation_rejects_values_that_cannot_execute_safely() {
        let cases = [
            (Profile { provider: " ".into(), ..Profile::default() }, ProfileError::EmptyProvider),
            (Profile { model: String::new(), ..Profile::default() }, ProfileError::EmptyModel),
            (Profile { max_steps: 0, ..Profile::default() }, ProfileError::ZeroMaxSteps),
            (
                Profile { max_output_tokens: 0, ..Profile::default() },
                ProfileError::ZeroMaxOutputTokens,
            ),
            (
                Profile { temperature: Some(2.1), ..Profile::default() },
                ProfileError::InvalidTemperature(2.1),
            ),
        ];
        for (profile, expected) in cases {
            assert_eq!(profile.validate(), Err(expected));
        }

        let nan = Profile { temperature: Some(f32::NAN), ..Profile::default() };
        assert!(
            matches!(nan.validate(), Err(ProfileError::InvalidTemperature(value)) if value.is_nan())
        );
    }

    #[test]
    fn environment_specs_are_unique_and_discoverable() {
        let mut variables = std::collections::BTreeSet::new();
        let mut fields = std::collections::BTreeSet::new();
        for spec in ENVIRONMENT_OVERRIDES {
            assert!(spec.variable.starts_with("HARNESS_"));
            assert!(!spec.description.is_empty());
            assert!(variables.insert(spec.variable), "duplicate {}", spec.variable);
            assert!(fields.insert(spec.field), "duplicate {:?}", spec.field);
            assert_eq!(environment_override(spec.variable), Some(spec));
        }
        assert_eq!(variables.len(), 9);
        assert_eq!(fields.len(), 9);
        assert!(environment_override("PATH").is_none());
    }

    #[test]
    fn environment_values_parse_to_typed_settings_values() {
        let cases = [
            ("HARNESS_PROFILE", "work", EnvironmentValue::Profile("work".into())),
            ("HARNESS_PROVIDER", "openai", EnvironmentValue::Provider("openai".into())),
            ("HARNESS_MODEL", "model-id", EnvironmentValue::Model("model-id".into())),
            ("HARNESS_MAX_STEPS", "24", EnvironmentValue::MaxSteps(24)),
            ("HARNESS_MAX_OUTPUT_TOKENS", "8192", EnvironmentValue::MaxOutputTokens(8192)),
            ("HARNESS_TEMPERATURE", "0.25", EnvironmentValue::Temperature(0.25)),
            (
                "HARNESS_SYSTEM_PROMPT",
                "Use the workspace",
                EnvironmentValue::SystemPrompt("Use the workspace".into()),
            ),
            ("HARNESS_TOOL_TIMEOUT_SECS", "30", EnvironmentValue::ToolTimeoutSecs(30)),
            (
                "HARNESS_MAX_TOOL_OUTPUT_BYTES",
                "65536",
                EnvironmentValue::MaxToolOutputBytes(65_536),
            ),
        ];
        for (variable, raw, expected) in cases {
            let spec = environment_override(variable).unwrap();
            let parsed = spec.parse(raw).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(parsed.field(), spec.field);
        }

        let prompt = environment_override("HARNESS_SYSTEM_PROMPT").unwrap();
        assert_eq!(prompt.parse("").unwrap(), EnvironmentValue::SystemPrompt(String::new()));
    }

    #[test]
    fn environment_values_reject_invalid_numbers_and_limits() {
        let maximum_seconds = (MAX_TOOL_TIMEOUT_SECS + 1).to_string();
        let maximum_bytes = (MAX_TOOL_OUTPUT_BYTES + 1).to_string();
        let cases = [
            ("HARNESS_PROFILE", " "),
            ("HARNESS_PROVIDER", ""),
            ("HARNESS_MODEL", "\t"),
            ("HARNESS_MAX_STEPS", "0"),
            ("HARNESS_MAX_STEPS", "many"),
            ("HARNESS_MAX_OUTPUT_TOKENS", "0"),
            ("HARNESS_TEMPERATURE", "NaN"),
            ("HARNESS_TEMPERATURE", "-0.1"),
            ("HARNESS_TEMPERATURE", "2.1"),
            ("HARNESS_TOOL_TIMEOUT_SECS", "0"),
            ("HARNESS_TOOL_TIMEOUT_SECS", maximum_seconds.as_str()),
            ("HARNESS_MAX_TOOL_OUTPUT_BYTES", "0"),
            ("HARNESS_MAX_TOOL_OUTPUT_BYTES", maximum_bytes.as_str()),
        ];
        for (variable, raw) in cases {
            let error = environment_override(variable).unwrap().parse(raw).unwrap_err();
            assert!(
                matches!(error, SettingsError::InvalidEnvironmentValue { variable: name, .. } if name == variable),
                "unexpected error for {variable}={raw:?}: {error}"
            );
        }
    }
}
