use super::*;
use crate::noise_wrap::LanTranscript;

mod refresh;
pub use refresh::LateLanRefreshSnapshot;

pub(super) enum Disclosure {
    Initiator { local_connection: bool },
    Responder,
}

impl Disclosure {
    fn allowed(&self, noise: &NoiseWrapResult, transcript: &LanTranscript) -> bool {
        match self {
            Self::Initiator { local_connection } => noise.is_initiator && *local_connection,
            Self::Responder => !noise.is_initiator && transcript.responder_shares,
        }
    }
}

pub(super) struct Session {
    dht: DhtHandle,
    refresh_allowed: bool,
    responder: Option<refresh::ResponderValidation>,
    transcript: Arc<LanTranscript>,
    owner: Arc<RelayOwner>,
}

// Once staged, an attempt only needs the relay and stream owner. Neither the
// DHT actor nor the full advertised address set needs to outlive selection.
struct RelayOwner {
    #[cfg(feature = "owned-relay-fixture")]
    gate: Option<Arc<fixture::Gate>>,
    network: Arc<AtomicU64>,
    observation: PeerRouteObservationHandle,
    relay: RelayConnectionHandle,
    control: libudx::UdxStreamControl,
    route: libudx::UdxRouteSnapshot,
}

/// Connection-scoped capability to prepare an existing authenticated LAN candidate.
#[derive(Clone)]
pub struct LateLanRearm(Weak<Session>);

/// Registration for an uncommitted candidate. Dropping this guard rolls it back.
#[must_use = "retain until cancellation or the handoff deadline"]
pub struct LateLanStage {
    listener_lease: Option<crate::io::ListenerLease>,
    owner: Weak<RelayOwner>,
    route: libudx::UdxRouteSnapshot,
    network: u64,
    evidence: LocalCandidateEvidence,
    registration: libudx::UdxRouteChange,
}

impl LateLanStage {
    /// Observe the session, relay route and exact candidate demux owner immediately before admission.
    pub fn is_current(&self) -> bool {
        self.listener_lease
            .as_ref()
            .is_none_or(|lease| lease.while_current(|| ()).is_some())
            && self.route_is_current()
    }

    fn route_is_current(&self) -> bool {
        self.owner.upgrade().is_some_and(|s| {
            s.current()
                && self.network == s.network.load(Ordering::Acquire)
                && self.registration.is_current_for(&self.route)
        })
    }
}

impl Session {
    pub(super) fn new(
        conn: &PeerConnection,
        noise: &NoiseWrapResult,
        local_id: u32,
        dht: &HyperDhtHandle,
        disclosure: Disclosure,
    ) -> Option<Arc<Self>> {
        let transcript = noise.lan.as_ref()?;
        if transcript.local.stream_id != local_id
            || conn.remote_public_key != transcript.peer_key
            || conn.stream.remote_public_key() != &transcript.peer_key
            || conn.stream.handshake_hash() != &transcript.handshake_hash
        {
            return None;
        }
        let refresh_allowed = disclosure.allowed(noise, transcript);
        if !refresh_allowed
            && (transcript.local.addresses.is_empty() || transcript.peer.addresses.is_empty())
        {
            return None;
        }
        let owner = RelayOwner::new(conn, Arc::clone(&dht.network_generation))?;
        Some(Arc::new(Self {
            dht: dht.dht.clone(),
            refresh_allowed,
            responder: (matches!(disclosure, Disclosure::Responder) && refresh_allowed)
                .then(|| refresh::ResponderValidation::new(dht)),
            transcript: Arc::clone(transcript),
            owner,
        }))
    }

    pub(super) fn handle(session: &Arc<Self>) -> LateLanRearm {
        LateLanRearm(Arc::downgrade(session))
    }

    fn selection(
        &self,
        bound: SocketAddr,
        requested: Option<(SocketAddr, SocketAddr)>,
    ) -> Option<((SocketAddr, SocketAddr), LocalCandidateEvidence)> {
        #[cfg(feature = "owned-relay-fixture")]
        if self.owner.gate.is_some() {
            return fixture::select(&self.transcript, bound, requested);
        }
        select_with_evidence(
            &self.transcript,
            bound,
            &libudx::network_interfaces().ok()?,
            requested,
        )
    }

    async fn listener(&self) -> Option<UdxSocket> {
        if !self.owner.current() {
            return None;
        }
        self.dht.listen_socket().await.ok().flatten()
    }
}

impl RelayOwner {
    fn new(conn: &PeerConnection, network: Arc<AtomicU64>) -> Option<Arc<Self>> {
        let relay = conn.relay_handle()?;
        let control = conn.transport_control();
        let route = control.route_snapshot()?;
        Some(Arc::new(Self {
            #[cfg(feature = "owned-relay-fixture")]
            gate: None,
            network,
            observation: conn.route_observation_handle(),
            relay,
            control,
            route,
        }))
    }

    fn current(&self) -> bool {
        self.relay.is_active()
            && !self.relay.abort.is_finished()
            && self
                .control
                .route_snapshot()
                .is_some_and(|r| self.route.same_transport_path(&r))
    }
}

fn select_with_evidence(
    transcript: &LanTranscript,
    bound: SocketAddr,
    interfaces: &[libudx::NetworkInterface],
    requested: Option<(SocketAddr, SocketAddr)>,
) -> Option<((SocketAddr, SocketAddr), LocalCandidateEvidence)> {
    select_advertised(
        &transcript.local.addresses,
        &transcript.peer.addresses,
        bound,
        interfaces,
        requested,
    )
}

fn select_advertised(
    local_addresses: &[Ipv4Peer],
    peer_addresses: &[Ipv4Peer],
    bound: SocketAddr,
    interfaces: &[libudx::NetworkInterface],
    requested: Option<(SocketAddr, SocketAddr)>,
) -> Option<((SocketAddr, SocketAddr), LocalCandidateEvidence)> {
    if !bound.is_ipv4() {
        return None;
    }
    let eligible: Vec<_> = peer_addresses
        .iter()
        .filter(|a| usable_lan_address(a))
        .cloned()
        .collect();
    // Filter interfaces before ranking. An unadvertised interface cannot mask
    // a lower-ranked interface bound by this same Noise exchange.
    let interfaces: Vec<_> = interfaces
        .iter()
        .filter(|iface| {
            (bound.ip().is_unspecified() || bound.ip() == iface.address)
                && local_addresses.iter().any(|a| {
                    a.port == bound.port() && a.host.parse::<IpAddr>().ok() == Some(iface.address)
                })
                && requested
                    .is_none_or(|(local, _)| local == SocketAddr::new(iface.address, bound.port()))
        })
        .cloned()
        .collect();
    rank_candidates(&eligible, &interfaces, true, false)
        .into_iter()
        .find_map(|candidate| {
            let matched = candidate.subnet?;
            let local = SocketAddr::new(matched.local_address.into(), bound.port());
            let remote =
                SocketAddr::new(candidate.address.host.parse().ok()?, candidate.address.port);
            let pair = (local, remote);
            requested.is_none_or(|desired| desired == pair).then_some((
                pair,
                LocalCandidateEvidence {
                    endpoint: remote,
                    local_address: matched.local_address,
                    netmask: matched.netmask,
                    prefix_len: matched.prefix_len,
                    interface_index: matched.interface_index,
                },
            ))
        })
}

#[cfg(test)]
fn select_pair(
    transcript: &LanTranscript,
    bound: SocketAddr,
    interfaces: &[libudx::NetworkInterface],
    requested: Option<(SocketAddr, SocketAddr)>,
) -> Option<(SocketAddr, SocketAddr)> {
    select_with_evidence(transcript, bound, interfaces, requested).map(|(pair, _)| pair)
}

fn register_selected(
    control: &libudx::UdxStreamControl,
    route: &libudx::UdxRouteSnapshot,
    listener: &UdxSocket,
    peer_id: u32,
    remote: SocketAddr,
) -> Option<libudx::UdxRouteChange> {
    if remote == route.remote_addr() && listener.is_same_socket(&control.socket_for_route(route)?) {
        return None;
    }
    control
        .begin_remote_change_if_current(route, listener, peer_id, remote)
        .ok()
}

impl LateLanRearm {
    /// Select a current local listener and a peer endpoint from this handshake.
    pub async fn select(&self) -> Option<(SocketAddr, SocketAddr)> {
        let session = self.0.upgrade()?;
        let listener = session.listener().await?;
        let (pair, _) = session.selection(listener.address().ok()??, None)?;
        session.owner.current().then_some(pair)
    }

    /// Arm the exact pair after checking the current listener and interface.
    /// No packet is sent and the active relay is untouched.
    pub async fn stage(&self, local: SocketAddr, remote: SocketAddr) -> Option<LateLanStage> {
        let session = self.0.upgrade()?;
        let network = session.owner.network.load(Ordering::Acquire);
        let listener = session.listener().await?;
        let (_, evidence) = session.selection(listener.address().ok()??, Some((local, remote)))?;
        let route = session.owner.control.route_snapshot()?;
        Self::register(&session, &listener, remote, evidence, network, route)
    }

    fn register(
        session: &Session,
        listener: &UdxSocket,
        remote: SocketAddr,
        evidence: LocalCandidateEvidence,
        network: u64,
        route: libudx::UdxRouteSnapshot,
    ) -> Option<LateLanStage> {
        if !session.owner.current() {
            return None;
        }
        if !session.owner.route.same_transport_path(&route) {
            return None;
        }
        let stage = register_selected(
            &session.owner.control,
            &route,
            listener,
            session.transcript.peer.stream_id,
            remote,
        )?;
        let stage = LateLanStage {
            listener_lease: None,
            owner: Arc::downgrade(&session.owner),
            route,
            network,
            evidence,
            registration: stage,
        };
        stage.is_current().then_some(stage)
    }
}

/// A distinct, armed candidate with an encrypted-control receive cookie.
#[must_use]
pub struct LateLanProofStage {
    stage: LateLanStage,
    receive_cookie: [u8; 16],
    incoming: oneshot::Receiver<[u8; 32]>,
}

/// A peer token received exclusively on the candidate. Return the receipt over
/// the authenticated control stream. The sender token is never exposed here.
#[must_use]
pub struct LateLanObservation {
    stage: LateLanStage,
    sent: [u8; 32],
    received: [u8; 32],
}

/// Both the candidate datagram and the peer's encrypted receipt matched this attempt.
#[must_use]
pub struct LateLanAuthorized(LateLanStage);

impl LateLanRearm {
    /// Arm the selected endpoint pair to receive a proof bearing this attempt’s cookie.
    pub async fn stage_with_cookie(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
        receive_cookie: [u8; 16],
    ) -> Option<LateLanProofStage> {
        let stage = self.stage(local, peer).await?;
        LateLanProofStage::arm(stage, receive_cookie)
    }

    /// Check whether this exact current revision uses the original live relay transport.
    pub fn current_relay_path(&self, route: &libudx::UdxRouteSnapshot) -> bool {
        self.0.upgrade().is_some_and(|s| {
            s.owner.current()
                && s.owner.route.same_transport_path(route)
                && s.owner
                    .control
                    .route_snapshot()
                    .is_some_and(|current| current.same_route(route))
        })
    }

    /// Current promoted route evidence, valid only while its exact native revision is active.
    pub fn is_on_promoted_route(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|s| s.owner.observation.snapshot().is_some())
    }
}

impl LateLanProofStage {
    fn arm(stage: LateLanStage, receive_cookie: [u8; 16]) -> Option<Self> {
        let incoming = stage
            .registration
            .arm_candidate_nonce(&stage.route, receive_cookie)
            .ok()?;
        stage.is_current().then_some(Self {
            stage,
            receive_cookie,
            incoming,
        })
    }
    /// Check whether the armed proof still owns its candidate on the current relay revision.
    pub fn is_current(&self) -> bool {
        self.stage.is_current()
    }

    /// The owner supplies the attempt deadline. Cancelling the future drops its registration.
    pub async fn observe(self, peer_cookie: [u8; 16]) -> Option<LateLanObservation> {
        if self.receive_cookie == peer_cookie || !self.stage.is_current() {
            return None;
        }
        #[cfg(feature = "owned-relay-fixture")]
        if let Some(gate) = self.stage.owner.upgrade()?.gate.clone() {
            gate.pause().await;
            if !self.stage.is_current() {
                return None;
            }
        }
        let sent: [u8; 32] = rand::random();
        self.stage
            .registration
            .send_candidate_nonce(&self.stage.route, peer_cookie, sent)
            .await
            .ok()?;
        let received = self.incoming.await.ok()?;
        if received == sent || !self.stage.is_current() {
            return None;
        }
        Some(LateLanObservation {
            stage: self.stage,
            sent,
            received,
        })
    }
}

impl LateLanObservation {
    /// Return the peer’s candidate-path token for delivery over the authenticated control stream.
    pub fn receipt(&self) -> [u8; 32] {
        self.received
    }
    /// Check whether the candidate that supplied the observed token is still staged.
    pub fn is_current(&self) -> bool {
        self.stage.is_current()
    }

    /// Accept only the sender's own candidate-only token returned on the
    /// authenticated connection. The service also checks account, peer and generation.
    pub fn verify(self, echoed_own_nonce: [u8; 32]) -> Option<LateLanAuthorized> {
        (self.sent == echoed_own_nonce && self.stage.is_current())
            .then_some(LateLanAuthorized(self.stage))
    }
}

impl LateLanAuthorized {
    /// Check whether the verified attempt still owns the candidate registration.
    pub fn is_current(&self) -> bool {
        self.0.is_current()
    }

    /// Commit only after the service admits this exact authorized attempt.
    pub fn commit(self) -> Option<libudx::UdxRouteSnapshot> {
        if let Some(lease) = self.0.listener_lease.clone() {
            return lease.while_current(|| self.commit_current())?;
        }
        self.commit_current()
    }

    fn commit_current(self) -> Option<libudx::UdxRouteSnapshot> {
        let stage = self.0;
        if !stage.route_is_current() {
            return None;
        }
        let session = stage.owner.upgrade()?;
        let installed = stage
            .registration
            .commit_with_standby_recovery(&stage.route)
            .ok()?;
        if stage.network != session.network.load(Ordering::Acquire)
            || !session.relay.is_active()
            || session.relay.abort.is_finished()
            || !session
                .observation
                .publish_committed(installed.clone(), stage.evidence)
        {
            let _ = session.control.restore_retained_prior(&installed);
            return None;
        }
        Some(installed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(host: &str, port: u16, id: u32) -> NoisePayload {
        NoisePayload {
            version: 1,
            error: 0,
            firewall: FIREWALL_UNKNOWN,
            holepunch: None,
            addresses4: vec![Ipv4Peer {
                host: host.into(),
                port,
            }],
            addresses6: vec![],
            udx: Some(UdxInfo {
                version: 1,
                reusable_socket: false,
                id: id.into(),
                seq: 0,
            }),
            secret_stream: None,
            relay_through: None,
            relay_addresses: None,
        }
    }

    async fn socket(runtime: &UdxRuntime) -> UdxSocket {
        let socket = runtime.create_socket().await.unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        socket
    }

    fn interface(ip: IpAddr) -> libudx::NetworkInterface {
        libudx::NetworkInterface {
            name: "fixture".into(),
            address: ip,
            netmask: "255.255.255.0".parse().unwrap(),
            family: libudx::IpFamily::Ipv4,
            internal: false,
            index: Some(7),
        }
    }

    #[tokio::test]
    async fn noise_bound_prepare_and_cancel_preserve_both_encrypted_directions() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let runtime = UdxRuntime::new().unwrap();
            let a = socket(&runtime).await;
            let b = socket(&runtime).await;
            let listen_a = socket(&runtime).await;
            let listen_b = socket(&runtime).await;
            let la = SocketAddr::new(
                "192.168.8.1".parse().unwrap(),
                listen_a.address().unwrap().unwrap().port(),
            );
            let lb = SocketAddr::new(
                "192.168.8.2".parse().unwrap(),
                listen_b.address().unwrap().unwrap().port(),
            );
            let ka = crate::noise::keypair_from_seed(&[1; 32]);
            let kb = crate::noise::keypair_from_seed(&[2; 32]);
            let mut init = NoiseWrap::new_initiator(ka, kb.public_key);
            let mut resp = NoiseWrap::new_responder(kb);
            resp.recv(&init.send(&payload("192.168.8.1", la.port(), 1)).unwrap())
                .unwrap();
            init.recv(&resp.send(&payload("192.168.8.2", lb.port(), 2)).unwrap())
                .unwrap();
            let na = init.finalize().unwrap();
            let nb = resp.finalize().unwrap();
            let ads_a = na.lan.as_ref().unwrap();
            let ads_b = nb.lan.as_ref().unwrap();
            assert_eq!(ads_a.handshake_hash, ads_b.handshake_hash);
            // Only the interface table and the listener's advertised local IP are
            // simulated. All sockets below bind loopback; no candidate sends occur.
            let (from_a, to_b) = select_pair(ads_a, la, &[interface(la.ip())], None).unwrap();
            let (from_b, to_a) =
                select_pair(ads_b, lb, &[interface(lb.ip())], Some((lb, la))).unwrap();
            assert_eq!((from_a, to_b), (to_a, from_b));
            assert!(select_pair(ads_a, la, &[], None).is_none());
            assert!(select_pair(ads_a, la, &[interface(la.ip())], Some((la, la))).is_none());
            assert!(
                select_pair(
                    ads_a,
                    listen_a.address().unwrap().unwrap(),
                    &[interface(la.ip())],
                    None
                )
                .is_none()
            );

            let mut ra = runtime.create_stream(1).await.unwrap();
            let mut rb = runtime.create_stream(2).await.unwrap();
            ra.set_framed(true);
            rb.set_framed(true);
            // Use the bidirectional blind UDX forwarding arrangement from relay_encrypted.rs.
            let relay_rt = UdxRuntime::new().unwrap();
            let relay_a = socket(&relay_rt).await;
            let relay_b = socket(&relay_rt).await;
            let relay_a_addr = relay_a.address().unwrap().unwrap();
            let relay_b_addr = relay_b.address().unwrap().unwrap();
            let first_leg = relay_rt.create_stream(10).await.unwrap();
            let second_leg = relay_rt.create_stream(20).await.unwrap();
            first_leg.relay_to(&second_leg).unwrap();
            second_leg.relay_to(&first_leg).unwrap();
            first_leg
                .connect(&relay_a, 1, a.address().unwrap().unwrap())
                .await
                .unwrap();
            second_leg
                .connect(&relay_b, 2, b.address().unwrap().unwrap())
                .await
                .unwrap();
            ra.connect(&a, 10, relay_a_addr).await.unwrap();
            rb.connect(&b, 20, relay_b_addr).await.unwrap();
            let (sa, sb) = tokio::join!(
                create_secret_stream_from_session(ra.into_async_stream(), &na, None, None),
                create_secret_stream_from_session(rb.into_async_stream(), &nb, None, None)
            );
            let (mut sa, mut sb) = (sa.unwrap(), sb.unwrap());
            let ca = sa.transport_control();
            let cb = sb.transport_control();
            let old_a = ca.route_snapshot().unwrap();
            let old_b = cb.route_snapshot().unwrap();
            assert_eq!(old_a.remote_addr(), relay_a_addr);
            assert_eq!(old_b.remote_addr(), relay_b_addr);
            let sent_by_a_leg = relay_a.stats().packets_transmitted;
            let sent_by_b_leg = relay_b.stats().packets_transmitted;
            let ga = register_selected(&ca, &old_a, &listen_a, ads_a.peer.stream_id, to_b).unwrap();
            assert!(
                register_selected(&cb, &old_a, &listen_b, ads_b.peer.stream_id, to_a).is_none()
            );
            assert!(ga.is_current_for(&old_a));
            assert!(!ga.is_current_for(&old_b));
            let gb = register_selected(&cb, &old_b, &listen_b, ads_b.peer.stream_id, to_a).unwrap();
            sa.write(b"prepared").await.unwrap();
            assert_eq!(sb.read().await.unwrap().unwrap(), b"prepared");
            drop(ga);
            sb.write(b"cancelled").await.unwrap();
            assert_eq!(sa.read().await.unwrap().unwrap(), b"cancelled");
            drop(gb);
            for (control, route, listen, peer, remote) in [
                (&ca, &old_a, &listen_a, ads_a.peer.stream_id, to_b),
                (&cb, &old_b, &listen_b, ads_b.peer.stream_id, to_a),
            ] {
                assert!(control.route_snapshot().unwrap().same_route(route));
                drop(register_selected(control, route, listen, peer, remote).unwrap());
                assert_eq!(listen.stats().packets_transmitted, 0);
            }
            let pending =
                register_selected(&ca, &old_a, &listen_a, ads_a.peer.stream_id, to_b).unwrap();
            ca.change_remote(&a, 10, relay_a_addr).unwrap();
            assert!(!pending.is_current_for(&old_a));
            drop(pending);
            assert!(relay_a.stats().packets_transmitted > sent_by_a_leg);
            assert!(relay_b.stats().packets_transmitted > sent_by_b_leg);
            drop((sa, sb));
            tokio::join!(ca.closed(), cb.closed());
            first_leg.destroy().await.unwrap();
            second_leg.destroy().await.unwrap();
        })
        .await
        .expect("owned prepare/cancel deadline");
    }
}

#[cfg(test)]
mod proof_tests;

#[cfg(feature = "owned-relay-fixture")]
pub(super) mod fixture;
