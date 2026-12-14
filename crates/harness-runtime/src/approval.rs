use std::{
    collections::HashSet,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use harness_core::{SessionId, ToolCallId};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::{fs, io::AsyncWriteExt, sync::Mutex};

const EFFECT_FINGERPRINT_DOMAIN: &[u8] = b"harness.approval.effect.v1\0";
const APPROVAL_STATE_FILE: &str = "approvals.json";
const APPROVAL_STATE_VERSION: u32 = 1;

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
        let (pairs, _) = encoded.as_bytes().as_chunks::<2>();
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            let high = hex_digit(*high).ok_or_else(|| {
                D::Error::custom("effect fingerprint contains non-hex characters")
            })?;
            let low = hex_digit(*low).ok_or_else(|| {
                D::Error::custom("effect fingerprint contains non-hex characters")
            })?;
            *byte = (high << 4) | low;
        }
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Error)]
pub enum ApprovalError {
    #[error("approval storage I/O failed for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("approval storage serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("unsupported approval storage version: {0}")]
    UnsupportedVersion(u32),
    #[error("invalid approval storage: {0}")]
    InvalidState(String),
    #[error("approval {0} must expire after both its creation and grant time")]
    InvalidExpiry(ApprovalId),
    #[error(
        "approval already exists for session {session_id}, attempt {attempt_id}, effect {effect}, scope {scope:?}"
    )]
    DuplicateApproval {
        session_id: SessionId,
        attempt_id: ToolCallId,
        effect: EffectFingerprint,
        scope: ApprovalScope,
    },
}

impl ApprovalError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}

/// Atomically persisted approval records and their audit trail.
///
/// Clones share a mutation lock, making one-shot consumption safe across concurrent tasks. All
/// record changes and their corresponding audit events are committed in the same snapshot.
#[derive(Clone, Debug)]
pub struct ApprovalStore {
    inner: Arc<ApprovalStoreInner>,
}

#[derive(Debug)]
struct ApprovalStoreInner {
    path: PathBuf,
    mutations: Mutex<()>,
}

impl ApprovalStore {
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self, ApprovalError> {
        let root = root.into();
        fs::create_dir_all(&root).await.map_err(|error| ApprovalError::io(&root, error))?;
        let path = root.join(APPROVAL_STATE_FILE);
        read_state(&path).await?;
        Ok(Self { inner: Arc::new(ApprovalStoreInner { path, mutations: Mutex::new(()) }) })
    }

    /// Durably grants a new approval. Reusing a session/attempt/effect/scope key is rejected so
    /// that a new grant cannot reset a consumed one-shot record.
    pub async fn grant(&self, record: ApprovalRecord) -> Result<ApprovalRecord, ApprovalError> {
        self.grant_at(record, Utc::now()).await
    }

    /// Authorizes an exact effect and consumes a one-shot grant, if that is the grant selected.
    /// Denials are audit-persisted and returned as decisions rather than storage errors.
    pub async fn authorize(
        &self,
        session_id: SessionId,
        attempt_id: ToolCallId,
        effect: EffectFingerprint,
    ) -> Result<ApprovalDecision, ApprovalError> {
        self.authorize_at(session_id, attempt_id, effect, Utc::now()).await
    }

    pub async fn records(&self) -> Result<Vec<ApprovalRecord>, ApprovalError> {
        let _guard = self.inner.mutations.lock().await;
        let mut records = read_state(&self.inner.path).await?.records;
        records.sort_by_key(|record| (record.created_at, record.id));
        Ok(records)
    }

    pub async fn audit_events(&self) -> Result<Vec<ApprovalAuditEvent>, ApprovalError> {
        let _guard = self.inner.mutations.lock().await;
        Ok(read_state(&self.inner.path).await?.audit_events)
    }

    async fn grant_at(
        &self,
        record: ApprovalRecord,
        now: DateTime<Utc>,
    ) -> Result<ApprovalRecord, ApprovalError> {
        let _guard = self.inner.mutations.lock().await;
        let mut state = read_state(&self.inner.path).await?;
        validate_record(&record, now)?;
        ensure_unique_grant(&state.records, &record)?;
        let event = audit_event(
            &record.session_id,
            &record.attempt_id,
            record.effect,
            now,
            ApprovalAuditKind::Granted {
                approval_id: record.id,
                scope: record.scope,
                expires_at: record.expires_at,
            },
        );
        state.records.push(record.clone());
        state.audit_events.push(event);
        write_state(&self.inner.path, &state).await?;
        Ok(record)
    }

    async fn authorize_at(
        &self,
        session_id: SessionId,
        attempt_id: ToolCallId,
        effect: EffectFingerprint,
        now: DateTime<Utc>,
    ) -> Result<ApprovalDecision, ApprovalError> {
        let _guard = self.inner.mutations.lock().await;
        let mut state = read_state(&self.inner.path).await?;
        let authorization =
            find_authorization(&state.records, session_id, &attempt_id, effect, now);
        let (decision, audit_kind) = match authorization {
            Ok(index) => {
                if state.records[index].scope == ApprovalScope::OneShot {
                    state.records[index].consumed_at = Some(now);
                }
                let record = state.records[index].clone();
                (
                    ApprovalDecision::Approved(record.clone()),
                    ApprovalAuditKind::Authorized { approval_id: record.id, scope: record.scope },
                )
            }
            Err(reason) => {
                (ApprovalDecision::Denied(reason), ApprovalAuditKind::Rejected { reason })
            }
        };
        state.audit_events.push(audit_event(&session_id, &attempt_id, effect, now, audit_kind));
        write_state(&self.inner.path, &state).await?;
        Ok(decision)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ApprovalState {
    version: u32,
    records: Vec<ApprovalRecord>,
    audit_events: Vec<ApprovalAuditEvent>,
}

impl Default for ApprovalState {
    fn default() -> Self {
        Self { version: APPROVAL_STATE_VERSION, records: Vec::new(), audit_events: Vec::new() }
    }
}

fn validate_record(
    record: &ApprovalRecord,
    granted_at: DateTime<Utc>,
) -> Result<(), ApprovalError> {
    if record.expires_at <= record.created_at || record.expires_at <= granted_at {
        return Err(ApprovalError::InvalidExpiry(record.id));
    }
    if record.scope == ApprovalScope::Session && record.consumed_at.is_some() {
        return Err(ApprovalError::InvalidState(format!(
            "session approval {} has a consumption timestamp",
            record.id
        )));
    }
    if record.consumed_at.is_some_and(|consumed_at| consumed_at < record.created_at) {
        return Err(ApprovalError::InvalidState(format!(
            "approval {} was consumed before it was created",
            record.id
        )));
    }
    Ok(())
}

fn ensure_unique_grant(
    records: &[ApprovalRecord],
    candidate: &ApprovalRecord,
) -> Result<(), ApprovalError> {
    if records.iter().any(|record| {
        record.id == candidate.id
            || (record.session_id == candidate.session_id
                && record.attempt_id == candidate.attempt_id
                && record.effect == candidate.effect
                && record.scope == candidate.scope)
    }) {
        return Err(ApprovalError::DuplicateApproval {
            session_id: candidate.session_id,
            attempt_id: candidate.attempt_id.clone(),
            effect: candidate.effect,
            scope: candidate.scope,
        });
    }
    Ok(())
}

fn validate_state(state: &ApprovalState) -> Result<(), ApprovalError> {
    if state.version != APPROVAL_STATE_VERSION {
        return Err(ApprovalError::UnsupportedVersion(state.version));
    }
    let mut ids = HashSet::with_capacity(state.records.len());
    let mut keys = HashSet::with_capacity(state.records.len());
    for record in &state.records {
        // Validation at this boundary uses the creation time so expired records remain loadable.
        validate_record(record, record.created_at)?;
        if !ids.insert(record.id)
            || !keys.insert((
                record.session_id,
                record.attempt_id.clone(),
                record.effect,
                record.scope,
            ))
        {
            return Err(ApprovalError::InvalidState(format!(
                "duplicate approval record {}",
                record.id
            )));
        }
    }
    Ok(())
}

fn find_authorization(
    records: &[ApprovalRecord],
    session_id: SessionId,
    attempt_id: &ToolCallId,
    effect: EffectFingerprint,
    now: DateTime<Utc>,
) -> Result<usize, ApprovalRejection> {
    let matches =
        |record: &&ApprovalRecord| record.session_id == session_id && record.effect == effect;

    // A session grant deliberately permits repeated and later attempts, so it takes precedence
    // over any consumed one-shot grant for the same effect.
    if let Some((index, _)) = records
        .iter()
        .enumerate()
        .filter(|(_, record)| matches(record))
        .filter(|(_, record)| record.scope == ApprovalScope::Session && record.expires_at > now)
        .max_by_key(|(_, record)| (record.created_at, record.id))
    {
        return Ok(index);
    }

    let exact_attempt = records
        .iter()
        .enumerate()
        .filter(|(_, record)| matches(record))
        .filter(|(_, record)| {
            record.scope == ApprovalScope::OneShot && record.attempt_id == *attempt_id
        })
        .collect::<Vec<_>>();
    if exact_attempt.iter().any(|(_, record)| record.consumed_at.is_some()) {
        return Err(ApprovalRejection::AlreadyConsumed);
    }
    if let Some((index, record)) =
        exact_attempt.into_iter().max_by_key(|(_, record)| (record.created_at, record.id))
    {
        return if record.expires_at <= now { Err(ApprovalRejection::Expired) } else { Ok(index) };
    }

    if records.iter().filter(matches).any(|record| {
        record.scope == ApprovalScope::OneShot
            && record.consumed_at.is_none()
            && record.expires_at > now
    }) {
        return Err(ApprovalRejection::StaleAttempt);
    }
    if records.iter().filter(matches).any(|record| record.expires_at <= now) {
        return Err(ApprovalRejection::Expired);
    }
    if records.iter().filter(matches).any(|record| record.consumed_at.is_some()) {
        return Err(ApprovalRejection::StaleAttempt);
    }
    Err(ApprovalRejection::NoApproval)
}

fn audit_event(
    session_id: &SessionId,
    attempt_id: &ToolCallId,
    effect: EffectFingerprint,
    timestamp: DateTime<Utc>,
    kind: ApprovalAuditKind,
) -> ApprovalAuditEvent {
    ApprovalAuditEvent {
        id: ApprovalAuditId::new(),
        timestamp,
        session_id: *session_id,
        attempt_id: attempt_id.clone(),
        effect,
        kind,
    }
}

async fn read_state(path: &Path) -> Result<ApprovalState, ApprovalError> {
    let bytes = match fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ApprovalState::default());
        }
        Err(error) => return Err(ApprovalError::io(path, error)),
    };
    let state = serde_json::from_slice(&bytes)?;
    validate_state(&state)?;
    Ok(state)
}

async fn write_state(path: &Path, state: &ApprovalState) -> Result<(), ApprovalError> {
    validate_state(state)?;
    let mut encoded = serde_json::to_vec_pretty(state)?;
    encoded.push(b'\n');
    atomic_write(path, &encoded).await
}

async fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), ApprovalError> {
    let parent = path.parent().ok_or_else(|| {
        ApprovalError::InvalidState("approval snapshot has no parent directory".into())
    })?;
    fs::create_dir_all(parent).await.map_err(|error| ApprovalError::io(parent, error))?;
    let temporary =
        parent.join(format!(".{APPROVAL_STATE_FILE}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = async {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .await
            .map_err(|error| ApprovalError::io(&temporary, error))?;
        file.write_all(contents).await.map_err(|error| ApprovalError::io(&temporary, error))?;
        file.sync_all().await.map_err(|error| ApprovalError::io(&temporary, error))?;
        drop(file);
        harness_core::replace_file(&temporary, path)
            .map_err(|error| ApprovalError::io(path, error))?;
        sync_parent(parent).await
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result
}

#[cfg(unix)]
async fn sync_parent(parent: &Path) -> Result<(), ApprovalError> {
    let directory =
        fs::File::open(parent).await.map_err(|error| ApprovalError::io(parent, error))?;
    directory.sync_all().await.map_err(|error| ApprovalError::io(parent, error))
}

#[cfg(not(unix))]
async fn sync_parent(_parent: &Path) -> Result<(), ApprovalError> {
    Ok(())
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

    fn effect() -> EffectFingerprint {
        EffectFingerprint::from_effect(&json!({
            "tool": "write_file",
            "path": "/workspace/result.txt",
            "contents": "exact contents"
        }))
        .unwrap()
    }

    fn record(
        session_id: SessionId,
        attempt_id: &str,
        effect: EffectFingerprint,
        scope: ApprovalScope,
    ) -> ApprovalRecord {
        ApprovalRecord::new(
            session_id,
            attempt_id.into(),
            effect,
            scope,
            Utc::now() + chrono::Duration::hours(1),
        )
    }

    #[tokio::test]
    async fn one_shot_grants_are_durable_and_cannot_be_replayed_or_reused() {
        let temp = tempfile::tempdir().unwrap();
        let store = ApprovalStore::open(temp.path()).await.unwrap();
        let session_id = SessionId::new();
        let effect = effect();
        let grant = record(session_id, "call-original", effect, ApprovalScope::OneShot);
        let now = grant.created_at;
        store.grant_at(grant.clone(), now).await.unwrap();

        let stale = store.authorize_at(session_id, "call-stale".into(), effect, now).await.unwrap();
        assert_eq!(stale, ApprovalDecision::Denied(ApprovalRejection::StaleAttempt));
        assert_eq!(store.records().await.unwrap()[0].consumed_at, None);

        let reopened = ApprovalStore::open(temp.path()).await.unwrap();
        let approved =
            reopened.authorize_at(session_id, "call-original".into(), effect, now).await.unwrap();
        let ApprovalDecision::Approved(consumed) = approved else {
            panic!("original attempt should be approved");
        };
        assert_eq!(consumed.id, grant.id);
        assert_eq!(consumed.consumed_at, Some(now));

        let replayed =
            reopened.authorize_at(session_id, "call-original".into(), effect, now).await.unwrap();
        assert_eq!(replayed, ApprovalDecision::Denied(ApprovalRejection::AlreadyConsumed));
        assert!(matches!(
            reopened.grant_at(grant, now).await,
            Err(ApprovalError::DuplicateApproval { .. })
        ));

        let reopened = ApprovalStore::open(temp.path()).await.unwrap();
        assert_eq!(reopened.records().await.unwrap(), vec![consumed]);
        let audit = reopened.audit_events().await.unwrap();
        assert_eq!(audit.len(), 4);
        assert!(matches!(audit[0].kind, ApprovalAuditKind::Granted { .. }));
        assert_eq!(
            audit[1].kind,
            ApprovalAuditKind::Rejected { reason: ApprovalRejection::StaleAttempt }
        );
        assert!(matches!(audit[2].kind, ApprovalAuditKind::Authorized { .. }));
        assert_eq!(
            audit[3].kind,
            ApprovalAuditKind::Rejected { reason: ApprovalRejection::AlreadyConsumed }
        );
    }

    #[tokio::test]
    async fn session_grants_allow_new_attempts_but_not_other_sessions_or_effects() {
        let temp = tempfile::tempdir().unwrap();
        let store = ApprovalStore::open(temp.path()).await.unwrap();
        let session_id = SessionId::new();
        let effect = effect();
        let grant = record(session_id, "call-request", effect, ApprovalScope::Session);
        let now = grant.created_at;
        store.grant_at(grant.clone(), now).await.unwrap();

        for attempt in ["call-request", "call-next", "call-final"] {
            let decision =
                store.authorize_at(session_id, attempt.into(), effect, now).await.unwrap();
            let ApprovalDecision::Approved(authorized) = decision else {
                panic!("session grant should authorize {attempt}");
            };
            assert_eq!(authorized.id, grant.id);
            assert_eq!(authorized.consumed_at, None);
        }
        assert_eq!(
            store.authorize_at(SessionId::new(), "call-other".into(), effect, now).await.unwrap(),
            ApprovalDecision::Denied(ApprovalRejection::NoApproval)
        );
        assert_eq!(
            store
                .authorize_at(
                    session_id,
                    "call-other".into(),
                    EffectFingerprint::from_bytes([7; 32]),
                    now
                )
                .await
                .unwrap(),
            ApprovalDecision::Denied(ApprovalRejection::NoApproval)
        );
    }

    #[tokio::test]
    async fn expiry_is_an_inclusive_boundary_for_both_scopes() {
        let temp = tempfile::tempdir().unwrap();
        let store = ApprovalStore::open(temp.path()).await.unwrap();
        let session_id = SessionId::new();
        let effect = effect();

        for scope in [ApprovalScope::OneShot, ApprovalScope::Session] {
            let mut grant = record(session_id, "call-expiry", effect, scope);
            grant.expires_at = grant.created_at + chrono::Duration::seconds(1);
            let created_at = grant.created_at;
            let expires_at = grant.expires_at;
            store.grant_at(grant, created_at).await.unwrap();
            assert_eq!(
                store
                    .authorize_at(session_id, "call-expiry".into(), effect, expires_at)
                    .await
                    .unwrap(),
                ApprovalDecision::Denied(ApprovalRejection::Expired)
            );
        }

        let mut expired = record(session_id, "call-late", effect, ApprovalScope::OneShot);
        expired.expires_at = expired.created_at;
        assert!(matches!(store.grant(expired).await, Err(ApprovalError::InvalidExpiry(_))));
    }

    #[tokio::test]
    async fn concurrent_one_shot_authorization_has_exactly_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let store = ApprovalStore::open(temp.path()).await.unwrap();
        let session_id = SessionId::new();
        let effect = effect();
        let grant = record(session_id, "call-race", effect, ApprovalScope::OneShot);
        let now = grant.created_at;
        store.grant_at(grant, now).await.unwrap();

        let decisions =
            futures::future::join_all((0..12).map(|_| {
                let store = store.clone();
                async move {
                    store.authorize_at(session_id, "call-race".into(), effect, now).await.unwrap()
                }
            }))
            .await;
        assert_eq!(
            decisions
                .iter()
                .filter(|decision| matches!(decision, ApprovalDecision::Approved(_)))
                .count(),
            1
        );
        assert_eq!(
            decisions
                .iter()
                .filter(|decision| {
                    **decision == ApprovalDecision::Denied(ApprovalRejection::AlreadyConsumed)
                })
                .count(),
            11
        );

        let audit = store.audit_events().await.unwrap();
        assert_eq!(
            audit
                .iter()
                .filter(|event| matches!(event.kind, ApprovalAuditKind::Authorized { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn snapshots_are_complete_json_and_leave_no_temporary_files() {
        let temp = tempfile::tempdir().unwrap();
        let store = ApprovalStore::open(temp.path()).await.unwrap();
        let session_id = SessionId::new();
        let effect = effect();
        let grant = record(session_id, "call-atomic", effect, ApprovalScope::OneShot);
        let now = grant.created_at;
        store.grant_at(grant, now).await.unwrap();
        store.authorize_at(session_id, "call-atomic".into(), effect, now).await.unwrap();

        let snapshot = std::fs::read(temp.path().join(APPROVAL_STATE_FILE)).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&snapshot).unwrap();
        assert_eq!(json["version"], APPROVAL_STATE_VERSION);
        assert_eq!(json["records"].as_array().unwrap().len(), 1);
        assert_eq!(json["audit_events"].as_array().unwrap().len(), 2);
        let entries =
            std::fs::read_dir(temp.path()).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name(), APPROVAL_STATE_FILE);
    }

    #[tokio::test]
    async fn corrupt_or_unknown_snapshots_are_not_silently_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(APPROVAL_STATE_FILE);
        std::fs::write(&path, r#"{"version":2,"records":[],"audit_events":[]}"#).unwrap();
        assert!(matches!(
            ApprovalStore::open(temp.path()).await,
            Err(ApprovalError::UnsupportedVersion(2))
        ));

        std::fs::write(&path, "not json").unwrap();
        assert!(matches!(
            ApprovalStore::open(temp.path()).await,
            Err(ApprovalError::Serialization(_))
        ));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "not json");
    }
}
