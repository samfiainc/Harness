use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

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
}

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
}
