use thiserror::Error;

/// Errors from the Hyperswarm layer.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SwarmError {
    /// Error from the HyperDHT layer.
    #[error("DHT error: {0}")]
    Dht(#[from] peeroxide_dht::hyperdht::HyperDhtError),

    /// Error from the DHT RPC transport.
    #[error("DHT RPC error: {0}")]
    DhtRpc(#[from] peeroxide_dht::rpc::DhtError),

    /// Error from the UDX transport layer.
    #[error("UDX error: {0}")]
    Udx(#[from] libudx::UdxError),

    /// An explicitly supplied runtime differs from the supplied live DHT runtime.
    #[error("supplied DHT does not share the explicitly selected runtime")]
    RuntimeMismatch,

    /// The swarm has been destroyed and can no longer process commands.
    #[error("swarm destroyed")]
    Destroyed,

    /// Join options disabled both client and server discovery.
    #[error("cannot join with neither client nor server enabled")]
    InvalidJoinOptions,

    /// The ephemeral, already authenticated local route hint is invalid/expired.
    #[error("invalid or expired local peer hint")]
    InvalidLocalPeerHint,
    /// Exact real local network notice has not been processed by this actor,
    /// or a newer one already superseded it.
    #[error("local hint network notice differs from actor generation {observed}")]
    LocalHintNetworkMismatch {
        /// Last actual local network notification processed by this swarm actor.
        observed: u64,
    },

    /// The exact local route setup owner has unresolved cleanup.
    #[error("original local peer setup cleanup unresolved")]
    LocalPeerCleanupUnresolved,

    /// The referenced discovery session has already been closed.
    #[error("discovery session closed")]
    DiscoverySessionClosed,

    /// An internal channel was closed unexpectedly.
    #[error("channel closed")]
    ChannelClosed,
}
