//! Read-only original transport identity for a single announced Provider generation.
use super::*;

// Resolve under the registry lock, including the independent close fence on both
// sides of sampling. The observer must not reenter the registry or perform I/O.
pub(super) fn sample<T>(
    registry: &ConnectionRegistry,
    peer: &[u8; 32],
    generation: u64,
    observe: impl FnOnce(&ConnectionObserver) -> Option<T>,
) -> Option<T> {
    let rows = registry.lock().ok()?;
    let row = rows.get(peer)?;
    if row.generation != generation
        || row.last_connected_generation != Some(generation)
        || !row.is_open()
    {
        return None;
    }
    let value = observe(row.observation.as_ref()?)?;
    row.is_open().then_some(value)
}

#[cfg(all(windows, feature = "linux-vpn"))]
pub(super) type SocketSampler = dyn Fn() -> Option<(
        libudx::UdxSocket,
        libudx::UdxRouteSnapshot,
        TransportSocketObservation,
    )> + Send
    + Sync;

/// Holds only weak identities between samples. Dropping it cancels observation
/// without keeping a connection alive or changing a shared UDP socket.
#[cfg(all(windows, feature = "linux-vpn"))]
#[derive(Clone)]
pub(crate) struct OriginalRoute {
    pub(super) dht: Option<peeroxide_dht::io::DhtOriginalPair>,
    registry: Weak<Mutex<ConnectionTable>>,
    peer: [u8; 32],
    generation: u64,
    route: libudx::UdxRouteSnapshot,
    local: std::net::SocketAddr,
}

#[cfg(all(windows, feature = "linux-vpn"))]
pub(super) fn bind(
    registry: &ConnectionRegistry,
    peer: [u8; 32],
    generation: u64,
) -> Option<OriginalRoute> {
    let (_, route, fact) = sample(registry, &peer, generation, |observer| {
        observer.direct_original_socket()
    })?;
    Some(OriginalRoute {
        dht: None,
        registry: Arc::downgrade(registry),
        peer,
        generation,
        route,
        local: fact.local_addr,
    })
}

#[cfg(all(windows, feature = "linux-vpn"))]
impl OriginalRoute {
    /// Identity of the previously selected direct socket at the instant of this read.
    pub(crate) fn current(&self) -> Option<TransportSocketObservation> {
        sample(
            &self.registry.upgrade()?,
            &self.peer,
            self.generation,
            |observer| {
                let (_, route, fact) = observer.direct_original_socket()?;
                (self.route.same_route(&route)
                    && self.route.same_transport_path(&route)
                    && fact.local_addr == self.local)
                    .then_some(fact)
            },
        )
    }
}

#[cfg(all(windows, feature = "linux-vpn"))]
pub(crate) struct OriginalReliableReservation {
    route: OriginalRoute,
    owner: libudx::ReliableUdpReservation,
    _generation: ConnectionGenerationGuard,
}
#[cfg(all(windows, feature = "linux-vpn"))]
impl OriginalRoute {
    /// Reserve before spawning a prepare worker. No OS option changes here.
    pub(crate) async fn reserve_reliable(&self) -> Result<OriginalReliableReservation, String> {
        let registry = self.registry.upgrade().ok_or("original Provider closed")?;
        let control = sample(&registry, &self.peer, self.generation, |observer| {
            let (_, route, fact) = observer.direct_original_socket()?;
            (self.route.same_route(&route)
                && self.route.same_transport_path(&route)
                && self.local == fact.local_addr)
                .then(|| observer.original_control.clone())
                .flatten()
        })
        .ok_or("original reliable transport changed")?;
        let upstream = {
            let rows = registry
                .lock()
                .map_err(|_| "connection registry unavailable")?;
            let row = rows
                .get(&self.peer)
                .filter(|e| {
                    e.is_open()
                        && e.generation == self.generation
                        && e.last_connected_generation == Some(self.generation)
                })
                .ok_or("original reliable peer retired")?;
            Arc::downgrade(&row.liveness.udp_retired)
        };
        let owner = control
            .reserve_original_reliable(&self.route, upstream)
            .await
            .map_err(|e| e.to_string())?;
        let revoke = owner.clone();
        let guard =
            watch_connection_generation(&registry, self.peer, self.generation, move || {
                revoke.revoke()
            })?;
        Ok(OriginalReliableReservation {
            route: self.clone(),
            owner,
            _generation: guard,
        })
    }
}
#[cfg(all(windows, feature = "linux-vpn"))]
impl OriginalReliableReservation {
    pub(crate) async fn prepare(&self) -> std::io::Result<()> {
        let stale = || std::io::Error::other("Provider direct route changed");
        if self.route.current().is_none() {
            self.owner.revoke();
            return Err(stale());
        }
        let dht = self
            .route
            .dht
            .as_ref()
            .and_then(|watch| watch.snapshot())
            .ok_or_else(|| std::io::Error::other("owned DHT generation unavailable"))?;
        self.owner.prepare_with_actor_originals(dht).await?;
        if self.route.current().is_none() {
            self.owner.revoke();
            return Err(stale());
        }
        Ok(())
    }
    pub(crate) fn revoke(&self) {
        self.owner.revoke()
    }
    pub(crate) async fn attach_bootstrap_resolver(
        &self,
        resolver: Arc<dyn libudx::WindowsBootstrapResolver>,
    ) -> std::io::Result<()> {
        if self.route.current().is_none() {
            self.owner.revoke();
            return Err(std::io::Error::other("original reliable route retired"));
        }
        self.owner.attach_bootstrap_resolver(resolver).await
    }
    pub(crate) async fn release_after_routes(&self) -> std::io::Result<bool> {
        self.owner.release().await
    }
}
