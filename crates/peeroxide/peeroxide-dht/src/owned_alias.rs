//! Private owned UDP fixture. No product decoder, route mutation, or packet rewrite.
//! Caller-supplied classification must use the product decoder; `noise` is an
//! already-computed digest of the owned handshake, never raw secret material.

use std::collections::HashSet;
use std::io;
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const MAX_EVENTS: usize = 128;
const MAX_PENDING_PINGS: usize = 32;
const MAX_PENDING_HANDSHAKES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketKind {
    PingRequest { tid: u16 },
    Response { tid: u16, error: u64 },
    Handshake { tid: u16, noise: [u8; 32] },
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasMode {
    Stable,
    CloseAfterSuccessfulPing,
    HoldFirstHandshake,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasEvent {
    PingForwarded { tid: u16 },
    SuccessfulPingReplyForwarded { tid: u16 },
    HandshakeForwarded { tid: u16, noise: [u8; 32] },
    HandshakeHeld { tid: u16, noise: [u8; 32] },
    HandshakeReleased { tid: u16, noise: [u8; 32] },
    HandshakeReplyForwarded { tid: u16, error: u64 },
    HeldHandshakeDiscarded { tid: u16, noise: [u8; 32] },
    ClosedAfterPing { tid: u16 },
    StopObserved,
}

#[derive(Debug, Clone, Default)]
pub struct AliasReport {
    pub events: Vec<AliasEvent>,
    pub client_datagrams: u64,
    pub server_datagrams: u64,
    pub ignored_datagrams: u64,
    pub forwarded_datagrams: u64,
    pub held: bool,
    pub suppressed_handshake_retransmissions: u64,
    pub event_overflow: bool,
}

type SharedReport = Arc<Mutex<AliasReport>>;

fn with_report<T>(
    report: &SharedReport,
    update: impl FnOnce(&mut AliasReport) -> T,
) -> io::Result<T> {
    let mut report = report
        .lock()
        .map_err(|_| io::Error::other("alias metadata ownership poisoned"))?;
    Ok(update(&mut report))
}

fn record(report: &SharedReport, event: AliasEvent) -> io::Result<()> {
    with_report(report, |report| {
        if report.events.len() == MAX_EVENTS {
            report.event_overflow = true;
            return Err(io::Error::other("alias metadata event limit reached"));
        }
        report.events.push(event);
        Ok(())
    })?
}

pub struct OwnedAlias {
    address: SocketAddrV4,
    mode: AliasMode,
    stop: Option<oneshot::Sender<()>>,
    release: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<io::Result<()>>>,
    completion: Option<Result<AliasReport, String>>,
    report: SharedReport,
}

impl OwnedAlias {
    /// Bind only the explicitly selected local IPv4 address. Both destinations
    /// must be exact, distinct owned loopback endpoints; unknown senders are ignored.
    pub async fn bind(
        address: SocketAddrV4,
        client: SocketAddrV4,
        server: SocketAddrV4,
        mode: AliasMode,
        classify: fn(&[u8]) -> PacketKind,
    ) -> io::Result<Self> {
        if address.ip().is_unspecified()
            || address.ip().is_multicast()
            || address.ip().is_broadcast()
            || !client.ip().is_loopback()
            || !server.ip().is_loopback()
            || client.port() == 0
            || server.port() == 0
            || client == server
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "alias requires an exact local address and two distinct owned loopback endpoints",
            ));
        }
        let socket = UdpSocket::bind(address).await?;
        let SocketAddr::V4(address) = socket.local_addr()? else {
            return Err(io::Error::other("alias did not bind IPv4"));
        };
        if address == client || address == server {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "alias cannot be either forwarding destination",
            ));
        }
        let (stop, stopping) = oneshot::channel();
        let (release, releasing) = oneshot::channel();
        let report = Arc::new(Mutex::new(AliasReport::default()));
        let worker_report = Arc::clone(&report);
        let task = tokio::spawn(run(
            socket,
            client,
            server,
            mode,
            classify,
            stopping,
            releasing,
            worker_report,
        ));
        // No await or fallible operation after worker creation before ownership.
        Ok(Self {
            address,
            mode,
            stop: Some(stop),
            release: Some(release),
            task: Some(task),
            completion: None,
            report,
        })
    }

    pub fn local_addr(&self) -> SocketAddrV4 {
        self.address
    }

    pub fn events(&self) -> io::Result<AliasReport> {
        with_report(&self.report, |report| report.clone())
    }

    /// Caller must first observe `held`; early or duplicate release is rejected.
    /// A successful send is release intent, not proof of forwarding: inspect the
    /// Held/Released events and actual joined result for that distinction.
    pub fn release_held_once(&mut self) -> io::Result<()> {
        if self.mode != AliasMode::HoldFirstHandshake {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "alias mode does not hold handshakes",
            ));
        }
        if !self.events()?.held {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "no held handshake is available for release",
            ));
        }
        self.release
            .take()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "release was already requested",
                )
            })?
            .send(())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "alias worker already closed"))
    }

    pub fn request_close(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    /// Await by reference. Canceling this wait leaves the same task available for
    /// another close_and_join; only actual observed task completion is cached.
    pub async fn close_and_join(&mut self) -> Result<AliasReport, String> {
        self.request_close();
        if let Some(completion) = &self.completion {
            return completion.clone();
        }
        let Some(task) = self.task.as_mut() else {
            return Err("alias has no retained completion owner".into());
        };
        let outcome = task.await;
        self.task.take();
        let completion = match outcome {
            Ok(Ok(())) => self.events().map_err(|error| error.to_string()),
            Ok(Err(error)) => Err(format!("owned alias worker failed: {error}")),
            Err(error) => Err(format!("owned alias worker did not join normally: {error}")),
        };
        self.completion = Some(completion.clone());
        completion
    }
}

impl Drop for OwnedAlias {
    fn drop(&mut self) {
        self.request_close();
        // This is deliberately not a closure receipt. Tests must retain Self and
        // retry the borrowed join after timeout. On accidental final Drop, keep
        // the exact handle rather than abort or silently present it as joined.
        if let Some(task) = self.task.take() {
            std::mem::forget(task);
        }
    }
}

struct Held {
    bytes: Vec<u8>,
    tid: u16,
    noise: [u8; 32],
}

async fn forward(
    socket: &UdpSocket,
    bytes: &[u8],
    destination: SocketAddrV4,
    report: &SharedReport,
) -> io::Result<()> {
    let sent = socket.send_to(bytes, destination).await?;
    if sent != bytes.len() {
        return Err(io::Error::other("alias UDP send was incomplete"));
    }
    with_report(report, |report| report.forwarded_datagrams += 1)
}

#[allow(clippy::too_many_arguments)]
async fn run(
    socket: UdpSocket,
    client: SocketAddrV4,
    server: SocketAddrV4,
    mode: AliasMode,
    classify: fn(&[u8]) -> PacketKind,
    mut stop: oneshot::Receiver<()>,
    mut release: oneshot::Receiver<()>,
    report: SharedReport,
) -> io::Result<()> {
    let mut buffer = vec![0u8; 65_536];
    let mut pending_pings = HashSet::new();
    let mut pending_handshakes = HashSet::new();
    let mut held: Option<Held> = None;
    let mut hold_used = false;
    let mut release_open = true;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => {
                if let Some(held) = held.take() {
                    with_report(&report, |report| report.held = false)?;
                    record(&report, AliasEvent::HeldHandshakeDiscarded { tid: held.tid, noise: held.noise })?;
                }
                record(&report, AliasEvent::StopObserved)?;
                return Ok(());
            }
            released = &mut release, if release_open => {
                release_open = false;
                if released.is_ok() {
                    let Some(held) = held.take() else {
                        return Err(io::Error::other("release observed without held datagram"));
                    };
                    if !pending_handshakes.contains(&held.tid) && pending_handshakes.len() == MAX_PENDING_HANDSHAKES {
                        return Err(io::Error::other("alias outstanding handshake limit reached"));
                    }
                    forward(&socket, &held.bytes, server, &report).await?;
                    pending_handshakes.insert(held.tid);
                    with_report(&report, |report| report.held = false)?;
                    record(&report, AliasEvent::HandshakeReleased { tid: held.tid, noise: held.noise })?;
                }
                // Dropping release permission never forwards retained bytes.
            }
            received = socket.recv_from(&mut buffer) => {
                let (length, from) = received?;
                let from_client = from == SocketAddr::V4(client);
                let from_server = from == SocketAddr::V4(server);
                if !from_client && !from_server {
                    with_report(&report, |report| report.ignored_datagrams += 1)?;
                    continue;
                }
                with_report(&report, |report| {
                    if from_client { report.client_datagrams += 1; }
                    else { report.server_datagrams += 1; }
                })?;
                let bytes = &buffer[..length];
                let kind = classify(bytes);
                if from_client {
                    if let (Some(pending), PacketKind::Handshake { tid, noise }) = (&held, kind) {
                        if pending.tid == tid && pending.noise == noise && pending.bytes.as_slice() == bytes {
                            // One held request stays delayed even when its real sender
                            // retransmits it. Never suppress distinct bytes on tid alone.
                            with_report(&report, |report| report.suppressed_handshake_retransmissions += 1)?;
                            continue;
                        }
                    }
                }
                if from_client && mode == AliasMode::HoldFirstHandshake && !hold_used {
                    if let PacketKind::Handshake { tid, noise } = kind {
                        held = Some(Held { bytes: bytes.to_vec(), tid, noise });
                        hold_used = true;
                        with_report(&report, |report| report.held = true)?;
                        record(&report, AliasEvent::HandshakeHeld { tid, noise })?;
                        continue;
                    }
                }
                if from_client {
                    if let PacketKind::PingRequest { tid } = kind {
                        if !pending_pings.contains(&tid) && pending_pings.len() == MAX_PENDING_PINGS {
                            return Err(io::Error::other("alias outstanding ping limit reached"));
                        }
                    }
                    if let PacketKind::Handshake { tid, .. } = kind {
                        if !pending_handshakes.contains(&tid) && pending_handshakes.len() == MAX_PENDING_HANDSHAKES {
                            return Err(io::Error::other("alias outstanding handshake limit reached"));
                        }
                    }
                    forward(&socket, bytes, server, &report).await?;
                    match kind {
                        PacketKind::PingRequest { tid } => {
                            pending_pings.insert(tid);
                            record(&report, AliasEvent::PingForwarded { tid })?;
                        }
                        PacketKind::Handshake { tid, noise } => {
                            pending_handshakes.insert(tid);
                            record(&report, AliasEvent::HandshakeForwarded { tid, noise })?;
                        },
                        _ => {}
                    }
                } else {
                    forward(&socket, bytes, client, &report).await?;
                    if let PacketKind::Response { tid, error } = kind {
                        if pending_handshakes.remove(&tid) {
                            record(&report, AliasEvent::HandshakeReplyForwarded { tid, error })?;
                        }
                        if pending_pings.remove(&tid) && error == 0 {
                            record(&report, AliasEvent::SuccessfulPingReplyForwarded { tid })?;
                            if mode == AliasMode::CloseAfterSuccessfulPing {
                                record(&report, AliasEvent::ClosedAfterPing { tid })?;
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }
}
