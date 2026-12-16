use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

const MAX_SLUG_LEN: usize = 64;
const MIN_HEX_LEN: usize = 7;
const MAX_HEX_LEN: usize = 40;

fn validate_slug(kind: &'static str, raw: &str) -> Result<String, CoreError> {
    if raw.is_empty() || raw.len() > MAX_SLUG_LEN {
        return Err(CoreError::InvalidIdentifier {
            kind,
            value: raw.to_owned(),
            reason: "must be 1..=64 ASCII characters",
        });
    }
    if raw.contains("..") {
        return Err(CoreError::InvalidIdentifier {
            kind,
            value: raw.to_owned(),
            reason: "must not contain '..'",
        });
    }
    let bytes = raw.as_bytes();
    if !matches!(bytes.first(), Some(b'a'..=b'z' | b'0'..=b'9')) {
        return Err(CoreError::InvalidIdentifier {
            kind,
            value: raw.to_owned(),
            reason: "must start with lowercase ASCII alphanumeric",
        });
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(CoreError::InvalidIdentifier {
            kind,
            value: raw.to_owned(),
            reason: "may only contain lowercase ASCII [a-z0-9_-]",
        });
    }
    Ok(raw.to_owned())
}

fn validate_hex(kind: &'static str, raw: &str) -> Result<String, CoreError> {
    if !(MIN_HEX_LEN..=MAX_HEX_LEN).contains(&raw.len()) {
        return Err(CoreError::InvalidIdentifier {
            kind,
            value: raw.to_owned(),
            reason: "must be 7..=40 lowercase hex characters",
        });
    }
    if !raw
        .as_bytes()
        .iter()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(CoreError::InvalidIdentifier {
            kind,
            value: raw.to_owned(),
            reason: "must contain only lowercase hex [0-9a-f]",
        });
    }
    Ok(raw.to_owned())
}

macro_rules! define_slug_id {
    ($name:ident, $kind:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn parse(raw: &str) -> Result<Self, CoreError> {
                validate_slug($kind, raw).map(Self)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = CoreError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(&value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

macro_rules! define_hex_id {
    ($name:ident, $kind:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn parse(raw: &str) -> Result<Self, CoreError> {
                validate_hex($kind, raw).map(Self)
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = CoreError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::parse(&value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

define_slug_id!(RepoId, "repo_id", "Validated repository identifier.");
define_slug_id!(RunId, "run_id", "Validated run identifier.");
define_slug_id!(TicketId, "ticket_id", "Validated ticket identifier.");
define_slug_id!(
    MemberName,
    "member_name",
    "Validated swarm member identifier."
);
define_slug_id!(SpecId, "spec_id", "Validated specification identifier.");
define_slug_id!(
    DecisionCardId,
    "decision_card_id",
    "Validated owner decision card identifier."
);

define_hex_id!(
    CommitSha,
    "commit_sha",
    "Validated lowercase git commit SHA."
);
define_hex_id!(TreeOid, "tree_oid", "Validated lowercase git tree OID.");

impl MemberName {
    pub fn coordinator() -> Self {
        Self("coordinator".to_owned())
    }

    pub fn is_coordinator(&self) -> bool {
        self.0 == "coordinator"
    }
}
