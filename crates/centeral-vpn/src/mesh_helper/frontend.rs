//! Retained, fixed-role native mesh frontend. Comparison inputs are not account authority.
//! The Provider must keep this owner in its retirement slot before handoff, validate live
//! permission/session/route state for each admission, and await actual helper closure.
use super::{
    channel::{Reader, Writer},
    host::RetainedHostWrites,
    protocol::Frame,
    role,
    spec::{HostBinding, MeshLeaseSpec, PeerBinding},
    writes::{PeerQuiescence, WriteAck, WriteOutcome},
};
use std::{
    collections::BTreeMap,
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::time::Instant;

// These are deliberately exhaustive creation inputs for this fixed helper role, not
// extensible returned records or a way to invoke arbitrary native operations.
pub use super::dns_codec::NameAnswer;
pub use super::spec::{HostFields as HostConfig, SpecFields as PeerConfig};
/// Stable account-qualified name. Display only after an actual DNS configuration receipt.
pub fn device_hostname(account: &[u8; 32], device: &[u8; 32]) -> String {
    format!(
        "{}.{}",
        super::dns_codec::identity_label("d-", device),
        super::dns_codec::zone(account)
    )
}
type Result<T> = std::result::Result<T, String>;

/// One-way admission fence shared with the retained Provider control owner.
/// Clones are control references; dropping a temporary clone does not stop a host.
#[derive(Clone, Default)]
pub struct StopSignal(Arc<AtomicBool>);
impl StopSignal {
    pub fn close(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_closed(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    fn commit_open(&self) -> bool {
        self.0
            .compare_exchange(false, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerKey(PeerBinding);
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Delivery {
    Written { bytes: usize },
    Failed,
    UnknownAfterWriterClosure,
}
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Receipt {
    pub peer: PeerKey,
    pub id: u64,
    pub delivery: Delivery,
}
#[non_exhaustive]
pub enum Event {
    NameQuery { id: u64, device: [u8; 32] },
    NameAliasQuery { id: u64, label: String },
    NamesConfigured,
    HelperStarted,
    LocalFrameFlushed,
    HostOwned { ifindex: u32, ifname: String },
    PeerInstalled(PeerKey),
    Packet { peer: PeerKey, bytes: Vec<u8> },
    WriteSettled,
    PeerQuiesced(PeerKey),
    PeerClosed(PeerKey),
    HostClosed,
    CleanupPending,
    HelperFailed,
    ChannelEnded,
}
struct Peer {
    spec: MeshLeaseSpec,
    installed: bool,
    stopping: bool,
    quiesced: bool,
    last_output: u64,
}
struct Channel {
    reader: Reader,
    writer: Writer,
    pending: bool,
    ended: bool,
}
// Packet progress keeps decoded frames inline rather than allocating on every receive.
#[expect(
    clippy::large_enum_variant,
    reason = "hot-path select result retains each decoded frame inline without a per-packet allocation"
)]
enum Progress {
    Flushed,
    Received(Option<Frame>),
}

/// Dropping a borrowed operation never detaches a task. The enclosing Provider
/// retirement owner must retain this value itself until `cleanup_complete()`.
/// `G` is the original counted packet admission, retained through actual write
/// acknowledgement, authenticated writer quiescence, or original child exit.
#[must_use = "retain original helper, channel and counted packets until actual closure"]
pub struct Host<G> {
    binding: HostBinding,
    owner: RetainedHostWrites<G>,
    name_aliases: Option<crate::helper_launcher::NameAliases>,
    aliases_enabled: bool,
    channel: Option<Channel>,
    handoff_started: bool,
    open_queued: bool,
    open_request: Option<Frame>,
    stopped: bool,
    stop_signal: StopSignal,
    owned: bool,
    root_closed: bool,
    peers: BTreeMap<u64, Peer>,
    heartbeat: u64,
}
impl<G> Host<G> {
    /// Explicit ordinary polkit consent; never called by restored policy or peer frames.
    /// The successfully launched child is returned synchronously with no subsequent await.
    pub fn launch(config: HostConfig, stop_signal: StopSignal) -> Result<Self> {
        let binding = HostBinding::new(config)?;
        if stop_signal.is_closed() {
            return Err("native mesh stopped before helper launch".into());
        }
        let (owner, name_aliases) =
            role::launch_original(binding.clone()).map_err(|e| e.to_string())?;
        Ok(Self {
            binding,
            owner,
            name_aliases,
            aliases_enabled: false,
            channel: None,
            handoff_started: false,
            open_queued: false,
            open_request: None,
            stopped: false,
            stop_signal,
            owned: false,
            root_closed: false,
            peers: BTreeMap::new(),
            heartbeat: 0,
        })
    }
    /// Call only after this Host is published into the retained Provider owner.
    pub fn open_channel(&mut self, underlays: Vec<IpAddr>) -> Result<()> {
        self.open_channel_with_device_names(underlays, false)
    }
    /// Explicit account-local DNS opt-in, only before the original host handoff.
    pub fn open_channel_with_device_names(
        &mut self,
        underlays: Vec<IpAddr>,
        device_names: bool,
    ) -> Result<()> {
        self.open_channel_with_name_aliases(underlays, device_names, device_names)
    }
    /// Aliases are offered only when the original launched helper has matching
    /// public installation metadata. Otherwise the exact legacy bootstrap is used.
    pub fn open_channel_with_name_aliases(
        &mut self,
        underlays: Vec<IpAddr>,
        device_names: bool,
        device_name_aliases: bool,
    ) -> Result<()> {
        if self.stopped || self.stop_signal.is_closed() || self.handoff_started {
            return Err("mesh helper handoff already started or stopped".into());
        }
        let frame = Frame::OpenHost {
            device_names,
            device_name_aliases,
            host: self.binding.fields().clone(),
            provider_pid: std::process::id(),
            underlays,
        };
        frame.validate().map_err(|e| e.to_string())?;
        self.handoff_started = true;
        let (reader, writer) =
            role::take_provider_channel(&mut self.owner).map_err(|e| e.to_string())?;
        self.channel = Some(Channel {
            reader,
            writer,
            pending: false,
            ended: false,
        });
        self.open_request = Some(frame);
        Ok(())
    }
    pub fn answer_name(&mut self, id: u64, answer: NameAnswer) -> Result<()> {
        if self.stopped || self.stop_signal.is_closed() {
            return Err("mesh name admission closed".into());
        }
        self.begin(Frame::NameAnswer {
            host: self.binding.fields().lease,
            id,
            answer,
        })
    }
    pub fn answer_alias(
        &mut self,
        id: u64,
        device: Option<[u8; 32]>,
        answer: NameAnswer,
    ) -> Result<()> {
        if !self.name_aliases_enabled() {
            return Err("mesh alias admission closed or unavailable".into());
        }
        self.begin(Frame::NameAliasAnswer {
            host: self.binding.fields().lease,
            id,
            device,
            answer,
        })
    }
    /// Capability accepted for this original opened host, not the current installed path.
    pub fn name_aliases_enabled(&self) -> bool {
        self.aliases_enabled
            && self.open_queued
            && self.owned
            && !self.root_closed
            && !self.stopped
            && !self.stop_signal.is_closed()
    }
    pub fn can_send(&self) -> bool {
        self.channel
            .as_ref()
            .is_some_and(|channel| !channel.pending && !channel.ended)
            && !self.root_closed
    }
    fn begin(&mut self, frame: Frame) -> Result<()> {
        if !self.can_send() {
            return Err("original mesh frame remains pending or channel ended".into());
        }
        let channel = self.channel.as_mut().ok_or("mesh channel missing")?;
        channel.writer.begin(&frame).map_err(|e| e.to_string())?;
        channel.pending = true;
        Ok(())
    }
    /// A helper's HostOwned alone is not native peer readiness.
    pub fn add_peer(&mut self, config: PeerConfig, underlays: Vec<IpAddr>) -> Result<PeerKey> {
        if self.stopped || self.stop_signal.is_closed() || !self.owned || !self.can_send() {
            return Err("mesh host not admitting peers".into());
        }
        let spec = MeshLeaseSpec::new(config)?;
        let frame = Frame::AddPeer {
            peer: spec.fields().clone(),
            underlays,
        };
        frame.validate().map_err(|e| e.to_string())?;
        let binding = spec.binding();
        if !self.owner.ledger().register_peer(spec.clone())? {
            return Err("mesh peer was already enrolled; use its retained receipt".into());
        }
        self.peers.insert(
            binding.sequence,
            Peer {
                spec,
                installed: false,
                stopping: false,
                quiesced: false,
                last_output: 0,
            },
        );
        // Failure after ledger enrollment leaves the same peer owned for Stop/closure.
        self.begin(frame)?;
        Ok(PeerKey(binding))
    }
    fn peer(&mut self, key: PeerKey) -> Result<&mut Peer> {
        self.peers
            .get_mut(&key.0.sequence)
            .filter(|peer| peer.spec.binding() == key.0)
            .ok_or_else(|| "unknown mesh helper peer binding".into())
    }
    pub fn peer_installed(&self, key: PeerKey) -> bool {
        !self.stopped
            && !self.stop_signal.is_closed()
            && self.peers.get(&key.0.sequence).is_some_and(|peer| {
                peer.spec.binding() == key.0 && peer.installed && !peer.stopping
            })
    }
    /// Admission consumes G. Before any I/O rejection drops it; after ledger admission
    /// it remains owned even if frame publication fails. No successful write is inferred.
    pub fn queue_packet(&mut self, peer: PeerKey, bytes: Vec<u8>, counted: G) -> Result<u64> {
        if !self.can_send() || !self.peer_installed(peer) {
            return Err("mesh peer/frame not ready for bounded admission".into());
        }
        let id = self
            .owner
            .ledger()
            .admit(peer.0, bytes.clone(), counted)
            .map_err(|(error, _owner)| error)?;
        self.begin(Frame::PacketToHost {
            binding: peer.0.into(),
            id,
            bytes,
        })?;
        Ok(id)
    }
    /// Closing admission is immediate even if the original outgoing frame must settle first.
    /// Retry this method after LocalFrameFlushed; it preserves the exact write cutoff.
    pub fn stop_peer(&mut self, key: PeerKey) -> Result<()> {
        self.peer(key)?.stopping = true;
        let cutoff = self.owner.ledger().stop_peer(key.0)?;
        self.begin(Frame::StopPeer {
            binding: key.0.into(),
            cutoff,
        })
    }
    pub fn stop_admission(&mut self) {
        self.stop_signal.close();
        self.stopped = true;
        self.owner.ledger().stop_host_admission();
        for peer in self.peers.values_mut() {
            peer.stopping = true;
        }
    }
    /// This is also the explicit same-channel retry after CleanupPending.
    /// It never creates another helper or reopens admission.
    pub fn stop_host(&mut self) -> Result<()> {
        self.stop_admission();
        self.begin(Frame::StopHost {
            host: self.binding.fields().lease,
        })
    }
    pub fn heartbeat(&mut self) -> Result<()> {
        if self.stopped || self.stop_signal.is_closed() {
            return Err("mesh host stopping".into());
        }
        let next = self
            .heartbeat
            .checked_add(1)
            .ok_or("mesh heartbeat exhausted")?;
        self.begin(Frame::Heartbeat {
            host: self.binding.fields().lease,
            sequence: next,
        })?;
        self.heartbeat = next;
        Ok(())
    }
    /// Both directions progress independently; framing offsets remain retained if this
    /// borrowed future is cancelled. LocalFrameFlushed is not remote or native delivery.
    pub async fn progress(&mut self) -> Result<Event> {
        let channel = self.channel.as_mut().ok_or("mesh channel missing")?;
        if channel.ended {
            return Ok(Event::ChannelEnded);
        }
        let progress = tokio::select! {
            received = channel.reader.receive() => received.map(Progress::Received),
            sent = channel.writer.flush(), if channel.pending => sent.map(|()| Progress::Flushed),
        };
        let frame = match progress {
            Ok(Progress::Received(frame)) => frame,
            Ok(Progress::Flushed) => {
                channel.pending = false;
                return Ok(Event::LocalFrameFlushed);
            }
            Err(error) => {
                channel.ended = true;
                self.stop_admission();
                return Err(error.to_string());
            }
        };
        match frame {
            Some(frame) => {
                let result = self.apply(frame);
                if result.is_err() {
                    if let Some(channel) = self.channel.as_mut() {
                        channel.ended = true;
                    }
                    self.stop_admission();
                }
                result
            }
            None => {
                self.channel.as_mut().ok_or("mesh channel missing")?.ended = true;
                self.stop_admission();
                Ok(Event::ChannelEnded)
            }
        }
    }
    fn apply(&mut self, frame: Frame) -> Result<Event> {
        match frame {
            Frame::HelperStarted { provider_pid } => {
                // Hash IO precedes the original final Stop/consent fence. A Stop
                // arriving during this optional check cannot release Open.
                let available = self
                    .name_aliases
                    .take()
                    .is_some_and(|capability| capability.still_current());
                if let Some(mut open) = release_open(
                    &mut self.open_request,
                    provider_pid,
                    std::process::id(),
                    self.stopped,
                    &self.stop_signal,
                )? {
                    let aliases_enabled = bind_name_aliases(&mut open, available);
                    self.begin(open)?;
                    self.aliases_enabled = aliases_enabled;
                    self.open_queued = true;
                }
                Ok(Event::HelperStarted)
            }
            Frame::NameQuery { host, id, device }
                if host == self.binding.fields().lease && self.owned && !self.root_closed =>
            {
                Ok(Event::NameQuery { id, device })
            }
            Frame::NameAliasQuery { host, id, label }
                if host == self.binding.fields().lease && self.name_aliases_enabled() =>
            {
                Ok(Event::NameAliasQuery { id, label })
            }
            Frame::NamesConfigured { host }
                if host == self.binding.fields().lease && self.owned && !self.root_closed =>
            {
                Ok(Event::NamesConfigured)
            }
            Frame::HostOwned {
                host,
                ifindex,
                ifname,
            } if host == self.binding.fields().lease && !self.owned && !self.root_closed => {
                self.owned = true;
                Ok(Event::HostOwned { ifindex, ifname })
            }
            Frame::PeerInstalled { binding } => {
                let key = PeerKey(binding.checked().map_err(|e| e.to_string())?);
                let peer = self.peer(key)?;
                if peer.installed {
                    return Err("duplicate mesh installation receipt".into());
                }
                peer.installed = true;
                Ok(Event::PeerInstalled(key))
            }
            Frame::PacketFromHost { binding, id, bytes } => {
                let key = PeerKey(binding.checked().map_err(|e| e.to_string())?);
                let stopped = self.stopped || self.stop_signal.is_closed();
                let peer = self.peer(key)?;
                if peer.last_output.checked_add(1) != Some(id) || !peer.installed {
                    return Err("mesh output order or installation mismatch".into());
                }
                peer.spec.packet(&bytes, false)?;
                peer.last_output = id;
                // Packets already queued by the original helper can race Stop. Accounted
                // output is discarded, never passed to a retired peer or another grant.
                if stopped || peer.stopping {
                    return Ok(Event::WriteSettled);
                }
                Ok(Event::Packet { peer: key, bytes })
            }
            Frame::PacketWritten { binding, id, bytes } => {
                self.owner.ledger().acknowledge(WriteAck {
                    binding: binding.checked().map_err(|e| e.to_string())?,
                    id,
                    outcome: WriteOutcome::Written {
                        bytes: usize::from(bytes),
                    },
                })?;
                Ok(Event::WriteSettled)
            }
            Frame::PacketFailed { binding, id } => {
                self.owner.ledger().acknowledge(WriteAck {
                    binding: binding.checked().map_err(|e| e.to_string())?,
                    id,
                    outcome: WriteOutcome::Failed("original native write failed".into()),
                })?;
                Ok(Event::WriteSettled)
            }
            Frame::PeerQuiesced { binding, cutoff } => {
                let key = PeerKey(binding.checked().map_err(|e| e.to_string())?);
                self.owner
                    .ledger()
                    .peer_writer_quiesced(PeerQuiescence::from_original_channel(key.0, cutoff))?;
                self.peer(key)?.quiesced = true;
                Ok(Event::PeerQuiesced(key))
            }
            Frame::PeerClosed { binding } => {
                let key = PeerKey(binding.checked().map_err(|e| e.to_string())?);
                let peer = self.peer(key)?;
                if !peer.stopping || !peer.quiesced {
                    return Err("mesh peer closure lacks writer receipt".into());
                }
                self.owner.ledger().forget_quiesced_peer(key.0)?;
                self.peers.remove(&key.0.sequence);
                Ok(Event::PeerClosed(key))
            }
            Frame::HostClosed { host }
                if host == self.binding.fields().lease && !self.root_closed =>
            {
                self.stop_admission();
                self.root_closed = true;
                Ok(Event::HostClosed)
            }
            Frame::Failed { host, peer, code } if host == self.binding.fields().lease => {
                if let Some(peer) = peer {
                    self.peer(PeerKey(peer.checked().map_err(|e| e.to_string())?))?;
                }
                self.stop_admission();
                if code == super::protocol::Failure::CleanupPending {
                    Ok(Event::CleanupPending)
                } else {
                    Ok(Event::HelperFailed)
                }
            }
            _ => Err("unexpected original mesh helper receipt".into()),
        }
    }
    pub fn take_receipts(&mut self) -> Vec<Receipt> {
        self.owner
            .ledger()
            .take_receipts()
            .into_iter()
            .map(|ack| Receipt {
                peer: PeerKey(ack.binding),
                id: ack.id,
                delivery: match ack.outcome {
                    WriteOutcome::Written { bytes } => Delivery::Written { bytes },
                    WriteOutcome::Failed(_) => Delivery::Failed,
                    WriteOutcome::DeliveryUnknown => Delivery::UnknownAfterWriterClosure,
                },
            })
            .collect()
    }
    pub fn pending_writes(&mut self) -> usize {
        self.owner.ledger().pending()
    }
    pub fn has_packet_capacity(&mut self) -> bool {
        !self.stop_signal.is_closed() && self.owner.ledger().has_capacity()
    }
    pub fn cleanup_complete(&self) -> bool {
        (self.root_closed || !self.open_queued) && self.owner.joined_status().is_some()
    }
    pub fn child_exit(&self) -> Option<&str> {
        self.owner.joined_status()
    }
    pub fn native_closed(&self) -> bool {
        self.root_closed
    }
    /// Conservative once Open is queued; no absence inference after a partial write.
    pub fn native_open_possible(&self) -> bool {
        self.open_queued
    }
    pub async fn close_channel(&mut self) -> Result<()> {
        self.stop_admission();
        if let Some(channel) = self.channel.as_mut() {
            channel
                .writer
                .close_channel()
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    /// Actual child exit can settle unknown delivery, but cannot invent HostClosed.
    pub async fn wait_original(&mut self, deadline: Instant) -> Result<bool> {
        if !self.stopped {
            return Err("close mesh admission before waiting for original helper".into());
        }
        if !self.handoff_started {
            self.owner.cancel_unstarted(deadline).await
        } else {
            self.owner.wait_original_helper(deadline).await
        }
    }
}

fn release_open(
    request: &mut Option<Frame>,
    provider_pid: u32,
    expected: u32,
    stopped: bool,
    signal: &StopSignal,
) -> Result<Option<Frame>> {
    if provider_pid == 0 || provider_pid != expected {
        return Err("helper receipt has a different Provider PID".into());
    }
    let original = request
        .take()
        .ok_or("duplicate or unexpected helper start receipt")?;
    Ok(if stopped || !signal.commit_open() {
        None
    } else {
        Some(original)
    })
}

fn bind_name_aliases(open: &mut Frame, available: bool) -> bool {
    if let Frame::OpenHost {
        device_name_aliases,
        ..
    } = open
    {
        *device_name_aliases &= available;
        *device_name_aliases
    } else {
        false
    }
}

#[cfg(test)]
mod consent_tests {
    use super::*;
    #[test]
    fn deferred_open_requires_exact_started_receipt_and_never_dispatches_after_stop() {
        let signal = StopSignal::default();
        let open = Frame::OpenHost {
            device_names: false,
            device_name_aliases: false,
            host: HostConfig {
                version: 1,
                lease: [1; 16],
                account: [2; 32],
                local_device: [3; 32],
                provider_instance: [4; 16],
                local: "100.64.1.1".parse().unwrap(),
                mtu: 1280,
            },
            provider_pid: 42,
            underlays: vec!["192.0.2.1".parse().unwrap()],
        };
        let mut request = Some(open.clone());
        let mut aliases = open.clone();
        if let Frame::OpenHost {
            device_names,
            device_name_aliases,
            ..
        } = &mut aliases
        {
            *device_names = true;
            *device_name_aliases = true;
        }
        let mut unavailable = aliases.clone();
        assert!(!bind_name_aliases(&mut unavailable, false));
        let payload = serde_json::to_value(&unavailable).unwrap();
        assert!(payload.get("device_name_aliases").is_none());
        assert_eq!(payload["device_names"], true);
        assert!(bind_name_aliases(&mut aliases, true));
        assert_eq!(
            serde_json::to_value(&aliases).unwrap()["device_name_aliases"],
            true
        );
        assert!(release_open(&mut request, 43, 42, false, &signal).is_err());
        assert_eq!(request, Some(open.clone()));
        assert!(
            release_open(&mut request, 42, 42, true, &signal)
                .unwrap()
                .is_none()
        );
        assert!(request.is_none());
        assert!(release_open(&mut request, 42, 42, false, &signal).is_err());
        let mut request = Some(open.clone());
        assert_eq!(
            release_open(&mut request, 42, 42, false, &signal).unwrap(),
            Some(open.clone())
        );
        assert!(release_open(&mut request, 42, 42, false, &signal).is_err());
        // A Stop from the shared controller fences a simultaneously ready HelperStarted,
        // even before the worker has copied its stop watch into Host.stopped.
        let alias = signal.clone();
        drop(alias);
        assert!(!signal.is_closed());
        signal.clone().close();
        let mut request = Some(open.clone());
        assert!(
            release_open(&mut request, 42, 42, false, &signal)
                .unwrap()
                .is_none()
        );
        assert!(signal.is_closed());
        // In the other linearization order the already admitted Open remains owned:
        // later Stop cannot turn that operation into proof of no allocation.
        let signal = StopSignal::default();
        let mut request = Some(open.clone());
        let committed = release_open(&mut request, 42, 42, false, &signal).unwrap();
        signal.close();
        assert_eq!(committed, Some(open));
        let started = Frame::HelperStarted { provider_pid: 42 };
        assert!(started.encode(super::super::protocol::Side::Helper).is_ok());
        assert!(
            started
                .encode(super::super::protocol::Side::Provider)
                .is_err()
        );
        assert!(Frame::HelperStarted { provider_pid: 0 }.validate().is_err());
        // Comparison/framing only: no consent, original child exit, or native route is claimed.
    }
}
