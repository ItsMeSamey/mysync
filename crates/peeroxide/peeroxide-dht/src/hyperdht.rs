#![deny(clippy::all)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use rand::random;
use thiserror::Error;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

use libudx::{UdxAsyncStream, UdxRuntime, UdxSocket, UdxStream, UdxStreamWatch};

use crate::blind_relay::{BlindRelayClient, RelayError};
use crate::crypto::{
    NS_ANNOUNCE, NS_MUTABLE_PUT, NS_UNANNOUNCE, ann_signable, hash, mutable_signable,
    sign_detached, verify_detached,
};
use crate::holepuncher::{HolepunchEvent, Holepuncher, PunchKind};
use crate::hyperdht_messages::{
    ANNOUNCE, AnnounceMessage, ERROR_ABORTED, ERROR_NONE, ERROR_TRY_LATER, ERROR_VERSION_MISMATCH,
    FIND_PEER, FIREWALL_OPEN, FIREWALL_RANDOM, FIREWALL_UNKNOWN, HandshakeMessage, HolepunchInfo,
    HolepunchMessage, HolepunchPayload, HyperPeer, IMMUTABLE_GET, IMMUTABLE_PUT, LOOKUP,
    MUTABLE_GET, MUTABLE_PUT, MutablePutRequest, NoisePayload, PEER_HANDSHAKE, PEER_HOLEPUNCH,
    PLUGIN, PluginRequest, RelayInfo, RelayThroughInfo, SecretStreamInfo, UNANNOUNCE, UdxInfo,
    decode_hyper_peer_from_bytes, decode_lookup_raw_reply_from_bytes,
    decode_mutable_get_response_from_bytes, decode_plugin_request_from_bytes,
    encode_announce_to_bytes, encode_hyper_peer_to_bytes, encode_mutable_put_request_to_bytes,
    encode_plugin_request_to_bytes,
};
use crate::lan_candidates::rank_candidates;
use crate::messages::Ipv4Peer;
use crate::noise::Keypair as NoiseKeypair;
use crate::noise_wrap::{NoiseWrap, NoiseWrapResult};
use crate::peer::NodeId;
use crate::persistent::{
    HandlerReply, IncomingHyperRequest, Persistent, PersistentConfig, PersistentStats,
};
use crate::protomux::Mux;
use crate::query::QueryReply;
use crate::route_observation::{LocalCandidateEvidence, RouteObservationState};
pub use crate::route_observation::{PeerRouteObservationHandle, SelectedRouteObservation};
mod late_lan;
use crate::router::{ForwardEntry, HandshakeAction, HolepunchAction, Router};
use crate::routing_table::K;
use crate::rpc::{
    DhtConfig, DhtError, DhtHandle, DhtQueryStats, ReplyOptions, ResponseData, UserQueryParams,
    UserRequest, UserRequestParams,
};
use crate::secret_stream::{SecretStream, SecretStreamError};
use crate::secure_payload::SecurePayload;
use crate::socket_pool::{SocketPool, SocketPoolStatsCounters};
#[cfg(feature = "owned-relay-fixture")]
#[doc(hidden)]
pub use late_lan::fixture::{OwnedProofGate, owned_fresh_relay_pair, owned_relay_pair};
pub use late_lan::{
    LateLanAuthorized, LateLanObservation, LateLanProofStage, LateLanRearm, LateLanRefreshSnapshot,
    LateLanStage,
};

#[path = "forwarding_retirement.rs"]
mod forwarding_retirement;
#[path = "fresh_retry.rs"]
mod fresh_retry;
#[path = "setup_retirement.rs"]
mod setup_retirement;

// ── Errors ────────────────────────────────────────────────────────────────────

/// Maximum opaque value payload accepted by HyperDHT mutable/immutable storage.
///
/// This leaves the framing headroom required to keep PUT requests within the
/// DHT's single-datagram payload budget. Higher-level protocols in this
/// workspace use the same 1000-byte record budget.
pub const MAX_DHT_VALUE_SIZE: usize = 1000;

type ConnectionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(PeerConnection, UdxRuntime), HyperDhtError>> + Send + 'a>>;
type OwnedConnectionFuture = ConnectionFuture<'static>;

fn ensure_dht_value_size(value: &[u8]) -> Result<(), HyperDhtError> {
    if value.len() > MAX_DHT_VALUE_SIZE {
        return Err(HyperDhtError::ValueTooLarge {
            actual: value.len(),
            max: MAX_DHT_VALUE_SIZE,
        });
    }
    Ok(())
}

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_stream_id() -> Result<u32, HyperDhtError> {
    next_stream_id_from(&NEXT_STREAM_ID)
}

fn next_stream_id_from(counter: &AtomicU64) -> Result<u32, HyperDhtError> {
    #[allow(deprecated, reason = "try_update requires Rust 1.95")]
    let id = counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            (current <= u64::from(u32::MAX)).then_some(current + 1)
        })
        .map_err(|_| HyperDhtError::StreamEstablishment("UDX stream-id space exhausted".into()))?;
    u32::try_from(id)
        .map_err(|_| HyperDhtError::StreamEstablishment("UDX stream-id space exhausted".into()))
}

/// Allocate a fresh, process-wide-unique local UDX stream id.
///
/// Exposed so callers outside this crate that reuse a `HyperDhtHandle`'s
/// connections (e.g. `peeroxide::swarm`'s relay-through server path) can
/// mint additional stream ids from the *same* counter this module uses
/// internally for control connections — using a separately-counted id
/// (e.g. a crate-local counter starting at 1 again) risks colliding with
/// an id this crate already registered on a shared, reused socket.
///
/// # Panics
///
/// Panics only after the process has exhausted every nonzero `u32` UDX stream ID. New
/// code that needs a recoverable exhaustion path should use
/// [`try_alloc_stream_id`].
#[allow(clippy::expect_used)]
pub fn alloc_stream_id() -> u32 {
    try_alloc_stream_id().expect("UDX stream-id space exhausted")
}

/// Fallible variant of [`alloc_stream_id`].
pub fn try_alloc_stream_id() -> Result<u32, HyperDhtError> {
    next_stream_id()
}

/// Matches Node.js `isBogon` from the `bogon` package — returns true for
/// loopback, link-local, private RFC-1918, and other reserved ranges.
fn is_addr_private(host: &str) -> bool {
    let Ok(ip) = host.parse::<std::net::Ipv4Addr>() else {
        return true;
    };
    let [a, b, c, d] = ip.octets();

    // `bogon.isPrivate()`.
    let private = a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168);

    // `bogon.isReserved()` for IPv4.
    let reserved = a == 0
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (18..=19).contains(&b))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (224..=239).contains(&a)
        || a >= 240
        || (a == 255 && b == 255 && c == 255 && d == 255);

    private || reserved
}

/// Determines whether a direct connection should be attempted instead of holepunching.
///
/// Returns `true` (direct connect) when ANY of:
/// - The handshake was NOT relayed (client reached server directly)
/// - Server reports FIREWALL_OPEN
/// - Server has no holepunch relays (can't holepunch even if we wanted to)
///
/// `same_host` is deliberately *not* a terminal direct-connect condition.
/// HyperDHT treats it only as permission to race a verified LAN probe against
/// ordinary holepunching. Keeping the parameter preserves the existing public
/// helper signature while fixing that distinction.
pub fn should_direct_connect(
    relayed: bool,
    firewall: u64,
    remote_holepunchable: bool,
    _same_host: bool,
) -> bool {
    !relayed || firewall == FIREWALL_OPEN || !remote_holepunchable
}

fn usable_lan_address(addr: &Ipv4Peer) -> bool {
    let Ok(ip) = addr.host.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let [a, b, c, d] = ip.octets();
    // HyperDHT filters LAN candidates with bogon.isReserved(), not the
    // broader bogon/isPrivate test. Loopback, RFC1918, CGNAT, and link-local
    // addresses are therefore valid same-host/LAN candidates.
    !(a == 0
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (18..=19).contains(&b))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || (224..=239).contains(&a)
        || a >= 240
        || (a == 255 && b == 255 && c == 255 && d == 255))
}

#[derive(Debug, Error)]
/// Errors returned by HyperDHT operations.
#[non_exhaustive]
pub enum HyperDhtError {
    /// Error propagated from the underlying DHT client.
    #[error("DHT error: {0}")]
    Dht(#[from] DhtError),
    /// Error while encoding or decoding protocol data.
    #[error("encoding error: {0}")]
    Encoding(#[from] crate::compact_encoding::EncodingError),
    /// Error from Noise handshake or session setup.
    #[error("noise error: {0}")]
    Noise(#[from] crate::noise::NoiseError),
    /// Error from the Noise wrapper layer.
    #[error("noise wrap error: {0}")]
    NoiseWrap(#[from] crate::noise_wrap::NoiseWrapError),
    /// Error from the router state machine.
    #[error("router error: {0}")]
    Router(#[from] crate::router::RouterError),
    /// Error while wrapping or unwrapping secure payloads.
    #[error("secure payload error: {0}")]
    SecurePayload(#[from] crate::secure_payload::SecurePayloadError),
    /// This DHT instance has been destroyed.
    #[error("node destroyed")]
    Destroyed,
    /// A signature did not verify.
    #[error("invalid signature")]
    InvalidSignature,
    /// A content hash did not match.
    #[error("invalid hash")]
    InvalidHash,
    /// A mutable or immutable DHT value exceeds the single-datagram budget.
    #[error("DHT value too large: {actual} bytes (max {max})")]
    ValueTooLarge {
        /// Supplied value length in bytes.
        actual: usize,
        /// Maximum accepted value length in bytes.
        max: usize,
    },
    /// A string-form Hypercore/HyperDHT public key was malformed.
    #[error("Invalid Hypercore key")]
    InvalidPeerId,
    /// Another listening server on this HyperDHT instance already owns the
    /// same public-key target.
    #[error("keypair already used by another server")]
    KeyPairAlreadyUsed,
    /// This high-level server handle has already started listening.
    #[error("server is already listening")]
    AlreadyListening,
    /// The internal channel was closed.
    #[error("channel closed")]
    ChannelClosed,
    /// No peer was found for the requested target.
    #[error("peer not found")]
    PeerNotFound,
    /// No relay nodes were available for the operation.
    #[error("no relay nodes available")]
    NoRelayNodes,
    /// The original local route attempt could not settle its retained owner.
    #[error("original local candidate cleanup unresolved: {0}")]
    LocalCandidateCleanupUnresolved(String),
    /// Local forwarding owner joined but disallowed another route in this episode.
    #[error("local candidate followup refused by settled original actor")]
    LocalCandidateFollowupRefused,
    /// The handshake failed with the given message.
    #[error("handshake failed: {0}")]
    HandshakeFailed(String),
    /// The remote HyperDHT server returned a handshake-level protocol error.
    #[error("server error: {0}")]
    ServerError(String),
    /// Hole punching did not succeed.
    #[error("holepunch failed")]
    HolepunchFailed,
    /// Holepunch NAT probing did not settle before its deadline.
    #[error("holepunch probe timed out")]
    HolepunchProbeTimeout,
    /// Both peers are behind randomized NATs and cannot punch directly.
    #[error("both local and remote NATs are randomized")]
    HolepunchDoubleRandomizedNats,
    /// Local analysis determined that a direct holepunch cannot be attempted.
    #[error("cannot holepunch to remote")]
    CannotHolepunch,
    /// The remote peer did not enter the punching phase.
    #[error("remote is not holepunching")]
    RemoteNotHolepunching,
    /// The remote route could not be reached by the puncher.
    #[error("remote is not holepunchable")]
    RemoteNotHolepunchable,
    /// Hole punching was aborted by the remote side.
    #[error("holepunch aborted")]
    HolepunchAborted,
    /// The remote firewall rejected the connection.
    #[error("firewall rejected")]
    FirewallRejected,
    /// The remote peer aborted the handshake.
    #[error("remote aborted handshake")]
    RemoteAborted,
    /// The remote peer rejected this protocol version.
    #[error("remote protocol version mismatch")]
    RemoteVersionMismatch,
    /// The remote peer is temporarily unable to accept the connection.
    #[error("remote asked to try again later")]
    RemoteTryLater,
    /// The remote peer returned an unrecognized protocol error code.
    #[error("remote protocol error {0}")]
    RemoteProtocolError(u64),
    /// Error from the UDX transport layer.
    #[error("UDX error: {0}")]
    Udx(#[from] libudx::UdxError),
    /// Error from the secret stream layer.
    #[error("secret stream error: {0}")]
    SecretStream(#[from] SecretStreamError),
    /// Failed to establish a UDX stream.
    #[error("stream establishment failed: {0}")]
    StreamEstablishment(String),
    /// Error from the relay subsystem.
    #[error("relay error: {0}")]
    Relay(#[from] RelayError),
}

impl HyperDhtError {
    /// Stable HyperDHT-style error code for policy decisions and JS parity.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Destroyed => "NODE_DESTROYED",
            Self::PeerNotFound => "PEER_NOT_FOUND",
            Self::KeyPairAlreadyUsed => "KEYPAIR_ALREADY_USED",
            Self::AlreadyListening => "ALREADY_LISTENING",
            Self::HandshakeFailed(_) => "BAD_HANDSHAKE_REPLY",
            Self::ServerError(_) => "SERVER_ERROR",
            Self::HolepunchFailed => "BAD_HOLEPUNCH_REPLY",
            Self::HolepunchProbeTimeout => "HOLEPUNCH_PROBE_TIMEOUT",
            Self::HolepunchDoubleRandomizedNats => "HOLEPUNCH_DOUBLE_RANDOMIZED_NATS",
            Self::CannotHolepunch => "CANNOT_HOLEPUNCH",
            Self::RemoteNotHolepunching => "REMOTE_NOT_HOLEPUNCHING",
            Self::RemoteNotHolepunchable => "REMOTE_NOT_HOLEPUNCHABLE",
            Self::HolepunchAborted => "HOLEPUNCH_ABORTED",
            Self::RemoteAborted => "REMOTE_ABORTED",
            Self::RemoteVersionMismatch => "SERVER_INCOMPATIBLE",
            Self::RemoteTryLater => "SERVER_ERROR",
            Self::FirewallRejected => "PEER_CONNECTION_FAILED",
            Self::RemoteProtocolError(_) => "SERVER_ERROR",
            Self::ChannelClosed => "STREAM_NOT_CONNECTED",
            Self::NoRelayNodes | Self::Relay(_) => "RELAY_ABORTED",
            Self::LocalCandidateCleanupUnresolved(_) => "LOCAL_CANDIDATE_CLEANUP_UNRESOLVED",
            Self::LocalCandidateFollowupRefused => "LOCAL_CANDIDATE_FOLLOWUP_REFUSED",
            Self::Dht(DhtError::Suspended) => "SUSPENDED",
            Self::Dht(_) => "DHT_ERROR",
            Self::Encoding(_) => "ENCODING_ERROR",
            Self::Noise(_) => "HANDSHAKE_INVALID",
            Self::NoiseWrap(crate::noise_wrap::NoiseWrapError::NotComplete) => {
                "HANDSHAKE_UNFINISHED"
            }
            Self::NoiseWrap(_) => "HANDSHAKE_INVALID",
            Self::Router(_) => "BAD_HANDSHAKE_REPLY",
            Self::SecurePayload(_) => "HOLEPUNCH_INVALID",
            Self::InvalidSignature => "INVALID_SIGNATURE",
            Self::InvalidHash => "INVALID_HASH",
            Self::ValueTooLarge { .. } => "VALUE_TOO_LARGE",
            Self::InvalidPeerId => "INVALID_HYPERCORE_KEY",
            Self::Udx(_) | Self::StreamEstablishment(_) => "STREAM_NOT_CONNECTED",
            Self::SecretStream(_) => "PEER_CONNECTION_FAILED",
        }
    }
}

const Z32_ALPHABET: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";

fn decode_z32(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut quintets = Vec::with_capacity(bytes.len());
    for &ch in bytes {
        let value = Z32_ALPHABET.iter().position(|candidate| *candidate == ch)?;
        quintets.push(value as u8);
    }

    let mut out = Vec::with_capacity((bytes.len() * 5).div_ceil(8));
    let mut accumulator: u32 = 0;
    let mut bits = 0usize;
    for value in quintets {
        accumulator = (accumulator << 5) | u32::from(value);
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn decode_hypercore_id(mut id: &str) -> Result<[u8; 32], HyperDhtError> {
    if let Some(rest) = id.strip_prefix("pear://") {
        id = rest.split('/').next().unwrap_or_default();
    }

    let bytes = if id.len() == 52 {
        decode_z32(id).ok_or(HyperDhtError::InvalidPeerId)?
    } else if id.len() == 64 {
        let mut decoded = Vec::with_capacity(32);
        for pair in id.as_bytes().as_chunks::<2>().0 {
            let high = decode_hex_nibble(pair[0]).ok_or(HyperDhtError::InvalidPeerId)?;
            let low = decode_hex_nibble(pair[1]).ok_or(HyperDhtError::InvalidPeerId)?;
            decoded.push((high << 4) | low);
        }
        decoded
    } else {
        return Err(HyperDhtError::InvalidPeerId);
    };

    bytes.try_into().map_err(|_| HyperDhtError::InvalidPeerId)
}

fn decode_hyperdht_address(encoded: &[u8]) -> Result<([u8; 32], Vec<Ipv4Peer>), HyperDhtError> {
    if encoded.len() < 32 {
        return Err(HyperDhtError::InvalidPeerId);
    }

    let mut key = [0u8; 32];
    key.copy_from_slice(&encoded[..32]);
    if encoded.len() == 32 {
        return Ok((key, Vec::new()));
    }

    let mut state = crate::compact_encoding::State::from_buffer(&encoded[32..]);
    let flags = crate::compact_encoding::decode_uint(&mut state)
        .map_err(|_| HyperDhtError::InvalidPeerId)?;
    if flags & !1 != 0 {
        return Err(HyperDhtError::InvalidPeerId);
    }
    if flags & 1 == 0 {
        return Ok((key, Vec::new()));
    }

    let raw_len = crate::compact_encoding::decode_uint(&mut state)
        .map_err(|_| HyperDhtError::InvalidPeerId)?;
    let len = usize::try_from(raw_len).map_err(|_| HyperDhtError::InvalidPeerId)?;
    if len > 1_048_576 {
        return Err(HyperDhtError::InvalidPeerId);
    }

    let mut nodes = Vec::with_capacity(len);
    for _ in 0..len {
        let (host, port) = crate::compact_encoding::decode_ipv4_address(&mut state)
            .map_err(|_| HyperDhtError::InvalidPeerId)?;
        nodes.push(Ipv4Peer { host, port });
    }
    Ok((key, nodes))
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
fn remote_protocol_error(code: u64) -> HyperDhtError {
    match code {
        ERROR_ABORTED => HyperDhtError::RemoteAborted,
        ERROR_VERSION_MISMATCH => HyperDhtError::RemoteVersionMismatch,
        ERROR_TRY_LATER => HyperDhtError::RemoteTryLater,
        other => HyperDhtError::RemoteProtocolError(other),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HolepunchReplyDisposition {
    Continue,
    TryLater,
}

fn classify_holepunch_reply(
    error: u64,
    outbound_punching: bool,
    relay_retry_available: bool,
) -> Result<HolepunchReplyDisposition, HyperDhtError> {
    if error == ERROR_NONE {
        return Ok(HolepunchReplyDisposition::Continue);
    }
    if error == ERROR_TRY_LATER && outbound_punching && relay_retry_available {
        return Ok(HolepunchReplyDisposition::TryLater);
    }
    Err(HyperDhtError::RemoteAborted)
}

fn holepunch_try_later_delay() -> Duration {
    Duration::from_millis(10_000 + random::<u64>() % 10_001)
}

// ── Server events (forwarded to listen() subscribers) ────────────────────────

#[derive(Debug)]
/// Events forwarded to server-side listeners.
#[non_exhaustive]
pub enum ServerEvent {
    /// A peer handshake request that may need local server handling.
    PeerHandshake {
        /// The decoded handshake message.
        msg: HandshakeMessage,
        /// Address of the peer that sent the request to us.
        ///
        /// For a direct (non-forwarded) handshake, this is the remote peer.
        /// For a relayed handshake, this is the forwarding DHT node (the
        /// previous hop), NOT the originating peer; use `peer_address` for
        /// the originating peer's address in that case.
        from: Ipv4Peer,
        /// Address of the originating peer for a forwarded handshake, or
        /// `None` for a direct handshake.
        ///
        /// Populated from the relay-layer's `peer_address` payload field.
        /// Mirrors Node Hyperswarm's "peerAddress" semantics in
        /// `lib/router.js`. Servers should prefer this over `from` when
        /// choosing a remote address to dial.
        peer_address: Option<Ipv4Peer>,
        /// Optional DHT target associated with the request.
        target: Option<NodeId>,
        /// Reply channel for the generated response.
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// A peer handshake request with the exact UDP socket it arrived on.
    ///
    /// New server consumers should prefer this variant so direct responder
    /// UDX streams and replies retain the same source port as the inbound DHT
    /// request. The older [`Self::PeerHandshake`] variant remains for
    /// compatibility with existing producers.
    PeerHandshakeOnSocket {
        /// The decoded handshake message.
        msg: HandshakeMessage,
        /// Address of the peer that sent the request to us.
        from: Ipv4Peer,
        /// Originating peer address for a forwarded handshake.
        peer_address: Option<Ipv4Peer>,
        /// Optional DHT target associated with the request.
        target: Option<NodeId>,
        /// Exact socket on which the DHT request arrived.
        socket: UdxSocket,
        /// Reply channel for the generated response.
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// A peer holepunch request that may need local server handling.
    PeerHolepunch {
        /// The decoded holepunch message.
        msg: HolepunchMessage,
        /// Address of the peer that sent the request.
        from: Ipv4Peer,
        /// Address of the peer we should punch toward.
        peer_address: Ipv4Peer,
        /// Optional DHT target associated with the request.
        target: Option<NodeId>,
        /// Reply channel for the generated response.
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// A peer holepunch request with the exact UDP socket it arrived on.
    PeerHolepunchOnSocket {
        /// The decoded holepunch message.
        msg: HolepunchMessage,
        /// Address of the peer that sent the request.
        from: Ipv4Peer,
        /// Address of the peer we should punch toward.
        peer_address: Ipv4Peer,
        /// Optional DHT target associated with the request.
        target: Option<NodeId>,
        /// Exact socket on which the DHT request arrived.
        socket: UdxSocket,
        /// Reply channel for the generated response.
        reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    },
}

// ── KeyPair ───────────────────────────────────────────────────────────────────

#[derive(Clone)]
/// An Ed25519 key pair (libsodium layout: seed‖public_key).
pub struct KeyPair {
    /// The 32-byte public key.
    pub public_key: [u8; 32],
    /// The 64-byte secret key in libsodium layout.
    pub secret_key: [u8; 64],
}

impl KeyPair {
    /// Generate a new random key pair.
    pub fn generate() -> Self {
        let seed: [u8; 32] = random();
        Self::from_seed(seed)
    }

    /// Derive a deterministic key pair from a 32-byte seed.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let signing_key = SigningKey::from_bytes(&seed);
        let pk: [u8; 32] = signing_key.verifying_key().to_bytes();
        let mut sk = [0u8; 64];
        sk[..32].copy_from_slice(&seed);
        sk[32..].copy_from_slice(&pk);
        Self {
            public_key: pk,
            secret_key: sk,
        }
    }
}

impl fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyPair")
            .field("public_key", &to_hex(self.public_key))
            .finish_non_exhaustive()
    }
}

impl KeyPair {
    fn to_noise_keypair(&self) -> NoiseKeypair {
        NoiseKeypair {
            public_key: self.public_key,
            secret_key: self.secret_key,
        }
    }
}

fn public_only_key_pair(public_key: [u8; 32]) -> KeyPair {
    KeyPair {
        public_key,
        secret_key: [0; 64],
    }
}

async fn sign_announcement(
    request: AnnounceSignRequest,
    unannounce: bool,
    secret_key: Option<&[u8; 64]>,
    signer: Option<&AnnounceSigner>,
) -> Result<[u8; 64], HyperDhtError> {
    if let Some(signer) = signer {
        return signer(request).await;
    }
    let secret_key = secret_key.ok_or_else(|| {
        HyperDhtError::HandshakeFailed("announcement signer is not configured".into())
    })?;
    let signable = if unannounce {
        request.unannounce_signable()?
    } else {
        request.announce_signable()?
    };
    Ok(sign_detached(&signable, secret_key))
}

// ── Result types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
/// Result from a LOOKUP query.
#[non_exhaustive]
pub struct LookupResult {
    /// Node that returned the lookup result.
    pub from: Ipv4Peer,
    /// Reflexive address: our address as observed by that node.
    pub to: Option<Ipv4Peer>,
    /// Peers advertised by the node.
    pub peers: Vec<HyperPeer>,
    /// Latest monotonic bump value advertised for this target.
    pub bump: u64,
}

#[derive(Debug, Clone)]
/// Result from an ANNOUNCE operation.
#[non_exhaustive]
pub struct AnnounceResult {
    /// Closest nodes contacted during the announce.
    pub closest_nodes: Vec<Ipv4Peer>,
    /// Lookup results observed while locating the nodes used for the commit.
    ///
    /// HyperDHT's `announce()` is a mapped LOOKUP query with a commit hook,
    /// so callers can consume peer results found during the announce itself.
    pub lookup_results: Vec<LookupResult>,
}

struct ServerAnnounceSnapshot {
    result: AnnounceResult,
    relays: Vec<RelayInfo>,
    relay_addresses: Vec<Ipv4Peer>,
}

/// Options for [`HyperDhtHandle::announce_with_options`].
///
/// Mirrors the HyperDHT JavaScript `announce(..., opts)` flags that affect
/// the signed announcement itself. Query-routing options remain managed by
/// the Rust DHT implementation.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct AnnounceOptions {
    /// Remove any previous announcement before publishing the new one.
    /// HyperDHT uses this for a discovery session's first server announce.
    pub clear: bool,
    /// Monotonic bump value stored with the announcement.
    pub bump: u64,
}

/// Traversal controls forwarded to the underlying dht-rpc query.
///
/// This is the Rust companion to the generic options accepted by HyperDHT
/// query-producing methods. `nodes`/`closest_nodes` and
/// `replies`/`closest_replies` are aliases; when both forms are populated the
/// primary `nodes` or `replies` field wins, matching dht-rpc's precedence.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HyperDhtQueryOptions {
    /// Optional per-query concurrency override.
    pub concurrency: Option<usize>,
    /// Explicit starting nodes, preserving caller order.
    pub nodes: Vec<Ipv4Peer>,
    /// Alias for [`Self::nodes`], matching dht-rpc's `closestNodes` option.
    pub closest_nodes: Vec<Ipv4Peer>,
    /// Prior replies used to seed the query.
    pub replies: Vec<QueryReply>,
    /// Alias for [`Self::replies`], matching dht-rpc's `closestReplies` option.
    pub closest_replies: Vec<QueryReply>,
    /// Do not expand beyond the supplied closest nodes/replies.
    pub only_closest_nodes: bool,
    /// Bypass congestion for initial phase-one requests.
    pub force: bool,
    /// Optional phase-one retry override. `Some(0)` disables retries.
    pub retries: Option<u32>,
}

impl HyperDhtQueryOptions {
    /// Create options using dht-rpc defaults.
    pub fn new() -> Self {
        Self::default()
    }

    fn params(&self, target: NodeId, command: u64, value: Option<Vec<u8>>) -> UserQueryParams {
        UserQueryParams {
            target,
            command,
            value,
            commit: false,
            concurrency: self.concurrency,
            nodes: if self.nodes.is_empty() {
                self.closest_nodes.clone()
            } else {
                self.nodes.clone()
            },
            replies: if self.replies.is_empty() {
                self.closest_replies.clone()
            } else {
                self.replies.clone()
            },
            only_closest_nodes: self.only_closest_nodes,
            force: self.force,
            retries: self.retries,
        }
    }
}

/// Options for JavaScript-compatible [`HyperDhtHandle::find_peer_with_options`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FindPeerOptions {
    /// Hash the supplied public key before querying. Defaults to `true`, as in
    /// HyperDHT. Set to `false` when the input is already the raw DHT target.
    pub hash: bool,
    /// Underlying dht-rpc traversal controls.
    pub query: HyperDhtQueryOptions,
}

impl Default for FindPeerOptions {
    fn default() -> Self {
        Self {
            hash: true,
            query: HyperDhtQueryOptions::default(),
        }
    }
}

impl FindPeerOptions {
    /// Create options using HyperDHT defaults.
    pub fn new() -> Self {
        Self::default()
    }
}

/// A mapped reply yielded by HyperDHT `findPeer()`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FindPeerResult {
    /// Response token issued by the DHT node, when present.
    pub token: Option<[u8; 32]>,
    /// DHT node that returned this peer record.
    pub from: Ipv4Peer,
    /// Reflexive address observed by that node.
    pub to: Ipv4Peer,
    /// Decoded HyperDHT peer record.
    pub peer: HyperPeer,
}

#[derive(Debug, Clone)]
/// Result from an immutable put operation.
#[non_exhaustive]
pub struct ImmutablePutResult {
    /// Content hash used as the target key.
    pub hash: [u8; 32],
    /// Closest nodes contacted during the write.
    pub closest_nodes: Vec<Ipv4Peer>,
}

#[derive(Debug, Clone)]
/// Full result from an immutable get operation.
///
/// This preserves the response metadata returned by HyperDHT's JavaScript
/// `immutableGet()`. The older [`HyperDhtHandle::immutable_get`] convenience
/// method remains available and returns only the value bytes.
#[non_exhaustive]
pub struct ImmutableGetResult {
    /// Response token issued by the node, when present.
    pub token: Option<[u8; 32]>,
    /// Node that returned the value.
    pub from: Ipv4Peer,
    /// Reflexive address: our address as observed by that node.
    pub to: Ipv4Peer,
    /// Retrieved immutable value bytes.
    pub value: Vec<u8>,
}

#[derive(Debug, Clone)]
/// Result from a mutable put operation.
#[non_exhaustive]
pub struct MutablePutResult {
    /// Public key used as the mutable record key.
    pub public_key: [u8; 32],
    /// Closest nodes contacted during the write.
    pub closest_nodes: Vec<Ipv4Peer>,
    /// Record sequence number that was written.
    pub seq: u64,
    /// Signature over the stored value.
    pub signature: [u8; 64],
    /// Number of commit-phase requests that timed out.
    pub commit_timeouts: u32,
}

#[derive(Debug, Clone)]
/// Result from a mutable get operation.
#[non_exhaustive]
pub struct MutableGetResult {
    /// Response token issued by the node, when present.
    pub token: Option<[u8; 32]>,
    /// Retrieved value bytes.
    pub value: Vec<u8>,
    /// Sequence number attached to the value.
    pub seq: u64,
    /// Signature verifying the value.
    pub signature: [u8; 64],
    /// Node that returned the value.
    pub from: Ipv4Peer,
    /// Reflexive address: our address as observed by that node.
    pub to: Ipv4Peer,
}

/// Owned inputs passed to an external mutable-record signer.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MutableSignRequest {
    /// Public key that will own the mutable record.
    pub public_key: [u8; 32],
    /// Monotonic record sequence number.
    pub seq: u64,
    /// Record value to sign.
    pub value: Vec<u8>,
}

/// Boxed future returned by an external mutable-record signer.
pub type MutableSignerFuture =
    Pin<Box<dyn Future<Output = Result<[u8; 64], HyperDhtError>> + Send + 'static>>;

/// Async companion to HyperDHT's `signMutable` option.
///
/// The callback can retain the real signing secret outside HyperDHT and sees
/// only the public identity, sequence number, and value that must be signed.
pub type MutableSigner =
    Arc<dyn Fn(MutableSignRequest) -> MutableSignerFuture + Send + Sync + 'static>;

/// Callback matching mutable-get's JavaScript `refresh` option.
/// Returning `true` republishes the selected signed value to the query's
/// closest token-bearing nodes.
pub type MutableRefresh = Arc<dyn Fn(&MutableGetResult) -> bool + Send + Sync + 'static>;

/// Options for [`HyperDhtHandle::mutable_put_with_options`].
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct MutablePutOptions {
    /// Record sequence number. JavaScript defaults this to zero.
    pub seq: u64,
    /// Optional external signer matching HyperDHT's `signMutable` option.
    pub signer: Option<MutableSigner>,
}

/// Options for [`HyperDhtHandle::mutable_get_with_options`].
#[derive(Clone)]
#[non_exhaustive]
pub struct MutableGetOptions {
    /// Minimum acceptable sequence number. JavaScript defaults this to zero.
    pub seq: u64,
    /// Select the highest valid sequence when `true`, or the first valid
    /// streamed reply when `false`.
    pub latest: bool,
    /// Optional refresh predicate. If it accepts the selected value, the
    /// exact signed record is republished during the query commit phase.
    pub refresh: Option<MutableRefresh>,
}

impl Default for MutableGetOptions {
    fn default() -> Self {
        Self {
            seq: 0,
            latest: true,
            refresh: None,
        }
    }
}

#[derive(Clone)]
/// Metadata needed to establish a peer connection.
#[non_exhaustive]
pub struct ConnectResult {
    /// Remote peer's public key.
    pub remote_public_key: [u8; 32],
    /// Address used to reach the server during handshake.
    pub server_address: Ipv4Peer,
    /// Address of the client-side peer endpoint.
    pub client_address: Ipv4Peer,
    /// Whether the connection was relayed through a third party.
    pub is_relayed: bool,
    /// Final Noise state and negotiated keys.
    pub noise: NoiseWrapResult,
    /// Local UDX stream id to use for the connection.
    pub local_stream_id: u32,
    /// Remote UDX metadata advertised by the peer.
    pub remote_udx: Option<UdxInfo>,
    /// Clone of the puncher's primary UDX socket when holepunching lands.
    ///
    /// When set by `run_holepunch_rounds`' `Connected` arm in a follow-up
    /// commit, this is the socket whose punched 4-tuple is established.
    /// Consumers should prefer it over the DHT server socket when present.
    pub udx_socket: Option<UdxSocket>,
}

impl fmt::Debug for ConnectResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectResult")
            .field("remote_public_key", &self.remote_public_key)
            .field("server_address", &self.server_address)
            .field("client_address", &self.client_address)
            .field("is_relayed", &self.is_relayed)
            .field("noise", &self.noise)
            .field("local_stream_id", &self.local_stream_id)
            .field("remote_udx", &self.remote_udx)
            .field(
                "udx_socket",
                &self.udx_socket.as_ref().map(|_| "Some(UdxSocket)"),
            )
            .finish()
    }
}

struct DiscoveredDirectRoute {
    transport: ConnectResult,
    local_candidate: Option<LocalCandidateEvidence>,
    preferred_probe: bool,
}

impl DiscoveredDirectRoute {
    fn unselected(transport: ConnectResult) -> Self {
        Self {
            transport,
            local_candidate: None,
            preferred_probe: false,
        }
    }
}

// Called only with addresses from the authenticated Noise payload. Preserve the
// usable-address, actual interface/mask, deduplication and ranking bounds.
fn mask_ranked_local_candidates(
    advertised: &[Ipv4Peer],
    interfaces: &[libudx::NetworkInterface],
) -> Vec<(Ipv4Peer, LocalCandidateEvidence)> {
    let eligible = advertised
        .iter()
        .filter(|address| usable_lan_address(address))
        .cloned()
        .collect::<Vec<_>>();
    rank_candidates(&eligible, interfaces, true, false)
        .into_iter()
        .filter_map(|selected| {
            let subnet = selected.subnet?;
            let endpoint =
                SocketAddr::new(selected.address.host.parse().ok()?, selected.address.port);
            Some((
                selected.address,
                LocalCandidateEvidence {
                    endpoint,
                    local_address: subnet.local_address,
                    netmask: subnet.netmask,
                    prefix_len: subnet.prefix_len,
                    interface_index: subnet.interface_index,
                },
            ))
        })
        .collect()
}

fn mask_ranked_local_candidate(
    advertised: &[Ipv4Peer],
    interfaces: &[libudx::NetworkInterface],
) -> Option<(Ipv4Peer, Option<LocalCandidateEvidence>)> {
    mask_ranked_local_candidates(advertised, interfaces)
        .into_iter()
        .next()
        .map(|(address, evidence)| (address, Some(evidence)))
        .or_else(|| {
            advertised
                .iter()
                .find(|address| usable_lan_address(address))
                .cloned()
                .map(|address| (address, None))
        })
}

fn observed_local_candidate(
    candidates: &[(Ipv4Peer, LocalCandidateEvidence)],
    address: &Ipv4Peer,
) -> Option<LocalCandidateEvidence> {
    let endpoint = SocketAddr::new(address.host.parse().ok()?, address.port);
    candidates
        .iter()
        .map(|(_, evidence)| *evidence)
        .find(|evidence| evidence.endpoint == endpoint)
}

struct HandshakeCandidate {
    relay: Ipv4Peer,
    target: [u8; 32],
    local_stream_id: u32,
    handshake: crate::router::HandshakeResult,
    remote_payload: NoisePayload,
    noise: NoiseWrapResult,
    preferred_socket: Option<UdxSocket>,
    early_direct: Option<UdxStreamWatch>,
}

struct PreparedConnectAttempt {
    target: [u8; 32],
    local_stream_id: u32,
    noise: NoiseWrap,
    handshake_value: Vec<u8>,
    preferred_socket: Option<UdxSocket>,
    early_direct: Option<UdxStreamWatch>,
}

struct FinalizedConnectAttempt {
    target: [u8; 32],
    local_stream_id: u32,
    canonical_noise: Vec<u8>,
    remote_payload: NoisePayload,
    noise: NoiseWrapResult,
    preferred_socket: Option<UdxSocket>,
    early_direct: Option<UdxStreamWatch>,
}

impl FinalizedConnectAttempt {
    fn candidate(
        &mut self,
        relay: Ipv4Peer,
        handshake: crate::router::HandshakeResult,
    ) -> Option<HandshakeCandidate> {
        // All forwarded routes belong to one logical PEER_HANDSHAKE. Both
        // HyperDHT implementations deduplicate that handshake at the target,
        // so a different Noise reply is a different server-side attempt and
        // must not be merged into this connection state machine.
        if handshake.noise != self.canonical_noise {
            return None;
        }
        Some(HandshakeCandidate {
            relay,
            target: self.target,
            local_stream_id: self.local_stream_id,
            handshake,
            remote_payload: self.remote_payload.clone(),
            noise: self.noise.clone(),
            preferred_socket: self.preferred_socket.clone(),
            early_direct: self.early_direct.take(),
        })
    }
}

// Selecting a Noise handshake stops new forwarding probes. Unlaunched
// candidates are no longer pending work once the in-flight routes drain.
fn connect_routes_exhausted(finalized: bool, active: usize, next: usize, total: usize) -> bool {
    active == 0 && (finalized || next >= total)
}

// An authenticated traversal failure controls Hyperswarm's relay retry.
// A slower DHT forwarding timeout must not erase it.
fn remember_connect_error(last: &mut HyperDhtError, error: HyperDhtError) {
    let traversal_failed = matches!(
        last,
        HyperDhtError::HolepunchFailed
            | HyperDhtError::HolepunchAborted
            | HyperDhtError::HolepunchProbeTimeout
            | HyperDhtError::HolepunchDoubleRandomizedNats
            | HyperDhtError::CannotHolepunch
            | HyperDhtError::RemoteNotHolepunching
            | HyperDhtError::RemoteNotHolepunchable
    );
    let stale_route = matches!(
        error,
        HyperDhtError::Dht(DhtError::RequestFailed(_))
            | HyperDhtError::NoRelayNodes
            | HyperDhtError::PeerNotFound
            | HyperDhtError::HandshakeFailed(_)
    );
    if !traversal_failed || !stale_route {
        *last = error;
    }
}

fn collect_connect_route_result(
    joined: std::result::Result<
        (
            Ipv4Peer,
            Result<crate::router::HandshakeResult, HyperDhtError>,
        ),
        tokio::task::JoinError,
    >,
    ready: &mut std::collections::VecDeque<(Ipv4Peer, crate::router::HandshakeResult)>,
    last_err: &mut HyperDhtError,
) {
    match joined {
        Ok((relay, Ok(handshake))) => ready.push_back((relay, handshake)),
        Ok((relay, Err(err))) => {
            tracing::debug!(
                relay = %format!("{}:{}", relay.host, relay.port),
                err = %err,
                "shared HyperDHT handshake route failed"
            );
            remember_connect_error(last_err, err);
        }
        Err(err) => {
            tracing::debug!(%err, "HyperDHT route forwarding task was cancelled");
            *last_err = HyperDhtError::ChannelClosed;
        }
    }
}

#[derive(Clone)]
struct ReusableRoute {
    socket: UdxSocket,
    address: Ipv4Peer,
    generation: u64,
    expires_at: Option<tokio::time::Instant>,
}

type ReusableRoutes = Arc<Mutex<std::collections::HashMap<[u8; 32], ReusableRoute>>>;

const RELAY_ADDRESS_CACHE_MAX_SIZE: usize = 512;
const MAX_REUSABLE_ROUTES: usize = 1024;

#[derive(Default)]
struct RelayAddressCache {
    latest: HashMap<[u8; 32], Vec<Ipv4Peer>>,
    oldest: HashMap<[u8; 32], Vec<Ipv4Peer>>,
}

impl RelayAddressCache {
    fn get(&mut self, key: &[u8; 32]) -> Option<Vec<Ipv4Peer>> {
        if let Some(value) = self.latest.get(key) {
            return Some(value.clone());
        }
        let value = self.oldest.remove(key)?;
        self.latest.insert(*key, value.clone());
        Some(value)
    }

    fn set(&mut self, key: [u8; 32], value: Vec<Ipv4Peer>) {
        self.latest.insert(key, value);
        self.oldest.remove(&key);
        if self.latest.len() >= RELAY_ADDRESS_CACHE_MAX_SIZE {
            self.oldest = std::mem::take(&mut self.latest);
        }
    }
}

struct RouteLease {
    public_key: [u8; 32],
    generation: u64,
    routes: ReusableRoutes,
    active: Arc<AtomicBool>,
}

#[derive(Clone)]
struct RouteReservation {
    public_key: [u8; 32],
    generation: u64,
    routes: ReusableRoutes,
    active: Arc<AtomicBool>,
}

impl RouteReservation {
    fn commit(&self, socket: UdxSocket, address: Ipv4Peer) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut routes) = self.routes.lock() {
            routes.retain(|_, route| {
                route
                    .expires_at
                    .is_none_or(|deadline| deadline > tokio::time::Instant::now())
            });
            if self.active.load(Ordering::Acquire) {
                if !routes.contains_key(&self.public_key) && routes.len() >= MAX_REUSABLE_ROUTES {
                    // Reusable routes are only a reconnect optimization. Prefer
                    // evicting a lingering closed route, then the oldest active
                    // route, rather than allowing rapid peer churn to retain an
                    // unbounded number of UDX socket references.
                    let evict = routes
                        .iter()
                        .min_by_key(|(_, route)| (route.expires_at.is_none(), route.generation))
                        .map(|(key, _)| *key);
                    if let Some(key) = evict {
                        routes.remove(&key);
                    }
                }
                routes.insert(
                    self.public_key,
                    ReusableRoute {
                        socket,
                        address,
                        generation: self.generation,
                        expires_at: None,
                    },
                );
            }
        }
    }
}

impl Drop for RouteLease {
    fn drop(&mut self) {
        const LINGER: Duration = Duration::from_secs(3);
        self.active.store(false, Ordering::Release);
        if let Ok(mut routes) = self.routes.lock()
            && let Some(route) = routes.get_mut(&self.public_key)
            && route.generation == self.generation
        {
            route.expires_at = Some(tokio::time::Instant::now() + LINGER);
        }
    }
}

/// Established encrypted connection to a peer.
///
/// Wraps a [`SecretStream`] over a UDX transport, keeping the underlying
/// socket alive for the connection's lifetime.
#[non_exhaustive]
pub struct PeerConnection {
    /// Encrypted bidirectional stream to the peer.
    pub stream: SecretStream<UdxAsyncStream>,
    /// Remote peer's public key.
    pub remote_public_key: [u8; 32],
    /// Remote peer's network address (used by server-side relay to connect data streams).
    pub remote_addr: Option<std::net::SocketAddr>,
    /// The UDX socket underlying this connection. Public so relay flows
    /// in downstream crates can reuse the control channel's socket for
    /// data streams (matching Node.js behaviour).
    pub socket: UdxSocket,
    _relay_task: Option<RelayTask>,
    late_lan: Option<Arc<late_lan::Session>>,
    _route_lease: Option<RouteLease>,
    _route_observation: Arc<RouteObservationState>,
}

/// Cloneable control for the blind-relay control task attached to a peer
/// connection.
///
/// This is primarily useful to connection managers performing a live UDX
/// relay-to-direct route migration. Aborting the relay handle does not touch
/// the peer's UDX/SecretStream transport.
#[derive(Clone)]
pub struct RelayConnectionHandle {
    abort: tokio::task::AbortHandle,
    active: Arc<AtomicBool>,
}

impl RelayConnectionHandle {
    /// Stop the relay control task and release its control connection.
    pub fn abort(&self) {
        self.active.store(false, Ordering::Release);
        self.abort.abort();
    }

    /// Whether relay control is still active for the connection.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

struct RelayTask {
    task: JoinHandle<()>,
    upgrade_task: Option<JoinHandle<()>>,
    active: Arc<AtomicBool>,
    // Keep a Protomux sender alive for the lifetime of the relay route.
    // Otherwise run_mux exits when setup drops the last Mux handle even
    // though the paired UDX data stream is still using the blind relay.
    _mux: Option<Mux>,
}

impl RelayTask {
    fn new(task: JoinHandle<()>) -> Self {
        Self {
            task,
            upgrade_task: None,
            active: Arc::new(AtomicBool::new(true)),
            _mux: None,
        }
    }

    fn set_mux(&mut self, mux: Mux) {
        self._mux = Some(mux);
    }

    fn handle(&self) -> RelayConnectionHandle {
        RelayConnectionHandle {
            abort: self.task.abort_handle(),
            active: Arc::clone(&self.active),
        }
    }

    fn set_upgrade_task(&mut self, task: JoinHandle<()>) {
        if let Some(old) = self.upgrade_task.replace(task) {
            old.abort();
        }
    }
}

impl Drop for RelayTask {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.task.abort();
        if let Some(task) = self.upgrade_task.take() {
            task.abort();
        }
    }
}

impl PeerConnection {
    /// Create a new peer connection from its components.
    pub fn new(
        stream: SecretStream<UdxAsyncStream>,
        remote_public_key: [u8; 32],
        socket: UdxSocket,
        relay_task: Option<JoinHandle<()>>,
    ) -> Self {
        Self {
            stream,
            remote_public_key,
            remote_addr: None,
            socket,
            _relay_task: relay_task.map(RelayTask::new),
            _route_lease: None,
            late_lan: None,
            _route_observation: Arc::new(RouteObservationState::default()),
        }
    }

    /// Create a new peer connection with a known remote address.
    pub fn with_remote_addr(
        stream: SecretStream<UdxAsyncStream>,
        remote_public_key: [u8; 32],
        remote_addr: std::net::SocketAddr,
        socket: UdxSocket,
        relay_task: Option<JoinHandle<()>>,
    ) -> Self {
        Self {
            stream,
            remote_public_key,
            remote_addr: Some(remote_addr),
            socket,
            _relay_task: relay_task.map(RelayTask::new),
            _route_lease: None,
            late_lan: None,
            _route_observation: Arc::new(RouteObservationState::default()),
        }
    }

    /// Obtain a candidate staging handle scoped to this Noise session and relay route.
    pub fn late_lan_rearm(&self) -> Option<LateLanRearm> {
        self.negotiable_lan_rearm()
            .filter(LateLanRearm::legacy_supported)
    }

    /// Obtain this relay session’s negotiated LAN staging capability, including refresh-only sessions.
    pub fn negotiable_lan_rearm(&self) -> Option<LateLanRearm> {
        self.late_lan.as_ref().map(late_lan::Session::handle)
    }

    /// Take a one-shot signal that resolves when the underlying UDX stream closes.
    ///
    /// Connection managers can use this to update retry/accounting state while
    /// another task owns the encrypted stream. The signal may be taken once.
    pub fn take_close_signal(&mut self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.stream.take_transport_close_receiver()
    }

    /// Return a cloneable transport control used to terminate this connection
    /// even when the encrypted stream has been moved to another owner.
    pub fn transport_control(&self) -> libudx::UdxStreamControl {
        self.stream.transport_control()
    }

    /// Observe selected authenticated candidate provenance for the current route.
    /// Constructors without selection evidence return an empty observation.
    pub fn route_observation_handle(&self) -> PeerRouteObservationHandle {
        PeerRouteObservationHandle::new(
            self.transport_control(),
            Arc::clone(&self._route_observation),
        )
    }

    /// Called only after authenticated SecretStream establishment for the exact
    /// selected candidate. Public ConnectResult construction conveys no evidence.
    pub(crate) fn record_local_candidate(&self, evidence: LocalCandidateEvidence) -> bool {
        let Some(route) = self.transport_control().route_snapshot() else {
            return false;
        };
        self.route_observation_handle()
            .publish_committed(route, evidence)
    }

    /// Return a cloneable writer for an immediate encrypted keepalive.
    ///
    /// Connection managers use this to probe liveness after a local network
    /// change without taking ownership of the application stream.
    pub fn keep_alive_handle(&mut self) -> crate::secret_stream::SecretStreamKeepAlive {
        self.stream.keep_alive_handle()
    }

    /// Whether this side initiated the authenticated Noise/SecretStream
    /// connection. This is the role bit HyperDHT's connection pool uses for
    /// deterministic duplicate arbitration.
    pub fn is_initiator(&self) -> bool {
        self.stream.is_initiator()
    }

    /// Consume a direct connection into the encrypted stream plus the socket
    /// lease needed to keep its UDX route alive.
    ///
    /// This is crate-internal glue for protocol services that immediately
    /// place an accepted HyperDHT connection under Protomux. Relay-backed
    /// connections intentionally stay opaque because moving their stream out
    /// would tear down the relay control task owned by `PeerConnection`.
    pub(crate) fn into_direct_stream(
        self,
    ) -> Result<(SecretStream<UdxAsyncStream>, UdxSocket), HyperDhtError> {
        if self._relay_task.is_some() {
            return Err(HyperDhtError::StreamEstablishment(
                "cannot detach a relayed peer connection from its relay control task".into(),
            ));
        }
        Ok((self.stream, self.socket))
    }

    /// Return the socket carrying the connection's current active UDX route.
    ///
    /// The public [`Self::socket`] field remains an establishment-time
    /// snapshot for compatibility; use this accessor after live migration.
    pub fn current_socket(&self) -> UdxSocket {
        self.transport_control()
            .current_socket()
            .unwrap_or_else(|| self.socket.clone())
    }

    /// Return the current active remote UDP address.
    ///
    /// The public [`Self::remote_addr`] field remains an establishment-time
    /// snapshot for compatibility.
    pub fn current_remote_addr(&self) -> Option<std::net::SocketAddr> {
        self.transport_control()
            .current_remote_addr()
            .or(self.remote_addr)
    }

    /// Whether this connection is still using its relay control path.
    pub fn is_relayed(&self) -> bool {
        self._relay_task
            .as_ref()
            .is_some_and(|relay| relay.active.load(Ordering::Acquire))
            && !self
                .negotiable_lan_rearm()
                .is_some_and(|handle| handle.is_on_promoted_route())
    }

    /// Return a cloneable handle for this connection's relay control task.
    /// Returns `None` for a direct connection.
    pub fn relay_handle(&self) -> Option<RelayConnectionHandle> {
        self._relay_task
            .as_ref()
            .filter(|relay| relay.active.load(Ordering::Acquire))
            .map(RelayTask::handle)
    }

    fn set_relay_upgrade_task(&mut self, task: JoinHandle<()>) {
        if let Some(relay) = self._relay_task.as_mut() {
            relay.set_upgrade_task(task);
        } else {
            task.abort();
        }
    }
}

/// Shared HyperDHT peer connection returned by [`HyperDhtConnectionPool`].
///
/// Node HyperDHT returns the same stream object for repeated client-side
/// `connect(..., { pool })` calls. Rust cannot change the existing owned
/// [`PeerConnection`] return type without breaking the published API, so the
/// additive pooled API represents that object identity as an `Arc`-backed
/// handle. Clones of this value refer to the exact same `PeerConnection`.
#[derive(Clone)]
pub struct PooledPeerConnection {
    inner: Arc<PooledPeerConnectionInner>,
}

struct PooledPeerConnectionInner {
    connection: tokio::sync::Mutex<PeerConnection>,
    control: libudx::UdxStreamControl,
    remote_public_key: [u8; 32],
    is_initiator: bool,
    refs: AtomicUsize,
    released: AtomicBool,
}

impl PooledPeerConnection {
    fn new(connection: PeerConnection) -> Self {
        let control = connection.transport_control();
        let remote_public_key = connection.remote_public_key;
        let is_initiator = connection.is_initiator();
        Self {
            inner: Arc::new(PooledPeerConnectionInner {
                connection: tokio::sync::Mutex::new(connection),
                control,
                remote_public_key,
                is_initiator,
                refs: AtomicUsize::new(0),
                released: AtomicBool::new(false),
            }),
        }
    }

    /// Lock and access the single pooled connection object.
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, PeerConnection> {
        self.inner.connection.lock().await
    }

    /// Remote peer key for this pooled connection.
    pub fn remote_public_key(&self) -> [u8; 32] {
        self.inner.remote_public_key
    }

    /// Whether the pooled connection is still transport-connected.
    pub fn is_connected(&self) -> bool {
        !self.inner.released.load(Ordering::Acquire) && self.inner.control.is_connected()
    }

    /// Whether this side initiated the pooled connection.
    pub fn is_initiator(&self) -> bool {
        self.inner.is_initiator
    }

    /// Increment the advisory pool reference count, matching
    /// `ConnectionRef.active()` in Node HyperDHT.
    pub fn active(&self) {
        self.inner.refs.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement the advisory pool reference count, saturating at zero.
    pub fn inactive(&self) {
        #[allow(deprecated, reason = "try_update requires Rust 1.95")]
        let _ = self
            .inner
            .refs
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |refs| {
                Some(refs.saturating_sub(1))
            });
    }

    /// Current advisory pool reference count.
    pub fn refs(&self) -> usize {
        self.inner.refs.load(Ordering::Relaxed)
    }

    /// Destroy the underlying pooled connection, matching
    /// `ConnectionRef.release()`.
    pub fn release(&self) {
        self.inner.released.store(true, Ordering::Release);
        self.inner.control.destroy();
    }

    /// Whether two pooled handles refer to the exact same connection object.
    pub fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

/// HyperDHT connection pool with client-side coalescing and deterministic
/// duplicate arbitration equivalent to `lib/connection-pool.js`.
#[derive(Clone, Default)]
pub struct HyperDhtConnectionPool {
    inner: Arc<HyperDhtConnectionPoolInner>,
}

const CONNECTION_POOL_STALE_SWEEP_THRESHOLD: usize = 1024;

#[derive(Default)]
struct HyperDhtConnectionPoolInner {
    entries: Mutex<std::collections::HashMap<[u8; 32], Weak<PooledPeerConnectionInner>>>,
    key_locks: Mutex<std::collections::HashMap<[u8; 32], Weak<tokio::sync::Mutex<()>>>>,
    connecting: AtomicUsize,
}

struct PoolConnectingGuard<'a>(&'a AtomicUsize);

impl Drop for PoolConnectingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl HyperDhtConnectionPool {
    /// Create an empty pool.
    pub fn new() -> Self {
        Self::default()
    }

    fn key_lock(&self, public_key: [u8; 32]) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .inner
            .key_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if locks.len() >= CONNECTION_POOL_STALE_SWEEP_THRESHOLD {
            locks.retain(|_, lock| lock.strong_count() > 0);
        }
        if let Some(lock) = locks.get(&public_key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(public_key, Arc::downgrade(&lock));
        lock
    }

    fn insert(&self, connection: PooledPeerConnection) {
        let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= CONNECTION_POOL_STALE_SWEEP_THRESHOLD {
            entries.retain(|_, connection| {
                connection.upgrade().is_some_and(|inner| {
                    !inner.released.load(Ordering::Acquire) && inner.control.is_connected()
                })
            });
        }
        entries.insert(
            connection.remote_public_key(),
            Arc::downgrade(&connection.inner),
        );
    }

    /// Return the pooled connection for `public_key`, if one is alive.
    pub fn get(&self, public_key: &[u8; 32]) -> Option<PooledPeerConnection> {
        let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        let inner = entries.get(public_key).and_then(Weak::upgrade);
        match inner {
            Some(inner)
                if !inner.released.load(Ordering::Acquire) && inner.control.is_connected() =>
            {
                Some(PooledPeerConnection { inner })
            }
            _ => {
                entries.remove(public_key);
                None
            }
        }
    }

    /// Whether this pool currently has a connected entry for `public_key`.
    pub fn has(&self, public_key: &[u8; 32]) -> bool {
        self.get(public_key).is_some()
    }

    /// Number of client connect operations currently being established.
    pub fn connecting(&self) -> usize {
        self.inner.connecting.load(Ordering::Relaxed)
    }

    /// Snapshot the currently connected pooled entries.
    pub fn connections(&self) -> Vec<PooledPeerConnection> {
        let keys: Vec<[u8; 32]> = self
            .inner
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect();
        keys.into_iter().filter_map(|key| self.get(&key)).collect()
    }

    /// Attach an already-established connection to the pool and apply the
    /// same duplicate tiebreak as Node HyperDHT's `_attachStream`.
    ///
    /// `local_public_key` is the connection's local Noise identity. If a
    /// duplicate loses arbitration it is destroyed and the existing pooled
    /// connection is returned.
    pub fn attach_connection(
        &self,
        local_public_key: [u8; 32],
        connection: PeerConnection,
    ) -> PooledPeerConnection {
        let candidate = PooledPeerConnection::new(connection);
        let remote_public_key = candidate.remote_public_key();

        if let Some(existing) = self.get(&remote_public_key) {
            let keep_new = candidate.is_initiator() == existing.is_initiator()
                || local_public_key.as_slice() > remote_public_key.as_slice();
            if keep_new {
                existing.release();
                self.insert(candidate.clone());
                return candidate;
            }
            candidate.release();
            return existing;
        }

        self.insert(candidate.clone());
        candidate
    }

    fn begin_connecting(&self) -> PoolConnectingGuard<'_> {
        self.inner.connecting.fetch_add(1, Ordering::Relaxed);
        PoolConnectingGuard(&self.inner.connecting)
    }
}

impl fmt::Debug for PeerConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerConnection")
            .field("remote_public_key", &&self.remote_public_key[..8])
            .field("remote_addr", &self.current_remote_addr())
            .field("relayed", &self.is_relayed())
            .finish_non_exhaustive()
    }
}

/// Configuration used by the server-side handshake and holepunch handler.
///
/// The callback shape matches HyperDHT's `holepunch(remoteFirewall,
/// localFirewall, remoteAddresses, localAddresses)` policy hook.
pub type HolepunchPolicy =
    Arc<dyn Fn(u64, u64, &[Ipv4Peer], &[Ipv4Peer]) -> bool + Send + Sync + 'static>;

/// Factory for a Noise IK handshake whose static secret stays owned by the
/// caller. The argument is `Some(remote_public_key)` for an initiator and
/// `None` for a responder, matching HyperDHT's `createHandshake` callback.
///
/// This is the noncustodial companion to passing a full [`KeyPair`]. The
/// factory may capture the static secret externally and return a ready
/// [`NoiseWrap`] without ever placing that secret in HyperDHT configuration.
pub type HandshakeFactory =
    Arc<dyn Fn(Option<[u8; 32]>) -> Result<NoiseWrap, HyperDhtError> + Send + Sync + 'static>;

/// Session metadata passed to a custom HyperDHT SecretStream factory.
///
/// This is the Rust counterpart of the options object passed to JavaScript's
/// `createSecretStream(isInitiator, rawStream, opts)` hook after Noise has
/// completed.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SecretStreamFactoryParams {
    /// Whether this side initiated the peer connection.
    pub is_initiator: bool,
    /// Noise transmit key for the established session.
    pub tx: [u8; 32],
    /// Noise receive key for the established session.
    pub rx: [u8; 32],
    /// Noise handshake hash used by SecretStream's identity header.
    pub handshake_hash: [u8; 64],
    /// Authenticated remote static public key.
    pub remote_public_key: [u8; 32],
    /// HyperDHT connection keepalive requested for the stream.
    pub keep_alive: Option<Duration>,
}

impl SecretStreamFactoryParams {
    /// Build factory parameters from a finalized Noise session.
    pub fn new(noise: &NoiseWrapResult, keep_alive: Option<Duration>) -> Self {
        Self {
            is_initiator: noise.is_initiator,
            tx: noise.tx,
            rx: noise.rx,
            handshake_hash: noise.handshake_hash,
            remote_public_key: noise.remote_public_key,
            keep_alive,
        }
    }
}

/// Future returned by a custom HyperDHT SecretStream factory.
pub type SecretStreamFactoryFuture = Pin<
    Box<dyn Future<Output = Result<SecretStream<UdxAsyncStream>, HyperDhtError>> + Send + 'static>,
>;

/// Custom encrypted-stream factory matching HyperDHT's `createSecretStream`.
///
/// The callback receives ownership of the connected raw UDX stream and may
/// construct/configure the concrete [`SecretStream`] before HyperDHT exposes
/// the peer connection.
pub type SecretStreamFactory = Arc<
    dyn Fn(UdxAsyncStream, SecretStreamFactoryParams) -> SecretStreamFactoryFuture
        + Send
        + Sync
        + 'static,
>;

/// Owned inputs passed to an external announce or unannounce signer.
///
/// The message has no signature yet. [`Self::announce_signable`] and
/// [`Self::unannounce_signable`] reproduce the exact bytes signed by the
/// JavaScript `Persistent.signAnnounce` / `signUnannounce` helpers.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AnnounceSignRequest {
    /// DHT target being announced.
    pub target: [u8; 32],
    /// Per-node write token from the query reply.
    pub token: [u8; 32],
    /// DHT node id that issued the token.
    pub node_id: [u8; 32],
    /// Unsigned announcement payload.
    pub message: AnnounceMessage,
}

impl AnnounceSignRequest {
    /// Build the namespaced signable used for ANNOUNCE.
    pub fn announce_signable(&self) -> Result<[u8; 64], HyperDhtError> {
        self.signable(&NS_ANNOUNCE)
    }

    /// Build the namespaced signable used for UNANNOUNCE.
    pub fn unannounce_signable(&self) -> Result<[u8; 64], HyperDhtError> {
        self.signable(&NS_UNANNOUNCE)
    }

    fn signable(&self, namespace: &[u8; 32]) -> Result<[u8; 64], HyperDhtError> {
        let peer =
            self.message.peer.as_ref().ok_or_else(|| {
                HyperDhtError::HandshakeFailed("announcement missing peer".into())
            })?;
        let peer_encoded = encode_hyper_peer_to_bytes(peer)?;
        let refresh = self.message.refresh.as_ref().map_or(&[][..], |v| &v[..]);
        Ok(ann_signable(
            &self.target,
            &self.token,
            &self.node_id,
            &peer_encoded,
            refresh,
            namespace,
        ))
    }
}

/// Boxed future returned by an external announcement signer.
pub type AnnounceSignerFuture =
    Pin<Box<dyn Future<Output = Result<[u8; 64], HyperDhtError>> + Send + 'static>>;

/// Async noncustodial ANNOUNCE/UNANNOUNCE signer.
///
/// The callback owns its signing key or external signer handle and HyperDHT
/// sees only the public peer identity and the resulting detached signature.
pub type AnnounceSigner =
    Arc<dyn Fn(AnnounceSignRequest) -> AnnounceSignerFuture + Send + Sync + 'static>;

/// Dynamic blind-relay selector matching HyperDHT's function-valued
/// `relayThrough` option. Returning `None` disables proactive relaying for the
/// current connection attempt.
pub type RelayThroughSelector = Arc<dyn Fn() -> Option<[u8; 32]> + Send + Sync + 'static>;

/// Future returned by a high-level HyperDHT server firewall callback.
pub type ServerFirewallFuture = Pin<Box<dyn Future<Output = bool> + Send + 'static>>;

/// Asynchronous admission callback for [`HyperDhtServer`].
///
/// Returning `true` silently rejects the incoming handshake, matching the
/// JavaScript server firewall contract.
pub type ServerFirewall =
    Arc<dyn Fn([u8; 32], NoisePayload, Ipv4Peer) -> ServerFirewallFuture + Send + Sync + 'static>;

/// Options for [`HyperDhtHandle::create_server`].
#[derive(Clone)]
#[non_exhaustive]
pub struct HyperDhtServerOptions {
    /// Asynchronous server-side firewall callback.
    pub firewall: Option<ServerFirewall>,
    /// Optional passive-holepunch admission policy.
    pub holepunch: Option<HolepunchPolicy>,
    /// Disable passive holepunch setup while retaining direct and relay paths.
    pub holepunch_enabled: bool,
    /// Static blind-relay public key selected by this server.
    pub relay_through: Option<[u8; 32]>,
    /// Candidate blind-relay keys; one is selected per handshake.
    pub relay_through_candidates: Vec<[u8; 32]>,
    /// Dynamic relay selector, taking precedence over candidate/static values.
    pub relay_through_selector: Option<RelayThroughSelector>,
    /// Keepalive interval for server-owned blind-relay connections.
    pub relay_keep_alive: Option<Duration>,
    /// Optional server-side connection pool.
    pub pool: Option<HyperDhtConnectionPool>,
    /// Noncustodial Noise responder factory.
    pub create_handshake: Option<HandshakeFactory>,
    /// Custom encrypted-stream factory, matching HyperDHT's
    /// `createSecretStream` server option.
    pub create_secret_stream: Option<SecretStreamFactory>,
    /// External ANNOUNCE signer for noncustodial servers.
    pub sign_announce: Option<AnnounceSigner>,
    /// External UNANNOUNCE signer for noncustodial servers.
    pub sign_unannounce: Option<AnnounceSigner>,
    /// Lifetime of unfinished authenticated server handshakes.
    pub handshake_clear_wait: Duration,
    /// Advertise validated local IPv4 addresses.
    pub share_local_address: bool,
    /// Advertise reusable-socket support.
    pub reusable_socket: bool,
}

impl Default for HyperDhtServerOptions {
    fn default() -> Self {
        Self {
            firewall: None,
            holepunch: None,
            holepunch_enabled: true,
            relay_through: None,
            relay_through_candidates: Vec::new(),
            relay_through_selector: None,
            relay_keep_alive: Some(Duration::from_secs(5)),
            pool: None,
            create_handshake: None,
            create_secret_stream: None,
            sign_announce: None,
            sign_unannounce: None,
            handshake_clear_wait: SERVER_HANDSHAKE_CLEAR_WAIT,
            share_local_address: true,
            reusable_socket: false,
        }
    }
}

/// Address metadata for a listening high-level HyperDHT server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HyperDhtServerAddress {
    /// Server identity used as the HyperDHT target.
    pub public_key: [u8; 32],
    /// Local DHT bind host, matching JavaScript `server.address().host`.
    pub host: String,
    /// Local DHT server-socket port.
    pub port: u16,
}

/// Configuration used by the server-side handshake and holepunch handler.
#[non_exhaustive]
pub struct ServerConfig {
    /// Server identity key pair.
    pub key_pair: KeyPair,
    /// Firewall mode advertised to connecting peers.
    pub firewall: u64,
    /// Advertise support for reconnecting over the same proven UDX socket.
    pub reusable_socket: bool,
    /// How long an unfinished authenticated server handshake remains eligible
    /// for holepunch continuation. Defaults to 10 seconds, matching
    /// HyperDHT's `handshakeClearWait`.
    pub handshake_clear_wait: Duration,
    /// Advertise local/private IPv4 addresses for the LAN shortcut. Defaults
    /// to `true`, matching HyperDHT's `shareLocalAddress` option.
    pub share_local_address: bool,
    /// Optional server-side holepunch policy. Returning `false` aborts the
    /// authenticated holepunch before any punch loop starts.
    pub holepunch: Option<HolepunchPolicy>,
    /// Whether automatic server-side holepunching is enabled. Set to `false`
    /// to match HyperDHT's special `createServer({ holepunch: false })` mode,
    /// which keeps direct/relay handling active but never creates a puncher.
    pub holepunch_enabled: bool,
    /// Optional noncustodial responder-handshake factory. When present, the
    /// static secret in [`Self::key_pair`] is ignored by the Noise handshake;
    /// only its public key is used for routing/server identity.
    pub create_handshake: Option<HandshakeFactory>,
    /// Optional custom SecretStream constructor used for accepted peers.
    pub create_secret_stream: Option<SecretStreamFactory>,
}

impl ServerConfig {
    /// Create a new server configuration.
    pub fn new(key_pair: KeyPair, firewall: u64) -> Self {
        Self {
            key_pair,
            firewall,
            reusable_socket: false,
            handshake_clear_wait: SERVER_HANDSHAKE_CLEAR_WAIT,
            share_local_address: true,
            holepunch: None,
            holepunch_enabled: true,
            create_handshake: None,
            create_secret_stream: None,
        }
    }

    /// Create a server config that owns only the public identity while the
    /// caller retains the static secret inside `create_handshake`.
    pub fn non_custodial(
        public_key: [u8; 32],
        firewall: u64,
        create_handshake: HandshakeFactory,
    ) -> Self {
        let mut config = Self::new(public_only_key_pair(public_key), firewall);
        config.create_handshake = Some(create_handshake);
        config
    }
}

// ── Bootstrap defaults ────────────────────────────────────────────────────────

/// The three public HyperDHT bootstrap nodes (from `hyperdht/lib/constants.js`).
///
/// Format: `suggestedIP@hostname:port`.  `parse_bootstrap_str`
/// extracts the IP before `@`, so these work without DNS resolution.
pub const DEFAULT_BOOTSTRAP: [&str; 3] = [
    "88.99.3.86@node1.hyperdht.org:49737",
    "142.93.90.113@node2.hyperdht.org:49737",
    "138.68.147.8@node3.hyperdht.org:49737",
];

fn hyperdht_filter_node(node: &Ipv4Peer) -> bool {
    !((node.port == 49738 && matches!(node.host.as_str(), "134.209.28.98" | "167.99.142.185"))
        || (node.port == 9400 && node.host == "35.233.47.252")
        || node.host == "150.136.142.116")
}

#[derive(Clone, Copy)]
struct LocalCandidateScope<'a> {
    endpoints: &'a [std::net::SocketAddrV4],
    current: &'a (dyn Fn() -> bool + Sync),
}
impl LocalCandidateScope<'_> {
    fn is_current(self) -> bool {
        (self.current)()
    }
}

// ── Config ────────────────────────────────────────────────────────────────────

/// Per-connect options for [`HyperDhtHandle::connect_with_options`].
///
/// Defaults match Node HyperDHT: same-NAT LAN-shortcut enabled and no
/// proactive `relayThrough` request.
#[derive(Clone)]
#[non_exhaustive]
pub struct ConnectOpts {
    /// Allow the same-NAT LAN-shortcut. When `false`, the receiver
    /// ignores any loopback/private addresses the server advertised in
    /// its `addresses4` and dials only the public address. Set this to
    /// `false` to force the real-network code path under test.
    pub local_connection: bool,
    /// Optional blind-relay public key, matching Node HyperDHT's
    /// `opts.relayThrough`. When set, the relay token is generated once for
    /// the full connection attempt and carried in the Noise payload.
    pub relay_through: Option<[u8; 32]>,
    /// Candidate blind-relay public keys. When non-empty, one candidate is
    /// chosen randomly for each connection attempt, matching JavaScript's
    /// array-valued `relayThrough` option.
    pub relay_through_candidates: Vec<[u8; 32]>,
    /// Dynamic blind-relay selector. This has precedence over
    /// [`Self::relay_through_candidates`] and [`Self::relay_through`], matching
    /// JavaScript's function-valued `relayThrough` form.
    pub relay_through_selector: Option<RelayThroughSelector>,
    /// Reuse a previously proven UDX socket/route for this peer when both
    /// sides advertise support. Disabled by default, matching HyperDHT.
    pub reusable_socket: bool,
    /// Keepalive interval for a blind-relay control connection. `None` uses
    /// the HyperDHT instance default; zero maps to the JS 5s fallback.
    pub relay_keep_alive: Option<Duration>,
    /// Open HyperDHT's low-TTL "fast open" UDP session to the server address
    /// before the first holepunch probe. Enabled by default, matching
    /// `connect(..., { fastOpen: true })`; set to `false` to match
    /// `fastOpen: false`.
    pub fast_open: bool,
    /// Optional client-side holepunch policy. Returning `false` sends an
    /// authenticated `ERROR_ABORTED` reply to the server and fails the
    /// connection with `HOLEPUNCH_ABORTED`.
    pub holepunch: Option<HolepunchPolicy>,
    /// Optional noncustodial initiator-handshake factory. When set, the
    /// caller-provided local [`KeyPair`] contributes only its public identity;
    /// the factory owns and applies the actual static secret.
    pub create_handshake: Option<HandshakeFactory>,
    /// Custom encrypted-stream factory, matching HyperDHT's client-side
    /// `createSecretStream` option.
    pub create_secret_stream: Option<SecretStreamFactory>,
}

/// Options for [`HyperDhtHandle::create_raw_stream_with_options`].
///
/// These mirror the transport-level options HyperDHT forwards to
/// `udx.createStream()`. Firewall routing is attached later when a raw stream
/// is bound to a concrete socket/remote id, so the creation-time knobs here
/// are the options that are meaningful before that route exists.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct RawStreamOptions {
    /// Enable udx-native compatible framed read coalescing.
    pub framed: bool,
    /// Optional initial reliable send sequence number.
    pub seq: Option<u32>,
}

impl Default for ConnectOpts {
    fn default() -> Self {
        Self {
            local_connection: true,
            relay_through: None,
            relay_through_candidates: Vec::new(),
            relay_through_selector: None,
            reusable_socket: false,
            relay_keep_alive: None,
            fast_open: true,
            holepunch: None,
            create_handshake: None,
            create_secret_stream: None,
        }
    }
}

impl fmt::Debug for ConnectOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectOpts")
            .field("local_connection", &self.local_connection)
            .field("relay_through", &self.relay_through)
            .field("relay_through_candidates", &self.relay_through_candidates)
            .field(
                "relay_through_selector",
                &self.relay_through_selector.as_ref().map(|_| "<callback>"),
            )
            .field("reusable_socket", &self.reusable_socket)
            .field("relay_keep_alive", &self.relay_keep_alive)
            .field("fast_open", &self.fast_open)
            .field("holepunch", &self.holepunch.as_ref().map(|_| "<callback>"))
            .field(
                "create_handshake",
                &self.create_handshake.as_ref().map(|_| "<callback>"),
            )
            .field(
                "create_secret_stream",
                &self.create_secret_stream.as_ref().map(|_| "<callback>"),
            )
            .finish()
    }
}

fn select_relay_through(opts: &ConnectOpts) -> Option<[u8; 32]> {
    if let Some(selector) = &opts.relay_through_selector {
        return selector();
    }
    if !opts.relay_through_candidates.is_empty() {
        let index = (random::<u64>() as usize) % opts.relay_through_candidates.len();
        return Some(opts.relay_through_candidates[index]);
    }
    opts.relay_through
}

#[derive(Debug, Clone)]
/// Configuration for a HyperDHT instance.
#[non_exhaustive]
pub struct HyperDhtConfig {
    /// DHT transport and bootstrap settings.
    pub dht: DhtConfig,
    /// Persistent storage settings for stored records.
    pub persistent: PersistentConfig,
    /// SecretStream keepalive interval for established peer connections.
    /// Defaults to 5 seconds, matching HyperDHT. `None` disables it.
    pub connection_keep_alive: Option<Duration>,
    /// SecretStream keepalive interval for blind-relay control connections.
    /// Defaults to 5 seconds. `None` disables it.
    pub relay_keep_alive: Option<Duration>,
    /// Minimum interval between randomized NAT punches for this HyperDHT
    /// instance. Defaults to 20 seconds, matching HyperDHT.
    pub random_punch_interval: Duration,
    /// Defer the first randomized punch by `random_punch_interval` after
    /// startup, matching HyperDHT's `deferRandomPunch` option.
    pub defer_random_punch: bool,
    /// Portable interface-snapshot interval used to detect local network
    /// changes automatically. `None` disables automatic detection.
    pub network_watch_interval: Option<Duration>,
    /// Explicit default identity for this HyperDHT instance.
    ///
    /// Matches Node HyperDHT's top-level `keyPair` option and takes
    /// precedence over [`Self::seed`]. When neither is supplied a random
    /// identity is generated when the instance is spawned.
    pub key_pair: Option<KeyPair>,
    /// Optional deterministic seed for the instance default identity.
    ///
    /// Matches Node HyperDHT's top-level `seed` option. Ignored when
    /// [`Self::key_pair`] is set.
    pub seed: Option<[u8; 32]>,
}

impl Default for HyperDhtConfig {
    fn default() -> Self {
        let dht = DhtConfig {
            port: 49_737,
            bootstrap: DEFAULT_BOOTSTRAP.iter().map(|s| (*s).to_string()).collect(),
            filter_node: Some(hyperdht_filter_node),
            ..DhtConfig::default()
        };
        Self {
            dht,
            persistent: PersistentConfig::default(),
            connection_keep_alive: Some(Duration::from_secs(5)),
            relay_keep_alive: Some(Duration::from_secs(5)),
            random_punch_interval: Duration::from_secs(20),
            defer_random_punch: false,
            network_watch_interval: Some(Duration::from_secs(5)),
            key_pair: None,
            seed: None,
        }
    }
}

impl HyperDhtConfig {
    /// Create a config pre-populated with the public HyperDHT bootstrap nodes.
    ///
    /// This is the typical starting point for connecting to the live network.
    /// `DhtConfig::default()` intentionally keeps `bootstrap` empty so that
    /// unit tests can run without network access.
    pub fn with_public_bootstrap() -> Self {
        Self::default()
    }

    /// Construct an isolated HyperDHT config for local/offline tests.
    pub fn isolated() -> Self {
        let mut cfg = Self::default();
        cfg.dht.bootstrap.clear();
        cfg.dht.port = 0;
        cfg
    }
}

// ── Plugin requests ──────────────────────────────────────────────────────────

/// Incoming request for a registered HyperDHT 6.33 plugin.
///
/// `request` is the decoded plugin envelope. `outer` is the underlying DHT
/// request and can be answered with [`UserRequest::reply`], rejected with
/// [`UserRequest::error`], or intentionally ignored with [`UserRequest::release`].
#[non_exhaustive]
pub struct PluginRequestEvent {
    /// Decoded plugin name, version, command, and optional payload.
    pub request: PluginRequest,
    /// Underlying DHT request used to send the plugin response.
    pub outer: UserRequest,
    _admission: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Drop for PluginRequestEvent {
    fn drop(&mut self) {
        // A plugin handler that simply returns is silent in HyperDHT. If the
        // handler already replied or errored this is a no-op because the
        // underlying reply channel has already been consumed.
        self.outer.release();
    }
}

/// Options forwarded to dht-rpc for a one-shot plugin request.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PluginRequestOptions {
    /// IPv4 packet TTL used for the request and retries.
    pub ttl: Option<u32>,
    /// Whether dht-rpc retries the request. Defaults to `true`.
    pub retry: bool,
    /// Optional exact UDX socket used for the request and its reply.
    pub socket: Option<UdxSocket>,
}

impl Default for PluginRequestOptions {
    fn default() -> Self {
        Self {
            ttl: None,
            retry: true,
            socket: None,
        }
    }
}

impl PluginRequestOptions {
    /// Create request options using dht-rpc defaults.
    pub fn new() -> Self {
        Self::default()
    }
}

struct PluginRegistration {
    version: u64,
    tx: mpsc::UnboundedSender<PluginRequestEvent>,
    admission: Arc<Semaphore>,
}

const MAX_INFLIGHT_PLUGIN_REQUESTS: usize = 256;

// ── AdminRequest ──────────────────────────────────────────────────────────────

enum AdminRequest {
    PersistentStats {
        reply: oneshot::Sender<PersistentStats>,
    },
    RegisterPlugin {
        name: String,
        version: u64,
        tx: mpsc::UnboundedSender<PluginRequestEvent>,
        reply: oneshot::Sender<()>,
    },
    UnregisterPlugin {
        name: String,
        reply: oneshot::Sender<()>,
    },
}

/// HyperDHT holepunch counters matching `dht.stats.punches`.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HyperDhtPunchStats {
    /// Consistent-NAT punch attempts.
    pub consistent: u64,
    /// Randomized-NAT punch attempts.
    pub random: u64,
    /// Connections that can open directly without punching.
    pub open: u64,
    /// Passive randomized punches deferred with `TRY_LATER`.
    pub try_later: u64,
    /// Relayed handshakes that observed `TRY_LATER` at least once.
    pub try_later_relayed_handshakes_at_least_once: u64,
}

/// HyperDHT blind-relay counters matching `dht.stats.relaying`.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HyperDhtRelayingStats {
    /// Blind-relay pair attempts.
    pub attempts: u64,
    /// Blind-relay pairs established successfully.
    pub successes: u64,
    /// Blind-relay attempts that aborted before pairing.
    pub aborts: u64,
}

/// HyperDHT socket-pool lifecycle counters matching `dht.stats.socketPool`.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HyperDhtSocketPoolStats {
    /// Sockets admitted to the pool.
    pub sockets_added: u64,
    /// Previously-admitted sockets removed from the pool.
    pub sockets_removed: u64,
}

/// Combined HyperDHT and inherited dht-rpc statistics snapshot.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HyperDhtStats {
    /// Inherited dht-rpc query counters.
    pub queries: DhtQueryStats,
    /// Inherited dht-rpc request and internal-command counters.
    pub requests: crate::io::IoStats,
    /// HyperDHT direct and NAT-punch counters.
    pub punches: HyperDhtPunchStats,
    /// HyperDHT blind-relay counters.
    pub relaying: HyperDhtRelayingStats,
    /// HyperDHT holepunch socket-pool counters.
    pub socket_pool: HyperDhtSocketPoolStats,
}

#[derive(Default)]
struct HyperDhtStatsCounters {
    punch_consistent: AtomicU64,
    punch_random: AtomicU64,
    punch_open: AtomicU64,
    punch_try_later: AtomicU64,
    punch_try_later_relayed_handshakes_at_least_once: AtomicU64,
    relay_attempts: AtomicU64,
    relay_successes: AtomicU64,
    relay_aborts: AtomicU64,
}

impl HyperDhtStatsCounters {
    fn record_punch(&self, kind: PunchKind) {
        match kind {
            PunchKind::Consistent => self.punch_consistent.fetch_add(1, Ordering::Relaxed),
            PunchKind::Random => self.punch_random.fetch_add(1, Ordering::Relaxed),
        };
    }

    fn record_try_later(&self, relayed: bool, counted: &mut bool) {
        self.punch_try_later.fetch_add(1, Ordering::Relaxed);
        if relayed && !*counted {
            *counted = true;
            self.punch_try_later_relayed_handshakes_at_least_once
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn snapshot(
        &self,
        queries: DhtQueryStats,
        requests: crate::io::IoStats,
        socket_pool: (u64, u64),
    ) -> HyperDhtStats {
        HyperDhtStats {
            queries,
            requests,
            punches: HyperDhtPunchStats {
                consistent: self.punch_consistent.load(Ordering::Relaxed),
                random: self.punch_random.load(Ordering::Relaxed),
                open: self.punch_open.load(Ordering::Relaxed),
                try_later: self.punch_try_later.load(Ordering::Relaxed),
                try_later_relayed_handshakes_at_least_once: self
                    .punch_try_later_relayed_handshakes_at_least_once
                    .load(Ordering::Relaxed),
            },
            relaying: HyperDhtRelayingStats {
                attempts: self.relay_attempts.load(Ordering::Relaxed),
                successes: self.relay_successes.load(Ordering::Relaxed),
                aborts: self.relay_aborts.load(Ordering::Relaxed),
            },
            socket_pool: HyperDhtSocketPoolStats {
                sockets_added: socket_pool.0,
                sockets_removed: socket_pool.1,
            },
        }
    }
}

// ── HyperDhtHandle ────────────────────────────────────────────────────────────

#[derive(Clone)]
/// Main public HyperDHT API handle.
pub struct HyperDhtHandle {
    dht: DhtHandle,
    default_key_pair: KeyPair,
    bind_host: Arc<str>,
    runtime_handle: Arc<libudx::RuntimeHandle>,
    active_connections: Arc<Mutex<Vec<libudx::UdxStreamControl>>>,
    setup_registry: Arc<setup_retirement::SetupRegistry>,
    raw_streams: Arc<Mutex<Vec<libudx::UdxStreamControl>>>,
    router: Arc<Mutex<Router>>,
    server_tx: mpsc::UnboundedSender<ServerEvent>,
    server_routes: ServerEventRoutes,
    server_controls: ServerControlRoutes,
    admin_tx: mpsc::UnboundedSender<AdminRequest>,
    current_relay_addresses: Arc<Mutex<Vec<Ipv4Peer>>>,
    current_relays: Arc<Mutex<Vec<RelayInfo>>>,
    server_reply_sockets: ServerReplySockets,
    connection_keep_alive: Option<Duration>,
    relay_keep_alive: Option<Duration>,
    reusable_routes: ReusableRoutes,
    relay_address_cache: Arc<Mutex<RelayAddressCache>>,
    next_route_generation: Arc<AtomicU64>,
    random_punch_limiter: Arc<crate::holepuncher::RandomPunchLimiter>,
    network_generation: Arc<AtomicU64>,
    network_tx: broadcast::Sender<u64>,
    validated_local_addresses: Arc<Mutex<LocalAddressValidationCache>>,
    listening_targets: Arc<Mutex<HashSet<[u8; 32]>>>,
    connectable: Arc<AtomicBool>,
    destroyed: Arc<AtomicBool>,
    stats_counters: Arc<HyperDhtStatsCounters>,
    socket_pool_stats: Arc<SocketPoolStatsCounters>,
}

type ServerReplySockets = Arc<Mutex<std::collections::HashMap<Vec<u8>, UdxSocket>>>;
type ServerEventRoutes =
    Arc<Mutex<std::collections::HashMap<[u8; 32], mpsc::UnboundedSender<ServerEvent>>>>;
type ServerControlRoutes =
    Arc<Mutex<std::collections::HashMap<[u8; 32], mpsc::UnboundedSender<HyperDhtServerCommand>>>>;

fn server_event_sender(
    fallback: &mpsc::UnboundedSender<ServerEvent>,
    routes: &ServerEventRoutes,
    target: Option<&[u8; 32]>,
) -> mpsc::UnboundedSender<ServerEvent> {
    target
        .and_then(|target| routes.lock().ok()?.get(target).cloned())
        .unwrap_or_else(|| fallback.clone())
}

const MAX_INFLIGHT_SERVER_HANDSHAKES: usize = 256;
const MAX_DUPLICATE_HANDSHAKES_PER_NOISE: usize = 32;
const MAX_INFLIGHT_SERVER_HOLEPUNCHES: usize = 512;
const MAX_STAGED_PASSIVE_SERVER_ROUTES: usize = 256;
const MAX_ACTIVE_SERVER_SESSIONS: usize = 2048;
const SERVER_REQUEST_REPLY_TIMEOUT: Duration = Duration::from_secs(15);

struct PendingServerHandshake {
    req: UserRequest,
    inbound_mode: u64,
    inbound_relay_address: Option<Ipv4Peer>,
    inbound_tid: u16,
    target: Option<NodeId>,
}

type PendingServerHandshakes =
    Arc<Mutex<std::collections::HashMap<Vec<u8>, Vec<PendingServerHandshake>>>>;

#[derive(Default)]
struct HyperDhtServerState {
    listening: bool,
    suspended: bool,
    closed: bool,
    address: Option<HyperDhtServerAddress>,
    relay_addresses: Vec<Ipv4Peer>,
}

#[derive(Clone)]
enum HighLevelServerIdentity {
    Custodial(KeyPair),
    NonCustodial {
        public_key: [u8; 32],
        sign_announce: AnnounceSigner,
        sign_unannounce: AnnounceSigner,
    },
}

impl HighLevelServerIdentity {
    fn public_key(&self) -> [u8; 32] {
        match self {
            Self::Custodial(key_pair) => key_pair.public_key,
            Self::NonCustodial { public_key, .. } => *public_key,
        }
    }

    fn engine_key_pair(&self) -> KeyPair {
        match self {
            Self::Custodial(key_pair) => key_pair.clone(),
            Self::NonCustodial { public_key, .. } => public_only_key_pair(*public_key),
        }
    }

    fn secret_key(&self) -> Option<&[u8; 64]> {
        match self {
            Self::Custodial(key_pair) => Some(&key_pair.secret_key),
            Self::NonCustodial { .. } => None,
        }
    }

    fn announce_signer(&self) -> Option<&AnnounceSigner> {
        match self {
            Self::Custodial(_) => None,
            Self::NonCustodial { sign_announce, .. } => Some(sign_announce),
        }
    }

    fn unannounce_signer(&self) -> Option<&AnnounceSigner> {
        match self {
            Self::Custodial(_) => None,
            Self::NonCustodial {
                sign_unannounce, ..
            } => Some(sign_unannounce),
        }
    }
}

enum HyperDhtServerCommand {
    Refresh,
    Suspend(oneshot::Sender<Result<(), HyperDhtError>>),
    Resume(oneshot::Sender<Result<(), HyperDhtError>>),
    Close(Option<oneshot::Sender<Result<(), HyperDhtError>>>),
}

#[derive(Default)]
struct HighLevelServerAnnouncer {
    relays: Vec<RelayInfo>,
    relay_addresses: Vec<Ipv4Peer>,
    closest_nodes: Vec<Ipv4Peer>,
    relay_generations: [HashMap<String, Ipv4Peer>; 3],
    ticks: u32,
}

impl HighLevelServerAnnouncer {
    fn update(&mut self, snapshot: ServerAnnounceSnapshot) -> Vec<Ipv4Peer> {
        self.relay_generations.rotate_left(1);
        self.relay_generations[2].clear();
        for relay in &snapshot.relays {
            self.relay_generations[2].insert(
                format!("{}:{}", relay.relay_address.host, relay.relay_address.port),
                relay.relay_address.clone(),
            );
        }
        self.relays = snapshot.relays;
        self.relay_addresses = snapshot.relay_addresses;
        self.closest_nodes = snapshot.result.closest_nodes;
        self.ticks = 0;

        self.relay_generations[1]
            .iter()
            .filter(|(key, _)| !self.relay_generations[2].contains_key(*key))
            .map(|(_, relay)| relay.clone())
            .collect()
    }

    fn is_relay(&self, peer: &Ipv4Peer) -> bool {
        let key = format!("{}:{}", peer.host, peer.port);
        self.relay_generations
            .iter()
            .any(|generation| generation.contains_key(&key))
    }

    fn current_relays(&self) -> Vec<Ipv4Peer> {
        self.relay_generations[2].values().cloned().collect()
    }
}

const MAX_PENDING_SERVER_CONNECTIONS: usize = 256;
const MAX_INFLIGHT_HIGH_LEVEL_SERVER_ESTABLISHMENTS: usize = 256;

/// High-level HyperDHT server handle corresponding to JavaScript `createServer()`.
pub struct HyperDhtServer {
    dht: HyperDhtHandle,
    options: HyperDhtServerOptions,
    state: Arc<Mutex<HyperDhtServerState>>,
    command_tx: Mutex<Option<mpsc::UnboundedSender<HyperDhtServerCommand>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    connections_tx: mpsc::Sender<PeerConnection>,
    connections_rx: tokio::sync::Mutex<mpsc::Receiver<PeerConnection>>,
    pooled_tx: mpsc::Sender<PooledPeerConnection>,
    pooled_rx: tokio::sync::Mutex<mpsc::Receiver<PooledPeerConnection>>,
}

impl HyperDhtServer {
    fn new(dht: HyperDhtHandle, options: HyperDhtServerOptions) -> Self {
        let (connections_tx, connections_rx) = mpsc::channel(MAX_PENDING_SERVER_CONNECTIONS);
        let (pooled_tx, pooled_rx) = mpsc::channel(MAX_PENDING_SERVER_CONNECTIONS);
        Self {
            dht,
            options,
            state: Arc::new(Mutex::new(HyperDhtServerState::default())),
            command_tx: Mutex::new(None),
            task: Mutex::new(None),
            connections_tx,
            connections_rx: tokio::sync::Mutex::new(connections_rx),
            pooled_tx,
            pooled_rx: tokio::sync::Mutex::new(pooled_rx),
        }
    }

    /// Start listening with this HyperDHT instance's default identity.
    pub async fn listen(&self) -> Result<(), HyperDhtError> {
        self.listen_identity(HighLevelServerIdentity::Custodial(
            self.dht.default_key_pair.clone(),
        ))
        .await
    }

    /// Start listening with an explicit custodial identity.
    pub async fn listen_with_key_pair(&self, key_pair: KeyPair) -> Result<(), HyperDhtError> {
        self.listen_identity(HighLevelServerIdentity::Custodial(key_pair))
            .await
    }

    /// Start a noncustodial server whose private key remains in caller callbacks.
    pub async fn listen_non_custodial(&self, public_key: [u8; 32]) -> Result<(), HyperDhtError> {
        if self.options.create_handshake.is_none() {
            return Err(HyperDhtError::HandshakeFailed(
                "noncustodial server requires create_handshake".into(),
            ));
        }
        let sign_announce = self.options.sign_announce.clone().ok_or_else(|| {
            HyperDhtError::HandshakeFailed("noncustodial server requires sign_announce".into())
        })?;
        let sign_unannounce = self.options.sign_unannounce.clone().ok_or_else(|| {
            HyperDhtError::HandshakeFailed("noncustodial server requires sign_unannounce".into())
        })?;
        self.listen_identity(HighLevelServerIdentity::NonCustodial {
            public_key,
            sign_announce,
            sign_unannounce,
        })
        .await
    }

    async fn listen_identity(
        &self,
        identity: HighLevelServerIdentity,
    ) -> Result<(), HyperDhtError> {
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| HyperDhtError::ChannelClosed)?;
            if state.closed {
                return Err(HyperDhtError::Destroyed);
            }
            if state.listening {
                return Err(HyperDhtError::AlreadyListening);
            }
            state.listening = true;
            state.suspended = false;
        }

        let target = hash(&identity.public_key());
        if let Err(err) = self.dht.try_register_server(&target) {
            if let Ok(mut state) = self.state.lock() {
                state.listening = false;
            }
            return Err(err);
        }
        let event_rx = match self.dht.subscribe_server_events(target) {
            Ok(rx) => rx,
            Err(err) => {
                self.dht.unregister_server(&target);
                if let Ok(mut state) = self.state.lock() {
                    state.listening = false;
                }
                return Err(err);
            }
        };

        let (command_tx, command_rx) = mpsc::unbounded_channel();
        if let Err(err) = self.dht.register_server_control(target, command_tx.clone()) {
            self.dht.unsubscribe_server_events(&target);
            self.dht.unregister_server(&target);
            if let Ok(mut state) = self.state.lock() {
                state.listening = false;
            }
            return Err(err);
        }
        *self
            .command_tx
            .lock()
            .map_err(|_| HyperDhtError::ChannelClosed)? = Some(command_tx);
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(run_high_level_server(
            self.dht.clone(),
            self.options.clone(),
            identity,
            target,
            event_rx,
            command_rx,
            Arc::clone(&self.state),
            self.connections_tx.clone(),
            self.pooled_tx.clone(),
            ready_tx,
        ));
        *self.task.lock().map_err(|_| HyperDhtError::ChannelClosed)? = Some(task);

        let result = ready_rx.await.map_err(|_| HyperDhtError::ChannelClosed)?;
        if result.is_err() {
            if let Ok(mut slot) = self.command_tx.lock() {
                *slot = None;
            }
            if let Some(task) = self.task.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = task.await;
            }
        }
        result
    }

    /// Receive the next owned server connection.
    pub async fn accept(&self) -> Option<PeerConnection> {
        self.connections_rx.lock().await.recv().await
    }

    /// Receive the next server connection after pool arbitration.
    pub async fn accept_pooled(&self) -> Option<PooledPeerConnection> {
        self.pooled_rx.lock().await.recv().await
    }

    /// Whether the server is registered as a listener.
    pub fn listening(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.listening)
            .unwrap_or(false)
    }

    /// Whether the server is listening and not suspended.
    pub fn online(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.listening && !state.suspended && !state.closed)
            .unwrap_or(false)
    }

    /// Whether the server has been permanently closed.
    pub fn closed(&self) -> bool {
        self.state.lock().map(|state| state.closed).unwrap_or(true)
    }

    /// Current server identity and bound DHT port.
    pub fn address(&self) -> Option<HyperDhtServerAddress> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.address.clone())
    }

    /// Public key of the listening server identity.
    pub fn public_key(&self) -> Option<[u8; 32]> {
        self.address().map(|address| address.public_key)
    }

    /// Current forwarding addresses owned by this server's announcer.
    pub fn relay_addresses(&self) -> Vec<Ipv4Peer> {
        self.state
            .lock()
            .map(|state| state.relay_addresses.clone())
            .unwrap_or_default()
    }

    /// Request an immediate announcement refresh.
    pub fn refresh(&self) {
        if let Ok(slot) = self.command_tx.lock()
            && let Some(tx) = slot.as_ref()
        {
            let _ = tx.send(HyperDhtServerCommand::Refresh);
        }
    }

    /// Suspend this listener and unannounce its server record.
    pub async fn suspend(&self) -> Result<(), HyperDhtError> {
        self.send_control(HyperDhtServerCommand::Suspend).await
    }

    /// Resume this listener and republish its server record.
    pub async fn resume(&self) -> Result<(), HyperDhtError> {
        self.send_control(HyperDhtServerCommand::Resume).await
    }

    async fn send_control(
        &self,
        make: fn(oneshot::Sender<Result<(), HyperDhtError>>) -> HyperDhtServerCommand,
    ) -> Result<(), HyperDhtError> {
        let tx = self
            .command_tx
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .ok_or(HyperDhtError::Destroyed)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(make(reply_tx))
            .map_err(|_| HyperDhtError::ChannelClosed)?;
        reply_rx.await.map_err(|_| HyperDhtError::ChannelClosed)?
    }

    /// Close the server, unannounce it, and release its identity target.
    pub async fn close(&self) -> Result<(), HyperDhtError> {
        let tx = self.command_tx.lock().ok().and_then(|slot| slot.clone());
        if let Some(tx) = tx {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(HyperDhtServerCommand::Close(Some(reply_tx)))
                .is_ok()
            {
                let result = reply_rx.await.map_err(|_| HyperDhtError::ChannelClosed)?;
                if let Some(task) = self.task.lock().ok().and_then(|mut slot| slot.take()) {
                    let _ = task.await;
                }
                return result;
            }
        }
        if let Ok(mut state) = self.state.lock() {
            state.listening = false;
            state.closed = true;
        }
        Ok(())
    }
}

impl Drop for HyperDhtServer {
    fn drop(&mut self) {
        if let Ok(slot) = self.command_tx.lock()
            && let Some(tx) = slot.as_ref()
        {
            let _ = tx.send(HyperDhtServerCommand::Close(None));
        }
    }
}

struct HighLevelServerRelayRequest {
    public_key: [u8; 32],
    token: [u8; 32],
    is_initiator: bool,
    address_hints: Vec<Ipv4Peer>,
}

fn select_high_level_server_relay(options: &HyperDhtServerOptions) -> Option<[u8; 32]> {
    if let Some(selector) = &options.relay_through_selector {
        return selector();
    }
    if !options.relay_through_candidates.is_empty() {
        let index = (random::<u64>() as usize) % options.relay_through_candidates.len();
        return Some(options.relay_through_candidates[index]);
    }
    options.relay_through
}

fn deliver_high_level_server_connection(
    options: &HyperDhtServerOptions,
    local_public_key: [u8; 32],
    connection: PeerConnection,
    connections_tx: &mpsc::Sender<PeerConnection>,
    pooled_tx: &mpsc::Sender<PooledPeerConnection>,
) {
    if let Some(pool) = &options.pool {
        let remote = connection.remote_public_key;
        let previous = pool.get(&remote);
        let pooled = pool.attach_connection(local_public_key, connection);
        if previous
            .as_ref()
            .is_some_and(|existing| existing.same_connection(&pooled))
        {
            return;
        }
        if pooled_tx.try_send(pooled.clone()).is_err() {
            pooled.release();
        }
        return;
    }

    if let Err(err) = connections_tx.try_send(connection) {
        err.into_inner().transport_control().destroy();
    }
}

async fn announce_high_level_server(
    dht: &HyperDhtHandle,
    identity: &HighLevelServerIdentity,
    announcer: &mut HighLevelServerAnnouncer,
    state: &Arc<Mutex<HyperDhtServerState>>,
) -> Result<(), HyperDhtError> {
    let snapshot = dht
        .announce_server_snapshot(
            identity.public_key(),
            identity.secret_key(),
            identity.announce_signer(),
            &announcer.closest_nodes,
        )
        .await?;
    let removed = announcer.update(snapshot);
    if let Ok(mut state) = state.lock() {
        state.relay_addresses = announcer.relay_addresses.clone();
    }
    dht.unannounce_server_relays(
        hash(&identity.public_key()),
        identity.public_key(),
        identity.secret_key(),
        identity.unannounce_signer(),
        &removed,
    )
    .await;
    Ok(())
}

async fn unannounce_high_level_server(
    dht: &HyperDhtHandle,
    identity: &HighLevelServerIdentity,
    announcer: &HighLevelServerAnnouncer,
) -> Result<(), HyperDhtError> {
    let target = hash(&identity.public_key());
    dht.unannounce_server_relays(
        target,
        identity.public_key(),
        identity.secret_key(),
        identity.unannounce_signer(),
        &announcer.current_relays(),
    )
    .await;
    Ok(())
}

async fn handle_high_level_server_command(
    command: HyperDhtServerCommand,
    dht: &HyperDhtHandle,
    identity: &HighLevelServerIdentity,
    engine: &mut HyperDhtServerEngine,
    announcer: &mut HighLevelServerAnnouncer,
    state: &Arc<Mutex<HyperDhtServerState>>,
    suspended: &mut bool,
) -> bool {
    match command {
        HyperDhtServerCommand::Refresh => {
            if !*suspended {
                let _ = announce_high_level_server(dht, identity, announcer, state).await;
            }
            false
        }
        HyperDhtServerCommand::Suspend(reply) => {
            if !*suspended {
                *suspended = true;
                engine.clear_passive_holepunches();
                let result = unannounce_high_level_server(dht, identity, announcer).await;
                if let Ok(mut state) = state.lock() {
                    state.suspended = true;
                    state.relay_addresses.clear();
                }
                let _ = reply.send(result);
            } else {
                let _ = reply.send(Ok(()));
            }
            false
        }
        HyperDhtServerCommand::Resume(reply) => {
            if *suspended {
                let result = announce_high_level_server(dht, identity, announcer, state).await;
                if result.is_ok() {
                    *suspended = false;
                    if let Ok(mut state) = state.lock() {
                        state.suspended = false;
                    }
                }
                let _ = reply.send(result);
            } else {
                let _ = reply.send(Ok(()));
            }
            false
        }
        HyperDhtServerCommand::Close(reply) => {
            engine.clear_passive_holepunches();
            let result = if *suspended {
                Ok(())
            } else {
                unannounce_high_level_server(dht, identity, announcer).await
            };
            *suspended = true;
            if let Ok(mut state) = state.lock() {
                state.suspended = true;
                state.relay_addresses.clear();
            }
            if let Some(reply) = reply {
                let _ = reply.send(result);
            }
            true
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_high_level_server(
    dht: HyperDhtHandle,
    options: HyperDhtServerOptions,
    identity: HighLevelServerIdentity,
    target: [u8; 32],
    mut event_rx: mpsc::UnboundedReceiver<ServerEvent>,
    mut command_rx: mpsc::UnboundedReceiver<HyperDhtServerCommand>,
    state: Arc<Mutex<HyperDhtServerState>>,
    connections_tx: mpsc::Sender<PeerConnection>,
    pooled_tx: mpsc::Sender<PooledPeerConnection>,
    ready_tx: oneshot::Sender<Result<(), HyperDhtError>>,
) {
    let runtime = UdxRuntime::shared(Arc::clone(&dht.runtime_handle));
    let mut engine = HyperDhtServerEngine::new_with_handshake_clear_wait(
        identity.engine_key_pair(),
        &dht,
        &runtime,
        options.handshake_clear_wait,
    );
    engine.set_handshake_factory(options.create_handshake.clone());
    engine.set_secret_stream_factory(options.create_secret_stream.clone());
    engine.holepunch_policy = options.holepunch.clone();
    let (route_tx, mut route_rx) = mpsc::unbounded_channel();
    let server_establishment_slots = Arc::new(Semaphore::new(
        MAX_INFLIGHT_HIGH_LEVEL_SERVER_ESTABLISHMENTS,
    ));
    let mut announcer = HighLevelServerAnnouncer::default();

    // `dht.destroy()` owns listening servers. A server is registered before
    // the first announcement starts, so Close must be able to cancel that
    // initial work instead of waiting behind it indefinitely. Other commands
    // preserve order and are applied once listen has settled.
    let mut pending_commands = VecDeque::new();
    let mut close_during_listen = false;
    let mut close_reply = None;
    let initial = {
        let initial = announce_high_level_server(&dht, &identity, &mut announcer, &state);
        tokio::pin!(initial);
        loop {
            tokio::select! {
                result = &mut initial => break Some(result),
                command = command_rx.recv() => {
                    match command {
                        Some(HyperDhtServerCommand::Close(reply)) => {
                            close_during_listen = true;
                            close_reply = reply;
                            break None;
                        }
                        Some(command) => pending_commands.push_back(command),
                        None => {
                            close_during_listen = true;
                            break None;
                        }
                    }
                }
            }
        }
    };

    if close_during_listen {
        engine.clear_passive_holepunches();
        let result = unannounce_high_level_server(&dht, &identity, &announcer).await;
        let _ = ready_tx.send(Ok(()));
        if let Some(reply) = close_reply {
            let _ = reply.send(result);
        }
        dht.unsubscribe_server_events(&target);
        dht.unregister_server_control(&target);
        dht.unregister_server(&target);
        if let Ok(mut state) = state.lock() {
            state.listening = false;
            state.suspended = true;
            state.closed = true;
            state.address = None;
            state.relay_addresses.clear();
        }
        return;
    }

    let Some(initial) = initial else {
        return;
    };
    match initial {
        Ok(()) => {
            let port = dht.local_port().await.unwrap_or(0);
            if let Ok(mut state) = state.lock() {
                state.address = Some(HyperDhtServerAddress {
                    public_key: identity.public_key(),
                    host: dht.bind_host.to_string(),
                    port,
                });
            }
            let _ = ready_tx.send(Ok(()));
        }
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            let _ = unannounce_high_level_server(&dht, &identity, &announcer).await;
            dht.unsubscribe_server_events(&target);
            dht.unregister_server_control(&target);
            dht.unregister_server(&target);
            if let Ok(mut state) = state.lock() {
                state.listening = false;
                state.suspended = false;
                state.address = None;
                state.relay_addresses.clear();
            }
            return;
        }
    }

    let mut suspended = false;
    let mut closed = false;
    while let Some(command) = pending_commands.pop_front() {
        if handle_high_level_server_command(
            command,
            &dht,
            &identity,
            &mut engine,
            &mut announcer,
            &state,
            &mut suspended,
        )
        .await
        {
            closed = true;
            break;
        }
    }
    let mut ticker = tokio::time::interval(Duration::from_secs(3));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut network_rx = dht.subscribe_network_changes();

    while !closed {
        tokio::select! {
            command = command_rx.recv() => {
                let Some(command) = command else { break; };
                if handle_high_level_server_command(
                    command,
                    &dht,
                    &identity,
                    &mut engine,
                    &mut announcer,
                    &state,
                    &mut suspended,
                ).await {
                    closed = true;
                }
            }
            event = event_rx.recv(), if !suspended => {
                let Some(event) = event else { break; };
                match event {
                    ServerEvent::PeerHandshake { msg, from, peer_address, target: _, reply_tx } => {
                        handle_high_level_server_handshake(
                            &dht, &options, &mut engine, &announcer, route_tx.clone(),
                            &server_establishment_slots,
                            msg, from, peer_address, None, reply_tx,
                            &connections_tx, &pooled_tx,
                        ).await;
                    }
                    ServerEvent::PeerHandshakeOnSocket { msg, from, peer_address, target: _, socket, reply_tx } => {
                        handle_high_level_server_handshake(
                            &dht, &options, &mut engine, &announcer, route_tx.clone(),
                            &server_establishment_slots,
                            msg, from, peer_address, Some(socket), reply_tx,
                            &connections_tx, &pooled_tx,
                        ).await;
                    }
                    ServerEvent::PeerHolepunch { msg, from, peer_address, target: _, reply_tx } => {
                        let is_server_relay = announcer.is_relay(&from);
                        let reply = engine.handle_passive_holepunch(
                            &msg, &peer_address, is_server_relay, route_tx.clone()
                        ).await.ok().flatten();
                        if let Err(unsent) = reply_tx.send(reply)
                            && let Some(value) = unsent.as_ref() { engine.clear_reply_socket(value); }
                    }
                    ServerEvent::PeerHolepunchOnSocket { msg, from, peer_address, target: _, socket: _, reply_tx } => {
                        let is_server_relay = announcer.is_relay(&from);
                        let reply = engine.handle_passive_holepunch(
                            &msg, &peer_address, is_server_relay, route_tx.clone()
                        ).await.ok().flatten();
                        if let Err(unsent) = reply_tx.send(reply)
                            && let Some(value) = unsent.as_ref() { engine.clear_reply_socket(value); }
                    }
                }
            }
            route = route_rx.recv(), if !suspended => {
                let Some(route) = route else { continue; };
                match route {
                    ServerRouteEvent::DirectReady { id, addr, path } => {
                        match engine.resolve_direct_candidate(
                            id, addr, path, options.reusable_socket, route_tx.clone()
                        ).await {
                            Ok(Some((_remote, conn, _runtime))) => deliver_high_level_server_connection(
                                &options, identity.public_key(), conn, &connections_tx, &pooled_tx
                            ),
                            Ok(None) => {}
                            Err(err) => {
                                tracing::debug!(id, %err, "high-level direct route failed");
                                engine.remove_passive_holepunch(id);
                            }
                        }
                    }
                    ServerRouteEvent::RelayReady { id, mut conn, runtime: _runtime } => {
                        let accepted = engine.accept_relay_candidate(id, &conn, route_tx.clone());
                        if matches!(accepted, Ok(true)) {
                            if let Some(interval) = options.relay_keep_alive {
                                conn.stream.set_background_keep_alive(Some(if interval.is_zero() {
                                    Duration::from_secs(5)
                                } else { interval }));
                            }
                            deliver_high_level_server_connection(
                                &options, identity.public_key(), conn, &connections_tx, &pooled_tx
                            );
                        } else {
                            conn.transport_control().destroy();
                        }
                    }
                    ServerRouteEvent::Upgraded { .. } => {}
                    ServerRouteEvent::Abort { id } => {
                        engine.remove_passive_holepunch(id);
                    }
                }
            }
            network = network_rx.recv(), if !suspended => {
                match network {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        // HyperDHT refreshes all listening announcers on a
                        // normalized network change so stale relay/address
                        // state is replaced immediately instead of waiting
                        // for the periodic announcer tick.
                        let _ = announce_high_level_server(
                            &dht,
                            &identity,
                            &mut announcer,
                            &state,
                        ).await;
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            _ = ticker.tick(), if !suspended => {
                announcer.ticks = announcer.ticks.saturating_add(1);
                let mut active = 0usize;
                for relay in &announcer.relays {
                    if dht.ping_relay(relay).await.is_ok() { active += 1; }
                }
                if announcer.ticks >= 100 || active < announcer.relays.len().min(3) {
                    let _ = announce_high_level_server(&dht, &identity, &mut announcer, &state).await;
                }
            }
        }
    }

    engine.clear_passive_holepunches();
    dht.unsubscribe_server_events(&target);
    dht.unregister_server_control(&target);
    dht.unregister_server(&target);
    if !suspended {
        let _ = unannounce_high_level_server(&dht, &identity, &announcer).await;
    }
    if let Ok(mut state) = state.lock() {
        state.listening = false;
        state.suspended = true;
        state.closed = true;
        state.relay_addresses.clear();
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_high_level_server_handshake(
    dht: &HyperDhtHandle,
    options: &HyperDhtServerOptions,
    engine: &mut HyperDhtServerEngine,
    announcer: &HighLevelServerAnnouncer,
    route_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    server_establishment_slots: &Arc<Semaphore>,
    msg: HandshakeMessage,
    from: Ipv4Peer,
    peer_address: Option<Ipv4Peer>,
    request_socket: Option<UdxSocket>,
    reply_tx: oneshot::Sender<Option<Vec<u8>>>,
    connections_tx: &mpsc::Sender<PeerConnection>,
    pooled_tx: &mpsc::Sender<PooledPeerConnection>,
) {
    let direct = peer_address.is_none();
    let handshake = match engine.begin_handshake(&msg, &from, peer_address.as_ref()) {
        Ok(handshake) => handshake,
        Err(err) => {
            tracing::debug!(%err, "high-level server Noise receive failed");
            let _ = reply_tx.send(None);
            return;
        }
    };
    let client_address = handshake.client_address().clone();
    let remote_payload = handshake.remote_payload().clone();
    let remote_public_key = handshake.remote_public_key();
    let reply_error = handshake.protocol_error();
    let local_stream_id = handshake.local_stream_id();

    if let Some(firewall) = &options.firewall
        && firewall(
            remote_public_key,
            remote_payload.clone(),
            client_address.clone(),
        )
        .await
    {
        let _ = reply_tx.send(None);
        return;
    }

    let reply_firewall = if dht.remote_address().await.ok().flatten().is_some() {
        FIREWALL_OPEN
    } else {
        dht.firewalled().await.unwrap_or(FIREWALL_UNKNOWN)
    };
    let selected_local_relay = select_high_level_server_relay(options);
    let relay_token = selected_local_relay.map(|_| rand::random::<[u8; 32]>());
    let relay_through = selected_local_relay
        .zip(relay_token)
        .map(|(public_key, token)| RelayThroughInfo {
            version: 1,
            public_key,
            token,
        });

    let staged = if reply_error == ERROR_NONE
        && !direct
        && remote_payload.firewall != FIREWALL_OPEN
        && reply_firewall != FIREWALL_OPEN
        && options.holepunch_enabled
    {
        match remote_payload.udx.as_ref() {
            Some(remote_udx) => engine
                .stage_passive_holepunch_with_relay_fallback(
                    remote_public_key,
                    remote_payload.firewall,
                    local_stream_id,
                    remote_udx,
                    relay_through.is_some() || remote_payload.relay_through.is_some(),
                    route_tx.clone(),
                )
                .await
                .ok(),
            None => None,
        }
    } else {
        None
    };

    let mut server_establishment_permit = if reply_error == ERROR_NONE && staged.is_none() {
        match Arc::clone(server_establishment_slots).try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                let _ = reply_tx.send(None);
                return;
            }
        }
    } else {
        None
    };

    let port = dht.local_port().await.unwrap_or(0);
    let addresses4 = engine
        .server_noise_addresses4(port, options.share_local_address)
        .await;
    let reply_payload = NoisePayload {
        version: 1,
        error: reply_error,
        firewall: reply_firewall,
        holepunch: staged.map(|id| HolepunchInfo {
            id,
            relays: announcer.relays.clone(),
        }),
        addresses4,
        addresses6: vec![],
        udx: Some(UdxInfo {
            version: 1,
            reusable_socket: options.reusable_socket,
            id: if reply_error == ERROR_NONE {
                u64::from(local_stream_id)
            } else {
                0
            },
            seq: 0,
        }),
        secret_stream: Some(SecretStreamInfo { version: 1 }),
        relay_through: relay_through.clone(),
        relay_addresses: (!announcer.relay_addresses.is_empty())
            .then_some(announcer.relay_addresses.clone()),
    };
    let (reply_bytes, noise_result) =
        match handshake.finish_with_local_policy(&reply_payload, options.share_local_address) {
            Ok(result) => result,
            Err(err) => {
                tracing::debug!(%err, "high-level server Noise reply failed");
                if let Some(id) = staged {
                    engine.remove_passive_holepunch(id);
                }
                let _ = reply_tx.send(None);
                return;
            }
        };
    if let Some(id) = staged {
        engine.set_passive_handshake_reply_socket(id, &reply_bytes);
    }
    if let Err(unsent) = reply_tx.send(Some(reply_bytes)) {
        if let Some(value) = unsent.as_ref() {
            engine.clear_reply_socket(value);
        }
        if let Some(id) = staged {
            engine.remove_passive_holepunch(id);
        }
        return;
    }
    if reply_error != ERROR_NONE {
        return;
    }

    // JS Server._handleHandshake takes this path before relay selection or
    // passive punching. A direct request must stay on its exact inbound DHT
    // socket; a relayed request from an OPEN peer uses our normal DHT socket.
    if direct || remote_payload.firewall == FIREWALL_OPEN {
        let Some(remote_udx) = remote_payload.udx else {
            return;
        };
        dht.stats_counters
            .punch_open
            .fetch_add(1, Ordering::Relaxed);
        let Some(establishment_permit) = server_establishment_permit.take() else {
            return;
        };
        let options_owned = options.clone();
        let connections_tx = connections_tx.clone();
        let pooled_tx = pooled_tx.clone();
        let local_public_key = engine.key_pair.public_key;
        let future: ConnectionFuture<'_> = if direct {
            match request_socket {
                Some(socket) => Box::pin(engine.establish_direct_connection_on_socket(
                    socket,
                    local_stream_id,
                    remote_udx,
                    client_address,
                    noise_result,
                    options.reusable_socket,
                )),
                None => Box::pin(engine.establish_direct_connection(
                    local_stream_id,
                    remote_udx,
                    client_address,
                    noise_result,
                    options.reusable_socket,
                )),
            }
        } else {
            Box::pin(engine.establish_direct_connection(
                local_stream_id,
                remote_udx,
                client_address,
                noise_result,
                options.reusable_socket,
            ))
        };
        tokio::spawn(async move {
            let _establishment_permit = establishment_permit;
            if let Ok((conn, _runtime)) = future.await {
                deliver_high_level_server_connection(
                    &options_owned,
                    local_public_key,
                    conn,
                    &connections_tx,
                    &pooled_tx,
                );
            }
        });
        return;
    }

    let relay_request = if let Some(local) = relay_through {
        Some(HighLevelServerRelayRequest {
            public_key: local.public_key,
            token: local.token,
            is_initiator: true,
            address_hints: Vec::new(),
        })
    } else {
        remote_payload
            .relay_through
            .as_ref()
            .map(|remote| HighLevelServerRelayRequest {
                public_key: remote.public_key,
                token: remote.token,
                is_initiator: false,
                address_hints: remote_payload.relay_addresses.clone().unwrap_or_default(),
            })
    };

    if let Some(id) = staged {
        if engine.commit_passive_holepunch(id, &noise_result).is_err() {
            engine.remove_passive_holepunch(id);
            return;
        }
        if let Some(relay) = relay_request {
            dht.stats_counters
                .relay_attempts
                .fetch_add(1, Ordering::Relaxed);
            let relay_fut = engine.establish_relay_connection(
                relay.public_key,
                None,
                relay.address_hints,
                relay.token,
                relay.is_initiator,
                noise_result,
                local_stream_id,
            );
            let route_tx_for_task = route_tx.clone();
            let stats = Arc::clone(&dht.stats_counters);
            let relay_keep_alive = options.relay_keep_alive;
            tokio::spawn(async move {
                match relay_fut.await {
                    Ok((mut conn, runtime)) => {
                        stats.relay_successes.fetch_add(1, Ordering::Relaxed);
                        if let Some(interval) = relay_keep_alive {
                            conn.stream
                                .set_background_keep_alive(Some(if interval.is_zero() {
                                    Duration::from_secs(5)
                                } else {
                                    interval
                                }));
                        }
                        if let Err(err) = route_tx_for_task.send(ServerRouteEvent::RelayReady {
                            id,
                            conn,
                            runtime,
                        }) && let ServerRouteEvent::RelayReady { conn, .. } = err.0
                        {
                            conn.transport_control().destroy();
                        }
                    }
                    Err(_) => {
                        stats.relay_aborts.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        return;
    }

    let Some(remote_udx) = remote_payload.udx else {
        return;
    };
    let Some(establishment_permit) = server_establishment_permit.take() else {
        return;
    };
    let options_owned = options.clone();
    let connections_tx = connections_tx.clone();
    let pooled_tx = pooled_tx.clone();
    let local_public_key = engine.key_pair.public_key;
    if let Some(relay) = relay_request {
        dht.stats_counters
            .relay_attempts
            .fetch_add(1, Ordering::Relaxed);
        let relay_fut = engine.establish_relay_connection(
            relay.public_key,
            None,
            relay.address_hints,
            relay.token,
            relay.is_initiator,
            noise_result,
            local_stream_id,
        );
        let stats = Arc::clone(&dht.stats_counters);
        tokio::spawn(async move {
            let _establishment_permit = establishment_permit;
            match relay_fut.await {
                Ok((mut conn, _runtime)) => {
                    stats.relay_successes.fetch_add(1, Ordering::Relaxed);
                    if let Some(interval) = options_owned.relay_keep_alive {
                        conn.stream
                            .set_background_keep_alive(Some(if interval.is_zero() {
                                Duration::from_secs(5)
                            } else {
                                interval
                            }));
                    }
                    deliver_high_level_server_connection(
                        &options_owned,
                        local_public_key,
                        conn,
                        &connections_tx,
                        &pooled_tx,
                    );
                }
                Err(_) => {
                    stats.relay_aborts.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    } else {
        let future: ConnectionFuture<'_> = match request_socket {
            Some(socket) => Box::pin(engine.establish_direct_connection_on_socket(
                socket,
                local_stream_id,
                remote_udx,
                client_address,
                noise_result,
                options.reusable_socket,
            )),
            None => Box::pin(engine.establish_direct_connection(
                local_stream_id,
                remote_udx,
                client_address,
                noise_result,
                options.reusable_socket,
            )),
        };
        tokio::spawn(async move {
            let _establishment_permit = establishment_permit;
            if let Ok((conn, _runtime)) = future.await {
                deliver_high_level_server_connection(
                    &options_owned,
                    local_public_key,
                    conn,
                    &connections_tx,
                    &pooled_tx,
                );
            }
        });
    }
}

fn set_server_reply_socket_inner(
    registry: &ServerReplySockets,
    reply_value: &[u8],
    socket: UdxSocket,
) {
    if let Ok(mut sockets) = registry.lock() {
        sockets.insert(reply_value.to_vec(), socket);
    }
}

fn take_server_reply_socket(
    registry: &ServerReplySockets,
    reply_value: &[u8],
) -> Option<UdxSocket> {
    registry
        .lock()
        .ok()
        .and_then(|mut sockets| sockets.remove(reply_value))
}

fn map_lookup_reply(reply: QueryReply) -> Option<LookupResult> {
    let value = reply.value.as_deref()?;
    let raw = decode_lookup_raw_reply_from_bytes(value).ok()?;
    // HyperDHT LOOKUP replies contain at most K records. Reject oversized
    // pages from malicious/non-conforming nodes before they can fan out into
    // Hyperswarm discovery state. The compact decoder's generic array limit
    // is intentionally much larger because it is shared by other messages.
    if raw.peers.is_empty() || raw.peers.len() > K {
        return None;
    }

    Some(LookupResult {
        from: reply.from,
        to: Some(reply.to),
        peers: raw.peers,
        bump: raw.bump,
    })
}

fn closest_query_replies(target: &NodeId, replies: &[QueryReply]) -> Vec<QueryReply> {
    let mut closest: Vec<QueryReply> = replies
        .iter()
        .filter(|reply| reply.from_id.is_some())
        .cloned()
        .collect();
    closest.sort_by(|a, b| {
        let (Some(a), Some(b)) = (a.from_id, b.from_id) else {
            return std::cmp::Ordering::Equal;
        };
        for i in 0..32 {
            let da = target[i] ^ a[i];
            let db = target[i] ^ b[i];
            match da.cmp(&db) {
                std::cmp::Ordering::Equal => continue,
                ordering => return ordering,
            }
        }
        std::cmp::Ordering::Equal
    });
    closest.dedup_by(|a, b| a.from_id == b.from_id);
    closest.truncate(K);
    closest
}

fn announcer_relay_addresses(
    firewall: u64,
    remote_address: Option<Ipv4Peer>,
    accepted_relays: &[Ipv4Peer],
) -> Vec<Ipv4Peer> {
    let mut out = Vec::with_capacity(3);
    if firewall == FIREWALL_OPEN
        && let Some(address) = remote_address
    {
        out.push(address);
    }
    for relay in accepted_relays {
        if out.len() >= 3 {
            break;
        }
        if !out.contains(relay) {
            out.push(relay.clone());
        }
    }
    out
}

fn announce_peer(public_key: [u8; 32], relay_addresses: &[Ipv4Peer]) -> HyperPeer {
    HyperPeer {
        public_key,
        relay_addresses: relay_addresses.to_vec(),
    }
}

fn lookup_reply_may_contain_peer(reply: &QueryReply, public_key: &[u8; 32]) -> bool {
    let Some(value) = reply.value.as_deref() else {
        return false;
    };
    let Ok(raw) = decode_lookup_raw_reply_from_bytes(value) else {
        return false;
    };

    raw.peers.len() >= 20 || raw.peers.iter().any(|peer| &peer.public_key == public_key)
}

fn select_mutable_reply(
    replies: &[QueryReply],
    public_key: &[u8; 32],
    min_seq: u64,
    latest_only: bool,
) -> Option<MutableGetResult> {
    let mut selected: Option<MutableGetResult> = None;

    for reply in replies {
        let Some(value) = reply.value.as_deref() else {
            continue;
        };
        let Ok(resp) = decode_mutable_get_response_from_bytes(value) else {
            continue;
        };
        if resp.seq < min_seq
            || selected
                .as_ref()
                .is_some_and(|current| latest_only && resp.seq <= current.seq)
        {
            continue;
        }

        let signable = mutable_signable(&NS_MUTABLE_PUT, resp.seq, &resp.value);
        if !verify_detached(&resp.signature, &signable, public_key) {
            continue;
        }

        let result = MutableGetResult {
            token: reply.token,
            value: resp.value,
            seq: resp.seq,
            signature: resp.signature,
            from: reply.from.clone(),
            to: reply.to.clone(),
        };
        if !latest_only {
            return Some(result);
        }
        selected = Some(result);
    }

    selected
}

impl HyperDhtHandle {
    fn ensure_connectable(&self) -> Result<(), HyperDhtError> {
        if self.connectable.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(HyperDhtError::Dht(DhtError::Suspended))
        }
    }

    /// Create a high-level server backed by this HyperDHT instance's shared protocol engine.
    pub fn create_server(&self, options: HyperDhtServerOptions) -> HyperDhtServer {
        HyperDhtServer::new(self.clone(), options)
    }

    /// Create a HyperDHT connection pool.
    ///
    /// Repeated [`Self::connect_pooled_with_options`] calls for the same
    /// remote key return clones of one shared connection handle, matching the
    /// object reuse semantics of Node HyperDHT's `dht.pool()`.
    pub fn pool(&self) -> HyperDhtConnectionPool {
        HyperDhtConnectionPool::new()
    }

    /// Return this instance's default Ed25519 identity.
    ///
    /// Node HyperDHT creates one default keypair per instance from `keyPair`,
    /// then `seed`, then randomness. Existing Rust methods that accept an
    /// explicit keypair remain available; the `*_default` helpers below use
    /// this instance identity.
    pub fn default_key_pair(&self) -> &KeyPair {
        &self.default_key_pair
    }

    /// Return a snapshot of HyperDHT and inherited dht-rpc counters.
    pub async fn stats(&self) -> Result<HyperDhtStats, HyperDhtError> {
        let rpc = self.dht.stats().await?;
        Ok(self.stats_counters.snapshot(
            rpc.queries,
            rpc.requests,
            self.socket_pool_stats.snapshot(),
        ))
    }

    /// Create an auxiliary unencrypted UDX stream owned by this HyperDHT
    /// runtime, matching Node HyperDHT's `createRawStream()` primitive.
    pub async fn create_raw_stream(&self) -> Result<libudx::UdxStream, HyperDhtError> {
        self.create_raw_stream_with_options(RawStreamOptions::default())
            .await
    }

    /// Create an auxiliary raw UDX stream with explicit udx-native options.
    pub async fn create_raw_stream_with_options(
        &self,
        options: RawStreamOptions,
    ) -> Result<libudx::UdxStream, HyperDhtError> {
        let runtime = UdxRuntime::shared(Arc::clone(&self.runtime_handle));
        let mut stream = runtime.create_stream(next_stream_id()?).await?;
        stream.set_framed(options.framed);
        if let Some(seq) = options.seq {
            stream.set_seq(seq)?;
        }
        if let Ok(mut raw_streams) = self.raw_streams.lock() {
            raw_streams.retain(|control| !control.is_closed());
            raw_streams.push(stream.control());
        }
        Ok(stream)
    }

    /// Attach an auxiliary raw UDX stream to the same socket/address route as
    /// an established encrypted peer connection.
    ///
    /// `remote_id` is the other peer's raw stream id, exactly like
    /// `HyperDHT.connectRawStream(encryptedStream, rawStream, remoteId)`.
    pub async fn connect_raw_stream(
        &self,
        encrypted: &PeerConnection,
        raw_stream: &libudx::UdxStream,
        remote_id: u32,
    ) -> Result<(), HyperDhtError> {
        let remote_addr = encrypted.current_remote_addr().ok_or_else(|| {
            HyperDhtError::StreamEstablishment("encrypted stream is not connected".into())
        })?;
        raw_stream
            .connect(&encrypted.current_socket(), remote_id, remote_addr)
            .await?;
        Ok(())
    }

    fn track_connection(&self, connection: &PeerConnection) {
        if let Ok(mut active) = self.active_connections.lock() {
            active.retain(libudx::UdxStreamControl::is_connected);
            let control = connection.transport_control();
            if let Some(route) = control.route_snapshot()
                && active
                    .iter()
                    .filter_map(libudx::UdxStreamControl::route_snapshot)
                    .any(|existing| existing.same_route(&route))
            {
                return;
            }
            active.push(control);
        }
    }

    fn destroy_tracked_connections(&self) {
        if let Ok(mut active) = self.active_connections.lock() {
            for connection in active.drain(..) {
                connection.destroy();
            }
        }
    }

    fn clear_raw_streams(&self) {
        if let Ok(mut raw_streams) = self.raw_streams.lock() {
            for control in raw_streams.drain(..) {
                control.destroy();
            }
        }
    }

    /// Exact latest normalized local notification, including startup with
    /// no emitted change. A subscribing consumer can reconcile a missed
    /// broadcast without manufacturing another network change.
    pub fn current_network_notification(&self) -> u64 {
        let generation = self.network_generation.load(Ordering::Acquire);
        if generation == 1 { 0 } else { generation }
    }

    /// Subscribe to normalized local network-generation changes.
    pub fn subscribe_network_changes(&self) -> broadcast::Receiver<u64> {
        self.network_tx.subscribe()
    }

    /// Notify HyperDHT that local interfaces/routes changed without tearing
    /// down otherwise healthy peer transports.
    pub async fn network_changed(&self) -> Result<u64, HyperDhtError> {
        self.dht.network_changed().await?;
        self.clear_reusable_routes();
        let generation = self.network_generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut cache) = self.validated_local_addresses.lock() {
            cache.entries.retain(|_, sample| sample.generation >= generation);
        }
        let _ = self.network_tx.send(generation);
        Ok(generation)
    }

    /// Keepalive interval applied to established peer SecretStreams.
    pub fn connection_keep_alive(&self) -> Option<Duration> {
        self.connection_keep_alive
    }

    /// Keepalive interval applied to blind-relay control SecretStreams.
    pub fn relay_keep_alive(&self) -> Option<Duration> {
        self.relay_keep_alive
    }

    /// Construct a holepuncher using this HyperDHT instance's randomized-NAT
    /// admission/rate limiter.
    pub async fn create_holepuncher(
        &self,
        pool: &SocketPool,
        runtime: &UdxRuntime,
        firewalled: bool,
        is_initiator: bool,
        remote_firewall: u64,
        event_tx: mpsc::UnboundedSender<HolepunchEvent>,
    ) -> Result<Holepuncher, crate::socket_pool::SocketPoolError> {
        Holepuncher::new_with_limiter(
            pool,
            runtime,
            firewalled,
            is_initiator,
            remote_firewall,
            event_tx,
            Arc::clone(&self.random_punch_limiter),
        )
        .await
    }

    fn reusable_route(&self, public_key: &[u8; 32]) -> Option<ReusableRoute> {
        let mut routes = self.reusable_routes.lock().ok()?;
        let now = tokio::time::Instant::now();
        routes.retain(|_, route| route.expires_at.is_none_or(|deadline| deadline > now));
        routes.get(public_key).cloned()
    }

    fn cached_relay_addresses(&self, public_key: &[u8; 32]) -> Vec<Ipv4Peer> {
        self.relay_address_cache
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(public_key))
            .unwrap_or_default()
    }

    fn cache_relay_addresses(
        &self,
        public_key: [u8; 32],
        remote_advertised: Option<&Vec<Ipv4Peer>>,
        attempted_relays: &[Ipv4Peer],
    ) {
        let addresses = remote_advertised
            .filter(|addresses| !addresses.is_empty())
            .cloned()
            .unwrap_or_else(|| attempted_relays.to_vec());
        if addresses.is_empty() {
            return;
        }
        if let Ok(mut cache) = self.relay_address_cache.lock() {
            cache.set(public_key, addresses);
        }
    }

    fn invalidate_reusable_route(&self, public_key: &[u8; 32], generation: u64) {
        if let Ok(mut routes) = self.reusable_routes.lock()
            && routes
                .get(public_key)
                .is_some_and(|route| route.generation == generation)
        {
            routes.remove(public_key);
        }
    }

    fn reserve_connection_route(&self, conn: &mut PeerConnection) -> RouteReservation {
        let generation = self.next_route_generation.fetch_add(1, Ordering::Relaxed);
        let active = Arc::new(AtomicBool::new(true));
        let reservation = RouteReservation {
            public_key: conn.remote_public_key,
            generation,
            routes: Arc::clone(&self.reusable_routes),
            active: Arc::clone(&active),
        };
        conn._route_lease = Some(RouteLease {
            public_key: conn.remote_public_key,
            generation,
            routes: Arc::clone(&self.reusable_routes),
            active,
        });
        reservation
    }

    /// Cache an established direct connection's socket and remote address for
    /// a later reconnect. Call this only after both peers advertised
    /// `reusable_socket` support for the route.
    pub fn cache_connection_route(&self, conn: &mut PeerConnection) {
        let Some(addr) = conn.current_remote_addr() else {
            return;
        };
        let reservation = self.reserve_connection_route(conn);
        let address = Ipv4Peer {
            host: addr.ip().to_string(),
            port: addr.port(),
        };
        reservation.commit(conn.current_socket(), address);
    }

    /// Drop every cached reconnect route. Active connections stay open; only
    /// the extra linger references used for future reconnects are removed.
    pub fn clear_reusable_routes(&self) {
        if let Ok(mut routes) = self.reusable_routes.lock() {
            routes.clear();
        }
    }

    // ── WIRE STATS ────────────────────────────────────────────────────────────

    /// Snapshot of cumulative wire bytes (sent, received) since this DHT
    /// node started. Counts every UDP datagram exchanged at the IO layer
    /// — queries, requests, replies, retries, relays, and any user-issued
    /// puts/gets — regardless of which higher-level operation produced them.
    ///
    /// Useful for distinguishing "useful payload throughput" (what consumers
    /// see) from "raw network throughput" (what the OS sees). The ratio
    /// between them is the DHT's protocol amplification factor.
    pub fn wire_stats(&self) -> (u64, u64) {
        self.dht.wire_stats()
    }

    /// Borrow the shared wire-counter handle for long-lived sampling. The
    /// returned counters are `Arc<AtomicU64>` internally; cloning is cheap.
    pub fn wire_counters(&self) -> crate::io::WireCounters {
        self.dht.wire_counters()
    }

    // ── LOOKUP ────────────────────────────────────────────────────────────────

    /// Query the DHT for peers advertising the target.
    pub async fn lookup(&self, target: [u8; 32]) -> Result<Vec<LookupResult>, HyperDhtError> {
        self.lookup_with_query_options(target, HyperDhtQueryOptions::default())
            .await
    }

    /// Query peers with explicit dht-rpc traversal controls.
    pub async fn lookup_with_query_options(
        &self,
        target: [u8; 32],
        options: HyperDhtQueryOptions,
    ) -> Result<Vec<LookupResult>, HyperDhtError> {
        let replies = self
            .dht
            .query(options.params(target, LOOKUP, None))
            .await
            .inspect_err(|_| {
                tracing::debug!(
                    target: "centeral_owned_discovery_diag",
                    phase = "lookup_query_failed",
                    local_prefix = ?&self.default_key_pair.public_key[..4],
                    topic_prefix = ?&target[..4],
                    query_failed = true,
                );
            })?;
        let raw_replies = replies.len();
        let results: Vec<LookupResult> = replies.into_iter().filter_map(map_lookup_reply).collect();
        tracing::debug!(
            target: "centeral_owned_discovery_diag",
            phase = "lookup_query_completed",
            local_prefix = ?&self.default_key_pair.public_key[..4],
            topic_prefix = ?&target[..4],
            raw_replies,
            usable_pages = results.len(),
            advertised_peers = results.iter().map(|result| result.peers.len()).sum::<usize>(),
        );
        Ok(results)
    }

    // ── ANNOUNCE ─────────────────────────────────────────────────────────────

    /// Announce this peer under the given target.
    pub async fn announce(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
        relay_addresses: &[Ipv4Peer],
    ) -> Result<AnnounceResult, HyperDhtError> {
        self.announce_with_options(
            target,
            key_pair,
            relay_addresses,
            AnnounceOptions::default(),
        )
        .await
    }

    /// Announce this peer with JavaScript-compatible announce options.
    pub async fn announce_with_options(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
        relay_addresses: &[Ipv4Peer],
        options: AnnounceOptions,
    ) -> Result<AnnounceResult, HyperDhtError> {
        self.announce_with_query_options(
            target,
            key_pair,
            relay_addresses,
            options,
            HyperDhtQueryOptions::default(),
        )
        .await
    }

    /// Announce with both HyperDHT announcement flags and the generic dht-rpc
    /// traversal controls forwarded by JavaScript.
    pub async fn announce_with_query_options(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
        relay_addresses: &[Ipv4Peer],
        options: AnnounceOptions,
        query_options: HyperDhtQueryOptions,
    ) -> Result<AnnounceResult, HyperDhtError> {
        if options.clear {
            // HyperDHT's clear path is a *single* lookupAndUnannounce query:
            // unannounces finish first, then ANNOUNCE commits use that same
            // query's closest replies/tokens.
            let replies = self
                .dht
                .query(query_options.params(target, LOOKUP, None))
                .await
                .inspect_err(|_| {
                    tracing::debug!(
                        target: "centeral_owned_discovery_diag",
                        phase = "announce_query_failed",
                        local_prefix = ?&self.default_key_pair.public_key[..4],
                        topic_prefix = ?&target[..4],
                        query_failed = true,
                    );
                })?;
            self.unannounce_from_replies(target, key_pair, &replies)
                .await?;
            return Ok(self
                .announce_from_query_signed_inner(
                    target,
                    key_pair.public_key,
                    relay_addresses,
                    options.bump,
                    LOOKUP,
                    false,
                    Some(&key_pair.secret_key),
                    None,
                    &query_options,
                    Some(replies),
                    true,
                )
                .await?
                .result);
        }

        Ok(self
            .announce_from_query_signed_inner(
                target,
                key_pair.public_key,
                relay_addresses,
                options.bump,
                LOOKUP,
                false,
                Some(&key_pair.secret_key),
                None,
                &query_options,
                None,
                true,
            )
            .await?
            .result)
    }

    /// Announce this node as a HyperDHT server under `hash(public_key)`.
    ///
    /// The JavaScript server announcer discovers forwarding nodes with
    /// `FIND_PEER` rather than the public `announce()` API's `LOOKUP`, and
    /// commits to at most the three closest replies.
    pub async fn announce_self(&self, key_pair: &KeyPair) -> Result<AnnounceResult, HyperDhtError> {
        self.announce_from_query(
            hash(&key_pair.public_key),
            key_pair,
            &[],
            0,
            FIND_PEER,
            true,
        )
        .await
    }

    /// Announce this node as a server while keeping the signing secret
    /// outside HyperDHT.
    pub async fn announce_self_non_custodial(
        &self,
        public_key: [u8; 32],
        signer: AnnounceSigner,
    ) -> Result<AnnounceResult, HyperDhtError> {
        self.announce_from_query_signed(
            hash(&public_key),
            public_key,
            &[],
            0,
            FIND_PEER,
            true,
            None,
            Some(&signer),
        )
        .await
    }

    /// Announce a public identity under `target` using an external signer.
    pub async fn announce_non_custodial(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        signer: AnnounceSigner,
    ) -> Result<AnnounceResult, HyperDhtError> {
        self.announce_non_custodial_with_options(
            target,
            public_key,
            relay_addresses,
            signer.clone(),
            signer,
            AnnounceOptions::default(),
        )
        .await
    }

    /// Announce with externally owned signing keys and the full JavaScript
    /// `clear`/`bump` option combination.
    ///
    /// Separate announce and unannounce signers mirror HyperDHT's
    /// `signAnnounce` and `signUnannounce` hooks. The unannounce signer is
    /// used only when [`AnnounceOptions::clear`] is set.
    #[allow(clippy::too_many_arguments)]
    pub async fn announce_non_custodial_with_options(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        sign_announce: AnnounceSigner,
        sign_unannounce: AnnounceSigner,
        options: AnnounceOptions,
    ) -> Result<AnnounceResult, HyperDhtError> {
        self.announce_non_custodial_with_query_options(
            target,
            public_key,
            relay_addresses,
            sign_announce,
            sign_unannounce,
            options,
            HyperDhtQueryOptions::default(),
        )
        .await
    }

    /// Noncustodial announce with `clear`/`bump` and generic query options.
    #[allow(clippy::too_many_arguments)]
    pub async fn announce_non_custodial_with_query_options(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        sign_announce: AnnounceSigner,
        sign_unannounce: AnnounceSigner,
        options: AnnounceOptions,
        query_options: HyperDhtQueryOptions,
    ) -> Result<AnnounceResult, HyperDhtError> {
        if options.clear {
            let replies = self
                .dht
                .query(query_options.params(target, LOOKUP, None))
                .await?;
            self.unannounce_from_replies_signed(
                target,
                public_key,
                &replies,
                None,
                Some(&sign_unannounce),
            )
            .await?;
            return Ok(self
                .announce_from_query_signed_inner(
                    target,
                    public_key,
                    relay_addresses,
                    options.bump,
                    LOOKUP,
                    false,
                    None,
                    Some(&sign_announce),
                    &query_options,
                    Some(replies),
                    true,
                )
                .await?
                .result);
        }
        Ok(self
            .announce_from_query_signed_inner(
                target,
                public_key,
                relay_addresses,
                options.bump,
                LOOKUP,
                false,
                None,
                Some(&sign_announce),
                &query_options,
                None,
                true,
            )
            .await?
            .result)
    }

    async fn announce_from_query(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
        relay_addresses: &[Ipv4Peer],
        bump: u64,
        query_command: u64,
        server_announce: bool,
    ) -> Result<AnnounceResult, HyperDhtError> {
        self.announce_from_query_signed(
            target,
            key_pair.public_key,
            relay_addresses,
            bump,
            query_command,
            server_announce,
            Some(&key_pair.secret_key),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn announce_from_query_signed(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        bump: u64,
        query_command: u64,
        server_announce: bool,
        secret_key: Option<&[u8; 64]>,
        signer: Option<&AnnounceSigner>,
    ) -> Result<AnnounceResult, HyperDhtError> {
        let query_options = HyperDhtQueryOptions::default();
        Ok(self
            .announce_from_query_signed_inner(
                target,
                public_key,
                relay_addresses,
                bump,
                query_command,
                server_announce,
                secret_key,
                signer,
                &query_options,
                None,
                true,
            )
            .await?
            .result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn announce_from_query_signed_inner(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        bump: u64,
        query_command: u64,
        server_announce: bool,
        secret_key: Option<&[u8; 64]>,
        signer: Option<&AnnounceSigner>,
        query_options: &HyperDhtQueryOptions,
        precomputed_replies: Option<Vec<QueryReply>>,
        update_handle_state: bool,
    ) -> Result<ServerAnnounceSnapshot, HyperDhtError> {
        let replies = match precomputed_replies {
            Some(replies) => replies,
            None => self
                .dht
                .query(query_options.params(target, query_command, None))
                .await
                .inspect_err(|_| {
                    tracing::debug!(
                        target: "centeral_owned_discovery_diag",
                        phase = "announce_query_failed",
                        local_prefix = ?&self.default_key_pair.public_key[..4],
                        topic_prefix = ?&target[..4],
                        query_failed = true,
                    );
                })?,
        };
        let lookup_results: Vec<LookupResult> = replies
            .iter()
            .cloned()
            .filter_map(map_lookup_reply)
            .collect();
        let closest_replies = closest_query_replies(&target, &replies);

        let mut closest_nodes = Vec::new();
        let mut accepted_relays: Vec<Ipv4Peer> = Vec::new();
        let mut accepted_relay_infos: Vec<RelayInfo> = Vec::new();

        let commit_replies = if server_announce {
            &closest_replies[..closest_replies.len().min(3)]
        } else {
            closest_replies.as_slice()
        };

        let mut eligible_nodes = 0_usize;
        let mut accepted_nodes = 0_usize;
        let mut response_errors = 0_usize;
        let mut transport_errors = 0_usize;
        for reply in commit_replies {
            closest_nodes.push(reply.from.clone());

            let token = match &reply.token {
                Some(t) => *t,
                None => continue,
            };
            let node_id = match &reply.from_id {
                Some(id) => *id,
                None => continue,
            };

            eligible_nodes += 1;
            // Send caller-provided relays verbatim, matching HyperDHT
            // `_requestAnnounce`. The receiving persistent node is responsible
            // for truncating the stored record to MAX_RELAY_ADDRESSES after
            // signature verification; truncating here would change the signed
            // wire message. Closest-ack accumulation below is handle state for
            // subsequent announces and is not written into this peer record.
            let peer = announce_peer(public_key, relay_addresses);

            let mut ann = AnnounceMessage {
                peer: Some(peer),
                refresh: None,
                signature: None,
                bump,
            };
            let request = AnnounceSignRequest {
                target,
                token,
                node_id,
                message: ann.clone(),
            };
            ann.signature = Some(sign_announcement(request, false, secret_key, signer).await?);
            let ann_bytes = encode_announce_to_bytes(&ann)?;

            let accepted = self
                .dht
                .request(
                    UserRequestParams {
                        token: Some(token),
                        command: ANNOUNCE,
                        target: Some(target),
                        value: Some(ann_bytes),
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &reply.from.host,
                    reply.from.port,
                )
                .await
                .map(|response| {
                    if response.error == 0 {
                        accepted_nodes += 1;
                        true
                    } else {
                        response_errors += 1;
                        false
                    }
                })
                .unwrap_or_else(|_| {
                    transport_errors += 1;
                    false
                });

            // HyperDHT only promotes a node to the active relay set after the
            // ANNOUNCE request itself succeeds.
            if accepted && accepted_relays.len() < 3 {
                accepted_relays.push(reply.from.clone());
                accepted_relay_infos.push(RelayInfo {
                    relay_address: reply.from.clone(),
                    peer_address: reply.to.clone(),
                });
            }
        }

        tracing::debug!(
            target: "centeral_owned_discovery_diag",
            phase = "announce_commits_completed",
            local_prefix = ?&self.default_key_pair.public_key[..4],
            topic_prefix = ?&target[..4],
            server_announce,
            raw_replies = replies.len(),
            candidate_nodes = commit_replies.len(),
            eligible_nodes,
            accepted_nodes,
            response_errors,
            transport_errors,
        );

        // Only update handle-state `current_relay_addresses` when announcing
        // on `hash(public_key)` (self-announce). Topic-announces also produce
        // a `closest_nodes` set, but those are topic-close nodes (NOT FE-holders
        // for PEER_HANDSHAKE forwarding). Mixing them into `current_relay_addresses`
        // — when parallel announces race on the shared Mutex — would corrupt
        // the relay list the topic-announce reads on a subsequent refresh.
        // See peer_discovery::do_refresh for the parallel-join order.
        let mut active_relay_addresses = Vec::new();
        if server_announce || target == hash(&public_key) {
            // HyperDHT Announcer.relayAddresses prepends our own reflexive
            // address when the DHT is openly reachable, then fills the list
            // with successful FE-holder nodes up to three entries.
            let firewall = self.firewalled().await.unwrap_or(FIREWALL_UNKNOWN);
            let remote_address = if firewall == FIREWALL_OPEN {
                self.remote_address().await.unwrap_or(None)
            } else {
                None
            };
            active_relay_addresses =
                announcer_relay_addresses(firewall, remote_address, &accepted_relays);
            if update_handle_state {
                if let Ok(mut guard) = self.current_relay_addresses.lock() {
                    *guard = active_relay_addresses.clone();
                }
                if let Ok(mut guard) = self.current_relays.lock() {
                    *guard = accepted_relay_infos.clone();
                }
            }
        }

        Ok(ServerAnnounceSnapshot {
            result: AnnounceResult {
                closest_nodes,
                lookup_results,
            },
            relays: accepted_relay_infos,
            relay_addresses: active_relay_addresses,
        })
    }

    async fn announce_server_snapshot(
        &self,
        public_key: [u8; 32],
        secret_key: Option<&[u8; 64]>,
        signer: Option<&AnnounceSigner>,
        query_nodes: &[Ipv4Peer],
    ) -> Result<ServerAnnounceSnapshot, HyperDhtError> {
        let query_options = HyperDhtQueryOptions {
            nodes: query_nodes.to_vec(),
            ..HyperDhtQueryOptions::default()
        };
        self.announce_from_query_signed_inner(
            hash(&public_key),
            public_key,
            &[],
            0,
            FIND_PEER,
            true,
            secret_key,
            signer,
            &query_options,
            None,
            false,
        )
        .await
    }

    // ── FIND_PEER ─────────────────────────────────────────────────────────────

    /// Return the first peer record found for the target.
    pub async fn find_peer(&self, target: [u8; 32]) -> Result<Option<HyperPeer>, HyperDhtError> {
        let replies = self
            .dht
            .query(UserQueryParams {
                target,
                command: FIND_PEER,
                value: None,
                commit: false,
                concurrency: None,
                nodes: Vec::new(),
                replies: Vec::new(),
                only_closest_nodes: false,
                force: false,
                retries: None,
            })
            .await?;

        for reply in replies {
            if let Some(value) = reply.value
                && let Ok(peer) = decode_hyper_peer_from_bytes(&value)
            {
                return Ok(Some(peer));
            }
        }
        Ok(None)
    }

    /// HyperDHT-compatible `findPeer(publicKey, opts)` companion.
    ///
    /// Unlike the historically published [`Self::find_peer`] method, which
    /// intentionally continues to accept a raw DHT target, this hashes the
    /// input by default and returns every mapped peer reply with response
    /// metadata. Set [`FindPeerOptions::hash`] to `false` for an already
    /// hashed target.
    pub async fn find_peer_with_options(
        &self,
        public_key_or_target: [u8; 32],
        options: FindPeerOptions,
    ) -> Result<Vec<FindPeerResult>, HyperDhtError> {
        let target = if options.hash {
            hash(&public_key_or_target)
        } else {
            public_key_or_target
        };
        let replies = self
            .dht
            .query(options.query.params(target, FIND_PEER, None))
            .await?;
        Ok(replies
            .into_iter()
            .filter_map(|reply| {
                let peer = decode_hyper_peer_from_bytes(reply.value.as_deref()?).ok()?;
                Some(FindPeerResult {
                    token: reply.token,
                    from: reply.from,
                    to: reply.to,
                    peer,
                })
            })
            .collect())
    }

    /// Return the first result from JavaScript-compatible
    /// `findPeer(publicKey)` semantics.
    pub async fn find_peer_public_key(
        &self,
        public_key: [u8; 32],
    ) -> Result<Option<FindPeerResult>, HyperDhtError> {
        Ok(self
            .find_peer_with_options(public_key, FindPeerOptions::default())
            .await?
            .into_iter()
            .next())
    }

    /// Run a FIND_PEER query and return all raw replies.
    ///
    /// Unlike [`find_peer`](Self::find_peer), this returns every reply from
    /// the iterative query so callers can try connecting through each
    /// responding node's address.
    pub async fn query_find_peer(
        &self,
        target: [u8; 32],
    ) -> Result<Vec<QueryReply>, HyperDhtError> {
        self.query_find_peer_with_options(target, HyperDhtQueryOptions::default())
            .await
    }

    /// Run a raw-target FIND_PEER query with explicit traversal controls.
    pub async fn query_find_peer_with_options(
        &self,
        target: [u8; 32],
        options: HyperDhtQueryOptions,
    ) -> Result<Vec<QueryReply>, HyperDhtError> {
        Ok(self
            .dht
            .query(options.params(target, FIND_PEER, None))
            .await?)
    }

    // ── UNANNOUNCE ────────────────────────────────────────────────────────────

    async fn unannounce_server_relays(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        secret_key: Option<&[u8; 64]>,
        signer: Option<&AnnounceSigner>,
        relays: &[Ipv4Peer],
    ) {
        for relay in relays {
            let Ok(response) = self
                .dht
                .request(
                    UserRequestParams {
                        token: None,
                        command: FIND_PEER,
                        target: Some(target),
                        value: None,
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &relay.host,
                    relay.port,
                )
                .await
            else {
                continue;
            };

            let (Some(token), Some(node_id), Some(_)) =
                (response.token, response.id, response.value)
            else {
                continue;
            };

            let mut ann = AnnounceMessage {
                peer: Some(HyperPeer {
                    public_key,
                    relay_addresses: Vec::new(),
                }),
                refresh: None,
                signature: None,
                bump: 0,
            };
            let request = AnnounceSignRequest {
                target,
                token,
                node_id,
                message: ann.clone(),
            };
            let Ok(signature) = sign_announcement(request, true, secret_key, signer).await else {
                continue;
            };
            ann.signature = Some(signature);
            let Ok(value) = encode_announce_to_bytes(&ann) else {
                continue;
            };

            let _ = self
                .dht
                .request(
                    UserRequestParams {
                        token: Some(token),
                        command: UNANNOUNCE,
                        target: Some(target),
                        value: Some(value),
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &relay.host,
                    relay.port,
                )
                .await;
        }
    }

    /// Remove a previously announced peer record.
    pub async fn unannounce(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
    ) -> Result<(), HyperDhtError> {
        self.unannounce_with_query_options(target, key_pair, HyperDhtQueryOptions::default())
            .await
    }

    /// Remove an announcement with explicit dht-rpc traversal controls.
    pub async fn unannounce_with_query_options(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
        options: HyperDhtQueryOptions,
    ) -> Result<(), HyperDhtError> {
        let replies = self.dht.query(options.params(target, LOOKUP, None)).await?;

        self.unannounce_from_replies(target, key_pair, &replies)
            .await
    }

    /// Remove a public identity's announcement using an external signer.
    pub async fn unannounce_non_custodial(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        signer: AnnounceSigner,
    ) -> Result<(), HyperDhtError> {
        self.unannounce_non_custodial_with_query_options(
            target,
            public_key,
            signer,
            HyperDhtQueryOptions::default(),
        )
        .await
    }

    /// Noncustodial unannounce with explicit dht-rpc traversal controls.
    pub async fn unannounce_non_custodial_with_query_options(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        signer: AnnounceSigner,
        options: HyperDhtQueryOptions,
    ) -> Result<(), HyperDhtError> {
        let replies = self.dht.query(options.params(target, LOOKUP, None)).await?;
        self.unannounce_from_replies_signed(target, public_key, &replies, None, Some(&signer))
            .await
    }

    /// Look up peers and remove this key pair's previous announcement using
    /// the same DHT query.
    ///
    /// This mirrors HyperDHT's `lookupAndUnannounce()`: successful LOOKUP
    /// replies remain visible to the caller while matching nodes receive an
    /// authenticated UNANNOUNCE request.
    pub async fn lookup_and_unannounce(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
    ) -> Result<Vec<LookupResult>, HyperDhtError> {
        self.lookup_and_unannounce_with_query_options(
            target,
            key_pair,
            HyperDhtQueryOptions::default(),
        )
        .await
    }

    /// Look up and unannounce using explicit dht-rpc traversal controls.
    pub async fn lookup_and_unannounce_with_query_options(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
        options: HyperDhtQueryOptions,
    ) -> Result<Vec<LookupResult>, HyperDhtError> {
        let replies = self.dht.query(options.params(target, LOOKUP, None)).await?;

        let lookup_results = replies
            .iter()
            .cloned()
            .filter_map(map_lookup_reply)
            .collect();
        self.unannounce_from_replies(target, key_pair, &replies)
            .await?;
        Ok(lookup_results)
    }

    /// Noncustodial companion to [`Self::lookup_and_unannounce`].
    pub async fn lookup_and_unannounce_non_custodial(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        signer: AnnounceSigner,
    ) -> Result<Vec<LookupResult>, HyperDhtError> {
        self.lookup_and_unannounce_non_custodial_with_query_options(
            target,
            public_key,
            signer,
            HyperDhtQueryOptions::default(),
        )
        .await
    }

    /// Noncustodial lookup-and-unannounce with explicit traversal controls.
    pub async fn lookup_and_unannounce_non_custodial_with_query_options(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        signer: AnnounceSigner,
        options: HyperDhtQueryOptions,
    ) -> Result<Vec<LookupResult>, HyperDhtError> {
        let replies = self.dht.query(options.params(target, LOOKUP, None)).await?;

        let lookup_results = replies
            .iter()
            .cloned()
            .filter_map(map_lookup_reply)
            .collect();
        self.unannounce_from_replies_signed(target, public_key, &replies, None, Some(&signer))
            .await?;
        Ok(lookup_results)
    }

    async fn unannounce_from_replies(
        &self,
        target: [u8; 32],
        key_pair: &KeyPair,
        replies: &[QueryReply],
    ) -> Result<(), HyperDhtError> {
        self.unannounce_from_replies_signed(
            target,
            key_pair.public_key,
            replies,
            Some(&key_pair.secret_key),
            None,
        )
        .await
    }

    async fn unannounce_from_replies_signed(
        &self,
        target: [u8; 32],
        public_key: [u8; 32],
        replies: &[QueryReply],
        secret_key: Option<&[u8; 64]>,
        signer: Option<&AnnounceSigner>,
    ) -> Result<(), HyperDhtError> {
        for reply in replies {
            // Match HyperDHT lookupAndUnannounce: only send a removal when
            // this node reported the peer, or returned a full 20-record page
            // where our peer may have been truncated from the response.
            let should_unannounce = lookup_reply_may_contain_peer(reply, &public_key);
            if !should_unannounce {
                continue;
            }

            let token = match &reply.token {
                Some(t) => *t,
                None => continue,
            };
            let node_id = match &reply.from_id {
                Some(id) => *id,
                None => continue,
            };

            let peer = HyperPeer {
                public_key,
                relay_addresses: vec![],
            };
            let mut ann = AnnounceMessage {
                peer: Some(peer),
                refresh: None,
                signature: None,
                bump: 0,
            };
            let request = AnnounceSignRequest {
                target,
                token,
                node_id,
                message: ann.clone(),
            };
            ann.signature = Some(sign_announcement(request, true, secret_key, signer).await?);
            let ann_bytes = encode_announce_to_bytes(&ann)?;

            let _ = self
                .dht
                .request(
                    UserRequestParams {
                        token: Some(token),
                        command: UNANNOUNCE,
                        target: Some(target),
                        value: Some(ann_bytes),
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &reply.from.host,
                    reply.from.port,
                )
                .await;
        }

        Ok(())
    }

    // ── IMMUTABLE_PUT ────────────────────────────────────────────────────────

    /// Store immutable content under its content hash.
    pub async fn immutable_put(&self, value: &[u8]) -> Result<ImmutablePutResult, HyperDhtError> {
        self.immutable_put_with_query_options(value, HyperDhtQueryOptions::default())
            .await
    }

    /// Store immutable content with explicit dht-rpc traversal controls.
    pub async fn immutable_put_with_query_options(
        &self,
        value: &[u8],
        options: HyperDhtQueryOptions,
    ) -> Result<ImmutablePutResult, HyperDhtError> {
        ensure_dht_value_size(value)?;
        let target = hash(value);

        let replies = self
            .dht
            .query_closest(options.params(target, IMMUTABLE_GET, None))
            .await?;

        let mut closest_nodes = Vec::new();

        for reply in &replies {
            closest_nodes.push(reply.from.clone());

            let token = match &reply.token {
                Some(t) => *t,
                None => continue,
            };

            let _ = self
                .dht
                .request(
                    UserRequestParams {
                        token: Some(token),
                        command: IMMUTABLE_PUT,
                        target: Some(target),
                        value: Some(value.to_vec()),
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &reply.from.host,
                    reply.from.port,
                )
                .await;
        }

        Ok(ImmutablePutResult {
            hash: target,
            closest_nodes,
        })
    }

    // ── IMMUTABLE_GET ────────────────────────────────────────────────────────

    /// Fetch immutable content by content hash.
    pub async fn immutable_get(&self, target: [u8; 32]) -> Result<Option<Vec<u8>>, HyperDhtError> {
        Ok(self
            .immutable_get_record(target)
            .await?
            .map(|result| result.value))
    }

    /// Fetch immutable content bytes with explicit dht-rpc traversal controls.
    pub async fn immutable_get_with_query_options(
        &self,
        target: [u8; 32],
        options: HyperDhtQueryOptions,
    ) -> Result<Option<Vec<u8>>, HyperDhtError> {
        Ok(self
            .immutable_get_record_with_query_options(target, options)
            .await?
            .map(|result| result.value))
    }

    /// Fetch immutable content with the response metadata exposed by the
    /// JavaScript HyperDHT API.
    pub async fn immutable_get_record(
        &self,
        target: [u8; 32],
    ) -> Result<Option<ImmutableGetResult>, HyperDhtError> {
        self.immutable_get_record_with_query_options(target, HyperDhtQueryOptions::default())
            .await
    }

    /// Fetch immutable content with response metadata and explicit traversal
    /// controls.
    pub async fn immutable_get_record_with_query_options(
        &self,
        target: [u8; 32],
        options: HyperDhtQueryOptions,
    ) -> Result<Option<ImmutableGetResult>, HyperDhtError> {
        let replies = self
            .dht
            .query(options.params(target, IMMUTABLE_GET, None))
            .await?;

        for reply in replies {
            if let Some(value) = reply.value
                && hash(&value) == target
            {
                return Ok(Some(ImmutableGetResult {
                    token: reply.token,
                    from: reply.from,
                    to: reply.to,
                    value,
                }));
            }
        }
        Ok(None)
    }

    // ── MUTABLE_PUT ───────────────────────────────────────────────────────────

    /// Store a signed mutable record for the given key pair.
    pub async fn mutable_put(
        &self,
        key_pair: &KeyPair,
        value: &[u8],
        seq: u64,
    ) -> Result<MutablePutResult, HyperDhtError> {
        self.mutable_put_with_options(key_pair, value, MutablePutOptions { seq, signer: None })
            .await
    }

    /// Store a mutable record with JavaScript-compatible mutable-put options.
    ///
    /// When `options.signer` is set it has the same precedence as
    /// HyperDHT's `signMutable` option and the key pair's secret is not used
    /// for signing the record.
    pub async fn mutable_put_with_options(
        &self,
        key_pair: &KeyPair,
        value: &[u8],
        options: MutablePutOptions,
    ) -> Result<MutablePutResult, HyperDhtError> {
        self.mutable_put_with_query_options(
            key_pair,
            value,
            options,
            HyperDhtQueryOptions::default(),
        )
        .await
    }

    /// Store a mutable record with mutable-signing and dht-rpc traversal
    /// options matching HyperDHT's combined `opts` object.
    pub async fn mutable_put_with_query_options(
        &self,
        key_pair: &KeyPair,
        value: &[u8],
        options: MutablePutOptions,
        query_options: HyperDhtQueryOptions,
    ) -> Result<MutablePutResult, HyperDhtError> {
        ensure_dht_value_size(value)?;
        let signature = match options.signer.as_ref() {
            Some(signer) => {
                signer(MutableSignRequest {
                    public_key: key_pair.public_key,
                    seq: options.seq,
                    value: value.to_vec(),
                })
                .await?
            }
            None => {
                let signable = mutable_signable(&NS_MUTABLE_PUT, options.seq, value);
                sign_detached(&signable, &key_pair.secret_key)
            }
        };
        self.mutable_put_signed_with_query_options(
            key_pair.public_key,
            value,
            options.seq,
            signature,
            query_options,
        )
        .await
    }

    /// Store a mutable record without giving HyperDHT the signing secret.
    ///
    /// This is the noncustodial companion to JavaScript's `signMutable`
    /// option: the caller supplies only the public identity and an external
    /// signer closure that owns the real secret.
    pub async fn mutable_put_non_custodial(
        &self,
        public_key: [u8; 32],
        value: &[u8],
        seq: u64,
        signer: MutableSigner,
    ) -> Result<MutablePutResult, HyperDhtError> {
        self.mutable_put_non_custodial_with_query_options(
            public_key,
            value,
            seq,
            signer,
            HyperDhtQueryOptions::default(),
        )
        .await
    }

    /// Noncustodial mutable put with explicit dht-rpc traversal controls.
    pub async fn mutable_put_non_custodial_with_query_options(
        &self,
        public_key: [u8; 32],
        value: &[u8],
        seq: u64,
        signer: MutableSigner,
        query_options: HyperDhtQueryOptions,
    ) -> Result<MutablePutResult, HyperDhtError> {
        ensure_dht_value_size(value)?;
        let signature = signer(MutableSignRequest {
            public_key,
            seq,
            value: value.to_vec(),
        })
        .await?;
        self.mutable_put_signed_with_query_options(public_key, value, seq, signature, query_options)
            .await
    }

    async fn mutable_put_signed_with_query_options(
        &self,
        public_key: [u8; 32],
        value: &[u8],
        seq: u64,
        signature: [u8; 64],
        query_options: HyperDhtQueryOptions,
    ) -> Result<MutablePutResult, HyperDhtError> {
        ensure_dht_value_size(value)?;
        let target = hash(&public_key);

        let put = MutablePutRequest {
            public_key,
            seq,
            value: value.to_vec(),
            signature,
        };
        let put_bytes = encode_mutable_put_request_to_bytes(&put)?;

        // HyperDHT queries mutable storage with sequence 0 before a put: the
        // query phase only discovers the closest token-bearing nodes; the
        // signed MUTABLE_PUT is the commit operation.
        let seq_bytes = encode_compact_uint(0);

        let replies = self
            .dht
            .query_closest(query_options.params(target, MUTABLE_GET, Some(seq_bytes)))
            .await?;

        let mut closest_nodes = Vec::new();
        let mut commit_timeouts: u32 = 0;

        for reply in &replies {
            closest_nodes.push(reply.from.clone());

            let token = match &reply.token {
                Some(t) => *t,
                None => continue,
            };

            if let Err(DhtError::RequestFailed(_)) = self
                .dht
                .request(
                    UserRequestParams {
                        token: Some(token),
                        command: MUTABLE_PUT,
                        target: Some(target),
                        value: Some(put_bytes.clone()),
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &reply.from.host,
                    reply.from.port,
                )
                .await
            {
                commit_timeouts += 1;
            }
        }

        Ok(MutablePutResult {
            public_key,
            closest_nodes,
            seq,
            signature,
            commit_timeouts,
        })
    }

    // ── MUTABLE_GET ───────────────────────────────────────────────────────────

    /// Fetch and verify a mutable record for the given public key.
    pub async fn mutable_get(
        &self,
        public_key: &[u8; 32],
        seq: u64,
    ) -> Result<Option<MutableGetResult>, HyperDhtError> {
        self.mutable_get_with_options(
            public_key,
            MutableGetOptions {
                seq,
                ..MutableGetOptions::default()
            },
        )
        .await
    }

    /// Fetch and verify a mutable record with JavaScript-compatible options.
    pub async fn mutable_get_with_options(
        &self,
        public_key: &[u8; 32],
        options: MutableGetOptions,
    ) -> Result<Option<MutableGetResult>, HyperDhtError> {
        self.mutable_get_with_query_options(public_key, options, HyperDhtQueryOptions::default())
            .await
    }

    /// Fetch a mutable record with mutable-selection and dht-rpc traversal
    /// options matching HyperDHT's combined `opts` object.
    pub async fn mutable_get_with_query_options(
        &self,
        public_key: &[u8; 32],
        options: MutableGetOptions,
        query_options: HyperDhtQueryOptions,
    ) -> Result<Option<MutableGetResult>, HyperDhtError> {
        let target = hash(public_key);
        let seq_bytes = encode_compact_uint(options.seq);

        let query = self
            .dht
            .query_full(query_options.params(target, MUTABLE_GET, Some(seq_bytes)))
            .await?;

        let selected =
            select_mutable_reply(&query.replies, public_key, options.seq, options.latest);

        // HyperDHT returns immediately from the streamed query when
        // `latest: false`, before the query commit hook runs. In particular,
        // a `refresh` callback is not invoked in this mode.
        if !options.latest {
            return Ok(selected);
        }

        if let (Some(result), Some(refresh)) = (selected.as_ref(), options.refresh.as_ref())
            && refresh(result)
        {
            let put = MutablePutRequest {
                public_key: *public_key,
                seq: result.seq,
                value: result.value.clone(),
                signature: result.signature,
            };
            let put_bytes = encode_mutable_put_request_to_bytes(&put)?;
            for reply in query.closest_replies {
                let Some(token) = reply.token else {
                    continue;
                };
                // The refresh commit is opportunistic in HyperDHT: the
                // read result is already valid, so an individual stale or
                // unreachable closest node must not invalidate it.
                let _ = self
                    .dht
                    .request(
                        UserRequestParams {
                            token: Some(token),
                            command: MUTABLE_PUT,
                            target: Some(target),
                            value: Some(put_bytes.clone()),
                            timeout_ms: None,
                            retries: None,
                            ttl: None,
                        },
                        &reply.from.host,
                        reply.from.port,
                    )
                    .await;
            }
        }

        Ok(selected)
    }

    /// Wait until the DHT is bootstrapped.
    pub async fn bootstrapped(&self) -> Result<(), HyperDhtError> {
        self.dht.bootstrapped().await.map_err(HyperDhtError::Dht)
    }

    async fn suspend_registered_servers(&self) {
        let mut replies = Vec::new();
        for tx in self.server_control_snapshot() {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(HyperDhtServerCommand::Suspend(reply_tx)).is_ok() {
                replies.push(reply_rx);
            }
        }
        for reply in replies {
            let _ = reply.await;
        }
    }

    async fn resume_registered_servers(&self) {
        let mut replies = Vec::new();
        for tx in self.server_control_snapshot() {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(HyperDhtServerCommand::Resume(reply_tx)).is_ok() {
                replies.push(reply_rx);
            }
        }
        for reply in replies {
            let _ = reply.await;
        }
    }

    async fn close_registered_servers(&self) {
        let mut replies = Vec::new();
        for tx in self.server_control_snapshot() {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(HyperDhtServerCommand::Close(Some(reply_tx)))
                .is_ok()
            {
                replies.push(reply_rx);
            }
        }
        for reply in replies {
            let _ = reply.await;
        }
    }

    /// Whether this HyperDHT instance has been destroyed.
    pub fn destroyed(&self) -> bool {
        self.destroyed.load(Ordering::Acquire)
    }

    /// Destroy the underlying DHT instance.
    pub async fn destroy(&self) -> Result<(), HyperDhtError> {
        self.destroy_force(false).await
    }

    /// Destroy the HyperDHT instance with JavaScript-compatible force
    /// semantics.
    ///
    /// With `force = false`, registered high-level servers are gracefully
    /// closed and unannounced before the DHT is destroyed. With `force =
    /// true`, destruction does not wait for those graceful server closes,
    /// matching `dht.destroy({ force: true })`.
    pub async fn destroy_force(&self, force: bool) -> Result<(), HyperDhtError> {
        self.destroyed.store(true, Ordering::Release);
        self.connectable.store(false, Ordering::Release);
        let setup_result = self.setup_registry.close().await;
        if force {
            for tx in self.server_control_snapshot() {
                let _ = tx.send(HyperDhtServerCommand::Close(None));
            }
        } else {
            self.close_registered_servers().await;
        }
        self.destroy_tracked_connections();
        self.clear_raw_streams();
        let dht_result = self.dht.destroy().await.map_err(HyperDhtError::Dht);
        match (setup_result, dht_result) {
            (Err(setup), Err(dht)) => {
                tracing::warn!(setup = %setup, dht = %dht, "setup retirement and remaining DHT shutdown both failed");
                Err(setup)
            }
            (Err(setup), Ok(())) => Err(setup),
            (Ok(()), result) => result,
        }
    }

    /// Suspend DHT network activity while preserving routing state.
    pub async fn suspend(&self) -> Result<(), HyperDhtError> {
        self.connectable.store(false, Ordering::Release);
        self.suspend_registered_servers().await;
        self.clear_reusable_routes();
        self.clear_raw_streams();
        let result = self.dht.suspend().await.map_err(HyperDhtError::Dht);
        self.clear_raw_streams();
        result
    }

    /// Rebind and resume DHT network activity after [`Self::suspend`].
    pub async fn resume(&self) -> Result<(), HyperDhtError> {
        self.dht.resume().await.map_err(HyperDhtError::Dht)?;
        self.resume_registered_servers().await;
        self.connectable.store(true, Ordering::Release);
        Ok(())
    }

    /// Returns the number of nodes in the routing table.
    pub async fn table_size(&self) -> Result<usize, HyperDhtError> {
        self.dht.table_size().await.map_err(HyperDhtError::Dht)
    }

    /// Returns the local port the DHT server socket is bound to.
    pub async fn local_port(&self) -> Result<u16, HyperDhtError> {
        self.dht.local_port().await.map_err(HyperDhtError::Dht)
    }

    /// Returns the DHT primary socket used for outgoing connection traffic.
    ///
    /// This mirrors dht-rpc's `dht.socket`: the client socket while
    /// firewalled, otherwise the advertised server socket. Use
    /// [`Self::listen_socket`] when the exact `dht.io.serverSocket` is needed.
    pub async fn server_socket(&self) -> Result<Option<UdxSocket>, HyperDhtError> {
        self.dht.server_socket().await.map_err(HyperDhtError::Dht)
    }

    /// Returns the actual listen socket (bound to the advertised server port).
    pub async fn listen_socket(&self) -> Result<Option<UdxSocket>, HyperDhtError> {
        self.dht.listen_socket().await.map_err(HyperDhtError::Dht)
    }

    /// Returns the externally-observed IPv4 address of this node, as inferred
    /// from the `to` field of inbound DHT responses (NAT consensus).
    ///
    /// Returns `None` until the NAT analysis has settled. Mirrors Node
    /// Hyperswarm's `dht.remoteAddress()`.
    pub async fn remote_address(&self) -> Result<Option<crate::messages::Ipv4Peer>, HyperDhtError> {
        self.dht.remote_address().await.map_err(HyperDhtError::Dht)
    }

    /// Validate candidate local IPv4 addresses using the same self-echo
    /// heuristic as HyperDHT 6.33. A self-echo is only a bounded local
    /// eligibility sample, not proof of a peer route. Cache samples within the
    /// actual network generation and finite expiry (including failures).
    pub async fn validate_local_addresses(
        &self,
        addresses: &[crate::messages::Ipv4Peer],
    ) -> Vec<crate::messages::Ipv4Peer> {
        let generation = self.network_generation.load(Ordering::Acquire);
        let mut valid = Vec::new();
        for address in addresses {
            if validate_current_local_host(
                &self.shared_runtime(), &self.validated_local_addresses,
                &self.network_generation, generation, &address.host,
            ).await {
                valid.push(address.clone());
            }
        }
        if self.network_generation.load(Ordering::Acquire) == generation { valid } else { Vec::new() }
    }

    /// Build the IPv4 `addresses4` list advertised by the connecting side of
    /// a Noise handshake. Mirrors Node `hyperdht/lib/connect.js`: the
    /// reflexive address from [`Self::remote_address`] (if any) is prepended,
    /// then the unvalidated local IPv4 interface addresses from
    /// [`Holepuncher::local_addresses`](crate::holepuncher::Holepuncher::local_addresses)
    /// are appended. HyperDHT intentionally validates local addresses only on
    /// the server side before advertising them.
    pub async fn noise_addresses4(&self, port: u16) -> Vec<crate::messages::Ipv4Peer> {
        let mut out = Vec::new();
        if let Ok(Some(remote)) = self.remote_address().await {
            out.push(remote);
        }
        out.extend(crate::holepuncher::Holepuncher::local_addresses(port));
        out
    }

    /// Returns the current firewall classification (one of the
    /// `FIREWALL_OPEN` / `FIREWALL_UNKNOWN` / `FIREWALL_CONSISTENT` /
    /// `FIREWALL_RANDOM` constants from [`crate::hyperdht_messages`]).
    ///
    /// Mirrors Node Hyperswarm's `dht.firewalled`.
    pub async fn firewalled(&self) -> Result<u64, HyperDhtError> {
        self.dht.firewalled().await.map_err(HyperDhtError::Dht)
    }

    /// Returns the set of DHT-relay endpoints this node is currently
    /// announcing through (capped at 3, refreshed on each `announce()`).
    ///
    /// Mirrors HyperDHT Announcer's advertised relay-address view. For an
    /// openly reachable node the first entry may be this node's reflexive
    /// public address; remaining entries are DHT nodes that accepted the last
    /// self-announce and can forward `PEER_HANDSHAKE`. Empty until the first
    /// self-announce completes.
    ///
    /// Mirrors Node Hyperswarm's `Server.relayAddresses` / `Announcer.relayAddresses`.
    pub fn current_relay_addresses(&self) -> Vec<crate::messages::Ipv4Peer> {
        self.current_relay_addresses
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Return active FE-holder tuples from the self-announcer. Each tuple
    /// contains the relay node and this peer's reflexive address as observed
    /// by that relay, matching HyperDHT `Announcer.relays`.
    pub fn current_relays(&self) -> Vec<RelayInfo> {
        self.current_relays
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Ping one of the forwarding nodes returned by [`Self::current_relays`].
    ///
    /// HyperDHT's server announcer probes its active forwarding nodes every
    /// few seconds and refreshes immediately when one disappears. Exposing the
    /// same primitive lets higher-level server/listener loops reproduce that
    /// liveness behavior without reaching into the underlying DHT handle.
    pub async fn ping_relay(&self, relay: &RelayInfo) -> Result<(), HyperDhtError> {
        self.dht
            .ping(&relay.relay_address.host, relay.relay_address.port)
            .await?;
        Ok(())
    }

    /// Select the UDP socket used for a server-side HyperDHT reply value.
    ///
    /// Higher-level Hyperswarm-compatible servers use this for handshake and
    /// holepunch responses that HyperDHT requires to originate from the staged
    /// punch socket. The association is consumed by the matching reply and is
    /// keyed by that encoded reply value.
    #[doc(hidden)]
    pub fn set_server_reply_socket(&self, reply_value: &[u8], socket: UdxSocket) {
        set_server_reply_socket_inner(&self.server_reply_sockets, reply_value, socket);
    }

    /// Remove a pending server reply socket association.
    #[doc(hidden)]
    pub fn clear_server_reply_socket(&self, reply_value: &[u8]) {
        let _ = take_server_reply_socket(&self.server_reply_sockets, reply_value);
    }

    /// Access the shared router state.
    pub fn router(&self) -> &Arc<Mutex<Router>> {
        &self.router
    }

    /// Access the underlying DHT handle.
    pub fn dht(&self) -> &DhtHandle {
        &self.dht
    }

    /// Returns persistent storage statistics collected from the request handler.
    pub async fn persistent_stats(&self) -> Result<PersistentStats, HyperDhtError> {
        let (tx, rx) = oneshot::channel();
        self.admin_tx
            .send(AdminRequest::PersistentStats { reply: tx })
            .map_err(|_| HyperDhtError::Destroyed)?;
        rx.await.map_err(|_| HyperDhtError::Destroyed)
    }

    /// Register a HyperDHT plugin name/version and receive matching inbound requests.
    ///
    /// Registering the same name again replaces the previous registration, matching
    /// HyperDHT's `plugins.set(name, plugin)` behavior. Requests for unknown plugin
    /// names or mismatched versions are ignored without a reply.
    pub async fn register_plugin(
        &self,
        name: impl Into<String>,
        version: u64,
    ) -> Result<mpsc::UnboundedReceiver<PluginRequestEvent>, HyperDhtError> {
        let (plugin_tx, plugin_rx) = mpsc::unbounded_channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.admin_tx
            .send(AdminRequest::RegisterPlugin {
                name: name.into(),
                version,
                tx: plugin_tx,
                reply: reply_tx,
            })
            .map_err(|_| HyperDhtError::Destroyed)?;
        reply_rx.await.map_err(|_| HyperDhtError::Destroyed)?;
        Ok(plugin_rx)
    }

    /// Remove a previously registered HyperDHT plugin handler.
    pub async fn unregister_plugin(&self, name: impl Into<String>) -> Result<(), HyperDhtError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.admin_tx
            .send(AdminRequest::UnregisterPlugin {
                name: name.into(),
                reply: reply_tx,
            })
            .map_err(|_| HyperDhtError::Destroyed)?;
        reply_rx.await.map_err(|_| HyperDhtError::Destroyed)
    }

    /// Send a one-shot HyperDHT 6.33 plugin request to a specific DHT node.
    #[allow(clippy::too_many_arguments)]
    pub async fn plugin_request(
        &self,
        plugin: &str,
        version: u64,
        command: u64,
        target: Option<NodeId>,
        token: Option<[u8; 32]>,
        value: Option<Vec<u8>>,
        to: &Ipv4Peer,
    ) -> Result<ResponseData, HyperDhtError> {
        self.plugin_request_with_options(
            plugin,
            version,
            command,
            target,
            token,
            value,
            to,
            PluginRequestOptions::default(),
        )
        .await
    }

    /// Send a one-shot plugin request with the dht-rpc request options
    /// accepted by HyperDHT plugins.
    #[allow(clippy::too_many_arguments)]
    pub async fn plugin_request_with_options(
        &self,
        plugin: &str,
        version: u64,
        command: u64,
        target: Option<NodeId>,
        token: Option<[u8; 32]>,
        value: Option<Vec<u8>>,
        to: &Ipv4Peer,
        options: PluginRequestOptions,
    ) -> Result<ResponseData, HyperDhtError> {
        let value = encode_plugin_request_to_bytes(&PluginRequest {
            plugin: plugin.to_string(),
            version,
            command,
            value,
        })?;
        let params = UserRequestParams {
            token,
            command: PLUGIN,
            target,
            value: Some(value),
            retries: (!options.retry).then_some(0),
            ttl: options.ttl,
            ..UserRequestParams::default()
        };
        Ok(match options.socket {
            Some(socket) => {
                self.dht
                    .request_via_socket(params, &to.host, to.port, socket)
                    .await?
            }
            None => self.dht.request(params, &to.host, to.port).await?,
        })
    }

    /// Run an iterative HyperDHT 6.33 plugin query.
    pub async fn plugin_query(
        &self,
        plugin: &str,
        version: u64,
        command: u64,
        target: NodeId,
        value: Option<Vec<u8>>,
        concurrency: Option<usize>,
    ) -> Result<Vec<QueryReply>, HyperDhtError> {
        self.plugin_query_with_options(
            plugin,
            version,
            command,
            target,
            value,
            HyperDhtQueryOptions {
                concurrency,
                ..HyperDhtQueryOptions::default()
            },
        )
        .await
    }

    /// Run an iterative plugin query with the full dht-rpc traversal options.
    pub async fn plugin_query_with_options(
        &self,
        plugin: &str,
        version: u64,
        command: u64,
        target: NodeId,
        value: Option<Vec<u8>>,
        options: HyperDhtQueryOptions,
    ) -> Result<Vec<QueryReply>, HyperDhtError> {
        let value = encode_plugin_request_to_bytes(&PluginRequest {
            plugin: plugin.to_string(),
            version,
            command,
            value,
        })?;
        Ok(self
            .dht
            .query(options.params(target, PLUGIN, Some(value)))
            .await?)
    }

    /// Mark a target as having a local server available.
    pub fn register_server(&self, target: &[u8; 32]) {
        if let Ok(mut targets) = self.listening_targets.lock() {
            targets.insert(*target);
        }
        if let Ok(mut router) = self.router.lock() {
            router.set(
                target,
                ForwardEntry {
                    relay: None,
                    has_server: true,
                    inserted: std::time::Instant::now(),
                },
            );
        }
    }

    /// Mark a target as a local server, rejecting a second listener for the
    /// same identity. This mirrors HyperDHT `Server.listen()`'s
    /// `KEYPAIR_ALREADY_USED` guard while retaining [`Self::register_server`]
    /// for low-level compatibility callers that intentionally replace a
    /// router entry.
    pub fn try_register_server(&self, target: &[u8; 32]) -> Result<(), HyperDhtError> {
        {
            let mut targets = self
                .listening_targets
                .lock()
                .map_err(|_| HyperDhtError::ChannelClosed)?;
            if !targets.insert(*target) {
                return Err(HyperDhtError::KeyPairAlreadyUsed);
            }
        }
        if let Ok(mut router) = self.router.lock() {
            router.set(
                target,
                ForwardEntry {
                    relay: None,
                    has_server: true,
                    inserted: std::time::Instant::now(),
                },
            );
            Ok(())
        } else {
            if let Ok(mut targets) = self.listening_targets.lock() {
                targets.remove(target);
            }
            Err(HyperDhtError::ChannelClosed)
        }
    }

    /// Remove the local-server marker for a target.
    pub fn unregister_server(&self, target: &[u8; 32]) {
        if let Ok(mut targets) = self.listening_targets.lock() {
            targets.remove(target);
        }
        if let Ok(mut router) = self.router.lock() {
            router.delete(target);
        }
    }

    /// Subscribe to server-side protocol events for one exact DHT target.
    ///
    /// This is the low-level integration hook used when a higher-level owner
    /// such as Hyperswarm is constructed around an already-running HyperDHT.
    /// Only one listener may own a target at a time, matching HyperDHT's
    /// key-pair reuse guard.
    pub fn subscribe_server_events(
        &self,
        target: [u8; 32],
    ) -> Result<mpsc::UnboundedReceiver<ServerEvent>, HyperDhtError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut routes = self
            .server_routes
            .lock()
            .map_err(|_| HyperDhtError::ChannelClosed)?;
        match routes.entry(target) {
            std::collections::hash_map::Entry::Occupied(_) => {
                Err(HyperDhtError::KeyPairAlreadyUsed)
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(tx);
                Ok(rx)
            }
        }
    }

    fn register_server_control(
        &self,
        target: [u8; 32],
        tx: mpsc::UnboundedSender<HyperDhtServerCommand>,
    ) -> Result<(), HyperDhtError> {
        let mut controls = self
            .server_controls
            .lock()
            .map_err(|_| HyperDhtError::ChannelClosed)?;
        if controls.insert(target, tx).is_some() {
            return Err(HyperDhtError::KeyPairAlreadyUsed);
        }
        Ok(())
    }

    fn unregister_server_control(&self, target: &[u8; 32]) {
        if let Ok(mut controls) = self.server_controls.lock() {
            controls.remove(target);
        }
    }

    fn server_control_snapshot(&self) -> Vec<mpsc::UnboundedSender<HyperDhtServerCommand>> {
        self.server_controls
            .lock()
            .map(|controls| controls.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Remove a target-specific server event subscription.
    pub fn unsubscribe_server_events(&self, target: &[u8; 32]) {
        if let Ok(mut routes) = self.server_routes.lock() {
            routes.remove(target);
        }
    }

    /// Create a non-owning UDX runtime sharing this HyperDHT's transport counters and sockets.
    ///
    /// This does not start a second runtime; it is a lightweight handle over
    /// the same transport state and is intended for higher-level protocols
    /// injected with an already-running HyperDHT.
    pub fn shared_runtime(&self) -> UdxRuntime {
        UdxRuntime::shared(Arc::clone(&self.runtime_handle))
    }

    /// Return whether two handles refer to the same live HyperDHT instance.
    pub fn is_same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.router, &other.router)
    }

    /// Access the server event sender.
    pub fn server_sender(&self) -> &mpsc::UnboundedSender<ServerEvent> {
        &self.server_tx
    }

    // ── CONNECT (client-side holepunch orchestration) ─────────────────────

    /// Connect to a remote peer using the DHT and relay fallback.
    pub async fn connect(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        self.connect_with_nodes(key_pair, remote_public_key, &[], runtime)
            .await
    }

    /// Connect using this HyperDHT instance's default identity.
    ///
    /// This is the Rust companion to Node HyperDHT's
    /// `dht.connect(remotePublicKey)`, which implicitly uses the instance
    /// `defaultKeyPair`.
    pub async fn connect_default(
        &self,
        remote_public_key: [u8; 32],
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        self.connect(&self.default_key_pair, remote_public_key, runtime)
            .await
    }

    /// Connect to a string-form HyperDHT/Hypercore id using an explicit local
    /// identity. Accepts the same 52-character z-base-32, 64-character hex,
    /// and `pear://<id>/...` forms as Node HyperDHT.
    pub async fn connect_id(
        &self,
        key_pair: &KeyPair,
        remote_id: &str,
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        let remote_public_key = decode_hypercore_id(remote_id)?;
        self.connect(key_pair, remote_public_key, runtime).await
    }

    /// Connect to a string-form HyperDHT/Hypercore id using this instance's
    /// default identity.
    pub async fn connect_default_id(
        &self,
        remote_id: &str,
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        let remote_public_key = decode_hypercore_id(remote_id)?;
        self.connect_default(remote_public_key, runtime).await
    }

    /// Connect using the binary `hyperdht-address` representation accepted by
    /// Node HyperDHT. The encoding contains the 32-byte peer key and may carry
    /// cached relay/node hints, which are tried before DHT discovery.
    pub async fn connect_hyperdht_address(
        &self,
        key_pair: &KeyPair,
        encoded: &[u8],
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        let (remote_public_key, nodes) = decode_hyperdht_address(encoded)?;
        self.connect_with_nodes(key_pair, remote_public_key, &nodes, runtime)
            .await
    }

    /// Connect using a binary `hyperdht-address` and this instance's default
    /// identity, matching `dht.connect(encodedAddress)` in Node HyperDHT.
    pub async fn connect_default_hyperdht_address(
        &self,
        encoded: &[u8],
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        self.connect_hyperdht_address(&self.default_key_pair, encoded, runtime)
            .await
    }

    /// Connect to a remote peer, optionally using known relay addresses first.
    ///
    /// Connection strategy (matches Node.js `findAndConnect` in
    /// `hyperdht/lib/connect.js`):
    /// 1. Try provided `relay_addresses` first (optimistic pre-connect).
    /// 2. Run FIND_PEER on hash(remote_pk); each responder is an FE-holder
    ///    (it returned a stored peer record), making it a known-good
    ///    PEER_HANDSHAKE forwarder. Try each `reply.from`, and additionally
    ///    each `peer.relay_addresses` entry from the stored records.
    /// 3. Fallback to FIND_NODE walk on hash(remote_pk) for nodes the DHT
    ///    routing table knows about but didn't store an FE.
    pub async fn connect_with_nodes(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        self.connect_with_options(
            key_pair,
            remote_public_key,
            relay_addresses,
            runtime,
            ConnectOpts::default(),
        )
        .await
    }

    /// Like [`Self::connect_with_nodes`] but accepts a [`ConnectOpts`] options bag.
    ///
    /// Use this when you need to disable the same-NAT LAN-shortcut
    /// (e.g. to force the real-network code path under test).
    pub async fn connect_with_options(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        runtime: &UdxRuntime,
        opts: ConnectOpts,
    ) -> Result<PeerConnection, HyperDhtError> {
        let connection = self
            .connect_with_options_inner(key_pair, remote_public_key, relay_addresses, runtime, opts)
            .await?;
        self.track_connection(&connection);
        Ok(connection)
    }

    /// Connect while keeping the local static secret outside HyperDHT.
    ///
    /// `create_handshake` receives `Some(remote_public_key)` and is expected
    /// to return an initiator [`NoiseWrap`] backed by caller-owned key
    /// material. This mirrors Node HyperDHT's noncustodial
    /// `createHandshake` option.
    pub async fn connect_non_custodial_with_options(
        &self,
        local_public_key: [u8; 32],
        remote_public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        runtime: &UdxRuntime,
        mut opts: ConnectOpts,
        create_handshake: HandshakeFactory,
    ) -> Result<PeerConnection, HyperDhtError> {
        opts.create_handshake = Some(create_handshake);
        self.connect_with_options(
            &public_only_key_pair(local_public_key),
            remote_public_key,
            relay_addresses,
            runtime,
            opts,
        )
        .await
    }

    /// Noncustodial connect using normal HyperDHT connection defaults.
    pub async fn connect_non_custodial(
        &self,
        local_public_key: [u8; 32],
        remote_public_key: [u8; 32],
        runtime: &UdxRuntime,
        create_handshake: HandshakeFactory,
    ) -> Result<PeerConnection, HyperDhtError> {
        self.connect_non_custodial_with_options(
            local_public_key,
            remote_public_key,
            &[],
            runtime,
            ConnectOpts::default(),
            create_handshake,
        )
        .await
    }

    /// Connect through a [`HyperDhtConnectionPool`], coalescing concurrent or
    /// repeated client-side connects to the same remote identity.
    pub async fn connect_pooled_with_options(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        runtime: &UdxRuntime,
        opts: ConnectOpts,
        pool: &HyperDhtConnectionPool,
    ) -> Result<PooledPeerConnection, HyperDhtError> {
        self.ensure_connectable()?;
        let key_lock = pool.key_lock(remote_public_key);
        let _key_guard = key_lock.lock().await;

        if let Some(existing) = pool.get(&remote_public_key) {
            return Ok(existing);
        }

        let _connecting = pool.begin_connecting();
        let connection = self
            .connect_with_options(key_pair, remote_public_key, relay_addresses, runtime, opts)
            .await?;
        Ok(pool.attach_connection(key_pair.public_key, connection))
    }

    /// Connect through a pool using the normal HyperDHT defaults.
    pub async fn connect_pooled(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        pool: &HyperDhtConnectionPool,
        runtime: &UdxRuntime,
    ) -> Result<PooledPeerConnection, HyperDhtError> {
        self.connect_pooled_with_options(
            key_pair,
            remote_public_key,
            &[],
            runtime,
            ConnectOpts::default(),
            pool,
        )
        .await
    }

    /// Connect through a pool using this HyperDHT instance's default
    /// identity.
    pub async fn connect_default_pooled(
        &self,
        remote_public_key: [u8; 32],
        pool: &HyperDhtConnectionPool,
        runtime: &UdxRuntime,
    ) -> Result<PooledPeerConnection, HyperDhtError> {
        self.connect_pooled(&self.default_key_pair, remote_public_key, pool, runtime)
            .await
    }

    async fn connect_with_options_inner(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        runtime: &UdxRuntime,
        opts: ConnectOpts,
    ) -> Result<PeerConnection, HyperDhtError> {
        let mut retry = fresh_retry::FreshRetry::new(&opts);
        retry.forwarding = Some(self.setup_registry.begin_forwarding()?);
        let deadline = retry.deadline;
        let first = self.connect_with_options_once(
            key_pair,
            remote_public_key,
            relay_addresses,
            runtime,
            opts.clone(),
            &mut retry,
        );
        let result = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, first).await {
                Ok(result) => result,
                Err(_) => {
                    retry.disable();
                    Err(connect_episode_timeout())
                }
            },
            None => first.await,
        };
        self.finish_fresh_retry(
            key_pair,
            remote_public_key,
            runtime,
            &opts,
            &mut retry,
            result,
        )
        .await
    }

    async fn finish_fresh_retry(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        runtime: &UdxRuntime,
        opts: &ConnectOpts,
        retry: &mut fresh_retry::FreshRetry,
        initial: Result<PeerConnection, HyperDhtError>,
    ) -> Result<PeerConnection, HyperDhtError> {
        let original = match initial {
            Ok(connection) => return Ok(connection),
            Err(error) => error,
        };
        let Some(route) = retry.take() else {
            return Err(original);
        };
        let Some(deadline) = retry.deadline else {
            return Err(original);
        };
        if tokio::time::Instant::now() >= deadline || route.target != remote_public_key {
            return Err(original);
        }
        let forwarding = retry.forwarding_group()?;
        match tokio::time::timeout_at(deadline, forwarding.finish_for_retry()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(original = %original, cleanup = %error, "fresh retry withheld after forwarding settlement failure");
                return Err(error);
            }
            Err(_) => return Err(connect_episode_timeout()),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(connect_episode_timeout());
        }
        // Repeating the failed endpoint is not an ordinary alternate route.
        if route
            .relay
            .host
            .parse::<IpAddr>()
            .ok()
            .is_some_and(|address| SocketAddr::new(address, route.relay.port) == route.endpoint)
        {
            return Err(original);
        }
        self.ensure_connectable()?;
        let mut ordinary_opts = opts.clone();
        ordinary_opts.local_connection = false;
        let relay_through =
            select_relay_through(&ordinary_opts).map(|public_key| RelayThroughInfo {
                version: 1,
                public_key,
                token: rand::random(),
            });
        let mut ordinary = fresh_retry::FreshRetry::ordinary(Some(deadline), &route);
        ordinary.forwarding = Some(self.setup_registry.begin_forwarding()?);
        let result = tokio::time::timeout_at(
            deadline,
            self.connect_through_node_in_attempt(
                key_pair,
                &remote_public_key,
                &route.relay,
                runtime,
                &ordinary_opts,
                relay_through.as_ref(),
                &mut ordinary,
            ),
        )
        .await;
        match result {
            Ok(Ok(connection)) => {
                tracing::debug!(original = %original, "ordinary fresh connection recovered confirmed preferred setup failure");
                Ok(connection)
            }
            Ok(Err(error)) => {
                tracing::warn!(original = %original, retry = %error, "ordinary fresh connection retry failed");
                Err(error)
            }
            Err(_) => {
                tracing::warn!(original = %original, "ordinary fresh connection exhausted its original episode deadline");
                Err(connect_episode_timeout())
            }
        }
    }

    async fn connect_with_options_once(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        runtime: &UdxRuntime,
        opts: ConnectOpts,
        retry: &mut fresh_retry::FreshRetry,
    ) -> Result<PeerConnection, HyperDhtError> {
        if let Err(error) = self.setup_registry.reap().await {
            tracing::warn!(%error, "prior connection cleanup remains retained");
        }
        let forwarding = retry.forwarding_group()?;
        let cached_relay_addresses = if relay_addresses.is_empty() {
            self.cached_relay_addresses(&remote_public_key)
        } else {
            Default::default()
        };
        let relay_addresses = if relay_addresses.is_empty() && !cached_relay_addresses.is_empty() {
            cached_relay_addresses.as_slice()
        } else {
            relay_addresses
        };
        let mut last_err = HyperDhtError::NoRelayNodes;
        let mut tried: Vec<(String, u16)> = Vec::new();
        let mut attempted_relay_hints = Vec::<Ipv4Peer>::new();
        let relay_through = select_relay_through(&opts).map(|public_key| RelayThroughInfo {
            version: 1,
            public_key,
            token: rand::random(),
        });

        // Reconnect fast path: retry the last proven direct route from the
        // same UDX socket so the remote observes the same NAT mapping. A bad
        // cached route is invalidated immediately and normal discovery keeps
        // going.
        if opts.reusable_socket
            && let Some(route) = self.reusable_route(&remote_public_key)
        {
            tried.push((route.address.host.clone(), route.address.port));
            let cached_attempt = self
                .handshake_through_node_owned(
                    key_pair,
                    &remote_public_key,
                    &route.address,
                    &opts,
                    relay_through.as_ref(),
                    Some(&route.socket),
                    &forwarding,
                )
                .await;
            match cached_attempt {
                Ok(candidate) => match self
                    .complete_handshake_candidate(
                        candidate,
                        runtime,
                        &opts,
                        relay_through.as_ref(),
                        std::slice::from_ref(&route.address),
                        None,
                        retry,
                    )
                    .await
                {
                    Ok(conn) => return Ok(conn),
                    Err(err) => {
                        retry.observe_error(&err);
                        tracing::debug!(%err, "cached reusable route completion failed");
                        self.invalidate_reusable_route(&remote_public_key, route.generation);
                        if retry.pending() {
                            return Err(err);
                        }
                        remember_connect_error(&mut last_err, err);
                    }
                },
                Err(err) => {
                    retry.observe_error(&err);
                    tracing::debug!(%err, "cached reusable route handshake failed");
                    self.invalidate_reusable_route(&remote_public_key, route.generation);
                    if retry.pending() {
                        return Err(err);
                    }
                    remember_connect_error(&mut last_err, err);
                }
            }
            attempted_relay_hints.push(route.address);
        }

        // Phase 1: optimistic pre-connect. Match HyperDHT's small connection
        // semaphore rather than spending a full request timeout on each stale
        // route serially.
        let preconnect: Vec<Ipv4Peer> = relay_addresses
            .iter()
            .filter(|relay| {
                !tried
                    .iter()
                    .any(|(h, p)| h == &relay.host && *p == relay.port)
            })
            .cloned()
            .collect();
        for relay in &preconnect {
            tried.push((relay.host.clone(), relay.port));
        }
        if !preconnect.is_empty() {
            match self
                .race_connect_candidates(
                    key_pair,
                    &remote_public_key,
                    &preconnect,
                    runtime,
                    &opts,
                    relay_through.as_ref(),
                    &attempted_relay_hints,
                    None,
                    retry,
                )
                .await
            {
                Ok(conn) => return Ok(conn),
                Err(err) => {
                    retry.observe_error(&err);
                    if retry.pending() {
                        return Err(err);
                    }
                    remember_connect_error(&mut last_err, err);
                    attempted_relay_hints.extend(preconnect.iter().cloned());
                }
            }
        }

        let target = hash(&remote_public_key);

        // Phase 2: FIND_PEER responders are verified FE holders. Fold their
        // stored relay hints into the same bounded race while preserving the
        // responder-first ordering.
        let peer_replies = self.query_find_peer(target).await.unwrap_or_else(|e| {
            tracing::debug!(err = %e, "connect_with_nodes: FIND_PEER query failed");
            Vec::new()
        });
        tracing::debug!(
            reply_count = peer_replies.len(),
            "connect_with_nodes: FIND_PEER completed"
        );

        let mut peer_candidates = Vec::new();
        {
            let mut push_candidate = |candidate: &Ipv4Peer| {
                if tried
                    .iter()
                    .any(|(h, p)| h == &candidate.host && *p == candidate.port)
                    || peer_candidates
                        .iter()
                        .any(|c: &Ipv4Peer| c.host == candidate.host && c.port == candidate.port)
                {
                    return;
                }
                tried.push((candidate.host.clone(), candidate.port));
                peer_candidates.push(candidate.clone());
            };

            for reply in &peer_replies {
                if reply.value.is_some() {
                    push_candidate(&reply.from);
                }
            }
            for reply in &peer_replies {
                if let Some(value) = &reply.value
                    && let Ok(peer) = decode_hyper_peer_from_bytes(value)
                {
                    for relay in &peer.relay_addresses {
                        push_candidate(relay);
                    }
                }
            }
        }

        if !peer_candidates.is_empty() {
            match self
                .race_connect_candidates(
                    key_pair,
                    &remote_public_key,
                    &peer_candidates,
                    runtime,
                    &opts,
                    relay_through.as_ref(),
                    &attempted_relay_hints,
                    None,
                    retry,
                )
                .await
            {
                Ok(conn) => return Ok(conn),
                Err(err) => {
                    retry.observe_error(&err);
                    if retry.pending() {
                        return Err(err);
                    }
                    remember_connect_error(&mut last_err, err);
                    attempted_relay_hints.extend(peer_candidates.iter().cloned());
                }
            }
        }

        // Phase 3: fallback to FIND_NODE walk for closer nodes the DHT routing
        // table reaches but that did not return an FE record.
        let table_size = self.dht.table_size().await.unwrap_or(0);
        tracing::debug!(
            table_size,
            "connect_with_nodes: routing table size before FIND_NODE"
        );
        let node_replies = match self.dht.find_node(target).await {
            Ok(replies) => replies,
            Err(error) => {
                remember_connect_error(&mut last_err, error.into());
                return Err(last_err);
            }
        };
        tracing::debug!(
            reply_count = node_replies.len(),
            "connect_with_nodes: FIND_NODE completed"
        );

        if relay_addresses.is_empty() && peer_replies.is_empty() && node_replies.is_empty() {
            return Err(HyperDhtError::PeerNotFound);
        }

        let mut node_candidates = Vec::new();
        for reply in &node_replies {
            for candidate in std::iter::once(&reply.from).chain(reply.closer_nodes.iter()) {
                if tried
                    .iter()
                    .any(|(h, p)| h == &candidate.host && *p == candidate.port)
                    || node_candidates
                        .iter()
                        .any(|c: &Ipv4Peer| c.host == candidate.host && c.port == candidate.port)
                {
                    continue;
                }
                tried.push((candidate.host.clone(), candidate.port));
                node_candidates.push(candidate.clone());
            }
        }
        tracing::debug!(
            candidate_count = node_candidates.len(),
            "connect_with_nodes: total FIND_NODE candidates (replies + closer_nodes)"
        );

        if !node_candidates.is_empty() {
            match self
                .race_connect_candidates(
                    key_pair,
                    &remote_public_key,
                    &node_candidates,
                    runtime,
                    &opts,
                    relay_through.as_ref(),
                    &attempted_relay_hints,
                    None,
                    retry,
                )
                .await
            {
                Ok(conn) => return Ok(conn),
                Err(err) => {
                    retry.observe_error(&err);
                    if retry.pending() {
                        return Err(err);
                    }
                    remember_connect_error(&mut last_err, err);
                }
            }
        }

        Err(last_err)
    }

    /// Connect with explicit options using this instance's default identity.
    pub async fn connect_default_with_options(
        &self,
        remote_public_key: [u8; 32],
        relay_addresses: &[Ipv4Peer],
        runtime: &UdxRuntime,
        opts: ConnectOpts,
    ) -> Result<PeerConnection, HyperDhtError> {
        self.connect_with_options(
            &self.default_key_pair,
            remote_public_key,
            relay_addresses,
            runtime,
            opts,
        )
        .await
    }

    /// Race at most three PEER_HANDSHAKE routes at a time. A stale FE holder
    /// therefore cannot consume a full request timeout before the next route
    /// starts. Successful handshakes are completed in readiness order while
    /// the other handshake probes continue in the background.
    #[allow(clippy::too_many_arguments)]
    async fn race_connect_candidates(
        &self,
        key_pair: &KeyPair,
        remote_public_key: &[u8; 32],
        candidates: &[Ipv4Peer],
        runtime: &UdxRuntime,
        opts: &ConnectOpts,
        local_relay_through: Option<&RelayThroughInfo>,
        prior_attempted_relays: &[Ipv4Peer],
        local_only: Option<LocalCandidateScope<'_>>,
        retry: &mut fresh_retry::FreshRetry,
    ) -> Result<PeerConnection, HyperDhtError> {
        const MAX_PARALLEL_ROUTES: usize = 3;

        if candidates.is_empty() {
            return Err(HyperDhtError::NoRelayNodes);
        }

        let prepared = self
            .prepare_connect_attempt(key_pair, remote_public_key, opts, local_relay_through, None)
            .await?;
        let target = prepared.target;
        let local_stream_id = prepared.local_stream_id;
        let handshake_value = prepared.handshake_value.clone();
        let request_socket = prepared.preferred_socket.clone();
        let mut prepared = Some(prepared);

        let mut next = 0usize;
        let mut routes = tokio::task::JoinSet::new();
        let forwarding = retry.forwarding_group()?;
        let mut last_err = HyperDhtError::NoRelayNodes;
        let mut finalized: Option<FinalizedConnectAttempt> = None;
        let mut ready = std::collections::VecDeque::new();
        let mut attempted_relays = prior_attempted_relays.to_vec();

        loop {
            if local_only.is_some_and(|scope| !scope.is_current()) {
                return Err(HyperDhtError::PeerNotFound);
            }
            while finalized.is_none()
                && routes.len() < MAX_PARALLEL_ROUTES
                && next < candidates.len()
            {
                if local_only.is_some_and(|scope| !scope.is_current()) {
                    return Err(HyperDhtError::PeerNotFound);
                }
                let dht = self.clone();
                let relay = candidates[next].clone();
                if local_only.is_none()
                    && !attempted_relays.iter().any(|attempted| attempted == &relay)
                {
                    attempted_relays.push(relay.clone());
                }
                let value = handshake_value.clone();
                let socket = request_socket.clone();
                let forwarding = Arc::clone(&forwarding);
                if local_only.is_none() {
                    tracing::debug!(relay = %format!("{}:{}", relay.host, relay.port), active = routes.len() + 1, local_stream_id, "forwarding shared HyperDHT connect attempt");
                }
                routes.spawn(async move {
                    let result = dht
                        .request_handshake_route(&relay, target, value, socket, &forwarding)
                        .await;
                    (relay, result)
                });
                next += 1;
            }

            // Once one route has produced a valid Noise response, complete
            // candidates one at a time while *continuing to poll* all other
            // forwarding requests. This avoids a slow LAN/holepunch/relay
            // completion blocking a route that was only milliseconds behind.
            if let Some(finalized_attempt) = finalized.as_mut() {
                while let Some((relay, handshake)) = ready.pop_front() {
                    if local_only.is_some_and(|scope| !scope.is_current()) {
                        return Err(HyperDhtError::PeerNotFound);
                    }
                    let Some(candidate) = finalized_attempt.candidate(relay, handshake) else {
                        tracing::debug!(
                            "ignoring route response from a different logical handshake"
                        );
                        continue;
                    };
                    let mut completion = Box::pin(self.complete_handshake_candidate(
                        candidate,
                        runtime,
                        opts,
                        local_relay_through,
                        &attempted_relays,
                        local_only,
                        retry,
                    ));

                    loop {
                        if connect_routes_exhausted(true, routes.len(), next, candidates.len()) {
                            match completion.as_mut().await {
                                Ok(conn) => return Ok(conn),
                                Err(err) => {
                                    remember_connect_error(&mut last_err, err);
                                    break;
                                }
                            }
                        }

                        tokio::select! {
                            result = &mut completion => {
                                match result {
                                    Ok(conn) => {
                                        routes.abort_all();
                                        return Ok(conn);
                                    }
                                    Err(err) => {
                                        remember_connect_error(&mut last_err, err);
                                        break;
                                    }
                                }
                            }
                            joined = routes.join_next(), if !routes.is_empty() => {
                                if let Some(joined) = joined {
                                    collect_connect_route_result(joined, &mut ready, &mut last_err);
                                }
                                // HyperDHT stops creating new relay probes as
                                // soon as one route has selected the logical
                                // Noise handshake (`c.connect`). Existing
                                // in-flight routes may still finish while the
                                // selected transport is being completed.
                            }
                        }
                    }
                    drop(completion);
                    if retry.pending() || (local_only.is_some() && retry.local_cleanup_unresolved) {
                        // Retire this Noise attempt. Do not construct another stream
                        // from its remaining responses, and do not abort queued RPCs.
                        ready.clear();
                        while let Some(joined) = routes.join_next().await {
                            match joined {
                                Ok((_, Err(error))) => retry.observe_error(&error),
                                Err(_) => retry.disable(),
                                Ok((_, Ok(_))) => {}
                            }
                        }
                        return Err(last_err);
                    }
                }
            }

            if connect_routes_exhausted(finalized.is_some(), routes.len(), next, candidates.len()) {
                break;
            }

            let Some(joined) = routes.join_next().await else {
                continue;
            };
            match joined {
                Ok((relay, Ok(handshake))) => {
                    if finalized.is_none() {
                        let Some(prepared) = prepared.take() else {
                            return Err(HyperDhtError::HandshakeFailed(
                                "connect attempt finalized twice".into(),
                            ));
                        };
                        finalized = Some(self.finalize_connect_attempt(prepared, &handshake)?);
                    }
                    ready.push_back((relay, handshake));
                }
                other => collect_connect_route_result(other, &mut ready, &mut last_err),
            }
        }

        Err(last_err)
    }

    /// Try already-authenticated, locally scoped endpoint candidates using the
    /// ordinary Noise/UDX/SecretStream machinery without treating them as relay
    /// candidates or caching them. No application frames are sent. A settled
    /// miss is None; unresolved original forwarding/setup cleanup is an error
    /// and the caller must not start a second route in that episode.
    pub async fn connect_local_candidates(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        endpoints: &[std::net::SocketAddrV4],
        runtime: &UdxRuntime,
        is_current: impl Fn() -> bool + Sync,
    ) -> Result<Option<PeerConnection>, HyperDhtError> {
        if !is_current()
            || endpoints.is_empty()
            || endpoints.len() > 4
            || endpoints.iter().any(|endpoint| {
                let ip = endpoint.ip();
                endpoint.port() == 0
                    || !(ip.is_private() || ip.is_link_local() || ip.is_loopback())
                    || ip.is_unspecified()
                    || ip.is_multicast()
                    || ip.is_broadcast()
            })
        {
            return Ok(None);
        }
        self.ensure_connectable()?;
        let opts = ConnectOpts::default();
        let mut retry = fresh_retry::FreshRetry::new(&opts);
        // A local hint miss goes to ordinary discovery only after this
        // forwarding owner settles; do not derive an ordinary relay retry
        // route from the local endpoint.
        retry.disable();
        retry.forwarding = Some(self.setup_registry.begin_forwarding()?);
        let routes: Vec<_> = endpoints
            .iter()
            .map(|endpoint| Ipv4Peer {
                host: endpoint.ip().to_string(),
                port: endpoint.port(),
            })
            .collect();
        // The existing request timeout bounds handshake probes. The
        // direct stream's own setup deadline is handled INSIDE its retained
        // setup guard, so cancellation cannot be mistaken for local cleanup.
        let result = self
            .race_connect_candidates(
                key_pair,
                &remote_public_key,
                &routes,
                runtime,
                &opts,
                None,
                &[],
                Some(LocalCandidateScope {
                    endpoints,
                    current: &is_current,
                }),
                &mut retry,
            )
            .await;
        let forwarding = retry.forwarding_group()?;
        forwarding.close();
        let settled = forwarding.join().await;
        if let Err(error) = settled {
            if let Ok(connection) = result {
                connection.transport_control().destroy();
            }
            return Err(HyperDhtError::LocalCandidateCleanupUnresolved(
                error.to_string(),
            ));
        }
        if retry.local_cleanup_unresolved {
            if let Ok(connection) = result {
                connection.transport_control().destroy();
            }
            return Err(HyperDhtError::LocalCandidateCleanupUnresolved(
                "stream setup".into(),
            ));
        }
        if result.is_err() {
            match forwarding.followup_allowed().await {
                Ok(true) => {},
                Ok(false) => return Err(HyperDhtError::LocalCandidateFollowupRefused),
                Err(error) => return Err(HyperDhtError::LocalCandidateCleanupUnresolved(error.to_string())),
            }
        }
        match result {
            Ok(connection) => {
                if !is_current()
                    || connection.is_relayed()
                    || !connection.current_remote_addr().is_some_and(|remote| {
                        endpoints
                            .iter()
                            .any(|candidate| SocketAddr::V4(*candidate) == remote)
                    })
                {
                    connection.transport_control().destroy();
                    return Ok(None);
                }
                self.track_connection(&connection);
                Ok(Some(connection))
            }
            _ => Ok(None),
        }
    }

    /// Connect directly to a peer at a known address, bypassing DHT routing.
    ///
    /// Sends a PEER_HANDSHAKE directly to `target_addr` for `remote_public_key`.
    /// Useful when the target's address is already known (e.g. from prior
    /// configuration or out-of-band exchange), avoiding the FIND_NODE phase
    /// that requires the target to be well-propagated in the DHT.
    pub async fn connect_to(
        &self,
        key_pair: &KeyPair,
        remote_public_key: [u8; 32],
        target_addr: std::net::SocketAddr,
        runtime: &UdxRuntime,
    ) -> Result<PeerConnection, HyperDhtError> {
        let relay = Ipv4Peer {
            host: target_addr.ip().to_string(),
            port: target_addr.port(),
        };
        let opts = ConnectOpts::default();
        let mut retry = fresh_retry::FreshRetry::new(&opts);
        retry.forwarding = Some(self.setup_registry.begin_forwarding()?);
        let deadline = retry.deadline;
        let first = self.connect_through_node_in_attempt(
            key_pair,
            &remote_public_key,
            &relay,
            runtime,
            &opts,
            None,
            &mut retry,
        );
        let result = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, first).await {
                Ok(result) => result,
                Err(_) => {
                    retry.disable();
                    Err(connect_episode_timeout())
                }
            },
            None => first.await,
        };
        self.finish_fresh_retry(
            key_pair,
            remote_public_key,
            runtime,
            &opts,
            &mut retry,
            result,
        )
        .await
    }

    // Preserve the existing single-attempt fixture seam. Production entrypoints
    // own their shared deadline/retry state explicitly below.
    #[cfg(test)]
    async fn connect_through_node(
        &self,
        key_pair: &KeyPair,
        remote_public_key: &[u8; 32],
        relay: &Ipv4Peer,
        runtime: &UdxRuntime,
        opts: &ConnectOpts,
        local_relay_through: Option<&RelayThroughInfo>,
    ) -> Result<PeerConnection, HyperDhtError> {
        let mut retry = fresh_retry::FreshRetry::new(opts);
        retry.forwarding = Some(self.setup_registry.begin_forwarding()?);
        self.connect_through_node_in_attempt(
            key_pair,
            remote_public_key,
            relay,
            runtime,
            opts,
            local_relay_through,
            &mut retry,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_through_node_in_attempt(
        &self,
        key_pair: &KeyPair,
        remote_public_key: &[u8; 32],
        relay: &Ipv4Peer,
        runtime: &UdxRuntime,
        opts: &ConnectOpts,
        local_relay_through: Option<&RelayThroughInfo>,
        retry: &mut fresh_retry::FreshRetry,
    ) -> Result<PeerConnection, HyperDhtError> {
        if let Err(error) = self.setup_registry.reap().await {
            tracing::warn!(%error, "prior connection cleanup remains retained");
        }
        let forwarding = retry.forwarding_group()?;
        let candidate = self
            .handshake_through_node_owned(
                key_pair,
                remote_public_key,
                relay,
                opts,
                local_relay_through,
                None,
                &forwarding,
            )
            .await?;
        self.complete_handshake_candidate(
            candidate,
            runtime,
            opts,
            local_relay_through,
            std::slice::from_ref(relay),
            None,
            retry,
        )
        .await
    }

    #[cfg(test)]
    async fn handshake_through_node(
        &self,
        key_pair: &KeyPair,
        remote_public_key: &[u8; 32],
        relay: &Ipv4Peer,
        opts: &ConnectOpts,
        local_relay_through: Option<&RelayThroughInfo>,
        request_socket: Option<&UdxSocket>,
    ) -> Result<HandshakeCandidate, HyperDhtError> {
        let forwarding = self.setup_registry.begin_forwarding()?;
        self.handshake_through_node_owned(
            key_pair,
            remote_public_key,
            relay,
            opts,
            local_relay_through,
            request_socket,
            &forwarding.group(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn handshake_through_node_owned(
        &self,
        key_pair: &KeyPair,
        remote_public_key: &[u8; 32],
        relay: &Ipv4Peer,
        opts: &ConnectOpts,
        local_relay_through: Option<&RelayThroughInfo>,
        request_socket: Option<&UdxSocket>,
        forwarding: &forwarding_retirement::ForwardingGroup,
    ) -> Result<HandshakeCandidate, HyperDhtError> {
        let prepared = self
            .prepare_connect_attempt(
                key_pair,
                remote_public_key,
                opts,
                local_relay_through,
                request_socket,
            )
            .await?;
        let handshake = self
            .request_handshake_route(
                relay,
                prepared.target,
                prepared.handshake_value.clone(),
                prepared.preferred_socket.clone(),
                forwarding,
            )
            .await?;
        let mut finalized = self.finalize_connect_attempt(prepared, &handshake)?;
        finalized
            .candidate(relay.clone(), handshake)
            .ok_or_else(|| {
                HyperDhtError::HandshakeFailed("route reply changed Noise session".into())
            })
    }

    async fn prepare_connect_attempt(
        &self,
        key_pair: &KeyPair,
        remote_public_key: &[u8; 32],
        opts: &ConnectOpts,
        local_relay_through: Option<&RelayThroughInfo>,
        request_socket: Option<&UdxSocket>,
    ) -> Result<PreparedConnectAttempt, HyperDhtError> {
        self.ensure_connectable()?;
        let target = hash(remote_public_key);
        let mut noise = match &opts.create_handshake {
            Some(factory) => factory(Some(*remote_public_key))?,
            None => NoiseWrap::new_initiator(key_pair.to_noise_keypair(), *remote_public_key),
        };
        let local_stream_id = next_stream_id()?;

        let preferred_socket = match request_socket {
            Some(socket) => Some(socket.clone()),
            None => self.server_socket().await?,
        };
        let early_direct = preferred_socket
            .as_ref()
            .map(|socket| socket.watch_stream(local_stream_id))
            .transpose()?;

        let remote_address = self.remote_address().await.ok().flatten();
        let mut client_addresses4 = Vec::new();
        if let Some(remote) = remote_address.clone() {
            client_addresses4.push(remote);
        }
        if opts.local_connection
            && let Ok(port) = self.dht.local_port().await
        {
            client_addresses4.extend(crate::holepuncher::Holepuncher::local_addresses(port));
        }

        let local_payload = NoisePayload {
            version: 1,
            error: 0,
            // HyperDHT connect.js advertises OPEN only when dht.remoteAddress()
            // proves the actual server socket is publicly reachable. Merely
            // observing a reflexive NAT address is not sufficient.
            firewall: if remote_address.is_some() {
                FIREWALL_OPEN
            } else {
                FIREWALL_UNKNOWN
            },
            holepunch: None,
            addresses4: client_addresses4,
            addresses6: vec![],
            udx: Some(UdxInfo {
                version: 1,
                reusable_socket: opts.reusable_socket,
                id: u64::from(local_stream_id),
                seq: 0,
            }),
            secret_stream: Some(SecretStreamInfo { version: 1 }),
            relay_through: local_relay_through.cloned(),
            relay_addresses: None,
        };
        let noise_bytes = noise.send(&local_payload)?;
        let handshake_value = Router::encode_client_handshake(noise_bytes, None, None)?;
        Ok(PreparedConnectAttempt {
            target,
            local_stream_id,
            noise,
            handshake_value,
            preferred_socket,
            early_direct,
        })
    }

    async fn request_handshake_route(
        &self,
        relay: &Ipv4Peer,
        target: [u8; 32],
        handshake_value: Vec<u8>,
        request_socket: Option<UdxSocket>,
        forwarding: &forwarding_retirement::ForwardingGroup,
    ) -> Result<crate::router::HandshakeResult, HyperDhtError> {
        let request = UserRequestParams {
            token: None,
            command: PEER_HANDSHAKE,
            target: Some(target),
            value: Some(handshake_value),
            timeout_ms: Some(10000),
            retries: Some(0),
            ttl: None,
        };
        let resp = forwarding
            .request(self.dht.clone(), request, relay.clone(), request_socket)
            .await?;
        if resp.error != 0 {
            return Err(HyperDhtError::ServerError(format!(
                "error code {}",
                resp.error
            )));
        }
        let reply_value = resp
            .value
            .ok_or_else(|| HyperDhtError::HandshakeFailed("empty reply".into()))?;
        let router = self
            .router
            .lock()
            .map_err(|_| HyperDhtError::ChannelClosed)?;
        Ok(router.validate_handshake_reply_with_to(&reply_value, relay, &resp.from, &resp.to)?)
    }

    fn finalize_connect_attempt(
        &self,
        mut prepared: PreparedConnectAttempt,
        handshake: &crate::router::HandshakeResult,
    ) -> Result<FinalizedConnectAttempt, HyperDhtError> {
        let remote_payload = prepared.noise.recv(&handshake.noise)?;
        if remote_payload.version != 1 {
            return Err(HyperDhtError::RemoteVersionMismatch);
        }
        if remote_payload.error != 0 {
            return Err(HyperDhtError::ServerError(format!(
                "protocol error {}",
                remote_payload.error
            )));
        }
        if remote_payload.udx.is_none() {
            return Err(HyperDhtError::ServerError(
                "server did not send UDX data".into(),
            ));
        }
        let noise = prepared.noise.finalize()?;
        Ok(FinalizedConnectAttempt {
            target: prepared.target,
            local_stream_id: prepared.local_stream_id,
            canonical_noise: handshake.noise.clone(),
            remote_payload,
            noise,
            preferred_socket: prepared.preferred_socket,
            early_direct: prepared.early_direct,
        })
    }

    async fn complete_handshake_candidate(
        &self,
        candidate: HandshakeCandidate,
        runtime: &UdxRuntime,
        opts: &ConnectOpts,
        local_relay_through: Option<&RelayThroughInfo>,
        attempted_relays: &[Ipv4Peer],
        local_only: Option<LocalCandidateScope<'_>>,
        retry: &mut fresh_retry::FreshRetry,
    ) -> Result<PeerConnection, HyperDhtError> {
        let HandshakeCandidate {
            relay,
            target,
            local_stream_id,
            handshake: hs_result,
            remote_payload,
            noise: nw_result,
            preferred_socket,
            early_direct,
        } = candidate;
        if !retry.permits_stream(local_stream_id) {
            return Err(HyperDhtError::StreamEstablishment(
                "ordinary retry reused the failed local stream identity".into(),
            ));
        }
        // An authenticated mDNS endpoint is a direct-only route hint. A
        // forwarded handshake does not turn it into a DHT relay or a new
        // Internet connection policy.
        if local_only.is_some_and(|scope| !scope.is_current() || hs_result.relayed) {
            return Err(HyperDhtError::PeerNotFound);
        }
        let reusable_agreed = opts.reusable_socket
            && remote_payload
                .udx
                .as_ref()
                .is_some_and(|udx| udx.reusable_socket);

        // A direct route wins immediately in HyperDHT even when either side
        // also advertised relayThrough. The JS client may start a relay pair
        // opportunistically, but it does not await that pair before calling
        // `onsocket` for a direct/OPEN route. Awaiting the relay here made a
        // dead relay key turn an otherwise valid direct handshake into
        // PEER_NOT_FOUND.
        let remote_holepunchable = remote_payload
            .holepunch
            .as_ref()
            .is_some_and(|hp| !hp.relays.is_empty());
        let same_host =
            opts.local_connection && hs_result.client_address.host == hs_result.server_address.host;
        if should_direct_connect(
            hs_result.relayed,
            remote_payload.firewall,
            remote_holepunchable,
            same_host,
        ) {
            let direct = self
                .discover_direct_route(
                    &nw_result,
                    &remote_payload,
                    &hs_result,
                    &relay,
                    &target,
                    runtime,
                    opts,
                    local_stream_id,
                    preferred_socket.as_ref(),
                    early_direct,
                    false,
                )
                .await?;
            let endpoint = SocketAddr::new(
                direct
                    .transport
                    .server_address
                    .host
                    .parse()
                    .map_err(|error| {
                        HyperDhtError::StreamEstablishment(format!("invalid address: {error}"))
                    })?,
                direct.transport.server_address.port,
            );
            if let Some(allowed) = local_only {
                if !allowed.is_current()
                    || direct.transport.is_relayed
                    || !allowed
                        .endpoints
                        .iter()
                        .any(|candidate| SocketAddr::V4(*candidate) == endpoint)
                {
                    return Err(HyperDhtError::PeerNotFound);
                }
            }
            if !retry.permits_endpoint(endpoint, direct.transport.is_relayed) {
                return Err(HyperDhtError::StreamEstablishment(
                    "ordinary retry selected the failed endpoint again".into(),
                ));
            }
            let shared = match direct.transport.udx_socket.clone() {
                Some(socket) => Some(socket),
                None => self.server_socket().await?,
            };
            #[cfg(test)]
            self.setup_registry
                .observe(setup_retirement::SetupObservation::Selected {
                    preferred: direct.preferred_probe,
                    endpoint,
                    peer: direct.transport.remote_public_key,
                    stream_id: local_stream_id,
                    transcript: direct.transport.noise.handshake_hash,
                });
            if local_only.is_some() && shared.is_none() {
                return Err(HyperDhtError::PeerNotFound);
            }
            let mut conn = establish_stream_with_retirement(
                &direct.transport,
                runtime,
                shared,
                opts.create_secret_stream.as_ref(),
                self.connection_keep_alive,
                &self.setup_registry,
                if local_only.is_some() {
                    Some(tokio::time::Instant::now() + Duration::from_secs(3))
                } else {
                    retry.setup_deadline(direct.preferred_probe)
                },
            )
            .await
            .map_err(|failure| {
                #[cfg(test)]
                self.setup_registry
                    .observe(setup_retirement::SetupObservation::Failed {
                        stream_id: local_stream_id,
                        cleanup_confirmed: failure.cleanup_confirmed,
                        transport_interrupted: failure.transport_interrupted,
                    });
                retry.observe_setup_failure(
                    direct.preferred_probe,
                    &relay,
                    direct.transport.remote_public_key,
                    endpoint,
                    local_stream_id,
                    &failure,
                );
                failure.error
            })?;
            if let Some(evidence) = direct.local_candidate {
                conn.record_local_candidate(evidence);
            }
            if reusable_agreed {
                self.cache_connection_route(&mut conn);
            }
            if local_only.is_none() {
                self.cache_relay_addresses(
                    nw_result.remote_public_key,
                    remote_payload.relay_addresses.as_ref(),
                    attempted_relays,
                );
            }
            return Ok(conn);
        }

        if local_only.is_some() {
            return Err(HyperDhtError::PeerNotFound);
        }

        // Relay is a temporary transport, not a terminal route. Establish it
        // immediately when either side requested relay-through, then continue
        // direct/LAN/holepunch discovery in the background and migrate the
        // same UDX stream once a direct route is proven.
        let relay_choice = if let Some(relay_through) = remote_payload.relay_through.clone() {
            let relay_addrs = remote_payload.relay_addresses.clone().unwrap_or_default();
            tracing::debug!(
                relay_pk = ?&relay_through.public_key[..8],
                relay_addr_hints = relay_addrs.len(),
                "remote requested relay_through"
            );
            Some((relay_through, relay_addrs, false))
        } else if let Some(relay_through) = local_relay_through.cloned() {
            tracing::debug!(
                relay_pk = ?&relay_through.public_key[..8],
                "using locally requested relay_through"
            );
            Some((relay_through, Vec::new(), true))
        } else {
            None
        };

        if let Some((relay_through, relay_addrs, relay_is_initiator)) = relay_choice {
            self.stats_counters
                .relay_attempts
                .fetch_add(1, Ordering::Relaxed);
            let relay_result = Box::pin(self.relay_connection(
                &relay_through,
                &relay_addrs,
                &nw_result,
                relay_is_initiator,
                runtime,
                local_stream_id,
                opts.relay_keep_alive,
                opts.create_secret_stream.as_ref(),
            ))
            .await;
            let mut conn = match relay_result {
                Ok(conn) => {
                    self.stats_counters
                        .relay_successes
                        .fetch_add(1, Ordering::Relaxed);
                    conn
                }
                Err(err) => {
                    self.stats_counters
                        .relay_aborts
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(err);
                }
            };
            if opts.local_connection {
                conn.late_lan = late_lan::Session::new(
                    &conn,
                    &nw_result,
                    local_stream_id,
                    self,
                    late_lan::Disclosure::Initiator {
                        local_connection: opts.local_connection,
                    },
                );
            }
            self.cache_relay_addresses(
                nw_result.remote_public_key,
                remote_payload.relay_addresses.as_ref(),
                attempted_relays,
            );

            let control = conn.transport_control();
            let route_observation = conn.route_observation_handle();
            let relay_handle = conn.relay_handle();
            let route_reservation = if reusable_agreed {
                Some(self.reserve_connection_route(&mut conn))
            } else {
                None
            };
            let dht = self.clone();
            let nw_result = nw_result.clone();
            let remote_payload = remote_payload.clone();
            let hs_result = hs_result.clone();
            let relay = relay.clone();
            let opts = opts.clone();
            let runtime = UdxRuntime::shared(runtime.handle());
            let upgrade_task = tokio::spawn(async move {
                let route = match dht
                    .discover_direct_route(
                        &nw_result,
                        &remote_payload,
                        &hs_result,
                        &relay,
                        &target,
                        &runtime,
                        &opts,
                        local_stream_id,
                        preferred_socket.as_ref(),
                        early_direct,
                        true,
                    )
                    .await
                {
                    Ok(route) => route,
                    Err(err) => {
                        tracing::debug!(%err, "direct upgrade discovery ended; retaining relay");
                        return;
                    }
                };

                let local_candidate = route.local_candidate;
                let route = route.transport;
                let Some(remote_udx) = route.remote_udx.as_ref() else {
                    return;
                };
                let Ok(remote_id) = u32::try_from(remote_udx.id) else {
                    return;
                };
                let Ok(ip) = route.server_address.host.parse() else {
                    return;
                };
                let direct_addr = SocketAddr::new(ip, route.server_address.port);
                let socket = match route.udx_socket.clone() {
                    Some(socket) => Some(socket),
                    None => dht.server_socket().await.ok().flatten(),
                };
                let Some(socket) = socket else {
                    return;
                };

                let mut route_change =
                    match control.begin_remote_change(&socket, remote_id, direct_addr) {
                        Ok(change) => change,
                        Err(err) => {
                            tracing::debug!(%err, "relay-to-direct UDX migration staging failed");
                            return;
                        }
                    };

                if let Err(err) = route_change.probe().await {
                    tracing::debug!(%err, "relay-to-direct UDX migration failed");
                    return;
                }

                // The active relay route remains untouched while this waits.
                // Once the peer's candidate MESSAGE arrives, send one more
                // probe so its staged route can observe us too, then commit.
                match tokio::time::timeout(Duration::from_secs(5), route_change.confirmed()).await {
                    Ok(Ok(())) => {
                        if let Err(err) = route_change.probe().await {
                            tracing::debug!(%err, "direct route reciprocal probe failed; retaining relay");
                            return;
                        }
                        let committed = match route_change.commit_observed() {
                            Ok(committed) => committed,
                            Err(err) => {
                                tracing::debug!(%err, "direct route commit failed; retaining relay");
                                return;
                            }
                        };
                        if let (Some(evidence), Some(committed)) = (local_candidate, committed) {
                            route_observation.publish_committed(committed, evidence);
                        }
                        if let Some(reservation) = route_reservation {
                            reservation.commit(socket, route.server_address.clone());
                        }
                        if let Some(handle) = relay_handle {
                            handle.abort();
                        }
                        tracing::debug!(%direct_addr, "relay connection upgraded to direct UDX");
                    }
                    Ok(Err(err)) => {
                        tracing::debug!(%err, "direct route confirmation failed; retaining relay control");
                    }
                    Err(_) => {
                        tracing::debug!(
                            "direct route confirmation timed out; retaining relay control"
                        );
                    }
                }
            });
            conn.set_relay_upgrade_task(upgrade_task);
            return Ok(conn);
        }

        let direct = self
            .discover_direct_route(
                &nw_result,
                &remote_payload,
                &hs_result,
                &relay,
                &target,
                runtime,
                opts,
                local_stream_id,
                preferred_socket.as_ref(),
                early_direct,
                false,
            )
            .await?;
        let endpoint = SocketAddr::new(
            direct
                .transport
                .server_address
                .host
                .parse()
                .map_err(|error| {
                    HyperDhtError::StreamEstablishment(format!("invalid address: {error}"))
                })?,
            direct.transport.server_address.port,
        );
        if !retry.permits_endpoint(endpoint, direct.transport.is_relayed) {
            return Err(HyperDhtError::StreamEstablishment(
                "ordinary retry selected the failed endpoint again".into(),
            ));
        }
        let shared = match direct.transport.udx_socket.clone() {
            Some(socket) => Some(socket),
            None => self.server_socket().await?,
        };
        #[cfg(test)]
        self.setup_registry
            .observe(setup_retirement::SetupObservation::Selected {
                preferred: direct.preferred_probe,
                endpoint,
                peer: direct.transport.remote_public_key,
                stream_id: local_stream_id,
                transcript: direct.transport.noise.handshake_hash,
            });
        let mut conn = establish_stream_with_retirement(
            &direct.transport,
            runtime,
            shared,
            opts.create_secret_stream.as_ref(),
            self.connection_keep_alive,
            &self.setup_registry,
            retry.setup_deadline(direct.preferred_probe),
        )
        .await
        .map_err(|failure| {
            #[cfg(test)]
            self.setup_registry
                .observe(setup_retirement::SetupObservation::Failed {
                    stream_id: local_stream_id,
                    cleanup_confirmed: failure.cleanup_confirmed,
                    transport_interrupted: failure.transport_interrupted,
                });
            retry.observe_setup_failure(
                direct.preferred_probe,
                &relay,
                direct.transport.remote_public_key,
                endpoint,
                local_stream_id,
                &failure,
            );
            failure.error
        })?;
        if let Some(evidence) = direct.local_candidate {
            conn.record_local_candidate(evidence);
        }
        if reusable_agreed {
            self.cache_connection_route(&mut conn);
        }
        self.cache_relay_addresses(
            nw_result.remote_public_key,
            remote_payload.relay_addresses.as_ref(),
            attempted_relays,
        );
        Ok(conn)
    }

    #[allow(clippy::too_many_arguments)]
    async fn discover_direct_route(
        &self,
        nw_result: &NoiseWrapResult,
        remote_payload: &NoisePayload,
        hs_result: &crate::router::HandshakeResult,
        relay: &Ipv4Peer,
        target: &[u8; 32],
        runtime: &UdxRuntime,
        opts: &ConnectOpts,
        local_stream_id: u32,
        preferred_socket: Option<&UdxSocket>,
        early_direct: Option<UdxStreamWatch>,
        relay_retry_available: bool,
    ) -> Result<DiscoveredDirectRoute, HyperDhtError> {
        let handshake_is_loopback = hs_result
            .server_address
            .host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
        let candidates = if opts.local_connection && !handshake_is_loopback {
            let interfaces = runtime.network_interfaces().unwrap_or_default();
            mask_ranked_local_candidates(&remote_payload.addresses4, &interfaces)
        } else {
            Vec::new()
        };
        let Some((first, following)) = candidates.split_first() else {
            return self
                .discover_direct_route_unpreferred(
                    nw_result,
                    remote_payload,
                    hs_result,
                    relay,
                    target,
                    runtime,
                    opts,
                    local_stream_id,
                    preferred_socket,
                    early_direct,
                    relay_retry_available,
                )
                .await;
        };
        // A matched interface mask makes this eligible for preference, not proof
        // of a physical LAN or a successful encrypted stream. Establishment and
        // route-observation publication remain with the original caller.
        let probe = |(address, evidence): (Ipv4Peer, LocalCandidateEvidence)| async move {
            self.dht
                .ping(&address.host, address.port)
                .await
                .map_err(HyperDhtError::Dht)?;
            Ok(DiscoveredDirectRoute {
                transport: ConnectResult {
                    remote_public_key: nw_result.remote_public_key,
                    server_address: address,
                    client_address: hs_result.client_address.clone(),
                    is_relayed: false,
                    noise: nw_result.clone(),
                    local_stream_id,
                    remote_udx: remote_payload.udx.clone(),
                    udx_socket: preferred_socket.cloned(),
                },
                local_candidate: Some(evidence),
                preferred_probe: true,
            })
        };
        // Keep early UDX and ordinary holepunch progress without duplicating
        // the probes owned by the LAN preference path.
        let mut fallback_opts = opts.clone();
        fallback_opts.local_connection = false;
        let fallback = async {
            let mut route = self
                .discover_direct_route_unpreferred(
                    nw_result,
                    remote_payload,
                    hs_result,
                    relay,
                    target,
                    runtime,
                    &fallback_opts,
                    local_stream_id,
                    preferred_socket,
                    early_direct,
                    relay_retry_available,
                )
                .await?;
            if !route.transport.is_relayed {
                // The fallback may already have observed a ranked endpoint.
                // It need not wait for a separate DHT ping to finish.
                route.local_candidate =
                    observed_local_candidate(&candidates, &route.transport.server_address);
            }
            Ok(route)
        };
        // Engineering preference budget only; not a latency acceptance target.
        crate::lan_preference::prefer_ranked_candidates(
            probe(first.clone()),
            following.iter().cloned().map(probe),
            fallback,
            Duration::from_millis(250),
            |route| route.local_candidate.is_some(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn discover_direct_route_unpreferred(
        &self,
        nw_result: &NoiseWrapResult,
        remote_payload: &NoisePayload,
        hs_result: &crate::router::HandshakeResult,
        relay: &Ipv4Peer,
        target: &[u8; 32],
        runtime: &UdxRuntime,
        opts: &ConnectOpts,
        local_stream_id: u32,
        preferred_socket: Option<&UdxSocket>,
        mut early_direct: Option<UdxStreamWatch>,
        relay_retry_available: bool,
    ) -> Result<DiscoveredDirectRoute, HyperDhtError> {
        let remote_holepunchable = remote_payload
            .holepunch
            .as_ref()
            .is_some_and(|hp| !hp.relays.is_empty());
        let same_host =
            opts.local_connection && hs_result.client_address.host == hs_result.server_address.host;

        tracing::debug!(
            relayed = hs_result.relayed,
            firewall = remote_payload.firewall,
            remote_holepunchable,
            same_host,
            server_address = %format!("{}:{}", hs_result.server_address.host, hs_result.server_address.port),
            "handshake complete, deciding direct route"
        );

        let early_result = |addr: SocketAddr| {
            DiscoveredDirectRoute::unselected(ConnectResult {
                remote_public_key: nw_result.remote_public_key,
                server_address: Ipv4Peer {
                    host: addr.ip().to_string(),
                    port: addr.port(),
                },
                client_address: hs_result.client_address.clone(),
                is_relayed: false,
                noise: nw_result.clone(),
                local_stream_id,
                remote_udx: remote_payload.udx.clone(),
                udx_socket: preferred_socket.cloned(),
            })
        };

        if let Some(watch) = early_direct.as_mut()
            && let Ok(packet) = watch.try_recv()
        {
            tracing::debug!(from = %packet.addr, "accepted pre-handshake direct UDX route");
            self.stats_counters
                .punch_open
                .fetch_add(1, Ordering::Relaxed);
            return Ok(early_result(packet.addr));
        }

        if should_direct_connect(
            hs_result.relayed,
            remote_payload.firewall,
            remote_holepunchable,
            same_host,
        ) {
            self.stats_counters
                .punch_open
                .fetch_add(1, Ordering::Relaxed);
            // When both peers have the same observed public address, prefer
            // the advertised LAN route. Choosing the public address here
            // forces NAT hairpinning and breaks otherwise reachable devices
            // on routers without loopback support.
            let handshake_is_loopback = hs_result
                .server_address
                .host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
            let private_handshake_route = is_addr_private(&hs_result.server_address.host);
            let mut local_candidate = None;
            let connect_addr = if handshake_is_loopback {
                Some(hs_result.server_address.clone())
            } else if opts.local_connection && (same_host || private_handshake_route) {
                let interfaces = runtime.network_interfaces().unwrap_or_default();
                mask_ranked_local_candidate(&remote_payload.addresses4, &interfaces).map(
                    |(address, evidence)| {
                        local_candidate = evidence;
                        address
                    },
                )
            } else {
                None
            }
            .or_else(|| {
                remote_payload
                    .addresses4
                    .iter()
                    .find(|address| !is_addr_private(&address.host))
                    .cloned()
            })
            .unwrap_or_else(|| hs_result.server_address.clone());
            return Ok(DiscoveredDirectRoute {
                transport: ConnectResult {
                    remote_public_key: nw_result.remote_public_key,
                    server_address: connect_addr,
                    client_address: hs_result.client_address.clone(),
                    is_relayed: false,
                    noise: nw_result.clone(),
                    local_stream_id,
                    remote_udx: remote_payload.udx.clone(),
                    udx_socket: preferred_socket.cloned(),
                },
                local_candidate,
                preferred_probe: false,
            });
        }

        let server_address = hs_result.server_address.clone();
        let lan_candidate = if same_host {
            let interfaces = runtime.network_interfaces().unwrap_or_default();
            mask_ranked_local_candidate(&remote_payload.addresses4, &interfaces)
        } else {
            None
        };

        let normal_route = async {
            if let Some((lan_addr, local_candidate)) = lan_candidate {
                let lan_probe = async {
                    self.dht
                        .ping(&lan_addr.host, lan_addr.port)
                        .await
                        .map_err(HyperDhtError::Dht)?;
                    tracing::debug!(addr = %format!("{}:{}", lan_addr.host, lan_addr.port), "local candidate DHT probe responded; encrypted stream still pending");
                    Ok::<DiscoveredDirectRoute, HyperDhtError>(DiscoveredDirectRoute {
                        transport: ConnectResult {
                            remote_public_key: nw_result.remote_public_key,
                            server_address: lan_addr,
                            client_address: hs_result.client_address.clone(),
                            is_relayed: false,
                            noise: nw_result.clone(),
                            local_stream_id,
                            remote_udx: remote_payload.udx.clone(),
                            udx_socket: preferred_socket.cloned(),
                        },
                        local_candidate,
                        preferred_probe: true,
                    })
                };
                let holepunch = self.run_holepunch_rounds(
                    nw_result,
                    remote_payload,
                    relay,
                    target,
                    &server_address,
                    opts,
                    runtime,
                    local_stream_id,
                    relay_retry_available,
                );
                tokio::pin!(lan_probe);
                tokio::pin!(holepunch);

                tokio::select! {
                    lan = &mut lan_probe => match lan {
                        Ok(result) => Ok(result),
                        Err(lan_err) => {
                            tracing::debug!(%lan_err, "LAN probe failed; continuing holepunch");
                            holepunch.await.map(DiscoveredDirectRoute::unselected)
                        }
                    },
                    punched = &mut holepunch => match punched {
                        Ok(result) => Ok(DiscoveredDirectRoute::unselected(result)),
                        Err(punch_err) => match lan_probe.await {
                            Ok(result) => Ok(result),
                            Err(_) => Err(punch_err),
                        }
                    }
                }
            } else {
                self.run_holepunch_rounds(
                    nw_result,
                    remote_payload,
                    relay,
                    target,
                    &server_address,
                    opts,
                    runtime,
                    local_stream_id,
                    relay_retry_available,
                )
                .await
                .map(DiscoveredDirectRoute::unselected)
            }
        };
        tokio::pin!(normal_route);

        if let Some(watch) = early_direct.as_mut() {
            tokio::select! {
                packet = watch.recv() => match packet {
                    Some(packet) => {
                        tracing::debug!(from = %packet.addr, "direct UDX traffic won route race");
                        Ok(early_result(packet.addr))
                    }
                    None => normal_route.await,
                },
                result = &mut normal_route => result,
            }
        } else {
            normal_route.await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_holepunch_rounds(
        &self,
        nw_result: &NoiseWrapResult,
        remote_payload: &NoisePayload,
        relay: &Ipv4Peer,
        target: &[u8; 32],
        server_address: &Ipv4Peer,
        opts: &ConnectOpts,
        runtime: &UdxRuntime,
        local_stream_id: u32,
        relay_retry_available: bool,
    ) -> Result<ConnectResult, HyperDhtError> {
        // Node-shaped multi-round client holepunch loop.
        //
        // The previous (legacy) implementation sent exactly two PEER_HOLEPUNCH
        // messages — a probe (`punching=false`) and an immediate punch
        // (`punching=true`) — then waited for the local Holepuncher to emit a
        // Connected event. That does not match Node's `lib/connect.js`
        // semantics and fails against passive Node servers (and against our
        // own swarm-side passive holepunch server).
        //
        // The flow below mirrors Node:
        //   1. Up to `HOLEPUNCH_MAX_PROBE_ROUNDS` probe rounds, each with
        //      `punching=false`. After every reply we feed the new info into
        //      the Holepuncher via `update_remote(...)` and ask `analyze(false)`
        //      whether the local NAT state is stable enough to punch.
        //   2. A reply is only treated as "verified" when its `remote_token`
        //      echoes the token we sent on the same round — only the
        //      legitimate server could echo our random token through the
        //      encrypted FE-holder relay.
        //   3. Once we have at least one verified remote address AND
        //      `analyze(false)` is true we send a single final
        //      `punching=true` round, then race the local `puncher.punch()`
        //      against incoming `HolepunchEvent::Connected`/`Aborted` events.
        //      The direct punch phase is bounded slightly beyond Node's
        //      ~35-second randomized probe loop; the 10-20s TRY_LATER sleeps
        //      happen before this deadline starts.
        //   4. `reply.error` follows `connect.js::updateHolepunch`: every
        //      non-zero probe reply is REMOTE_ABORTED. TRY_LATER is only a
        //      retry signal for the final `punching=true` round when an
        //      authenticated blind-relay fallback exists.

        /// Maximum time to wait once local punching has actually started.
        const HOLEPUNCH_PUNCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(40);
        /// Maximum number of `punching=false` probe rounds before we either
        /// transition to the final punch round or give up.
        const HOLEPUNCH_MAX_PROBE_ROUNDS: u32 = 3;

        let sp = SecurePayload::new(nw_result.holepunch_secret);
        let pool = SocketPool::with_stats("0.0.0.0".into(), Arc::clone(&self.socket_pool_stats));
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();

        let hp_id = remote_payload.holepunch.as_ref().map_or(0, |hp| hp.id);

        let mut puncher = self
            .create_holepuncher(
                &pool,
                runtime,
                true,
                true,
                remote_payload.firewall,
                event_tx,
            )
            .await
            .map_err(|_| HyperDhtError::HolepunchFailed)?;

        // Seed the puncher's NAT classifier with reflexive samples from the
        // puncher socket's own UDP binding BEFORE punch() runs. Without this
        // the puncher.nat stays UNKNOWN (Phase 3's only sample source was
        // PEER_HOLEPUNCH replies, all from the same FE-holder, which Nat::add
        // dedupes after the first hit) and coerce_firewall would have to lie.
        // See Node lib/holepuncher.js:13-20 + lib/nat.js:25-79.
        let added = puncher.auto_sample(&self.dht).await;
        tracing::debug!(
            added,
            firewall = puncher.nat.firewall,
            "initiator auto_sample"
        );

        // Holepunch payload `addresses` list: prefer the puncher's
        // autoSample-derived reflexive samples (`puncher.nat.addresses`)
        // and fall back to local LAN interface enumeration when those are
        // empty. Mirrors Node `hyperdht/lib/holepuncher.js:221-227` (the
        // receiver iterates `remoteAddresses` to drive `_consistentProbe`).
        let mut local_punch_addrs: Vec<Ipv4Peer> = match puncher.primary_socket() {
            Some(sr) => match sr.socket.local_addr().await {
                Ok(addr) => puncher.punch_addresses(addr.port()),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };

        // State carried between probe rounds. Node's probe payloads do not
        // carry an authentication token. The server contributes a token in
        // its reply (when the request came through its announcing relay),
        // and the client feeds that token back as `remoteToken` only in the
        // final punch round.
        let mut cached_reply_token: Option<[u8; 32]> = None;
        let mut probe_peer_address: Option<Ipv4Peer> = None;
        let mut last_round: u64 = 0;

        for round in 0u64..=u64::from(HOLEPUNCH_MAX_PROBE_ROUNDS) {
            last_round = round;

            // HyperDHT's first probe opens a short-lived low-TTL UDP session
            // to the address learned during the handshake and includes that
            // address as `remoteAddress`. The passive server uses this as a
            // proof that the client has opened the expected NAT mapping and
            // can immediately ping back. `fastOpen: false` skips both pieces.
            let fast_open_address = (round == 0 && opts.fast_open).then_some(server_address);
            if let (Some(address), Some(socket)) = (fast_open_address, puncher.primary_socket()) {
                let _ = socket.send_holepunch_to(&address.host, address.port, true);
            }

            let probe_payload = HolepunchPayload {
                error: ERROR_NONE,
                firewall: puncher.nat.firewall,
                round,
                connected: false,
                punching: false,
                addresses: Some(local_punch_addrs.clone()),
                remote_address: fast_open_address.cloned(),
                token: None,
                remote_token: None,
            };

            let encrypted_probe = sp.encrypt(&probe_payload)?;
            let hp_value = Router::encode_client_holepunch(hp_id, encrypted_probe, None)?;

            tracing::debug!(round, hp_id, "probe sent");

            let hp_resp = self
                .dht
                .request(
                    UserRequestParams {
                        token: None,
                        command: PEER_HOLEPUNCH,
                        target: Some(*target),
                        value: Some(hp_value),
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &relay.host,
                    relay.port,
                )
                .await?;

            if hp_resp.error != 0 {
                puncher.destroy();
                return Err(HyperDhtError::HolepunchFailed);
            }

            let Some(reply_value) = &hp_resp.value else {
                puncher.destroy();
                return Err(HyperDhtError::HolepunchFailed);
            };

            let hp_result = {
                let router = self
                    .router
                    .lock()
                    .map_err(|_| HyperDhtError::ChannelClosed)?;
                router.validate_holepunch_reply(reply_value, relay, &hp_resp.from, &hp_resp.to)?
            };

            let reply_hp = sp.decrypt(&hp_result.payload)?;

            if let Err(err) = classify_holepunch_reply(reply_hp.error, false, relay_retry_available)
            {
                tracing::debug!(
                    round,
                    error = reply_hp.error,
                    "remote aborted holepunch probe"
                );
                puncher.destroy();
                return Err(err);
            }

            // Mirror Node `probeRound`: NAT classification is based on the
            // reflexive `to` address reported by the relay, not the routed
            // server peer address carried inside the HyperDHT envelope.
            puncher.nat.add(&hp_result.to, &hp_result.from);

            tracing::debug!(
                round,
                punching = reply_hp.punching,
                firewall = reply_hp.firewall,
                addresses = reply_hp.addresses.as_ref().map_or(0, |a| a.len()),
                "probe reply"
            );

            puncher.update_remote(
                reply_hp.punching,
                reply_hp.firewall,
                reply_hp.addresses.as_deref().unwrap_or_default(),
                None,
            );

            probe_peer_address = Some(hp_result.peer_address.clone());
            cached_reply_token = reply_hp.token;

            // Match Node `connect.js:630-634`: 1s grace on UNKNOWN firewall.
            if reply_hp.firewall == FIREWALL_UNKNOWN {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }

            // Synchronous early-exit: if BOTH local NAT is settled (sampled
            // enough to classify) AND remote firewall is settled AND we have
            // a verified remote address, we can short-circuit the remaining
            // probe rounds. We deliberately avoid `puncher.analyze(false).await`
            // here because that awaits `nat.analyzing()` which can't resolve
            // until `NAT_MIN_SAMPLES` samples have accumulated — calling it
            // mid-loop would deadlock the loop's own sample-accumulation work.
            // The post-loop `analyze(true)` provides the authoritative wait.
            if puncher.nat.is_settled() && reply_hp.firewall != FIREWALL_UNKNOWN {
                tracing::info!(
                    target: "peeroxide::_events::holepunch::nat_settled",
                    round,
                    "NAT settled, transitioning to final punch round"
                );
                break;
            }
        }

        // Match HyperDHT `probeRound`: wait for the local NAT sampler to
        // finish, give an unstable socket one reopen/grace attempt, and do
        // not enter the final punch round while either side's firewall is
        // still UNKNOWN or both sides are randomized. `auto_sample()` now
        // always settles its analyzer after its bounded sampling budget, so
        // these awaits cannot hang merely because too few DHT nodes replied.
        let mut stable = puncher
            .analyze_with_reopen(false, &pool, runtime, &self.dht)
            .await;
        if !stable {
            stable = puncher
                .analyze_with_reopen(true, &pool, runtime, &self.dht)
                .await;
        }

        // A successful reopen changes the puncher's UDP mapping. Refresh the
        // advertised local addresses so the final PEER_HOLEPUNCH round never
        // sends stale ports from the socket that analysis discarded.
        local_punch_addrs = match puncher.primary_socket() {
            Some(sr) => match sr.socket.local_addr().await {
                Ok(addr) => puncher.punch_addresses(addr.port()),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };

        if puncher.remote_firewall >= FIREWALL_RANDOM && puncher.nat.firewall >= FIREWALL_RANDOM {
            tracing::warn!(
                local_firewall = puncher.nat.firewall,
                remote_firewall = puncher.remote_firewall,
                stable,
                "both holepunch NATs are randomized"
            );
            puncher.destroy();
            return Err(HyperDhtError::HolepunchDoubleRandomizedNats);
        }
        if puncher.remote_firewall == FIREWALL_UNKNOWN || puncher.nat.firewall == FIREWALL_UNKNOWN {
            puncher.destroy();
            return Err(HyperDhtError::HolepunchProbeTimeout);
        }
        if !stable {
            puncher.destroy();
            return Err(HyperDhtError::CannotHolepunch);
        }

        if let Some(policy) = opts.holepunch.as_ref() {
            let remote_addresses = puncher
                .remote_addresses
                .iter()
                .map(|address| Ipv4Peer {
                    host: address.host.clone(),
                    port: address.port,
                })
                .collect::<Vec<_>>();
            let local_addresses = puncher.nat.addresses.clone().unwrap_or_default();
            if !(policy)(
                puncher.remote_firewall,
                puncher.nat.firewall,
                &remote_addresses,
                &local_addresses,
            ) {
                // Mirror connect.js `abort(...)`: send an authenticated
                // ERROR_ABORTED holepunch round so the passive peer tears
                // down its matching attempt, then fail locally with the
                // stable HyperDHT error code.
                let abort_payload = HolepunchPayload {
                    error: ERROR_ABORTED,
                    firewall: puncher.nat.firewall,
                    round: last_round.saturating_add(1),
                    connected: false,
                    punching: false,
                    addresses: Some(local_punch_addrs.clone()),
                    remote_address: None,
                    token: None,
                    remote_token: cached_reply_token,
                };
                if let Ok(encrypted) = sp.encrypt(&abort_payload)
                    && let Ok(value) = Router::encode_client_holepunch(hp_id, encrypted, None)
                {
                    let _ = self
                        .dht
                        .request(
                            UserRequestParams {
                                token: None,
                                command: PEER_HOLEPUNCH,
                                target: Some(*target),
                                value: Some(value),
                                timeout_ms: None,
                                retries: None,
                                ttl: None,
                            },
                            &relay.host,
                            relay.port,
                        )
                        .await;
                }
                puncher.destroy();
                return Err(HyperDhtError::HolepunchAborted);
            }
        }

        let Some(probe_peer_address) = probe_peer_address else {
            tracing::warn!(
                target: "peeroxide::_events::holepunch::failed_no_verified_addr",
                "no remote peer address after probe rounds"
            );
            puncher.destroy();
            return Err(HyperDhtError::CannotHolepunch);
        };

        // ── Final punch round + randomized-NAT backoff ────────────────────
        // Freeze local NAT classification before gossiping the final state.
        // This matches `roundPunch` in Node and prevents late samples from
        // changing the strategy after both peers committed to punching.
        puncher.nat.freeze();

        let randomized = puncher.randomized_path();
        let mut delayed = false;

        // Node does not queue a randomized punch behind its global limiter.
        // If the slot is busy, a blind relay keeps the connection alive while
        // both sides wait 10-20 seconds and retry. Without that relay the
        // holepunch is aborted immediately.
        while randomized && !puncher.try_reserve_random_punch() {
            if !relay_retry_available {
                puncher.destroy();
                return Err(HyperDhtError::HolepunchAborted);
            }

            if !delayed {
                delayed = true;
                last_round = last_round.saturating_add(1);
                let delay_token = sp.token(&server_address.host);
                let delay_payload = HolepunchPayload {
                    error: ERROR_NONE,
                    firewall: puncher.nat.firewall,
                    round: last_round,
                    connected: false,
                    punching: false,
                    addresses: Some(local_punch_addrs.clone()),
                    remote_address: None,
                    token: Some(delay_token),
                    remote_token: cached_reply_token,
                };
                let encoded =
                    Router::encode_client_holepunch(hp_id, sp.encrypt(&delay_payload)?, None)?;
                let response = self
                    .dht
                    .request(
                        UserRequestParams {
                            token: None,
                            command: PEER_HOLEPUNCH,
                            target: Some(*target),
                            value: Some(encoded),
                            timeout_ms: None,
                            retries: None,
                            ttl: None,
                        },
                        &relay.host,
                        relay.port,
                    )
                    .await?;
                if response.error != 0 {
                    puncher.destroy();
                    return Err(HyperDhtError::HolepunchFailed);
                }
                let Some(reply_value) = response.value.as_ref() else {
                    puncher.destroy();
                    return Err(HyperDhtError::HolepunchFailed);
                };
                let hp_result = {
                    let router = self
                        .router
                        .lock()
                        .map_err(|_| HyperDhtError::ChannelClosed)?;
                    router.validate_holepunch_reply(
                        reply_value,
                        relay,
                        &response.from,
                        &response.to,
                    )?
                };
                let reply_hp = sp.decrypt(&hp_result.payload)?;
                classify_holepunch_reply(reply_hp.error, false, relay_retry_available)?;
                let verified_host = (reply_hp.remote_token == Some(delay_token))
                    .then_some(hp_result.peer_address.host.as_str());
                puncher.update_remote(
                    reply_hp.punching,
                    reply_hp.firewall,
                    reply_hp.addresses.as_deref().unwrap_or_default(),
                    verified_host,
                );
                cached_reply_token = reply_hp.token;
            }

            tokio::time::sleep(holepunch_try_later_delay()).await;
        }

        loop {
            last_round = last_round.saturating_add(1);
            let final_outbound_token = (!delayed).then(|| sp.token(&server_address.host));
            let punch_payload = HolepunchPayload {
                error: ERROR_NONE,
                firewall: puncher.nat.firewall,
                round: last_round,
                connected: false,
                punching: true,
                addresses: Some(local_punch_addrs.clone()),
                remote_address: None,
                token: final_outbound_token,
                remote_token: cached_reply_token,
            };

            let hp_punch_value =
                Router::encode_client_holepunch(hp_id, sp.encrypt(&punch_payload)?, None)?;

            tracing::info!(
                target: "peeroxide::_events::holepunch::final_punch_sent",
                round = last_round,
                peer = %format!("{}:{}", probe_peer_address.host, probe_peer_address.port),
                delayed,
                "final punch sent"
            );

            let punch_resp = self
                .dht
                .request(
                    UserRequestParams {
                        token: None,
                        command: PEER_HOLEPUNCH,
                        target: Some(*target),
                        value: Some(hp_punch_value),
                        timeout_ms: None,
                        retries: None,
                        ttl: None,
                    },
                    &relay.host,
                    relay.port,
                )
                .await?;

            if punch_resp.error != 0 {
                puncher.destroy();
                return Err(HyperDhtError::HolepunchFailed);
            }
            let Some(reply_value) = punch_resp.value.as_ref() else {
                puncher.destroy();
                return Err(HyperDhtError::HolepunchFailed);
            };
            let hp_result = {
                let router = self
                    .router
                    .lock()
                    .map_err(|_| HyperDhtError::ChannelClosed)?;
                router.validate_holepunch_reply(
                    reply_value,
                    relay,
                    &punch_resp.from,
                    &punch_resp.to,
                )?
            };
            let reply_hp = sp.decrypt(&hp_result.payload)?;

            match classify_holepunch_reply(reply_hp.error, true, relay_retry_available)? {
                HolepunchReplyDisposition::TryLater => {
                    // The reservation around the failed final control round
                    // corresponds to Node's temporary `_randomPunches`
                    // increment. Releasing it records the interval boundary;
                    // the recursive delayed round must acquire a fresh slot.
                    puncher.release_random_punch_reservation();
                    delayed = true;
                    tokio::time::sleep(holepunch_try_later_delay()).await;
                    while randomized && !puncher.try_reserve_random_punch() {
                        tokio::time::sleep(holepunch_try_later_delay()).await;
                    }
                    continue;
                }
                HolepunchReplyDisposition::Continue => {}
            }

            let verified_host = final_outbound_token
                .filter(|token| reply_hp.remote_token == Some(*token))
                .map(|_| hp_result.peer_address.host.as_str());
            puncher.update_remote(
                reply_hp.punching,
                reply_hp.firewall,
                reply_hp.addresses.as_deref().unwrap_or_default(),
                verified_host,
            );

            if !puncher.remote_holepunching {
                puncher.destroy();
                return Err(HyperDhtError::RemoteNotHolepunching);
            }
            break;
        }

        let deadline = tokio::time::Instant::now() + HOLEPUNCH_PUNCH_DEADLINE;

        // Spawn the local punch loop and race it against Connected / Aborted
        // events and the global deadline. The pinned `punch_fut` mutably
        // borrows `puncher` for the duration of the inner scope; on timeout
        // we exit the scope so the borrow is released before we call
        // `puncher.destroy()`.

        // Clone the puncher's primary UDX socket BEFORE punch_fut takes &mut
        // puncher, so it is available inside the Connected arm below.
        //
        // Per D8 (Node connect.js): the initiator's rawStream attaches to the
        // SAME socket the puncher used — that is where the NAT mapping was
        // opened by the probe exchange. Using the DHT server socket would send
        // the UDX SYN through an unrelated NAT path and never reach the peer.
        //
        // The Arc-clone keeps the socket alive after the Holepuncher is
        // dropped on the early-return; SocketPool::acquire's route_messages
        // task continues running as long as one clone exists.
        let puncher_udx: Option<UdxSocket> = puncher.primary_socket().map(|sr| sr.socket.clone());
        debug_assert!(
            puncher_udx.is_some(),
            "primary socket missing before punch loop — logic error"
        );

        if let Some(kind) = puncher.punch_kind() {
            self.stats_counters.record_punch(kind);
        }

        {
            let punch_fut = puncher.punch(&pool, runtime);
            tokio::pin!(punch_fut);
            let mut punch_done = false;
            let deadline_sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(deadline_sleep);

            loop {
                tokio::select! {
                    ev = event_rx.recv() => {
                        match ev {
                            Some(HolepunchEvent::Connected { addr }) => {
                                tracing::info!(
                                    target: "peeroxide::_events::holepunch::connected",
                                    from = %addr,
                                    "punch successful"
                                );
                                let connected_addr = Ipv4Peer {
                                    host: addr.ip().to_string(),
                                    port: addr.port(),
                                };
                                return Ok(ConnectResult {
                                    remote_public_key: nw_result.remote_public_key,
                                    server_address: connected_addr.clone(),
                                    client_address: connected_addr,
                                    is_relayed: true,
                                    noise: nw_result.clone(),
                                    local_stream_id,
                                    remote_udx: remote_payload.udx.clone(),
                                    udx_socket: puncher_udx,
                                });
                            }
                            Some(HolepunchEvent::Aborted) | None => {
                                tracing::info!(
                                    target: "peeroxide::_events::holepunch::aborted",
                                    "punch aborted"
                                );
                                return Err(HyperDhtError::HolepunchAborted);
                            }
                        }
                    }
                    _ = punch_fut.as_mut(), if !punch_done => {
                        punch_done = true;
                        tracing::debug!("local punch loop completed, awaiting Connected event");
                    }
                    _ = deadline_sleep.as_mut() => break,
                }
            }
        }

        tracing::debug!("punch deadline elapsed");
        puncher.destroy();
        Err(HyperDhtError::HolepunchProbeTimeout)
    }

    /// Establish an encrypted connection to a peer via a relay node.
    ///
    /// The relay node forwards raw UDX packets between the two peers using
    /// the blind-relay protocol. The returned [`PeerConnection`] is encrypted
    /// end-to-end with the original peer's keys (the relay cannot read the data).
    ///
    /// `relay_addr_hints` are optional addresses where the relay may be reachable
    /// directly (e.g. from the server's NoisePayload `relay_addresses`). They are
    /// tried first before falling back to full DHT routing.
    #[allow(clippy::too_many_arguments)]
    async fn relay_connection(
        &self,
        relay_through: &RelayThroughInfo,
        relay_addr_hints: &[Ipv4Peer],
        noise_result: &NoiseWrapResult,
        relay_is_initiator: bool,
        runtime: &UdxRuntime,
        data_stream_id: u32,
        relay_keep_alive: Option<Duration>,
        create_secret_stream: Option<&SecretStreamFactory>,
    ) -> Result<PeerConnection, HyperDhtError> {
        // 1. HyperDHT connection to the relay node.
        // Try known addresses first (pre-connect), then fall back to DHT routing.
        // Node.js does `dht.connect(publicKey)` — we enhance with address hints.
        let relay_identity = self.default_key_pair.clone();
        let mut relay_conn = self
            .connect_with_nodes(
                &relay_identity,
                relay_through.public_key,
                relay_addr_hints,
                runtime,
            )
            .await?;

        let relay_addr = relay_conn.current_remote_addr().ok_or_else(|| {
            HyperDhtError::StreamEstablishment("relay connection has no remote_addr".into())
        })?;
        let relay_socket = relay_conn.current_socket();

        // Relay control traffic has its own keepalive cadence. Override the
        // normal peer connection setting before Protomux takes ownership.
        let relay_keep_alive = match relay_keep_alive {
            Some(interval) if interval.is_zero() => Some(Duration::from_secs(5)),
            Some(interval) => Some(interval),
            None => self.relay_keep_alive,
        };
        relay_conn
            .stream
            .set_background_keep_alive(relay_keep_alive);

        // 2. Protomux over the control channel.
        let (mux, mux_run) = Mux::new(relay_conn.stream);
        // Keep the mux task cancellation-owned while relay setup is in
        // progress. If this future is cancelled by route racing, or any
        // setup step below fails, dropping the guard aborts the task instead
        // of detaching it.
        let mut relay_task = RelayTask::new(tokio::spawn(mux_run));

        let relay_setup = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            // The control connection being open is not enough: a relay
            // can stall forever before Protomux open or pair completion.
            let mut relay_client =
                BlindRelayClient::open(&mux, Some(relay_identity.public_key.to_vec())).await?;
            relay_client.wait_opened().await?;
            relay_client
                .pair(
                    relay_is_initiator,
                    &relay_through.token,
                    u64::from(data_stream_id),
                )
                .await
                .map_err(HyperDhtError::Relay)
        })
        .await;
        let pair_response = match relay_setup {
            Ok(result) => result?,
            Err(_) => {
                return Err(HyperDhtError::HandshakeFailed(
                    "relay open/pair timeout".into(),
                ));
            }
        };
        relay_task.set_mux(mux);

        let remote_id = u32::try_from(pair_response.remote_id).map_err(|_| {
            HyperDhtError::StreamEstablishment("relay remote_id out of u32 range".into())
        })?;

        // 4. Connect data UDX stream through the relay, reusing the control
        //    channel's socket so the relay sees traffic from the same source address.
        let mut data_stream = runtime.create_stream(data_stream_id).await?;
        data_stream.set_framed(true);
        data_stream
            .connect(&relay_socket, remote_id, relay_addr)
            .await?;

        // 5. Wrap with SecretStream::from_session using the original peer's
        //    Noise keys (end-to-end encryption through the relay).
        let async_stream = data_stream.into_async_stream();
        let ss = create_secret_stream_from_session(
            async_stream,
            noise_result,
            create_secret_stream,
            self.connection_keep_alive,
        )
        .await?;

        Ok(PeerConnection {
            stream: ss,
            remote_public_key: noise_result.remote_public_key,
            remote_addr: Some(relay_addr),
            socket: relay_socket,
            _relay_task: Some(relay_task),
            _route_lease: None,
            late_lan: None,
            _route_observation: Arc::new(RouteObservationState::default()),
        })
    }
}

/// Create a UDX stream, connect it to the remote peer, and wrap with
/// [`SecretStream::from_session`] using the Noise handshake keys.
///
/// Call after [`HyperDhtHandle::connect`] to upgrade a [`ConnectResult`]
/// into an encrypted bidirectional stream.
///
/// A fresh UDX socket bound to an ephemeral port is created for the stream.
/// To reuse an existing socket (Node.js-style single-socket multiplexing),
/// use [`establish_stream_with_socket`] instead.
pub async fn establish_stream(
    result: &ConnectResult,
    runtime: &UdxRuntime,
) -> Result<PeerConnection, HyperDhtError> {
    establish_stream_with_socket(result, runtime, None).await
}

/// Call after [`HyperDhtHandle::connect`] to upgrade a [`ConnectResult`]
/// into an encrypted bidirectional stream, optionally reusing an existing socket.
///
/// When `shared_socket` is `Some`, the stream reuses that socket (matching
/// the Node.js single-socket multiplexing model). When `None`, a fresh socket
/// bound to an ephemeral port is created.
pub async fn establish_stream_with_socket(
    result: &ConnectResult,
    runtime: &UdxRuntime,
    shared_socket: Option<UdxSocket>,
) -> Result<PeerConnection, HyperDhtError> {
    establish_stream_with_socket_factory(result, runtime, shared_socket, None, None).await
}

fn connect_episode_timeout() -> HyperDhtError {
    HyperDhtError::SecretStream(SecretStreamError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "connection episode deadline elapsed",
    )))
}

struct OwnedSetupFailure {
    error: HyperDhtError,
    cleanup_confirmed: bool,
    cleanup_debt: bool,
    transport_interrupted: bool,
}

fn builtin_setup_interrupted(error: &HyperDhtError) -> bool {
    fn interrupted_io(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::UnexpectedEof
        )
    }
    match error {
        HyperDhtError::SecretStream(SecretStreamError::UnexpectedEof) => true,
        HyperDhtError::SecretStream(SecretStreamError::Io(error)) => {
            interrupted_io(error)
                || error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<libudx::UdxError>())
                    .is_some_and(|cause| match cause {
                        libudx::UdxError::StreamClosed => true,
                        libudx::UdxError::Io(inner) => interrupted_io(inner),
                        _ => false,
                    })
        }
        _ => false,
    }
}

async fn settle_setup_error(
    setup: &mut setup_retirement::SetupGuard,
    error: HyperDhtError,
    transport_interrupted: bool,
) -> OwnedSetupFailure {
    match setup.failed().await {
        Ok(()) => OwnedSetupFailure {
            error,
            cleanup_confirmed: true,
            cleanup_debt: false,
            transport_interrupted,
        },
        Err(cleanup) => OwnedSetupFailure {
            error: HyperDhtError::StreamEstablishment(format!(
                "original setup failure: {error}; local cleanup unresolved: {cleanup}"
            )),
            cleanup_confirmed: false,
            cleanup_debt: true,
            transport_interrupted: false,
        },
    }
}

async fn establish_stream_with_retirement(
    result: &ConnectResult,
    runtime: &UdxRuntime,
    shared_socket: Option<UdxSocket>,
    factory: Option<&SecretStreamFactory>,
    keep_alive: Option<Duration>,
    registry: &Arc<setup_retirement::SetupRegistry>,
    setup_deadline: Option<tokio::time::Instant>,
) -> Result<PeerConnection, OwnedSetupFailure> {
    let untracked = |error| OwnedSetupFailure {
        error,
        cleanup_confirmed: false,
        cleanup_debt: false,
        transport_interrupted: false,
    };
    // This slice owns stream processors on an existing shared socket only.
    // A dedicated-socket path keeps its existing behavior and cannot authorize
    // the new retry until its distinct socket workers have joined ownership.
    let Some(socket) = shared_socket else {
        return establish_stream_with_socket_factory(result, runtime, None, factory, keep_alive)
            .await
            .map_err(untracked);
    };
    if let Err(error) = registry.reap().await {
        tracing::warn!(%error, "prior setup cleanup remains retained");
    }
    let remote_udx = result.remote_udx.as_ref().ok_or_else(|| {
        untracked(HyperDhtError::StreamEstablishment(
            "no remote UDX info".into(),
        ))
    })?;
    let remote_id = u32::try_from(remote_udx.id).map_err(|_| {
        untracked(HyperDhtError::StreamEstablishment(
            "remote UDX id out of u32 range".into(),
        ))
    })?;
    let address = SocketAddr::new(
        result.server_address.host.parse().map_err(|error| {
            untracked(HyperDhtError::StreamEstablishment(format!(
                "invalid address: {error}"
            )))
        })?,
        result.server_address.port,
    );
    let mut setup = registry.reserve().map_err(untracked)?;
    let raw = match setup
        .connect_raw(runtime, &socket, result.local_stream_id, remote_id, address)
        .await
    {
        Ok(raw) => raw,
        Err(error) => return Err(settle_setup_error(&mut setup, error, false).await),
    };
    let construction = create_secret_stream_from_session(raw, &result.noise, factory, keep_alive);
    let construction = match setup_deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline, construction).await {
            Ok(result) => result,
            Err(_) => Err(HyperDhtError::SecretStream(SecretStreamError::Io(
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "preferred encrypted setup deadline elapsed",
                ),
            ))),
        },
        None => construction.await,
    };
    let stream = match construction {
        Ok(stream) => stream,
        Err(error) => {
            let interrupted = factory.is_none() && builtin_setup_interrupted(&error);
            return Err(settle_setup_error(&mut setup, error, interrupted).await);
        }
    };
    if let Err(error) = setup.publish() {
        drop(stream);
        return Err(settle_setup_error(&mut setup, error, false).await);
    }
    // No await after the synchronous publication decision.
    Ok(PeerConnection {
        remote_public_key: result.remote_public_key,
        stream,
        remote_addr: Some(address),
        socket,
        _relay_task: None,
        _route_lease: None,
        late_lan: None,
        _route_observation: Arc::new(RouteObservationState::default()),
    })
}

async fn establish_stream_with_socket_factory(
    result: &ConnectResult,
    runtime: &UdxRuntime,
    shared_socket: Option<UdxSocket>,
    factory: Option<&SecretStreamFactory>,
    keep_alive: Option<Duration>,
) -> Result<PeerConnection, HyperDhtError> {
    let remote_udx = result
        .remote_udx
        .as_ref()
        .ok_or_else(|| HyperDhtError::StreamEstablishment("no remote UDX info".into()))?;

    let remote_id = u32::try_from(remote_udx.id)
        .map_err(|_| HyperDhtError::StreamEstablishment("remote UDX id out of u32 range".into()))?;

    let addr: SocketAddr = SocketAddr::new(
        result
            .server_address
            .host
            .parse()
            .map_err(|e| HyperDhtError::StreamEstablishment(format!("invalid address: {e}")))?,
        result.server_address.port,
    );

    tracing::debug!(local_id = result.local_stream_id, remote_id, %addr, "establishing UDX stream");
    let socket = if let Some(s) = shared_socket {
        s
    } else {
        let s = runtime.create_socket().await?;
        s.bind(SocketAddr::from(([0, 0, 0, 0], 0))).await?;
        s
    };
    let mut stream = runtime.create_stream(result.local_stream_id).await?;
    stream.set_framed(true);
    stream.connect(&socket, remote_id, addr).await?;

    let async_stream = stream.into_async_stream();
    let ss =
        create_secret_stream_from_session(async_stream, &result.noise, factory, keep_alive).await?;
    tracing::debug!("SecretStream established");

    Ok(PeerConnection {
        remote_public_key: result.remote_public_key,
        stream: ss,
        remote_addr: Some(addr),
        socket,
        _relay_task: None,
        _route_lease: None,
        late_lan: None,
        _route_observation: Arc::new(RouteObservationState::default()),
    })
}

async fn create_secret_stream_from_session(
    raw: UdxAsyncStream,
    noise: &NoiseWrapResult,
    factory: Option<&SecretStreamFactory>,
    keep_alive: Option<Duration>,
) -> Result<SecretStream<UdxAsyncStream>, HyperDhtError> {
    let params = SecretStreamFactoryParams::new(noise, keep_alive);
    if let Some(factory) = factory {
        return factory(raw, params).await;
    }

    let mut stream = SecretStream::from_session(
        params.is_initiator,
        raw,
        params.tx,
        params.rx,
        params.handshake_hash,
        params.remote_public_key,
    )
    .await?;
    stream.set_background_keep_alive(params.keep_alive);
    Ok(stream)
}

// ── Server-side event handler ─────────────────────────────────────────────────

const SERVER_HANDSHAKE_CLEAR_WAIT: Duration = Duration::from_secs(10);

fn normalized_server_handshake_clear_wait(wait: Duration) -> Duration {
    if wait.is_zero() {
        SERVER_HANDSHAKE_CLEAR_WAIT
    } else {
        wait
    }
}

/// Shared server-side HyperDHT protocol engine.
///
/// This owns the protocol state that must stay identical between the
/// low-level [`run_server`] loop and higher-level servers such as Hyperswarm:
/// Noise handshake framing, authenticated holepunch sessions, session
/// timeout/deduplication, and the runtime/socket-pool resources used by
/// passive holepunchers.
pub struct HyperDhtServerEngine {
    key_pair: KeyPair,
    dht: DhtHandle,
    handle: Option<HyperDhtHandle>,
    runtime: Arc<UdxRuntime>,
    pool: Arc<SocketPool>,
    random_punch_limiter: Option<Arc<crate::holepuncher::RandomPunchLimiter>>,
    handshake_clear_wait: Duration,
    sessions: std::collections::HashMap<u64, ServerEngineSession>,
    sessions_by_peer: std::collections::HashMap<[u8; 32], u64>,
    session_order: VecDeque<u64>,
    attempts: std::collections::HashMap<u64, ServerConnectionAttempt>,
    next_session_id: u64,
    holepunch_policy: Option<HolepunchPolicy>,
    handshake_factory: Option<HandshakeFactory>,
    secret_stream_factory: Option<SecretStreamFactory>,
    standalone_local_validation: LocalAddressValidationCache,
}

struct ServerEngineSession {
    payload: SecurePayload,
    remote_public_key: [u8; 32],
    created_at: Instant,
}

/// Direct listener that won a passive server connection race.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerDirectPath {
    /// Temporary NAT/holepunch socket.
    Punch,
    /// HyperDHT server socket used by the same-LAN shortcut.
    Lan,
}

/// Internal-route events emitted while a shared server engine arbitrates
/// passive direct and relay candidates.
///
/// Higher-level servers feed these events back into the engine and apply only
/// admission/delivery policy to materialized connections.
#[non_exhaustive]
#[expect(
    clippy::large_enum_variant,
    reason = "boxing PeerConnection would add a heap allocation to route arbitration"
)]
pub enum ServerRouteEvent {
    /// A temporary direct listener observed the remote UDX route.
    DirectReady {
        /// Authenticated holepunch session id.
        id: u64,
        /// Observed remote UDP address.
        addr: SocketAddr,
        /// Listener that observed the route.
        path: ServerDirectPath,
    },
    /// A blind-relay candidate finished transport and SecretStream setup.
    RelayReady {
        /// Authenticated holepunch session id.
        id: u64,
        /// Fully materialized relayed connection.
        conn: PeerConnection,
        /// Runtime lease that keeps relay transport resources alive.
        runtime: UdxRuntime,
    },
    /// A live relay connection was transactionally migrated to direct UDX.
    Upgraded {
        /// Authenticated holepunch session id.
        id: u64,
    },
    /// The staged route expired or could not be completed.
    Abort {
        /// Authenticated holepunch session id.
        id: u64,
    },
}

struct ServerConnectionAttempt {
    remote_public_key: [u8; 32],
    puncher: Option<Holepuncher>,
    punch_stream: Option<UdxStream>,
    lan_stream: Option<UdxStream>,
    local_stream_id: u32,
    remote_udx_id: u32,
    remote_reusable_socket: bool,
    punch_socket: UdxSocket,
    lan_socket: Option<UdxSocket>,
    noise_result: Option<NoiseWrapResult>,
    round: u64,
    local_firewall: u64,
    relay_retry_available: bool,
    try_later_counted: bool,
    punching: bool,
    abort_task: Option<JoinHandle<()>>,
    punch_task: Option<JoinHandle<()>>,
    local_punch_addrs: Vec<Ipv4Peer>,
    direct_upgrade: DirectUpgradeSlot,
    punch_handoff: DirectHandoffSlot,
    lan_handoff: DirectHandoffSlot,
    punch_candidate: Arc<Mutex<Option<SocketAddr>>>,
    lan_candidate: Arc<Mutex<Option<SocketAddr>>>,
    direct_claimed: Arc<AtomicBool>,
    direct_upgrade_started: Arc<AtomicBool>,
}

struct DirectUpgrade {
    control: libudx::UdxStreamControl,
    relay: RelayConnectionHandle,
}

type DirectUpgradeSlot = Arc<Mutex<Option<DirectUpgrade>>>;
type DirectHandoffSlot = Arc<Mutex<Option<libudx::UdxStreamHandoff>>>;

impl ServerConnectionAttempt {
    fn destroy(&mut self) {
        if let Some(task) = self.abort_task.take() {
            task.abort();
        }
        if let Some(task) = self.punch_task.take() {
            task.abort();
        }
        if let Some(mut puncher) = self.puncher.take() {
            puncher.destroy();
        }
        self.punch_stream.take();
        self.lan_stream.take();
    }
}

#[allow(clippy::too_many_arguments)]
fn arm_server_direct_listener(
    stream: &UdxStream,
    socket: &UdxSocket,
    remote_id: u32,
    id: u64,
    path: ServerDirectPath,
    event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    upgrade_slot: DirectUpgradeSlot,
    handoff_slot: DirectHandoffSlot,
    candidate_slot: Arc<Mutex<Option<SocketAddr>>>,
    direct_claimed: Arc<AtomicBool>,
    upgrade_started: Arc<AtomicBool>,
) -> Result<(), libudx::UdxError> {
    let hook_handoff = Arc::clone(&handoff_slot);
    stream.set_firewall_hook(socket, remote_id, move |_socket, port, ip| {
        let addr = SocketAddr::new(ip, port);
        if direct_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }

        if let Ok(mut candidate) = candidate_slot.lock() {
            *candidate = Some(addr);
        }

        let upgrade = upgrade_slot
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(upgrade) = upgrade {
            upgrade_started.store(true, Ordering::Release);
            let handoff = hook_handoff.lock().ok().and_then(|mut slot| slot.take());
            if let Some(handoff) = handoff {
                if let Err(err) = stage_server_direct_upgrade(
                    upgrade.control,
                    upgrade.relay,
                    handoff,
                    remote_id,
                    addr,
                    id,
                    event_tx.clone(),
                ) {
                    tracing::debug!(%err, id, ?path, "passive direct-upgrade staging failed; retaining relay");
                    let _ = event_tx.send(ServerRouteEvent::Abort { id });
                }
            } else {
                tracing::debug!(id, ?path, "passive direct handoff disappeared; retaining relay");
                let _ = event_tx.send(ServerRouteEvent::Abort { id });
            }
            return false;
        }

        let _ = event_tx.send(ServerRouteEvent::DirectReady { id, addr, path });
        true
    })?;
    *handoff_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(stream.handoff_token()?);
    Ok(())
}

fn stage_server_direct_upgrade(
    control: libudx::UdxStreamControl,
    relay: RelayConnectionHandle,
    handoff: libudx::UdxStreamHandoff,
    remote_id: u32,
    addr: SocketAddr,
    id: u64,
    event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
) -> Result<(), libudx::UdxError> {
    let mut route_change = control.begin_remote_change_with_handoff(handoff, remote_id, addr)?;
    tokio::spawn(async move {
        if let Err(err) = route_change.probe().await {
            tracing::debug!(%err, id, "passive direct candidate probe failed; retaining relay");
            let _ = event_tx.send(ServerRouteEvent::Abort { id });
            return;
        }
        match tokio::time::timeout(Duration::from_secs(5), route_change.confirmed()).await {
            Ok(Ok(())) => {
                if let Err(err) = route_change.probe().await {
                    tracing::debug!(%err, id, "passive direct reciprocal probe failed; retaining relay");
                    let _ = event_tx.send(ServerRouteEvent::Abort { id });
                    return;
                }
                match route_change.commit() {
                    Ok(()) => {
                        relay.abort();
                        let _ = event_tx.send(ServerRouteEvent::Upgraded { id });
                    }
                    Err(err) => {
                        tracing::debug!(%err, id, "passive direct candidate commit failed; retaining relay");
                        let _ = event_tx.send(ServerRouteEvent::Abort { id });
                    }
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(%err, id, "passive direct candidate confirmation failed; retaining relay");
                let _ = event_tx.send(ServerRouteEvent::Abort { id });
            }
            Err(_) => {
                tracing::debug!(
                    id,
                    "passive direct candidate confirmation timed out; retaining relay"
                );
                let _ = event_tx.send(ServerRouteEvent::Abort { id });
            }
        }
    });
    Ok(())
}

fn server_holepunch_abort_payload(round: u64) -> HolepunchPayload {
    server_holepunch_abort_payload_with_error(round, ERROR_ABORTED)
}

fn server_holepunch_abort_payload_with_error(round: u64, error: u64) -> HolepunchPayload {
    HolepunchPayload {
        error,
        firewall: FIREWALL_UNKNOWN,
        round,
        connected: false,
        punching: false,
        addresses: None,
        remote_address: None,
        token: None,
        remote_token: None,
    }
}

/// A responder-side Noise handshake that has received the peer's first
/// message but has not sent the server reply yet.
///
/// Policy layers inspect the decoded payload, decide firewall/relay/punch
/// policy, then call [`ServerHandshake::finish`] with the reply payload.
pub struct ServerHandshake {
    noise: NoiseWrap,
    remote_payload: NoisePayload,
    remote_public_key: [u8; 32],
    client_address: Ipv4Peer,
    peer_address: Option<Ipv4Peer>,
    inbound_mode: u64,
    local_stream_id: u32,
}

impl ServerHandshake {
    /// Decoded Noise payload supplied by the connecting peer.
    pub fn remote_payload(&self) -> &NoisePayload {
        &self.remote_payload
    }

    /// Static Noise public key authenticated by the incoming handshake.
    pub fn remote_public_key(&self) -> [u8; 32] {
        self.remote_public_key
    }

    /// Originating peer address, preferring the routed `peer_address` over
    /// the relay/transport source address.
    pub fn client_address(&self) -> &Ipv4Peer {
        &self.client_address
    }

    /// Local UDX stream id reserved for this handshake.
    pub fn local_stream_id(&self) -> u32 {
        self.local_stream_id
    }

    /// Wire-level protocol error implied by the incoming payload.
    pub fn protocol_error(&self) -> u64 {
        if self.remote_payload.version != 1 {
            ERROR_VERSION_MISMATCH
        } else if self.remote_payload.udx.is_none() {
            ERROR_ABORTED
        } else {
            ERROR_NONE
        }
    }

    /// Finish a server handshake with the same local-disclosure policy used to build its reply.
    /// The policy applies only to subsequent negotiated address refreshes on this connection.
    pub fn finish_with_local_policy(
        self,
        reply_payload: &NoisePayload,
        share_local_address: bool,
    ) -> Result<(Vec<u8>, NoiseWrapResult), HyperDhtError> {
        let (reply, mut noise) = self.finish(reply_payload)?;
        if let Some(lan) = noise.lan.as_mut() {
            Arc::make_mut(lan).responder_shares = share_local_address;
        }
        Ok((reply, noise))
    }

    /// Send the responder Noise payload and encode the correctly-routed
    /// HyperDHT handshake response.
    pub fn finish(
        mut self,
        reply_payload: &NoisePayload,
    ) -> Result<(Vec<u8>, NoiseWrapResult), HyperDhtError> {
        let noise_reply = self.noise.send(reply_payload)?;
        let noise_result = self.noise.finalize()?;

        let (reply_mode, reply_peer_address) = match self.inbound_mode {
            crate::hyperdht_messages::MODE_FROM_CLIENT => {
                (crate::hyperdht_messages::MODE_REPLY, None)
            }
            crate::hyperdht_messages::MODE_FROM_RELAY
            | crate::hyperdht_messages::MODE_FROM_SECOND_RELAY => (
                crate::hyperdht_messages::MODE_FROM_SERVER,
                self.peer_address,
            ),
            other => {
                return Err(HyperDhtError::HandshakeFailed(format!(
                    "invalid inbound server handshake mode {other}"
                )));
            }
        };

        let reply = HandshakeMessage {
            mode: reply_mode,
            noise: noise_reply,
            peer_address: reply_peer_address,
            relay_address: None,
        };
        Ok((
            crate::hyperdht_messages::encode_handshake_to_bytes(&reply)?,
            noise_result,
        ))
    }
}

impl HyperDhtServerEngine {
    /// Create a server engine sharing a [`HyperDhtHandle`]'s DHT state,
    /// randomized-NAT admission limiter, UDX runtime, and socket pool.
    pub fn new(key_pair: KeyPair, dht: &HyperDhtHandle, runtime: &UdxRuntime) -> Self {
        Self::new_with_handshake_clear_wait(key_pair, dht, runtime, SERVER_HANDSHAKE_CLEAR_WAIT)
    }

    /// Create a server engine with an explicit HyperDHT `handshakeClearWait`.
    /// A zero duration uses HyperDHT's 10 second fallback.
    pub fn new_with_handshake_clear_wait(
        key_pair: KeyPair,
        dht: &HyperDhtHandle,
        runtime: &UdxRuntime,
        handshake_clear_wait: Duration,
    ) -> Self {
        Self::from_parts(
            key_pair,
            dht.dht.clone(),
            runtime,
            Some(Arc::clone(&dht.random_punch_limiter)),
            Some(dht.clone()),
            handshake_clear_wait,
        )
    }

    fn from_parts(
        key_pair: KeyPair,
        dht: DhtHandle,
        runtime: &UdxRuntime,
        random_punch_limiter: Option<Arc<crate::holepuncher::RandomPunchLimiter>>,
        handle: Option<HyperDhtHandle>,
        handshake_clear_wait: Duration,
    ) -> Self {
        let pool = handle.as_ref().map_or_else(
            || Arc::new(SocketPool::new("0.0.0.0".into())),
            |handle| {
                Arc::new(SocketPool::with_stats(
                    "0.0.0.0".into(),
                    Arc::clone(&handle.socket_pool_stats),
                ))
            },
        );
        Self {
            key_pair,
            dht,
            handle,
            runtime: Arc::new(UdxRuntime::shared(runtime.handle())),
            pool,
            random_punch_limiter,
            handshake_clear_wait: normalized_server_handshake_clear_wait(handshake_clear_wait),
            sessions: std::collections::HashMap::new(),
            sessions_by_peer: std::collections::HashMap::new(),
            session_order: VecDeque::new(),
            attempts: std::collections::HashMap::new(),
            next_session_id: 0,
            holepunch_policy: None,
            handshake_factory: None,
            secret_stream_factory: None,
            standalone_local_validation: LocalAddressValidationCache::default(),
        }
    }

    /// Replace the default custodial Noise responder with a caller-owned
    /// noncustodial handshake factory.
    pub fn set_handshake_factory(&mut self, factory: Option<HandshakeFactory>) {
        self.handshake_factory = factory;
    }

    /// Replace the default encrypted-stream constructor with the HyperDHT
    /// `createSecretStream` equivalent.
    pub fn set_secret_stream_factory(&mut self, factory: Option<SecretStreamFactory>) {
        self.secret_stream_factory = factory;
    }

    /// Build the server-side Noise `addresses4` list exactly like
    /// `Server._localAddresses()` in HyperDHT: prepend the DHT reflexive
    /// address, then advertise only local interface hosts that pass the
    /// 500 ms self-echo validation probe.
    pub async fn server_noise_addresses4(
        &mut self,
        port: u16,
        share_local_address: bool,
    ) -> Vec<Ipv4Peer> {
        let mut addresses = Vec::new();
        if let Ok(Some(remote)) = self.dht.remote_address().await {
            addresses.push(remote);
        }

        if !share_local_address {
            return addresses;
        }

        let candidates = Holepuncher::local_addresses(port);
        if let Some(handle) = &self.handle {
            addresses.extend(handle.validate_local_addresses(&candidates).await);
            return addresses;
        }

        for candidate in candidates {
            // The legacy standalone engine cannot observe a DHT generation.
            // Reuse only a finite local self-echo sample (epoch 0), never a
            // permanent cached positive/negative across topology changes.
            let accepted = match self.standalone_local_validation.get(&candidate.host, 0, Instant::now()) {
                Some(accepted) => accepted,
                None => {
                    let accepted = validate_local_host(&self.runtime, &candidate.host).await;
                    self.standalone_local_validation.record(&candidate.host, 0, Instant::now(), accepted);
                    accepted
                }
            };
            if accepted {
                addresses.push(candidate);
            }
        }
        addresses
    }

    /// Receive and authenticate the first Noise message of a server
    /// handshake. The returned handle is completed with
    /// [`ServerHandshake::finish`] after the caller applies server policy.
    pub fn begin_handshake(
        &self,
        msg: &HandshakeMessage,
        from: &Ipv4Peer,
        peer_address: Option<&Ipv4Peer>,
    ) -> Result<ServerHandshake, HyperDhtError> {
        match &self.handshake_factory {
            Some(factory) => {
                let noise = factory(None)?;
                begin_server_handshake_with_noise(noise, msg, from, peer_address)
            }
            None => begin_server_handshake(&self.key_pair, msg, from, peer_address),
        }
    }

    /// Allocate the authenticated session id advertised in a holepunch
    /// handshake. Zero is a valid HyperDHT id, matching the JS server's
    /// array-index allocation.
    pub(crate) fn allocate_session_id(&mut self) -> u64 {
        self.clear_expired_sessions(Instant::now());
        loop {
            let id = self.next_session_id;
            self.next_session_id = self.next_session_id.wrapping_add(1);
            if !self.sessions.contains_key(&id) {
                return id;
            }
        }
    }

    /// Commit a completed Noise handshake as a holepunch session.
    ///
    /// Returns the previous session id for the same authenticated peer, if
    /// any, so a policy layer can tear down its corresponding transport state.
    pub(crate) fn register_holepunch_session(
        &mut self,
        id: u64,
        noise_result: &NoiseWrapResult,
    ) -> Option<u64> {
        self.clear_expired_sessions(Instant::now());

        if let Some(replaced) = self.sessions.remove(&id)
            && self
                .sessions_by_peer
                .get(&replaced.remote_public_key)
                .is_some_and(|current| *current == id)
        {
            self.sessions_by_peer.remove(&replaced.remote_public_key);
        }

        let remote_public_key = noise_result.remote_public_key;
        let previous = self.sessions_by_peer.insert(remote_public_key, id);
        if let Some(old_id) = previous
            && old_id != id
        {
            self.sessions.remove(&old_id);
        }

        while self.sessions.len() >= MAX_ACTIVE_SERVER_SESSIONS {
            let Some(oldest_id) = self.session_order.pop_front() else {
                // Defensive fallback for state created by future code that
                // bypasses register_holepunch_session().
                let Some(oldest_id) = self
                    .sessions
                    .iter()
                    .min_by_key(|(_, session)| session.created_at)
                    .map(|(id, _)| *id)
                else {
                    break;
                };
                self.remove_holepunch_session(oldest_id);
                self.remove_attempt_only(oldest_id);
                continue;
            };
            if self.sessions.contains_key(&oldest_id) {
                self.remove_holepunch_session(oldest_id);
                self.remove_attempt_only(oldest_id);
            }
        }

        self.sessions.insert(
            id,
            ServerEngineSession {
                payload: SecurePayload::new(noise_result.holepunch_secret),
                remote_public_key,
                created_at: Instant::now(),
            },
        );
        self.session_order.push_back(id);
        previous.filter(|old_id| *old_id != id)
    }

    /// Remove a holepunch session and return its authenticated peer key.
    pub(crate) fn remove_holepunch_session(&mut self, id: u64) -> Option<[u8; 32]> {
        let session = self.sessions.remove(&id)?;
        if self
            .sessions_by_peer
            .get(&session.remote_public_key)
            .is_some_and(|current| *current == id)
        {
            self.sessions_by_peer.remove(&session.remote_public_key);
        }
        Some(session.remote_public_key)
    }

    /// Decrypt a holepunch payload by authenticated session id in O(1).
    pub(crate) fn decrypt_holepunch(
        &mut self,
        id: u64,
        payload: &[u8],
    ) -> Result<Option<HolepunchPayload>, HyperDhtError> {
        self.clear_expired_sessions(Instant::now());
        let Some(session) = self.sessions.get(&id) else {
            return Ok(None);
        };
        Ok(Some(session.payload.decrypt(payload)?))
    }

    /// Encrypt and encode a holepunch reply using the session secret and the
    /// routing mode implied by the inbound request.
    pub(crate) fn encode_holepunch_reply(
        &mut self,
        id: u64,
        inbound_mode: u64,
        peer_address: &Ipv4Peer,
        payload: &HolepunchPayload,
    ) -> Result<Option<Vec<u8>>, HyperDhtError> {
        self.clear_expired_sessions(Instant::now());
        let Some(session) = self.sessions.get(&id) else {
            return Ok(None);
        };
        let encrypted = session.payload.encrypt(payload)?;
        let (mode, reply_id) = match inbound_mode {
            crate::hyperdht_messages::MODE_FROM_RELAY
            | crate::hyperdht_messages::MODE_FROM_SECOND_RELAY => {
                (crate::hyperdht_messages::MODE_FROM_SERVER, 0)
            }
            _ => (crate::hyperdht_messages::MODE_REPLY, id),
        };
        Ok(Some(encode_server_holepunch_reply(
            mode,
            reply_id,
            peer_address,
            encrypted,
        )?))
    }

    /// Derive the per-address authentication token for an active holepunch
    /// session.
    pub(crate) fn holepunch_token(&mut self, id: u64, host: &str) -> Option<[u8; 32]> {
        self.clear_expired_sessions(Instant::now());
        self.sessions
            .get(&id)
            .map(|session| session.payload.token(host))
    }

    /// Create a passive Holepuncher using this engine's shared UDX runtime,
    /// socket pool, and randomized-NAT admission state.
    pub(crate) async fn create_passive_holepuncher(
        &self,
        remote_firewall: u64,
        event_tx: mpsc::UnboundedSender<HolepunchEvent>,
    ) -> Result<Holepuncher, crate::socket_pool::SocketPoolError> {
        match &self.random_punch_limiter {
            Some(limiter) => {
                Holepuncher::new_with_limiter(
                    &self.pool,
                    &self.runtime,
                    true,
                    false,
                    remote_firewall,
                    event_tx,
                    Arc::clone(limiter),
                )
                .await
            }
            None => {
                Holepuncher::new(
                    &self.pool,
                    &self.runtime,
                    true,
                    false,
                    remote_firewall,
                    event_tx,
                )
                .await
            }
        }
    }

    /// Seed a passive puncher's NAT classifier using this engine's DHT.
    pub(crate) async fn auto_sample(&self, puncher: &mut Holepuncher) -> usize {
        puncher.auto_sample(&self.dht).await
    }

    /// Create a UDX stream on the engine's shared runtime.
    pub(crate) async fn create_stream(
        &self,
        local_id: u32,
    ) -> Result<libudx::UdxStream, HyperDhtError> {
        let mut stream = self.runtime.create_stream(local_id).await?;
        stream.set_framed(true);
        Ok(stream)
    }

    /// Stage the shared passive-holepunch transport before a handshake reply
    /// advertises its session id. Both the temporary punch socket and the DHT
    /// server socket are armed with the same UDX stream id so the first valid
    /// direct route wins, matching HyperDHT's LAN/punch race.
    pub async fn stage_passive_holepunch(
        &mut self,
        remote_public_key: [u8; 32],
        remote_firewall: u64,
        local_stream_id: u32,
        remote_udx: &UdxInfo,
        event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    ) -> Result<u64, HyperDhtError> {
        self.stage_passive_holepunch_with_relay_fallback(
            remote_public_key,
            remote_firewall,
            local_stream_id,
            remote_udx,
            false,
            event_tx,
        )
        .await
    }

    /// Stage a passive holepunch and record whether an already-authenticated
    /// blind-relay path is available for HyperDHT's randomized-NAT
    /// `TRY_LATER` retry flow.
    pub async fn stage_passive_holepunch_with_relay_fallback(
        &mut self,
        remote_public_key: [u8; 32],
        remote_firewall: u64,
        local_stream_id: u32,
        remote_udx: &UdxInfo,
        relay_retry_available: bool,
        event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    ) -> Result<u64, HyperDhtError> {
        if self.attempts.len() >= MAX_STAGED_PASSIVE_SERVER_ROUTES {
            return Err(HyperDhtError::HandshakeFailed(
                "passive server route capacity exhausted".into(),
            ));
        }

        let remote_id = u32::try_from(remote_udx.id).map_err(|_| {
            HyperDhtError::StreamEstablishment("remote UDX id out of u32 range".into())
        })?;

        let (holepunch_event_tx, _holepunch_event_rx) = mpsc::unbounded_channel();
        let mut puncher = self
            .create_passive_holepuncher(remote_firewall, holepunch_event_tx)
            .await
            .map_err(|err| {
                HyperDhtError::HandshakeFailed(format!(
                    "passive holepunch socket-pool acquire failed: {err}"
                ))
            })?;
        let _ = self.auto_sample(&mut puncher).await;

        let socket = puncher
            .primary_socket()
            .ok_or_else(|| {
                HyperDhtError::StreamEstablishment("puncher returned no primary socket".into())
            })?
            .socket
            .clone();
        let socket_addr = socket.local_addr().await.map_err(|err| {
            HyperDhtError::StreamEstablishment(format!("puncher socket local_addr failed: {err}"))
        })?;
        let puncher_port = socket_addr.port();

        let id = self.allocate_session_id();
        let punch_stream = self.create_stream(local_stream_id).await?;
        let direct_upgrade: DirectUpgradeSlot = Arc::new(Mutex::new(None));
        let punch_handoff: DirectHandoffSlot = Arc::new(Mutex::new(None));
        let lan_handoff: DirectHandoffSlot = Arc::new(Mutex::new(None));
        let punch_candidate = Arc::new(Mutex::new(None));
        let lan_candidate = Arc::new(Mutex::new(None));
        let direct_claimed = Arc::new(AtomicBool::new(false));
        let direct_upgrade_started = Arc::new(AtomicBool::new(false));

        arm_server_direct_listener(
            &punch_stream,
            &socket,
            remote_id,
            id,
            ServerDirectPath::Punch,
            event_tx.clone(),
            Arc::clone(&direct_upgrade),
            Arc::clone(&punch_handoff),
            Arc::clone(&punch_candidate),
            Arc::clone(&direct_claimed),
            Arc::clone(&direct_upgrade_started),
        )?;

        let mut lan_stream = None;
        let mut lan_socket = None;
        if let Some(server_socket) = self.dht.listen_socket().await?
            && !server_socket.is_same_socket(&socket)
        {
            let stream = self.create_stream(local_stream_id).await?;
            arm_server_direct_listener(
                &stream,
                &server_socket,
                remote_id,
                id,
                ServerDirectPath::Lan,
                event_tx.clone(),
                Arc::clone(&direct_upgrade),
                Arc::clone(&lan_handoff),
                Arc::clone(&lan_candidate),
                Arc::clone(&direct_claimed),
                Arc::clone(&direct_upgrade_started),
            )?;
            lan_stream = Some(stream);
            lan_socket = Some(server_socket);
        }

        let abort_tx = event_tx;
        let handshake_clear_wait = self.handshake_clear_wait;
        let abort_task = tokio::spawn(async move {
            tokio::time::sleep(handshake_clear_wait).await;
            let _ = abort_tx.send(ServerRouteEvent::Abort { id });
        });

        let local_punch_addrs = puncher.punch_addresses(puncher_port);
        let local_firewall = puncher.firewall();
        self.attempts.insert(
            id,
            ServerConnectionAttempt {
                remote_public_key,
                puncher: Some(puncher),
                punch_stream: Some(punch_stream),
                lan_stream,
                local_stream_id,
                remote_udx_id: remote_id,
                remote_reusable_socket: remote_udx.reusable_socket,
                punch_socket: socket,
                lan_socket,
                noise_result: None,
                round: 0,
                local_firewall,
                relay_retry_available,
                try_later_counted: false,
                punching: false,
                abort_task: Some(abort_task),
                punch_task: None,
                local_punch_addrs,
                direct_upgrade,
                punch_handoff,
                lan_handoff,
                punch_candidate,
                lan_candidate,
                direct_claimed,
                direct_upgrade_started,
            },
        );
        Ok(id)
    }

    /// Bind a staged passive transport to the completed Noise session.
    pub fn commit_passive_holepunch(
        &mut self,
        id: u64,
        noise_result: &NoiseWrapResult,
    ) -> Result<(), HyperDhtError> {
        let Some(attempt) = self.attempts.get(&id) else {
            return Err(HyperDhtError::HandshakeFailed(
                "passive holepunch setup disappeared before Noise finalization".into(),
            ));
        };
        if attempt.remote_public_key != noise_result.remote_public_key {
            return Err(HyperDhtError::HandshakeFailed(
                "passive holepunch peer key changed during handshake".into(),
            ));
        }

        let previous = self.register_holepunch_session(id, noise_result);
        if let Some(old_id) = previous {
            self.remove_attempt_only(old_id);
        }
        if let Some(attempt) = self.attempts.get_mut(&id) {
            attempt.noise_result = Some(noise_result.clone());
        }
        Ok(())
    }

    /// Abort and destroy all transport/session state for a passive server
    /// connection attempt.
    pub fn remove_passive_holepunch(&mut self, id: u64) -> Option<[u8; 32]> {
        let attempt_key = self.remove_attempt_only(id);
        self.remove_holepunch_session(id).or(attempt_key)
    }

    /// Destroy every in-flight passive server route without affecting
    /// already-materialized connections.
    pub fn clear_passive_holepunches(&mut self) {
        let ids: Vec<u64> = self.attempts.keys().copied().collect();
        for id in ids {
            self.remove_passive_holepunch(id);
        }
    }

    /// Return the authenticated peer key for an in-flight passive attempt.
    pub fn passive_holepunch_peer(&self, id: u64) -> Option<[u8; 32]> {
        self.attempts
            .get(&id)
            .map(|attempt| attempt.remote_public_key)
    }

    /// Route an encoded handshake reply through the staged punch socket.
    /// Full HyperDHT servers use this to expose the actual NAT mapping on the
    /// routed reply leg. Low-level compatibility servers simply ignore it.
    pub fn set_passive_handshake_reply_socket(&self, id: u64, reply: &[u8]) {
        let (Some(attempt), Some(handle)) = (self.attempts.get(&id), self.handle.as_ref()) else {
            return;
        };
        set_server_reply_socket_inner(
            &handle.server_reply_sockets,
            reply,
            attempt.punch_socket.clone(),
        );
    }

    /// Remove a pending server reply-socket override if its reply could not be
    /// delivered to the DHT request handler.
    pub fn clear_reply_socket(&self, reply: &[u8]) {
        if let Some(handle) = &self.handle {
            let _ = take_server_reply_socket(&handle.server_reply_sockets, reply);
        }
    }

    /// Process one authenticated `PEER_HOLEPUNCH` request using the engine's
    /// shared NAT/punch state and encode the reply.
    pub async fn handle_passive_holepunch(
        &mut self,
        msg: &HolepunchMessage,
        peer_address: &Ipv4Peer,
        is_server_relay: bool,
        event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    ) -> Result<Option<Vec<u8>>, HyperDhtError> {
        let remote = match self.decrypt_holepunch(msg.id, &msg.payload)? {
            Some(remote) => remote,
            None => return Ok(None),
        };
        let Some(mut attempt) = self.attempts.remove(&msg.id) else {
            self.remove_holepunch_session(msg.id);
            return Ok(None);
        };

        let server_token = if is_server_relay {
            self.holepunch_token(msg.id, &peer_address.host)
        } else {
            None
        };
        let verified_remote_host = server_token
            .filter(|token| remote.remote_token == Some(*token))
            .map(|_| peer_address.host.as_str());

        if remote.error != ERROR_NONE {
            if remote.round > attempt.round {
                attempt.round = remote.round;
            }
            let reply = self.encode_holepunch_reply(
                msg.id,
                msg.mode,
                peer_address,
                &server_holepunch_abort_payload(attempt.round),
            )?;
            attempt.destroy();
            self.remove_holepunch_session(msg.id);
            return Ok(reply);
        }

        let mut abort_unstable = false;
        if remote.round >= attempt.round {
            attempt.round = remote.round;
            if let Some(puncher) = attempt.puncher.as_mut() {
                puncher.update_remote(
                    remote.punching,
                    remote.firewall,
                    remote.addresses.as_deref().unwrap_or_default(),
                    verified_remote_host,
                );

                let old_socket = attempt.punch_socket.clone();
                let mut stable = puncher
                    .analyze_with_reopen(false, &self.pool, &self.runtime, &self.dht)
                    .await;
                if !puncher.remote_holepunching && !stable {
                    stable = puncher
                        .analyze_with_reopen(true, &self.pool, &self.runtime, &self.dht)
                        .await;
                    abort_unstable = !stable;
                }

                if !abort_unstable {
                    // HyperDHT server "fast mode": if our NAT analysis says
                    // the address claimed by the initiator is one of our own
                    // reflexive mappings, immediately punch back at the
                    // authenticated peer address. This is the counterpart to
                    // the initiator's first-round `remoteAddress` fast-open.
                    let local_is_consistent = matches!(
                        puncher.firewall(),
                        FIREWALL_OPEN | crate::hyperdht_messages::FIREWALL_CONSISTENT
                    );
                    let remote_opened_our_mapping =
                        remote.remote_address.as_ref().is_some_and(|address| {
                            puncher.nat.addresses.as_ref().is_some_and(|addresses| {
                                addresses.iter().any(|candidate| candidate == address)
                            })
                        });
                    if local_is_consistent
                        && remote_opened_our_mapping
                        && let Some(socket_ref) = puncher.primary_socket()
                    {
                        let _ = socket_ref.send_holepunch_to(
                            &peer_address.host,
                            peer_address.port,
                            false,
                        );
                    }

                    if let Some(socket_ref) = puncher.primary_socket() {
                        let new_socket = socket_ref.socket.clone();
                        if !new_socket.is_same_socket(&old_socket) {
                            match self.runtime.create_stream(attempt.local_stream_id).await {
                                Ok(mut new_stream) => {
                                    new_stream.set_framed(true);
                                    let hook = arm_server_direct_listener(
                                        &new_stream,
                                        &new_socket,
                                        attempt.remote_udx_id,
                                        msg.id,
                                        ServerDirectPath::Punch,
                                        event_tx.clone(),
                                        Arc::clone(&attempt.direct_upgrade),
                                        Arc::clone(&attempt.punch_handoff),
                                        Arc::clone(&attempt.punch_candidate),
                                        Arc::clone(&attempt.direct_claimed),
                                        Arc::clone(&attempt.direct_upgrade_started),
                                    );
                                    if hook.is_ok() {
                                        attempt.punch_stream = Some(new_stream);
                                        attempt.punch_socket = new_socket;
                                        if let Ok(addr) = attempt.punch_socket.local_addr().await {
                                            attempt.local_punch_addrs =
                                                puncher.punch_addresses(addr.port());
                                        }
                                    } else {
                                        abort_unstable = true;
                                    }
                                }
                                Err(_) => abort_unstable = true,
                            }
                        }
                    } else {
                        abort_unstable = true;
                    }
                }
                attempt.local_firewall = puncher.firewall();
            }
        }

        if abort_unstable {
            let reply = self.encode_holepunch_reply(
                msg.id,
                msg.mode,
                peer_address,
                &server_holepunch_abort_payload(attempt.round),
            )?;
            attempt.destroy();
            self.remove_holepunch_session(msg.id);
            return Ok(reply);
        }

        if remote.punching && attempt.puncher.is_some() {
            let permitted = if let (Some(policy), Some(puncher)) =
                (self.holepunch_policy.as_ref(), attempt.puncher.as_ref())
            {
                let remote_addresses = puncher
                    .remote_addresses
                    .iter()
                    .map(|address| Ipv4Peer {
                        host: address.host.clone(),
                        port: address.port,
                    })
                    .collect::<Vec<_>>();
                let local_addresses = puncher.nat.addresses.clone().unwrap_or_default();
                (policy)(
                    puncher.remote_firewall,
                    puncher.nat.firewall,
                    &remote_addresses,
                    &local_addresses,
                )
            } else {
                true
            };

            if !permitted {
                let reply = self.encode_holepunch_reply(
                    msg.id,
                    msg.mode,
                    peer_address,
                    &server_holepunch_abort_payload(attempt.round),
                )?;
                attempt.destroy();
                self.remove_holepunch_session(msg.id);
                return Ok(reply);
            }

            let random_slot_ready = attempt
                .puncher
                .as_mut()
                .is_none_or(Holepuncher::try_reserve_random_punch);
            if !random_slot_ready {
                if let Some(handle) = &self.handle {
                    handle.stats_counters.record_try_later(
                        attempt.relay_retry_available,
                        &mut attempt.try_later_counted,
                    );
                }
                // Node HyperDHT never queues a randomized passive punch
                // behind the global limiter. It returns TRY_LATER
                // immediately. When a blind-relay fallback is active the
                // attempt stays alive so the initiator can retry after its
                // 10-20s backoff; without a relay this is terminal.
                let reply_payload = if attempt.relay_retry_available {
                    let mut payload = HolepunchPayload {
                        error: ERROR_TRY_LATER,
                        firewall: attempt.local_firewall,
                        round: attempt.round,
                        connected: false,
                        punching: attempt.punching,
                        addresses: Some(attempt.local_punch_addrs.clone()),
                        remote_address: None,
                        token: None,
                        remote_token: remote.token,
                    };
                    payload.token = server_token;
                    payload
                } else {
                    server_holepunch_abort_payload_with_error(attempt.round, ERROR_TRY_LATER)
                };
                let reply =
                    self.encode_holepunch_reply(msg.id, msg.mode, peer_address, &reply_payload)?;
                if let (Some(reply), Some(handle)) = (reply.as_ref(), self.handle.as_ref()) {
                    set_server_reply_socket_inner(
                        &handle.server_reply_sockets,
                        reply,
                        attempt.punch_socket.clone(),
                    );
                }
                if attempt.relay_retry_available {
                    self.attempts.insert(msg.id, attempt);
                } else {
                    attempt.destroy();
                    self.remove_holepunch_session(msg.id);
                }
                return Ok(reply);
            }

            if attempt.local_firewall != FIREWALL_UNKNOWN
                && let Some(puncher) = attempt.puncher.as_mut()
            {
                puncher.nat.freeze();
            }
            if let Some(puncher) = attempt.puncher.take() {
                attempt.punching = true;
                attempt.punch_task = Some(self.spawn_passive_punch(puncher));
            }
        } else if attempt.local_firewall != FIREWALL_UNKNOWN
            && let Some(puncher) = attempt.puncher.as_mut()
        {
            puncher.nat.freeze();
        }

        let mut reply_payload = HolepunchPayload {
            error: ERROR_NONE,
            firewall: attempt.local_firewall,
            round: attempt.round,
            connected: false,
            punching: attempt.punching,
            addresses: Some(attempt.local_punch_addrs.clone()),
            remote_address: None,
            token: None,
            remote_token: remote.token,
        };
        reply_payload.token = server_token;
        let reply = self.encode_holepunch_reply(msg.id, msg.mode, peer_address, &reply_payload)?;
        if let (Some(reply), Some(handle)) = (reply.as_ref(), self.handle.as_ref()) {
            set_server_reply_socket_inner(
                &handle.server_reply_sockets,
                reply,
                attempt.punch_socket.clone(),
            );
        }
        self.attempts.insert(msg.id, attempt);
        Ok(reply)
    }

    /// Install a fully-established relay candidate into an in-flight passive
    /// attempt. If a direct packet already won the listener race, migration is
    /// staged immediately; otherwise the listener is armed to upgrade later.
    pub fn accept_relay_candidate(
        &mut self,
        id: u64,
        conn: &PeerConnection,
        event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    ) -> Result<bool, HyperDhtError> {
        let Some(attempt) = self.attempts.get(&id) else {
            return Ok(false);
        };
        let Some(relay_handle) = conn.relay_handle() else {
            return Ok(false);
        };
        let control = conn.transport_control();
        let punch_candidate = attempt
            .punch_candidate
            .lock()
            .ok()
            .and_then(|candidate| *candidate);
        let lan_candidate = attempt
            .lan_candidate
            .lock()
            .ok()
            .and_then(|candidate| *candidate);
        let candidate = punch_candidate
            .map(|addr| (addr, ServerDirectPath::Punch))
            .or_else(|| lan_candidate.map(|addr| (addr, ServerDirectPath::Lan)));

        if let Some((addr, path)) = candidate {
            let handoff_slot = match path {
                ServerDirectPath::Punch => &attempt.punch_handoff,
                ServerDirectPath::Lan => &attempt.lan_handoff,
            };
            let handoff = handoff_slot.lock().ok().and_then(|mut slot| slot.take());
            attempt
                .direct_upgrade_started
                .store(true, Ordering::Release);
            if let Some(handoff) = handoff {
                stage_server_direct_upgrade(
                    control,
                    relay_handle,
                    handoff,
                    attempt.remote_udx_id,
                    addr,
                    id,
                    event_tx,
                )?;
            } else {
                let _ = event_tx.send(ServerRouteEvent::Abort { id });
            }
        } else if let Ok(mut slot) = attempt.direct_upgrade.lock() {
            let close_control = control.clone();
            let close_events = event_tx.clone();
            tokio::spawn(async move {
                close_control.closed().await;
                let _ = close_events.send(ServerRouteEvent::Abort { id });
            });
            *slot = Some(DirectUpgrade {
                control,
                relay: relay_handle,
            });
        }
        Ok(true)
    }

    /// Resolve a direct-listener event. Returns a fully materialized direct
    /// connection when no live relay owns the route; otherwise it starts a
    /// transactional relay-to-direct migration and returns `None`.
    pub async fn resolve_direct_candidate(
        &mut self,
        id: u64,
        addr: SocketAddr,
        path: ServerDirectPath,
        reusable_socket: bool,
        event_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    ) -> Result<Option<([u8; 32], PeerConnection, UdxRuntime)>, HyperDhtError> {
        if self
            .attempts
            .get(&id)
            .is_some_and(|attempt| attempt.direct_upgrade_started.load(Ordering::Acquire))
        {
            return Ok(None);
        }

        let Some(mut attempt) = self.attempts.remove(&id) else {
            return Ok(None);
        };
        if let Some(task) = attempt.abort_task.take() {
            task.abort();
        }
        if let Some(task) = attempt.punch_task.take() {
            task.abort();
        }
        self.remove_holepunch_session(id);
        if let Some(mut puncher) = attempt.puncher.take() {
            puncher.destroy();
        }

        let pending_upgrade = attempt
            .direct_upgrade
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(upgrade) = pending_upgrade {
            let handoff_slot = match path {
                ServerDirectPath::Punch => &attempt.punch_handoff,
                ServerDirectPath::Lan => &attempt.lan_handoff,
            };
            if let Some(handoff) = handoff_slot.lock().ok().and_then(|mut slot| slot.take()) {
                stage_server_direct_upgrade(
                    upgrade.control,
                    upgrade.relay,
                    handoff,
                    attempt.remote_udx_id,
                    addr,
                    id,
                    event_tx,
                )?;
            }
            return Ok(None);
        }

        let selected = match path {
            ServerDirectPath::Punch => attempt
                .punch_stream
                .take()
                .map(|stream| (stream, attempt.punch_socket.clone())),
            ServerDirectPath::Lan => attempt.lan_stream.take().and_then(|stream| {
                attempt
                    .lan_socket
                    .as_ref()
                    .cloned()
                    .map(|socket| (stream, socket))
            }),
        };
        let Some((stream, socket)) = selected else {
            return Ok(None);
        };
        attempt.punch_stream.take();
        attempt.lan_stream.take();

        let noise_result = attempt.noise_result.take().ok_or_else(|| {
            HyperDhtError::HandshakeFailed(
                "passive direct route landed before Noise finalization".into(),
            )
        })?;
        let runtime = UdxRuntime::shared(self.runtime.handle());
        let async_stream = stream.into_async_stream();
        let keep_alive = self
            .handle
            .as_ref()
            .and_then(|handle| handle.connection_keep_alive);
        let secret_stream = create_secret_stream_from_session(
            async_stream,
            &noise_result,
            self.secret_stream_factory.as_ref(),
            keep_alive,
        )
        .await?;

        let mut conn = PeerConnection::with_remote_addr(
            secret_stream,
            attempt.remote_public_key,
            addr,
            socket,
            None,
        );
        if reusable_socket
            && attempt.remote_reusable_socket
            && let Some(handle) = &self.handle
        {
            handle.cache_connection_route(&mut conn);
        }
        Ok(Some((attempt.remote_public_key, conn, runtime)))
    }

    fn remove_attempt_only(&mut self, id: u64) -> Option<[u8; 32]> {
        let mut attempt = self.attempts.remove(&id)?;
        let public_key = attempt.remote_public_key;
        attempt.destroy();
        Some(public_key)
    }

    /// Materialize a direct responder connection on the DHT server socket.
    ///
    /// This keeps responder-side UDX construction, SecretStream setup,
    /// keepalive configuration, and reusable-route caching in the same engine
    /// that owns the server handshake state. The returned future owns the
    /// required handles so policy layers may spawn it without borrowing the
    /// engine actor.
    pub fn establish_direct_connection(
        &self,
        local_stream_id: u32,
        remote_udx: UdxInfo,
        client_address: Ipv4Peer,
        noise_result: NoiseWrapResult,
        reusable_socket: bool,
    ) -> impl std::future::Future<Output = Result<(PeerConnection, UdxRuntime), HyperDhtError>>
    + Send
    + 'static {
        let dht = self.dht.clone();
        let future_factory = self.clone_direct_connection_factory();
        async move {
            let socket = dht.server_socket().await?.ok_or_else(|| {
                HyperDhtError::StreamEstablishment("DHT server socket not available".into())
            })?;
            future_factory(
                socket,
                local_stream_id,
                remote_udx,
                client_address,
                noise_result,
                reusable_socket,
            )
            .await
        }
    }

    /// Materialize a direct responder connection on a specific DHT socket.
    ///
    /// This is the socket-preserving companion to
    /// [`Self::establish_direct_connection`]. Server consumers should use it
    /// when they received [`ServerEvent::PeerHandshakeOnSocket`], ensuring
    /// the responder UDX stream listens on the exact UDP source port used for
    /// the handshake reply.
    pub fn establish_direct_connection_on_socket(
        &self,
        socket: UdxSocket,
        local_stream_id: u32,
        remote_udx: UdxInfo,
        client_address: Ipv4Peer,
        noise_result: NoiseWrapResult,
        reusable_socket: bool,
    ) -> impl std::future::Future<Output = Result<(PeerConnection, UdxRuntime), HyperDhtError>>
    + Send
    + 'static {
        self.clone_direct_connection_factory()(
            socket,
            local_stream_id,
            remote_udx,
            client_address,
            noise_result,
            reusable_socket,
        )
    }

    fn clone_direct_connection_factory(
        &self,
    ) -> impl FnOnce(
        UdxSocket,
        u32,
        UdxInfo,
        Ipv4Peer,
        NoiseWrapResult,
        bool,
    ) -> OwnedConnectionFuture
    + Send
    + 'static {
        let handle = self.handle.clone();
        let runtime_handle = self.runtime.handle();
        let secret_stream_factory = self.secret_stream_factory.clone();
        move |socket, local_stream_id, remote_udx, client_address, noise_result, reusable_socket| {
            Box::pin(async move {
                let runtime = UdxRuntime::shared(runtime_handle);
                let remote_id = u32::try_from(remote_udx.id).map_err(|_| {
                    HyperDhtError::StreamEstablishment("remote UDX id out of u32 range".into())
                })?;

                // Full HyperDHT owners retain unpublished responder processors
                // independently of this cancellable encrypted-setup future.
                let mut setup = match &handle {
                    Some(handle) => {
                        handle.setup_registry.reap().await?;
                        Some(handle.setup_registry.reserve()?)
                    }
                    None => None, // Existing standalone engine compatibility.
                };
                let result: Result<(PeerConnection, UdxRuntime), HyperDhtError> = async {
                    let async_stream = match setup.as_mut() {
                        Some(setup) => {
                            setup
                                .listen_raw(&runtime, &socket, local_stream_id, remote_id)
                                .await?
                        }
                        None => {
                            let mut stream = runtime.create_stream(local_stream_id).await?;
                            stream.set_framed(true);
                            stream.set_firewall_hook(&socket, remote_id, |_, _, _| true)?;
                            stream.into_async_stream()
                        }
                    };
                    let keep_alive = handle
                        .as_ref()
                        .and_then(|handle| handle.connection_keep_alive);
                    let secret_stream = create_secret_stream_from_session(
                        async_stream,
                        &noise_result,
                        secret_stream_factory.as_ref(),
                        keep_alive,
                    )
                    .await?;

                    let remote_addr: SocketAddr =
                        format!("{}:{}", client_address.host, client_address.port)
                            .parse()
                            .map_err(|err| {
                                HyperDhtError::StreamEstablishment(format!(
                                    "invalid client address: {err}"
                                ))
                            })?;
                    let mut connection = PeerConnection::with_remote_addr(
                        secret_stream,
                        noise_result.remote_public_key,
                        remote_addr,
                        socket,
                        None,
                    );
                    if reusable_socket && let Some(handle) = &handle {
                        handle.cache_connection_route(&mut connection);
                    }
                    Ok((connection, runtime))
                }
                .await;
                match result {
                    Ok(connection) => {
                        if let Some(setup) = setup.as_mut() {
                            setup.publish()?;
                        }
                        Ok(connection)
                    }
                    Err(error) => {
                        if let Some(setup) = setup.as_mut() {
                            setup.failed().await?;
                        }
                        Err(error)
                    }
                }
            })
        }
    }

    /// Materialize a responder connection through a blind relay.
    ///
    /// The relay control connection and data stream share this engine's UDX
    /// runtime, and the resulting SecretStream uses the original server Noise
    /// session. Higher layers only choose relay policy and arbitrate whether
    /// to admit the fully-established connection. The returned future owns its
    /// handles and may be spawned independently of the engine actor.
    #[allow(clippy::too_many_arguments)]
    pub fn establish_relay_connection(
        &self,
        relay_public_key: [u8; 32],
        relay_addr: Option<SocketAddr>,
        relay_addr_hints: Vec<Ipv4Peer>,
        token: [u8; 32],
        relay_is_initiator: bool,
        noise_result: NoiseWrapResult,
        data_stream_id: u32,
    ) -> impl std::future::Future<Output = Result<(PeerConnection, UdxRuntime), HyperDhtError>>
    + Send
    + 'static {
        let handle = self.handle.clone();
        let runtime_handle = self.runtime.handle();
        let secret_stream_factory = self.secret_stream_factory.clone();
        async move {
            let handle = handle.ok_or_else(|| {
                HyperDhtError::HandshakeFailed(
                    "relay connections require a full HyperDHT server handle".into(),
                )
            })?;
            let runtime = UdxRuntime::shared(runtime_handle);
            let relay_identity = handle.default_key_pair.clone();

            let connect_fut: std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<PeerConnection, HyperDhtError>> + Send>,
            > = if let Some(addr) = relay_addr {
                tracing::debug!(?addr, "server: connecting to relay at known address");
                Box::pin(handle.connect_to(&relay_identity, relay_public_key, addr, &runtime))
            } else {
                Box::pin(handle.connect_with_nodes(
                    &relay_identity,
                    relay_public_key,
                    &relay_addr_hints,
                    &runtime,
                ))
            };
            let mut relay_conn = tokio::time::timeout(Duration::from_secs(15), connect_fut)
                .await
                .map_err(|_| HyperDhtError::HandshakeFailed("relay connect timeout".into()))??;

            let relay_addr = relay_conn.current_remote_addr().ok_or_else(|| {
                HyperDhtError::StreamEstablishment("relay connection has no remote_addr".into())
            })?;
            let relay_socket = relay_conn.current_socket();
            relay_conn
                .stream
                .set_background_keep_alive(handle.relay_keep_alive);

            let (mux, mux_run) = Mux::new(relay_conn.stream);
            let mux_task = AbortTaskOnDrop::new(tokio::spawn(mux_run));

            let relay_setup = tokio::time::timeout(Duration::from_secs(15), async {
                let mut relay_client =
                    BlindRelayClient::open(&mux, Some(relay_identity.public_key.to_vec())).await?;
                relay_client.wait_opened().await?;
                relay_client
                    .pair(relay_is_initiator, &token, u64::from(data_stream_id))
                    .await
            })
            .await;
            let pair_response = match relay_setup {
                Ok(result) => result.map_err(HyperDhtError::Relay)?,
                Err(_) => {
                    return Err(HyperDhtError::HandshakeFailed(
                        "relay open/pair timeout".into(),
                    ));
                }
            };

            let remote_id = u32::try_from(pair_response.remote_id).map_err(|_| {
                HyperDhtError::StreamEstablishment("relay remote_id out of u32 range".into())
            })?;

            handle.setup_registry.reap().await?;
            let mut setup = handle.setup_registry.reserve()?;
            let result: Result<(PeerConnection, UdxRuntime), HyperDhtError> = async {
                let async_stream = setup
                    .connect_raw(
                        &runtime,
                        &relay_socket,
                        data_stream_id,
                        remote_id,
                        relay_addr,
                    )
                    .await?;
                let secret_stream = create_secret_stream_from_session(
                    async_stream,
                    &noise_result,
                    secret_stream_factory.as_ref(),
                    handle.connection_keep_alive,
                )
                .await?;

                let mut connection = PeerConnection::with_remote_addr(
                    secret_stream,
                    noise_result.remote_public_key,
                    relay_addr,
                    relay_socket,
                    mux_task.into_inner(),
                );
                if let Some(relay_task) = connection._relay_task.as_mut() {
                    relay_task.set_mux(mux);
                }
                connection.late_lan = late_lan::Session::new(
                    &connection,
                    &noise_result,
                    data_stream_id,
                    &handle,
                    late_lan::Disclosure::Responder,
                );
                Ok((connection, runtime))
            }
            .await;
            match result {
                Ok(connection) => {
                    setup.publish()?;
                    Ok(connection)
                }
                Err(error) => {
                    setup.failed().await?;
                    Err(error)
                }
            }
        }
    }

    /// Spawn the active passive-punch probe loop on the same runtime/socket
    /// pool used to create and analyze the puncher.
    pub(crate) fn spawn_passive_punch(&self, mut puncher: Holepuncher) -> JoinHandle<()> {
        if let (Some(handle), Some(kind)) = (self.handle.as_ref(), puncher.punch_kind()) {
            handle.stats_counters.record_punch(kind);
        }
        let pool = Arc::clone(&self.pool);
        let runtime = Arc::clone(&self.runtime);
        tokio::spawn(async move {
            puncher.punch(&pool, &runtime).await;
            puncher.destroy();
        })
    }

    fn clear_expired_sessions(&mut self, now: Instant) {
        while let Some(id) = self.session_order.front().copied() {
            let Some(session) = self.sessions.get(&id) else {
                self.session_order.pop_front();
                continue;
            };
            if now.saturating_duration_since(session.created_at) < self.handshake_clear_wait {
                break;
            }
            self.session_order.pop_front();
            self.remove_holepunch_session(id);
            self.remove_attempt_only(id);
        }
    }
}

struct AbortTaskOnDrop(Option<JoinHandle<()>>);

impl AbortTaskOnDrop {
    fn new(task: JoinHandle<()>) -> Self {
        Self(Some(task))
    }

    fn into_inner(mut self) -> Option<JoinHandle<()>> {
        self.0.take()
    }
}

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

fn begin_server_handshake(
    key_pair: &KeyPair,
    msg: &HandshakeMessage,
    from: &Ipv4Peer,
    peer_address: Option<&Ipv4Peer>,
) -> Result<ServerHandshake, HyperDhtError> {
    begin_server_handshake_with_noise(
        NoiseWrap::new_responder(key_pair.to_noise_keypair()),
        msg,
        from,
        peer_address,
    )
}

fn begin_server_handshake_with_noise(
    mut noise: NoiseWrap,
    msg: &HandshakeMessage,
    from: &Ipv4Peer,
    peer_address: Option<&Ipv4Peer>,
) -> Result<ServerHandshake, HyperDhtError> {
    let remote_payload = noise.recv(&msg.noise)?;
    let remote_public_key = noise
        .remote_public_key()
        .copied()
        .ok_or_else(|| HyperDhtError::HandshakeFailed("missing remote public key".into()))?;

    Ok(ServerHandshake {
        noise,
        remote_payload,
        remote_public_key,
        client_address: peer_address.cloned().unwrap_or_else(|| from.clone()),
        peer_address: peer_address.cloned(),
        inbound_mode: msg.mode,
        local_stream_id: next_stream_id()?,
    })
}

fn encode_server_holepunch_reply(
    mode: u64,
    id: u64,
    peer_address: &Ipv4Peer,
    payload: Vec<u8>,
) -> Result<Vec<u8>, HyperDhtError> {
    let reply = HolepunchMessage {
        mode,
        id,
        payload,
        peer_address: Some(peer_address.clone()),
    };
    Ok(crate::hyperdht_messages::encode_holepunch_msg_to_bytes(
        &reply,
    )?)
}

/// Legacy opaque server-session marker retained for source compatibility.
/// New server implementations should use [`HyperDhtServerEngine`].
pub struct ServerSession {
    _private: (),
}

/// Run the server-side request loop for peer handshakes and holepunches.
pub async fn run_server(
    mut event_rx: mpsc::UnboundedReceiver<ServerEvent>,
    config: ServerConfig,
    runtime: UdxRuntime,
    dht: DhtHandle,
) {
    let mut engine = HyperDhtServerEngine::from_parts(
        config.key_pair.clone(),
        dht,
        &runtime,
        None,
        None,
        config.handshake_clear_wait,
    );
    engine.holepunch_policy = config.holepunch.clone();
    engine.set_handshake_factory(config.create_handshake.clone());
    engine.set_secret_stream_factory(config.create_secret_stream.clone());
    let (route_tx, mut route_rx) = mpsc::unbounded_channel::<ServerRouteEvent>();

    let mut gc = tokio::time::interval(Duration::from_secs(1));
    gc.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = gc.tick() => {
                engine.clear_expired_sessions(Instant::now());
            }
            route = route_rx.recv() => {
                let Some(route) = route else {
                    break;
                };
                match route {
                    ServerRouteEvent::DirectReady { id, addr, path } => {
                        match engine
                            .resolve_direct_candidate(
                                id,
                                addr,
                                path,
                                config.reusable_socket,
                                route_tx.clone(),
                            )
                            .await
                        {
                            Ok(Some((_remote_pk, conn, _runtime))) => {
                                // `run_server` is the low-level protocol utility and has no
                                // connection-delivery surface. Exercise the same shared route
                                // materialization path, then close the resulting transport.
                                conn.transport_control().destroy();
                            }
                            Ok(None) => {}
                            Err(err) => {
                                tracing::debug!(id, %err, "low-level direct route failed");
                                engine.remove_passive_holepunch(id);
                            }
                        }
                    }
                    ServerRouteEvent::RelayReady { id, conn, .. } => {
                        conn.transport_control().destroy();
                        engine.remove_passive_holepunch(id);
                    }
                    ServerRouteEvent::Upgraded { id } | ServerRouteEvent::Abort { id } => {
                        engine.remove_passive_holepunch(id);
                    }
                }
            }
            event = event_rx.recv() => {
                let Some(event) = event else {
                    break;
                };
                match event {
                    ServerEvent::PeerHandshake {
                        msg,
                        from,
                        peer_address,
                        target,
                        reply_tx,
                    } => {
                        let _ = target;
                        let reply = handle_server_handshake(
                            &config,
                            &mut engine,
                            route_tx.clone(),
                            msg,
                            &from,
                            peer_address.as_ref(),
                        )
                        .await;
                        let _ = reply_tx.send(reply);
                    }
                    ServerEvent::PeerHandshakeOnSocket {
                        msg,
                        from,
                        peer_address,
                        target,
                        socket: _,
                        reply_tx,
                    } => {
                        let _ = target;
                        let reply = handle_server_handshake(
                            &config,
                            &mut engine,
                            route_tx.clone(),
                            msg,
                            &from,
                            peer_address.as_ref(),
                        )
                        .await;
                        let _ = reply_tx.send(reply);
                    }
                    ServerEvent::PeerHolepunch {
                        msg,
                        from: _,
                        peer_address,
                        target: _,
                        reply_tx,
                    } => {
                        let reply = engine
                            .handle_passive_holepunch(
                                &msg,
                                &peer_address,
                                false,
                                route_tx.clone(),
                            )
                            .await
                            .ok()
                            .flatten();
                        let _ = reply_tx.send(reply);
                    }
                    ServerEvent::PeerHolepunchOnSocket {
                        msg,
                        from: _,
                        peer_address,
                        target: _,
                        socket: _,
                        reply_tx,
                    } => {
                        let reply = engine
                            .handle_passive_holepunch(
                                &msg,
                                &peer_address,
                                false,
                                route_tx.clone(),
                            )
                            .await
                            .ok()
                            .flatten();
                        let _ = reply_tx.send(reply);
                    }
                }
            }
        }
    }

    engine.clear_passive_holepunches();
}

async fn handle_server_handshake(
    config: &ServerConfig,
    engine: &mut HyperDhtServerEngine,
    route_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    msg: HandshakeMessage,
    from: &Ipv4Peer,
    peer_address: Option<&Ipv4Peer>,
) -> Option<Vec<u8>> {
    let handshake = engine.begin_handshake(&msg, from, peer_address).ok()?;
    if handshake.remote_payload().error != ERROR_NONE {
        return None;
    }

    // `run_server` is also the low-level Noise handshake test/utility surface.
    // Keep its historical permissive behavior when the peer omits UDX: it can
    // still complete Noise and derive session keys, but simply cannot stage a
    // transport/holepunch. Hyperswarm uses `ServerHandshake::protocol_error`
    // and retains the JS server's stricter UDX requirement.
    let reply_error = if handshake.remote_payload().version == 1 {
        ERROR_NONE
    } else {
        ERROR_VERSION_MISMATCH
    };
    let local_stream_id = handshake.local_stream_id();
    let remote_public_key = handshake.remote_public_key();

    let staged_holepunch = if reply_error == ERROR_NONE
        && peer_address.is_some()
        && config.firewall != FIREWALL_OPEN
        && config.holepunch_enabled
    {
        match handshake.remote_payload().udx.as_ref() {
            Some(remote_udx) => engine
                .stage_passive_holepunch(
                    remote_public_key,
                    handshake.remote_payload().firewall,
                    local_stream_id,
                    remote_udx,
                    route_tx,
                )
                .await
                .ok(),
            None => None,
        }
    } else {
        None
    };

    let listen_port = match engine.dht.listen_socket().await.ok().flatten() {
        Some(socket) => socket.local_addr().await.ok().map(|addr| addr.port()),
        None => None,
    }
    .unwrap_or(0);
    let addresses4 = engine
        .server_noise_addresses4(listen_port, config.share_local_address)
        .await;

    let reply_payload = NoisePayload {
        version: 1,
        error: reply_error,
        firewall: config.firewall,
        holepunch: staged_holepunch.map(|id| crate::hyperdht_messages::HolepunchInfo {
            id,
            relays: Vec::new(),
        }),
        addresses4,
        addresses6: vec![],
        udx: Some(UdxInfo {
            version: 1,
            reusable_socket: config.reusable_socket,
            id: if reply_error == ERROR_NONE {
                u64::from(local_stream_id)
            } else {
                0
            },
            seq: 0,
        }),
        secret_stream: Some(SecretStreamInfo { version: 1 }),
        relay_through: None,
        relay_addresses: None,
    };

    let finished = handshake.finish(&reply_payload);
    let (reply, noise_result) = match finished {
        Ok(result) => result,
        Err(_) => {
            if let Some(id) = staged_holepunch {
                engine.remove_passive_holepunch(id);
            }
            return None;
        }
    };
    if let Some(id) = staged_holepunch
        && engine.commit_passive_holepunch(id, &noise_result).is_err()
    {
        engine.remove_passive_holepunch(id);
        return None;
    }
    Some(reply)
}

/// Result returned by [`build_passive_holepunch_reply`].
#[non_exhaustive]
pub struct PassiveHolepunchReply {
    /// Fully-encoded [`HolepunchMessage`] bytes ready to send on the wire.
    pub reply_bytes: Vec<u8>,
    /// Decrypted incoming holepunch payload from the remote peer.
    pub remote_hp: HolepunchPayload,
    /// The [`SecurePayload`] instance used for this exchange; reuse it across rounds for token continuity.
    pub payload: SecurePayload,
    /// Constructed [`Holepuncher`]; caller decides whether to spawn `punch()` or retain it.
    pub puncher: Holepuncher,
}

/// Build a passive (server-side) holepunch reply from raw encrypted bytes.
///
/// Pass `dht = Some(&dht_handle)` to run the puncher's autoSample
/// before returning (required for the `coerce_firewall` revert to be
/// safe on the passive path). Tests may pass `None` to skip sampling.
#[allow(clippy::too_many_arguments)]
pub async fn build_passive_holepunch_reply(
    config_firewall: u64,
    pool: &SocketPool,
    runtime: &UdxRuntime,
    peer_address: &Ipv4Peer,
    holepunch_secret: [u8; 32],
    incoming_payload: &[u8],
    msg_id: u64,
    event_tx: mpsc::UnboundedSender<HolepunchEvent>,
    dht: Option<&crate::rpc::DhtHandle>,
) -> Result<PassiveHolepunchReply, HyperDhtError> {
    let sp = SecurePayload::new(holepunch_secret);
    let remote_hp = sp.decrypt(incoming_payload)?;

    let mut puncher = Holepuncher::new(pool, runtime, true, false, remote_hp.firewall, event_tx)
        .await
        .map_err(|_| HyperDhtError::HolepunchFailed)?;

    if let Some(addrs) = &remote_hp.addresses {
        puncher.update_remote(
            true,
            remote_hp.firewall,
            addrs,
            Some(peer_address.host.as_str()),
        );
    }

    // Seed the passive puncher's NAT classifier BEFORE the caller spawns
    // punch(). Symmetric to the initiator path — without this the passive
    // NAT stays UNKNOWN and the coerce_firewall divergence has to lie.
    // Critical: this is what makes the T8 coerce_firewall revert safe on
    // the passive path.
    if let Some(dht_handle) = dht {
        let added = puncher.auto_sample(dht_handle).await;
        tracing::debug!(
            added,
            firewall = puncher.nat.firewall,
            "passive auto_sample"
        );
    }

    // Advertise the passive puncher's reachable addresses so the initiator
    // probes back at us. Prefer autoSample-derived reflexive samples
    // (`puncher.nat.addresses`); fall back to local LAN interfaces when
    // empty. Echoing `peer_address` here would tell the initiator to
    // punch its own reflexive address. Mirrors the algorithm used on the
    // initiator side (Node `hyperdht/lib/holepuncher.js:221-227`).
    let local_punch_addrs: Vec<Ipv4Peer> = match puncher.primary_socket() {
        Some(sr) => match sr.socket.local_addr().await {
            Ok(addr) => puncher.punch_addresses(addr.port()),
            Err(_) => Vec::new(),
        },
        None => Vec::new(),
    };

    let reply_hp = HolepunchPayload {
        error: 0,
        firewall: config_firewall,
        round: remote_hp.round,
        connected: false,
        punching: remote_hp.punching,
        addresses: Some(local_punch_addrs),
        // Server replies use `remoteAddress: null`; the address proof belongs
        // only to the initiator's fast-open request.
        remote_address: None,
        token: Some(sp.token(&peer_address.host)),
        remote_token: remote_hp.token,
    };

    let encrypted_reply = sp.encrypt(&reply_hp)?;

    let reply_msg = HolepunchMessage {
        mode: crate::hyperdht_messages::MODE_REPLY,
        id: msg_id,
        payload: encrypted_reply,
        peer_address: Some(peer_address.clone()),
    };

    let reply_bytes = crate::hyperdht_messages::encode_holepunch_msg_to_bytes(&reply_msg)?;

    Ok(PassiveHolepunchReply {
        reply_bytes,
        remote_hp,
        payload: sp,
        puncher,
    })
}

// Every child remains owned through spawn cancellation and the outer select.
// In particular, dropping the losing JoinHandle must not detach its task.
struct AbortDhtTasksOnDrop(Vec<tokio::task::AbortHandle>);

impl Drop for AbortDhtTasksOnDrop {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

// ── Spawn ─────────────────────────────────────────────────────────────────────

/// Create a HyperDHT instance and start its background tasks.
pub async fn spawn(
    runtime: &UdxRuntime,
    config: HyperDhtConfig,
) -> Result<
    (
        JoinHandle<Result<(), HyperDhtError>>,
        HyperDhtHandle,
        mpsc::UnboundedReceiver<ServerEvent>,
    ),
    HyperDhtError,
> {
    let default_key_pair = config
        .key_pair
        .clone()
        .or_else(|| config.seed.map(KeyPair::from_seed))
        .unwrap_or_else(KeyPair::generate);
    let connection_keep_alive = config.connection_keep_alive.map(|interval| {
        if interval.is_zero() {
            Duration::from_secs(5)
        } else {
            interval
        }
    });
    let relay_keep_alive = config.relay_keep_alive.map(|interval| {
        if interval.is_zero() {
            Duration::from_secs(5)
        } else {
            interval
        }
    });
    let network_watch_interval = config.network_watch_interval;
    let random_punch_interval = if config.random_punch_interval.is_zero() {
        Duration::from_secs(20)
    } else {
        config.random_punch_interval
    };
    let random_punch_limiter = crate::holepuncher::RandomPunchLimiter::new(
        random_punch_interval,
        config.defer_random_punch,
    );
    let bind_host: Arc<str> = Arc::from(config.dht.host.as_str());
    let (dht_join, dht_handle) = crate::rpc::spawn(runtime, config.dht).await?;
    let mut owned_tasks = AbortDhtTasksOnDrop(vec![dht_join.abort_handle()]);
    let persistent_config = config.persistent;

    let request_rx = dht_handle
        .subscribe_requests()
        .await
        .ok_or(HyperDhtError::ChannelClosed)?;

    let router = Arc::new(Mutex::new(Router::with_limits(
        persistent_config.max_lru_size,
        persistent_config.max_lru_age,
    )));
    let (server_tx, server_rx) = mpsc::unbounded_channel();
    let server_routes: ServerEventRoutes = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let server_controls: ServerControlRoutes =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (admin_tx, admin_rx) = mpsc::unbounded_channel::<AdminRequest>();
    let server_reply_sockets = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let pending_server_handshakes: PendingServerHandshakes =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let server_holepunch_slots = Arc::new(Semaphore::new(MAX_INFLIGHT_SERVER_HOLEPUNCHES));

    let request_task = tokio::spawn(run_request_handler(
        request_rx,
        persistent_config,
        dht_handle.clone(),
        Arc::clone(&router),
        server_tx.clone(),
        Arc::clone(&server_routes),
        Arc::clone(&server_reply_sockets),
        pending_server_handshakes,
        server_holepunch_slots,
        admin_rx,
    ));
    owned_tasks.0.push(request_task.abort_handle());

    let (network_tx, _) = broadcast::channel(16);
    let socket_pool_stats = Arc::new(SocketPoolStatsCounters::default());

    let active_connections = Arc::new(Mutex::new(Vec::new()));
    let setup_registry = Arc::new(setup_retirement::SetupRegistry::new(Arc::clone(
        &active_connections,
    )));

    let handle = HyperDhtHandle {
        dht: dht_handle,
        default_key_pair,
        bind_host,
        runtime_handle: runtime.handle(),
        active_connections,
        setup_registry,
        raw_streams: Arc::new(Mutex::new(Vec::new())),
        router,
        server_tx,
        server_routes,
        server_controls,
        admin_tx,
        current_relay_addresses: Arc::new(Mutex::new(Vec::new())),
        current_relays: Arc::new(Mutex::new(Vec::new())),
        server_reply_sockets,
        connection_keep_alive,
        relay_keep_alive,
        reusable_routes: Arc::new(Mutex::new(std::collections::HashMap::new())),
        relay_address_cache: Arc::new(Mutex::new(RelayAddressCache::default())),
        next_route_generation: Arc::new(AtomicU64::new(1)),
        random_punch_limiter,
        network_generation: Arc::new(AtomicU64::new(1)),
        network_tx,
        validated_local_addresses: Arc::new(Mutex::new(LocalAddressValidationCache::default())),
        listening_targets: Arc::new(Mutex::new(HashSet::new())),
        connectable: Arc::new(AtomicBool::new(true)),
        destroyed: Arc::new(AtomicBool::new(false)),
        stats_counters: Arc::new(HyperDhtStatsCounters::default()),
        socket_pool_stats,
    };

    let network_task = network_watch_interval
        .filter(|interval| !interval.is_zero())
        .map(|watch_interval| {
            let handle = handle.clone();
            tokio::spawn(async move {
                let mut previous = network_fingerprint_sample(libudx::network_interfaces());
                let mut ticker = tokio::time::interval(watch_interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    let current = network_fingerprint_sample(libudx::network_interfaces());
                    if let Err(err) = refresh_network_fingerprint(
                        &mut previous, current, handle.network_changed()
                    ).await {
                        tracing::debug!(%err, "automatic HyperDHT network refresh failed");
                        if matches!(err, HyperDhtError::Destroyed | HyperDhtError::ChannelClosed) {
                            break;
                        }
                    }
                }
            })
        });

    if let Some(task) = &network_task {
        owned_tasks.0.push(task.abort_handle());
    }
    let join = tokio::spawn(async move {
        let _owned_tasks = owned_tasks;
        let result = tokio::select! {
            res = dht_join => {
                match res {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(HyperDhtError::Dht(e)),
                    Err(_) => Err(HyperDhtError::ChannelClosed),
                }
            }
            res = request_task => {
                match res {
                    Ok(()) => Ok(()),
                    Err(_) => Err(HyperDhtError::ChannelClosed),
                }
            }
        };
        if let Some(task) = network_task {
            task.abort();
        }
        result
    });
    Ok((join, handle, server_rx))
}

type LocalNetworkFingerprint = Vec<(String, IpAddr, IpAddr)>;

// A failed OS enumeration is not an observed empty network. Keep actual
// empty snapshots distinct from missing evidence, including at startup.
fn network_fingerprint_sample<E>(
    interfaces: Result<Vec<libudx::NetworkInterface>, E>,
) -> Option<LocalNetworkFingerprint> {
    interfaces.ok().map(local_network_fingerprint)
}

async fn refresh_network_fingerprint(
    previous: &mut Option<LocalNetworkFingerprint>,
    current: Option<LocalNetworkFingerprint>,
    refresh: impl Future<Output = Result<u64, HyperDhtError>>,
) -> Result<(), HyperDhtError> {
    let Some(current) = current else { return Ok(()); };
    if previous.as_ref() == Some(&current) { return Ok(()); }
    // Startup with a successful OS sample already has a baseline. If the
    // initial enumeration failed, the first genuine sample must refresh once:
    // we cannot prove the existing DHT/listener route still matches it.
    // A transient DHT failure leaves the last proved fingerprint (or unknown)
    // intact. A later successful existing watch tick may retry.
    refresh.await?;
    *previous = Some(current);
    Ok(())
}

fn local_network_fingerprint(
    interfaces: Vec<libudx::NetworkInterface>,
) -> LocalNetworkFingerprint {
    let mut fingerprint = interfaces
        .into_iter()
        .filter(|interface| !interface.internal)
        .map(|interface| (interface.name, interface.address, interface.netmask))
        .collect::<Vec<_>>();
    fingerprint.sort_unstable();
    // Discovery topology is a set; duplicate identical OS rows do not
    // change an address, route prefix, or interface name.
    fingerprint.dedup();
    fingerprint
}

// Historical self-echo optimization is not permanent authority. An OS
// permission or route can change while an interface retains the same IPv4.
#[derive(Default)]
struct LocalAddressValidationCache {
    entries: HashMap<String, LocalAddressValidation>,
}

struct LocalAddressValidation {
    generation: u64,
    expires: Instant,
    accepted: bool,
}

impl LocalAddressValidationCache {
    fn get(&self, host: &str, generation: u64, now: Instant) -> Option<bool> {
        self.entries.get(host).filter(|sample|
            sample.generation == generation && now < sample.expires
        ).map(|sample| sample.accepted)
    }

    fn record(&mut self, host: &str, generation: u64, now: Instant, accepted: bool) {
        self.entries.retain(|_, sample| sample.generation == generation && now < sample.expires);
        // Actual interface counts are small. Avoid unbounded historic IPs.
        if self.entries.len() >= 128 && !self.entries.contains_key(host) {
            return;
        }
        let ttl = if accepted { Duration::from_secs(30) } else { Duration::from_secs(5) };
        self.entries.insert(host.to_owned(), LocalAddressValidation {
            generation, expires: now + ttl, accepted,
        });
    }
}

async fn validate_current_local_host(
    runtime: &UdxRuntime,
    cache: &Mutex<LocalAddressValidationCache>,
    network: &AtomicU64,
    generation: u64,
    host: &str,
) -> bool {
    validate_current_local_sample(cache, network, generation, host, validate_local_host(runtime, host)).await
}

async fn validate_current_local_sample(
    cache: &Mutex<LocalAddressValidationCache>,
    network: &AtomicU64,
    generation: u64,
    host: &str,
    probe: impl Future<Output = bool>,
) -> bool {
    if network.load(Ordering::Acquire) != generation { return false; }
    let sample = match cache.lock() {
        Ok(cache) => cache.get(host, generation, Instant::now()),
        Err(_) => return false,
    };
    if let Some(accepted) = sample {
        return accepted && network.load(Ordering::Acquire) == generation;
    }
    let accepted = probe.await;
    {
        let Ok(mut cache) = cache.lock() else { return false; };
        if network.load(Ordering::Acquire) != generation { return false; }
        cache.record(host, generation, Instant::now(), accepted);
    }
    accepted && network.load(Ordering::Acquire) == generation
}

#[cfg(test)]
mod local_validation_epoch_tests {
    use super::*;

    #[test]
    fn same_ip_rechecks_both_polarities_on_new_epoch_and_expiry() {
        let mut cache = LocalAddressValidationCache::default();
        let start = Instant::now();
        let host = "192.168.1.9";
        cache.record(host, 1, start, false);
        assert_eq!(cache.get(host, 1, start), Some(false));
        assert_eq!(cache.get(host, 2, start), None);
        assert_eq!(cache.get(host, 1, start + Duration::from_secs(5)), None);
        cache.record(host, 2, start, true);
        assert_eq!(cache.get(host, 2, start), Some(true));
        assert_eq!(cache.get(host, 1, start), None);
        assert_eq!(cache.get(host, 3, start), None);
        assert_eq!(cache.get(host, 2, start + Duration::from_secs(30)), None);
        cache.record(host, 3, start, false);
        assert_eq!(cache.get(host, 3, start), Some(false));
        assert_eq!(cache.entries.len(), 1);
    }

    #[tokio::test]
    async fn late_probe_cannot_poison_new_epoch_for_either_polarity() {
        for old_answer in [false, true] {
            let cache = Arc::new(Mutex::new(LocalAddressValidationCache::default()));
            let network = Arc::new(AtomicU64::new(1));
            let old_cache = Arc::clone(&cache);
            let old_network = Arc::clone(&network);
            let (started, started_rx) = oneshot::channel();
            let (release, release_rx) = oneshot::channel();
            let old = tokio::spawn(async move {
                validate_current_local_sample(&old_cache, &old_network, 1, "192.0.2.9", async {
                    started.send(()).unwrap();
                    release_rx.await.unwrap();
                    old_answer
                }).await
            });
            started_rx.await.unwrap();
            network.store(2, Ordering::Release);
            let new_answer = !old_answer;
            assert_eq!(validate_current_local_sample(&cache, &network, 2, "192.0.2.9",
                async { new_answer }).await, new_answer);
            release.send(()).unwrap();
            assert!(!old.await.unwrap());
            assert_eq!(cache.lock().unwrap().get("192.0.2.9", 2, Instant::now()), Some(new_answer));
            assert_eq!(cache.lock().unwrap().get("192.0.2.9", 1, Instant::now()), None);
            assert_eq!(validate_current_local_sample(&cache, &network, 2, "192.0.2.9",
                async { panic!("current cached sample must not probe again") }).await, new_answer);
        }
    }

    #[tokio::test]
    async fn failed_refresh_keeps_original_fingerprint_for_next_existing_tick() {
        let mut previous = Some(vec![("fixture".into(), "192.0.2.9".parse().unwrap(), "255.255.255.0".parse().unwrap())]);
        let current = Some(vec![("fixture".into(), "192.0.2.9".parse().unwrap(), "255.255.0.0".parse().unwrap())]);
        let original = previous.clone();
        assert!(refresh_network_fingerprint(&mut previous, current.clone(), async {
            Err(HyperDhtError::HandshakeFailed("synthetic transient refresh".into()))
        }).await.is_err());
        assert_eq!(previous, original);
        refresh_network_fingerprint(&mut previous, current.clone(), async { Ok(2) }).await.unwrap();
        assert_eq!(previous, current);
        refresh_network_fingerprint(&mut previous, current, async {
            panic!("unchanged topology must not refresh again")
        }).await.unwrap();
    }

    #[tokio::test]
    async fn failed_interface_enumeration_never_fabricates_a_network_change() {
        let valid = Some(vec![("fixture".into(), "192.0.2.9".parse().unwrap(), "255.255.255.0".parse().unwrap())]);
        let failure = || network_fingerprint_sample::<std::io::Error>(Err(std::io::Error::other("synthetic getifaddrs failure")));
        let empty = network_fingerprint_sample::<std::io::Error>(Ok(Vec::new()));
        assert!(failure().is_none());
        assert_eq!(empty, Some(Vec::new()));

        let mut previous = failure();
        refresh_network_fingerprint(&mut previous, failure(), async {
            panic!("failed initial enumeration is not a network change")
        }).await.unwrap();
        assert_eq!(previous, None);
        let mut refreshes = 0;
        refresh_network_fingerprint(&mut previous, valid.clone(), async {
            refreshes += 1;
            Err(HyperDhtError::HandshakeFailed("synthetic initial recovery refresh".into()))
        }).await.unwrap_err();
        assert_eq!(previous, None);
        refresh_network_fingerprint(&mut previous, failure(), async {
            panic!("failed sample must not retry initial recovery")
        }).await.unwrap();
        refresh_network_fingerprint(&mut previous, valid.clone(), async {
            refreshes += 1;
            Ok(2)
        }).await.unwrap();
        assert_eq!(previous, valid);

        // The real startup path uses the initial successful observation as
        // its baseline without a gratuitous refresh.
        let mut initially_known=valid.clone();
        refresh_network_fingerprint(&mut initially_known, valid.clone(), async {
            panic!("unchanged initial valid baseline must not refresh")
        }).await.unwrap();

        refresh_network_fingerprint(&mut previous, failure(), async {
            panic!("transient enumeration failure must not refresh")
        }).await.unwrap();
        assert_eq!(previous, valid);
        refresh_network_fingerprint(&mut previous, valid.clone(), async {
            panic!("same network after transient failure must not refresh")
        }).await.unwrap();

        refresh_network_fingerprint(&mut previous, empty.clone(), async {
            refreshes += 1;
            Err(HyperDhtError::HandshakeFailed("synthetic transient refresh".into()))
        }).await.unwrap_err();
        assert_eq!(previous, valid);
        refresh_network_fingerprint(&mut previous, failure(), async {
            panic!("failed enumeration must not retry a disappeared network without evidence")
        }).await.unwrap();
        refresh_network_fingerprint(&mut previous, empty.clone(), async {
            refreshes += 1;
            Ok(2)
        }).await.unwrap();
        assert_eq!(previous, empty);
        refresh_network_fingerprint(&mut previous, empty, async {
            panic!("unchanged actual empty network must not refresh")
        }).await.unwrap();
        refresh_network_fingerprint(&mut previous, valid.clone(), async {
            refreshes += 1;
            Ok(3)
        }).await.unwrap();
        assert_eq!(previous, valid);
        assert_eq!(refreshes, 5); // two initial recovery attempts, two real loss attempts, real return
    }

    #[tokio::test]
    async fn stale_epoch_cannot_reuse_cached_affirmative_sample() {
        let cache = Mutex::new(LocalAddressValidationCache::default());
        let network = AtomicU64::new(2);
        let runtime = UdxRuntime::new().expect("owned runtime");
        cache.lock().unwrap().record("127.0.0.1", 1, Instant::now(), true);
        assert!(!validate_current_local_host(&runtime, &cache, &network, 1, "127.0.0.1").await);
        // Actual current self-echo revalidates, not the old affirmative cache.
        assert!(validate_current_local_host(&runtime, &cache, &network, 2, "127.0.0.1").await);
        assert_eq!(cache.lock().unwrap().get("127.0.0.1", 2, Instant::now()), Some(true));
    }
}

async fn validate_local_host(runtime: &UdxRuntime, host: &str) -> bool {
    let Ok(ip) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    let Ok(socket) = runtime.create_socket().await else {
        return false;
    };
    let accepted = tokio::time::timeout(Duration::from_millis(500), async {
        if socket.bind(std::net::SocketAddr::new(ip, 0)).await.is_err() {
            return false;
        }
        let Ok(local) = socket.local_addr().await else {
            return false;
        };
        let target = std::net::SocketAddr::new(ip, local.port());
        let Ok(mut incoming) = socket.recv_start_bounded() else {
            return false;
        };
        if socket.send_to(&[0], target).is_err() {
            return false;
        }
        matches!(incoming.recv().await, Some(packet) if packet.data == [0] && packet.addr == target)
    })
    .await
    .unwrap_or(false);
    // Closing this UDX socket releases only this probe. Runtime coverage also
    // retains worker-held UDP references until their actual physical drop.
    let closed = socket.close().await.is_ok();
    accepted && closed
}

#[expect(
    clippy::too_many_arguments,
    reason = "long-lived request loop receives independent shared subsystems once at startup"
)]
async fn run_request_handler(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<crate::rpc::UserRequest>,
    config: PersistentConfig,
    dht: DhtHandle,
    router: Arc<Mutex<Router>>,
    server_tx: mpsc::UnboundedSender<ServerEvent>,
    server_routes: ServerEventRoutes,
    server_reply_sockets: ServerReplySockets,
    pending_server_handshakes: PendingServerHandshakes,
    server_holepunch_slots: Arc<Semaphore>,
    mut admin_rx: mpsc::UnboundedReceiver<AdminRequest>,
) {
    let mut storage = Persistent::new(config);
    let mut plugins: std::collections::HashMap<String, PluginRegistration> =
        std::collections::HashMap::new();

    loop {
        let mut req = tokio::select! {
            biased;
            Some(admin_req) = admin_rx.recv() => {
                match admin_req {
                    AdminRequest::PersistentStats { reply } => {
                        let _ = reply.send(storage.stats());
                    }
                    AdminRequest::RegisterPlugin { name, version, tx, reply } => {
                        plugins.insert(
                            name,
                            PluginRegistration {
                                version,
                                tx,
                                admission: Arc::new(Semaphore::new(MAX_INFLIGHT_PLUGIN_REQUESTS)),
                            },
                        );
                        let _ = reply.send(());
                    }
                    AdminRequest::UnregisterPlugin { name, reply } => {
                        plugins.remove(&name);
                        let _ = reply.send(());
                    }
                }
                continue;
            }
            req = rx.recv() => match req {
                Some(r) => r,
                None => break,
            },
        };
        match req.command {
            PEER_HANDSHAKE => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: PEER_HANDSHAKE");
                handle_peer_handshake(
                    req,
                    &dht,
                    &router,
                    &server_tx,
                    &server_routes,
                    &server_reply_sockets,
                    &pending_server_handshakes,
                );
                continue;
            }
            PEER_HOLEPUNCH => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: PEER_HOLEPUNCH");
                handle_peer_holepunch(
                    req,
                    &dht,
                    &router,
                    &server_tx,
                    &server_routes,
                    &server_reply_sockets,
                    &server_holepunch_slots,
                );
                continue;
            }
            PLUGIN => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: PLUGIN");
                let Some(value) = req.value.as_deref() else {
                    req.release();
                    continue;
                };
                let Ok(plugin_request) = decode_plugin_request_from_bytes(value) else {
                    req.release();
                    continue;
                };
                let Some(registration) = plugins.get(&plugin_request.plugin) else {
                    req.release();
                    continue;
                };
                if registration.version != plugin_request.version {
                    req.release();
                    continue;
                }

                let plugin_name = plugin_request.plugin.clone();
                let tx = registration.tx.clone();
                let Ok(admission) = Arc::clone(&registration.admission).try_acquire_owned() else {
                    req.release();
                    continue;
                };
                let event = PluginRequestEvent {
                    request: plugin_request,
                    outer: req,
                    _admission: Some(admission),
                };
                if let Err(err) = tx.send(event) {
                    let mut event = err.0;
                    event.outer.release();
                    plugins.remove(&plugin_name);
                }
                continue;
            }
            _ => {}
        }

        let node_id = req.id;

        let incoming = IncomingHyperRequest {
            command: req.command,
            target: req.target,
            token: req.token,
            value: req.value.clone(),
            from: req.from.clone(),
            id: node_id,
        };

        let reply = match req.command {
            FIND_PEER => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: FIND_PEER");
                storage.on_find_peer(&incoming)
            }
            LOOKUP => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: LOOKUP");
                storage.on_lookup(&incoming)
            }
            ANNOUNCE => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: ANNOUNCE");
                let own_id = dht.table_id().await.ok().flatten();
                if let Some(nid) = own_id {
                    let result = storage.on_announce(&incoming, &nid);
                    if !matches!(result, HandlerReply::Silent)
                        && let Some(target) = incoming.target
                        && storage.has_router_entry(&target)
                        && let Ok(mut r) = router.lock()
                    {
                        let already_server = r.get(&target).is_some_and(|e| e.has_server);
                        if !already_server {
                            r.set(
                                &target,
                                ForwardEntry {
                                    relay: Some(incoming.from.clone()),
                                    has_server: false,
                                    inserted: std::time::Instant::now(),
                                },
                            );
                        }
                    }
                    result
                } else {
                    HandlerReply::Silent
                }
            }
            UNANNOUNCE => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: UNANNOUNCE");
                let own_id = dht.table_id().await.ok().flatten();
                if let Some(nid) = own_id {
                    let result = storage.on_unannounce(&incoming, &nid);
                    if !matches!(result, HandlerReply::Silent)
                        && let Some(target) = incoming.target
                        && !storage.has_router_entry(&target)
                        && let Ok(mut r) = router.lock()
                        && !r.get(&target).is_some_and(|entry| entry.has_server)
                    {
                        r.delete(&target);
                    }
                    result
                } else {
                    HandlerReply::Silent
                }
            }
            MUTABLE_PUT => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: MUTABLE_PUT");
                storage.on_mutable_put(&incoming)
            }
            MUTABLE_GET => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: MUTABLE_GET");
                storage.on_mutable_get(&incoming)
            }
            IMMUTABLE_PUT => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: IMMUTABLE_PUT");
                storage.on_immutable_put(&incoming)
            }
            IMMUTABLE_GET => {
                tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "request: IMMUTABLE_GET");
                storage.on_immutable_get(&incoming)
            }
            _ => {
                tracing::debug!(cmd = req.command, from = %format!("{}:{}", req.from.host, req.from.port), "request: unknown command");
                // HyperDHT returns `false` from onrequest for unknown commands;
                // this RPC layer mirrors that by letting the request drop and
                // emit ERR_UNKNOWN_COMMAND. Known-but-invalid commands use
                // `release()` instead.
                drop(req);
                continue;
            }
        };

        match reply {
            HandlerReply::Value(v) => {
                req.reply(v);
            }
            HandlerReply::ValueNoToken(v) => {
                req.reply_without_metadata(v);
            }
            HandlerReply::Error(code) => {
                req.error(code);
            }
            HandlerReply::Silent => {
                req.release();
            }
        }
    }
}

fn handle_peer_handshake(
    mut req: crate::rpc::UserRequest,
    dht: &DhtHandle,
    router: &Arc<Mutex<Router>>,
    server_tx: &mpsc::UnboundedSender<ServerEvent>,
    server_routes: &ServerEventRoutes,
    server_reply_sockets: &ServerReplySockets,
    pending_server_handshakes: &PendingServerHandshakes,
) {
    let Some(value) = &req.value else {
        req.release();
        return;
    };

    let action = {
        let mut router = match router.lock() {
            Ok(r) => r,
            Err(_) => {
                req.release();
                return;
            }
        };
        router.gc();
        match router.route_handshake(req.target.as_ref(), &req.from, value) {
            Ok(a) => a,
            Err(_) => {
                req.release();
                return;
            }
        }
    };

    match action {
        HandshakeAction::Reply(value) => {
            tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "handshake REPLY");
            req.reply_without_metadata(Some(value));
        }
        HandshakeAction::ForwardRequest { value, to } => {
            // FE-holder relay: forward the inbound REQUEST as a new REQUEST
            // to `to`, preserving the original requester's tid end-to-end.
            // Fire-and-forget — the eventual REPLY will reach the original
            // client directly via the tid-preserved chain (server replies
            // with `dht.relay_with_tid` back to this FE-holder, which then
            // dispatches HandshakeAction::ReplyTo to send the REPLY packet
            // straight to the client at peer_address). Mirrors Node
            // `dht-rpc::Request.relay(value, to)`.
            tracing::debug!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                to = %format!("{}:{}", to.host, to.port),
                "handshake FORWARD_REQUEST — tid-preserved relay"
            );
            let result = match req.inbound_socket.as_ref() {
                Some(socket) => dht.relay_with_tid_on_socket(
                    PEER_HANDSHAKE,
                    req.target,
                    Some(value),
                    &to,
                    req.tid,
                    socket,
                ),
                None => dht.relay_with_tid(PEER_HANDSHAKE, req.target, Some(value), &to, req.tid),
            };
            if let Err(e) = result {
                tracing::debug!(err = %e, "ForwardRequest: relay_with_tid send failed");
            }
            // No reply to the inbound REQUEST — the original client awaits
            // its REPLY via the preserved-tid chain, not via this hop.
            req.release();
        }
        HandshakeAction::ReplyTo { value, to } => {
            // FE-holder finalises the relay chain: send a REPLY packet
            // (Response, not Request) with the inbound tid (= original
            // client's tid) directly to the client at `to`. The REPLY
            // matches the client's outstanding inflight entry. Mirrors
            // Node `dht-rpc::Request.reply(value, { to })` as invoked from
            // `lib/server.js _addHandshake case FROM_SERVER`.
            tracing::debug!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                to = %format!("{}:{}", to.host, to.port),
                "handshake REPLY_TO — finalise tid-preserved chain"
            );
            let result = match req.inbound_socket.as_ref() {
                Some(socket) => dht.send_reply_to_without_metadata_on_socket(
                    req.tid,
                    req.target,
                    &to,
                    Some(value),
                    socket,
                ),
                None => dht.send_reply_to_without_metadata(req.tid, req.target, &to, Some(value)),
            };
            if let Err(e) = result {
                tracing::debug!(err = %e, "ReplyTo: send_reply_to failed");
            }
            // The inbound REQUEST came from the server via its relay_with_tid;
            // the server is not awaiting a reply, so we do not call
            // req.reply / req.error here.
            req.release();
        }
        HandshakeAction::Relay { value, to } => {
            // Legacy variant — the router no longer emits this for handshakes.
            // Retained for forward-compatibility (non_exhaustive enum) so any
            // external producer continues to function. Treat as fire-and-forget
            // tid-preserved relay (equivalent to ForwardRequest).
            tracing::warn!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                to = %format!("{}:{}", to.host, to.port),
                "handshake legacy Relay action — treating as ForwardRequest"
            );
            let result = match req.inbound_socket.as_ref() {
                Some(socket) => dht.relay_with_tid_on_socket(
                    PEER_HANDSHAKE,
                    req.target,
                    Some(value),
                    &to,
                    req.tid,
                    socket,
                ),
                None => dht.relay_with_tid(PEER_HANDSHAKE, req.target, Some(value), &to, req.tid),
            };
            if let Err(e) = result {
                tracing::debug!(err = %e, "legacy Relay: relay_with_tid send failed");
            }
            req.release();
        }
        HandshakeAction::HandleLocally(msg) => {
            tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), inbound_mode = msg.mode, "handshake HANDLE_LOCALLY");
            let noise_key = msg.noise.clone();
            let from = req.from.clone();
            let target = req.target;
            let peer_address = msg.peer_address.clone();
            // FROM_CLIENT direct handshakes are answered via the inbound
            // request's REPLY channel (`req.reply`). FROM_RELAY /
            // FROM_SECOND_RELAY handshakes arrive as REQUESTs whose tid was
            // preserved by the FE-holder via `req.relay`-style forwarding;
            // we mirror Node `lib/server.js _addHandshake case FROM_RELAY`
            // by calling `dht.relay_with_tid(...)` to push a tid-preserved
            // FROM_SERVER REQUEST back to the FE-holder. The FE-holder then
            // finalises the chain by emitting the REPLY directly to the
            // original client (see HandshakeAction::ReplyTo above).
            let inbound_mode = msg.mode;
            let inbound_relay_address = msg.relay_address.clone();
            let inbound_tid = req.tid;
            let inbound_socket = req.inbound_socket.clone();
            let pending = PendingServerHandshake {
                req,
                inbound_mode,
                inbound_relay_address,
                inbound_tid,
                target,
            };

            let is_first = {
                let mut inflight = match pending_server_handshakes.lock() {
                    Ok(inflight) => inflight,
                    Err(_) => {
                        let mut pending = pending;
                        pending.req.release();
                        return;
                    }
                };

                if let Some(waiters) = inflight.get_mut(&noise_key) {
                    if waiters.len() >= MAX_DUPLICATE_HANDSHAKES_PER_NOISE {
                        let mut pending = pending;
                        pending.req.release();
                        return;
                    }
                    waiters.push(pending);
                    false
                } else {
                    if inflight.len() >= MAX_INFLIGHT_SERVER_HANDSHAKES {
                        let mut pending = pending;
                        pending.req.release();
                        return;
                    }
                    inflight.insert(noise_key.clone(), vec![pending]);
                    true
                }
            };

            // Matching Noise handshakes share the same server-side operation,
            // just like HyperDHT's `_connects` map. Every inbound RPC request
            // is still replied to independently after the shared operation
            // resolves, preserving its own tid and relay route.
            if !is_first {
                return;
            }

            let (reply_tx, reply_rx) = oneshot::channel();

            let event = match inbound_socket {
                Some(socket) => ServerEvent::PeerHandshakeOnSocket {
                    msg,
                    from,
                    peer_address,
                    target,
                    socket,
                    reply_tx,
                },
                None => ServerEvent::PeerHandshake {
                    msg,
                    from,
                    peer_address,
                    target,
                    reply_tx,
                },
            };
            let tx = server_event_sender(server_tx, server_routes, target.as_ref());
            let sent = tx.send(event).is_ok();

            if sent {
                let dht = dht.clone();
                let pending_server_handshakes = Arc::clone(pending_server_handshakes);
                let server_reply_sockets = Arc::clone(server_reply_sockets);
                tokio::spawn(async move {
                    let reply = tokio::time::timeout(SERVER_REQUEST_REPLY_TIMEOUT, reply_rx)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten();

                    let mut waiters = pending_server_handshakes
                        .lock()
                        .ok()
                        .and_then(|mut inflight| inflight.remove(&noise_key))
                        .unwrap_or_default();

                    let reply_socket = reply
                        .as_ref()
                        .and_then(|value| take_server_reply_socket(&server_reply_sockets, value));

                    for mut pending in waiters.drain(..) {
                        let Some(value) = reply.clone() else {
                            pending.req.release();
                            continue;
                        };

                        match server_handshake_reply_route(
                            pending.inbound_mode,
                            &pending.req.from,
                            pending.inbound_relay_address.as_ref(),
                        ) {
                            ServerHandshakeReplyRoute::Reply => {
                                pending.req.reply_with_options(
                                    Some(value),
                                    ReplyOptions {
                                        socket: reply_socket.clone(),
                                        token: Some(false),
                                        closer_nodes: Some(false),
                                        ..ReplyOptions::default()
                                    },
                                );
                            }
                            ServerHandshakeReplyRoute::Relay(to) => {
                                let relay_result = match reply_socket.as_ref() {
                                    Some(socket) => dht.relay_with_tid_on_socket(
                                        PEER_HANDSHAKE,
                                        pending.target,
                                        Some(value),
                                        &to,
                                        pending.inbound_tid,
                                        socket,
                                    ),
                                    None => dht.relay_with_tid(
                                        PEER_HANDSHAKE,
                                        pending.target,
                                        Some(value),
                                        &to,
                                        pending.inbound_tid,
                                    ),
                                };
                                if let Err(e) = relay_result {
                                    tracing::debug!(err = %e, "server handshake relay_with_tid send failed");
                                }
                                pending.req.release();
                            }
                            ServerHandshakeReplyRoute::Silent => pending.req.release(),
                        }
                    }
                });
            } else {
                let mut waiters = pending_server_handshakes
                    .lock()
                    .ok()
                    .and_then(|mut inflight| inflight.remove(&noise_key))
                    .unwrap_or_default();
                for mut pending in waiters.drain(..) {
                    pending.req.release();
                }
            }
        }
        HandshakeAction::CloserNodes => {
            tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "handshake CLOSER_NODES");
            req.reply_with_closer_nodes_only(None);
        }
        HandshakeAction::Drop => {
            tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "handshake DROP");
            req.release();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerHandshakeReplyRoute {
    Reply,
    Relay(Ipv4Peer),
    Silent,
}

fn server_handshake_reply_route(
    mode: u64,
    from: &Ipv4Peer,
    relay_address: Option<&Ipv4Peer>,
) -> ServerHandshakeReplyRoute {
    match mode {
        crate::hyperdht_messages::MODE_FROM_CLIENT => ServerHandshakeReplyRoute::Reply,
        crate::hyperdht_messages::MODE_FROM_RELAY => ServerHandshakeReplyRoute::Relay(from.clone()),
        crate::hyperdht_messages::MODE_FROM_SECOND_RELAY => relay_address
            .cloned()
            .map(ServerHandshakeReplyRoute::Relay)
            .unwrap_or(ServerHandshakeReplyRoute::Silent),
        _ => ServerHandshakeReplyRoute::Silent,
    }
}

fn handle_peer_holepunch(
    mut req: crate::rpc::UserRequest,
    dht: &DhtHandle,
    router: &Arc<Mutex<Router>>,
    server_tx: &mpsc::UnboundedSender<ServerEvent>,
    server_routes: &ServerEventRoutes,
    server_reply_sockets: &ServerReplySockets,
    server_holepunch_slots: &Arc<Semaphore>,
) {
    let Some(value) = &req.value else {
        req.release();
        return;
    };

    let action = {
        let mut router = match router.lock() {
            Ok(r) => r,
            Err(_) => {
                req.release();
                return;
            }
        };
        router.gc();
        match router.route_holepunch(req.target.as_ref(), &req.from, value) {
            Ok(a) => a,
            Err(_) => {
                req.release();
                return;
            }
        }
    };

    match action {
        HolepunchAction::ForwardRequest { value, to } => {
            // FE-holder relay: forward the inbound REQUEST as a new REQUEST
            // to `to`, preserving the original requester's tid end-to-end.
            // Fire-and-forget — the eventual REPLY reaches the original
            // client directly via the tid-preserved chain (server replies
            // with `dht.relay_with_tid` back to this FE-holder, which then
            // dispatches HolepunchAction::ReplyTo to send the REPLY packet
            // straight to the client at peer_address). Mirrors Node
            // `dht-rpc::Request.relay(value, to)` and item-8 for handshake.
            tracing::debug!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                to = %format!("{}:{}", to.host, to.port),
                "holepunch FORWARD_REQUEST — tid-preserved relay"
            );
            let result = match req.inbound_socket.as_ref() {
                Some(socket) => dht.relay_with_tid_on_socket(
                    PEER_HOLEPUNCH,
                    req.target,
                    Some(value),
                    &to,
                    req.tid,
                    socket,
                ),
                None => dht.relay_with_tid(PEER_HOLEPUNCH, req.target, Some(value), &to, req.tid),
            };
            if let Err(e) = result {
                tracing::debug!(err = %e, "ForwardRequest: relay_with_tid send failed");
            }
            // No reply to the inbound REQUEST — the original client awaits
            // its REPLY via the preserved-tid chain, not via this hop.
            req.release();
        }
        HolepunchAction::ReplyTo { value, to } => {
            // FE-holder finalises the relay chain: send a REPLY packet
            // (Response, not Request) with the inbound tid (= original
            // client's tid) directly to the client at `to`. The REPLY
            // matches the client's outstanding inflight entry. Mirrors
            // Node `dht-rpc::Request.reply(value, { to })` as invoked from
            // `lib/server.js _addHolepunch case FROM_SERVER`.
            tracing::debug!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                to = %format!("{}:{}", to.host, to.port),
                "holepunch REPLY_TO — finalise tid-preserved chain"
            );
            let result = match req.inbound_socket.as_ref() {
                Some(socket) => dht.send_reply_to_without_metadata_on_socket(
                    req.tid,
                    req.target,
                    &to,
                    Some(value),
                    socket,
                ),
                None => dht.send_reply_to_without_metadata(req.tid, req.target, &to, Some(value)),
            };
            if let Err(e) = result {
                tracing::debug!(err = %e, "ReplyTo: send_reply_to failed");
            }
            // The inbound REQUEST came from the server via its relay_with_tid;
            // the server is not awaiting a reply, so we do not call
            // req.reply / req.error here.
            req.release();
        }
        HolepunchAction::Relay { value, to } => {
            // Legacy variant — the router no longer emits this for holepunch.
            // Retained for forward-compatibility (non_exhaustive enum) so any
            // external producer continues to function. Treat as fire-and-forget
            // tid-preserved relay (equivalent to ForwardRequest).
            tracing::warn!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                to = %format!("{}:{}", to.host, to.port),
                "holepunch legacy Relay action — treating as ForwardRequest"
            );
            let result = match req.inbound_socket.as_ref() {
                Some(socket) => dht.relay_with_tid_on_socket(
                    PEER_HOLEPUNCH,
                    req.target,
                    Some(value),
                    &to,
                    req.tid,
                    socket,
                ),
                None => dht.relay_with_tid(PEER_HOLEPUNCH, req.target, Some(value), &to, req.tid),
            };
            if let Err(e) = result {
                tracing::debug!(err = %e, "legacy Relay: relay_with_tid send failed");
            }
            req.release();
        }
        HolepunchAction::Reply { value, to } => {
            // Legacy variant — the router no longer emits this for holepunch.
            // Retained for forward-compatibility (non_exhaustive enum). Treat
            // as REPLY-to-arbitrary-address (equivalent to ReplyTo).
            tracing::warn!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                to = %format!("{}:{}", to.host, to.port),
                "holepunch legacy Reply action — treating as ReplyTo"
            );
            let result = match req.inbound_socket.as_ref() {
                Some(socket) => dht.send_reply_to_without_metadata_on_socket(
                    req.tid,
                    req.target,
                    &to,
                    Some(value),
                    socket,
                ),
                None => dht.send_reply_to_without_metadata(req.tid, req.target, &to, Some(value)),
            };
            if let Err(e) = result {
                tracing::debug!(err = %e, "legacy Reply: send_reply_to failed");
            }
            req.release();
        }
        HolepunchAction::HandleLocally { msg, peer_address } => {
            tracing::debug!(
                from = %format!("{}:{}", req.from.host, req.from.port),
                peer = %format!("{:?}", peer_address),
                inbound_mode = msg.mode,
                "holepunch HANDLE_LOCALLY"
            );
            let (reply_tx, reply_rx) = oneshot::channel();
            let from = req.from.clone();
            let target = req.target;
            // FROM_CLIENT direct holepunch (if ever wired) is answered via
            // the inbound request's REPLY channel (`req.reply`). FROM_RELAY /
            // FROM_SECOND_RELAY holepunches arrive as REQUESTs whose tid was
            // preserved by the FE-holder via `req.relay`-style forwarding;
            // we mirror Node `lib/server.js _addHolepunch case FROM_RELAY`
            // by calling `dht.relay_with_tid(...)` to push a tid-preserved
            // FROM_SERVER REQUEST back to the FE-holder. The FE-holder then
            // finalises the chain by emitting the REPLY directly to the
            // original client (see HolepunchAction::ReplyTo above).
            let inbound_mode = msg.mode;
            let inbound_tid = req.tid;
            let inbound_socket = req.inbound_socket.clone();
            let server_reply_sockets = Arc::clone(server_reply_sockets);
            let permit = match Arc::clone(server_holepunch_slots).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    req.release();
                    return;
                }
            };

            let event = match inbound_socket {
                Some(socket) => ServerEvent::PeerHolepunchOnSocket {
                    msg,
                    from,
                    peer_address,
                    target,
                    socket,
                    reply_tx,
                },
                None => ServerEvent::PeerHolepunch {
                    msg,
                    from,
                    peer_address,
                    target,
                    reply_tx,
                },
            };
            let tx = server_event_sender(server_tx, server_routes, target.as_ref());
            let sent = tx.send(event).is_ok();

            if sent {
                let dht = dht.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    match tokio::time::timeout(SERVER_REQUEST_REPLY_TIMEOUT, reply_rx).await {
                        Ok(Ok(Some(value))) => {
                            let reply_socket =
                                take_server_reply_socket(&server_reply_sockets, &value);
                            match inbound_mode {
                                crate::hyperdht_messages::MODE_FROM_CLIENT => {
                                    req.reply_with_options(
                                        Some(value),
                                        ReplyOptions {
                                            socket: reply_socket,
                                            token: Some(false),
                                            closer_nodes: Some(false),
                                            ..ReplyOptions::default()
                                        },
                                    );
                                }
                                crate::hyperdht_messages::MODE_FROM_RELAY
                                | crate::hyperdht_messages::MODE_FROM_SECOND_RELAY => {
                                    let relay_result = match reply_socket.as_ref() {
                                        Some(socket) => dht.relay_with_tid_on_socket(
                                            PEER_HOLEPUNCH,
                                            target,
                                            Some(value),
                                            &req.from,
                                            inbound_tid,
                                            socket,
                                        ),
                                        None => dht.relay_with_tid(
                                            PEER_HOLEPUNCH,
                                            target,
                                            Some(value),
                                            &req.from,
                                            inbound_tid,
                                        ),
                                    };
                                    if let Err(e) = relay_result {
                                        tracing::debug!(err = %e, "relay_with_tid send failed");
                                    }
                                    // The FE-holder used `req.relay`-style
                                    // forwarding to reach us; it is not awaiting
                                    // a REPLY for this REQUEST. Release the
                                    // inbound req so the deferred-reply pipeline
                                    // does not emit an auto-error REPLY racing
                                    // against the genuine REPLY arriving via the
                                    // chain's tail.
                                    req.release();
                                }
                                _ => req.release(),
                            }
                        }
                        Ok(Ok(None)) | Ok(Err(_)) | Err(_) => req.release(),
                    }
                });
            } else {
                drop(permit);
                req.release();
            }
        }
        HolepunchAction::Drop => {
            tracing::debug!(from = %format!("{}:{}", req.from.host, req.from.port), "holepunch DROP");
            req.release();
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn encode_compact_uint(v: u64) -> Vec<u8> {
    let mut state = crate::compact_encoding::State::new();
    crate::compact_encoding::preencode_uint(&mut state, v);
    state.alloc();
    crate::compact_encoding::encode_uint(&mut state, v);
    state.buffer
}

fn to_hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            use std::fmt::Write;
            write!(s, "{b:02x}").ok();
            s
        })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "owned_default_recovery_tests.rs"]
mod owned_default_recovery_tests;

#[cfg(test)]
#[path = "route_interruption_tests.rs"]
mod route_interruption_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyperdht_messages::{FIREWALL_CONSISTENT, FIREWALL_RANDOM};

    #[test]
    fn dht_value_size_budget_accepts_boundary_and_rejects_oversize() {
        assert!(ensure_dht_value_size(&vec![0u8; MAX_DHT_VALUE_SIZE]).is_ok());
        let err = ensure_dht_value_size(&vec![0u8; MAX_DHT_VALUE_SIZE + 1]).unwrap_err();
        assert!(matches!(
            err,
            HyperDhtError::ValueTooLarge { actual, max }
                if actual == MAX_DHT_VALUE_SIZE + 1 && max == MAX_DHT_VALUE_SIZE
        ));
        assert_eq!(err.code(), "VALUE_TOO_LARGE");
    }

    async fn connected_test_peer(
        runtime: &UdxRuntime,
        remote_public_key: [u8; 32],
        is_initiator: bool,
    ) -> (PeerConnection, SecretStream<UdxAsyncStream>) {
        let a_socket = runtime.create_socket().await.expect("a socket");
        let b_socket = runtime.create_socket().await.expect("b socket");
        a_socket
            .bind("127.0.0.1:0".parse().expect("a bind addr"))
            .await
            .expect("bind a");
        b_socket
            .bind("127.0.0.1:0".parse().expect("b bind addr"))
            .await
            .expect("bind b");
        let a_addr = a_socket.local_addr().await.expect("a addr");
        let b_addr = b_socket.local_addr().await.expect("b addr");

        let a_stream = runtime
            .create_stream(next_stream_id().expect("stream id"))
            .await
            .expect("a stream");
        let b_stream = runtime
            .create_stream(next_stream_id().expect("stream id"))
            .await
            .expect("b stream");
        let a_id = a_stream.id();
        let b_id = b_stream.id();
        a_stream
            .connect(&a_socket, b_id, b_addr)
            .await
            .expect("connect a");
        b_stream
            .connect(&b_socket, a_id, a_addr)
            .await
            .expect("connect b");

        let a_ss = SecretStream::from_session(
            is_initiator,
            a_stream.into_async_stream(),
            [0x11; 32],
            [0x22; 32],
            [0x33; 64],
            remote_public_key,
        );
        let b_ss = SecretStream::from_session(
            !is_initiator,
            b_stream.into_async_stream(),
            [0x22; 32],
            [0x11; 32],
            [0x33; 64],
            [0x44; 32],
        );
        let (ss, remote_ss) = tokio::join!(a_ss, b_ss);
        let ss = ss.expect("secret stream");
        let remote_ss = remote_ss.expect("remote secret stream");
        (
            PeerConnection::with_remote_addr(ss, remote_public_key, b_addr, a_socket, None),
            remote_ss,
        )
    }

    #[tokio::test]
    async fn reusable_route_cache_is_capacity_bounded_and_prefers_lingering_routes() {
        let runtime = UdxRuntime::new().expect("runtime");
        let socket = runtime.create_socket().await.expect("socket");
        socket
            .bind("127.0.0.1:0".parse().expect("bind addr"))
            .await
            .expect("bind");
        let routes: ReusableRoutes = Arc::new(Mutex::new(HashMap::new()));
        let address = Ipv4Peer {
            host: "127.0.0.1".to_string(),
            port: 49737,
        };

        for i in 0..MAX_REUSABLE_ROUTES {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            RouteReservation {
                public_key: key,
                generation: i as u64,
                routes: Arc::clone(&routes),
                active: Arc::new(AtomicBool::new(true)),
            }
            .commit(socket.clone(), address.clone());
        }

        let lingering_key = [0u8; 32];
        routes
            .lock()
            .expect("routes")
            .get_mut(&lingering_key)
            .expect("oldest route")
            .expires_at = Some(tokio::time::Instant::now() + Duration::from_secs(3));

        let replacement_key = [0xff; 32];
        RouteReservation {
            public_key: replacement_key,
            generation: MAX_REUSABLE_ROUTES as u64,
            routes: Arc::clone(&routes),
            active: Arc::new(AtomicBool::new(true)),
        }
        .commit(socket, address);

        let routes = routes.lock().expect("routes");
        assert_eq!(routes.len(), MAX_REUSABLE_ROUTES);
        assert!(!routes.contains_key(&lingering_key));
        assert!(routes.contains_key(&replacement_key));
    }

    #[tokio::test]
    async fn connection_pool_reuses_identity_and_arbitrates_duplicates_like_node() {
        let runtime = UdxRuntime::new().expect("runtime");
        let pool = HyperDhtConnectionPool::new();
        let local = [0x80; 32];
        let remote = [0x40; 32];

        let (first, _first_remote) = connected_test_peer(&runtime, remote, true).await;
        let first = pool.attach_connection(local, first);
        assert!(pool.has(&remote));
        assert_eq!(pool.connections().len(), 1);
        assert!(first.same_connection(&pool.get(&remote).expect("pooled first")));

        // Same initiator role always keeps the newer connection in Node's
        // `_attachStream` duplicate arbitration.
        let (second, _second_remote) = connected_test_peer(&runtime, remote, true).await;
        let second = pool.attach_connection(local, second);
        assert!(!first.is_connected());
        assert!(second.same_connection(&pool.get(&remote).expect("pooled second")));

        // Opposite roles use the local-vs-remote key tiebreak. local > remote
        // here, so the new responder-side candidate wins.
        let (third, _third_remote) = connected_test_peer(&runtime, remote, false).await;
        let third = pool.attach_connection(local, third);
        assert!(!second.is_connected());
        assert!(third.same_connection(&pool.get(&remote).expect("pooled third")));

        third.release();
        assert!(pool.get(&remote).is_none());
    }

    #[test]
    fn connection_pool_compacts_stale_metadata_indexes() {
        let pool = HyperDhtConnectionPool::new();
        {
            let mut entries = pool.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            for i in 0..CONNECTION_POOL_STALE_SWEEP_THRESHOLD {
                let mut key = [0u8; 32];
                key[..8].copy_from_slice(&(i as u64).to_le_bytes());
                entries.insert(key, Weak::new());
            }
        }
        {
            let mut locks = pool
                .inner
                .key_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for i in 0..CONNECTION_POOL_STALE_SWEEP_THRESHOLD {
                let mut key = [0u8; 32];
                key[..8].copy_from_slice(&(i as u64).to_le_bytes());
                locks.insert(key, Weak::new());
            }
        }

        let live_lock = pool.key_lock([0xff; 32]);
        assert_eq!(
            pool.inner
                .key_locks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        drop(live_lock);

        let entries = pool.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(entries.len(), CONNECTION_POOL_STALE_SWEEP_THRESHOLD);
        drop(entries);
    }

    #[tokio::test]
    async fn connection_pool_insert_compacts_dead_connection_entries() {
        let runtime = UdxRuntime::new().expect("runtime");
        let pool = HyperDhtConnectionPool::new();
        {
            let mut entries = pool.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            for i in 0..CONNECTION_POOL_STALE_SWEEP_THRESHOLD {
                let mut key = [0u8; 32];
                key[..8].copy_from_slice(&(i as u64).to_le_bytes());
                entries.insert(key, Weak::new());
            }
        }

        let remote = [0xfe; 32];
        let (connection, _remote_stream) = connected_test_peer(&runtime, remote, true).await;
        let pooled = pool.attach_connection([0x80; 32], connection);
        assert_eq!(
            pool.inner
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1
        );
        pooled.release();
    }

    #[tokio::test]
    async fn high_level_server_connection_queue_rejects_overflow() {
        let runtime = UdxRuntime::new().expect("runtime");
        let options = HyperDhtServerOptions::default();
        let (connections_tx, mut connections_rx) = mpsc::channel(1);
        let (pooled_tx, _pooled_rx) = mpsc::channel(1);

        let (first, _first_remote) = connected_test_peer(&runtime, [0x31; 32], true).await;
        deliver_high_level_server_connection(
            &options,
            [0x21; 32],
            first,
            &connections_tx,
            &pooled_tx,
        );
        assert_eq!(connections_rx.len(), 1);

        let (second, _second_remote) = connected_test_peer(&runtime, [0x32; 32], true).await;
        let second_control = second.transport_control();
        deliver_high_level_server_connection(
            &options,
            [0x21; 32],
            second,
            &connections_tx,
            &pooled_tx,
        );

        assert_eq!(connections_rx.len(), 1);
        tokio::time::timeout(Duration::from_secs(1), async {
            while second_control.is_connected() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("overflow transport destroyed");
        let accepted = connections_rx.recv().await.expect("queued connection");
        assert_eq!(accepted.remote_public_key, [0x31; 32]);
    }

    #[tokio::test]
    async fn server_reply_socket_registry_is_one_shot() {
        let registry: ServerReplySockets = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let runtime = UdxRuntime::new().expect("runtime");
        let socket = runtime.create_socket().await.expect("socket");
        let expected = socket.clone();
        let reply_value = [0x5au8; 32];

        set_server_reply_socket_inner(&registry, &reply_value, socket);
        let taken = take_server_reply_socket(&registry, &reply_value).expect("registered socket");
        assert!(taken.is_same_socket(&expected));
        assert!(take_server_reply_socket(&registry, &reply_value).is_none());
    }

    #[tokio::test]
    async fn validate_local_host_matches_hyperdht_self_echo_heuristic() {
        let runtime = UdxRuntime::new().expect("runtime");
        assert!(validate_local_host(&runtime, "127.0.0.1").await);
        assert!(!validate_local_host(&runtime, "not-an-ip").await);
        let traffic = runtime.stats();
        assert_eq!(traffic.packets_transmitted, 1);
        assert_eq!(traffic.packets_received, 1);
    }

    #[test]
    fn hyperdht_config_defaults() {
        let cfg = HyperDhtConfig::default();
        assert_eq!(cfg.dht.port, 49_737);
        assert_eq!(cfg.dht.host, "0.0.0.0");
        assert_eq!(cfg.dht.concurrency, 10);
        assert_eq!(
            cfg.dht.bootstrap,
            DEFAULT_BOOTSTRAP
                .iter()
                .map(|entry| (*entry).to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            cfg.persistent.max_records,
            PersistentConfig::default().max_records
        );
        assert_eq!(
            cfg.persistent.max_per_key,
            PersistentConfig::default().max_per_key
        );
        let filter = cfg.dht.filter_node.expect("HyperDHT filterNode default");
        assert!(!filter(&Ipv4Peer {
            host: "134.209.28.98".into(),
            port: 49_738
        }));
        assert!(!filter(&Ipv4Peer {
            host: "167.99.142.185".into(),
            port: 49_738
        }));
        assert!(!filter(&Ipv4Peer {
            host: "35.233.47.252".into(),
            port: 9_400
        }));
        assert!(!filter(&Ipv4Peer {
            host: "150.136.142.116".into(),
            port: 1
        }));
        assert!(filter(&Ipv4Peer {
            host: "134.209.28.98".into(),
            port: 49_737
        }));

        let connect = ConnectOpts::default();
        assert!(connect.fast_open, "HyperDHT fastOpen defaults to enabled");
        assert!(connect.holepunch.is_none());
        assert!(cfg.key_pair.is_none());
        assert!(cfg.seed.is_none());
    }

    #[test]
    fn relay_address_cache_matches_xache_two_generation_behavior() {
        let mut cache = RelayAddressCache::default();
        for i in 0..RELAY_ADDRESS_CACHE_MAX_SIZE {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            cache.set(
                key,
                vec![Ipv4Peer {
                    host: format!("192.0.2.{}", (i % 250) + 1),
                    port: 10_000 + i as u16,
                }],
            );
        }

        assert!(cache.latest.is_empty());
        assert_eq!(cache.oldest.len(), RELAY_ADDRESS_CACHE_MAX_SIZE);

        let mut promoted = [0u8; 32];
        promoted[..8].copy_from_slice(&17u64.to_le_bytes());
        let value = cache.get(&promoted).expect("old generation entry");
        assert_eq!(value[0].port, 10_017);
        assert!(cache.latest.contains_key(&promoted));
        assert!(!cache.oldest.contains_key(&promoted));

        // Filling a new latest generation drops the remaining old generation,
        // exactly like xache(maxSize=512, maxAge=0).
        for i in RELAY_ADDRESS_CACHE_MAX_SIZE..(2 * RELAY_ADDRESS_CACHE_MAX_SIZE - 1) {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            cache.set(key, Vec::new());
        }
        assert!(cache.oldest.contains_key(&promoted));
        assert_eq!(cache.oldest.len(), RELAY_ADDRESS_CACHE_MAX_SIZE);
    }

    #[tokio::test]
    async fn default_key_pair_matches_keypair_seed_random_precedence() {
        let runtime = UdxRuntime::new().expect("runtime");
        let seed = [0x42u8; 32];
        let expected_seed = KeyPair::from_seed(seed);

        let mut seeded = HyperDhtConfig::isolated();
        seeded.seed = Some(seed);
        seeded.dht.ephemeral = Some(true);
        seeded.network_watch_interval = None;
        let (_seeded_task, seeded_handle, _seeded_rx) =
            spawn(&runtime, seeded).await.expect("spawn seeded");
        assert_eq!(
            seeded_handle.default_key_pair().public_key,
            expected_seed.public_key
        );
        seeded_handle.destroy().await.expect("destroy seeded");

        let explicit = KeyPair::from_seed([0x24; 32]);
        let mut configured = HyperDhtConfig::isolated();
        configured.seed = Some(seed);
        configured.key_pair = Some(explicit.clone());
        configured.dht.ephemeral = Some(true);
        configured.network_watch_interval = None;
        let (_configured_task, configured_handle, _configured_rx) =
            spawn(&runtime, configured).await.expect("spawn configured");
        assert_eq!(
            configured_handle.default_key_pair().public_key,
            explicit.public_key
        );
        configured_handle
            .destroy()
            .await
            .expect("destroy configured");
    }

    #[tokio::test]
    async fn duplicate_server_subscription_preserves_incumbent_delivery() {
        let runtime = UdxRuntime::new().unwrap();
        let mut config = HyperDhtConfig::isolated();
        config.dht.host = "127.0.0.1".into();
        config.dht.ephemeral = Some(true);
        config.network_watch_interval = None;
        let (task, handle, _unscoped_events) = spawn(&runtime, config).await.unwrap();
        let target = [0x45; 32];
        let mut incumbent = handle.subscribe_server_events(target).unwrap();
        assert!(matches!(
            handle.subscribe_server_events(target),
            Err(HyperDhtError::KeyPairAlreadyUsed)
        ));
        assert!(!incumbent.is_closed());

        let (reply_tx, reply_rx) = oneshot::channel();
        server_event_sender(&handle.server_tx, &handle.server_routes, Some(&target))
            .send(ServerEvent::PeerHandshake {
                msg: HandshakeMessage {
                    mode: crate::hyperdht_messages::MODE_FROM_CLIENT,
                    noise: b"incumbent handshake".to_vec(),
                    peer_address: None,
                    relay_address: None,
                },
                from: Ipv4Peer {
                    host: "127.0.0.1".into(),
                    port: 12345,
                },
                peer_address: None,
                target: Some(target),
                reply_tx,
            })
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), incumbent.recv())
            .await
            .expect("incumbent route must still deliver")
            .expect("incumbent subscription must remain open");
        let ServerEvent::PeerHandshake { msg, reply_tx, .. } = event else {
            panic!("expected original handshake");
        };
        assert_eq!(msg.noise, b"incumbent handshake");
        reply_tx.send(Some(b"accepted".to_vec())).unwrap();
        assert_eq!(reply_rx.await.unwrap(), Some(b"accepted".to_vec()));

        handle.unsubscribe_server_events(&target);
        assert!(incumbent.recv().await.is_none());
        let replacement = handle.subscribe_server_events(target).unwrap();
        handle.unsubscribe_server_events(&target);
        assert!(replacement.is_closed());
        handle.destroy().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn aborting_hyperdht_owner_releases_rpc_and_network_watchers() {
        let runtime = UdxRuntime::new().unwrap();
        let weak = Arc::downgrade(&runtime.handle());
        let mut config = HyperDhtConfig::isolated();
        config.dht.host = "127.0.0.1".into();
        config.dht.ephemeral = Some(true);
        config.network_watch_interval = Some(Duration::from_secs(3600));
        let (task, handle, events) = spawn(&runtime, config).await.unwrap();
        // Observe the real RPC actor before aborting its owning HyperDHT task.
        handle.local_port().await.unwrap();
        drop(handle);
        drop(events);
        drop(runtime);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("aborted HyperDHT must release RPC sockets and its network watcher");
    }

    fn local_high_level_server_config() -> HyperDhtConfig {
        let mut config = HyperDhtConfig::isolated();
        config.dht.host = "127.0.0.1".into();
        config.dht.ephemeral = Some(true);
        config.network_watch_interval = None;
        config
    }

    #[test]
    fn hyperdht_634_stats_match_try_later_and_socket_pool_shape() {
        let counters = HyperDhtStatsCounters::default();
        let mut counted = false;
        counters.record_try_later(true, &mut counted);
        counters.record_try_later(true, &mut counted);

        let stats = counters.snapshot(
            DhtQueryStats::default(),
            crate::io::IoStats::default(),
            (7, 3),
        );
        assert_eq!(stats.punches.try_later, 2);
        assert_eq!(stats.punches.try_later_relayed_handshakes_at_least_once, 1);
        assert_eq!(stats.socket_pool.sockets_added, 7);
        assert_eq!(stats.socket_pool.sockets_removed, 3);
    }

    #[tokio::test]
    async fn plugin_request_and_query_options_match_dht_rpc() {
        let runtime = UdxRuntime::new().expect("runtime");

        let mut server_config = local_high_level_server_config();
        server_config.dht.ephemeral = Some(false);
        let (_server_task, server, _server_events) =
            spawn(&runtime, server_config).await.expect("server");
        let server_addr = Ipv4Peer {
            host: "127.0.0.1".into(),
            port: server.local_port().await.expect("server port"),
        };

        let mut plugin_rx = server
            .register_plugin("option-test", 1)
            .await
            .expect("register plugin");
        let handler = tokio::spawn(async move {
            for expected_command in [7, 8] {
                let mut event = plugin_rx.recv().await.expect("plugin request");
                assert_eq!(event.request.command, expected_command);
                event.outer.reply(Some(vec![expected_command as u8]));
            }
        });

        let (_client_task, client, _client_events) =
            spawn(&runtime, local_high_level_server_config())
                .await
                .expect("client");
        let socket = runtime.create_socket().await.expect("request socket");
        socket
            .bind("127.0.0.1:0".parse().expect("socket addr"))
            .await
            .expect("bind request socket");
        let local_addr = socket.local_addr().await.expect("local addr");

        let response = tokio::time::timeout(
            Duration::from_secs(3),
            client.plugin_request_with_options(
                "option-test",
                1,
                7,
                Some([0x44; 32]),
                None,
                Some(b"request".to_vec()),
                &server_addr,
                PluginRequestOptions {
                    ttl: Some(42),
                    retry: false,
                    socket: Some(socket.clone()),
                },
            ),
        )
        .await
        .expect("plugin request timeout")
        .expect("plugin request");
        assert_eq!(response.value.as_deref(), Some(&[7][..]));
        assert_eq!(
            socket.local_addr().await.expect("socket retained"),
            local_addr
        );

        let replies = tokio::time::timeout(
            Duration::from_secs(3),
            client.plugin_query_with_options(
                "option-test",
                1,
                8,
                [0x45; 32],
                Some(b"query".to_vec()),
                HyperDhtQueryOptions {
                    concurrency: Some(1),
                    closest_nodes: vec![server_addr],
                    only_closest_nodes: true,
                    retries: Some(0),
                    ..HyperDhtQueryOptions::default()
                },
            ),
        )
        .await
        .expect("plugin query timeout")
        .expect("plugin query");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].value.as_deref(), Some(&[8][..]));

        handler.await.expect("plugin handler");
        client.destroy().await.expect("client destroy");
        server.destroy().await.expect("server destroy");
    }

    #[tokio::test]
    async fn announce_clear_reuses_one_lookup_query() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, dht, _events) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("dht");
        let key_pair = KeyPair::from_seed([0x4c; 32]);
        let before = dht.stats().await.expect("stats before").queries.total;

        dht.announce_with_options(
            [0x52; 32],
            &key_pair,
            &[],
            AnnounceOptions {
                clear: true,
                bump: 7,
            },
        )
        .await
        .expect("clear announce");

        let after = dht.stats().await.expect("stats after").queries.total;
        assert_eq!(after - before, 1, "clear announce must reuse its lookup");
        dht.destroy().await.expect("destroy");
    }

    #[tokio::test]
    async fn high_level_server_listen_accept_close_and_reuse_key() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_server_task, server_dht, _server_events) =
            spawn(&runtime, local_high_level_server_config())
                .await
                .expect("server dht");
        let (_client_task, client_dht, _client_events) =
            spawn(&runtime, local_high_level_server_config())
                .await
                .expect("client dht");

        let identity = KeyPair::from_seed([0x91; 32]);
        // A local relay policy must not override a direct handshake. The JS
        // server returns from its direct/OPEN path before selecting a relay.
        let server_options = HyperDhtServerOptions {
            relay_through: Some([0x79; 32]),
            ..HyperDhtServerOptions::default()
        };
        let server = server_dht.create_server(server_options);
        server
            .listen_with_key_pair(identity.clone())
            .await
            .expect("listen");
        assert!(server.listening());
        assert!(server.online());
        assert_eq!(server.public_key(), Some(identity.public_key));

        let address = server.address().expect("server address");
        assert_eq!(address.host, "127.0.0.1");
        let target: SocketAddr = format!("127.0.0.1:{}", address.port)
            .parse()
            .expect("target address");
        let client_key = client_dht.default_key_pair().clone();
        let (client_result, server_result) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(10),
                client_dht.connect_to(&client_key, identity.public_key, target, &runtime),
            ),
            tokio::time::timeout(Duration::from_secs(10), server.accept()),
        );
        let client = client_result
            .expect("client connection timeout")
            .expect("client connection");
        let accepted = server_result
            .expect("server accept timeout")
            .expect("server accepted connection");
        assert_eq!(client.remote_public_key, identity.public_key);
        assert_eq!(accepted.remote_public_key, client_key.public_key);
        let server_stats = server_dht.stats().await.expect("server stats");
        assert_eq!(server_stats.punches.open, 1);
        assert_eq!(server_stats.relaying.attempts, 0);
        client.transport_control().destroy();
        accepted.transport_control().destroy();

        server.close().await.expect("close");
        assert!(server.closed());

        let replacement = server_dht.create_server(HyperDhtServerOptions::default());
        replacement
            .listen_with_key_pair(identity)
            .await
            .expect("released identity can listen again");
        replacement.close().await.expect("replacement close");
        client_dht.destroy().await.expect("destroy client");
        server_dht.destroy().await.expect("destroy server dht");
    }

    #[tokio::test]
    async fn local_discovery_direct_route_does_not_pollute_relay_cache() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (server_task, server_dht, _) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("server");
        let (client_task, client_dht, _) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("client");
        let identity = KeyPair::from_seed([0x93; 32]);
        let server = server_dht.create_server(HyperDhtServerOptions::default());
        server
            .listen_with_key_pair(identity.clone())
            .await
            .expect("listen");
        let address = server.address().expect("server address");
        let target: std::net::SocketAddrV4 = format!("127.0.0.1:{}", address.port).parse().unwrap();
        let ordinary = Ipv4Peer {
            host: "127.0.0.1".into(),
            port: 1,
        };
        client_dht.cache_relay_addresses(
            identity.public_key,
            None,
            std::slice::from_ref(&ordinary),
        );
        let client_key = client_dht.default_key_pair().clone();
        let hints = [target];
        let (client, accepted) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(15),
                client_dht.connect_local_candidates(
                    &client_key,
                    identity.public_key,
                    &hints,
                    &runtime,
                    || true
                )
            ),
            tokio::time::timeout(Duration::from_secs(15), server.accept()),
        );
        let mut client = client
            .expect("deadline")
            .expect("owned result")
            .expect("direct connection");
        let mut accepted = accepted.expect("accept deadline").expect("accepted");
        assert_eq!(client.remote_public_key, identity.public_key);
        assert_eq!(client.current_remote_addr(), Some(SocketAddr::V4(target)));
        assert!(!client.is_relayed());
        assert_eq!(
            client_dht.cached_relay_addresses(&identity.public_key),
            vec![ordinary]
        );
        client.stream.write(b"owned-local-discovery").await.unwrap();
        assert_eq!(
            accepted.stream.read().await.unwrap().unwrap(),
            b"owned-local-discovery"
        );
        client.transport_control().destroy();
        accepted.transport_control().destroy();
        server.close().await.unwrap();
        client_dht.destroy().await.unwrap();
        server_dht.destroy().await.unwrap();
        client_task.await.unwrap().unwrap();
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn settled_local_miss_can_use_ordinary_route_without_leaking_hint() {
        let runtime = UdxRuntime::new().unwrap();
        let (server_task, server_dht, _) = spawn(&runtime, local_high_level_server_config())
            .await
            .unwrap();
        let (client_task, client_dht, _) = spawn(&runtime, local_high_level_server_config())
            .await
            .unwrap();
        let identity = KeyPair::from_seed([0x94; 32]);
        let server = server_dht.create_server(HyperDhtServerOptions::default());
        server.listen_with_key_pair(identity.clone()).await.unwrap();
        let address = server.address().unwrap();
        let ordinary = Ipv4Peer {
            host: address.host,
            port: address.port,
        };
        // Hold a real private loopback UDP socket that never responds to the
        // original handshake; no external address or fabricated success.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(missing) = silent.local_addr().unwrap() else {
            unreachable!()
        };
        let client_key = client_dht.default_key_pair().clone();
        let before = client_dht.cached_relay_addresses(&identity.public_key);
        let miss = tokio::time::timeout(
            Duration::from_secs(20),
            client_dht.connect_local_candidates(
                &client_key,
                identity.public_key,
                &[missing],
                &runtime,
                || true,
            ),
        )
        .await
        .expect("local request settlement deadline")
        .expect("settled miss");
        assert!(miss.is_none());
        assert_eq!(
            client_dht.cached_relay_addresses(&identity.public_key),
            before
        );
        drop(silent);
        let hints = [ordinary.clone()];
        let (client, accepted) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(15),
                client_dht.connect_with_options(
                    &client_key,
                    identity.public_key,
                    &hints,
                    &runtime,
                    ConnectOpts::default()
                )
            ),
            tokio::time::timeout(Duration::from_secs(15), server.accept()),
        );
        let client = client.unwrap().unwrap();
        let accepted = accepted.unwrap().unwrap();
        assert_eq!(client.remote_public_key, identity.public_key);
        assert!(
            !client_dht
                .cached_relay_addresses(&identity.public_key)
                .iter()
                .any(|r| r.port == missing.port())
        );
        client.transport_control().destroy();
        accepted.transport_control().destroy();
        server.close().await.unwrap();
        client_dht.destroy().await.unwrap();
        server_dht.destroy().await.unwrap();
        client_task.await.unwrap().unwrap();
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn high_level_server_duplicate_key_does_not_unregister_winner() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, dht, _events) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("dht");
        let identity = KeyPair::from_seed([0x92; 32]);
        let first = dht.create_server(HyperDhtServerOptions::default());
        let second = dht.create_server(HyperDhtServerOptions::default());
        first
            .listen_with_key_pair(identity.clone())
            .await
            .expect("first listen");
        let err = second
            .listen_with_key_pair(identity)
            .await
            .expect_err("duplicate must fail");
        assert!(matches!(err, HyperDhtError::KeyPairAlreadyUsed));
        second.close().await.expect("close loser");
        assert!(
            first.listening(),
            "closing loser must not unregister winner"
        );
        first.close().await.expect("first close");
        dht.destroy().await.expect("destroy dht");
    }

    #[tokio::test]
    async fn high_level_server_second_listen_matches_already_listening_error() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, dht, _events) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("dht");
        let server = dht.create_server(HyperDhtServerOptions::default());
        server.listen().await.expect("first listen");
        let err = server.listen().await.expect_err("second listen must fail");
        assert!(matches!(err, HyperDhtError::AlreadyListening));
        assert_eq!(err.code(), "ALREADY_LISTENING");
        server.close().await.expect("close");
        dht.destroy().await.expect("destroy dht");
    }

    #[test]
    fn unfinished_noise_wrap_uses_hyperdht_error_code() {
        let err = HyperDhtError::NoiseWrap(crate::noise_wrap::NoiseWrapError::NotComplete);
        assert_eq!(err.code(), "HANDSHAKE_UNFINISHED");
    }

    #[tokio::test]
    async fn dht_owner_suspend_resume_and_destroy_control_high_level_servers() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, dht, _events) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("dht");
        let server = dht.create_server(HyperDhtServerOptions::default());
        server.listen().await.expect("listen");
        assert!(server.online());

        dht.suspend().await.expect("owner suspend");
        assert!(server.listening());
        assert!(!server.online());
        assert!(matches!(
            dht.ensure_connectable(),
            Err(HyperDhtError::Dht(DhtError::Suspended))
        ));

        dht.resume().await.expect("owner resume");
        assert!(server.online());
        dht.ensure_connectable().expect("connectable after resume");

        dht.destroy().await.expect("owner destroy");
        assert!(server.closed());
        assert!(!server.listening());
    }

    #[tokio::test]
    async fn force_destroy_does_not_wait_for_registered_server_close() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, dht, _events) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("dht");
        let target = [0xf1; 32];
        let (tx, _rx) = mpsc::unbounded_channel();
        dht.server_controls.lock().unwrap().insert(target, tx);

        tokio::time::timeout(Duration::from_secs(1), dht.destroy_force(true))
            .await
            .expect("forced destroy must not wait for server close")
            .expect("forced destroy");
    }

    #[tokio::test]
    async fn destroying_dht_while_server_listen_is_in_flight_resolves_listen() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_task, dht, _events) = spawn(&runtime, local_high_level_server_config())
            .await
            .expect("dht");
        let server = dht.create_server(HyperDhtServerOptions::default());

        let (listen_result, destroy_result) = tokio::join!(server.listen(), dht.destroy());
        destroy_result.expect("destroy");
        listen_result.expect("listen resolves when destroy wins the race");
        assert!(server.closed());
        assert!(!server.listening());
    }

    #[tokio::test]
    async fn high_level_server_suspend_unannounces_and_resume_republishes() {
        let runtime = UdxRuntime::new().expect("runtime");

        let mut bootstrap_config = local_high_level_server_config();
        bootstrap_config.dht.ephemeral = Some(false);
        let (_bootstrap_task, bootstrap, _bootstrap_events) =
            spawn(&runtime, bootstrap_config).await.expect("bootstrap");
        let bootstrap_port = bootstrap.local_port().await.expect("bootstrap port");

        let peer_config = || {
            let mut config = local_high_level_server_config();
            config.dht.bootstrap = vec![format!("127.0.0.1:{bootstrap_port}")];
            config
        };
        let (_server_task, server_dht, _server_events) =
            spawn(&runtime, peer_config()).await.expect("server dht");
        let (_client_task, client_dht, _client_events) =
            spawn(&runtime, peer_config()).await.expect("client dht");
        tokio::time::timeout(Duration::from_secs(5), server_dht.bootstrapped())
            .await
            .expect("server bootstrap timeout")
            .expect("server bootstrap");
        tokio::time::timeout(Duration::from_secs(5), client_dht.bootstrapped())
            .await
            .expect("client bootstrap timeout")
            .expect("client bootstrap");

        let server = server_dht.create_server(HyperDhtServerOptions::default());
        server.listen().await.expect("listen");
        let public_key = server.public_key().expect("public key");
        let target = hash(&public_key);

        let found = client_dht
            .find_peer(target)
            .await
            .expect("find after listen");
        assert_eq!(found.map(|peer| peer.public_key), Some(public_key));

        server.suspend().await.expect("server suspend");
        let missing = client_dht
            .find_peer(target)
            .await
            .expect("find after suspend");
        assert!(
            missing.is_none(),
            "suspend must remove the active server announcement"
        );

        server.resume().await.expect("server resume");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if client_dht
                    .find_peer(target)
                    .await
                    .expect("find after resume")
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("server should republish after resume");

        server.close().await.expect("server close");
        client_dht.destroy().await.expect("client destroy");
        server_dht.destroy().await.expect("server dht destroy");
        bootstrap.destroy().await.expect("bootstrap destroy");
    }

    #[tokio::test]
    async fn high_level_server_noncustodial_end_to_end_keeps_secrets_in_callbacks() {
        let runtime = UdxRuntime::new().expect("runtime");

        // The JS reference test uses a 32-node local testnet. Keep four local
        // persistent nodes here so NAT auto-sampling can reach its minimum
        // sample count instead of leaving the puncher UNKNOWN after one node.
        let mut bootstraps = Vec::new();
        let mut bootstrap_addrs = Vec::new();
        for _ in 0..4 {
            let mut bootstrap_config = local_high_level_server_config();
            bootstrap_config.dht.ephemeral = Some(false);
            let (_task, handle, _events) =
                spawn(&runtime, bootstrap_config).await.expect("bootstrap");
            let port = handle.local_port().await.expect("bootstrap port");
            bootstrap_addrs.push(format!("127.0.0.1:{port}"));
            bootstraps.push(handle);
        }
        let peer_config = || {
            let mut config = local_high_level_server_config();
            config.dht.bootstrap = bootstrap_addrs.clone();
            config
        };

        let (_server_task, server_dht, _server_events) =
            spawn(&runtime, peer_config()).await.expect("server dht");
        let (_client_task, client_dht, _client_events) =
            spawn(&runtime, peer_config()).await.expect("client dht");
        server_dht.bootstrapped().await.expect("server bootstrap");
        client_dht.bootstrapped().await.expect("client bootstrap");

        let server_key_pair = KeyPair::from_seed([0xa1; 32]);
        let server_public = server_key_pair.public_key;
        let server_handshake_key = server_key_pair.clone();
        let server_factory: HandshakeFactory = Arc::new(move |remote| {
            assert!(remote.is_none(), "server handshake must be responder mode");
            Ok(NoiseWrap::new_responder(
                server_handshake_key.to_noise_keypair(),
            ))
        });
        let server_secret_stream_calls = Arc::new(AtomicUsize::new(0));
        let server_secret_stream_counter = Arc::clone(&server_secret_stream_calls);
        let server_secret_stream_factory: SecretStreamFactory = Arc::new(move |raw, params| {
            server_secret_stream_counter.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                assert_eq!(params.keep_alive, Some(Duration::from_secs(5)));
                let mut stream = SecretStream::from_session(
                    params.is_initiator,
                    raw,
                    params.tx,
                    params.rx,
                    params.handshake_hash,
                    params.remote_public_key,
                )
                .await?;
                stream.set_background_keep_alive(params.keep_alive);
                Ok(stream)
            })
        });

        let announce_calls = Arc::new(AtomicUsize::new(0));
        let unannounce_calls = Arc::new(AtomicUsize::new(0));
        let announce_secret = server_key_pair.secret_key;
        let announce_counter = Arc::clone(&announce_calls);
        let sign_announce: AnnounceSigner = Arc::new(move |request| {
            let counter = Arc::clone(&announce_counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(sign_detached(
                    &request.announce_signable()?,
                    &announce_secret,
                ))
            })
        });
        let unannounce_secret = server_key_pair.secret_key;
        let unannounce_counter = Arc::clone(&unannounce_calls);
        let sign_unannounce: AnnounceSigner = Arc::new(move |request| {
            let counter = Arc::clone(&unannounce_counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(sign_detached(
                    &request.unannounce_signable()?,
                    &unannounce_secret,
                ))
            })
        });

        let options = HyperDhtServerOptions {
            create_handshake: Some(server_factory),
            create_secret_stream: Some(server_secret_stream_factory),
            sign_announce: Some(sign_announce),
            sign_unannounce: Some(sign_unannounce),
            ..HyperDhtServerOptions::default()
        };
        let server = server_dht.create_server(options);
        server
            .listen_non_custodial(server_public)
            .await
            .expect("noncustodial listen");
        assert_eq!(server.public_key(), Some(server_public));
        assert!(announce_calls.load(Ordering::Relaxed) > 0);

        let client_key_pair = KeyPair::from_seed([0xa2; 32]);
        let client_public = client_key_pair.public_key;
        let client_handshake_key = client_key_pair.clone();
        let client_factory: HandshakeFactory = Arc::new(move |remote| {
            let remote = remote.expect("client handshake receives server public key");
            Ok(NoiseWrap::new_initiator(
                client_handshake_key.to_noise_keypair(),
                remote,
            ))
        });
        let client_secret_stream_calls = Arc::new(AtomicUsize::new(0));
        let client_secret_stream_counter = Arc::clone(&client_secret_stream_calls);
        let client_secret_stream_factory: SecretStreamFactory = Arc::new(move |raw, params| {
            client_secret_stream_counter.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                assert_eq!(params.keep_alive, Some(Duration::from_secs(5)));
                let mut stream = SecretStream::from_session(
                    params.is_initiator,
                    raw,
                    params.tx,
                    params.rx,
                    params.handshake_hash,
                    params.remote_public_key,
                )
                .await?;
                stream.set_background_keep_alive(params.keep_alive);
                Ok(stream)
            })
        });
        let client_options = ConnectOpts {
            create_secret_stream: Some(client_secret_stream_factory),
            ..ConnectOpts::default()
        };

        let (client_result, server_result) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(10),
                client_dht.connect_non_custodial_with_options(
                    client_public,
                    server_public,
                    &[],
                    &runtime,
                    client_options,
                    client_factory,
                ),
            ),
            tokio::time::timeout(Duration::from_secs(10), server.accept()),
        );
        let mut client = client_result
            .expect("client timeout")
            .expect("noncustodial client connection");
        let mut accepted = server_result
            .expect("server timeout")
            .expect("noncustodial server connection");
        assert_eq!(client.remote_public_key, server_public);
        assert_eq!(accepted.remote_public_key, client_public);
        assert_eq!(client_secret_stream_calls.load(Ordering::Relaxed), 1);
        assert_eq!(server_secret_stream_calls.load(Ordering::Relaxed), 1);

        client
            .stream
            .write(b"hello")
            .await
            .expect("encrypted write");
        let received = tokio::time::timeout(Duration::from_secs(5), accepted.stream.read())
            .await
            .expect("encrypted read timeout")
            .expect("encrypted read")
            .expect("stream remains open");
        assert_eq!(received, b"hello");
        client.transport_control().destroy();
        accepted.transport_control().destroy();

        server.close().await.expect("server close");
        assert!(unannounce_calls.load(Ordering::Relaxed) > 0);
        client_dht.destroy().await.expect("client destroy");
        server_dht.destroy().await.expect("server destroy");
        for bootstrap in bootstraps {
            bootstrap.destroy().await.expect("bootstrap destroy");
        }
    }

    #[tokio::test]
    async fn high_level_server_firewall_rejection_is_silent() {
        let runtime = UdxRuntime::new().expect("runtime");
        let (_server_task, server_dht, _server_events) =
            spawn(&runtime, local_high_level_server_config())
                .await
                .expect("server dht");
        let (_client_task, client_dht, _client_events) =
            spawn(&runtime, local_high_level_server_config())
                .await
                .expect("client dht");

        let rejected = Arc::new(AtomicUsize::new(0));
        let rejected_for_firewall = Arc::clone(&rejected);
        let firewall: ServerFirewall = Arc::new(move |_key, _payload, _address| {
            let rejected = Arc::clone(&rejected_for_firewall);
            Box::pin(async move {
                rejected.fetch_add(1, Ordering::Relaxed);
                true
            })
        });
        let options = HyperDhtServerOptions {
            firewall: Some(firewall),
            ..HyperDhtServerOptions::default()
        };
        let server = server_dht.create_server(options);
        server.listen().await.expect("listen");

        let address = server.address().expect("server address");
        let target: SocketAddr = format!("127.0.0.1:{}", address.port)
            .parse()
            .expect("target");
        let remote = address.public_key;
        let client_key = client_dht.default_key_pair().clone();

        let client = tokio::time::timeout(
            Duration::from_millis(500),
            client_dht.connect_to(&client_key, remote, target, &runtime),
        )
        .await;
        assert!(
            client.is_err(),
            "firewall rejection must not send a protocol error reply"
        );
        assert_eq!(rejected.load(Ordering::Relaxed), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), server.accept())
                .await
                .is_err(),
            "rejected peer must not be delivered"
        );

        server.close().await.expect("server close");
        client_dht.destroy().await.expect("client destroy");
        server_dht.destroy().await.expect("server destroy");
    }

    #[tokio::test]
    async fn high_level_server_pool_coalesces_repeated_client_connects() {
        let runtime = UdxRuntime::new().expect("runtime");
        let mut bootstraps = Vec::new();
        let mut bootstrap_addrs = Vec::new();
        for _ in 0..4 {
            let mut bootstrap_config = local_high_level_server_config();
            bootstrap_config.dht.ephemeral = Some(false);
            let (_task, handle, _events) =
                spawn(&runtime, bootstrap_config).await.expect("bootstrap");
            let port = handle.local_port().await.expect("bootstrap port");
            bootstrap_addrs.push(format!("127.0.0.1:{port}"));
            bootstraps.push(handle);
        }
        let peer_config = || {
            let mut config = local_high_level_server_config();
            config.dht.bootstrap = bootstrap_addrs.clone();
            config
        };

        let (_server_task, server_dht, _server_events) =
            spawn(&runtime, peer_config()).await.expect("server dht");
        let (_client_task, client_dht, _client_events) =
            spawn(&runtime, peer_config()).await.expect("client dht");
        server_dht.bootstrapped().await.expect("server bootstrap");
        client_dht.bootstrapped().await.expect("client bootstrap");

        let server_pool = HyperDhtConnectionPool::new();
        let server_options = HyperDhtServerOptions {
            pool: Some(server_pool.clone()),
            ..HyperDhtServerOptions::default()
        };
        let server = server_dht.create_server(server_options);
        server.listen().await.expect("server listen");
        let server_public = server.public_key().expect("server public key");

        let client_pool = HyperDhtConnectionPool::new();
        let client_key = client_dht.default_key_pair().clone();
        let (first_result, accepted_result) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(10),
                client_dht.connect_pooled(&client_key, server_public, &client_pool, &runtime,),
            ),
            tokio::time::timeout(Duration::from_secs(10), server.accept_pooled()),
        );
        let first = first_result
            .expect("client connect timeout")
            .expect("first pooled connect");
        let accepted = accepted_result
            .expect("server accept timeout")
            .expect("server pooled accept");

        let second = client_dht
            .connect_pooled(&client_key, server_public, &client_pool, &runtime)
            .await
            .expect("second pooled connect");
        assert!(first.same_connection(&second));
        assert_eq!(client_pool.connections().len(), 1);
        assert_eq!(server_pool.connections().len(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(150), server.accept_pooled())
                .await
                .is_err(),
            "second pooled client connect must not open a second server stream"
        );

        first.release();
        accepted.release();
        server.close().await.expect("server close");
        client_dht.destroy().await.expect("client destroy");
        server_dht.destroy().await.expect("server destroy");
        for bootstrap in bootstraps {
            bootstrap.destroy().await.expect("bootstrap destroy");
        }
    }

    #[tokio::test]
    async fn raw_streams_are_tracked_before_connect_and_cleared_on_suspend() {
        let runtime = UdxRuntime::new().expect("runtime");
        let mut config = HyperDhtConfig::isolated();
        config.dht.ephemeral = Some(true);
        config.network_watch_interval = None;
        let (_task, handle, _server_rx) = spawn(&runtime, config).await.expect("spawn");

        let mut first = handle.create_raw_stream().await.expect("first raw stream");
        let mut second = handle.create_raw_stream().await.expect("second raw stream");
        let first_closed = first.take_close_receiver().expect("first close receiver");
        let second_closed = second.take_close_receiver().expect("second close receiver");

        assert_eq!(handle.raw_streams.lock().expect("raw streams").len(), 2);
        assert!(!first.control().is_closed());
        assert!(!second.control().is_closed());

        handle.suspend().await.expect("suspend");

        first_closed.await.expect("first closed on suspend");
        second_closed.await.expect("second closed on suspend");
        assert!(first.control().is_closed());
        assert!(second.control().is_closed());
        assert!(handle.raw_streams.lock().expect("raw streams").is_empty());

        handle.destroy().await.expect("destroy suspended handle");
    }

    #[test]
    fn relay_through_selection_matches_static_array_and_function_forms() {
        let static_key = [1u8; 32];
        let candidate_a = [2u8; 32];
        let candidate_b = [3u8; 32];
        let selected = [4u8; 32];

        let mut opts = ConnectOpts {
            relay_through: Some(static_key),
            ..ConnectOpts::default()
        };
        assert_eq!(select_relay_through(&opts), Some(static_key));

        opts.relay_through_candidates = vec![candidate_a, candidate_b];
        let choice = select_relay_through(&opts).expect("array selector should pick a relay");
        assert!(choice == candidate_a || choice == candidate_b);

        opts.relay_through_selector = Some(Arc::new(move || Some(selected)));
        assert_eq!(select_relay_through(&opts), Some(selected));

        opts.relay_through_selector = Some(Arc::new(|| None));
        assert_eq!(select_relay_through(&opts), None);
    }

    #[test]
    fn isolated_config_disables_public_binding_but_keeps_hyperdht_policy() {
        let cfg = HyperDhtConfig::isolated();
        assert_eq!(cfg.dht.port, 0);
        assert!(cfg.dht.bootstrap.is_empty());
        assert!(cfg.dht.filter_node.is_some());
    }

    #[test]
    fn server_config_defaults_and_zero_wait_match_js_fallbacks() {
        let cfg = ServerConfig::new(KeyPair::from_seed([0x5a; 32]), FIREWALL_OPEN);
        assert_eq!(cfg.handshake_clear_wait, Duration::from_secs(10));
        assert!(cfg.share_local_address);
        assert!(cfg.holepunch_enabled);
        assert!(cfg.holepunch.is_none());
        assert_eq!(
            normalized_server_handshake_clear_wait(Duration::ZERO),
            Duration::from_secs(10)
        );
        assert_eq!(
            normalized_server_handshake_clear_wait(Duration::from_millis(250)),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn noncustodial_handshake_factories_keep_static_secrets_outside_config() {
        let server = KeyPair::from_seed([0x71; 32]);
        let client = KeyPair::from_seed([0x72; 32]);
        let server_public = server.public_key;
        let client_public = client.public_key;

        let client_factory: HandshakeFactory = Arc::new(move |remote| {
            let remote = remote.expect("initiator receives remote public key");
            Ok(NoiseWrap::new_initiator(client.to_noise_keypair(), remote))
        });
        let server_factory: HandshakeFactory = Arc::new(move |remote| {
            assert!(remote.is_none(), "responder receives no remote key hint");
            Ok(NoiseWrap::new_responder(server.to_noise_keypair()))
        });

        let cfg =
            ServerConfig::non_custodial(server_public, FIREWALL_OPEN, Arc::clone(&server_factory));
        assert_eq!(cfg.key_pair.public_key, server_public);
        assert_eq!(cfg.key_pair.secret_key, [0; 64]);

        let mut initiator = client_factory(Some(server_public)).expect("client factory");
        let mut responder = server_factory(None).expect("server factory");
        let payload = NoisePayload {
            version: 1,
            error: 0,
            firewall: FIREWALL_OPEN,
            holepunch: None,
            addresses4: vec![],
            addresses6: vec![],
            udx: None,
            secret_stream: None,
            relay_through: None,
            relay_addresses: None,
        };
        let first = initiator.send(&payload).expect("initiator message");
        responder.recv(&first).expect("responder receives");
        let second = responder.send(&payload).expect("responder message");
        initiator.recv(&second).expect("initiator receives");
        let initiator_result = initiator.finalize().expect("initiator final");
        let responder_result = responder.finalize().expect("responder final");
        assert_eq!(initiator_result.remote_public_key, server_public);
        assert_eq!(responder_result.remote_public_key, client_public);
    }

    #[tokio::test]
    async fn noncustodial_announce_signer_matches_custodial_signature() {
        let key_pair = KeyPair::from_seed([0x73; 32]);
        let target = [0x31; 32];
        let token = [0x32; 32];
        let node_id = [0x33; 32];
        let request = AnnounceSignRequest {
            target,
            token,
            node_id,
            message: AnnounceMessage {
                peer: Some(HyperPeer {
                    public_key: key_pair.public_key,
                    relay_addresses: vec![Ipv4Peer {
                        host: "203.0.113.7".into(),
                        port: 49737,
                    }],
                }),
                refresh: None,
                signature: None,
                bump: 0,
            },
        };

        let expected_announce = sign_detached(
            &request.announce_signable().expect("announce signable"),
            &key_pair.secret_key,
        );
        let expected_unannounce = sign_detached(
            &request.unannounce_signable().expect("unannounce signable"),
            &key_pair.secret_key,
        );
        let secret = key_pair.secret_key;
        let signer: AnnounceSigner = Arc::new(move |request| {
            let secret = secret;
            Box::pin(async move { Ok(sign_detached(&request.announce_signable()?, &secret)) })
        });
        let actual = sign_announcement(request.clone(), false, None, Some(&signer))
            .await
            .expect("external announce signer");
        assert_eq!(actual, expected_announce);

        let secret = key_pair.secret_key;
        let unannounce_signer: AnnounceSigner = Arc::new(move |request| {
            let secret = secret;
            Box::pin(async move { Ok(sign_detached(&request.unannounce_signable()?, &secret)) })
        });
        let actual = sign_announcement(request, true, None, Some(&unannounce_signer))
            .await
            .expect("external unannounce signer");
        assert_eq!(actual, expected_unannounce);
    }

    #[test]
    fn announce_peer_preserves_all_caller_relays_for_signing() {
        let relays: Vec<Ipv4Peer> = (1..=5)
            .map(|i| Ipv4Peer {
                host: format!("192.0.2.{i}"),
                port: 40000 + i,
            })
            .collect();

        let peer = announce_peer([0x42; 32], &relays);
        assert_eq!(peer.relay_addresses, relays);
        assert_eq!(peer.relay_addresses.len(), 5);
    }

    #[test]
    fn keypair_generate_produces_unique_keys() {
        let kp1 = KeyPair::generate();
        let kp2 = KeyPair::generate();
        assert_ne!(kp1.public_key, kp2.public_key);
    }

    #[test]
    fn keypair_from_seed_deterministic() {
        let seed = [0x42u8; 32];
        let kp1 = KeyPair::from_seed(seed);
        let kp2 = KeyPair::from_seed(seed);
        assert_eq!(kp1.public_key, kp2.public_key);
        assert_eq!(kp1.secret_key, kp2.secret_key);
    }

    #[test]
    fn hypercore_string_ids_match_node_decoder_forms() {
        let expected = [0x42u8; 32];
        assert_eq!(
            decode_hypercore_id("ejbrro1nejbrro1nejbrro1nejbrro1nejbrro1nejbrro1nejby")
                .expect("z32 id"),
            expected
        );
        assert_eq!(
            decode_hypercore_id(&hex::encode(expected)).expect("hex id"),
            expected
        );
        assert_eq!(
            decode_hypercore_id(
                "pear://ejbrro1nejbrro1nejbrro1nejbrro1nejbrro1nejbrro1nejby/path/to/app"
            )
            .expect("pear id"),
            expected
        );
        assert!(matches!(
            decode_hypercore_id("wrong-id"),
            Err(HyperDhtError::InvalidPeerId)
        ));
    }

    #[test]
    fn hyperdht_address_decoder_preserves_cached_nodes() {
        let key = [0xabu8; 32];
        let nodes = [
            Ipv4Peer {
                host: "1.2.3.4".into(),
                port: 1234,
            },
            Ipv4Peer {
                host: "10.20.30.40".into(),
                port: 49_737,
            },
        ];

        let mut tail = crate::compact_encoding::State::new();
        crate::compact_encoding::preencode_uint(&mut tail, 1);
        crate::compact_encoding::preencode_uint(&mut tail, nodes.len() as u64);
        for node in &nodes {
            crate::compact_encoding::preencode_ipv4_address(&mut tail, &node.host, node.port);
        }
        tail.alloc();
        crate::compact_encoding::encode_uint(&mut tail, 1);
        crate::compact_encoding::encode_uint(&mut tail, nodes.len() as u64);
        for node in &nodes {
            crate::compact_encoding::encode_ipv4_address(&mut tail, &node.host, node.port)
                .expect("encode cached node");
        }

        let mut encoded = key.to_vec();
        encoded.extend_from_slice(&tail.buffer);
        let (decoded_key, decoded_nodes) =
            decode_hyperdht_address(&encoded).expect("decode hyperdht address");
        assert_eq!(decoded_key, key);
        assert_eq!(decoded_nodes, nodes);

        let (plain_key, plain_nodes) = decode_hyperdht_address(&key).expect("plain key");
        assert_eq!(plain_key, key);
        assert!(plain_nodes.is_empty());
    }

    #[test]
    fn keypair_public_key_matches_secret() {
        let kp = KeyPair::from_seed([0x11u8; 32]);
        assert_eq!(&kp.secret_key[32..], &kp.public_key);
    }

    #[test]
    fn keypair_sign_verify_roundtrip() {
        let kp = KeyPair::generate();
        let msg = b"test message";
        let sig = sign_detached(msg, &kp.secret_key);
        assert!(verify_detached(&sig, msg, &kp.public_key));
    }

    #[test]
    fn encode_compact_uint_round_trips() {
        use crate::compact_encoding::{State, decode_uint};
        for val in [0u64, 1, 127, 128, 255, 65535, u64::MAX / 2] {
            let bytes = encode_compact_uint(val);
            let mut s = State::from_buffer(&bytes);
            let decoded = decode_uint(&mut s).unwrap();
            assert_eq!(decoded, val, "compact uint round-trip failed for {val}");
        }
    }

    fn query_reply_with_value(from: Ipv4Peer, to: Ipv4Peer, value: Vec<u8>) -> QueryReply {
        QueryReply {
            from,
            to,
            from_id: Some([0x44; 32]),
            token: Some([0x55; 32]),
            closer_nodes: vec![],
            error: 0,
            value: Some(value),
            rtt: std::time::Duration::from_millis(1),
        }
    }

    #[test]
    fn closest_query_replies_sort_by_xor_distance_and_require_ids() {
        let make = |port: u16, first_id_byte: Option<u8>| QueryReply {
            from: Ipv4Peer {
                host: "127.0.0.1".into(),
                port,
            },
            to: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: port + 1000,
            },
            from_id: first_id_byte.map(|byte| {
                let mut id = [0u8; 32];
                id[0] = byte;
                id
            }),
            token: Some([0x55; 32]),
            closer_nodes: vec![],
            error: 0,
            value: None,
            rtt: Duration::from_millis(1),
        };

        let replies = vec![
            make(4, Some(4)),
            make(9, None),
            make(1, Some(1)),
            make(2, Some(2)),
        ];
        let closest = closest_query_replies(&[0u8; 32], &replies);
        let ports: Vec<u16> = closest.iter().map(|reply| reply.from.port).collect();
        assert_eq!(ports, vec![1, 2, 4]);
    }

    #[test]
    fn lookup_mapping_preserves_reflexive_address_and_bump() {
        use crate::hyperdht_messages::{LookupRawReply, encode_lookup_raw_reply_to_bytes};

        let from = Ipv4Peer {
            host: "203.0.113.10".into(),
            port: 49737,
        };
        let to = Ipv4Peer {
            host: "198.51.100.20".into(),
            port: 41000,
        };
        let peer = HyperPeer {
            public_key: [0x31; 32],
            relay_addresses: vec![],
        };
        let value = encode_lookup_raw_reply_to_bytes(&LookupRawReply {
            peers: vec![peer.clone()],
            bump: 1234,
        })
        .expect("encode lookup");

        let mapped = map_lookup_reply(query_reply_with_value(from.clone(), to.clone(), value))
            .expect("mapped lookup");
        assert_eq!(mapped.from, from);
        assert_eq!(mapped.to, Some(to));
        assert_eq!(mapped.bump, 1234);
        assert_eq!(mapped.peers.len(), 1);
        assert_eq!(mapped.peers[0].public_key, peer.public_key);
    }

    #[test]
    fn lookup_mapping_rejects_oversized_peer_pages() {
        use crate::hyperdht_messages::{LookupRawReply, encode_lookup_raw_reply_to_bytes};

        let addr = Ipv4Peer {
            host: "127.0.0.1".into(),
            port: 49737,
        };
        let peers = (0..=K)
            .map(|i| {
                let mut public_key = [0x31; 32];
                public_key[0] = u8::try_from(i).expect("K fits in u8");
                HyperPeer {
                    public_key,
                    relay_addresses: vec![],
                }
            })
            .collect();
        let value = encode_lookup_raw_reply_to_bytes(&LookupRawReply { peers, bump: 0 })
            .expect("encode oversized lookup");

        assert!(map_lookup_reply(query_reply_with_value(addr.clone(), addr, value)).is_none());
    }

    #[test]
    fn unannounce_filter_matches_hyperdht_visibility_rule() {
        use crate::hyperdht_messages::{LookupRawReply, encode_lookup_raw_reply_to_bytes};

        let wanted = [0x61; 32];
        let other = [0x62; 32];
        let mk_peer = |public_key| HyperPeer {
            public_key,
            relay_addresses: vec![],
        };
        let addr = Ipv4Peer {
            host: "127.0.0.1".into(),
            port: 49737,
        };

        let visible = encode_lookup_raw_reply_to_bytes(&LookupRawReply {
            peers: vec![mk_peer(wanted)],
            bump: 0,
        })
        .expect("encode visible lookup");
        let reply = query_reply_with_value(addr.clone(), addr.clone(), visible);
        assert!(lookup_reply_may_contain_peer(&reply, &wanted));

        let short_absent = encode_lookup_raw_reply_to_bytes(&LookupRawReply {
            peers: vec![mk_peer(other); 19],
            bump: 0,
        })
        .expect("encode short lookup");
        let reply = query_reply_with_value(addr.clone(), addr.clone(), short_absent);
        assert!(!lookup_reply_may_contain_peer(&reply, &wanted));

        let full_page = encode_lookup_raw_reply_to_bytes(&LookupRawReply {
            peers: vec![mk_peer(other); 20],
            bump: 0,
        })
        .expect("encode full lookup");
        let reply = query_reply_with_value(addr.clone(), addr, full_page);
        assert!(lookup_reply_may_contain_peer(&reply, &wanted));
    }

    #[test]
    fn mutable_get_selects_highest_valid_sequence_and_preserves_to() {
        use crate::hyperdht_messages::{MutableGetResponse, encode_mutable_get_response_to_bytes};

        let key_pair = KeyPair::from_seed([0x77; 32]);
        let make_reply = |seq: u64, host: &str, to_port: u16, valid: bool| {
            let value = format!("value-{seq}").into_bytes();
            let signable = mutable_signable(&NS_MUTABLE_PUT, seq, &value);
            let mut signature = sign_detached(&signable, &key_pair.secret_key);
            if !valid {
                signature[0] ^= 0xff;
            }
            let encoded = encode_mutable_get_response_to_bytes(&MutableGetResponse {
                seq,
                value,
                signature,
            })
            .expect("encode mutable response");
            query_reply_with_value(
                Ipv4Peer {
                    host: host.into(),
                    port: 49737,
                },
                Ipv4Peer {
                    host: "198.51.100.30".into(),
                    port: to_port,
                },
                encoded,
            )
        };

        let replies = vec![
            make_reply(2, "203.0.113.2", 42002, true),
            make_reply(9, "203.0.113.9", 42009, false),
            make_reply(5, "203.0.113.5", 42005, true),
            make_reply(3, "203.0.113.3", 42003, true),
        ];

        let latest = select_mutable_reply(&replies, &key_pair.public_key, 2, true)
            .expect("latest mutable value");
        assert_eq!(latest.seq, 5);
        assert_eq!(latest.value, b"value-5");
        assert_eq!(latest.from.host, "203.0.113.5");
        assert_eq!(latest.to.port, 42005);

        let first = select_mutable_reply(&replies, &key_pair.public_key, 2, false)
            .expect("first valid mutable value");
        assert_eq!(first.seq, 2);
        assert_eq!(first.value, b"value-2");
        assert_eq!(first.from.host, "203.0.113.2");
    }

    #[tokio::test]
    async fn mutable_options_external_signer_latest_and_refresh_match_js_semantics() {
        let runtime = UdxRuntime::new().expect("runtime");

        let mut bootstrap_config = local_high_level_server_config();
        bootstrap_config.dht.ephemeral = Some(false);
        let (_bootstrap_task, bootstrap, _bootstrap_events) =
            spawn(&runtime, bootstrap_config).await.expect("bootstrap");
        let bootstrap_port = bootstrap.local_port().await.expect("bootstrap port");

        let peer_config = || {
            let mut config = local_high_level_server_config();
            config.dht.bootstrap = vec![format!("127.0.0.1:{bootstrap_port}")];
            config
        };
        let (_client_task, client, _client_events) =
            spawn(&runtime, peer_config()).await.expect("client");
        tokio::time::timeout(Duration::from_secs(5), client.bootstrapped())
            .await
            .expect("client bootstrap timeout")
            .expect("client bootstrap");

        let owner = KeyPair::from_seed([0xa4; 32]);
        let public_key = owner.public_key;
        let secret_key = owner.secret_key;
        let signer_calls = Arc::new(AtomicUsize::new(0));
        let signer_calls_cb = Arc::clone(&signer_calls);
        let signer: MutableSigner = Arc::new(move |request| {
            signer_calls_cb.fetch_add(1, Ordering::Relaxed);
            assert_eq!(request.public_key, public_key);
            assert_eq!(request.seq, 7);
            let signable = mutable_signable(&NS_MUTABLE_PUT, request.seq, &request.value);
            let signature = sign_detached(&signable, &secret_key);
            Box::pin(async move { Ok(signature) })
        });

        let put = client
            .mutable_put_non_custodial(public_key, b"externally-signed", 7, signer)
            .await
            .expect("external mutable put");
        assert_eq!(put.seq, 7);
        assert_eq!(signer_calls.load(Ordering::Relaxed), 1);

        let early_refresh_calls = Arc::new(AtomicUsize::new(0));
        let early_refresh_calls_cb = Arc::clone(&early_refresh_calls);
        let first = client
            .mutable_get_with_options(
                &public_key,
                MutableGetOptions {
                    seq: 0,
                    latest: false,
                    refresh: Some(Arc::new(move |_| {
                        early_refresh_calls_cb.fetch_add(1, Ordering::Relaxed);
                        true
                    })),
                },
            )
            .await
            .expect("first mutable get")
            .expect("mutable value");
        assert_eq!(first.seq, 7);
        assert_eq!(early_refresh_calls.load(Ordering::Relaxed), 0);

        // Add a second persistent node after the initial put. A refreshing
        // get should copy the exact signed record to this newly discovered
        // closest node, matching HyperDHT's mutableGet({ refresh }).
        let mut replica_config = peer_config();
        replica_config.dht.ephemeral = Some(false);
        let (_replica_task, replica, _replica_events) =
            spawn(&runtime, replica_config).await.expect("replica");
        tokio::time::timeout(Duration::from_secs(5), replica.bootstrapped())
            .await
            .expect("replica bootstrap timeout")
            .expect("replica bootstrap");
        let replica_port = replica.local_port().await.expect("replica port");
        bootstrap
            .dht
            .ping("127.0.0.1", replica_port)
            .await
            .expect("bootstrap learns replica");
        assert_eq!(
            replica
                .persistent_stats()
                .await
                .expect("replica stats")
                .mutables,
            0
        );

        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls_cb = Arc::clone(&refresh_calls);
        let refreshed = client
            .mutable_get_with_options(
                &public_key,
                MutableGetOptions {
                    seq: 0,
                    latest: true,
                    refresh: Some(Arc::new(move |result| {
                        refresh_calls_cb.fetch_add(1, Ordering::Relaxed);
                        result.seq == 7
                    })),
                },
            )
            .await
            .expect("refreshing mutable get")
            .expect("mutable value");
        assert_eq!(refreshed.seq, 7);
        assert_eq!(refreshed.value, b"externally-signed");
        assert_eq!(refresh_calls.load(Ordering::Relaxed), 1);

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if replica
                    .persistent_stats()
                    .await
                    .expect("replica stats")
                    .mutables
                    == 1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("refresh should replicate mutable record");

        replica.destroy().await.expect("replica destroy");
        client.destroy().await.expect("client destroy");
        bootstrap.destroy().await.expect("bootstrap destroy");
    }

    fn make_server_handshake(
        mode: u64,
        peer_address: Option<Ipv4Peer>,
    ) -> (ServerConfig, HandshakeMessage) {
        let server = KeyPair::from_seed([0x61; 32]);
        let client = KeyPair::from_seed([0x62; 32]);
        let mut initiator = NoiseWrap::new_initiator(client.to_noise_keypair(), server.public_key);
        let payload = NoisePayload {
            version: 1,
            error: 0,
            firewall: FIREWALL_OPEN,
            holepunch: None,
            addresses4: vec![],
            addresses6: vec![],
            udx: Some(UdxInfo {
                version: 1,
                reusable_socket: true,
                id: 7,
                seq: 0,
            }),
            secret_stream: Some(SecretStreamInfo { version: 1 }),
            relay_through: None,
            relay_addresses: None,
        };
        let noise = initiator.send(&payload).expect("initiator noise message");
        (
            ServerConfig::new(server, FIREWALL_OPEN),
            HandshakeMessage {
                mode,
                noise,
                peer_address,
                relay_address: None,
            },
        )
    }

    fn finish_test_server_handshake(
        config: &ServerConfig,
        msg: &HandshakeMessage,
        from: &Ipv4Peer,
        peer_address: Option<&Ipv4Peer>,
    ) -> Vec<u8> {
        let handshake = begin_server_handshake(&config.key_pair, msg, from, peer_address)
            .expect("begin server handshake");
        let reply_payload = NoisePayload {
            version: 1,
            error: handshake.protocol_error(),
            firewall: config.firewall,
            holepunch: None,
            addresses4: vec![],
            addresses6: vec![],
            udx: Some(UdxInfo {
                version: 1,
                reusable_socket: config.reusable_socket,
                id: u64::from(handshake.local_stream_id()),
                seq: 0,
            }),
            secret_stream: Some(SecretStreamInfo { version: 1 }),
            relay_through: None,
            relay_addresses: None,
        };
        handshake
            .finish(&reply_payload)
            .expect("finish server handshake")
            .0
    }

    #[test]
    fn low_level_server_direct_handshake_matches_hyperdht_reply_shape() {
        let (config, msg) = make_server_handshake(crate::hyperdht_messages::MODE_FROM_CLIENT, None);
        let from = Ipv4Peer {
            host: "203.0.113.10".into(),
            port: 4000,
        };
        let encoded = finish_test_server_handshake(&config, &msg, &from, None);
        let reply = crate::hyperdht_messages::decode_handshake_from_bytes(&encoded)
            .expect("decode direct reply");
        assert_eq!(reply.mode, crate::hyperdht_messages::MODE_REPLY);
        assert_eq!(reply.peer_address, None);
    }

    #[test]
    fn low_level_server_relayed_handshake_matches_hyperdht_reply_shape() {
        let client_address = Ipv4Peer {
            host: "198.51.100.20".into(),
            port: 5000,
        };
        let (config, msg) = make_server_handshake(
            crate::hyperdht_messages::MODE_FROM_RELAY,
            Some(client_address.clone()),
        );
        let relay = Ipv4Peer {
            host: "203.0.113.30".into(),
            port: 6000,
        };
        let encoded = finish_test_server_handshake(&config, &msg, &relay, Some(&client_address));
        let reply = crate::hyperdht_messages::decode_handshake_from_bytes(&encoded)
            .expect("decode relayed reply");
        assert_eq!(reply.mode, crate::hyperdht_messages::MODE_FROM_SERVER);
        assert_eq!(reply.peer_address, Some(client_address));
    }

    #[test]
    fn server_handshake_reply_route_matches_hyperdht_relay_chain() {
        let from = Ipv4Peer {
            host: "203.0.113.40".into(),
            port: 7000,
        };
        let second_relay = Ipv4Peer {
            host: "198.51.100.50".into(),
            port: 8000,
        };

        assert_eq!(
            server_handshake_reply_route(crate::hyperdht_messages::MODE_FROM_CLIENT, &from, None,),
            ServerHandshakeReplyRoute::Reply
        );
        assert_eq!(
            server_handshake_reply_route(crate::hyperdht_messages::MODE_FROM_RELAY, &from, None,),
            ServerHandshakeReplyRoute::Relay(from.clone())
        );
        assert_eq!(
            server_handshake_reply_route(
                crate::hyperdht_messages::MODE_FROM_SECOND_RELAY,
                &from,
                Some(&second_relay),
            ),
            ServerHandshakeReplyRoute::Relay(second_relay)
        );
        assert_eq!(
            server_handshake_reply_route(
                crate::hyperdht_messages::MODE_FROM_SECOND_RELAY,
                &from,
                None,
            ),
            ServerHandshakeReplyRoute::Silent
        );
    }

    #[test]
    fn hyperdht_error_display() {
        let e = HyperDhtError::Destroyed;
        assert!(e.to_string().contains("destroyed"));
        let e2 = HyperDhtError::InvalidSignature;
        assert!(e2.to_string().contains("signature"));
    }

    #[test]
    fn keypair_debug_hides_secret() {
        let kp = KeyPair::from_seed([0x42u8; 32]);
        let dbg = format!("{kp:?}");
        assert!(dbg.contains("KeyPair"));
        assert!(!dbg.contains("secret_key"));
    }

    #[tokio::test]
    async fn spawn_and_destroy() {
        let runtime = libudx::UdxRuntime::new().expect("runtime");
        let config = HyperDhtConfig {
            dht: DhtConfig {
                bootstrap: vec![],
                port: 0,
                ..DhtConfig::default()
            },
            persistent: PersistentConfig::default(),
            ..HyperDhtConfig::default()
        };
        let (join, handle, _server_rx) = spawn(&runtime, config).await.expect("spawn");
        handle.destroy().await.expect("destroy");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), join).await;
    }

    #[tokio::test]
    async fn duplicate_server_identity_is_rejected_until_unregistered() {
        let runtime = libudx::UdxRuntime::new().expect("runtime");
        let (join, handle, _server_rx) = spawn(&runtime, HyperDhtConfig::isolated())
            .await
            .expect("spawn");
        let target = [0x5au8; 32];

        handle
            .try_register_server(&target)
            .expect("first registration");
        let err = handle
            .try_register_server(&target)
            .expect_err("duplicate registration must fail");
        assert!(matches!(err, HyperDhtError::KeyPairAlreadyUsed));
        assert_eq!(err.code(), "KEYPAIR_ALREADY_USED");

        handle.unregister_server(&target);
        handle
            .try_register_server(&target)
            .expect("identity reusable after unregister");
        handle.unregister_server(&target);
        handle.destroy().await.expect("destroy");
        join.await.expect("join").expect("dht join");
    }

    #[tokio::test]
    async fn wire_stats_starts_at_zero_and_is_addressable() {
        let runtime = libudx::UdxRuntime::new().expect("runtime");
        let config = HyperDhtConfig {
            dht: DhtConfig {
                bootstrap: vec![],
                port: 0,
                ..DhtConfig::default()
            },
            persistent: PersistentConfig::default(),
            ..HyperDhtConfig::default()
        };
        let (join, handle, _rx) = spawn(&runtime, config).await.expect("spawn");
        let (sent, received) = handle.wire_stats();
        assert_eq!(sent, 0, "no traffic yet");
        assert_eq!(received, 0);
        // Counters are shared via Arc — incrementing through `wire_counters()`
        // must be visible via `wire_stats()`.
        let counters = handle.wire_counters();
        counters
            .bytes_sent
            .fetch_add(123, std::sync::atomic::Ordering::Relaxed);
        counters
            .bytes_received
            .fetch_add(456, std::sync::atomic::Ordering::Relaxed);
        let (sent, received) = handle.wire_stats();
        assert_eq!(sent, 123);
        assert_eq!(received, 456);
        handle.destroy().await.expect("destroy");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), join).await;
    }

    #[test]
    fn next_stream_id_is_unique() {
        let a = next_stream_id().expect("stream id");
        let b = next_stream_id().expect("stream id");
        let c = next_stream_id().expect("stream id");
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_ne!(a, c);
    }

    #[test]
    fn stream_id_allocator_never_wraps_into_live_id_space() {
        let counter = AtomicU64::new(u64::from(u32::MAX));
        assert_eq!(next_stream_id_from(&counter).unwrap(), u32::MAX);
        let exhausted = next_stream_id_from(&counter).unwrap_err();
        assert!(matches!(exhausted, HyperDhtError::StreamEstablishment(_)));
    }

    #[tokio::test]
    async fn establish_stream_missing_udx_info() {
        let runtime = libudx::UdxRuntime::new().expect("runtime");
        let nw_result = NoiseWrapResult {
            lan: None,
            remote_public_key: [0xAA; 32],
            tx: [1; 32],
            rx: [2; 32],
            handshake_hash: [3; 64],
            holepunch_secret: [4; 32],
            is_initiator: true,
        };
        let result = ConnectResult {
            remote_public_key: [0xAA; 32],
            server_address: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: 9999,
            },
            client_address: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: 8888,
            },
            is_relayed: false,
            noise: nw_result,
            local_stream_id: 1,
            remote_udx: None,
            udx_socket: None,
        };
        let err = establish_stream(&result, &runtime).await.unwrap_err();
        assert!(matches!(err, HyperDhtError::StreamEstablishment(_)));
    }

    #[tokio::test]
    async fn establish_stream_bad_address() {
        let runtime = libudx::UdxRuntime::new().expect("runtime");
        let nw_result = NoiseWrapResult {
            lan: None,
            remote_public_key: [0xBB; 32],
            tx: [1; 32],
            rx: [2; 32],
            handshake_hash: [3; 64],
            holepunch_secret: [4; 32],
            is_initiator: true,
        };
        let result = ConnectResult {
            remote_public_key: [0xBB; 32],
            server_address: Ipv4Peer {
                host: "not-an-ip".into(),
                port: 9999,
            },
            client_address: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: 8888,
            },
            is_relayed: false,
            noise: nw_result,
            local_stream_id: next_stream_id().expect("stream id"),
            remote_udx: Some(UdxInfo {
                version: 1,
                reusable_socket: true,
                id: 42,
                seq: 0,
            }),
            udx_socket: None,
        };
        let err = establish_stream(&result, &runtime).await.unwrap_err();
        assert!(matches!(err, HyperDhtError::StreamEstablishment(_)));
    }

    #[tokio::test]
    async fn establish_stream_remote_id_overflow() {
        let runtime = libudx::UdxRuntime::new().expect("runtime");
        let nw_result = NoiseWrapResult {
            lan: None,
            remote_public_key: [0xCC; 32],
            tx: [1; 32],
            rx: [2; 32],
            handshake_hash: [3; 64],
            holepunch_secret: [4; 32],
            is_initiator: true,
        };
        let result = ConnectResult {
            remote_public_key: [0xCC; 32],
            server_address: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: 9999,
            },
            client_address: Ipv4Peer {
                host: "127.0.0.1".into(),
                port: 8888,
            },
            is_relayed: false,
            noise: nw_result,
            local_stream_id: next_stream_id().expect("stream id"),
            remote_udx: Some(UdxInfo {
                version: 1,
                reusable_socket: true,
                id: u64::from(u32::MAX) + 1,
                seq: 0,
            }),
            udx_socket: None,
        };
        let err = establish_stream(&result, &runtime).await.unwrap_err();
        assert!(matches!(err, HyperDhtError::StreamEstablishment(_)));
    }

    #[test]
    fn default_bootstrap_has_three_nodes() {
        assert_eq!(DEFAULT_BOOTSTRAP.len(), 3);
        for entry in &DEFAULT_BOOTSTRAP {
            assert!(entry.contains('@'), "missing @ in {entry}");
            assert!(entry.ends_with(":49737"), "wrong port in {entry}");
        }
    }

    #[test]
    fn with_public_bootstrap_populates_nodes() {
        let cfg = HyperDhtConfig::with_public_bootstrap();
        assert_eq!(cfg.dht.bootstrap.len(), 3);
        assert_eq!(cfg.dht.bootstrap[0], DEFAULT_BOOTSTRAP[0]);
        assert_eq!(cfg.dht.bootstrap[1], DEFAULT_BOOTSTRAP[1]);
        assert_eq!(cfg.dht.bootstrap[2], DEFAULT_BOOTSTRAP[2]);
        assert_eq!(cfg.dht.port, 49_737);
        assert!(cfg.dht.firewalled);
    }

    #[test]
    fn remote_protocol_errors_preserve_wire_meaning() {
        assert!(matches!(
            remote_protocol_error(ERROR_ABORTED),
            HyperDhtError::RemoteAborted
        ));
        assert_eq!(HyperDhtError::RemoteAborted.code(), "REMOTE_ABORTED");
        assert_eq!(HyperDhtError::HolepunchAborted.code(), "HOLEPUNCH_ABORTED");
        assert_eq!(
            HyperDhtError::RemoteVersionMismatch.code(),
            "SERVER_INCOMPATIBLE"
        );
        assert!(matches!(
            remote_protocol_error(ERROR_VERSION_MISMATCH),
            HyperDhtError::RemoteVersionMismatch
        ));
        assert!(matches!(
            remote_protocol_error(ERROR_TRY_LATER),
            HyperDhtError::RemoteTryLater
        ));
        assert!(matches!(
            remote_protocol_error(99),
            HyperDhtError::RemoteProtocolError(99)
        ));
    }

    #[test]
    fn try_later_is_only_retryable_for_final_punch_with_relay() {
        assert_eq!(
            classify_holepunch_reply(ERROR_NONE, false, false).unwrap(),
            HolepunchReplyDisposition::Continue
        );
        assert!(matches!(
            classify_holepunch_reply(ERROR_TRY_LATER, false, true),
            Err(HyperDhtError::RemoteAborted)
        ));
        assert!(matches!(
            classify_holepunch_reply(ERROR_TRY_LATER, true, false),
            Err(HyperDhtError::RemoteAborted)
        ));
        assert_eq!(
            classify_holepunch_reply(ERROR_TRY_LATER, true, true).unwrap(),
            HolepunchReplyDisposition::TryLater
        );
        assert!(matches!(
            classify_holepunch_reply(ERROR_ABORTED, true, true),
            Err(HyperDhtError::RemoteAborted)
        ));
    }

    #[test]
    fn finalized_connect_route_race_finishes_after_launched_requests_drain() {
        assert!(connect_routes_exhausted(true, 0, 3, 5));
        assert!(!connect_routes_exhausted(true, 1, 3, 5));
        assert!(!connect_routes_exhausted(false, 0, 3, 5));
        assert!(connect_routes_exhausted(false, 0, 5, 5));
    }

    #[test]
    fn holepunch_failure_survives_late_forwarder_timeout() {
        let mut error = HyperDhtError::HolepunchAborted;
        let mut ready = std::collections::VecDeque::new();
        collect_connect_route_result(
            Ok((
                Ipv4Peer {
                    host: "127.0.0.1".into(),
                    port: 1234,
                },
                Err(HyperDhtError::Dht(DhtError::RequestFailed(
                    "timeout".into(),
                ))),
            )),
            &mut ready,
            &mut error,
        );
        assert!(
            matches!(error, HyperDhtError::HolepunchAborted),
            "late route erased traversal failure: {error}"
        );
        assert!(ready.is_empty());
    }

    #[test]
    fn holepunch_failure_does_not_hide_shutdown_or_rejection() {
        let mut error = HyperDhtError::HolepunchFailed;
        remember_connect_error(&mut error, HyperDhtError::Destroyed);
        assert!(matches!(error, HyperDhtError::Destroyed));
        error = HyperDhtError::HolepunchFailed;
        remember_connect_error(&mut error, HyperDhtError::FirewallRejected);
        assert!(matches!(error, HyperDhtError::FirewallRejected));
    }

    #[test]
    fn direct_connect_when_not_relayed() {
        assert!(should_direct_connect(false, FIREWALL_RANDOM, true, false));
    }

    #[test]
    fn direct_connect_when_firewall_open() {
        assert!(should_direct_connect(true, FIREWALL_OPEN, true, false));
    }

    #[test]
    fn direct_connect_when_not_holepunchable() {
        assert!(should_direct_connect(true, FIREWALL_RANDOM, false, false));
    }

    #[test]
    fn same_host_does_not_suppress_holepunch() {
        assert!(!should_direct_connect(true, FIREWALL_RANDOM, true, true));
    }

    #[test]
    fn holepunch_when_relayed_firewalled_holepunchable_different_host() {
        assert!(!should_direct_connect(true, FIREWALL_RANDOM, true, false));
        assert!(!should_direct_connect(
            true,
            FIREWALL_CONSISTENT,
            true,
            false
        ));
        assert!(!should_direct_connect(true, FIREWALL_UNKNOWN, true, false));
    }

    #[test]
    fn direct_connect_all_conditions_false_except_one() {
        assert!(should_direct_connect(false, FIREWALL_RANDOM, true, false));
        assert!(should_direct_connect(true, FIREWALL_OPEN, true, false));
        assert!(should_direct_connect(true, FIREWALL_RANDOM, false, false));
        assert!(!should_direct_connect(true, FIREWALL_RANDOM, true, true));
    }

    // ── Scenario-matrix topology tests ───────────────────────────────────
    //
    // These map to the user-defined topology matrix:
    //   T1: both open
    //   T2: sender firewalled, receiver open
    //   T3: sender open, receiver firewalled
    //   T4: both firewalled, same network
    //   T5: both firewalled, different networks
    //   T6: one behind CGNAT
    //
    // For each topology we test the connection decision from the
    // *connector's* perspective (the one calling should_direct_connect).

    #[test]
    fn topology_both_open() {
        // T1: Neither side relayed, both FIREWALL_OPEN → direct connect
        assert!(should_direct_connect(false, FIREWALL_OPEN, true, false));
    }

    #[test]
    fn topology_sender_firewalled_receiver_open() {
        // T2: Sender is firewalled, discovered receiver via relay (relayed=true).
        // Receiver is FIREWALL_OPEN → direct connect (firewall==OPEN branch).
        assert!(should_direct_connect(true, FIREWALL_OPEN, true, false));
    }

    #[test]
    fn topology_sender_open_receiver_firewalled() {
        // T3: Sender is open. Found receiver via relay (relayed=true).
        // Receiver is firewalled (CONSISTENT), holepunchable → holepunch.
        assert!(!should_direct_connect(
            true,
            FIREWALL_CONSISTENT,
            true,
            false
        ));
        // If receiver is NOT holepunchable → direct connect (fallback).
        assert!(should_direct_connect(
            true,
            FIREWALL_CONSISTENT,
            false,
            false
        ));
    }

    #[test]
    fn topology_both_firewalled_same_network() {
        // T4: Both firewalled, same network (same_host=true).
        // Same-host only enables a separately verified LAN race. The ordinary
        // decision must keep the holepunch fallback alive.
        assert!(!should_direct_connect(true, FIREWALL_RANDOM, true, true));
        assert!(!should_direct_connect(
            true,
            FIREWALL_CONSISTENT,
            true,
            true
        ));
    }

    #[test]
    fn lan_candidates_match_bogon_reserved_filter() {
        assert!(usable_lan_address(&Ipv4Peer {
            host: "127.0.0.1".into(),
            port: 1
        }));
        assert!(usable_lan_address(&Ipv4Peer {
            host: "169.254.10.20".into(),
            port: 1
        }));
        assert!(usable_lan_address(&Ipv4Peer {
            host: "100.64.1.2".into(),
            port: 1
        }));
        assert!(!usable_lan_address(&Ipv4Peer {
            host: "0.0.0.0".into(),
            port: 1
        }));
        assert!(!usable_lan_address(&Ipv4Peer {
            host: "203.0.113.1".into(),
            port: 1
        }));
        assert!(usable_lan_address(&Ipv4Peer {
            host: "192.168.1.8".into(),
            port: 1
        }));
    }

    #[test]
    fn public_address_selection_matches_bogon_is_bogon() {
        for host in [
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.168.1.1",
            "0.1.2.3",
            "192.0.0.9",
            "192.0.2.1",
            "198.18.1.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(is_addr_private(host), "expected bogon: {host}");
        }
        assert!(!is_addr_private("1.1.1.1"));
        assert!(!is_addr_private("8.8.8.8"));
    }

    #[test]
    fn topology_both_firewalled_different_networks() {
        // T5: Both firewalled, different networks.
        // When holepunchable → holepunch attempt.
        assert!(!should_direct_connect(true, FIREWALL_RANDOM, true, false));
        assert!(!should_direct_connect(
            true,
            FIREWALL_CONSISTENT,
            true,
            false
        ));
        // When NOT holepunchable → direct connect fallback (no HP relay).
        assert!(should_direct_connect(true, FIREWALL_RANDOM, false, false));
        assert!(should_direct_connect(
            true,
            FIREWALL_CONSISTENT,
            false,
            false
        ));
    }

    #[test]
    fn topology_one_behind_cgnat() {
        // T6: CGNAT peer is FIREWALL_RANDOM and holepunchable.
        // Non-CGNAT peer connects via relay → holepunch.
        assert!(!should_direct_connect(true, FIREWALL_RANDOM, true, false));
        // CGNAT peer with no holepunch support → direct connect fallback.
        assert!(should_direct_connect(true, FIREWALL_RANDOM, false, false));
    }

    #[test]
    fn announcer_relays_match_hyperdht_open_and_firewalled_ordering() {
        let own = Ipv4Peer {
            host: "203.0.113.10".into(),
            port: 49737,
        };
        let a = Ipv4Peer {
            host: "203.0.113.11".into(),
            port: 49737,
        };
        let b = Ipv4Peer {
            host: "203.0.113.12".into(),
            port: 49737,
        };
        let c = Ipv4Peer {
            host: "203.0.113.13".into(),
            port: 49737,
        };

        assert_eq!(
            announcer_relay_addresses(
                FIREWALL_OPEN,
                Some(own.clone()),
                &[a.clone(), b.clone(), c.clone()],
            ),
            vec![own, a.clone(), b.clone()]
        );
        assert_eq!(
            announcer_relay_addresses(
                FIREWALL_CONSISTENT,
                None,
                &[a.clone(), b.clone(), c.clone()]
            ),
            vec![a, b, c]
        );
    }

    #[test]
    fn high_level_announcer_cycles_relays_and_marks_removed_generation() {
        let relay = |host: &str| RelayInfo {
            relay_address: Ipv4Peer {
                host: host.into(),
                port: 49_737,
            },
            peer_address: Ipv4Peer {
                host: "198.51.100.1".into(),
                port: 40_000,
            },
        };
        let snapshot = |relays: Vec<RelayInfo>| ServerAnnounceSnapshot {
            result: AnnounceResult {
                closest_nodes: relays
                    .iter()
                    .map(|relay| relay.relay_address.clone())
                    .collect(),
                lookup_results: Vec::new(),
            },
            relay_addresses: relays
                .iter()
                .map(|relay| relay.relay_address.clone())
                .collect(),
            relays,
        };

        let mut announcer = HighLevelServerAnnouncer::default();
        assert!(
            announcer
                .update(snapshot(vec![relay("10.0.0.1")]))
                .is_empty()
        );

        let removed = announcer.update(snapshot(vec![relay("10.0.0.2")]));
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].host, "10.0.0.1");
        assert!(announcer.is_relay(&Ipv4Peer {
            host: "10.0.0.1".into(),
            port: 49_737,
        }));

        let _ = announcer.update(snapshot(vec![relay("10.0.0.3")]));
        let _ = announcer.update(snapshot(vec![relay("10.0.0.4")]));
        assert!(!announcer.is_relay(&Ipv4Peer {
            host: "10.0.0.1".into(),
            port: 49_737,
        }));
    }

    #[tokio::test]
    async fn current_relay_addresses_starts_empty() {
        use libudx::UdxRuntime;

        let runtime = UdxRuntime::new().expect("runtime");
        let cfg = HyperDhtConfig {
            dht: crate::rpc::DhtConfig {
                bootstrap: vec![],
                ephemeral: Some(true),
                ..crate::rpc::DhtConfig::default()
            },
            ..HyperDhtConfig::default()
        };
        let (_task, handle, _rx) = spawn(&runtime, cfg).await.expect("spawn");

        assert!(
            handle.current_relay_addresses().is_empty(),
            "current_relay_addresses should be empty before any announce()"
        );

        let _ = handle.destroy().await;
    }

    #[tokio::test]
    async fn current_relay_addresses_is_shared_across_clones() {
        use libudx::UdxRuntime;

        let runtime = UdxRuntime::new().expect("runtime");
        let cfg = HyperDhtConfig {
            dht: crate::rpc::DhtConfig {
                bootstrap: vec![],
                ephemeral: Some(true),
                ..crate::rpc::DhtConfig::default()
            },
            ..HyperDhtConfig::default()
        };
        let (_task, handle, _rx) = spawn(&runtime, cfg).await.expect("spawn");

        let clone = handle.clone();

        {
            let mut guard = handle
                .current_relay_addresses
                .lock()
                .expect("lock current_relay_addresses");
            *guard = vec![Ipv4Peer {
                host: "1.2.3.4".to_string(),
                port: 49737,
            }];
        }

        let via_clone = clone.current_relay_addresses();
        assert_eq!(via_clone.len(), 1);
        assert_eq!(via_clone[0].host, "1.2.3.4");
        assert_eq!(via_clone[0].port, 49737);

        let _ = handle.destroy().await;
    }

    #[tokio::test]
    async fn server_engine_holepunch_sessions_are_id_keyed_and_peer_deduped() {
        let runtime = UdxRuntime::new().expect("runtime");
        let cfg = HyperDhtConfig {
            dht: crate::rpc::DhtConfig {
                bootstrap: vec![],
                ephemeral: Some(true),
                ..crate::rpc::DhtConfig::default()
            },
            ..HyperDhtConfig::default()
        };
        let (_task, handle, _rx) = spawn(&runtime, cfg).await.expect("spawn");
        let key_pair = KeyPair::from_seed([0x71; 32]);
        let mut engine = HyperDhtServerEngine::new(key_pair, &handle, &runtime);

        let secret = [0x55; 32];
        let noise = NoiseWrapResult {
            lan: None,
            is_initiator: false,
            remote_public_key: [0x22; 32],
            holepunch_secret: secret,
            handshake_hash: [0; 64],
            tx: [0; 32],
            rx: [0; 32],
        };
        assert_eq!(engine.register_holepunch_session(7, &noise), None);

        let payload = HolepunchPayload {
            error: ERROR_NONE,
            firewall: FIREWALL_CONSISTENT,
            round: 3,
            connected: false,
            punching: true,
            addresses: None,
            remote_address: None,
            token: None,
            remote_token: None,
        };
        let encrypted = SecurePayload::new(secret)
            .encrypt(&payload)
            .expect("encrypt request");
        let decoded = engine
            .decrypt_holepunch(7, &encrypted)
            .expect("decrypt request")
            .expect("known session");
        assert_eq!(decoded.round, 3);

        assert_eq!(engine.register_holepunch_session(9, &noise), Some(7));
        assert!(
            engine
                .decrypt_holepunch(7, &encrypted)
                .expect("old lookup")
                .is_none(),
            "replaced session id must be removed without scanning other peers"
        );

        let peer = Ipv4Peer {
            host: "198.51.100.9".into(),
            port: 49000,
        };
        let reply = engine
            .encode_holepunch_reply(
                9,
                crate::hyperdht_messages::MODE_FROM_RELAY,
                &peer,
                &payload,
            )
            .expect("encode reply")
            .expect("known session");
        let reply = crate::hyperdht_messages::decode_holepunch_msg_from_bytes(&reply)
            .expect("decode reply");
        assert_eq!(reply.mode, crate::hyperdht_messages::MODE_FROM_SERVER);
        assert_eq!(reply.id, 0);

        let _ = handle.destroy().await;
    }

    #[tokio::test]
    async fn server_engine_holepunch_sessions_are_capacity_bounded() {
        let runtime = UdxRuntime::new().expect("runtime");
        let cfg = HyperDhtConfig {
            dht: crate::rpc::DhtConfig {
                bootstrap: vec![],
                ephemeral: Some(true),
                ..crate::rpc::DhtConfig::default()
            },
            ..HyperDhtConfig::default()
        };
        let (_task, handle, _rx) = spawn(&runtime, cfg).await.expect("spawn");
        let key_pair = KeyPair::from_seed([0x72; 32]);
        let mut engine = HyperDhtServerEngine::new(key_pair, &handle, &runtime);

        for i in 0..=MAX_ACTIVE_SERVER_SESSIONS {
            let mut remote_public_key = [0u8; 32];
            remote_public_key[..8].copy_from_slice(&(i as u64).to_le_bytes());
            let noise = NoiseWrapResult {
                lan: None,
                is_initiator: false,
                remote_public_key,
                holepunch_secret: [0x55; 32],
                handshake_hash: [0; 64],
                tx: [0; 32],
                rx: [0; 32],
            };
            engine.register_holepunch_session(i as u64, &noise);
        }

        assert_eq!(engine.sessions.len(), MAX_ACTIVE_SERVER_SESSIONS);
        assert_eq!(engine.sessions_by_peer.len(), MAX_ACTIVE_SERVER_SESSIONS);
        assert!(!engine.sessions.contains_key(&0));
        assert!(
            engine
                .sessions
                .contains_key(&(MAX_ACTIVE_SERVER_SESSIONS as u64))
        );

        let _ = handle.destroy().await;
    }
}

#[cfg(test)]
mod passive_holepunch_helper_tests {
    use super::*;
    use crate::hyperdht_messages::{
        FIREWALL_CONSISTENT, FIREWALL_OPEN, decode_holepunch_msg_from_bytes,
    };
    use crate::messages::Ipv4Peer;
    use crate::secure_payload::SecurePayload;
    use libudx::UdxRuntime;
    use tokio::sync::mpsc;

    #[test]
    fn relayed_server_holepunch_reply_matches_hyperdht_shape() {
        let peer_addr = Ipv4Peer {
            host: "1.2.3.4".to_string(),
            port: 9876,
        };
        let relayed_bytes = encode_server_holepunch_reply(
            crate::hyperdht_messages::MODE_FROM_SERVER,
            0,
            &peer_addr,
            vec![1, 2, 3],
        )
        .expect("encode relayed reply");
        let relayed =
            decode_holepunch_msg_from_bytes(&relayed_bytes).expect("decode relayed reply");

        assert_eq!(relayed.mode, crate::hyperdht_messages::MODE_FROM_SERVER);
        assert_eq!(relayed.id, 0);
        assert_eq!(relayed.payload, vec![1, 2, 3]);
        assert_eq!(relayed.peer_address, Some(peer_addr));
    }

    #[tokio::test]
    async fn passive_holepunch_helper_roundtrip() {
        let holepunch_secret: [u8; 32] = [7u8; 32];

        let incoming_hp = HolepunchPayload {
            error: 0,
            firewall: FIREWALL_CONSISTENT,
            round: 0,
            connected: false,
            punching: true,
            addresses: Some(vec![Ipv4Peer {
                host: "10.0.0.1".to_string(),
                port: 5000,
            }]),
            remote_address: None,
            token: Some([0x42u8; 32]),
            remote_token: None,
        };

        let sp_sender = SecurePayload::new(holepunch_secret);
        let incoming_payload = sp_sender.encrypt(&incoming_hp).expect("encrypt incoming");

        let pool = SocketPool::new("0.0.0.0".to_string());
        let runtime = UdxRuntime::new().expect("UdxRuntime");
        let peer_addr = Ipv4Peer {
            host: "1.2.3.4".to_string(),
            port: 9876,
        };

        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let result = build_passive_holepunch_reply(
            FIREWALL_OPEN,
            &pool,
            &runtime,
            &peer_addr,
            holepunch_secret,
            &incoming_payload,
            0,
            event_tx,
            None,
        )
        .await
        .expect("build_passive_holepunch_reply should succeed");

        assert!(
            result.remote_hp.punching,
            "remote_hp.punching should be true"
        );
        assert_eq!(
            result.remote_hp.token,
            Some([0x42u8; 32]),
            "remote_hp.token should be present"
        );

        let decoded_msg =
            decode_holepunch_msg_from_bytes(&result.reply_bytes).expect("decode reply_bytes");

        let decoded_hp = result
            .payload
            .decrypt(&decoded_msg.payload)
            .expect("decrypt reply payload");

        assert!(
            !decoded_hp.connected,
            "decoded_hp.connected should be false"
        );
        assert!(decoded_hp.punching, "decoded_hp.punching should be true");
        assert_eq!(
            decoded_hp.remote_token,
            Some([0x42u8; 32]),
            "remote_token should be echoed in reply"
        );
        assert_eq!(
            decoded_hp.remote_address, None,
            "server replies must encode remoteAddress: null"
        );

        assert!(
            result.puncher.primary_socket().is_some(),
            "puncher should have a primary socket"
        );
    }
}

#[cfg(test)]
mod local_mask_selection_tests {
    use super::*;

    fn address(host: &str) -> Ipv4Peer {
        Ipv4Peer {
            host: host.into(),
            port: 4242,
        }
    }

    fn interface(host: &str, mask: &str) -> libudx::NetworkInterface {
        libudx::NetworkInterface {
            name: "owned-mask-fixture".into(),
            address: host.parse().unwrap(),
            netmask: mask.parse().unwrap(),
            family: libudx::IpFamily::Ipv4,
            internal: false,
            index: Some(7),
        }
    }

    #[test]
    fn prefix_only_change_updates_network_fingerprint_and_lan_candidate() {
        let wider = vec![interface("192.168.8.10", "255.255.255.0")];
        let narrower = vec![interface("192.168.8.10", "255.255.255.128")];
        let advertised = [address("192.168.8.200"), address("192.168.8.20")];
        let (wider_candidate, wider_evidence) =
            mask_ranked_local_candidate(&advertised, &wider).unwrap();
        let (narrower_candidate, narrower_evidence) =
            mask_ranked_local_candidate(&advertised, &narrower).unwrap();
        assert_eq!(wider_candidate, advertised[0]);
        assert_eq!(wider_evidence.unwrap().prefix_len, 24);
        assert_eq!(narrower_candidate, advertised[1]);
        assert_eq!(narrower_evidence.unwrap().prefix_len, 25);
        assert_ne!(
            local_network_fingerprint(wider),
            local_network_fingerprint(narrower)
        );
    }

    #[test]
    fn fingerprint_ignores_loopback_and_enumeration_order_but_tracks_ipv6_prefixes() {
        let ipv4 = interface("192.168.8.10", "255.255.255.0");
        let ipv6 = libudx::NetworkInterface {
            name: "owned-ipv6-fixture".into(),
            address: "fd00:1::10".parse().unwrap(),
            netmask: "ffff:ffff:ffff:ffff::".parse().unwrap(),
            family: libudx::IpFamily::Ipv6,
            internal: false,
            index: Some(8),
        };
        let loopback = libudx::NetworkInterface {
            name: "owned-loopback-fixture".into(),
            internal: true,
            ..interface("127.0.0.1", "255.0.0.0")
        };
        let before = local_network_fingerprint(vec![ipv4.clone(), ipv6.clone()]);
        assert_eq!(
            before,
            local_network_fingerprint(vec![loopback, ipv6.clone(), ipv4.clone()])
        );
        let narrower = libudx::NetworkInterface {
            netmask: "ffff:ffff:ffff:ffff:8000::".parse().unwrap(),
            ..ipv6
        };
        assert_ne!(before, local_network_fingerprint(vec![ipv4, narrower]));
    }

    #[tokio::test]
    async fn duplicate_interface_rows_do_not_refresh_unchanged_topology() {
        let a = interface("192.168.8.10", "255.255.255.0");
        let b = libudx::NetworkInterface { name: "owned-second-fixture".into(),
            ..interface("192.168.9.10", "255.255.255.0") };
        let mut previous = Some(local_network_fingerprint(vec![a.clone(), b.clone()]));
        let duplicate = Some(local_network_fingerprint(vec![b.clone(), a.clone(), b.clone(), a.clone()]));
        refresh_network_fingerprint(&mut previous, duplicate, async {
            panic!("duplicate observations must not reannounce unchanged topology")
        }).await.unwrap();
        let narrower = libudx::NetworkInterface {
            netmask: "255.255.255.128".parse().unwrap(), ..a
        };
        let changed = Some(local_network_fingerprint(vec![narrower.clone(), b.clone(), narrower]));
        let mut refreshes = 0;
        refresh_network_fingerprint(&mut previous, changed.clone(), async {
            refreshes += 1;
            Ok(2)
        }).await.unwrap();
        assert_eq!(refreshes, 1);
        refresh_network_fingerprint(&mut previous, changed, async {
            panic!("unchanged new prefix must not refresh again")
        }).await.unwrap();
    }

    #[test]
    fn actual_non_octet_mask_selects_the_authenticated_endpoint_and_exact_evidence() {
        let (selected, evidence) = mask_ranked_local_candidate(
            &[address("10.1.2.3"), address("10.1.200.4")],
            &[interface("10.1.128.1", "255.255.128.0")],
        )
        .unwrap();
        assert_eq!(selected, address("10.1.200.4"));
        let evidence = evidence.expect("actual interface mask evidence");
        assert_eq!(evidence.endpoint, "10.1.200.4:4242".parse().unwrap());
        assert_eq!(
            evidence.local_address,
            "10.1.128.1".parse::<std::net::Ipv4Addr>().unwrap()
        );
        assert_eq!(
            evidence.netmask,
            "255.255.128.0".parse::<std::net::Ipv4Addr>().unwrap()
        );
        assert_eq!(evidence.prefix_len, 17);
        assert_eq!(evidence.interface_index, Some(7));
    }

    #[test]
    fn already_observed_fallback_matches_the_second_ranked_address_and_exact_port() {
        let first = address("192.168.8.20");
        let second = address("192.168.9.20");
        let candidates = mask_ranked_local_candidates(
            &[first.clone(), second.clone(), first.clone()],
            &[
                interface("192.168.8.10", "255.255.255.128"),
                interface("192.168.9.10", "255.255.255.0"),
            ],
        );
        assert_eq!(
            candidates
                .iter()
                .map(|(address, _)| address)
                .collect::<Vec<_>>(),
            [&first, &second]
        );
        let observed = observed_local_candidate(&candidates, &second).unwrap();
        assert_eq!(observed.endpoint, "192.168.9.20:4242".parse().unwrap());
        assert_eq!(
            observed.local_address,
            std::net::Ipv4Addr::new(192, 168, 9, 10)
        );
        assert_eq!(observed.prefix_len, 24);
        assert!(
            observed_local_candidate(
                &candidates,
                &Ipv4Peer {
                    port: 4243,
                    ..second
                }
            )
            .is_none()
        );
    }

    #[test]
    fn missing_mask_evidence_retains_first_usable_fallback_without_locality_claim() {
        let advertised = [address("192.168.8.2"), address("192.168.8.3")];
        let (fallback, evidence) = mask_ranked_local_candidate(&advertised, &[]).unwrap();
        assert_eq!(fallback, advertised[0]);
        assert!(evidence.is_none());
        let (fallback, evidence) =
            mask_ranked_local_candidate(&advertised, &[interface("192.168.9.1", "255.255.255.0")])
                .unwrap();
        assert_eq!(fallback, advertised[0]);
        assert!(evidence.is_none());
        assert!(
            mask_ranked_local_candidate(
                &[address("192.0.2.4")],
                &[interface("192.0.2.3", "255.255.255.0")],
            )
            .is_none()
        );
    }
}
