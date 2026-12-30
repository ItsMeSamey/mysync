//! One ordinary authenticated retry after a confirmed failed preferred setup.
//! This is local connection policy, not a protocol extension or latency target.

use super::{ConnectOpts, HyperDhtError, Ipv4Peer, OwnedSetupFailure, builtin_setup_interrupted};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::time::Instant;

// Existing handshake forwarding requests allow 10s and server/relay setup allows
// 15s. Bound a normal built-in local-preference connect to one 60s episode;
// cleanup and the one ordinary retry share it. Caller cancellation may end it
// earlier. This does not impose a timeout on custom protocol constructors.
const CONNECT_EPISODE: Duration = Duration::from_secs(60);
const PREFERRED_SETUP: Duration = Duration::from_secs(15);

pub(super) struct RetryRoute {
    pub(super) relay: Ipv4Peer,
    pub(super) target: [u8; 32],
    pub(super) endpoint: SocketAddr,
    pub(super) stream_id: u32,
}

pub(super) struct FreshRetry {
    pub(super) deadline: Option<Instant>,
    pub(super) forwarding: Option<super::forwarding_retirement::ForwardingGuard>,
    enabled: bool,
    blocked: bool,
    pub(super) local_cleanup_unresolved: bool,
    selected: Option<RetryRoute>,
    forbidden_endpoint: Option<SocketAddr>,
    forbidden_stream: Option<u32>,
}

impl FreshRetry {
    pub(super) fn new(options: &ConnectOpts) -> Self {
        let enabled = options.local_connection
            && options.create_handshake.is_none()
            && options.create_secret_stream.is_none();
        Self {
            deadline: enabled.then(|| Instant::now() + CONNECT_EPISODE),
            forwarding: None,
            enabled,
            blocked: false,
            local_cleanup_unresolved: false,
            selected: None,
            forbidden_endpoint: None,
            forbidden_stream: None,
        }
    }

    pub(super) fn ordinary(deadline: Option<Instant>, route: &RetryRoute) -> Self {
        Self {
            deadline,
            forwarding: None,
            enabled: false,
            blocked: false,
            local_cleanup_unresolved: false,
            selected: None,
            forbidden_endpoint: Some(route.endpoint),
            forbidden_stream: Some(route.stream_id),
        }
    }

    pub(super) fn setup_deadline(&self, preferred_probe: bool) -> Option<Instant> {
        if self.enabled && preferred_probe {
            self.deadline
                .map(|deadline| deadline.min(Instant::now() + PREFERRED_SETUP))
        } else {
            None
        }
    }

    pub(super) fn forwarding_group(
        &self,
    ) -> Result<std::sync::Arc<super::forwarding_retirement::ForwardingGroup>, HyperDhtError> {
        self.forwarding
            .as_ref()
            .map(|owner| owner.group())
            .ok_or_else(|| {
                HyperDhtError::StreamEstablishment(
                    "connection has no retained forwarding owner".into(),
                )
            })
    }

    pub(super) fn observe_setup_failure(
        &mut self,
        preferred_probe: bool,
        relay: &Ipv4Peer,
        target: [u8; 32],
        endpoint: SocketAddr,
        stream_id: u32,
        failure: &OwnedSetupFailure,
    ) {
        self.local_cleanup_unresolved |= failure.cleanup_debt;
        if self.enabled
            && !self.blocked
            && preferred_probe
            && failure.cleanup_confirmed
            && failure.transport_interrupted
            && self.selected.is_none()
        {
            self.selected = Some(RetryRoute {
                relay: relay.clone(),
                target,
                endpoint,
                stream_id,
            });
        }
        self.observe_error(&failure.error);
    }

    pub(super) fn observe_error(&mut self, error: &HyperDhtError) {
        let terminal = match error {
            HyperDhtError::SecretStream(_) => !builtin_setup_interrupted(error),
            HyperDhtError::Dht(
                crate::rpc::DhtError::Destroyed
                | crate::rpc::DhtError::Suspended
                | crate::rpc::DhtError::ChannelClosed
                | crate::rpc::DhtError::InvalidAddress(_),
            ) => true,
            HyperDhtError::Noise(_)
            | HyperDhtError::NoiseWrap(_)
            | HyperDhtError::Encoding(_)
            | HyperDhtError::SecurePayload(_)
            | HyperDhtError::InvalidSignature
            | HyperDhtError::InvalidHash
            | HyperDhtError::InvalidPeerId
            | HyperDhtError::FirewallRejected
            | HyperDhtError::RemoteVersionMismatch
            | HyperDhtError::RemoteProtocolError(_)
            | HyperDhtError::HolepunchAborted
            | HyperDhtError::RemoteAborted
            | HyperDhtError::StreamEstablishment(_)
            | HyperDhtError::Destroyed => true,
            _ => false,
        };
        self.blocked |= terminal;
    }

    pub(super) fn pending(&self) -> bool {
        self.enabled && !self.blocked && self.selected.is_some()
    }

    pub(super) fn disable(&mut self) {
        self.enabled = false;
    }

    pub(super) fn take(&mut self) -> Option<RetryRoute> {
        let eligible = self.pending()
            && self
                .deadline
                .is_some_and(|deadline| Instant::now() < deadline);
        self.enabled = false;
        eligible.then(|| self.selected.take()).flatten()
    }

    pub(super) fn permits_stream(&self, stream_id: u32) -> bool {
        self.forbidden_stream != Some(stream_id)
    }

    pub(super) fn permits_endpoint(&self, endpoint: SocketAddr, is_relayed: bool) -> bool {
        is_relayed || self.forbidden_endpoint != Some(endpoint)
    }
}

#[cfg(test)]
#[path = "fresh_retry_policy_tests.rs"]
mod tests;
