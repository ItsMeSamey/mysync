//! One packet at a time on the exact original Wintun session.
use super::*;
use centeral_sdk::vpn::{ClientConfiguration, PacketDirection};
use std::{
    io,
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const MAX_WINTUN_PACKET_BYTES: usize = 0xffff;
pub const MAX_WINTUN_READ_WAIT: Duration = Duration::from_millis(25);
// Next power of two above one maximum Centeral packet batch plus ring overhead.
const RING_CAPACITY: u32 = 256 * 1024;

#[derive(Debug)]
pub enum PacketError {
    ForeignSession,
    AdapterUnavailable,
    Revoked,
    ConfigMismatch,
    AlreadyOpen,
    Stopped,
    CleanupPending,
    InvalidPacket,
    Native(io::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketReceive {
    Packet(usize),
    Empty,
    Discarded,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketSend {
    Sent,
    Full,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketReadiness {
    Readable,
    Timeout,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketStop {
    ForeignSession,
    CleanupPending,
    Closed,
}

/// One original lease per helper. Lookup and sealing stay independent of the
/// lock that serializes native packet operations and adapter/session removal.
pub(super) struct OriginalAdmission(Mutex<Option<(LeaseBinding, PacketAdmission)>>);

impl OriginalAdmission {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(super) fn bind(&self, binding: LeaseBinding) {
        let mut original = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(original.is_none());
        *original = Some((binding, PacketAdmission::default()));
    }

    pub(super) fn lookup(
        &self,
        binding: &LeaseBinding,
    ) -> Result<Option<PacketAdmission>, PacketStop> {
        let original = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match original.as_ref() {
            Some((exact, admission)) if exact == binding => Ok(Some(admission.clone())),
            Some(_) => Err(PacketStop::ForeignSession),
            None => Ok(None),
        }
    }

    pub(super) fn seal(&self, binding: &LeaseBinding) -> Result<bool, PacketStop> {
        let Some(admission) = self.lookup(binding)? else {
            return Ok(false);
        };
        admission.seal();
        Ok(true)
    }
}

#[derive(Clone, Default)]
pub(super) struct PacketAdmission(Arc<AtomicBool>);

impl PacketAdmission {
    pub(super) fn seal(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn stopped(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
pub(super) struct SessionKey {
    pub(super) binding: LeaseBinding,
    adapter: AdapterIdentity,
    generation: u64,
    stopped: Arc<AtomicBool>,
    admission: PacketAdmission,
}

impl SessionKey {
    pub(super) fn check_admission(&self) -> Result<(), PacketError> {
        if self.admission.stopped() || self.stopped.load(Ordering::Acquire) {
            Err(PacketError::Revoked)
        } else {
            Ok(())
        }
    }

    pub(super) fn mark_stopped(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    pub(super) fn matches(&self, exact: &Self) -> bool {
        self.binding == exact.binding
            && self.adapter == exact.adapter
            && self.generation == exact.generation
            && Arc::ptr_eq(&self.stopped, &exact.stopped)
    }
}

struct Live<S> {
    key: SessionKey,
    native: S,
    configuration: ClientConfiguration,
    deadline: Instant,
}

enum State<S> {
    Idle,
    Opening,
    Live(Live<S>),
    Ending,
}

pub(super) struct SessionSlot<S> {
    generation: u64,
    admission: PacketAdmission,
    state: State<S>,
}

impl<S> Default for SessionSlot<S> {
    fn default() -> Self {
        Self {
            generation: 0,
            admission: PacketAdmission::default(),
            state: State::Idle,
        }
    }
}

impl<S> SessionSlot<S> {
    pub(super) fn original_admission_stopped(&self) -> bool {
        self.admission.stopped()
    }

    pub(super) fn use_original_admission(&mut self, admission: PacketAdmission) {
        self.admission = admission;
    }

    pub(super) fn before_adapter_release(&mut self) -> Result<(), ReleaseState> {
        self.admission.seal();
        match &self.state {
            State::Live(live) => {
                live.key.mark_stopped();
                Err(ReleaseState::ReferencesNotCleared)
            }
            State::Opening | State::Ending => Err(ReleaseState::CleanupPending),
            State::Idle => Ok(()),
        }
    }
}

fn current(
    configuration: &ClientConfiguration,
    deadline: Instant,
    original_current: &impl Fn() -> bool,
) -> bool {
    Instant::now() < deadline
        && original_current()
        && Instant::now() < deadline
        && SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|now| now.as_secs() < configuration.expires_at_unix_seconds)
}

impl<B: Backend> Slot<B> {
    pub(super) fn start_packets(
        &mut self,
        adapter: AdapterIdentity,
        configuration: ClientConfiguration,
        deadline: Instant,
        original_current: impl Fn() -> bool,
    ) -> Result<SessionKey, PacketError> {
        if self.published != Some(adapter)
            || configuration.digest().ok().as_ref() != Some(&self.binding.config_digest)
        {
            return Err(PacketError::ConfigMismatch);
        }
        if self.packets.admission.stopped() {
            return Err(PacketError::Stopped);
        }
        match &self.packets.state {
            State::Idle => {}
            State::Live(_) => return Err(PacketError::AlreadyOpen),
            _ => return Err(PacketError::CleanupPending),
        }
        let super::State::Owned(handle) = &self.state else {
            return Err(PacketError::AdapterUnavailable);
        };
        let observed = self.backend.identity(handle);
        self.observed.record(observed);
        if observed != Some(adapter)
            || self.observed.unresolved
            || self.observed.identities[1].is_some()
        {
            return Err(PacketError::AdapterUnavailable);
        }
        if !current(&configuration, deadline, &original_current) || self.packets.admission.stopped()
        {
            return Err(PacketError::Revoked);
        }
        let generation = self
            .packets
            .generation
            .checked_add(1)
            .ok_or(PacketError::Stopped)?;
        let key = SessionKey {
            binding: self.binding.clone(),
            adapter,
            generation,
            stopped: Arc::new(AtomicBool::new(false)),
            admission: self.packets.admission.clone(),
        };
        self.packets.generation = generation;
        self.packets.state = State::Opening;
        let native = match self.backend.start_session(handle, RING_CAPACITY) {
            Ok(native) => native,
            Err(error) => {
                // A documented NULL StartSession result transfers no handle.
                self.packets.state = State::Idle;
                return Err(PacketError::Native(error));
            }
        };
        self.packets.state = State::Live(Live {
            key: key.clone(),
            native,
            configuration,
            deadline,
        });
        if self.live_packets(&key, &original_current).is_err() {
            return match self.stop_packets(&key) {
                PacketStop::Closed => Err(PacketError::Revoked),
                _ => Err(PacketError::CleanupPending),
            };
        }
        Ok(key)
    }

    fn live_packets(
        &self,
        key: &SessionKey,
        original_current: &impl Fn() -> bool,
    ) -> Result<&Live<B::Session>, PacketError> {
        let live = match &self.packets.state {
            State::Live(live) if key.matches(&live.key) => live,
            State::Opening | State::Ending => return Err(PacketError::CleanupPending),
            _ => return Err(PacketError::ForeignSession),
        };
        live.key.check_admission()?;
        if !current(&live.configuration, live.deadline, original_current) {
            return Err(PacketError::Revoked);
        }
        live.key.check_admission()?;
        Ok(live)
    }

    pub(super) fn route_packet_session_current(
        &self,
        key: &SessionKey,
        adapter: AdapterIdentity,
        original_current: &impl Fn() -> bool,
    ) -> bool {
        key.adapter == adapter && self.live_packets(key, original_current).is_ok()
    }

    // Hold the native rings for fail-closed link state, but seal every copy
    // of the key. The caller holds ORIGINAL, so in-flight access has drained.
    pub(super) fn seal_retained_packet_session(&self, key: Option<&SessionKey>) -> bool {
        match &self.packets.state {
            State::Idle => key.is_none(),
            State::Live(live) if key.is_none_or(|key| key.matches(&live.key)) => {
                live.key.mark_stopped();
                true
            }
            _ => false,
        }
    }

    pub(super) fn packet_session_retained_and_sealed(&self, key: &SessionKey) -> bool {
        matches!(&self.packets.state, State::Live(live)
            if key.matches(&live.key) && live.key.stopped.load(Ordering::Acquire))
    }

    pub(super) fn receive_packet(
        &self,
        key: &SessionKey,
        output: &mut [u8],
        original_current: impl Fn() -> bool,
    ) -> Result<PacketReceive, PacketError> {
        let live = self.live_packets(key, &original_current)?;
        let result = self
            .backend
            .receive_packet(&live.native, output)
            .map_err(PacketError::Native)?;
        let PacketReceive::Packet(size) = result else {
            return Ok(result);
        };
        let policy = live.configuration.network.validate_packet_policy(
            &output[..size],
            PacketDirection::FromClient,
            live.configuration.access,
        );
        if let Err(error) = self.live_packets(key, &original_current) {
            output[..size].fill(0);
            return Err(error);
        }
        if policy.is_err() {
            output[..size].fill(0);
            return Ok(PacketReceive::Discarded);
        }
        Ok(PacketReceive::Packet(size))
    }

    pub(super) fn send_packet(
        &self,
        key: &SessionKey,
        bytes: &[u8],
        original_current: impl Fn() -> bool,
    ) -> Result<PacketSend, PacketError> {
        let live = self.live_packets(key, &original_current)?;
        live.configuration
            .network
            .validate_packet_policy(bytes, PacketDirection::ToClient, live.configuration.access)
            .map_err(|_| PacketError::InvalidPacket)?;
        // Revocation/expiry and packet policy are all checked before reservation.
        let live = self.live_packets(key, &original_current)?;
        self.backend
            .send_packet(&live.native, bytes)
            .map_err(PacketError::Native)
    }

    pub(super) fn wait_readable(
        &self,
        key: &SessionKey,
        budget: Duration,
        original_current: impl Fn() -> bool,
    ) -> Result<PacketReadiness, PacketError> {
        let live = self.live_packets(key, &original_current)?;
        let duration = budget
            .min(MAX_WINTUN_READ_WAIT)
            .min(live.deadline.saturating_duration_since(Instant::now()));
        let readiness = self
            .backend
            .wait_readable(&live.native, duration)
            .map_err(PacketError::Native)?;
        self.live_packets(key, &original_current)?;
        Ok(readiness)
    }

    pub(super) fn stop_packets(&mut self, key: &SessionKey) -> PacketStop {
        match &self.packets.state {
            State::Live(live) if key.matches(&live.key) => self.end_packets(),
            State::Idle
                if self.binding == key.binding
                    && self.published == Some(key.adapter)
                    && self.packets.generation == key.generation =>
            {
                PacketStop::Closed
            }
            State::Opening | State::Ending
                if self.binding == key.binding && self.packets.generation == key.generation =>
            {
                PacketStop::CleanupPending
            }
            _ => PacketStop::ForeignSession,
        }
    }

    pub(super) fn stop_original_packets(&mut self) -> PacketStop {
        self.packets.admission.seal();
        self.end_packets()
    }

    fn end_packets(&mut self) -> PacketStop {
        match &self.packets.state {
            State::Idle => return PacketStop::Closed,
            State::Opening | State::Ending => return PacketStop::CleanupPending,
            State::Live(live) => live.key.mark_stopped(),
        }
        let State::Live(live) = std::mem::replace(&mut self.packets.state, State::Ending) else {
            unreachable!()
        };
        self.backend.end_session(live.native);
        self.packets.state = State::Idle;
        PacketStop::Closed
    }
}

/// Private exact ring contract for the native adapter and deterministic model.
///
/// # Safety
/// A successful receive grants one readable region until the matching release.
/// A successful allocate grants one non-overlapping writable region until send.
/// Both terminal methods are non-fallible, non-unwinding, and consume only their
/// corresponding original ring grants. No other abstraction exposes these grants.
pub(super) unsafe trait PacketRing {
    fn receive(&self) -> io::Result<Option<(NonNull<u8>, usize)>>;
    unsafe fn release(&self, packet: NonNull<u8>);
    fn allocate(&self, length: u32) -> io::Result<Option<NonNull<u8>>>;
    unsafe fn send(&self, packet: NonNull<u8>);
}

struct ReceiveGrant<'a, R: PacketRing> {
    ring: &'a R,
    pointer: NonNull<u8>,
}
impl<R: PacketRing> Drop for ReceiveGrant<'_, R> {
    fn drop(&mut self) {
        // SAFETY: this unique grant came from the original borrowed ring.
        unsafe { self.ring.release(self.pointer) };
    }
}

pub(super) fn receive_ring(ring: &impl PacketRing, output: &mut [u8]) -> io::Result<PacketReceive> {
    let Some((pointer, size)) = ring.receive()? else {
        return Ok(PacketReceive::Empty);
    };
    let _grant = ReceiveGrant { ring, pointer };
    if !(1..=MAX_WINTUN_PACKET_BYTES.min(output.len())).contains(&size) {
        return Ok(PacketReceive::Discarded);
    }
    // SAFETY: PacketRing guarantees size readable bytes. The caller-owned
    // output cannot alias the private ring grant and size is in its bounds.
    unsafe { ptr::copy_nonoverlapping(pointer.as_ptr(), output.as_mut_ptr(), size) };
    Ok(PacketReceive::Packet(size))
}

pub(super) fn send_ring(ring: &impl PacketRing, bytes: &[u8]) -> io::Result<PacketSend> {
    if !(1..=MAX_WINTUN_PACKET_BYTES).contains(&bytes.len()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let Some(pointer) = ring.allocate(bytes.len() as u32)? else {
        return Ok(PacketSend::Full);
    };
    // SAFETY: this exact fresh allocation has bytes.len() writable bytes,
    // cannot overlap caller memory, and must be sent once. Neither operation
    // can fail or unwind, and there is no callback or cancellation point here.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.as_ptr(), bytes.len());
        ring.send(pointer);
    }
    Ok(PacketSend::Sent)
}
