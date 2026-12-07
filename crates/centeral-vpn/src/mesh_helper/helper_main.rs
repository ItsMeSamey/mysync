//! Fixed-role helper actor. Original route and writer owners survive every ordinary error.
use super::{
    channel::{Reader, Writer},
    protocol::{Failure, Frame},
    role::Invocation,
    spec::{HostBinding, MeshLeaseSpec},
    writer_task::{Command, Event, RetainedWriter},
    writes::{PeerQuiescence, WriteOutcome},
};
use crate::route_executor::allocation::mesh::{MeshRouteLease, Operation, Receipt};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::{Instant, timeout, timeout_at};
use tun_rs::AsyncDevice;
type Result<T> = std::result::Result<T, String>;
const CHANNEL_WRITE: Duration = Duration::from_secs(2);
const HEARTBEAT: Duration = Duration::from_secs(60);

struct Peer {
    spec: MeshLeaseSpec,
    underlays: Vec<std::net::IpAddr>,
    incoming: u64,
    outgoing: u64,
    route_started: bool,
    active: bool,
    stopped: bool,
    dns_live: Arc<std::sync::atomic::AtomicBool>,
}
struct Actor {
    host: HostBinding,
    routes: MeshRouteLease,
    device: Option<Arc<AsyncDevice>>,
    packets: Option<RetainedWriter>,
    reader: Reader,
    writer: Writer,
    peers: BTreeMap<u64, Peer>,
    quiescence: BTreeMap<u64, PeerQuiescence>,
    heartbeat: u64,
    deadline: Instant,
    dns: Option<super::dns_owner::Owner>,
    dns_live: Arc<std::sync::atomic::AtomicBool>,
    dns_announced: bool,
}

/// Before root allocation all errors are ordinary capability/consent errors. Afterwards this
/// function returns only after actual writer join and exact route/TUN closure; unresolved debt
/// stays in this live helper task. Process-crash recovery is a separate journal consumer.
pub(crate) async fn run() -> Result<bool> {
    let mut invocation = Invocation::take_inherited().map_err(|e| e.to_string())?;
    timeout(Duration::from_secs(30), invocation.bootstrap())
        .await
        .map_err(|_| "mesh bootstrap timed out")??;
    let (user, provider_pid, bootstrap, reader, writer) = invocation.into_owned_parts()?;
    let routes = MeshRouteLease::reserve(bootstrap.host.clone(), user, provider_pid)?;
    let mut actor = Actor {
        host: bootstrap.host,
        routes,
        device: None,
        packets: None,
        reader,
        writer,
        peers: BTreeMap::new(),
        quiescence: BTreeMap::new(),
        heartbeat: 0,
        deadline: Instant::now() + HEARTBEAT,
        dns: None,
        dns_live: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        dns_announced: false,
    };
    let exercise = actor
        .serve(
            bootstrap.underlays,
            bootstrap.device_names,
            bootstrap.device_name_aliases,
        )
        .await;
    let cleanup = actor.close().await;
    if cleanup.is_err() {
        return actor.retry_debt(exercise.is_ok()).await;
    }
    actor.finish_closed(exercise.is_ok()).await
}
impl Actor {
    async fn emit(&mut self, frame: Frame) -> Result<()> {
        self.writer.begin(&frame).map_err(|e| e.to_string())?;
        timeout(CHANNEL_WRITE, self.writer.flush())
            .await
            .map_err(|_| "original mesh channel write timed out; delivery unknown")?
            .map_err(|e| e.to_string())
    }
    async fn operation(&mut self, operation: Operation) -> Result<Receipt> {
        self.routes.start(operation)?;
        self.routes.wait().await
    }
    async fn serve(
        &mut self,
        underlays: Vec<std::net::IpAddr>,
        device_names: bool,
        device_name_aliases: bool,
    ) -> Result<()> {
        let Receipt::Prepared(link) = self.operation(Operation::Prepare { underlays }).await?
        else {
            return Err("mesh preparation returned another operation receipt".into());
        };
        let device = self.routes.packet_device().await?;
        // Store both original owners before yielding to either task or channel again.
        self.device = Some(device.clone());
        if device_names {
            self.dns = Some(super::dns_owner::Owner::bind(
                self.host.fields().account,
                device_name_aliases,
            )?);
            self.dns
                .as_mut()
                .unwrap()
                .configure(&self.routes, device.clone(), self.host.fields().account)
                .await?;
        }
        self.packets = Some(RetainedWriter::start(self.host.clone(), device));
        self.emit(Frame::HostOwned {
            host: self.host.fields().lease,
            ifindex: link.index,
            ifname: link.name,
        })
        .await?;
        let mut packet = [0u8; 1281];
        loop {
            if Instant::now() >= self.deadline {
                return Err("original Provider heartbeat expired".into());
            }
            enum Next {
                Frame(std::io::Result<Option<Frame>>),
                Event(Option<Event>),
                Packet(std::io::Result<usize>),
                Dns(Option<super::dns_server::Query>),
            }
            let next = timeout_at(self.deadline, async {
                let device = self.device.as_ref().expect("original mesh packet device");
                let writer = self.packets.as_mut().expect("original mesh writer");
                tokio::select! {
                    frame = self.reader.receive() => Next::Frame(frame),
                    event = writer.next_event() => Next::Event(event),
                    read = device.recv(&mut packet) => Next::Packet(read),
                    query = async { match self.dns.as_mut() { Some(dns)=>dns.next().await,None=>std::future::pending().await } } => Next::Dns(query),
                }
            })
            .await
            .map_err(|_| "original Provider heartbeat expired")?;
            match next {
                Next::Dns(Some(query)) => {
                    if let Some((id, target)) = self.dns.as_mut().unwrap().admit(query)? {
                        let host = self.host.fields().lease;
                        let frame = match target {
                            super::dns_codec::NameTarget::Device(device) => {
                                Frame::NameQuery { host, id, device }
                            }
                            super::dns_codec::NameTarget::Alias(label) => {
                                Frame::NameAliasQuery { host, id, label }
                            }
                        };
                        self.emit(frame).await?;
                    }
                }
                Next::Dns(None) => return Err("original DNS worker ended".into()),
                Next::Frame(Ok(Some(frame))) => {
                    if self.frame(frame).await? {
                        return Ok(());
                    }
                }
                Next::Frame(Ok(None)) => return Err("original Provider channel closed".into()),
                Next::Frame(Err(_)) => return Err("original Provider frame failed".into()),
                Next::Event(Some(event)) => self.event(event).await?,
                Next::Event(None) => return Err("original mesh writer ended".into()),
                Next::Packet(Ok(0)) => return Err("original mesh TUN read ended".into()),
                Next::Packet(Ok(length)) => self.handle_host_packet(&packet[..length]).await?,
                Next::Packet(Err(_)) => return Err("original mesh TUN read failed".into()),
            }
        }
    }
    fn command(&mut self, command: Command) -> Result<()> {
        self.packets
            .as_mut()
            .ok_or("mesh writer absent")?
            .try_command(command)
            .map_err(|(error, _)| error)
    }
    async fn frame(&mut self, frame: Frame) -> Result<bool> {
        match frame {
            Frame::NameAnswer { host, id, answer } if host == self.host.fields().lease => {
                let Some(super::dns_codec::NameTarget::Device(device)) =
                    self.dns.as_ref().and_then(|dns| dns.queried(id))
                else {
                    return Ok(false);
                };
                let reply =
                    checked_name_reply(&self.host, &self.dns_live, &self.peers, *device, answer)?;
                self.dns.as_mut().unwrap().complete(id, reply);
            }
            Frame::NameAliasAnswer {
                host,
                id,
                device,
                answer,
            } if host == self.host.fields().lease => {
                let Some(super::dns_codec::NameTarget::Alias(_)) =
                    self.dns.as_ref().and_then(|dns| dns.queried(id))
                else {
                    return Ok(false);
                };
                let reply =
                    checked_alias_reply(&self.host, &self.dns_live, &self.peers, device, answer)?;
                self.dns.as_mut().unwrap().complete(id, reply);
            }
            Frame::AddPeer { peer, underlays } => {
                let spec = MeshLeaseSpec::new(peer)?;
                if !self.host.accepts(&spec)
                    || self.peers.len() >= 32
                    || self.peers.contains_key(&spec.binding().sequence)
                {
                    return Err("wrong, duplicate or bounded mesh peer request".into());
                }
                let sequence = spec.binding().sequence;
                // Actual writer enrollment precedes any AddPeer native command. A failed
                // root add still has an original writer to join before exact route cleanup.
                self.command(Command::AddPeer(Box::new(spec.clone())))?;
                self.peers.insert(
                    sequence,
                    Peer {
                        spec,
                        underlays,
                        incoming: 0,
                        outgoing: 0,
                        route_started: false,
                        active: false,
                        stopped: false,
                        dns_live: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    },
                );
            }
            Frame::PacketToHost { binding, id, bytes } => {
                let binding = binding.checked().map_err(|e| e.to_string())?;
                let peer = self
                    .peers
                    .get_mut(&binding.sequence)
                    .ok_or("unknown mesh peer packet")?;
                if peer.spec.binding() != binding
                    || !peer.active
                    || peer.stopped
                    || peer.incoming.checked_add(1) != Some(id)
                {
                    return Err("mesh peer packet binding/order/admission changed".into());
                }
                peer.spec.packet(&bytes, true)?;
                self.command(Command::Packet { binding, id, bytes })?;
                self.peers.get_mut(&binding.sequence).unwrap().incoming = id;
            }
            Frame::StopPeer { binding, cutoff } => {
                let binding = binding.checked().map_err(|e| e.to_string())?;
                let peer = self
                    .peers
                    .get_mut(&binding.sequence)
                    .ok_or("unknown mesh peer stop")?;
                if peer.spec.binding() != binding || peer.stopped || cutoff != peer.incoming {
                    return Err("mesh peer stop cutoff or binding changed".into());
                }
                peer.active = false;
                peer.stopped = true;
                peer.dns_live
                    .store(false, std::sync::atomic::Ordering::Release);
                if let Some(dns) = self.dns.as_mut() {
                    dns.retire_device(peer.spec.fields().peer_device);
                }
                self.command(Command::StopPeer { binding, cutoff })?;
            }
            Frame::StopHost { host } if host == self.host.fields().lease => return Ok(true),
            Frame::Heartbeat { host, sequence }
                if host == self.host.fields().lease && sequence > self.heartbeat =>
            {
                if let Some(dns) = self.dns.as_ref() {
                    dns.validate().await?;
                }
                self.heartbeat = sequence;
                self.deadline = Instant::now() + HEARTBEAT;
            }
            _ => return Err("unexpected original mesh control frame".into()),
        }
        Ok(false)
    }
    async fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::PeerAdded(binding) => {
                let peer = self
                    .peers
                    .get(&binding.sequence)
                    .ok_or("original pending peer missing")?;
                if peer.spec.binding() != binding || peer.active {
                    return Err("mesh peer enrollment changed".into());
                }
                if peer.stopped {
                    // Stop arrived before writer enrollment was observed. Its queued FIFO
                    // StopPeer still produces real quiescence, but no root add is dispatched.
                    return Ok(());
                }
                let spec = peer.spec.clone();
                let underlays = peer.underlays.clone();
                self.peers.get_mut(&binding.sequence).unwrap().route_started = true;
                match self
                    .operation(Operation::AddPeer {
                        spec: Box::new(spec),
                        underlays,
                    })
                    .await?
                {
                    Receipt::PeerInstalled(found) if found == binding => {}
                    _ => return Err("wrong original mesh route receipt".into()),
                }
                if Instant::now() >= self.deadline {
                    return Err("Provider expired during native preparation".into());
                }
                if !matches!(self.operation(Operation::Enable).await?, Receipt::Enabled) {
                    return Err("wrong mesh link activation receipt".into());
                }
                self.peers.get_mut(&binding.sequence).unwrap().active = true;
                self.peers
                    .get(&binding.sequence)
                    .unwrap()
                    .dns_live
                    .store(true, std::sync::atomic::Ordering::Release);
                self.dns_live
                    .store(true, std::sync::atomic::Ordering::Release);
                if !self.dns_announced && self.dns.is_some() {
                    self.dns.as_ref().unwrap().validate().await?;
                    self.emit(Frame::NamesConfigured {
                        host: self.host.fields().lease,
                    })
                    .await?;
                    self.dns_announced = true;
                }
                self.emit(Frame::PeerInstalled {
                    binding: binding.into(),
                })
                .await?;
            }
            Event::WriteAck(ack) => {
                let frame = match ack.outcome {
                    WriteOutcome::Written { bytes } => Frame::PacketWritten {
                        binding: ack.binding.into(),
                        id: ack.id,
                        bytes: u16::try_from(bytes)
                            .map_err(|_| "invalid full packet write length")?,
                    },
                    WriteOutcome::Failed(_) => Frame::PacketFailed {
                        binding: ack.binding.into(),
                        id: ack.id,
                    },
                    WriteOutcome::DeliveryUnknown => {
                        return Err("joined write uncertainty is not a successful ACK".into());
                    }
                };
                self.emit(frame).await?;
            }
            Event::PeerQuiesced(receipt) => {
                let binding = receipt.binding();
                let cutoff = receipt.cutoff();
                let peer = self
                    .peers
                    .get(&binding.sequence)
                    .ok_or("original stopping peer missing")?;
                if peer.spec.binding() != binding || !peer.stopped || peer.incoming != cutoff {
                    return Err("original writer quiescence does not match stopped peer".into());
                }
                if peer.route_started {
                    remember_quiescence(&mut self.quiescence, receipt.clone())?;
                    self.routes.record_quiescence(receipt).await?;
                    match self
                        .operation(Operation::RetirePeer { binding, cutoff })
                        .await?
                    {
                        Receipt::PeerClosed(found) if found == binding => {}
                        _ => return Err("wrong mesh peer cleanup receipt".into()),
                    }
                    self.quiescence.remove(&binding.sequence);
                }
                self.command(Command::ForgetPeer { binding, cutoff })?;
                self.peers.remove(&binding.sequence);
                self.emit(Frame::PeerQuiesced {
                    binding: binding.into(),
                    cutoff,
                })
                .await?;
                self.emit(Frame::PeerClosed {
                    binding: binding.into(),
                })
                .await?;
            }
            Event::PeerForgotten(_) => {}
            Event::Rejected { .. } => return Err("original mesh writer rejected a command".into()),
        }
        Ok(())
    }
    async fn handle_host_packet(&mut self, bytes: &[u8]) -> Result<()> {
        // Host broadcasts, transit and traffic for stopped/unconfigured peers are discarded.
        let peer = self
            .peers
            .values_mut()
            .find(|peer| peer.active && !peer.stopped && peer.spec.packet(bytes, false).is_ok());
        let Some(peer) = peer else {
            return Ok(());
        };
        let id = peer
            .outgoing
            .checked_add(1)
            .ok_or("mesh host packet sequence exhausted")?;
        peer.outgoing = id;
        let binding = peer.spec.binding();
        self.emit(Frame::PacketFromHost {
            binding: binding.into(),
            id,
            bytes: bytes.to_vec(),
        })
        .await
    }
    async fn close(&mut self) -> Result<()> {
        quiesce_before_dns(&self.dns_live, &mut self.peers, self.packets.as_mut());
        let mut dns_error = None;
        if let Some(dns) = self.dns.as_mut() {
            dns.stop();
            if let Err(error) = dns.close(&self.routes).await {
                dns_error = Some(error);
            } else {
                self.dns.take();
            }
        }
        let bindings = self.routes.peer_bindings().await;
        let mut receipts = Vec::new();
        let mut errors = dns_error.into_iter().collect::<Vec<_>>();
        if let Some(writer) = &mut self.packets {
            // Without actual join there is no authority to retire any active writer route.
            let joined = writer.join().await?;
            for binding in bindings {
                match self.peers.get(&binding.sequence) {
                    Some(peer) if peer.spec.binding() == binding => {
                        if let Some(receipt) = self.quiescence.get(&binding.sequence) {
                            if receipt.binding() == binding && receipt.cutoff() == peer.incoming {
                                receipts.push(receipt.clone());
                            } else {
                                errors.push("cached original writer quiescence changed".into());
                            }
                        } else {
                            match joined.close_peer(binding, peer.incoming) {
                                Ok(receipt) => {
                                    // Cache before the first fallible root journal/route operation.
                                    // close_peer consumed its exact original writer map entry.
                                    match remember_quiescence(&mut self.quiescence, receipt.clone())
                                    {
                                        Ok(()) => receipts.push(receipt),
                                        Err(error) => errors.push(error),
                                    }
                                }
                                Err(error) => errors.push(error),
                            }
                        }
                    }
                    _ => errors.push("root peer lost its original writer binding".into()),
                }
            }
        } else if !bindings.is_empty() {
            return Err("original root peer exists without its writer".into());
        }
        // A failure for one peer must not skip other independently owned route cleanup.
        for receipt in receipts {
            let binding = receipt.binding();
            let cutoff = receipt.cutoff();
            if let Err(error) = self.routes.record_quiescence(receipt).await {
                errors.push(error);
                continue;
            }
            match self
                .operation(Operation::RetirePeer { binding, cutoff })
                .await
            {
                Ok(Receipt::PeerClosed(found)) if found == binding => {
                    self.quiescence.remove(&binding.sequence);
                }
                Ok(_) => errors.push("wrong exact peer cleanup receipt".into()),
                Err(error) => errors.push(error),
            }
        }
        // Joined worker released its own Arc. Drop this original reader's Arc only now.
        self.device.take();
        match self.operation(Operation::Close).await {
            Ok(Receipt::Closed) => {}
            Ok(_) => errors.push("original mesh host closure receipt absent".into()),
            Err(error) => errors.push(error),
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    async fn finish_closed(&mut self, exercise_ok: bool) -> Result<bool> {
        // A timed-out older ACK may still be partially written. Resume that exact frame
        // before beginning HostClosed; flushing it is not a new packet success.
        let previous = timeout(CHANNEL_WRITE, self.writer.flush()).await;
        let reported = if matches!(previous, Ok(Ok(()))) {
            self.emit(Frame::HostClosed {
                host: self.host.fields().lease,
            })
            .await
            .is_ok()
        } else {
            false
        };
        let channel_closed = self.writer.close_channel().await.is_ok();
        Ok(exercise_ok && reported && channel_closed)
    }
    async fn report_pending(&mut self) {
        // Preserve pending frame offsets; never replace an incompletely emitted ACK.
        if matches!(
            timeout(CHANNEL_WRITE, self.writer.flush()).await,
            Ok(Ok(()))
        ) {
            let _ = self
                .emit(Frame::Failed {
                    host: self.host.fields().lease,
                    peer: None,
                    code: Failure::CleanupPending,
                })
                .await;
        }
    }
    async fn retry_debt(mut self, exercise_ok: bool) -> Result<bool> {
        self.report_pending().await;
        loop {
            match self.reader.receive().await {
                Ok(Some(frame)) => {
                    if retry_requested(&frame, self.host.fields().lease) {
                        // The same stopped actor, cached receipts, operation owner and journal.
                        // Panic/unknown command debt remains an error; this cannot recreate it.
                        if self.close().await.is_ok() {
                            return self.finish_closed(exercise_ok).await;
                        }
                    }
                    // All other commands are rejected while stopped, including new peer,
                    // packet and bootstrap requests. No heartbeat reopens admission.
                    self.report_pending().await;
                }
                Ok(None) | Err(_) => {
                    // One same-owner retry after terminal loss. Do not read a failed/EOF
                    // channel repeatedly, reconnect, or infer closure from missing input.
                    if self.close().await.is_ok() {
                        return self.finish_closed(exercise_ok).await;
                    }
                    return self.retain_lost_channel_debt().await;
                }
            }
        }
    }
    async fn retain_lost_channel_debt(mut self) -> Result<bool> {
        // Live original-channel StopHost retries are supported above. Lost-channel and
        // process-crash recovery are deliberately not implemented by a replacement owner.
        let _ = self.writer.close_channel().await;
        let result = std::future::pending::<Result<bool>>().await;
        drop(self);
        result
    }
}

fn retry_requested(frame: &Frame, host: [u8; 16]) -> bool {
    matches!(frame, Frame::StopHost { host: requested } if *requested == host)
}

fn remember_quiescence(
    cache: &mut BTreeMap<u64, PeerQuiescence>,
    receipt: PeerQuiescence,
) -> Result<()> {
    let sequence = receipt.binding().sequence;
    if let Some(original) = cache.get(&sequence) {
        if original != &receipt {
            return Err("original cached quiescence binding or cutoff changed".into());
        }
        return Ok(());
    }
    if cache.len() >= 32 {
        return Err("original quiescence cache bound reached".into());
    }
    cache.insert(sequence, receipt);
    Ok(())
}

#[cfg(test)]
mod debt_tests {
    use super::*;
    use crate::mesh_helper::{spec::SpecFields, writes::TunWriter};

    fn spec(sequence: u64) -> MeshLeaseSpec {
        MeshLeaseSpec::new(SpecFields {
            version: 1,
            host_lease: [1; 16],
            grant_sequence: sequence,
            lease: [2; 16],
            account: [3; 32],
            local_device: [4; 32],
            peer_device: [5; 32],
            provider_instance: [6; 16],
            session: "owned-debt-test".into(),
            generation: 7,
            policy_revision: 8,
            agreement_digest: [9; 32],
            local: "100.64.1.2".parse().unwrap(),
            peer: "100.64.1.3".parse().unwrap(),
            mtu: 1280,
        })
        .unwrap()
    }
    #[test]
    fn stopped_live_actor_only_accepts_its_original_host_stop_as_retry() {
        let host = [1; 16];
        assert!(retry_requested(&Frame::StopHost { host }, host));
        for frame in [
            Frame::StopHost { host: [2; 16] },
            Frame::Heartbeat { host, sequence: 1 },
            Frame::AddPeer {
                peer: spec(1).fields().clone(),
                underlays: vec!["192.0.2.1".parse().unwrap()],
            },
            Frame::StopPeer {
                binding: spec(1).binding().into(),
                cutoff: 0,
            },
            Frame::PacketToHost {
                binding: spec(1).binding().into(),
                id: 1,
                bytes: vec![0; 20],
            },
        ] {
            assert!(!retry_requested(&frame, host));
        }
    }
    #[test]
    fn original_quiescence_survives_failed_cleanup_and_rejects_changed_retry() {
        // Actual no-write stopped TunWriter tokens. This exercises retained receipt state,
        // not a root journal failure, OS route deletion, or real control-channel recovery.
        let original = spec(1);
        let mut writer = TunWriter::new(original.clone());
        writer.stop(0).unwrap();
        let receipt = writer.quiescence().unwrap();
        let mut cache = BTreeMap::new();
        remember_quiescence(&mut cache, receipt.clone()).unwrap();
        drop(writer);
        // No destructive cache operation precedes a fallible cleanup call. A later attempt
        // uses exactly this saved value without requiring the consumed writer again.
        let first_attempt = cache.get(&1).unwrap().clone();
        let next_attempt = cache.get(&1).unwrap().clone();
        assert_eq!(first_attempt, next_attempt);
        remember_quiescence(&mut cache, next_attempt).unwrap();
        let mut changed = TunWriter::new(original);
        changed.stop(1).unwrap();
        assert!(remember_quiescence(&mut cache, changed.quiescence().unwrap()).is_err());
        assert_eq!(cache.get(&1), Some(&receipt));
        for sequence in 2..=32 {
            let mut writer = TunWriter::new(spec(sequence));
            writer.stop(0).unwrap();
            remember_quiescence(&mut cache, writer.quiescence().unwrap()).unwrap();
        }
        let mut extra = TunWriter::new(spec(33));
        extra.stop(0).unwrap();
        assert!(remember_quiescence(&mut cache, extra.quiescence().unwrap()).is_err());
        assert_eq!(cache.len(), 32);
        assert_eq!(cache.get(&1), Some(&receipt));
    }
}

fn quiesce_before_dns(
    host_live: &Arc<std::sync::atomic::AtomicBool>,
    peers: &mut BTreeMap<u64, Peer>,
    writer: Option<&mut RetainedWriter>,
) {
    host_live.store(false, std::sync::atomic::Ordering::Release);
    for peer in peers.values_mut() {
        peer.dns_live
            .store(false, std::sync::atomic::Ordering::Release);
        peer.active = false;
        peer.stopped = true;
    }
    if let Some(writer) = writer {
        writer.request_stop();
    }
}
fn checked_name_reply(
    host: &HostBinding,
    host_live: &Arc<std::sync::atomic::AtomicBool>,
    peers: &BTreeMap<u64, Peer>,
    device: [u8; 32],
    answer: super::dns_codec::NameAnswer,
) -> Result<super::dns_server::Reply> {
    let live = if let super::dns_codec::NameAnswer::Address(address) = answer {
        if device == host.fields().local_device
            && address == host.fields().local
            && host_live.load(std::sync::atomic::Ordering::Acquire)
        {
            Some(host_live.clone())
        } else {
            let peer = peers
                .values()
                .find(|peer| {
                    peer.spec.fields().peer_device == device && peer.active && !peer.stopped
                })
                .ok_or("DNS answer has no active exact device grant")?;
            if peer.spec.fields().peer != address {
                return Err("DNS answer address differs from exact native device grant".into());
            }
            Some(peer.dns_live.clone())
        }
    } else {
        None
    };
    Ok(super::dns_server::Reply::new(answer, live))
}
fn checked_alias_reply(
    host: &HostBinding,
    host_live: &Arc<std::sync::atomic::AtomicBool>,
    peers: &BTreeMap<u64, Peer>,
    device: Option<[u8; 32]>,
    answer: super::dns_codec::NameAnswer,
) -> Result<super::dns_server::Reply> {
    match (device, answer) {
        (Some(device), super::dns_codec::NameAnswer::Address(_)) => {
            checked_name_reply(host, host_live, peers, device, answer)
        }
        (None, super::dns_codec::NameAnswer::Address(_)) | (Some(_), _) => {
            Err("alias answer device does not match answer kind".into())
        }
        (None, _) => Ok(super::dns_server::Reply::new(answer, None)),
    }
}
#[cfg(test)]
mod name_tests {
    use super::super::{
        dns_codec::NameAnswer,
        spec::{HostFields, SpecFields},
    };
    use super::*;
    #[test]
    fn dns_exact_spec_reply_is_fenced_before_restore_can_wait() {
        let host = HostBinding::new(HostFields {
            version: 1,
            lease: [1; 16],
            account: [2; 32],
            local_device: [3; 32],
            provider_instance: [4; 16],
            local: "100.64.1.1".parse().unwrap(),
            mtu: 1280,
        })
        .unwrap();
        let spec = MeshLeaseSpec::new(SpecFields {
            version: 1,
            host_lease: [1; 16],
            grant_sequence: 1,
            lease: [5; 16],
            account: [2; 32],
            local_device: [3; 32],
            peer_device: [6; 32],
            provider_instance: [4; 16],
            session: "owned-dns".into(),
            generation: 1,
            policy_revision: 1,
            agreement_digest: [7; 32],
            local: host.fields().local,
            peer: "100.64.1.2".parse().unwrap(),
            mtu: 1280,
        })
        .unwrap();
        let gate = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut peers = BTreeMap::from([(
            1,
            Peer {
                spec: spec.clone(),
                underlays: vec![],
                incoming: 0,
                outgoing: 0,
                route_started: true,
                active: true,
                stopped: false,
                dns_live: gate.clone(),
            },
        )]);
        let host_gate = Arc::new(std::sync::atomic::AtomicBool::new(true));
        assert!(
            checked_name_reply(
                &host,
                &host_gate,
                &peers,
                [8; 32],
                NameAnswer::Address(spec.fields().peer)
            )
            .is_err()
        );
        assert!(
            checked_name_reply(
                &host,
                &host_gate,
                &peers,
                [6; 32],
                NameAnswer::Address(host.fields().local)
            )
            .is_err()
        );
        let reply = checked_name_reply(
            &host,
            &host_gate,
            &peers,
            [6; 32],
            NameAnswer::Address(spec.fields().peer),
        )
        .unwrap();
        assert!(
            checked_alias_reply(
                &host,
                &host_gate,
                &peers,
                None,
                NameAnswer::Address(spec.fields().peer)
            )
            .is_err()
        );
        assert!(
            checked_alias_reply(
                &host,
                &host_gate,
                &peers,
                Some([8; 32]),
                NameAnswer::Address(spec.fields().peer)
            )
            .is_err()
        );
        assert!(
            checked_alias_reply(
                &host,
                &host_gate,
                &peers,
                Some([6; 32]),
                NameAnswer::NotFound
            )
            .is_err()
        );
        let alias_reply = checked_alias_reply(
            &host,
            &host_gate,
            &peers,
            Some([6; 32]),
            NameAnswer::Address(spec.fields().peer),
        )
        .unwrap();
        assert_eq!(
            alias_reply.checked(),
            NameAnswer::Address(spec.fields().peer)
        );
        assert_eq!(reply.checked(), NameAnswer::Address(spec.fields().peer));
        // The production synchronous stop helper runs before any DNS restore future is awaited.
        quiesce_before_dns(&host_gate, &mut peers, None);
        assert!(!peers[&1].active && peers[&1].stopped);
        assert!(!host_gate.load(std::sync::atomic::Ordering::Acquire));
        assert!(!gate.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(reply.checked(), NameAnswer::Unavailable);
        assert_eq!(alias_reply.checked(), NameAnswer::Unavailable);
        assert!(
            checked_name_reply(
                &host,
                &host_gate,
                &peers,
                [6; 32],
                NameAnswer::Address(spec.fields().peer)
            )
            .is_err()
        );
    }
}
