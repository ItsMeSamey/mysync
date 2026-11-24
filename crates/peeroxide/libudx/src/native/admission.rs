//! Synchronous admission for one runtime's UDP syscalls. The caller performs
//! OS option changes and conditional restoration; this module owns no OS handle.
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, Weak};

/// Rust drops struct fields in declaration order. Only the second field owns
/// the marker, so its Weak outlives the actual socket destructor. This is an
/// in-process descriptor lifetime observation, not a kernel traffic drain.
pub(super) struct OwnedOriginal<T> {
    resource: T,
    after: Arc<()>,
}
impl<T> OwnedOriginal<T> {
    pub(super) fn new(resource: T) -> Self {
        Self {
            resource,
            after: Arc::new(()),
        }
    }
    pub(super) fn after_drop(&self) -> Weak<()> {
        Arc::downgrade(&self.after)
    }
}
impl<T> std::ops::Deref for OwnedOriginal<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.resource
    }
}

fn refused(s: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, s)
}

#[derive(Default)]
pub(super) struct Admission(RwLock<State>, AtomicUsize);
#[derive(Default)]
struct State {
    // Weak entries do not prolong a socket's life. Tickets retain their source.
    sockets: BTreeMap<u64, Weak<Source>>,
    producers: Vec<Weak<Reliable>>,
    retired_members: Vec<Weak<()>>,
    last_generation: u64,
    active: Option<Operation>,
}
pub(super) type ActorSlot = (Arc<Source>, Weak<RwLock<bool>>);
struct Operation {
    peer: SocketAddr,
    actors: Vec<ActorSlot>,
    original: Weak<Source>,
    generation: u64,
    selected: Option<Weak<Reliable>>,
    sending: bool,
    upstream: Option<Weak<std::sync::atomic::AtomicBool>>,
}

fn upstream_live(flag: Option<&Weak<std::sync::atomic::AtomicBool>>) -> bool {
    flag.is_none_or(|f| {
        f.upgrade()
            .is_some_and(|retired| !retired.load(Ordering::Acquire))
    })
}
pub(super) struct Source {
    memberships: std::sync::Mutex<BTreeMap<(std::net::IpAddr, u32), usize>>,
    gate: Arc<Admission>,
    id: u64,
    destination: Option<SocketAddr>,
}
pub(super) struct Ticket {
    source: Arc<Source>,
    destination: SocketAddr,
    operation: Option<u64>,
    actor: Option<Weak<RwLock<bool>>>,
    producer: Option<Arc<Reliable>>,
}

// A unique root for one installed, candidate, or retained stream sender. ACK,
// retransmit and queued writes clone this root; equal endpoint or UDX id alone
// never identifies the root. The runtime keeps only weak census references.
#[derive(Debug)]
pub(super) struct Reliable {
    upstream: std::sync::OnceLock<Weak<std::sync::atomic::AtomicBool>>,
    source: Weak<Source>,
    retired: std::sync::atomic::AtomicBool,
}
impl Reliable {
    fn unavailable(&self) -> bool {
        self.retired.load(Ordering::Acquire) || !upstream_live(self.upstream.get())
    }
    pub(super) fn end(self: &Arc<Self>) {
        let Some(source) = self.source.upgrade() else {
            return;
        };
        let mut state = source.gate.0.write().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = state.active.as_mut()
            && active
                .selected
                .as_ref()
                .is_some_and(|p| p.ptr_eq(&Arc::downgrade(self)))
        {
            active.sending = false;
            self.retired.store(true, Ordering::Release);
        }
    }
    pub(super) fn allows_migration(self: &Arc<Self>) -> io::Result<()> {
        let source = self
            .source
            .upgrade()
            .ok_or_else(|| refused("reliable source closed"))?;
        let state = source
            .gate
            .0
            .read()
            .map_err(|_| refused("UDP owner unavailable"))?;
        if self.unavailable() || state.active.is_some() {
            return Err(refused("original reliable route is pinned"));
        }
        Ok(())
    }
}
fn matches_producer(a: Option<&Weak<Reliable>>, b: Option<&Arc<Reliable>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.ptr_eq(&Arc::downgrade(b)),
        _ => false,
    }
}
impl Operation {
    fn permits(
        &self,
        source: &Arc<Source>,
        peer: SocketAddr,
        producer: Option<&Arc<Reliable>>,
        actor: Option<&Weak<RwLock<bool>>>,
    ) -> bool {
        if !self.sending
            || !upstream_live(self.upstream.as_ref())
            || !self.actors.iter().all(|(_, e)| {
                e.upgrade()
                    .is_some_and(|f| f.try_read().is_ok_and(|live| *live))
            })
        {
            return false;
        }
        if actor.is_none() && self.original.ptr_eq(&Arc::downgrade(source)) {
            return self.peer == peer && matches_producer(self.selected.as_ref(), producer);
        }
        // The DHT wire parser supports IPv4 peers. A unicast socket option has
        // no coverage for multicast, broadcast, loopback or unspecified traffic.
        let SocketAddr::V4(v4) = peer else {
            return false;
        };
        producer.is_none()
            && v4.port() != 0
            && !v4.ip().is_unspecified()
            && !v4.ip().is_multicast()
            && !v4.ip().is_broadcast()
            && !v4.ip().is_loopback()
            && self
                .actors
                .iter()
                .any(|(s, epoch)| Arc::ptr_eq(s, source) && actor.is_some_and(|a| a.ptr_eq(epoch)))
    }
}

impl Admission {
    pub(super) fn declare(
        self: &Arc<Self>,
        id: u64,
        destination: Option<SocketAddr>,
    ) -> io::Result<Arc<Source>> {
        let mut state = self
            .0
            .write()
            .map_err(|_| refused("socket admission unavailable"))?;
        if state.active.is_some() {
            return Err(refused("socket creation during owned interface operation"));
        }
        state.sockets.retain(|_, v| v.strong_count() != 0);
        if state.sockets.contains_key(&id) {
            return Err(refused("duplicate socket identity"));
        }
        let source = Arc::new(Source {
            memberships: Default::default(),
            gate: self.clone(),
            id,
            destination,
        });
        state.sockets.insert(id, Arc::downgrade(&source));
        Ok(source)
    }
}
impl Source {
    #[cfg(windows)]
    pub(super) fn belongs_to(&self, gate: &Arc<Admission>) -> bool {
        Arc::ptr_eq(&self.gate, gate)
    }
    pub(super) fn ticket(self: &Arc<Self>, destination: SocketAddr) -> io::Result<Ticket> {
        self.ticket_as(destination, None)
    }
    pub(super) fn ticket_as(
        self: &Arc<Self>,
        destination: SocketAddr,
        producer: Option<&Arc<Reliable>>,
    ) -> io::Result<Ticket> {
        self.ticket_with_actor(destination, producer, None)
    }
    pub(super) fn ticket_with_actor(
        self: &Arc<Self>,
        destination: SocketAddr,
        producer: Option<&Arc<Reliable>>,
        actor: Option<Weak<RwLock<bool>>>,
    ) -> io::Result<Ticket> {
        if producer.is_some_and(|p| !p.source.ptr_eq(&Arc::downgrade(self))) {
            return Err(refused("foreign reliable sender"));
        }
        let state = self
            .gate
            .0
            .read()
            .map_err(|_| refused("socket admission unavailable"))?;
        if !state
            .sockets
            .get(&self.id)
            .is_some_and(|slot| slot.ptr_eq(&Arc::downgrade(self)))
        {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "original UDX socket is closed",
            ));
        }
        if self.destination.is_some_and(|d| d != destination) {
            return Err(refused("destination outside socket capability"));
        }
        if producer.is_some_and(|p| p.unavailable()) {
            return Err(refused("retired reliable route"));
        }
        let operation = match &state.active {
            Some(op) if op.permits(self, destination, producer, actor.as_ref()) => {
                Some(op.generation)
            }
            Some(_) => return Err(refused("UDP operation is fenced")),
            None => None,
        };
        #[allow(
            deprecated,
            reason = "try_update requires Rust 1.95; the workspace MSRV is 1.91"
        )]
        {
            self.gate
                .1
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .map_err(|_| refused("datagram count exhausted"))?;
        }
        Ok(Ticket {
            source: self.clone(),
            destination,
            operation,
            actor,
            producer: producer.cloned(),
        })
    }
    pub(super) fn reliable(self: &Arc<Self>) -> io::Result<Option<Arc<Reliable>>> {
        let mut state = self
            .gate
            .0
            .write()
            .map_err(|_| refused("UDP owner unavailable"))?;
        if state.active.is_some()
            || !state
                .sockets
                .get(&self.id)
                .is_some_and(|p| p.ptr_eq(&Arc::downgrade(self)))
        {
            return Err(refused("cannot add reliable sender now"));
        }
        state.producers.retain(|p| p.strong_count() != 0);
        let p = Arc::new(Reliable {
            upstream: Default::default(),
            source: Arc::downgrade(self),
            retired: false.into(),
        });
        state.producers.push(Arc::downgrade(&p));
        Ok(Some(p))
    }
    pub(super) fn membership(
        self: &Arc<Self>,
        group: std::net::IpAddr,
        interface: u32,
        join: bool,
        change: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let state = self
            .gate
            .0
            .write()
            .map_err(|_| refused("unavailable admission"))?;
        if !state
            .sockets
            .get(&self.id)
            .is_some_and(|slot| slot.ptr_eq(&Arc::downgrade(self)))
        {
            return Err(refused("original closed before membership change"));
        }
        if self.destination.is_some() || state.active.is_some() {
            return Err(refused("multicast on a unicast-only source"));
        }
        let mut members = self
            .memberships
            .lock()
            .map_err(|_| refused("membership state unavailable"))?;
        let key = (group, interface);
        let count = members.get(&key).copied().unwrap_or(0);
        let next = if join {
            count
                .checked_add(1)
                .ok_or_else(|| refused("multicast membership count exhausted"))?
        } else {
            count.saturating_sub(1)
        };
        change()?;
        // Keep the count of successful memberships even if a wildcard follows
        // a different interface on a later call. A successful leave accounts
        // for at most one join on the same requested key.
        if next == 0 {
            members.remove(&key);
        } else {
            members.insert(key, next);
        }
        Ok(())
    }
    fn has_memberships(&self) -> bool {
        self.memberships
            .lock()
            .map_or(true, |members| !members.is_empty())
    }
    // Generation uniqueness and cleanup authority come from the retained
    // UnicastOwner. Unsupported admission leaves ordinary sends untouched.
    pub(super) fn apply(
        self: &Arc<Self>,
        generation: u64,
        peer: SocketAddr,
        change: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.apply_for(generation, peer, None, change)
    }
    pub(super) fn apply_for(
        self: &Arc<Self>,
        generation: u64,
        peer: SocketAddr,
        selected: Option<&Arc<Reliable>>,
        change: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.apply_live(generation, peer, selected, || true, change)
    }
    pub(super) fn apply_live(
        self: &Arc<Self>,
        generation: u64,
        peer: SocketAddr,
        selected: Option<&Arc<Reliable>>,
        live: impl FnOnce() -> bool,
        change: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.apply_watched(generation, peer, selected, None, live, change)
    }
    pub(super) fn apply_watched(
        self: &Arc<Self>,
        generation: u64,
        peer: SocketAddr,
        selected: Option<&Arc<Reliable>>,
        upstream: Option<&Weak<std::sync::atomic::AtomicBool>>,
        live: impl FnOnce() -> bool,
        change: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.apply_actor_group(
            generation,
            peer,
            selected,
            upstream,
            Vec::new(),
            live,
            change,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_actor_group(
        self: &Arc<Self>,
        generation: u64,
        peer: SocketAddr,
        selected: Option<&Arc<Reliable>>,
        upstream: Option<&Weak<std::sync::atomic::AtomicBool>>,
        actors: Vec<ActorSlot>,
        live: impl FnOnce() -> bool,
        change: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut state = self
            .gate
            .0
            .write()
            .map_err(|_| refused("socket admission unavailable"))?;
        state.sockets.retain(|_, v| v.strong_count() != 0);
        state.retired_members.retain(|raw| raw.strong_count() != 0);
        if !state.retired_members.is_empty() {
            return Err(refused("closed multicast original still owns an OS socket"));
        }
        if !live() || !upstream_live(upstream) {
            return Err(refused("reservation revoked before native change"));
        }
        state.producers.retain(|p| p.strong_count() != 0);
        if state.producers.len() != usize::from(selected.is_some())
            || selected.is_some_and(|p| {
                p.unavailable()
                    || !p.source.ptr_eq(&Arc::downgrade(self))
                    || !state.producers[0].ptr_eq(&Arc::downgrade(p))
            })
        {
            return Err(refused(
                "another retained or staged reliable producer exists",
            ));
        }
        if state.active.is_some()
            || generation <= state.last_generation
            || self.gate.1.load(Ordering::Acquire) != 0
            || (self.destination != Some(peer)
                && !(self.destination.is_none() && !actors.is_empty() && selected.is_some()))
            || self.has_memberships()
            || actors.iter().any(|(actor, _)| actor.has_memberships())
            || state.sockets.len() != 1 + actors.iter().filter(|(s, _)| s.id != self.id).count()
            || actors.iter().enumerate().any(|(i, (s, e))| {
                actors[..i].iter().any(|(prior, _)| prior.id == s.id)
                    || !state
                        .sockets
                        .get(&s.id)
                        .is_some_and(|v| v.ptr_eq(&Arc::downgrade(s)))
                    || !e.upgrade().is_some_and(|l| l.try_read().is_ok_and(|v| *v))
            })
            || !state
                .sockets
                .get(&self.id)
                .is_some_and(|v| v.ptr_eq(&Arc::downgrade(self)))
        {
            return Err(refused(
                "UDP owners or pending sends do not establish a single bounded destination",
            ));
        }
        if let Some(p) = selected {
            if let Some(previous) = p.upstream.get() {
                if !upstream.is_some_and(|now| previous.ptr_eq(now)) {
                    return Err(refused(
                        "reliable producer belongs to another Provider generation",
                    ));
                }
            } else if let Some(now) = upstream {
                p.upstream
                    .set(now.clone())
                    .map_err(|_| refused("reliable generation already assigned"))?;
            }
        }
        state.last_generation = generation;
        state.active = Some(Operation {
            peer,
            actors,
            original: Arc::downgrade(self),
            generation,
            sending: false,
            upstream: upstream.cloned(),
            selected: selected.map(Arc::downgrade),
        });
        change()?;
        if !upstream_live(upstream) {
            return Err(refused("Provider owner retired during interface change"));
        }
        let op = state.active.as_mut().unwrap();
        if !op.actors.iter().all(|(_, e)| {
            e.upgrade()
                .is_some_and(|v| v.try_read().is_ok_and(|live| *live))
        }) {
            return Err(refused("DHT actor retired during interface change"));
        }
        op.sending = true;
        Ok(())
    }
    pub(super) fn dns_io<T>(
        self: &Arc<Self>,
        generation: u64,
        io: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let guard = self
            .gate
            .0
            .read()
            .map_err(|_| refused("original runtime admission unavailable"))?;
        let op = guard
            .active
            .as_ref()
            .filter(|o| o.generation == generation && o.original.ptr_eq(&Arc::downgrade(self)))
            .ok_or_else(|| refused("original resolver generation retired"))?;
        let selected = op
            .selected
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| refused("original reliable route retired"))?;
        if selected.unavailable()
            || op.actors.is_empty()
            || !op.permits(self, op.peer, Some(&selected), None)
        {
            return Err(refused("original resolver owner retired"));
        }
        let epochs: Vec<_> = op
            .actors
            .iter()
            .map(|(_, e)| {
                e.upgrade()
                    .ok_or_else(|| refused("DHT epoch owner retired"))
            })
            .collect::<io::Result<_>>()?;
        let held: Vec<_> = epochs
            .iter()
            .map(|e| e.try_read().map_err(|_| refused("DHT epoch retiring")))
            .collect::<io::Result<_>>()?;
        if held.iter().any(|v| !**v) {
            return Err(refused("DHT epoch retired"));
        }
        let result = io();
        drop(held);
        result
    }
    pub(super) fn cancel_operation(
        self: &Arc<Self>,
        generation: u64,
        closed: &std::sync::atomic::AtomicBool,
    ) {
        let mut state = self.gate.0.write().unwrap_or_else(|e| e.into_inner());
        closed.store(true, Ordering::Release);
        if let Some(op) = state.active.as_mut()
            && op.generation == generation
            && op.original.ptr_eq(&Arc::downgrade(self))
        {
            op.sending = false;
        }
    }
    #[cfg(test)]
    pub(super) fn revoke(self: &Arc<Self>) {
        self.revoke_physical(None);
    }
    pub(super) fn revoke_physical(self: &Arc<Self>, physical: Option<Weak<()>>) {
        let mut state = self.gate.0.write().unwrap_or_else(|e| e.into_inner());
        if state
            .sockets
            .get(&self.id)
            .is_some_and(|slot| slot.ptr_eq(&Arc::downgrade(self)))
        {
            state.sockets.remove(&self.id);
            if self.has_memberships()
                && let Some(raw) = physical
            {
                state
                    .retired_members
                    .retain(|other| other.strong_count() != 0);
                state.retired_members.push(raw);
            }
        }
        if let Some(op) = state.active.as_mut()
            && (op.original.ptr_eq(&Arc::downgrade(self))
                || op.actors.iter().any(|(s, _)| Arc::ptr_eq(s, self)))
        {
            op.sending = false;
        }
    }
    pub(super) fn restore(
        self: &Arc<Self>,
        generation: u64,
        restore: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<bool> {
        let mut state = self
            .gate
            .0
            .write()
            .map_err(|_| refused("socket admission unavailable"))?;
        let Some(op) = state.active.as_mut() else {
            return Ok(false);
        };
        if !op.original.ptr_eq(&Arc::downgrade(self)) || op.generation != generation {
            return Ok(false);
        }
        op.sending = false;
        if !restore()? {
            return Ok(false);
        }
        state.active = None;
        Ok(true)
    }
}
impl Ticket {
    #[cfg(test)]
    pub(super) fn syscall<T>(
        &self,
        original: &Arc<Source>,
        destination: SocketAddr,
        f: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        self.syscall_as(original, None, destination, f)
    }
    pub(super) fn syscall_as<T>(
        &self,
        original: &Arc<Source>,
        sender: Option<&Arc<Reliable>>,
        destination: SocketAddr,
        f: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        self.syscall_actor(original, sender, None, destination, f)
    }
    pub(super) fn syscall_actor<T>(
        &self,
        original: &Arc<Source>,
        sender: Option<&Arc<Reliable>>,
        epoch: Option<&RwLock<bool>>,
        destination: SocketAddr,
        f: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let same_actor = match (self.actor.as_ref(), epoch) {
            (None, None) => true,
            (Some(captured), Some(worker)) => std::ptr::eq(captured.as_ptr(), worker),
            _ => false,
        };
        if !same_actor {
            return Err(refused("UDP ticket belongs to another actor"));
        }
        let same_sender = match (self.producer.as_ref(), sender) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        if !same_sender {
            return Err(refused("ticket belongs to another UDP producer"));
        }
        let state = self
            .source
            .gate
            .0
            .read()
            .map_err(|_| refused("socket admission unavailable"))?;
        let current = state.active.as_ref().map(|o| o.generation);
        if !state
            .sockets
            .get(&original.id)
            .is_some_and(|slot| slot.ptr_eq(&Arc::downgrade(original)))
            || !Arc::ptr_eq(original, &self.source)
            || destination != self.destination
            || self.producer.as_ref().is_some_and(|p| p.unavailable())
            || current != self.operation
            || state
                .active
                .as_ref()
                .is_some_and(|op| !op.permits(original, destination, sender, self.actor.as_ref()))
        {
            return Err(refused("stale datagram admission"));
        }
        f() // keep the same lock through the synchronous syscall (and TTL reset)
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.source.gate.1.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    fn addr(p: u16) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 1], p))
    }
    #[test]
    fn unbounded_or_pending_producer_prevents_mutation_and_cancellation_releases_ticket() {
        let runtime = Arc::new(Admission::default());
        let a = runtime.declare(1, Some(addr(7))).unwrap();
        let dht = runtime.declare(2, None).unwrap();
        assert!(
            a.apply(1, addr(7), || panic!("unbounded DHT remained"))
                .is_err()
        );
        assert!(
            dht.apply(1, addr(8), || panic!("arbitrary future destination"))
                .is_err()
        );
        drop(dht);
        let queued = a.ticket(addr(7)).unwrap();
        assert!(
            a.apply(1, addr(7), || panic!("queued datagram survived"))
                .is_err()
        );
        drop(queued);
        let retained_relay = a.reliable().unwrap().unwrap();
        let retry = retained_relay.clone();
        drop(retained_relay);
        assert!(
            a.apply(1, addr(7), || panic!("retained reliable backlog"))
                .is_err()
        );
        drop(retry);
        assert!(
            a.membership(
                std::net::Ipv4Addr::new(239, 1, 1, 1).into(),
                0,
                true,
                || Ok(())
            )
            .is_err()
        );
        a.apply(1, addr(7), || Ok(())).unwrap();
        assert!(runtime.declare(2, None).is_err());
        assert!(a.reliable().is_err());
        assert!(a.ticket(addr(8)).is_err());
        let sending = a.ticket(addr(7)).unwrap();
        let calls = Cell::new(0);
        sending
            .syscall(&a, addr(7), || {
                assert!(runtime.0.try_write().is_err());
                calls.set(1);
                Ok(())
            })
            .unwrap();
        assert_eq!(calls.get(), 1);
        assert!(a.restore(1, || Ok(true)).unwrap());
        assert!(
            sending
                .syscall::<()>(&a, addr(7), || panic!("stale writable retry"))
                .is_err()
        );
        drop(sending);
        assert!(a.apply(1, addr(7), || panic!("old generation")).is_err());
    }
    #[test]
    fn failed_change_or_restore_and_original_loss_retain_exact_cleanup() {
        let runtime = Arc::new(Admission::default());
        let a = runtime.declare(3, Some(addr(9))).unwrap();
        assert!(
            a.apply(5, addr(9), || Err(io::Error::other(
                "partial native change"
            )))
            .is_err()
        );
        assert!(a.ticket(addr(9)).is_err());
        assert!(!a.restore(4, || panic!("stale owner")).unwrap());
        assert!(!a.restore(5, || Ok(false)).unwrap());
        assert!(
            a.restore(5, || Err(io::Error::other("foreign option")))
                .is_err()
        );
        a.revoke();
        assert!(runtime.declare(4, None).is_err());
        assert!(a.restore(5, || Ok(true)).unwrap());
        let b = runtime.declare(3, Some(addr(9))).unwrap();
        b.apply(6, addr(9), || Ok(())).unwrap();
        assert!(!a.restore(6, || panic!("replacement socket")).unwrap());
        let t = b.ticket(addr(9)).unwrap();
        assert!(
            t.syscall::<()>(&a, addr(9), || panic!("foreign token"))
                .is_err()
        );
        b.revoke();
        assert!(
            t.syscall::<()>(&b, addr(9), || panic!("closed sender"))
                .is_err()
        );
        assert!(b.restore(6, || Ok(true)).unwrap());
    }
}

#[cfg(test)]
mod reliable_cases {
    use super::*;
    use std::cell::Cell;
    fn peer() -> SocketAddr {
        ([192, 0, 2, 8], 8120).into()
    }

    #[test]
    fn selected_reliable_backlog_retries_on_original_but_raw_and_standby_cannot_send() {
        let gate = Arc::new(Admission::default());
        let socket = gate.declare(8, Some(peer())).unwrap();
        let route = socket.reliable().unwrap().unwrap();
        let ack = route.clone();
        let backlog = route.clone();
        let standby = socket.reliable().unwrap().unwrap();
        assert!(
            socket
                .apply_for(1, peer(), Some(&route), || panic!(
                    "a different registered producer survived"
                ))
                .is_err()
        );
        drop(standby);
        let pending = socket.ticket_as(peer(), Some(&ack)).unwrap();
        assert!(
            socket
                .apply_for(1, peer(), Some(&route), || panic!(
                    "pending syscall crossed activation"
                ))
                .is_err()
        );
        drop(pending);
        socket
            .apply_for(1, peer(), Some(&route), || Ok(()))
            .unwrap();
        assert!(route.allows_migration().is_err());
        assert!(socket.ticket(peer()).is_err());
        assert!(socket.reliable().is_err());
        let sent = Cell::new(0);
        for sender in [&ack, &backlog] {
            let ticket = socket.ticket_as(peer(), Some(sender)).unwrap();
            ticket
                .syscall_as(&socket, Some(sender), peer(), || {
                    sent.set(sent.get() + 1);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(sent.get(), 2);
        let retry = socket.ticket_as(peer(), Some(&route)).unwrap();
        assert!(socket.restore(1, || Ok(true)).unwrap());
        assert!(route.allows_migration().is_ok());
        assert!(
            retry
                .syscall_as::<()>(&socket, Some(&route), peer(), || panic!(
                    "obsolete writable retry"
                ))
                .is_err()
        );
        drop(retry);
        assert!(socket.ticket_as(peer(), Some(&route)).is_ok());
    }

    #[test]
    fn terminating_selected_route_fences_copied_terminal_sender_through_exact_restoration() {
        let gate = Arc::new(Admission::default());
        let socket = gate.declare(1, Some(peer())).unwrap();
        let route = socket.reliable().unwrap().unwrap();
        route.end(); // Unprotected close still permits ordinary final DESTROY.
        assert!(socket.ticket_as(peer(), Some(&route)).is_ok());
        socket
            .apply_for(1, peer(), Some(&route), || Ok(()))
            .unwrap();
        let terminal = route.clone();
        let pending = socket.ticket_as(peer(), Some(&terminal)).unwrap();
        route.end();
        assert!(
            pending
                .syscall_as::<()>(&socket, Some(&terminal), peer(), || panic!(
                    "retired route sent"
                ))
                .is_err()
        );
        assert!(
            !socket
                .restore(2, || panic!("wrong owner restored"))
                .unwrap()
        );
        assert!(!socket.restore(1, || Ok(false)).unwrap());
        assert!(socket.ticket(peer()).is_err());
        assert!(socket.restore(1, || Ok(true)).unwrap());
        assert!(socket.ticket_as(peer(), Some(&terminal)).is_err());
    }
}

#[cfg(test)]
mod owner_loss_case {
    use super::*;
    #[test]
    fn watched_owner_loss_fences_active_and_queued_prepare_without_restoring_another_generation() {
        let gate = Arc::new(Admission::default());
        let peer: SocketAddr = ([192, 0, 2, 10], 8010).into();
        let s = gate.declare(1, Some(peer)).unwrap();
        let producer = s.reliable().unwrap().unwrap();
        let lost = std::sync::atomic::AtomicBool::new(false);
        s.cancel_operation(1, &lost);
        assert!(
            s.apply_live(
                1,
                peer,
                Some(&producer),
                || !lost.load(Ordering::Acquire),
                || panic!("cancelled native mutation")
            )
            .is_err()
        );
        let active = std::sync::atomic::AtomicBool::new(false);
        s.apply_live(
            2,
            peer,
            Some(&producer),
            || !active.load(Ordering::Acquire),
            || Ok(()),
        )
        .unwrap();
        s.cancel_operation(1, &lost);
        let t = s.ticket_as(peer, Some(&producer)).unwrap();
        assert!(
            t.syscall_as::<()>(&s, None, peer, || panic!(
                "same-socket raw sender borrowed ticket"
            ))
            .is_err()
        );
        t.syscall_as(&s, Some(&producer), peer, || Ok(())).unwrap();
        s.cancel_operation(2, &active);
        assert!(
            t.syscall_as::<()>(&s, Some(&producer), peer, || panic!(
                "send after owner closed"
            ))
            .is_err()
        );
        assert!(!s.restore(1, || panic!("foreign restoration")).unwrap());
        assert!(s.restore(2, || Ok(true)).unwrap());
    }
}

#[cfg(test)]
mod upstream_cases {
    use super::*;
    #[test]
    fn registry_transition_precedes_slow_watcher_and_preserves_cleanup_on_partial_change() {
        let gate = Arc::new(Admission::default());
        let peer: SocketAddr = ([192, 0, 2, 12], 443).into();
        let s = gate.declare(1, Some(peer)).unwrap();
        let p = s.reliable().unwrap().unwrap();
        let retired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::downgrade(&retired);
        s.apply_watched(1, peer, Some(&p), Some(&flag), || true, || Ok(()))
            .unwrap();
        let retry = s.ticket_as(peer, Some(&p)).unwrap();
        retired.store(true, Ordering::Release); // registry mutation; no callback has run
        assert!(s.ticket_as(peer, Some(&p)).is_err());
        assert!(
            retry
                .syscall_as::<()>(&s, Some(&p), peer, || panic!("retry raced watcher"))
                .is_err()
        );
        drop(retry);
        assert!(!s.restore(1, || Ok(false)).unwrap());
        assert!(s.restore(1, || Ok(true)).unwrap());
        assert!(
            s.apply_watched(
                2,
                peer,
                Some(&p),
                Some(&flag),
                || true,
                || panic!("stale prepare")
            )
            .is_err()
        );
        assert!(s.ticket_as(peer, Some(&p)).is_err()); // exact restore cannot revive a retired upstream owner
        drop(p);
        let p = s.reliable().unwrap().unwrap();
        let next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::downgrade(&next);
        assert!(
            s.apply_watched(
                3,
                peer,
                Some(&p),
                Some(&flag),
                || true,
                || {
                    next.store(true, Ordering::Release);
                    Ok(())
                }
            )
            .is_err()
        );
        assert!(s.ticket_as(peer, Some(&p)).is_err());
        assert!(!s.restore(2, || panic!("stale restoration")).unwrap());
        assert!(s.restore(3, || Ok(true)).unwrap());
    }
}

#[cfg(test)]
mod actor_group_cases {
    use super::*;
    fn addr(octet: u8) -> SocketAddr {
        ([192, 0, 2, octet], 4400).into()
    }
    #[test]
    fn only_owned_actor_can_send_to_dynamic_peers_and_stale_queue_cannot_retry() {
        let gate = Arc::new(Admission::default());
        let direct = gate.declare(1, Some(addr(1))).unwrap();
        let c = gate.declare(2, None).unwrap();
        let s = gate.declare(3, None).unwrap();
        let epoch = Arc::new(RwLock::new(true));
        let other = Arc::new(RwLock::new(true));
        let slots = || {
            vec![
                (c.clone(), Arc::downgrade(&epoch)),
                (s.clone(), Arc::downgrade(&epoch)),
            ]
        };
        let group = std::net::Ipv4Addr::new(239, 2, 3, 4).into();
        c.membership(group, 0, true, || Ok(())).unwrap();
        assert!(
            direct
                .apply_actor_group(
                    1,
                    addr(1),
                    None,
                    None,
                    slots(),
                    || true,
                    || panic!("active multicast")
                )
                .is_err()
        );
        c.membership(group, 0, true, || Ok(())).unwrap();
        c.membership(group, 0, false, || Ok(())).unwrap();
        assert!(
            direct
                .apply_actor_group(
                    1,
                    addr(1),
                    None,
                    None,
                    slots(),
                    || true,
                    || panic!("second membership remains")
                )
                .is_err()
        );
        c.membership(group, 0, false, || Ok(())).unwrap();
        let old = c.ticket(addr(2)).unwrap();
        assert!(
            direct
                .apply_actor_group(
                    1,
                    addr(1),
                    None,
                    None,
                    slots(),
                    || true,
                    || panic!("queued raw egress")
                )
                .is_err()
        );
        drop(old);
        direct
            .apply_actor_group(1, addr(1), None, None, slots(), || true, || Ok(()))
            .unwrap();
        assert!(
            s.membership(group, 0, true, || panic!("active option bypass"))
                .is_err()
        );
        assert!(s.ticket(addr(4)).is_err());
        assert!(
            c.ticket_with_actor(addr(3), None, Some(Arc::downgrade(&other)))
                .is_err()
        );
        for (src, peer) in [(&c, addr(4)), (&s, addr(7))] {
            let ticket = src
                .ticket_with_actor(peer, None, Some(Arc::downgrade(&epoch)))
                .unwrap();
            assert!(
                ticket
                    .syscall_actor::<()>(src, None, Some(&other), peer, || panic!(
                        "foreign final sender"
                    ))
                    .is_err()
            );
            ticket
                .syscall_actor(src, None, Some(&epoch), peer, || Ok(()))
                .unwrap();
        }
        let retry = c
            .ticket_with_actor(addr(8), None, Some(Arc::downgrade(&epoch)))
            .unwrap();
        *epoch.write().unwrap() = false;
        assert!(
            retry
                .syscall_actor::<()>(&c, None, Some(&epoch), addr(8), || panic!("retired actor"))
                .is_err()
        );
        assert!(direct.ticket(addr(1)).is_err());
        assert!(!direct.restore(1, || Ok(false)).unwrap());
        assert!(s.ticket(addr(1)).is_err());
        assert!(direct.restore(1, || Ok(true)).unwrap());
        assert!(
            retry
                .syscall_actor::<()>(&c, None, Some(&epoch), addr(8), || panic!(
                    "restored stale work"
                ))
                .is_err()
        );
    }
}

#[cfg(test)]
mod shared_original_cases {
    use super::*;
    fn dest(n: u8) -> SocketAddr {
        ([192, 0, 2, n], 4400).into()
    }
    #[test]
    fn shared_server_uses_distinct_reliable_and_actor_tickets_and_raw_is_refused() {
        let g = Arc::new(Admission::default());
        let server = g.declare(1, None).unwrap();
        let client = g.declare(2, None).unwrap();
        let producer = server.reliable().unwrap().unwrap();
        let live = Arc::new(RwLock::new(true));
        let slots = || {
            vec![
                (server.clone(), Arc::downgrade(&live)),
                (client.clone(), Arc::downgrade(&live)),
            ]
        };
        server
            .apply_actor_group(
                1,
                dest(1),
                Some(&producer),
                None,
                slots(),
                || true,
                || Ok(()),
            )
            .unwrap();
        let direct = server.ticket_as(dest(1), Some(&producer)).unwrap();
        direct
            .syscall_as(&server, Some(&producer), dest(1), || Ok(()))
            .unwrap();
        assert!(server.ticket_as(dest(2), Some(&producer)).is_err());
        assert!(server.ticket(dest(1)).is_err());
        let reply = server
            .ticket_with_actor(dest(2), None, Some(Arc::downgrade(&live)))
            .unwrap();
        reply
            .syscall_actor(&server, None, Some(&live), dest(2), || Ok(()))
            .unwrap();
        drop((reply, direct));
        assert!(server.restore(1, || Ok(true)).unwrap());
        assert!(
            server
                .apply_actor_group(
                    2,
                    dest(1),
                    Some(&producer),
                    None,
                    slots(),
                    || true,
                    || {
                        *live.write().unwrap() = false;
                        Ok(())
                    }
                )
                .is_err()
        );
        assert!(server.ticket_as(dest(1), Some(&producer)).is_err());
        assert!(server.restore(2, || Ok(true)).unwrap());
    }
}

#[cfg(test)]
#[test]
fn retired_joined_original_blocks_until_physical_teardown() {
    let g = Arc::new(Admission::default());
    let peer: SocketAddr = ([192, 0, 2, 4], 9).into();
    let direct = g.declare(1, Some(peer)).unwrap();
    let old = g.declare(2, None).unwrap();
    let raw = Arc::new(OwnedOriginal::new(()));
    let group = std::net::Ipv4Addr::new(239, 1, 2, 3).into();
    old.membership(group, 0, true, || Ok(())).unwrap();
    old.revoke_physical(Some(raw.after_drop()));
    assert!(
        old.membership(group, 0, true, || panic!("revoked join"))
            .is_err()
    );
    assert!(
        direct
            .apply(1, peer, || panic!("still owns descriptor"))
            .is_err()
    );
    drop(raw);
    direct.apply(1, peer, || Ok(())).unwrap();
    assert!(direct.restore(1, || Ok(true)).unwrap());
}

#[cfg(test)]
#[test]
fn group_waits_until_exact_resource_destructor_returns() {
    use std::sync::mpsc::sync_channel;
    struct PausedDrop(
        std::sync::mpsc::SyncSender<()>,
        std::sync::mpsc::Receiver<()>,
    );
    impl Drop for PausedDrop {
        fn drop(&mut self) {
            self.0.send(()).unwrap();
            self.1.recv().unwrap();
        }
    }
    let (start, entered) = sync_channel(0);
    let (resume, finish) = sync_channel(0);
    let descriptor = OwnedOriginal::new(PausedDrop(start, finish));
    let marker = descriptor.after_drop();
    let g = Arc::new(Admission::default());
    let peer: SocketAddr = ([192, 0, 2, 4], 9).into();
    let direct = g.declare(1, Some(peer)).unwrap();
    let old = g.declare(2, None).unwrap();
    old.membership(
        std::net::Ipv4Addr::new(239, 1, 2, 3).into(),
        0,
        true,
        || Ok(()),
    )
    .unwrap();
    old.revoke_physical(Some(marker));
    let closer = std::thread::spawn(move || drop(descriptor));
    entered.recv().unwrap();
    let during = direct.apply(1, peer, || Ok(()));
    resume.send(()).unwrap();
    closer.join().unwrap();
    assert!(during.is_err());
    direct.apply(1, peer, || Ok(())).unwrap();
    assert!(direct.restore(1, || Ok(true)).unwrap());
}
#[cfg(test)]
mod dns_fence_tests {
    use super::*;
    #[test]
    fn only_original_live_actor_group_can_enter_resolver_io() {
        let peer = ([192, 0, 2, 44], 4400).into();
        let g = Arc::new(Admission::default());
        let orig = g.declare(1, None).unwrap();
        let actor = g.declare(2, None).unwrap();
        let producer = orig.reliable().unwrap().unwrap();
        let epoch = Arc::new(RwLock::new(true));
        let actors = || {
            vec![
                (orig.clone(), Arc::downgrade(&epoch)),
                (actor.clone(), Arc::downgrade(&epoch)),
            ]
        };
        orig.apply_actor_group(1, peer, Some(&producer), None, actors(), || true, || Ok(()))
            .unwrap();
        assert_eq!(
            orig.dns_io(1, || {
                assert!(
                    epoch.try_write().is_err(),
                    "actor retirement must wait for original DNS syscall"
                );
                Ok(7)
            })
            .unwrap(),
            7
        );
        let never = || -> io::Result<()> { panic!("stale/foreign DNS syscall") };
        assert!(actor.dns_io(1, never).is_err());
        assert!(orig.dns_io(2, never).is_err());
        *epoch.write().unwrap() = false;
        assert!(orig.dns_io(1, never).is_err());
        assert!(orig.restore(1, || Ok(true)).unwrap());
        assert!(orig.dns_io(1, never).is_err());
    }
}
