//! Original consumer TUN tasks. No task or descriptor is detached by dropping a wait.
use super::spec::{Result, Spec, TunDirection};
use crate::ip_plan::OwnedLinkName;
use std::sync::Arc;
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinHandle,
};
use tun_rs::AsyncDevice;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WriteResult {
    Written { id: u64, bytes: u16 },
    NotAttempted { id: u64 },
}
pub(super) enum IoEvent {
    Packet(Vec<u8>),
    Ack(WriteResult),
    Ended,
}
struct Write {
    id: u64,
    bytes: Vec<u8>,
    polled: bool,
}
struct WriterState {
    device: Option<Arc<AsyncDevice>>,
    current: Option<Write>,
    completed: Option<WriteResult>,
    abandoned: Option<Write>,
    failed: bool,
}
struct ReaderState {
    device: Option<Arc<AsyncDevice>>,
    failed: bool,
}
/// Constructed only after both original task joins and release of their descriptor Arcs.
/// It proves quiescence, not success of an interrupted write or final TUN closure.
pub(super) struct IoJoined {
    allocation: [u8; 16],
    link: OwnedLinkName,
    final_ack: Option<WriteResult>,
    unknown: Option<u64>,
    not_attempted: Option<u64>,
    failed: bool,
}
impl IoJoined {
    pub(super) fn allocation(&self) -> [u8; 16] {
        self.allocation
    }
    pub(super) fn link(&self) -> &OwnedLinkName {
        &self.link
    }
    pub(super) fn take_final_ack(&mut self) -> Option<WriteResult> {
        self.final_ack.take()
    }
    pub(super) fn take_not_attempted(&mut self) -> Option<u64> {
        self.not_attempted.take()
    }
    pub(super) fn unknown(&self) -> Option<u64> {
        self.unknown
    }
    pub(super) fn failed(&self) -> bool {
        self.failed
    }
}
#[must_use = "retain both original TUN tasks through explicit stop and join"]
pub(super) struct TunWorkers {
    allocation: [u8; 16],
    link: OwnedLinkName,
    stop: watch::Sender<bool>,
    commands: Option<mpsc::Sender<Write>>,
    pub(super) packets: mpsc::Receiver<Vec<u8>>,
    pub(super) acks: mpsc::Receiver<WriteResult>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    read_state: Arc<Mutex<ReaderState>>,
    write_state: Arc<Mutex<WriterState>>,
    joined: Option<IoJoined>,
    join_error: Option<String>,
}
impl Drop for TunWorkers {
    fn drop(&mut self) {
        self.request_stop();
    }
}
impl TunWorkers {
    /// Caller stores the returned owner before its next await. No I/O is awaited here.
    pub(super) fn start(spec: Spec, link: OwnedLinkName, device: Arc<AsyncDevice>) -> Result<Self> {
        if device
            .if_index()
            .map_err(|_| "Original consumer TUN index unavailable")?
            != link.index
            || device
                .name()
                .map_err(|_| "Original consumer TUN name unavailable")?
                != link.name
        {
            return Err("Original consumer TUN differs".into());
        }
        let (stop, receiver) = watch::channel(false);
        let (commands, command_rx) = mpsc::channel(1);
        let (packets, packet_rx) = mpsc::channel(1);
        let (acks, ack_rx) = mpsc::channel(1);
        let read_state = Arc::new(Mutex::new(ReaderState {
            device: Some(device.clone()),
            failed: false,
        }));
        let write_state = Arc::new(Mutex::new(WriterState {
            device: Some(device),
            current: None,
            completed: None,
            abandoned: None,
            failed: false,
        }));
        let reader = tokio::spawn(read(
            read_state.clone(),
            spec.clone(),
            packets,
            receiver.clone(),
        ));
        let writer = tokio::spawn(write(write_state.clone(), command_rx, acks, receiver));
        Ok(Self {
            allocation: spec.fields().allocation,
            link,
            stop,
            commands: Some(commands),
            packets: packet_rx,
            acks: ack_rx,
            reader: Some(reader),
            writer: Some(writer),
            read_state,
            write_state,
            joined: None,
            join_error: None,
        })
    }
    /// The helper actor separately permits only one unresolved write ID.
    pub(super) fn enqueue(&self, id: u64, bytes: Vec<u8>) -> Result<()> {
        if *self.stop.borrow() {
            return Err("Original consumer writer stopped".into());
        }
        self.commands
            .as_ref()
            .ok_or("Original consumer command channel closed")?
            .try_send(Write {
                id,
                bytes,
                polled: false,
            })
            .map_err(|_| "Original consumer writer queue unavailable".into())
    }
    pub(super) async fn progress(&mut self) -> IoEvent {
        tokio::select! {
            ack = self.acks.recv() => ack.map_or(IoEvent::Ended, IoEvent::Ack),
            packet = self.packets.recv() => packet.map_or(IoEvent::Ended, IoEvent::Packet),
        }
    }
    pub(super) fn request_stop(&self) {
        self.stop.send_replace(true);
    }
    pub(super) fn ended(&self) -> bool {
        self.reader.as_ref().is_none_or(JoinHandle::is_finished)
            || self.writer.as_ref().is_none_or(JoinHandle::is_finished)
    }
    /// No producer waits for output capacity once Stop is persistent. Completed but
    /// unqueued acknowledgements remain in WriterState and transfer only after join.
    pub(super) async fn join(&mut self) -> Result<&mut IoJoined> {
        self.request_stop();
        if self.joined.is_none() {
            for task in [&mut self.reader, &mut self.writer] {
                if let Some(original) = task.as_mut() {
                    if original.await.is_err() {
                        self.join_error = Some("Original consumer I/O task panicked".into());
                    }
                    task.take();
                }
            }
            // Both actual joins were attempted, including when one failed. A panic
            // does not silently manufacture the ordinary quiescence receipt.
            if let Some(error) = &self.join_error {
                return Err(error.clone());
            }
            let mut read = self
                .read_state
                .try_lock()
                .map_err(|_| "Joined consumer reader remains borrowed")?;
            let mut write = self
                .write_state
                .try_lock()
                .map_err(|_| "Joined consumer writer remains borrowed")?;
            read.device.take();
            write.device.take();
            self.commands.take();
            let unknown = write.current.as_ref().filter(|w| w.polled).map(|w| w.id);
            let not_attempted = write
                .current
                .as_ref()
                .filter(|w| !w.polled)
                .map(|w| w.id)
                .or_else(|| write.abandoned.as_ref().map(|w| w.id));
            self.joined = Some(IoJoined {
                allocation: self.allocation,
                link: self.link.clone(),
                final_ack: write.completed.take(),
                unknown,
                not_attempted,
                failed: read.failed || write.failed,
            });
            // Keep unresolved original packet bytes in this retained owner until final audit.
        }
        Ok(self.joined.as_mut().expect("joined original workers"))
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
async fn read(
    state: Arc<Mutex<ReaderState>>,
    spec: Spec,
    packets: mpsc::Sender<Vec<u8>>,
    mut stop: watch::Receiver<bool>,
) {
    let mut state = state.lock().await;
    let mut bytes = vec![0; usize::from(spec.fields().mtu) + 1];
    loop {
        let received = tokio::select! {
            biased;
            _ = stopping(&mut stop) => break,
            read = state.device.as_ref().expect("original reader device").recv(&mut bytes) => read,
        };
        let length = match received {
            Ok(n) if n > 0 && n <= usize::from(spec.fields().mtu) => n,
            _ => {
                state.failed = true;
                break;
            }
        };
        if spec
            .packet_for_tun(&bytes[..length], TunDirection::ReadFromTun)
            .is_err()
        {
            continue;
        }
        let permit = tokio::select! {
            biased;
            _ = stopping(&mut stop) => break,
            permit = packets.reserve() => match permit { Ok(permit) => permit, Err(_) => break },
        };
        permit.send(bytes[..length].to_vec());
    }
}
async fn write(
    state: Arc<Mutex<WriterState>>,
    mut commands: mpsc::Receiver<Write>,
    acks: mpsc::Sender<WriteResult>,
    mut stop: watch::Receiver<bool>,
) {
    let mut state = state.lock().await;
    loop {
        state.current = tokio::select! {
            biased;
            _ = stopping(&mut stop) => break,
            command = commands.recv() => match command { Some(command) => Some(command), None => break },
        };
        // Retain identity and bytes before polling the original TUN send. A stopped,
        // partial or failed send is unknown and is never retried as another packet.
        let mut command = state.current.take().expect("original command");
        command.polled = true;
        state.current = Some(command);
        let command = state.current.as_ref().expect("retained command");
        let sent = tokio::select! {
            biased;
            _ = stopping(&mut stop) => break,
            sent = state.device.as_ref().expect("original writer device").send(&command.bytes) => sent,
        };
        let command = state.current.as_ref().expect("retained command");
        match sent {
            Ok(n) if n == command.bytes.len() => {
                state.completed = Some(WriteResult::Written {
                    id: command.id,
                    bytes: n as u16,
                });
                state.current.take();
            }
            _ => {
                state.failed = true;
                break;
            }
        }
        let permit = tokio::select! {
            biased;
            _ = stopping(&mut stop) => break,
            permit = acks.reserve() => match permit { Ok(permit) => permit, Err(_) => break },
        };
        permit.send(state.completed.take().expect("retained completed write"));
    }
    commands.close();
    if let Ok(command) = commands.try_recv() {
        state.abandoned = Some(command);
    }
}

#[cfg(test)]
#[path = "helper_io_tests.rs"]
mod tests;
