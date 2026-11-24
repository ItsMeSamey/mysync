//! Windows original-socket preparation for one known, single-family unicast path.
//!
//! An operation is deliberately narrower than a Provider coverage lease. The
//! discovery, TCP, resolver and route lifetimes have no Windows owners yet.
#![allow(
    dead_code,
    reason = "Provider activation is gated on full Windows coverage"
)]

use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    os::windows::io::AsSocket,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use super::socket::PlatformUdpSocket as UdpSocket;
use libudx_windows_unicast::{self as native, Family, Path};
use tokio::sync::RwLock;

use super::option_debt::{Batch, Original};
use super::socket::{UdpActorOriginal, UdxSocketInner};

struct NativeOriginal {
    socket: Arc<UdpSocket>,
    family: Family,
    path: Path,
}
impl Original for NativeOriginal {
    fn option(&self) -> io::Result<u32> {
        native::get(self.socket.as_socket(), self.family)
    }
    fn set(&self, index: u32) -> io::Result<()> {
        native::set(self.socket.as_socket(), self.family, index)
    }
    fn index(&self) -> u32 {
        self.path.index
    }
    fn same_interface(&self) -> io::Result<bool> {
        self.path.interface_is_original()
    }
}

#[derive(Default)]
pub(crate) struct UnderlayManager {
    pub(super) admission: Arc<super::admission::Admission>,
    state: Arc<RwLock<State>>,
    requires_protection: AtomicBool,
}

#[derive(Default)]
struct State {
    sockets: BTreeMap<u64, Weak<UdxSocketInner>>,
    operation: Option<Operation>,
    next_generation: u64,
    last_started_generation: u64,
}

/// Authority for precisely one attempt, issued before any socket mutation.
/// The supervising caller retains a clone before delegating preparation. Losing
/// a prepare result cannot lose cleanup authority. Dropping an unused reservation
/// does not retain a socket or close factory admission.
#[derive(Clone)]
pub(crate) struct UnicastOwner {
    source: Arc<super::admission::Source>,
    pub(super) reliable: Option<super::async_stream::ReliableProof>,
    pub(super) upstream: Option<Weak<AtomicBool>>,
    original: Weak<UdxSocketInner>,
    manager: Arc<UnderlayManager>,
    id: u64,
    generation: u64,
    closed: Arc<AtomicBool>,
}

impl UnicastOwner {
    /// Apply and verify the original socket. A failure still requires this owner
    /// to reconcile any mutation. Callers may also release after losing the result.
    pub(crate) async fn prepare(&self, peer: SocketAddr) -> io::Result<()> {
        self.manager.prepare_unicast(self, peer, None).await
    }

    /// Read a configuration sample from the exact original operation's adapter.
    pub(crate) async fn observe_dns_settings(
        &self,
    ) -> io::Result<native::AdapterDnsSettingsObservation> {
        let admission = self.manager.state.clone().read_owned().await;
        let Some(operation) = admission.operation.as_ref() else {
            return Err(unsupported("no original Windows unicast operation"));
        };
        if self.closed.load(Ordering::Relaxed)
            || operation.id != self.id
            || operation.generation != self.generation
            || !operation.applied
        {
            return Err(unsupported(
                "Windows socket operation cannot observe these settings",
            ));
        }
        let path = operation.path;
        let family = operation.family;
        let original = UnderlayManager::original(&admission, self.id)?;
        // A cancelled waiter leaves admission with the actual OS observation. Release
        // waits for it and logical close shares the existing socket lifecycle mutex.
        tokio::task::spawn_blocking(move || {
            let result = original.with_open_windows_udp(|socket| {
                let check = || {
                    if native::get(socket.as_socket(), family)? != path.index {
                        return Err(unsupported("the original socket interface option changed"));
                    }
                    Ok(())
                };
                check()?;
                let settings = path.observe_dns_settings()?;
                check()?;
                Ok(settings)
            });
            drop(admission);
            result
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(crate) async fn release(&self) -> io::Result<bool> {
        self.manager.release_unicast(self).await
    }
}

/// Single original reliable UDP path. The supervising caller retains this
/// reservation before dispatch, fences it on owner loss, and retries exact
/// conditional restoration after the higher-level route controller permits it.
/// A successful prepare does not cover any other Provider transport or DNS.
#[derive(Clone)]
pub struct ReliableUdpReservation {
    pub(super) owner: UnicastOwner,
    pub(super) peer: SocketAddr,
}
impl ReliableUdpReservation {
    pub async fn prepare(&self) -> io::Result<()> {
        self.owner.prepare(self.peer).await
    }
    pub async fn prepare_with_actor_originals(
        &self,
        pair: [UdpActorOriginal; 2],
    ) -> io::Result<()> {
        self.owner
            .manager
            .prepare_unicast(&self.owner, self.peer, Some(pair))
            .await
    }
    pub fn revoke(&self) {
        self.owner
            .source
            .cancel_operation(self.owner.generation, &self.owner.closed);
    }
    pub async fn release(&self) -> io::Result<bool> {
        self.owner.release().await
    }
}

/// Dispatch is limited to the exact retained Windows operation. Native senders
/// call `io` for each nonblocking write or initial TCP connect poll.
pub struct WindowsResolverFence {
    source: Arc<super::admission::Source>,
    generation: u64,
}
impl WindowsResolverFence {
    pub fn io<T>(&self, run: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        self.source.dns_io(self.generation, run)
    }
}
pub trait WindowsBootstrapResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        fence: WindowsResolverFence,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>;
}
impl ReliableUdpReservation {
    pub async fn attach_bootstrap_resolver(
        &self,
        resolver: Arc<dyn WindowsBootstrapResolver>,
    ) -> io::Result<()> {
        let mut state = self.owner.manager.state.write().await;
        let op = state
            .operation
            .as_mut()
            .filter(|o| o.id == self.owner.id && o.generation == self.owner.generation && o.applied)
            .ok_or_else(|| unsupported("original Windows session not prepared"))?;
        if self.owner.closed.load(Ordering::Acquire) || op.resolver.is_some() {
            return Err(unsupported(
                "original Windows resolver is unavailable or already attached",
            ));
        }
        op.source.dns_io(op.generation, || Ok(()))?;
        op.resolver = Some(resolver);
        Ok(())
    }
}
struct Operation {
    resolver: Option<Arc<dyn WindowsBootstrapResolver>>,
    debts: Batch<NativeOriginal>,
    source: Arc<super::admission::Source>,
    id: u64,
    generation: u64,
    socket: Arc<UdpSocket>,
    family: Family,
    path: Path,
    applied: bool,
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

impl UnderlayManager {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(super) async fn publish_socket(
        &self,
        id: u64,
        original: &Arc<UdxSocketInner>,
        socket: Arc<UdpSocket>,
        publish: impl FnOnce(Arc<UdpSocket>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut state = self.state.write().await;
        if state.operation.is_some() {
            return Err(unsupported(
                "Windows unicast preparation cannot cover a new or replacement socket",
            ));
        }
        state.sockets.retain(|_, socket| socket.strong_count() != 0);
        if state.sockets.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Windows UDX socket registration already exists",
            ));
        }
        let registered = Arc::downgrade(original);
        publish(socket)?;
        state.sockets.insert(id, registered);
        Ok(())
    }

    pub(crate) fn requires_protection(&self) -> bool {
        self.requires_protection.load(Ordering::Acquire)
    }

    pub(crate) async fn resolve(&self, host: &str, port: u16) -> crate::Result<Vec<SocketAddr>> {
        let admission = self.state.clone().read_owned().await;
        if let Some(op) = admission.operation.as_ref() {
            let resolver = op
                .resolver
                .as_ref()
                .ok_or(crate::UdxError::ProtectedDnsUnavailable)?;
            let fence = WindowsResolverFence {
                source: op.source.clone(),
                generation: op.generation,
            };
            fence
                .io(|| Ok(()))
                .map_err(|_| crate::UdxError::ProtectedDnsUnavailable)?;
            // Read admission remains owned through every actual exchange. No OS fallback.
            return resolver
                .resolve(host, port, fence)
                .await
                .map_err(|_| crate::UdxError::ProtectedDnsUnavailable);
        }
        let host = host.to_owned();
        // The actual lookup retains admission if its async caller is cancelled.
        tokio::task::spawn_blocking(move || {
            let result = (host.as_str(), port)
                .to_socket_addrs()
                .map(Iterator::collect);
            drop(admission);
            result
        })
        .await
        .map_err(io::Error::other)?
        .map_err(Into::into)
    }

    pub(crate) async fn reserve_unicast(self: &Arc<Self>, id: u64) -> io::Result<UnicastOwner> {
        let mut state = self.state.write().await;
        let original = Self::original(&state, id)?;
        original.with_open_windows_udp(|_| Ok(()))?;
        let generation = state
            .next_generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Windows socket operation generation exhausted"))?;
        state.next_generation = generation;
        Ok(UnicastOwner {
            source: original
                .source
                .get()
                .ok_or_else(|| unsupported("missing original socket declaration"))?
                .clone(),
            upstream: None,
            reliable: None,
            original: Arc::downgrade(&original),
            manager: self.clone(),
            id,
            generation,
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn prepare_unicast(
        &self,
        owner: &UnicastOwner,
        peer: SocketAddr,
        actors: Option<[UdpActorOriginal; 2]>,
    ) -> io::Result<()> {
        let mut state = self.state.write().await;
        if owner.closed.load(Ordering::Relaxed) || owner.generation <= state.last_started_generation
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows socket reservation is closed or stale",
            ));
        }
        if state.operation.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a Windows socket operation still owns cleanup",
            ));
        }
        let original = Self::original(&state, owner.id)?;
        if !owner.original.ptr_eq(&Arc::downgrade(&original)) {
            return Err(unsupported("original UDP socket replaced"));
        }
        // The registry gate comes first, followed by the logical socket fence.
        // Close takes only the latter. No await occurs inside the fence.
        let mut change = |selected: Option<&Arc<super::admission::Reliable>>| {
            original.with_open_windows_udp(|socket| {
            let local=socket.local_addr()?;
            let family=unicast_family(socket,local,peer)?;
            if native::get(socket.as_socket(),family)? != 0 {return Err(unsupported("selected reliable original already has an outgoing interface"));}
            let path=Path::lookup(local,peer)?;
            let source=original.source.get().ok_or_else(||unsupported("missing original socket declaration"))?;
            let mut commit=|slots:Vec<super::admission::ActorSlot>, mut originals:Vec<NativeOriginal>| source.apply_actor_group(owner.generation,peer,selected,owner.upstream.as_ref(),slots,||!owner.closed.load(Ordering::Acquire),|| {
                state.last_started_generation=owner.generation;
                let operation=state.operation.insert(Operation {resolver:None,source:source.clone(),debts:Batch::new(),id:owner.id,generation:owner.generation,socket:socket.clone(),family,path,applied:false});
                self.requires_protection.store(true,Ordering::Release);
                originals.insert(0,NativeOriginal{socket:socket.clone(),family,path});
                operation.debts.prepare(originals)?;
                if native::get(socket.as_socket(),family)? != path.index || Path::lookup(local,peer)? != path {return Err(unsupported("selected reliable original changed during DHT preparation"));}
                operation.applied=true;
                Ok(())
            });
            let Some(pair)=actors.as_ref() else {return commit(Vec::new(),Vec::new())};
            if !peer.is_ipv4() || !pair[0].epoch.ptr_eq(&pair[1].epoch) {return Err(unsupported("DHT requires a selected IPv4 physical interface and matching actor generation"));}
            let one=pair[0].original.upgrade().ok_or_else(||unsupported("DHT client original retired"))?;
            let two=pair[1].original.upgrade().ok_or_else(||unsupported("DHT server original retired"))?;
            if Arc::ptr_eq(&one,&two) {return Err(unsupported("duplicate DHT original"));}
            let mut slots=Vec::new();
            for (inner,w) in [(&one,&pair[0]),(&two,&pair[1])] {
                let source=inner.source.get().ok_or_else(||unsupported("missing DHT original source"))?;
                // Reject cross-manager originals before taking any of their lifecycle
                // locks. The registry write owner serializes every local preparation.
                if !source.belongs_to(&self.admission) {return Err(unsupported("foreign DHT original"));}
                slots.push((source.clone(),w.epoch.clone()));
            }
            // A reliable connection may share either DHT original. Keep separate
            // producer identities and apply/restore the original's option just once.
            let native=|sock:&Arc<UdpSocket>| -> io::Result<NativeOriginal> {
                let bound=sock.local_addr()?;let f=unicast_family(sock,bound,peer)?;
                let dht_path=Path::lookup(bound,peer)?;
                if dht_path!=path{return Err(unsupported("DHT original uses a different physical path"));}
                Ok(NativeOriginal{socket:sock.clone(),family:f,path:dht_path})
            };
            if Arc::ptr_eq(&one,&original) {two.with_open_windows_udp(|other|commit(slots,vec![native(other)?]))}
            else if Arc::ptr_eq(&two,&original) {one.with_open_windows_udp(|other|commit(slots,vec![native(other)?]))}
            else {one.with_open_windows_udp(|first|two.with_open_windows_udp(|second|commit(slots,vec![native(first)?,native(second)?])))}
        })
        };
        match &owner.reliable {
            Some(proof) => proof.with_current(&original, peer, |p| change(Some(p))),
            None => change(None),
        }
    }

    fn original(state: &State, id: u64) -> io::Result<Arc<UdxSocketInner>> {
        state
            .sockets
            .get(&id)
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "original UDX socket is closed or no longer registered",
                )
            })
    }

    async fn release_unicast(&self, owner: &UnicastOwner) -> io::Result<bool> {
        let mut state = self.state.write().await;
        // Fence a queued prepare for this reservation without affecting another owner.
        owner.closed.store(true, Ordering::Relaxed);
        let Some(operation) = &mut state.operation else {
            return Ok(true);
        };
        if operation.id != owner.id || operation.generation != owner.generation {
            return Ok(false);
        }
        let source = operation.source.clone();
        if !source.restore(owner.generation, || operation.debts.restore())? {
            return Ok(false);
        }
        state.operation = None;
        self.requires_protection.store(false, Ordering::Release);
        Ok(true)
    }
}

fn unicast_family(socket: &UdpSocket, local: SocketAddr, peer: SocketAddr) -> io::Result<Family> {
    // Directed broadcasts cannot rely on a unicast socket option. Refuse any
    // socket allowed to transmit broadcast, as well as explicitly non-unicast peers.
    if peer.port() == 0
        || peer.ip().is_unspecified()
        || peer.ip().is_multicast()
        || peer.ip().is_loopback()
    {
        return Err(unsupported(
            "Windows unicast preparation requires a physical unicast peer",
        ));
    }
    match (local.ip(), peer.ip()) {
        (IpAddr::V4(_), IpAddr::V4(peer)) if !peer.is_broadcast() && !socket.broadcast()? => {
            Ok(Family::V4)
        }
        (IpAddr::V6(_), IpAddr::V6(peer))
            if peer.to_ipv4_mapped().is_none() && socket2::SockRef::from(socket).only_v6()? =>
        {
            Ok(Family::V6)
        }
        _ => Err(unsupported(
            "Windows unicast preparation requires a same-family single-stack UDP socket",
        )),
    }
}
#[cfg(test)]
mod connected_reliable_tests {
    use super::*;
    use crate::UdxRuntime;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Real stream registration/payload/migration with an in-memory change callback.
    // No Windows route or socket interface option is installed by this case.
    #[tokio::test(flavor = "current_thread")]
    async fn pinned_original_stream_drains_bytes_and_rejects_foreign_migration_before_demux_change()
    {
        let a = UdxRuntime::new().unwrap();
        let b = UdxRuntime::new().unwrap();
        let bind = "127.0.0.1:0".parse().unwrap();
        let sb = b.create_socket().await.unwrap();
        sb.bind(bind).await.unwrap();
        let peer = sb.local_addr().await.unwrap();
        let sa = a.create_bounded_udp(Default::default(), peer).unwrap();
        sa.bind(bind).await.unwrap();
        let outside = b.create_socket().await.unwrap();
        outside.bind(bind).await.unwrap();
        let tx = a.create_stream(11).await.unwrap();
        let rx = b.create_stream(12).await.unwrap();
        tx.connect(&sa, 12, peer).await.unwrap();
        rx.connect(&sb, 11, sa.local_addr().await.unwrap())
            .await
            .unwrap();
        let mut tx = tx.into_async_stream();
        let mut rx = rx.into_async_stream();
        let mut ca = tx.take_setup_cleanup().unwrap();
        let mut cb = rx.take_setup_cleanup().unwrap();
        let control = tx.control();
        let snap = control.route_snapshot().unwrap();
        let lifetime = Arc::new(AtomicBool::new(false));
        let reservation = control
            .reserve_original_reliable(&snap, Arc::downgrade(&lifetime))
            .await
            .unwrap();
        let owner = &reservation.owner;
        let original = owner.original.upgrade().unwrap();
        let proof = owner.reliable.as_ref().unwrap();
        let applied = proof.with_current(&original, peer, |route| {
            owner.source.apply_watched(
                owner.generation,
                peer,
                Some(route),
                owner.upstream.as_ref(),
                || !owner.closed.load(Ordering::Acquire),
                || Ok(()),
            )
        });
        let exercise = tokio::time::timeout(Duration::from_secs(5), async {
            let blocked = control.change_remote(&outside, 12, peer).is_err();
            let intact = control
                .socket_for_route(&snap)
                .is_some_and(|s| s.is_same_socket(&sa));
            let (send, read) = tokio::join!(tx.write_all(b"alive"), async {
                let mut bytes = [0; 5];
                rx.read_exact(&mut bytes).await.map(|_| bytes)
            });
            (blocked, intact, send, read)
        })
        .await;
        let restored = owner.source.restore(owner.generation, || Ok(true));
        let moved = control.change_remote(&outside, 12, peer).is_ok();
        let stale: io::Result<()> = proof.with_current(&original, peer, |_| {
            panic!("stale reservation reached mutation")
        });
        ca.request_destroy();
        cb.request_destroy();
        drop(tx);
        drop(rx);
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(ca.destroy_and_join(), cb.destroy_and_join())
        })
        .await;
        sa.close().await.unwrap();
        sb.close().await.unwrap();
        outside.close().await.unwrap();
        assert!(applied.is_ok());
        let (blocked, intact, send, read) = exercise.expect("bounded loopback exchange");
        assert!(blocked && intact && send.is_ok());
        assert_eq!(read.unwrap(), *b"alive");
        assert!(matches!(restored, Ok(true)) && moved && stale.is_err());
        assert!(matches!(closed, Ok((Ok(()), Ok(())))));
    }
}
