//! Validated identifier newtypes for the circuit netlist schema.

use std::fmt;
use std::str::FromStr;

use serde::Serialize;
use serde::de::{self, Deserialize, Deserializer};

const MAX_ID_LEN: usize = 64;

/// Error returned when an identifier does not match its schema pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidId {
    kind: &'static str,
    value: String,
}

impl fmt::Display for InvalidId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid {} {:?}", self.kind, self.value)
    }
}

impl std::error::Error for InvalidId {}

/// Netlist document identifier matching `[a-z0-9][a-z0-9-]{0,63}`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct NetlistId(String);

impl NetlistId {
    /// Validates and wraps a netlist identifier.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidId> {
        let value = value.into();
        if is_valid_netlist_id(&value) {
            Ok(Self(value))
        } else {
            Err(InvalidId {
                kind: "netlist id",
                value,
            })
        }
    }

    /// Returns the identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NetlistId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for NetlistId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for NetlistId {
    type Err = InvalidId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for NetlistId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(de::Error::custom)
    }
}

fn is_valid_netlist_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ID_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Element identifier (component, net, probe, or MCU) matching
/// `[A-Za-z_][A-Za-z0-9_.-]{0,63}`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ElementId(String);

impl ElementId {
    /// Validates and wraps an element identifier.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidId> {
        let value = value.into();
        if is_valid_element_id(&value) {
            Ok(Self(value))
        } else {
            Err(InvalidId {
                kind: "element id",
                value,
            })
        }
    }

    /// Returns the identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ElementId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ElementId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for ElementId {
    type Err = InvalidId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for ElementId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(de::Error::custom)
    }
}

fn is_valid_element_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ID_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::{ElementId, NetlistId};

    #[test]
    fn accepts_schema_id_patterns() {
        assert!(NetlistId::new("rc-oscilloscope-lab").is_ok());
        assert!(NetlistId::new("a").is_ok());
        assert!(NetlistId::new("0-9a-z").is_ok());
        assert!(ElementId::new("R1").is_ok());
        assert!(ElementId::new("_pad.1-a").is_ok());
        assert!(ElementId::new("a").is_ok());
    }

    #[test]
    fn rejects_ids_outside_schema_patterns() {
        assert!(NetlistId::new("").is_err());
        assert!(NetlistId::new("Upper").is_err());
        assert!(NetlistId::new("-leading").is_err());
        assert!(NetlistId::new("has space").is_err());
        assert!(NetlistId::new("a".repeat(65)).is_err());
        assert!(ElementId::new("").is_err());
        assert!(ElementId::new("1R").is_err());
        assert!(ElementId::new("has/slash").is_err());
        assert!(ElementId::new("a".repeat(65)).is_err());
    }
}
