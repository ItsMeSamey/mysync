use std::time::Instant;

use peeroxide_dht::messages::Ipv4Peer;

const PROVEN_THRESHOLD_SECS: u64 = 15;

/// Peer connection priority level, matching Node.js Hyperswarm semantics.
///
/// Selection logic in [`PeerInfo::get_priority`]:
/// - stale (`tried && !proven`) or 4+ attempts → VeryLow
/// - 3 attempts → Low
/// - 2 attempts → High
/// - 1 attempt → VeryHigh
/// - 0 attempts → Normal
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum Priority {
    /// Lowest priority (4+ failed attempts).
    VeryLow = 0,
    /// Low priority (exactly 3 attempts for a non-stale peer).
    Low = 1,
    /// Default priority (no attempts yet).
    Normal = 2,
    /// High priority (exactly 2 attempts for a non-stale peer).
    High = 3,
    /// Highest priority (exactly 1 attempt for a non-stale peer).
    VeryHigh = 4,
}

/// Per-peer metadata tracking connection attempts, priority, and topic associations.
///
/// Modelled after `lib/peer-info.js` in the Node.js Hyperswarm.
#[derive(Clone)]
#[non_exhaustive]
pub struct PeerInfo {
    /// The peer's Ed25519 public key.
    pub public_key: [u8; 32],
    /// Relay addresses learned from DHT discovery.
    pub relay_addresses: Vec<Ipv4Peer>,
    /// Whether this peer should be retried after disconnect/failure.
    pub reconnecting: bool,
    /// Whether this peer has ever completed a successful connection.
    pub proven: bool,
    /// Whether a connection attempt has already been made without proving the peer.
    pub tried: bool,
    /// Whether this peer has been banned.
    pub banned: bool,
    /// Whether the most recent established connection was client-initiated.
    pub client: bool,
    /// Whether this peer is queued for an outgoing connection attempt.
    pub queued: bool,
    /// Whether a connection attempt is currently in progress.
    pub connecting: bool,
    /// Whether this peer was explicitly added (not discovered via DHT).
    pub explicit: bool,
    /// Whether future attempts should force the configured blind-relay path.
    /// Set after holepunch-class failures, matching Hyperswarm `forceRelaying`.
    pub force_relaying: bool,
    /// Topics this peer is associated with.
    pub topics: Vec<[u8; 32]>,
    /// Number of connection attempts since the last successful connection.
    pub attempts: u32,
    /// Current computed priority level for connection scheduling.
    pub priority: Priority,
    connected_at: Option<Instant>,
    disconnected_at: Option<Instant>,
    waiting: bool,
}

impl PeerInfo {
    /// Create a new [`PeerInfo`] for the given public key and relay addresses.
    pub fn new(public_key: [u8; 32], relay_addresses: Vec<Ipv4Peer>) -> Self {
        Self {
            public_key,
            relay_addresses,
            reconnecting: true,
            proven: false,
            tried: false,
            banned: false,
            client: false,
            queued: false,
            connecting: false,
            explicit: false,
            force_relaying: false,
            topics: Vec::new(),
            attempts: 0,
            priority: Priority::Normal,
            connected_at: None,
            disconnected_at: None,
            waiting: false,
        }
    }

    /// Compute priority using Hyperswarm 4.17's `PeerInfo._getPriority`.
    pub fn get_priority(&self) -> Priority {
        if (self.tried && !self.proven) || self.attempts > 3 {
            return Priority::VeryLow;
        }
        match self.attempts {
            3 => Priority::Low,
            2 => Priority::High,
            1 => Priority::VeryHigh,
            _ => Priority::Normal,
        }
    }

    /// Record that a connection to this peer has been established.
    pub fn connected(&mut self) {
        self.proven = true;
        self.connected_at = Some(Instant::now());
        self.waiting = false;
    }

    /// Record a closed or failed connection attempt.
    ///
    /// Hyperswarm resets the attempt counter after a connection that remained
    /// open for at least 15 seconds, then increments it once for the close.
    pub fn disconnected(&mut self) {
        let now = Instant::now();
        self.disconnected_at = Some(now);
        if let Some(at) = self.connected_at.take()
            && now.duration_since(at).as_secs() >= PROVEN_THRESHOLD_SECS
        {
            self.attempts = 0;
        }
        self.attempts = self.attempts.saturating_add(1);
    }

    pub(crate) fn reset(&mut self) {
        self.client = false;
        self.proven = false;
        self.tried = false;
        self.attempts = 0;
    }

    pub(crate) fn update_priority(&mut self) -> bool {
        if self.explicit && self.attempts > 3 {
            self.attempts = 3;
        }
        if self.banned || self.queued || self.attempts > 3 {
            return false;
        }
        self.priority = self.get_priority();
        true
    }

    /// Whether the most recent established connection was server-side.
    pub fn server(&self) -> bool {
        !self.client
    }

    /// Whether this peer currently has normal-or-higher scheduling priority.
    pub fn prioritized(&self) -> bool {
        self.priority >= Priority::Normal
    }

    /// Enable or disable retrying this peer after disconnect/failure.
    pub fn reconnect(&mut self, value: bool) {
        self.reconnecting = value;
    }

    /// Mark or unmark this peer as banned.
    pub fn ban(&mut self, value: bool) {
        self.banned = value;
    }

    /// Returns `true` if this peer is eligible for garbage collection.
    ///
    /// Topic membership is intentionally not considered, matching Hyperswarm
    /// 4.17: discovery can rediscover a peer later, while retaining inactive
    /// `PeerInfo` objects would otherwise grow without bound.
    pub fn should_gc(&self) -> bool {
        !(self.banned || self.queued || self.explicit || self.waiting)
    }

    /// Returns `true` if this peer is in a retry-backoff waiting period.
    pub fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// Set whether this peer is in a retry-backoff waiting period.
    pub fn set_waiting(&mut self, w: bool) {
        self.waiting = w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_initial() {
        let info = PeerInfo::new([0u8; 32], vec![]);
        assert_eq!(info.get_priority(), Priority::Normal);
    }

    #[test]
    fn priority_after_one_attempt_unproven_but_not_tried() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 1;
        assert_eq!(info.get_priority(), Priority::VeryHigh);
    }

    #[test]
    fn tried_unproven_peer_is_stale() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 1;
        info.tried = true;
        assert_eq!(info.get_priority(), Priority::VeryLow);
    }

    #[test]
    fn priority_after_one_attempt_proven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 1;
        info.proven = true;
        assert_eq!(info.get_priority(), Priority::VeryHigh);
    }

    #[test]
    fn priority_after_two_attempts_unproven_but_not_tried() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 2;
        assert_eq!(info.get_priority(), Priority::High);
    }

    #[test]
    fn priority_after_two_attempts_proven() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 2;
        info.proven = true;
        assert_eq!(info.get_priority(), Priority::High);
    }

    #[test]
    fn priority_after_three_attempts() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 3;
        assert_eq!(info.get_priority(), Priority::Low);
    }

    #[test]
    fn priority_after_many_attempts() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 10;
        assert_eq!(info.get_priority(), Priority::VeryLow);
    }

    #[test]
    fn should_gc_empty_topics() {
        let info = PeerInfo::new([0u8; 32], vec![]);
        assert!(info.should_gc());
    }

    #[test]
    fn should_gc_ignores_legacy_topics() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.topics.push([1u8; 32]);
        assert!(info.should_gc());
    }

    #[test]
    fn should_gc_banned() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.banned = true;
        assert!(!info.should_gc());
    }

    #[test]
    fn should_gc_queued() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.queued = true;
        assert!(!info.should_gc());
    }

    #[test]
    fn should_gc_while_connecting_matches_hyperswarm_4_17() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.connecting = true;
        assert!(info.should_gc());
    }

    #[test]
    fn client_connection_proves_peer() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.connected();
        assert!(info.proven);
        assert!(!info.is_waiting());
    }

    #[test]
    fn disconnect_increments_attempts() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.disconnected();
        assert_eq!(info.attempts, 1);
    }

    #[test]
    fn long_lived_connection_fast_retries_from_one() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.attempts = 3;
        info.connected_at = Some(Instant::now() - std::time::Duration::from_secs(16));
        info.disconnected();
        assert_eq!(info.attempts, 1);
        assert!(info.connected_at.is_none());
    }

    #[test]
    fn reconnect_and_ban_match_js_mutators() {
        let mut info = PeerInfo::new([0u8; 32], vec![]);
        info.reconnect(false);
        info.ban(true);
        assert!(!info.reconnecting);
        assert!(info.banned);
    }

    #[test]
    fn priority_ordering() {
        assert!(Priority::VeryHigh > Priority::High);
        assert!(Priority::High > Priority::Normal);
        assert!(Priority::Normal > Priority::Low);
        assert!(Priority::Low > Priority::VeryLow);
    }
}
