//! Peer-identity primitives shared across the DHT and swarm layers.
//!
//! Defines `PeerAddr` (an Ed25519-keyed node identity paired with a
//! UDP socket address) and the `peer_id` helper that derives the
//! 32-byte Kademlia node ID from a peer's public key.
//!
//! These types are used by lower-level routing-table and request-routing
//! code; most callers reach them only through cross-language interop tests
//! and DHT-level integration code rather than directly.

#![allow(missing_docs)]

use blake2::Blake2b;
use blake2::digest::Digest;
use blake2::digest::consts::U32;

use crate::compact_encoding::{self, EncodingError, State};

pub type NodeId = [u8; 32];

type Blake2b256 = Blake2b<U32>;

#[derive(Debug, Clone)]
pub struct PeerAddr {
    pub host: String,
    pub port: u16,
}

impl PeerAddr {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    pub fn id(&self) -> NodeId {
        peer_id(&self.host, self.port)
    }

    /// Fallible variant of [`Self::id`] for addresses that have not already
    /// been validated by the DHT wire decoder.
    pub fn try_id(&self) -> Result<NodeId, EncodingError> {
        try_peer_id(&self.host, self.port)
    }
}

/// Compute a 32-byte node ID from a host:port pair.
/// Matches Node.js: `sodium.crypto_generichash(out, ipv4_encode(host, port))`.
///
/// # Panics
///
/// Panics if `host` is not a valid IPv4 literal. Configuration and network
/// input paths should use [`try_peer_id`] instead. This infallible form is
/// retained for source compatibility with callers that already validate hosts.
#[allow(clippy::expect_used)]
pub fn peer_id(host: &str, port: u16) -> NodeId {
    try_peer_id(host, port).expect("peer_id requires a valid IPv4 address")
}

/// Fallible peer-ID derivation for untrusted or user-supplied addresses.
pub fn try_peer_id(host: &str, port: u16) -> Result<NodeId, EncodingError> {
    let mut enc = State::new();
    compact_encoding::preencode_ipv4_address(&mut enc, host, port);
    enc.alloc();
    compact_encoding::encode_ipv4_address(&mut enc, host, port)?;

    let mut hasher = Blake2b256::new();
    hasher.update(&enc.buffer);
    let hash = hasher.finalize();

    let mut id = [0u8; 32];
    id.copy_from_slice(&hash);
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_id_deterministic() {
        let a = peer_id("127.0.0.1", 49737);
        let b = peer_id("127.0.0.1", 49737);
        assert_eq!(a, b);
    }

    #[test]
    fn peer_id_differs_by_port() {
        let a = peer_id("127.0.0.1", 49737);
        let b = peer_id("127.0.0.1", 49738);
        assert_ne!(a, b);
    }

    #[test]
    fn peer_id_differs_by_host() {
        let a = peer_id("10.0.0.1", 8080);
        let b = peer_id("10.0.0.2", 8080);
        assert_ne!(a, b);
    }

    #[test]
    fn peer_addr_id() {
        let addr = PeerAddr::new("192.168.1.1", 3000);
        let expected = peer_id("192.168.1.1", 3000);
        assert_eq!(addr.id(), expected);
    }

    #[test]
    fn fallible_peer_id_rejects_invalid_ipv4() {
        assert!(try_peer_id("not-an-ip", 49737).is_err());
        assert!(PeerAddr::new("also-not-an-ip", 1).try_id().is_err());
    }

    #[test]
    fn peer_id_is_32_bytes() {
        let id = peer_id("0.0.0.0", 0);
        assert_eq!(id.len(), 32);
        assert_ne!(id, [0u8; 32]);
    }
}
