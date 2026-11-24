//! One owned Provider-side reader/writer for an already authenticated helper socket.
//! Partial control/SCM_RIGHTS frames stay in the task until completion or permanent close.
#![forbid(unsafe_code)]
use super::descriptor_transfer::DescriptorSend;
use super::{helper_broker::BrokerTransport, underlay_wire::*};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendFlags, recvmsg, send,
};
use std::{
    io::{self, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{AsFd, OwnedFd},
    sync::{Arc, Mutex},
};
use tokio::{
    net::UnixStream,
    sync::{mpsc, watch},
    task::JoinHandle,
};

const QUEUE_CAPACITY: usize = 64;
enum Outgoing {
    Descriptor(DescriptorSend),
    Control { bytes: Vec<u8>, offset: usize },
}
impl Outgoing {
    fn progress(&mut self, stream: &impl AsFd) -> io::Result<bool> {
        match self {
            Self::Descriptor(frame) => frame.try_progress(stream),
            Self::Control { bytes, offset } => {
                let count = send(
                    stream,
                    &bytes[*offset..],
                    SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
                )?;
                if count == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                *offset += count;
                Ok(*offset == bytes.len())
            }
        }
    }
}
struct ControlReceive {
    header: [u8; 8],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
}
impl ControlReceive {
    fn new() -> Self {
        Self {
            header: [0; 8],
            header_read: 0,
            payload: vec![],
            payload_read: 0,
        }
    }
    fn progress(&mut self, stream: &impl AsFd) -> io::Result<Option<ControlPacket>> {
        let header = self.header_read < 8;
        let target = if header {
            &mut self.header[self.header_read..]
        } else {
            &mut self.payload[self.payload_read..]
        };
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut ancillary = RecvAncillaryBuffer::new(&mut space);
        let received = recvmsg(
            stream,
            &mut [IoSliceMut::new(target)],
            &mut ancillary,
            RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
        )?;
        // Draining drops every unsolicited received FD, even on malformed traffic.
        let mut has_ancillary = false;
        for message in ancillary.drain() {
            has_ancillary = true;
            if let RecvAncillaryMessage::ScmRights(descriptors) = message {
                for descriptor in descriptors {
                    drop(descriptor);
                }
            }
        }
        if received.bytes == 0
            || received
                .flags
                .intersects(ReturnFlags::CTRUNC | ReturnFlags::TRUNC)
            || has_ancillary
        {
            return Err(io::Error::other(
                "helper control stream closed or carried ancillary data",
            ));
        }
        if header {
            self.header_read += received.bytes;
            if self.header_read == 8 {
                if self.header[..6] != CONTROL_MAGIC {
                    return Err(io::Error::other("invalid helper control header"));
                }
                let length = usize::from(u16::from_be_bytes([self.header[6], self.header[7]]));
                if length == 0 || length > MAX_CONTROL_BYTES {
                    return Err(io::Error::other("invalid helper control length"));
                }
                self.payload.resize(length, 0);
            }
        } else {
            self.payload_read += received.bytes;
        }
        if self.header_read == 8
            && !self.payload.is_empty()
            && self.payload_read == self.payload.len()
        {
            let packet = serde_json::from_slice(&self.payload)
                .map_err(|_| io::Error::other("invalid helper control payload"))?;
            *self = Self::new();
            return Ok(Some(packet));
        }
        Ok(None)
    }
}

/// Listener-stage reader. Call once on the original accepted stream. Cancellation
/// permanently retires that connection; never restart parsing on the same stream.
/// The factory owns and bounds this task, then hands the exact stream to the actor.
pub(crate) async fn read_initial_hello(stream: &UnixStream) -> io::Result<Hello> {
    let mut frame = ControlReceive::new();
    loop {
        stream.readable().await?;
        match stream.try_io(tokio::io::Interest::READABLE, || frame.progress(stream)) {
            Ok(Some(ControlPacket::Hello(hello))) => return Ok(hello),
            Ok(Some(_)) => return Err(io::Error::other("helper must start with Hello")),
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Completion failure revokes the broker through `lost`; it never claims cleanup.
/// Driver retains this object and every broker operation through uncertain writes.
pub(crate) struct HelperPump {
    outgoing: mpsc::Sender<Outgoing>,
    close: watch::Sender<bool>,
    lost: watch::Sender<bool>,
    join: tokio::sync::Mutex<Option<JoinHandle<io::Result<()>>>>,
    result: Mutex<Option<Result<(), io::ErrorKind>>>,
}
struct CompletionRevoke(watch::Sender<bool>);
impl Drop for CompletionRevoke {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}
impl HelperPump {
    /// The Driver verified SO_PEERCRED/ticket first. `incoming` is consumed by its
    /// one coordinator, which routes PolicyOffer to the actor and status to broker.
    pub fn start(stream: UnixStream) -> (Arc<Self>, mpsc::Receiver<ControlPacket>) {
        let (outgoing, mut queue) = mpsc::channel(QUEUE_CAPACITY);
        let (incoming, receive) = mpsc::channel(QUEUE_CAPACITY);
        let (close, mut closed) = watch::channel(false);
        let (lost, _) = watch::channel(false);
        let lost_worker = lost.clone();
        let task = tokio::spawn(async move {
            let _completion_revoke = CompletionRevoke(lost_worker);
            async {
                let mut pending: Option<Outgoing> = None;
                let mut reading = ControlReceive::new();
                loop {
                    tokio::select! {
                        result = closed.changed() => {
                            if result.is_err() || *closed.borrow() { return Ok(()); }
                        }
                        next = queue.recv(), if pending.is_none() => {
                            pending = Some(next.ok_or_else(|| io::Error::other("helper writer queue closed"))?);
                        }
                        ready = stream.writable(), if pending.is_some() => {
                            ready?;
                            let Some(frame) = pending.as_mut() else {
                                return Err(io::Error::other("helper writer readiness without an owned frame"));
                            };
                            match stream.try_io(tokio::io::Interest::WRITABLE, || frame.progress(&stream)) {
                                Ok(true) => pending = None,
                                Ok(false) => {},
                                Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {},
                                Err(error) => return Err(error),
                            }
                        }
                        ready = stream.readable() => {
                            ready?;
                            match stream.try_io(tokio::io::Interest::READABLE, || reading.progress(&stream)) {
                                Ok(Some(packet)) => {
                                    // A blocked consumer must not hide EOF/revocation behind a full
                                    // queue. Revoke the channel while retaining all broker owners.
                                    incoming.try_send(packet).map_err(|_| io::Error::other("helper event queue full or closed"))?;
                                }
                                Ok(None) => {},
                                Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {},
                                Err(error) => return Err(error),
                            }
                        }
                    }
                }
            }.await
        });
        let pump = Arc::new(Self {
            outgoing,
            close,
            lost,
            join: tokio::sync::Mutex::new(Some(task)),
            result: Mutex::new(None),
        });
        (pump, receive)
    }
    pub fn lost(&self) -> watch::Receiver<bool> {
        self.lost.subscribe()
    }
    /// Only after real route/DNS/descriptor cleanup, or permanent failed-channel
    /// retirement while retaining unresolved broker debt. Never a cleanup receipt.
    pub fn request_close(&self) {
        self.close.send_replace(true);
    }
    pub async fn join(&self) -> io::Result<()> {
        let mut handle = self.join.lock().await;
        if let Some(task) = handle.as_mut() {
            let outcome = match task.await {
                Ok(result) => result.map_err(|error| error.kind()),
                Err(_) => Err(io::ErrorKind::Other),
            };
            *handle = None;
            *self
                .result
                .lock()
                .map_err(|_| io::Error::other("pump result poisoned"))? = Some(outcome);
        }
        match *self
            .result
            .lock()
            .map_err(|_| io::Error::other("pump result poisoned"))?
        {
            Some(Ok(())) => Ok(()),
            Some(Err(kind)) => Err(kind.into()),
            None => Err(io::Error::other("pump has no completion receipt")),
        }
    }
}
impl BrokerTransport for HelperPump {
    fn enqueue_descriptor(
        &self,
        metadata: DescriptorMetadata,
        descriptor: OwnedFd,
    ) -> io::Result<()> {
        let metadata = serde_json::to_vec(&metadata)
            .map_err(|_| io::Error::other("invalid descriptor metadata"))?;
        let frame = DescriptorSend::new(&metadata, descriptor)?;
        self.outgoing
            .try_send(Outgoing::Descriptor(frame))
            .map_err(|_| io::Error::other("helper writer queue full or closed"))
    }
    fn enqueue_control(&self, packet: ControlPacket) -> io::Result<()> {
        let bytes = encode_control(&packet).map_err(io::Error::other)?;
        self.outgoing
            .try_send(Outgoing::Control { bytes, offset: 0 })
            .map_err(|_| io::Error::other("helper writer queue full or closed"))
    }
}
