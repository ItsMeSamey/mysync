//! Transport observations, scoped to one encrypted connection generation.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// A route observed from the live transport, not inferred from an IP range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NetworkRoute {
    Unknown,
    Direct,
    Relayed,
}

/// Evidence for the exact authenticated candidate selected by the transport.
/// Interface-mask matching is not proof of physical LAN routing, an OS egress
/// interface, current interface configuration, or a throughput measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalCandidateObservation {
    pub(crate) endpoint: SocketAddr,
    pub(crate) local_address: Ipv4Addr,
    pub(crate) netmask: Ipv4Addr,
    pub(crate) prefix_len: u8,
    pub(crate) interface_index: Option<u32>,
    pub(crate) revision: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TransportRouteObservation {
    pub(super) route: NetworkRoute,
    revision: Option<u64>,
    pub(super) remote_addr: Option<SocketAddr>,
    pub(super) selected_local_candidate: Option<LocalCandidateObservation>,
}

/// Project already sampled transport facts. `same_stream_route` must come from
/// the transport's exact stream/revision/address comparison, never address equality.
/// Only the live capture path supplies candidate evidence; this helper does not
/// discover, authenticate, rank, or classify network addresses.
pub(super) fn project_route_observation(
    relay_before: bool,
    relay_after: bool,
    same_stream_route: bool,
    current_route: Option<(SocketAddr, u64)>,
    candidate: Option<LocalCandidateObservation>,
) -> TransportRouteObservation {
    let remote_addr = current_route.map(|(address, _)| address);
    let route = if !same_stream_route || relay_before != relay_after || current_route.is_none() {
        NetworkRoute::Unknown
    } else if relay_after {
        NetworkRoute::Relayed
    } else {
        NetworkRoute::Direct
    };
    let selected_local_candidate = candidate.filter(|candidate| {
        route == NetworkRoute::Direct
            && current_route == Some((candidate.endpoint, candidate.revision))
    });
    TransportRouteObservation {
        revision: (route != NetworkRoute::Unknown)
            .then(|| current_route.map(|(_, revision)| revision))
            .flatten(),
        route,
        remote_addr,
        selected_local_candidate,
    }
}

/// Correlated local bind from the transport's own active route/socket lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransportSocketObservation {
    pub(crate) local_addr: SocketAddr,
    pub(crate) remote_addr: SocketAddr,
    pub(crate) revision: u64,
}

/// Counters describe complete authenticated application frames. They exclude
/// encryption/framing overhead, retransmissions and lower-level control traffic;
/// they are not file byte counts or a wire-throughput measurement.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionObservation {
    pub(crate) peer: [u8; 32],
    pub(crate) generation: u64,
    pub(crate) route: NetworkRoute,
    pub(crate) route_revision: Option<u64>,
    pub(crate) remote_addr: Option<SocketAddr>,
    pub(crate) selected_local_candidate: Option<LocalCandidateObservation>,
    pub(crate) transport_socket: Option<TransportSocketObservation>,
    pub(crate) sent_frame_bytes: u64,
    pub(crate) received_frame_bytes: u64,
    pub(crate) sent_frames: u64,
    pub(crate) received_frames: u64,
    /// Time since this authenticated transport was handed to Centeral.
    pub(crate) connected_elapsed_ms: u64,
}

#[derive(Default)]
pub(super) struct FrameCounters {
    sent_bytes: AtomicU64,
    received_bytes: AtomicU64,
    sent_frames: AtomicU64,
    received_frames: AtomicU64,
}

impl FrameCounters {
    pub(super) fn sent(&self, bytes: usize) {
        saturating_add(&self.sent_bytes, bytes as u64);
        saturating_add(&self.sent_frames, 1);
    }

    pub(super) fn received(&self, bytes: usize) {
        saturating_add(&self.received_bytes, bytes as u64);
        saturating_add(&self.received_frames, 1);
    }
}

fn saturating_add(counter: &AtomicU64, value: u64) {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        match counter.compare_exchange_weak(
            current,
            current.saturating_add(value),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

fn direct_socket_agrees(
    route: &TransportRouteObservation,
    socket: &TransportSocketObservation,
) -> bool {
    route.route == NetworkRoute::Direct
        && route.remote_addr == Some(socket.remote_addr)
        && route.revision == Some(socket.revision)
}

pub(super) struct ConnectionObserver {
    #[cfg(all(windows, feature = "linux-vpn"))]
    pub(super) original_control: Option<libudx::UdxStreamControl>,
    #[cfg(all(windows, feature = "linux-vpn"))]
    pub(super) original_socket: Option<Arc<super::original_route::SocketSampler>>,
    pub(super) late_lan: Option<Arc<super::late_lan::Session>>,
    pub(super) counters: Arc<FrameCounters>,
    started: Instant,
    route: Box<dyn Fn() -> Option<TransportRouteObservation> + Send + Sync>,
    transport_socket: Option<Box<dyn Fn() -> Option<TransportSocketObservation> + Send + Sync>>,
}

impl ConnectionObserver {
    #[cfg(test)]
    pub(super) fn new(
        route: impl Fn() -> Option<(NetworkRoute, Option<SocketAddr>)> + Send + Sync + 'static,
    ) -> Self {
        Self::new_with_provenance(move || {
            route().map(|(route, remote_addr)| TransportRouteObservation {
                route,
                remote_addr,
                selected_local_candidate: None,
                revision: None,
            })
        })
    }

    pub(super) fn new_with_provenance(
        route: impl Fn() -> Option<TransportRouteObservation> + Send + Sync + 'static,
    ) -> Self {
        Self {
            #[cfg(all(windows, feature = "linux-vpn"))]
            original_control: None,
            #[cfg(all(windows, feature = "linux-vpn"))]
            original_socket: None,
            late_lan: None,
            counters: Arc::new(FrameCounters::default()),
            started: Instant::now(),
            route: Box::new(route),
            transport_socket: None,
        }
    }

    #[cfg(all(windows, feature = "linux-vpn"))]
    pub(super) fn direct_original_socket(
        &self,
    ) -> Option<(
        libudx::UdxSocket,
        libudx::UdxRouteSnapshot,
        TransportSocketObservation,
    )> {
        let route = (self.route)()?;
        let sample = self.original_socket.as_ref()?()?;
        direct_socket_agrees(&route, &sample.2).then_some(sample)
    }

    pub(super) fn with_transport_socket(
        mut self,
        observe: impl Fn() -> Option<TransportSocketObservation> + Send + Sync + 'static,
    ) -> Self {
        self.transport_socket = Some(Box::new(observe));
        self
    }

    /// Fresh sampled route identity, never a transport/kernel route pin.
    #[cfg(any(
        test,
        all(feature = "mesh-core", any(target_os = "linux", target_os = "android"))
    ))]
    pub(super) fn stable_route(&self) -> Option<(NetworkRoute, SocketAddr, u64)> {
        let row = (self.route)()?;
        if row.route == NetworkRoute::Unknown {
            return None;
        }
        Some((row.route, row.remote_addr?, row.revision?))
    }

    pub(super) fn snapshot(
        &self,
        peer: [u8; 32],
        generation: u64,
    ) -> Option<ConnectionObservation> {
        let observed = (self.route)()?;
        let transport_socket = self
            .transport_socket
            .as_ref()
            .and_then(|observe| observe())
            .filter(|socket| direct_socket_agrees(&observed, socket));
        let TransportRouteObservation {
            route,
            remote_addr,
            selected_local_candidate,
            revision,
        } = observed;
        Some(ConnectionObservation {
            peer,
            generation,
            route,
            route_revision: revision,
            remote_addr,
            selected_local_candidate,
            transport_socket,
            sent_frame_bytes: self.counters.sent_bytes.load(Ordering::Relaxed),
            received_frame_bytes: self.counters.received_bytes.load(Ordering::Relaxed),
            sent_frames: self.counters.sent_frames.load(Ordering::Relaxed),
            received_frames: self.counters.received_frames.load(Ordering::Relaxed),
            connected_elapsed_ms: self.started.elapsed().as_millis().min(u128::from(u64::MAX))
                as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_observation_requires_current_direct_route_and_preserves_wildcard() {
        use std::sync::Mutex;
        let remote: SocketAddr = "192.0.2.4:4400".parse().unwrap();
        let state = Arc::new(Mutex::new((false, false, true, 7_u64)));
        let captured = state.clone();
        let socket = Arc::new(Mutex::new(Some(TransportSocketObservation {
            local_addr: "0.0.0.0:4200".parse().unwrap(),
            remote_addr: remote,
            revision: 7,
        })));
        let captured_socket = socket.clone();
        let observer = ConnectionObserver::new_with_provenance(move || {
            let (before, after, stable, revision) = *captured.lock().unwrap();
            Some(project_route_observation(
                before,
                after,
                stable,
                Some((remote, revision)),
                None,
            ))
        })
        .with_transport_socket(move || *captured_socket.lock().unwrap());
        let first = observer.snapshot([4; 32], 9).unwrap();
        assert_eq!(first.route_revision, Some(7));
        assert!(
            first
                .transport_socket
                .unwrap()
                .local_addr
                .ip()
                .is_unspecified()
        );
        assert!(first.selected_local_candidate.is_none());
        *state.lock().unwrap() = (false, false, true, 8);
        assert_eq!(
            observer.snapshot([4; 32], 9).unwrap().route_revision,
            Some(8)
        );
        assert!(
            observer
                .snapshot([4; 32], 9)
                .unwrap()
                .transport_socket
                .is_none()
        );
        *state.lock().unwrap() = (true, true, true, 7);
        assert!(
            observer
                .snapshot([4; 32], 9)
                .unwrap()
                .transport_socket
                .is_none()
        );
        *state.lock().unwrap() = (false, true, true, 7);
        assert!(
            observer
                .snapshot([4; 32], 9)
                .unwrap()
                .transport_socket
                .is_none()
        );
        *state.lock().unwrap() = (false, false, false, 7);
        assert!(
            observer
                .snapshot([4; 32], 9)
                .unwrap()
                .transport_socket
                .is_none()
        );
        *state.lock().unwrap() = (false, false, true, 7);
        *socket.lock().unwrap() = None;
        assert!(
            observer
                .snapshot([4; 32], 9)
                .unwrap()
                .transport_socket
                .is_none()
        );
    }

    // Synthetic metadata exercises projection only. It does not authenticate a
    // peer, select a real candidate, or prove a LAN/transport connection.
    fn candidate() -> LocalCandidateObservation {
        LocalCandidateObservation {
            endpoint: "192.168.9.2:4400".parse().unwrap(),
            local_address: Ipv4Addr::new(192, 168, 9, 1),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            prefix_len: 24,
            interface_index: Some(7),
            revision: 3,
        }
    }

    #[test]
    fn stable_direct_projects_exact_selected_candidate_metadata() {
        let candidate = candidate();
        let observed = project_route_observation(
            false,
            false,
            true,
            Some((candidate.endpoint, candidate.revision)),
            Some(candidate),
        );
        assert_eq!(observed.route, NetworkRoute::Direct);
        assert_eq!(observed.remote_addr, Some(candidate.endpoint));
        assert_eq!(observed.selected_local_candidate, Some(candidate));
    }

    #[test]
    fn missing_candidate_never_infers_locality_from_private_endpoint() {
        let candidate = candidate();
        let observed = project_route_observation(
            false,
            false,
            true,
            Some((candidate.endpoint, candidate.revision)),
            None,
        );
        assert_eq!(observed.route, NetworkRoute::Direct);
        assert!(observed.selected_local_candidate.is_none());
    }

    #[test]
    fn stale_candidate_revision_or_endpoint_is_not_projected() {
        let candidate = candidate();
        for current in [
            (candidate.endpoint, candidate.revision + 1),
            ("192.168.9.3:4400".parse().unwrap(), candidate.revision),
        ] {
            let observed =
                project_route_observation(false, false, true, Some(current), Some(candidate));
            assert_eq!(observed.route, NetworkRoute::Direct);
            assert_eq!(observed.remote_addr, Some(current.0));
            assert!(observed.selected_local_candidate.is_none());
        }
    }

    #[test]
    fn relay_or_mixed_transport_snapshots_cannot_publish_candidate() {
        let candidate = candidate();
        let route = Some((candidate.endpoint, candidate.revision));
        for (before, after, stable, current, expected) in [
            (true, true, true, route, NetworkRoute::Relayed),
            (false, true, true, route, NetworkRoute::Unknown),
            (true, false, true, route, NetworkRoute::Unknown),
            (false, false, false, route, NetworkRoute::Unknown),
            (false, false, true, None, NetworkRoute::Unknown),
        ] {
            let observed =
                project_route_observation(before, after, stable, current, Some(candidate));
            assert_eq!(observed.route, expected);
            assert!(observed.selected_local_candidate.is_none());
        }
    }

    #[test]
    fn legacy_constructor_defaults_candidate_absent_and_closed_snapshot_is_none() {
        let observer =
            ConnectionObserver::new(|| Some((NetworkRoute::Direct, Some(candidate().endpoint))));
        observer.counters.sent(19);
        let observed = observer.snapshot([3; 32], 17).unwrap();
        assert_eq!(observed.peer, [3; 32]);
        assert_eq!(observed.generation, 17);
        assert_eq!(observed.sent_frame_bytes, 19);
        assert_eq!(observed.route_revision, None);
        assert!(observed.selected_local_candidate.is_none());
        let closed = ConnectionObserver::new_with_provenance(|| None);
        assert!(closed.snapshot([3; 32], 18).is_none());
    }
}
