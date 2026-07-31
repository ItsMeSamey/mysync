//! Provider primitives for applications built on Centeral.
//!
//! The crate deliberately separates wire-compatible transport/storage
//! (Hypercore and Hyperswarm) from Centeral's versioned application protocol.

#![forbid(unsafe_code)]

pub mod acl;
pub mod blob;
pub mod error;
pub mod group;
pub mod identity;
pub mod kv;
pub mod log;
pub mod network;
pub mod protocol;
pub mod tunnel;

pub use error::{Error, Result};
pub use identity::{AccountStore, Identity};

/// Current Centeral application protocol version.
pub const PROTOCOL_VERSION: u16 = 1;
