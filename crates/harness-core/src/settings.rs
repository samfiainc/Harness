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
}
