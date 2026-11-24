//! One retained host writer. A stopped/joined task proves no further writes, not delivery.
use super::spec::{HostBinding, MAX_PENDING, MeshLeaseSpec, PeerBinding, Result};
use super::writes::{PeerQuiescence, TunWriter, WriteAck};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tun_rs::AsyncDevice;

pub(crate) enum Command {
    AddPeer(Box<MeshLeaseSpec>),
    Packet {
        binding: PeerBinding,
        id: u64,
        bytes: Vec<u8>,
    },
    StopPeer {
        binding: PeerBinding,
        cutoff: u64,
    },
    // Only after the helper owner observed actual exact-route cleanup.
    ForgetPeer {
        binding: PeerBinding,
        cutoff: u64,
    },
}
impl Command {
    fn binding(&self) -> PeerBinding {
        match self {
            Self::AddPeer(spec) => spec.binding(),
            Self::Packet { binding, .. }
            | Self::StopPeer { binding, .. }
            | Self::ForgetPeer { binding, .. } => *binding,
        }
    }
}

pub(crate) enum Event {
    PeerAdded(PeerBinding),
    WriteAck(WriteAck),
    PeerQuiesced(PeerQuiescence),
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "exact forgotten binding is retained for diagnostics after confirmed route and writer retirement"
        )
    )]
    PeerForgotten(PeerBinding),
    Rejected {
        #[cfg_attr(
            not(test),
            expect(
                dead_code,
                reason = "rejected original binding stays attached to its diagnostic; no retry or cleanup authority is inferred"
            )
        )]
        binding: PeerBinding,
        #[expect(
            dead_code,
            reason = "retain the original rejection reason when the owner conservatively stops rather than reporting or replaying it"
        )]
        reason: String,
    },
}
struct PeerWriter {
    spec: MeshLeaseSpec,
    writer: TunWriter,
}
struct State {
    host: HostBinding,
    device: Option<Arc<AsyncDevice>>,
    peers: BTreeMap<u64, PeerWriter>,
    last_sequence: u64,
    unsent: Option<Event>,
    abandoned: Vec<Command>,
    interrupted: Option<(PeerBinding, u64)>,
}

/// No public constructor. Created only after the original worker's successful JoinHandle await.
/// This certifies termination of that task, not success of a cancelled TUN send.
pub(super) struct WriterJoined {
    _private: (),
}

pub(crate) struct JoinedWriter {
    peers: BTreeMap<u64, PeerWriter>,
    proof: WriterJoined,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "retain completed unqueued outcomes after original join; cleanup does not replay acknowledgements"
        )
    )]
    unsent: Option<Event>,
    #[expect(
        dead_code,
        reason = "retain accepted but unexecuted commands after original join; inspection is not required to preserve ownership history"
    )]
    abandoned: Vec<Command>,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "retain interrupted packet identity while cleanup conservatively treats delivery as unknown"
        )
    )]
    interrupted: Option<(PeerBinding, u64)>,
}
impl JoinedWriter {
    /// Consume one original writer after actual task join, including a cancelled send.
    /// The cutoff must be the helper owner's exact last admitted ID for this binding.
    pub(crate) fn close_peer(
        &mut self,
        binding: PeerBinding,
        cutoff: u64,
    ) -> Result<PeerQuiescence> {
        let peer = self
            .peers
            .get_mut(&binding.sequence)
            .ok_or("original joined peer writer missing")?;
        if peer.spec.binding() != binding {
            return Err("joined writer binding changed".into());
        }
        let receipt = peer.writer.close_after_task_join(cutoff, &self.proof)?;
        self.peers.remove(&binding.sequence);
        Ok(receipt)
    }
    #[cfg(test)]
    pub(crate) fn remaining_bindings(&self) -> Vec<PeerBinding> {
        self.peers
            .values()
            .map(|peer| peer.spec.binding())
            .collect()
    }
    /// Already completed but not queued result. Its write outcome remains unchanged.
    #[cfg(test)]
    pub(crate) fn take_unsent(&mut self) -> Option<Event> {
        self.unsent.take()
    }
    /// FIFO commands accepted before stop but never executed; none imply delivery.
    #[cfg(test)]
    #[expect(
        dead_code,
        reason = "test inspection seam for retained unexecuted commands; not used to fabricate completion"
    )]
    pub(crate) fn take_abandoned(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.abandoned)
    }
    /// May have entered send or been stopped immediately before it. No success is inferred.
    #[cfg(test)]
    pub(crate) fn interrupted_packet(&self) -> Option<(PeerBinding, u64)> {
        self.interrupted
    }
}

/// Store in the original helper owner before awaiting. Never abort this worker as cleanup.
/// A caller cancellation retains this handle/state; a panic keeps sticky debt and no proof.
#[must_use]
pub(crate) struct RetainedWriter {
    commands: Option<mpsc::Sender<Command>>,
    events: mpsc::Receiver<Event>,
    stop: watch::Sender<bool>,
    state: Arc<Mutex<State>>,
    task: Option<JoinHandle<()>>,
    task_joined: bool,
    joined: Option<JoinedWriter>,
    join_error: Option<String>,
}
impl RetainedWriter {
    pub(crate) fn start(host: HostBinding, device: Arc<AsyncDevice>) -> Self {
        Self::spawn(State {
            host,
            device: Some(device),
            peers: BTreeMap::new(),
            last_sequence: 0,
            unsent: None,
            abandoned: Vec::new(),
            interrupted: None,
        })
    }
    fn spawn(state: State) -> Self {
        let state = Arc::new(Mutex::new(state));
        let (commands, receive) = mpsc::channel(MAX_PENDING);
        let (send_events, events) = mpsc::channel(MAX_PENDING);
        let (stop, stopped) = watch::channel(false);
        let retained = state.clone();
        let task = tokio::spawn(async move { run(retained, receive, send_events, stopped).await });
        Self {
            commands: Some(commands),
            events,
            stop,
            state,
            task: Some(task),
            task_joined: false,
            joined: None,
            join_error: None,
        }
    }
    /// Rejects without consuming the original command. The owner records the last admitted ID
    /// only on success; retrying an uncertain command is not supported by this actor.
    pub(crate) fn try_command(
        &self,
        command: Command,
    ) -> std::result::Result<(), (String, Command)> {
        if let Command::Packet { id, bytes, .. } = &command
            && (*id == 0 || !(20..=1280).contains(&bytes.len()))
        {
            return Err(("invalid bounded mesh writer packet".into(), command));
        }
        if *self.stop.borrow() || self.joined.is_some() || self.join_error.is_some() {
            return Err(("original mesh writer stopped".into(), command));
        }
        let Some(sender) = &self.commands else {
            return Err(("original mesh writer admission closed".into(), command));
        };
        sender.try_send(command).map_err(|error| {
            (
                "original mesh writer queue closed or full".into(),
                error.into_inner(),
            )
        })
    }
    pub(crate) async fn next_event(&mut self) -> Option<Event> {
        self.events.recv().await
    }
    pub(crate) fn request_stop(&mut self) {
        self.commands.take();
        self.stop.send_replace(true);
    }
    /// Caller may bound this borrowed wait. Timeout leaves the exact task and all states owned.
    /// Stop is separate: normal FIFO StopPeer may quiesce peers while this worker continues.
    pub(crate) async fn join(&mut self) -> Result<&mut JoinedWriter> {
        if let Some(error) = &self.join_error {
            return Err(error.clone());
        }
        if self.joined.is_none() {
            if !self.task_joined {
                let task = self
                    .task
                    .as_mut()
                    .ok_or("original mesh writer task missing")?;
                if let Err(error) = task.await {
                    let error = format!("original mesh writer join failed: {error}");
                    self.join_error = Some(error.clone());
                    self.commands.take();
                    self.stop.send_replace(true);
                    return Err(error);
                }
                self.task_joined = true;
                self.task.take();
            }
            // No await between consuming the completed handle and caching its ownership proof.
            // The task has released this mutex; try_lock cannot cancel ownership transfer.
            let mut state = self
                .state
                .try_lock()
                .map_err(|_| "joined mesh writer state remains borrowed")?;
            state.device.take();
            self.joined = Some(JoinedWriter {
                peers: std::mem::take(&mut state.peers),
                proof: WriterJoined { _private: () },
                unsent: state.unsent.take(),
                abandoned: std::mem::take(&mut state.abandoned),
                interrupted: state.interrupted.take(),
            });
            self.commands.take();
        }
        Ok(self.joined.as_mut().expect("joined result installed"))
    }
}

async fn stopping(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow_and_update() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}
async fn run(
    state: Arc<Mutex<State>>,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    mut stop: watch::Receiver<bool>,
) {
    let mut state = state.lock().await;
    loop {
        let command = tokio::select! {
            biased;
            _ = stopping(&mut stop) => break,
            command = commands.recv() => match command { Some(command) => command, None => break },
        };
        let binding = command.binding();
        let result = match command {
            Command::AddPeer(spec) => add_peer(&mut state, *spec),
            Command::Packet { binding, id, bytes } => {
                let Some(device) = state.device.clone() else {
                    state.unsent = Some(Event::Rejected {
                        binding,
                        reason: "original TUN unavailable".into(),
                    });
                    break;
                };
                state.interrupted = Some((binding, id));
                let Some(peer) = state.peers.get_mut(&binding.sequence) else {
                    state.unsent = Some(Event::Rejected {
                        binding,
                        reason: "original peer writer missing".into(),
                    });
                    break;
                };
                // Cancellation is allowed only on permanent whole-worker stop. The sticky
                // pending ID stays in the original writer until its actual task joins.
                let result = tokio::select! {
                    biased;
                    _ = stopping(&mut stop) => break,
                    result = peer.writer.write(&device, binding, id, &bytes) => result.map(Event::WriteAck),
                };
                state.interrupted = None;
                result
            }
            Command::StopPeer { binding, cutoff } => stop_peer(&mut state, binding, cutoff),
            Command::ForgetPeer { binding, cutoff } => forget_peer(&mut state, binding, cutoff),
        };
        state.unsent = Some(result.unwrap_or_else(|reason| Event::Rejected { binding, reason }));
        // Reserve, then move synchronously: a cancelled queue wait cannot lose an ACK.
        let permit = tokio::select! {
            biased;
            _ = stopping(&mut stop) => break,
            permit = events.reserve() => match permit { Ok(permit) => permit, Err(_) => break },
        };
        permit.send(state.unsent.take().expect("one completed writer result"));
    }
    commands.close();
    while let Ok(command) = commands.try_recv() {
        state.abandoned.push(command);
    }
}
fn add_peer(state: &mut State, spec: MeshLeaseSpec) -> Result<Event> {
    let binding = spec.binding();
    if !state.host.accepts(&spec) || state.host.fields().mtu != spec.fields().mtu {
        return Err("peer writer differs from original native host".into());
    }
    if let Some(peer) = state.peers.get(&binding.sequence) {
        return if peer.spec == spec && peer.writer.quiescence().is_none() {
            Ok(Event::PeerAdded(binding))
        } else {
            Err("original peer writer changed or stopped".into())
        };
    }
    if state.peers.len() >= MAX_PENDING
        || state.last_sequence.checked_add(1) != Some(binding.sequence)
        || state.peers.values().any(|peer| {
            peer.spec.fields().peer_device == spec.fields().peer_device
                || peer.spec.fields().peer == spec.fields().peer
        })
    {
        return Err("peer writer sequence, duplicate or ownership bound invalid".into());
    }
    state.last_sequence = binding.sequence;
    state.peers.insert(
        binding.sequence,
        PeerWriter {
            writer: TunWriter::new(spec.clone()),
            spec,
        },
    );
    Ok(Event::PeerAdded(binding))
}
fn stop_peer(state: &mut State, binding: PeerBinding, cutoff: u64) -> Result<Event> {
    let peer = state
        .peers
        .get_mut(&binding.sequence)
        .ok_or("original peer writer missing")?;
    if peer.spec.binding() != binding {
        return Err("peer stop binding changed".into());
    }
    peer.writer.stop(cutoff)?;
    peer.writer
        .quiescence()
        .map(Event::PeerQuiesced)
        .ok_or_else(|| "original peer write remains pending".into())
}
fn forget_peer(state: &mut State, binding: PeerBinding, cutoff: u64) -> Result<Event> {
    let peer = state
        .peers
        .get(&binding.sequence)
        .ok_or("original peer writer missing")?;
    if peer.spec.binding() != binding
        || peer
            .writer
            .quiescence()
            .is_none_or(|receipt| receipt.binding() != binding || receipt.cutoff() != cutoff)
    {
        return Err("cannot forget an unstopped or mismatched peer writer".into());
    }
    state.peers.remove(&binding.sequence);
    Ok(Event::PeerForgotten(binding))
}

#[cfg(test)]
mod tests {
    use super::super::spec::{HostFields, SpecFields};
    use super::*;
    use std::time::Duration;
    use tokio::sync::oneshot;

    fn host() -> HostBinding {
        HostBinding::new(HostFields {
            version: 1,
            lease: [1; 16],
            account: [3; 32],
            local_device: [4; 32],
            provider_instance: [6; 16],
            local: "100.64.1.2".parse().unwrap(),
            mtu: 1280,
        })
        .unwrap()
    }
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
            session: "owned-writer-test".into(),
            generation: 7,
            policy_revision: 8,
            agreement_digest: [9; 32],
            local: "100.64.1.2".parse().unwrap(),
            peer: "100.64.1.3".parse().unwrap(),
            mtu: 1280,
        })
        .unwrap()
    }
    fn state() -> State {
        State {
            host: host(),
            device: None,
            peers: BTreeMap::new(),
            last_sequence: 0,
            unsent: None,
            abandoned: Vec::new(),
            interrupted: None,
        }
    }
    async fn event(writer: &mut RetainedWriter) -> Result<Event> {
        tokio::time::timeout(Duration::from_secs(1), writer.next_event())
            .await
            .map_err(|_| "writer event timed out")?
            .ok_or_else(|| "writer events ended".into())
    }
    async fn close(writer: &mut RetainedWriter) -> Result<()> {
        writer.request_stop();
        match tokio::time::timeout(Duration::from_secs(1), writer.join()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("actual writer join timed out".into()),
        }
    }
    #[tokio::test]
    async fn fifo_stop_forget_fences_the_old_grant_and_allows_the_next_peer() {
        // Actual worker/queues; no AsyncDevice and no Packet command or OS operation.
        let mut writer = RetainedWriter::spawn(state());
        let binding = spec(1).binding();
        let exercise: Result<()> = async {
            for command in [Command::AddPeer(Box::new(spec(1))), Command::StopPeer { binding, cutoff: 0 },
                Command::ForgetPeer { binding, cutoff: 0 }, Command::AddPeer(Box::new(spec(1))),
                Command::AddPeer(Box::new(spec(2)))] {
                writer.try_command(command).map_err(|(error, _)| error)?;
            }
            let first = matches!(event(&mut writer).await?, Event::PeerAdded(value) if value == binding);
            let second = matches!(event(&mut writer).await?, Event::PeerQuiesced(value)
                if value.binding() == binding && value.cutoff() == 0);
            let third = matches!(event(&mut writer).await?, Event::PeerForgotten(value) if value == binding);
            let fourth = matches!(event(&mut writer).await?, Event::Rejected { binding: value, .. } if value == binding);
            let fifth = matches!(event(&mut writer).await?, Event::PeerAdded(value) if value == spec(2).binding());
            if !(first && second && third && fourth && fifth) { return Err("FIFO ownership results differ".into()); }
            Ok(())
        }.await;
        if let Err(error) = close(&mut writer).await {
            std::mem::forget(writer);
            panic!("{error}; retained original worker; exercise={exercise:?}");
        }
        assert!(exercise.is_ok(), "{exercise:?}");
        let joined = writer.join().await.unwrap();
        assert_eq!(joined.remaining_bindings(), vec![spec(2).binding()]);
        assert!(joined.close_peer(binding, 0).is_err());
        assert_eq!(joined.close_peer(spec(2).binding(), 0).unwrap().cutoff(), 0);
        assert!(joined.remaining_bindings().is_empty());
    }

    #[tokio::test]
    async fn cancelled_write_has_no_ack_and_requires_actual_join_before_closure() {
        // Use TunWriter's existing actual-write-future seam. This is task ownership evidence,
        // not an AsyncDevice cancellation or kernel delivery test.
        let mut initial = state();
        add_peer(&mut initial, spec(1)).unwrap();
        let state = Arc::new(Mutex::new(initial));
        let retained = state.clone();
        let (commands, _receive) = mpsc::channel(MAX_PENDING);
        let (_send_events, events) = mpsc::channel(MAX_PENDING);
        let (stop, mut stopped) = watch::channel(false);
        let (entered, observed) = oneshot::channel();
        let binding = spec(1).binding();
        let task = tokio::spawn(async move {
            let mut state = retained.lock().await;
            let mut bytes = vec![0u8; 20];
            bytes[0] = 0x45;
            bytes[2..4].copy_from_slice(&20u16.to_be_bytes());
            bytes[12..16].copy_from_slice(&[100, 64, 1, 3]);
            bytes[16..20].copy_from_slice(&[100, 64, 1, 2]);
            state.interrupted = Some((binding, 1));
            let peer = state.peers.get_mut(&1).unwrap();
            let pending = async move {
                let _ = entered.send(());
                std::future::pending::<std::io::Result<usize>>().await
            };
            tokio::select! {
                biased;
                _ = stopping(&mut stopped) => {},
                _ = peer.writer.write_result(binding, 1, &bytes, pending) => {},
            }
        });
        let mut writer = RetainedWriter {
            commands: Some(commands),
            events,
            stop,
            state,
            task: Some(task),
            task_joined: false,
            joined: None,
            join_error: None,
        };
        let exercise: Result<()> = async {
            tokio::time::timeout(Duration::from_secs(1), observed)
                .await
                .map_err(|_| "send seam never entered")?
                .map_err(|_| "send observation lost")?;
            if tokio::time::timeout(Duration::from_millis(5), writer.join())
                .await
                .is_ok()
            {
                return Err("pending original task unexpectedly joined".into());
            }
            if writer.task.is_none() || writer.task_joined || writer.joined.is_some() {
                return Err("cancelled borrowed wait lost original task".into());
            }
            Ok(())
        }
        .await;
        if let Err(error) = close(&mut writer).await {
            std::mem::forget(writer);
            panic!("{error}; retained original worker; exercise={exercise:?}");
        }
        assert!(exercise.is_ok(), "{exercise:?}");
        let joined = writer.join().await.unwrap();
        assert_eq!(joined.interrupted_packet(), Some((binding, 1)));
        assert!(joined.take_unsent().is_none());
        assert!(joined.close_peer(binding, 0).is_err());
        assert_eq!(joined.remaining_bindings(), vec![binding]);
        let closure = joined.close_peer(binding, 1).unwrap();
        assert_eq!(closure.binding(), binding);
        assert_eq!(closure.cutoff(), 1);
        assert!(writer.events.try_recv().is_err());
    }
}
