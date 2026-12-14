use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! uuid_id {
    ($name:ident, $prefix:literal) => {
        #[doc = concat!("A strongly typed ", stringify!($name), ".")]
        #[derive(
            Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            #[must_use]
            pub const fn nil() -> Self {
                Self(Uuid::nil())
            }

            #[must_use]
            pub const fn into_uuid(self) -> Uuid {
                self.0
            }

            #[must_use]
            pub fn short(self) -> String {
                self.0.simple().to_string()[..8].to_owned()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "{}_{}", $prefix, self.0.simple())
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let value = value.strip_prefix(concat!($prefix, "_")).unwrap_or(value);
                Uuid::parse_str(value).map(Self)
            }
        }
    };
}

uuid_id!(SessionId, "ses");
uuid_id!(MessageId, "msg");
uuid_id!(RunId, "run");
uuid_id!(EventId, "evt");
uuid_id!(TaskId, "task");

/// A provider-assigned identifier linking a tool invocation to its result.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolCallId(pub String);

impl ToolCallId {
    #[must_use]
    pub fn new() -> Self {
        Self(format!("call_{}", Uuid::new_v4().simple()))
    }
}

impl Default for ToolCallId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ToolCallId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<String> for ToolCallId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ToolCallId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_have_stable_prefixed_display_and_round_trip() {
        let id = SessionId::new();
        let displayed = id.to_string();
        assert!(displayed.starts_with("ses_"));
        assert_eq!(displayed.parse::<SessionId>().unwrap(), id);
        assert_eq!(id.to_string().parse::<SessionId>().unwrap(), id);
    }

    #[test]
    fn ids_are_transparent_in_json() {
        let id = RunId::new();
        let encoded = serde_json::to_string(&id).unwrap();
        assert!(encoded.starts_with('"'));
        assert!(!encoded.contains("run_"));
        assert_eq!(serde_json::from_str::<RunId>(&encoded).unwrap(), id);
    }
}
