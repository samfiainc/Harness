use std::fmt;

use chrono::{DateTime, Utc};
use harness_core::{SessionId, ToolCallId};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use sha2::{Digest, Sha256};

const EFFECT_FINGERPRINT_DOMAIN: &[u8] = b"harness.approval.effect.v1\0";

macro_rules! approval_id {
    ($name:ident) => {
        #[derive(
            Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(uuid::Uuid);

        impl $name {
            #[must_use]
            pub fn new() -> Self {
                Self(uuid::Uuid::new_v4())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.simple().fmt(formatter)
            }
        }
    };
}

approval_id!(ApprovalId);
approval_id!(ApprovalAuditId);

/// A SHA-256 digest of the complete, canonical JSON prepared-effect descriptor.
///
/// Object keys are sorted recursively, while array order and scalar representations are
/// preserved. Callers must prepare an effect again after rewriting any part of its descriptor.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct EffectFingerprint([u8; 32]);

impl EffectFingerprint {
    pub fn from_effect(effect: &impl Serialize) -> Result<Self, serde_json::Error> {
        let effect = canonicalize(serde_json::to_value(effect)?);
        let encoded = serde_json::to_vec(&effect)?;
        let mut hasher = Sha256::new();
        hasher.update(EFFECT_FINGERPRINT_DOMAIN);
        hasher.update(encoded);
        Ok(Self(hasher.finalize().into()))
    }

    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for EffectFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl Serialize for EffectFingerprint {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for EffectFingerprint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        if encoded.len() != 64 {
            return Err(D::Error::custom("effect fingerprint must contain 64 hex characters"));
        }
        let mut bytes = [0_u8; 32];
        for (byte, pair) in bytes.iter_mut().zip(encoded.as_bytes().chunks_exact(2)) {
            let high = hex_digit(pair[0]).ok_or_else(|| {
                D::Error::custom("effect fingerprint contains non-hex characters")
            })?;
            let low = hex_digit(pair[1]).ok_or_else(|| {
                D::Error::custom("effect fingerprint contains non-hex characters")
            })?;
            *byte = (high << 4) | low;
        }
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    /// Authorizes one prepared attempt and is consumed atomically on first use.
    OneShot,
    /// Authorizes matching effects in this session until expiry.
    Session,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub id: ApprovalId,
    pub session_id: SessionId,
    /// The prepared tool attempt for which approval was requested.
    pub attempt_id: ToolCallId,
    pub effect: EffectFingerprint,
    pub scope: ApprovalScope,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<DateTime<Utc>>,
}

impl ApprovalRecord {
    #[must_use]
    pub fn new(
        session_id: SessionId,
        attempt_id: ToolCallId,
        effect: EffectFingerprint,
        scope: ApprovalScope,
        expires_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: ApprovalId::new(),
            session_id,
            attempt_id,
            effect,
            scope,
            created_at: Utc::now(),
            expires_at,
            consumed_at: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRejection {
    NoApproval,
    StaleAttempt,
    Expired,
    AlreadyConsumed,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ApprovalDecision {
    Approved(ApprovalRecord),
    Denied(ApprovalRejection),
}

/// A durable record of a grant, successful authorization, or rejected authorization.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalAuditEvent {
    pub id: ApprovalAuditId,
    pub timestamp: DateTime<Utc>,
    pub session_id: SessionId,
    pub attempt_id: ToolCallId,
    pub effect: EffectFingerprint,
    pub kind: ApprovalAuditKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ApprovalAuditKind {
    Granted { approval_id: ApprovalId, scope: ApprovalScope, expires_at: DateTime<Utc> },
    Authorized { approval_id: ApprovalId, scope: ApprovalScope },
    Rejected { reason: ApprovalRejection },
}

const fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn canonicalize(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;

    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonicalize).collect()),
        Value::Object(object) => {
            let mut entries = object.into_iter().collect::<Vec<_>>();
            entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
            let mut canonical = serde_json::Map::with_capacity(entries.len());
            for (key, value) in entries {
                canonical.insert(key, canonicalize(value));
            }
            Value::Object(canonical)
        }
        scalar => scalar,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn fingerprints_canonicalize_objects_without_normalizing_effects() {
        let first = json!({
            "tool": "run_command",
            "effect": {"argv": ["printf", "%s", "hello"], "env": {"A": "1", "B": "2"}}
        });
        let reordered = json!({
            "effect": {"env": {"B": "2", "A": "1"}, "argv": ["printf", "%s", "hello"]},
            "tool": "run_command"
        });
        let fingerprint = EffectFingerprint::from_effect(&first).unwrap();
        assert_eq!(fingerprint, EffectFingerprint::from_effect(&reordered).unwrap());

        let mut changed = reordered.clone();
        changed["effect"]["argv"][2] = json!("goodbye");
        assert_ne!(fingerprint, EffectFingerprint::from_effect(&changed).unwrap());
        changed["effect"]["argv"] = json!(["%s", "printf", "hello"]);
        assert_ne!(fingerprint, EffectFingerprint::from_effect(&changed).unwrap());
        assert_ne!(
            EffectFingerprint::from_effect(&json!({"value": 1})).unwrap(),
            EffectFingerprint::from_effect(&json!({"value": 1.0})).unwrap()
        );
    }

    #[test]
    fn fingerprints_and_audit_events_have_stable_json_representations() {
        let fingerprint = EffectFingerprint::from_effect(&json!({"path": "/workspace/a"})).unwrap();
        let encoded = serde_json::to_string(&fingerprint).unwrap();
        assert_eq!(encoded, format!("\"{fingerprint}\""));
        assert_eq!(encoded.len(), 66);
        assert_eq!(serde_json::from_str::<EffectFingerprint>(&encoded).unwrap(), fingerprint);
        assert!(serde_json::from_str::<EffectFingerprint>("\"not-a-hash\"").is_err());

        let event = ApprovalAuditEvent {
            id: ApprovalAuditId::new(),
            timestamp: Utc::now(),
            session_id: SessionId::new(),
            attempt_id: "call-1".into(),
            effect: fingerprint,
            kind: ApprovalAuditKind::Rejected { reason: ApprovalRejection::StaleAttempt },
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["kind"]["type"], "rejected");
        assert_eq!(json["kind"]["data"]["reason"], "stale_attempt");
        assert_eq!(serde_json::from_value::<ApprovalAuditEvent>(json).unwrap(), event);
    }
}
