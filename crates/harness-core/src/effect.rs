use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};

const FINGERPRINT_DOMAIN: &[u8] = b"harness.prepared-effect.v1\0";

/// A side effect prepared for policy evaluation, before any execution takes place.
///
/// Preparation is responsible for resolving paths and other inputs. Serializing a descriptor does
/// not access the filesystem or network and does not normalize its contents.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum PreparedEffect {
    FileRead(FileReadEffect),
    FileWrite(FileWriteEffect),
    FileDelete(FileDeleteEffect),
    Process(ProcessEffect),
    Network(NetworkEffect),
}

impl PreparedEffect {
    /// Serializes this descriptor to its canonical JSON representation.
    ///
    /// The representation is compact, struct fields have a stable order, and process environment
    /// entries are ordered by name. It is canonical for this descriptor schema, rather than a
    /// general-purpose canonicalization of arbitrary JSON.
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Computes a domain-separated SHA-256 fingerprint of the canonical descriptor.
    ///
    /// The fingerprint identifies the exact serialized effect. It is suitable for correlating
    /// policy decisions and audit records, but is not a signature or proof of authorization.
    pub fn fingerprint(&self) -> Result<EffectFingerprint, serde_json::Error> {
        let canonical = self.canonical_json()?;
        let mut hasher = Sha256::new();
        hasher.update(FINGERPRINT_DOMAIN);
        hasher.update(canonical.as_bytes());
        Ok(EffectFingerprint(hasher.finalize().into()))
    }
}

/// A SHA-256 digest identifying a prepared effect.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct EffectFingerprint([u8; 32]);

impl EffectFingerprint {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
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

impl FromStr for EffectFingerprint {
    type Err = ParseEffectFingerprintError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 64 {
            return Err(ParseEffectFingerprintError);
        }

        let mut digest = [0; 32];
        for (index, byte) in digest.iter_mut().enumerate() {
            let high = decode_hex(value.as_bytes()[index * 2])?;
            let low = decode_hex(value.as_bytes()[index * 2 + 1])?;
            *byte = high << 4 | low;
        }
        Ok(Self(digest))
    }
}

fn decode_hex(value: u8) -> Result<u8, ParseEffectFingerprintError> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        b'A'..=b'F' => Ok(value - b'A' + 10),
        _ => Err(ParseEffectFingerprintError),
    }
}

impl Serialize for EffectFingerprint {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for EffectFingerprint {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParseEffectFingerprintError;

impl fmt::Display for ParseEffectFingerprintError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("effect fingerprint must contain exactly 64 hexadecimal characters")
    }
}

impl std::error::Error for ParseEffectFingerprintError {}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct FileReadEffect {
    pub path: PathBuf,
}

impl FileReadEffect {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct FileWriteEffect {
    pub path: PathBuf,
    pub mode: FileWriteMode,
}

impl FileWriteEffect {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, mode: FileWriteMode) -> Self {
        Self { path: path.into(), mode }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileWriteMode {
    CreateOrTruncate,
    Append,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct FileDeleteEffect {
    pub path: PathBuf,
}

impl FileDeleteEffect {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

/// A direct process invocation, without shell interpretation.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct ProcessEffect {
    /// The executable followed by its arguments. Argument order is significant.
    pub argv: Vec<String>,
    /// Environment changes to apply to the inherited environment. `None` removes a variable.
    /// A sorted map makes the serialized descriptor independent of preparation traversal order.
    pub env: BTreeMap<String, Option<String>>,
    /// The resolved working directory for the process.
    pub cwd: PathBuf,
}

impl ProcessEffect {
    #[must_use]
    pub fn new(argv: Vec<String>, cwd: impl Into<PathBuf>) -> Self {
        Self { argv, env: BTreeMap::new(), cwd: cwd.into() }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct NetworkEffect {
    pub destination: NetworkDestination,
}

/// A resolved remote endpoint. Host names and addresses are stored without a port suffix, so IPv6
/// addresses remain unambiguous.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct NetworkDestination {
    pub protocol: NetworkProtocol,
    pub host: String,
    pub port: u16,
}

impl NetworkDestination {
    #[must_use]
    pub fn new(protocol: NetworkProtocol, host: impl Into<String>, port: u16) -> Self {
        Self { protocol, host: host.into(), port }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkProtocol {
    Tcp,
    Udp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_effects_have_explicit_tagged_json() {
        let read = PreparedEffect::FileRead(FileReadEffect::new("/workspace/input.txt"));
        assert_eq!(
            read.canonical_json().unwrap(),
            r#"{"type":"file_read","data":{"path":"/workspace/input.txt"}}"#
        );

        let write = PreparedEffect::FileWrite(FileWriteEffect::new(
            "/workspace/output.txt",
            FileWriteMode::CreateOrTruncate,
        ));
        assert_eq!(
            write.canonical_json().unwrap(),
            r#"{"type":"file_write","data":{"path":"/workspace/output.txt","mode":"create_or_truncate"}}"#
        );

        let append = PreparedEffect::FileWrite(FileWriteEffect::new(
            "/workspace/output.txt",
            FileWriteMode::Append,
        ));
        assert!(append.canonical_json().unwrap().contains(r#""mode":"append""#));

        let delete = PreparedEffect::FileDelete(FileDeleteEffect::new("/workspace/old.txt"));
        assert_eq!(
            delete.canonical_json().unwrap(),
            r#"{"type":"file_delete","data":{"path":"/workspace/old.txt"}}"#
        );
    }

    #[test]
    fn process_json_preserves_argv_and_sorts_environment_changes() {
        let mut env = BTreeMap::new();
        env.insert("ZED".into(), Some("last".into()));
        env.insert("ALPHA".into(), Some("first".into()));
        env.insert("REMOVED".into(), None);
        let effect = PreparedEffect::Process(ProcessEffect {
            argv: vec!["git".into(), "commit".into(), "-m".into(), "a message".into()],
            env,
            cwd: "/workspace".into(),
        });

        assert_eq!(
            effect.canonical_json().unwrap(),
            r#"{"type":"process","data":{"argv":["git","commit","-m","a message"],"env":{"ALPHA":"first","REMOVED":null,"ZED":"last"},"cwd":"/workspace"}}"#
        );
    }

    #[test]
    fn network_json_keeps_host_and_port_separate() {
        let effect = PreparedEffect::Network(NetworkEffect {
            destination: NetworkDestination::new(NetworkProtocol::Tcp, "2001:db8::1", 443),
        });

        assert_eq!(
            effect.canonical_json().unwrap(),
            r#"{"type":"network","data":{"destination":{"protocol":"tcp","host":"2001:db8::1","port":443}}}"#
        );
    }

    #[test]
    fn canonical_json_round_trips_every_effect_kind() {
        let effects = vec![
            PreparedEffect::FileRead(FileReadEffect::new("input")),
            PreparedEffect::FileWrite(FileWriteEffect::new(
                "output",
                FileWriteMode::CreateOrTruncate,
            )),
            PreparedEffect::FileDelete(FileDeleteEffect::new("old")),
            PreparedEffect::Process(ProcessEffect::new(
                vec!["printf".into(), "hello".into()],
                "/workspace",
            )),
            PreparedEffect::Network(NetworkEffect {
                destination: NetworkDestination::new(NetworkProtocol::Udp, "localhost", 53),
            }),
        ];

        for effect in effects {
            let json = effect.canonical_json().unwrap();
            let decoded: PreparedEffect = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, effect);
            assert_eq!(decoded.canonical_json().unwrap(), json);
        }
    }

    #[test]
    fn fingerprint_has_a_stable_domain_separated_test_vector() {
        let effect = PreparedEffect::FileRead(FileReadEffect::new("/workspace/input.txt"));

        assert_eq!(
            effect.fingerprint().unwrap().to_string(),
            "f1a564b469822d278521e6f6a44f653e8df79ae9154b4cb345dd2ed662ea0b78"
        );
    }

    #[test]
    fn fingerprint_changes_with_security_relevant_fields() {
        let path = "/workspace/file";
        let read = PreparedEffect::FileRead(FileReadEffect::new(path));
        let write =
            PreparedEffect::FileWrite(FileWriteEffect::new(path, FileWriteMode::CreateOrTruncate));
        let append = PreparedEffect::FileWrite(FileWriteEffect::new(path, FileWriteMode::Append));
        assert_ne!(read.fingerprint().unwrap(), write.fingerprint().unwrap());
        assert_ne!(write.fingerprint().unwrap(), append.fingerprint().unwrap());

        let process = PreparedEffect::Process(ProcessEffect::new(
            vec!["tool".into(), "argument".into()],
            "/workspace",
        ));
        let other_arg = PreparedEffect::Process(ProcessEffect::new(
            vec!["tool".into(), "other".into()],
            "/workspace",
        ));
        let other_cwd = PreparedEffect::Process(ProcessEffect::new(
            vec!["tool".into(), "argument".into()],
            "/elsewhere",
        ));
        let mut env = BTreeMap::new();
        env.insert("KEY".into(), Some("value".into()));
        let other_env = PreparedEffect::Process(ProcessEffect {
            argv: vec!["tool".into(), "argument".into()],
            env,
            cwd: "/workspace".into(),
        });
        assert_ne!(process.fingerprint().unwrap(), other_arg.fingerprint().unwrap());
        assert_ne!(process.fingerprint().unwrap(), other_cwd.fingerprint().unwrap());
        assert_ne!(process.fingerprint().unwrap(), other_env.fingerprint().unwrap());

        let tcp = PreparedEffect::Network(NetworkEffect {
            destination: NetworkDestination::new(NetworkProtocol::Tcp, "example.com", 443),
        });
        let udp = PreparedEffect::Network(NetworkEffect {
            destination: NetworkDestination::new(NetworkProtocol::Udp, "example.com", 443),
        });
        let other_port = PreparedEffect::Network(NetworkEffect {
            destination: NetworkDestination::new(NetworkProtocol::Tcp, "example.com", 80),
        });
        assert_ne!(tcp.fingerprint().unwrap(), udp.fingerprint().unwrap());
        assert_ne!(tcp.fingerprint().unwrap(), other_port.fingerprint().unwrap());
    }

    #[test]
    fn fingerprint_uses_sorted_environment_entries() {
        let mut first = BTreeMap::new();
        first.insert("ZED".into(), Some("last".into()));
        first.insert("ALPHA".into(), None);
        let mut second = BTreeMap::new();
        second.insert("ALPHA".into(), None);
        second.insert("ZED".into(), Some("last".into()));
        let first = PreparedEffect::Process(ProcessEffect {
            argv: vec!["env".into()],
            env: first,
            cwd: "/workspace".into(),
        });
        let second = PreparedEffect::Process(ProcessEffect {
            argv: vec!["env".into()],
            env: second,
            cwd: "/workspace".into(),
        });

        assert_eq!(first.canonical_json().unwrap(), second.canonical_json().unwrap());
        assert_eq!(first.fingerprint().unwrap(), second.fingerprint().unwrap());
    }

    #[test]
    fn fingerprint_display_parsing_and_json_round_trip() {
        let effect = PreparedEffect::FileDelete(FileDeleteEffect::new("/workspace/old.txt"));
        let fingerprint = effect.fingerprint().unwrap();
        let encoded = fingerprint.to_string();

        assert_eq!(encoded.parse::<EffectFingerprint>().unwrap(), fingerprint);
        assert_eq!(encoded.to_uppercase().parse::<EffectFingerprint>().unwrap(), fingerprint);
        assert_eq!(fingerprint.as_bytes().len(), 32);
        let json = serde_json::to_string(&fingerprint).unwrap();
        assert_eq!(json, format!(r#""{encoded}""#));
        assert_eq!(serde_json::from_str::<EffectFingerprint>(&json).unwrap(), fingerprint);
        assert!("not-a-fingerprint".parse::<EffectFingerprint>().is_err());
        assert!(
            serde_json::from_str::<EffectFingerprint>(&format!(r#""{}g""#, &encoded[..63]))
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_fail_instead_of_being_lossily_canonicalized() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
        let effect = PreparedEffect::FileRead(FileReadEffect::new(path));
        assert!(effect.canonical_json().is_err());
        assert!(effect.fingerprint().is_err());
    }
}
