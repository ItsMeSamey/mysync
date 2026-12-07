use super::*;
use std::collections::HashMap;
use std::net::SocketAddrV4;

const LIMIT: usize = crate::lan_candidates::MAX_CANDIDATES;
type Candidates = [Option<SocketAddrV4>; LIMIT];

pub(super) struct ResponderValidation {
    runtime: Arc<libudx::RuntimeHandle>,
    cache: Arc<Mutex<HashMap<String, bool>>>,
}

impl ResponderValidation {
    pub(super) fn new(dht: &HyperDhtHandle) -> Self {
        Self {
            runtime: Arc::clone(&dht.runtime_handle),
            cache: Arc::clone(&dht.validated_local_addresses),
        }
    }

    async fn accepts(&self, address: SocketAddrV4) -> bool {
        let host = address.ip().to_string();
        let cached = match self.cache.lock() {
            Ok(cache) => cache.get(&host).copied(),
            Err(_) => return false,
        };
        match cached {
            Some(accepted) => accepted,
            None => {
                validate_local_host(&UdxRuntime::shared(Arc::clone(&self.runtime)), &host).await
            }
        }
    }
}

/// One connection's local disclosure, bound to its original relay, listener and network generation.
#[derive(Clone)]
pub struct LateLanRefreshSnapshot {
    session: Weak<Session>,
    listener: UdxSocket,
    lease: crate::io::ListenerLease,
    relay_route: libudx::UdxRouteSnapshot,
    bound: SocketAddr,
    generation: u64,
    addresses: Candidates,
}

impl LateLanRefreshSnapshot {
    /// The local interface generation sampled before collecting these candidates.
    pub fn network_epoch(&self) -> u64 {
        self.generation
    }

    /// Bounded IPv4 endpoints eligible to disclose in this authenticated exchange.
    pub fn candidates(&self) -> [Option<SocketAddrV4>; LIMIT] {
        self.addresses
    }

    /// Check the local generation, bound socket and original relay before using the snapshot.
    pub fn is_current(&self) -> bool {
        self.while_current(|| ()).is_some()
    }

    /// Publish through an already-reserved authenticated queue only while this listener is admitted.
    /// The closure must be synchronous, nonblocking and must not reenter transport or listener APIs.
    pub fn while_current<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        self.lease.while_current(|| {
            let session = self.session.upgrade()?;
            (session.owner.network.load(Ordering::Acquire) == self.generation
                && session.owner.current()
                && session
                    .owner
                    .control
                    .route_snapshot()
                    .is_some_and(|route| route.same_route(&self.relay_route))
                && self.listener.address().ok().flatten() == Some(self.bound))
            .then(f)
        })?
    }
}

fn peer(endpoint: SocketAddrV4) -> Ipv4Peer {
    Ipv4Peer {
        host: endpoint.ip().to_string(),
        port: endpoint.port(),
    }
}

fn local_candidates(bound: SocketAddr, interfaces: &[libudx::NetworkInterface]) -> Candidates {
    let mut out = [None; LIMIT];
    let mut count = 0;
    for iface in interfaces {
        let IpAddr::V4(ip) = iface.address else {
            continue;
        };
        let candidate = SocketAddrV4::new(ip, bound.port());
        let addr = peer(candidate);
        if !bound.is_ipv4()
            || (!bound.ip().is_unspecified() && bound.ip() != iface.address)
            || !usable_lan_address(&addr)
            || out[..count].contains(&Some(candidate))
            || rank_candidates(&[addr], std::slice::from_ref(iface), true, false).is_empty()
        {
            continue;
        }
        out[count] = Some(candidate);
        count += 1;
        if count == LIMIT {
            break;
        }
    }
    out
}

fn unpack(addresses: &Candidates, allow_loopback: bool) -> Option<Vec<Ipv4Peer>> {
    let mut out = Vec::new();
    for addr in addresses.iter().map_while(|addr| *addr) {
        let endpoint = peer(addr);
        if addr.port() == 0
            || (!allow_loopback && addr.ip().is_loopback())
            || !usable_lan_address(&endpoint)
            || out.contains(&endpoint)
        {
            return None;
        }
        out.push(endpoint);
    }
    (!out.is_empty() && addresses[out.len()..].iter().all(Option::is_none)).then_some(out)
}

impl Session {
    fn current_candidates(&self, bound: SocketAddr) -> Option<Candidates> {
        #[cfg(feature = "owned-relay-fixture")]
        if let Some(endpoints) = self
            .owner
            .gate
            .as_ref()
            .and_then(|gate| gate.fresh_listeners)
        {
            let SocketAddr::V4(addr) = bound else {
                return None;
            };
            if !endpoints.contains(&bound) || !addr.ip().is_loopback() {
                return None;
            }
            let mut out = [None; LIMIT];
            out[0] = Some(addr);
            return Some(out);
        }
        Some(local_candidates(bound, &libudx::network_interfaces().ok()?))
    }
}

impl LateLanRearm {
    /// Whether the original Noise advertisements provided both endpoint sets for legacy rearm.
    pub fn legacy_supported(&self) -> bool {
        self.0.upgrade().is_some_and(|s| {
            !s.transcript.local.addresses.is_empty() && !s.transcript.peer.addresses.is_empty()
        })
    }

    /// Whether this established role originally permitted sharing its local addresses.
    pub fn refresh_supported(&self) -> bool {
        self.0.upgrade().is_some_and(|s| s.refresh_allowed)
    }

    /// Sample only the current listener's eligible OS interfaces. Responder disclosure observes
    /// the same local self-echo rule as its original handshake. No candidate comes from the peer.
    pub async fn refresh_snapshot(&self) -> Option<LateLanRefreshSnapshot> {
        let session = self.0.upgrade()?;
        if !session.refresh_allowed {
            return None;
        }
        let generation = session.owner.network.load(Ordering::Acquire);
        let relay_route = session.owner.control.route_snapshot()?;
        if !session.owner.route.same_transport_path(&relay_route) {
            return None;
        }
        let (listener, lease) = session.dht.leased_listener().await.ok()?;
        let bound = listener.address().ok()??;
        let mut snapshot = LateLanRefreshSnapshot {
            session: self.0.clone(),
            listener,
            lease,
            relay_route,
            bound,
            generation,
            addresses: [None; LIMIT],
        };
        if !snapshot.is_current() {
            return None;
        }
        let mut candidates = session.current_candidates(bound)?;
        if let Some(validation) = &session.responder {
            for addr in &mut candidates {
                let Some(candidate) = *addr else { break };
                if !snapshot.is_current() {
                    return None;
                }
                if !validation.accepts(candidate).await {
                    *addr = None;
                }
            }
        }
        for (slot, addr) in snapshot
            .addresses
            .iter_mut()
            .zip(candidates.into_iter().flatten())
        {
            *slot = Some(addr);
        }
        (snapshot.addresses[0].is_some() && snapshot.is_current()).then_some(snapshot)
    }

    async fn refreshed_selection(
        &self,
        local: &LateLanRefreshSnapshot,
        remote: &Candidates,
        requested: Option<(SocketAddr, SocketAddr)>,
    ) -> Option<(
        Arc<Session>,
        (SocketAddr, SocketAddr),
        LocalCandidateEvidence,
    )> {
        if !Weak::ptr_eq(&self.0, &local.session) || !local.is_current() {
            return None;
        }
        let session = self.0.upgrade()?;
        #[cfg(feature = "owned-relay-fixture")]
        if let Some(endpoints) = session.owner.gate.as_ref().and_then(|g| g.fresh_listeners) {
            let remote = unpack(remote, true)?;
            let mut transcript = (*session.transcript).clone();
            transcript.local.addresses = unpack(&local.addresses, true)?;
            transcript.peer.addresses = remote;
            let (pair, evidence) = fixture::select(&transcript, local.bound, requested)?;
            if !endpoints.contains(&pair.0) || !endpoints.contains(&pair.1) {
                return None;
            }
            return Some((session, pair, evidence));
        }
        let (pair, evidence) = select_advertised(
            &unpack(&local.addresses, false)?,
            &unpack(remote, false)?,
            local.bound,
            &libudx::network_interfaces().ok()?,
            requested,
        )?;
        Some((session, pair, evidence))
    }

    /// Rank only the immutable exchanged endpoints on a currently matching subnet.
    pub async fn select_refreshed(
        &self,
        local: &LateLanRefreshSnapshot,
        remote: &[Option<SocketAddrV4>; LIMIT],
    ) -> Option<(SocketAddr, SocketAddr)> {
        let (_, pair, _) = self.refreshed_selection(local, remote, None).await?;
        local.is_current().then_some(pair)
    }

    /// Arm the exact agreed pair through the existing registration and encrypted-cookie proof.
    pub async fn stage_refreshed_with_cookie(
        &self,
        local: &LateLanRefreshSnapshot,
        remote: &[Option<SocketAddrV4>; LIMIT],
        source: SocketAddr,
        destination: SocketAddr,
        cookie: [u8; 16],
    ) -> Option<LateLanProofStage> {
        let (session, _, evidence) = self
            .refreshed_selection(local, remote, Some((source, destination)))
            .await?;
        local.while_current(|| {
            let stage = Self::register(
                &session,
                &local.listener,
                destination,
                evidence,
                local.generation,
                local.relay_route.clone(),
            )?;
            let mut proof = LateLanProofStage::arm(stage, cookie)?;
            proof.stage.listener_lease = Some(local.lease.clone());
            Some(proof)
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(last: u8) -> libudx::NetworkInterface {
        libudx::NetworkInterface {
            name: "owned fixture".into(),
            address: IpAddr::from([10, 10, 5, last]),
            netmask: IpAddr::from([255, 255, 255, 0]),
            family: libudx::IpFamily::Ipv4,
            internal: false,
            index: Some(3),
        }
    }

    #[test]
    fn fresh_advertisements_require_listener_port_subnet_and_canonical_bounded_inputs() {
        let bound = "0.0.0.0:12345".parse().unwrap();
        let mut interfaces: Vec<_> = (1..=12).map(interface).collect();
        interfaces.insert(1, interface(1));
        let local = local_candidates(bound, &interfaces);
        assert_eq!(local.iter().flatten().count(), LIMIT);
        assert_eq!(local[LIMIT - 1].unwrap().ip().octets()[3], 8);
        let mut remote = [None; LIMIT];
        remote[0] = Some("10.10.5.40:12340".parse().unwrap());
        let pair = (
            "10.10.5.1:12345".parse().unwrap(),
            SocketAddr::V4(remote[0].unwrap()),
        );
        let select = |local, remote| {
            select_advertised(
                &unpack(local, false)?,
                &unpack(remote, false)?,
                bound,
                &interfaces,
                Some(pair),
            )
        };
        assert_eq!(select(&local, &remote).unwrap().0, pair);
        let other_address = local_candidates("10.10.5.9:12345".parse().unwrap(), &interfaces);
        let other_port = local_candidates("0.0.0.0:54321".parse().unwrap(), &interfaces);
        assert!(select(&other_address, &remote).is_none());
        assert!(select(&other_port, &remote).is_none());
        remote[0] = Some("10.10.6.40:12340".parse().unwrap());
        assert!(
            select_advertised(
                &unpack(&local, false).unwrap(),
                &unpack(&remote, false).unwrap(),
                bound,
                &interfaces,
                None
            )
            .is_none()
        );
        remote[2] = remote[0];
        assert!(unpack(&remote, false).is_none());
        remote[1] = remote[0];
        assert!(unpack(&remote, false).is_none());
        remote = [None; LIMIT];
        remote[0] = Some("127.0.0.1:12340".parse().unwrap());
        assert!(unpack(&remote, false).is_none());
    }
}
