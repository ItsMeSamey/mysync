//! Core types shared across the Centeral engine.

use serde::{Deserialize, Serialize};
use std::fmt;

/// An Entry ID = the public key of its hypercore.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntryId(pub [u8; 32]);

impl fmt::Display for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "entry({})", hex::encode(&self.0[..12]))
    }
}

impl fmt::Debug for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "entry({})", hex::encode(&self.0[..12]))
    }
}

impl From<[u8; 32]> for EntryId {
    fn from(b: [u8; 32]) -> Self {
        Self(b)
    }
}

/// A Group ID = the public key of its manifest hypercore.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GroupId(pub [u8; 32]);

impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "group({})", hex::encode(&self.0[..12]))
    }
}

impl fmt::Debug for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "group({})", hex::encode(&self.0[..12]))
    }
}

impl From<[u8; 32]> for GroupId {
    fn from(b: [u8; 32]) -> Self {
        Self(b)
    }
}

/// Metadata about an entry — what app owns it, what kind of data.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EntryMeta {
    /// The entry's hypercore public key (hex).
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// App namespace (e.g. "centeral.files", "centeral.config", "canalder").
    pub app: String,
    /// Schema version for the payload.
    pub schema_version: u32,
    /// When this entry was created (unix millis).
    pub created_at: u64,
}
