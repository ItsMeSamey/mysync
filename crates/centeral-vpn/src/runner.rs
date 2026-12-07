//! Single-lease privileged runner. No SDK, account storage or Provider token is accepted here.
#![forbid(unsafe_code)]
#![allow(async_fn_in_trait)] // Internal staged traits; one owning task, no detached generic futures.

use crate::protocol::*;
use std::io;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout};

pub trait NetworkBackend {
    type Lease: NetworkLease;
    fn max_lease_seconds(&self) -> u32;
    /// No TUN/forwarding yet. Any allocated reservation requiring cleanup is retained on failure.
    async fn reserve(
        &mut self,
        user: InvokingUser,
        request: OpenRequest,
    ) -> ReserveResult<Self::Lease>;
}
pub enum ReserveResult<L> {
    Reserved(L),
    Failed {
        code: FailureCode,
        cleanup: Option<L>,
    },
}
pub trait NetworkLease {
    fn offer(&self) -> &NetworkOffer;
    /// Must observe stop/deadline before enabling and after each bounded owned OS operation.
    /// Cancellation does not discard setup ownership; failure retains self for shutdown().
    async fn activate(
        &mut self,
        stop: watch::Receiver<Option<FailureCode>>,
        deadline: Instant,
    ) -> Result<(), FailureCode>;
    /// Packet operations must be cancellation-safe atomic datagram operations, never partial streams.
    async fn recv(&self, packet: &mut [u8]) -> io::Result<usize>;
    async fn send(&self, packet: &[u8]) -> io::Result<usize>;
    /// Close TUN, join any owned platform jobs, then remove exact owned rules. Retain self on failure.
    async fn shutdown(&mut self) -> CleanupOutcome;
}

#[derive(Debug)]
pub struct RunOutcome {
    pub cleanup: Option<CleanupOutcome>,
    pub terminal: Option<FailureCode>,
    pub packet_drops: u64,
    pub reader_joined: bool,
    pub writer_joined: bool,
    pub closure_receipt_sent: bool,
}
struct Outgoing {
    control: HelperControl,
    discard_packets: bool,
    final_frame: bool,
}

fn fail(sender: &watch::Sender<Option<FailureCode>>, code: FailureCode) {
    let _ = sender.send_replace(Some(code));
}

async fn reader(
    mut input: OwnedReadHalf,
    controls: mpsc::Sender<ClientControl>,
    packets: mpsc::Sender<Vec<u8>>,
    fault: watch::Sender<Option<FailureCode>>,
    mut finished: watch::Receiver<bool>,
    expected_lease: watch::Receiver<Option<LeaseId>>,
) {
    let mut decoder = Decoder::default();
    let mut bytes = vec![0; MAX_PACKET + 8];
    loop {
        let read = tokio::select! {
            _ = finished.changed() => return,
            read = input.read(&mut bytes) => read,
        };
        match read {
            Ok(0) => {
                fail(
                    &fault,
                    if decoder.partial_frame() {
                        FailureCode::InvalidRequest
                    } else {
                        FailureCode::OwnerDisconnected
                    },
                );
                return;
            }
            Ok(count) => match decoder.push(&bytes[..count]) {
                Ok(frames) => {
                    for frame in frames {
                        match frame {
                            Frame::Client(control) => {
                                if let ClientControl::Close { lease_id } = &control {
                                    let code = if expected_lease.borrow().as_ref() == Some(lease_id)
                                    {
                                        FailureCode::Cancelled
                                    } else {
                                        FailureCode::InvalidRequest
                                    };
                                    fail(&fault, code); // setup observes ordinary stop without discarding its ownership
                                    if !matches!(code, FailureCode::Cancelled) {
                                        return;
                                    }
                                    // The watch notification is the single delivery of Close, including
                                    // an explicit retry while cleanup is pending; do not queue it twice.
                                    continue;
                                }
                                if controls.try_send(control).is_err() {
                                    fail(&fault, FailureCode::InvalidRequest);
                                    return;
                                }
                            }
                            Frame::Packet(packet) => match packets.try_send(packet) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {} // bounded datagram drop
                                Err(mpsc::error::TrySendError::Closed(_)) => return,
                            },
                            Frame::Helper(_) => {
                                fail(&fault, FailureCode::InvalidRequest);
                                return;
                            }
                        }
                    }
                }
                Err(_) => {
                    fail(&fault, FailureCode::InvalidRequest);
                    return;
                }
            },
            Err(_) => {
                fail(&fault, FailureCode::OwnerDisconnected);
                return;
            }
        }
    }
}

async fn writer(
    mut output: OwnedWriteHalf,
    mut controls: mpsc::Receiver<Outgoing>,
    mut packets: mpsc::Receiver<Vec<u8>>,
    fault: watch::Sender<Option<FailureCode>>,
) -> bool {
    let mut packets_open = true;
    loop {
        let (frame, final_frame, confirms_closure) = tokio::select! {
            biased;
            control = controls.recv() => match control {
                Some(control) => {
                    if control.discard_packets { while packets.try_recv().is_ok() {} }
                    let confirms_closure = matches!(&control.control, HelperControl::Closed { outcome, .. } if outcome.complete());
                    (Frame::Helper(control.control), control.final_frame, confirms_closure)
                }
                None => { let _ = output.shutdown().await; return false; }
            },
            packet = packets.recv(), if packets_open => match packet {
                Some(packet) => (Frame::Packet(packet), false, false),
                None => { packets_open = false; continue; }
            },
        };
        let Ok(bytes) = frame.encode() else {
            fail(&fault, FailureCode::InvalidRequest);
            return false;
        };
        // write_all retains the partial-write position. Timeout permanently closes this stream;
        // no subsequent control is written over an abandoned partial frame.
        if !matches!(
            timeout(Duration::from_secs(2), output.write_all(&bytes)).await,
            Ok(Ok(()))
        ) {
            fail(&fault, FailureCode::OwnerDisconnected);
            let _ = output.shutdown().await;
            return false;
        }
        if final_frame {
            let _ = output.shutdown().await;
            return confirms_closure;
        }
    }
}

async fn control(output: &mpsc::Sender<Outgoing>, value: HelperControl, final_frame: bool) -> bool {
    matches!(
        timeout(
            Duration::from_secs(3),
            output.send(Outgoing {
                discard_packets: matches!(
                    value,
                    HelperControl::Closed { .. } | HelperControl::CleanupPending { .. }
                ),
                control: value,
                final_frame,
            })
        )
        .await,
        Ok(Ok(()))
    )
}

enum Event {
    Control(Option<ClientControl>),
    Packet(Option<Vec<u8>>),
    Network(io::Result<usize>),
    Fault,
    Tick,
}

/// Executes only the backend supplied by the installed helper. The caller must not cancel/drop
/// this future after dispatch: request ordinary socket Close/EOF and await the RunOutcome instead.
pub async fn run<B: NetworkBackend>(
    mut backend: B,
    socket: tokio::net::UnixStream,
    user: InvokingUser,
    mode: Access,
) -> RunOutcome {
    let (input, output) = socket.into_split();
    let (control_tx, mut control_rx) = mpsc::channel(8);
    let (packet_tx, mut packet_rx) = mpsc::channel(64);
    let (output_control, output_controls) = mpsc::channel(8);
    let (output_packet, output_packets) = mpsc::channel(64);
    let (fault_tx, mut fault_rx) = watch::channel(None);
    let (finished_tx, finished_rx) = watch::channel(false);
    let (lease_tx, lease_rx) = watch::channel(None);
    let reader_job = tokio::spawn(reader(
        input,
        control_tx,
        packet_tx,
        fault_tx.clone(),
        finished_rx,
        lease_rx,
    ));
    let writer_job = tokio::spawn(writer(
        output,
        output_controls,
        output_packets,
        fault_tx.clone(),
    ));
    let mut lease: Option<B::Lease> = None;
    let mut active = false;
    let mut opened = false;
    let mut closing = false;
    let mut cleanup = None;
    let mut terminal = None;
    let mut drops = 0u64;
    let mut last_ping = 0u64;
    let mut owner_deadline = Instant::now() + Duration::from_secs(30);
    let mut expires = owner_deadline;
    let mut buffer = vec![0; MAX_PACKET + 1];

    loop {
        if !closing && let Some(code) = *fault_rx.borrow_and_update() {
            terminal = Some(code);
            closing = true;
        }
        if !closing && (Instant::now() >= owner_deadline || (opened && Instant::now() >= expires)) {
            terminal = Some(FailureCode::LeaseExpired);
            closing = true;
        }
        if closing {
            if let Some(owned) = lease.as_mut() {
                let outcome = owned.shutdown().await;
                let id = owned.offer().lease_id;
                let complete = outcome.complete();
                cleanup = Some(outcome.clone());
                if complete {
                    let _ = control(
                        &output_control,
                        HelperControl::Closed {
                            lease_id: id,
                            outcome,
                        },
                        true,
                    )
                    .await;
                    break;
                }
                let peer_gone = reader_job.is_finished()
                    || writer_job.is_finished()
                    || matches!(
                        *fault_rx.borrow(),
                        Some(FailureCode::OwnerDisconnected | FailureCode::InvalidRequest)
                    );
                if peer_gone {
                    // A vanished/malformed owner cannot request another retry. Make one bounded
                    // ordinary local retry, preserve the real result, and then close this channel.
                    let outcome = owned.shutdown().await;
                    cleanup = Some(outcome.clone());
                    let receipt = if outcome.complete() {
                        HelperControl::Closed {
                            lease_id: id,
                            outcome,
                        }
                    } else {
                        HelperControl::CleanupPending {
                            lease_id: id,
                            outcome,
                        }
                    };
                    let _ = control(&output_control, receipt, true).await;
                    break;
                }
                if !control(
                    &output_control,
                    HelperControl::CleanupPending {
                        lease_id: id,
                        outcome,
                    },
                    false,
                )
                .await
                {
                    break;
                }
                // Retain exact privileged cleanup ownership. Only a same-lease retry is admitted.
                let mut pending_deadline =
                    Instant::now() + Duration::from_secs(OWNER_DEADLINE_SECONDS);
                let final_reason = loop {
                    let request = tokio::select! {
                        request = control_rx.recv() => request,
                        _ = fault_rx.changed() => {
                            let reason = *fault_rx.borrow_and_update();
                            if matches!(reason, Some(FailureCode::Cancelled)) { break None; }
                            if let Some(code) = reason { break Some(code); }
                            continue;
                        },
                        _ = tokio::time::sleep_until(pending_deadline) => break Some(FailureCode::OwnerDisconnected),
                    };
                    match request {
                        Some(
                            ClientControl::Close { lease_id }
                            | ClientControl::RetryCleanup { lease_id },
                        ) if lease_id == id => break None,
                        Some(ClientControl::Ping { lease_id, sequence })
                            if lease_id == id && sequence > last_ping =>
                        {
                            last_ping = sequence;
                            pending_deadline =
                                Instant::now() + Duration::from_secs(OWNER_DEADLINE_SECONDS);
                            if !control(
                                &output_control,
                                HelperControl::Pong {
                                    lease_id: id,
                                    sequence,
                                },
                                false,
                            )
                            .await
                            {
                                break Some(FailureCode::OwnerDisconnected);
                            }
                        }
                        None => break Some(FailureCode::OwnerDisconnected),
                        _ => break Some(FailureCode::InvalidRequest),
                    }
                };
                if let Some(code) = final_reason {
                    terminal = Some(code);
                    finished_tx.send_replace(true); // invalid/lost owner cannot submit another retry
                    let outcome = owned.shutdown().await;
                    cleanup = Some(outcome.clone());
                    let receipt = if outcome.complete() {
                        HelperControl::Closed {
                            lease_id: id,
                            outcome,
                        }
                    } else {
                        HelperControl::CleanupPending {
                            lease_id: id,
                            outcome,
                        }
                    };
                    let _ = control(&output_control, receipt, true).await;
                    break;
                }
                continue;
            }
            let _ = control(
                &output_control,
                HelperControl::Failed {
                    code: terminal.unwrap_or(FailureCode::InvalidRequest),
                },
                true,
            )
            .await;
            break;
        }

        let event = tokio::select! {
            biased;
            _ = fault_rx.changed() => Event::Fault,
            request = control_rx.recv() => Event::Control(request),
            packet = packet_rx.recv() => Event::Packet(packet),
            received = async {
                match lease.as_ref() {
                    Some(owned) if active => owned.recv(&mut buffer).await,
                    _ => std::future::pending().await,
                }
            } => Event::Network(received),
            _ = tokio::time::sleep(Duration::from_millis(100)) => Event::Tick,
        };
        match event {
            Event::Fault | Event::Tick => {}
            Event::Control(Some(ClientControl::Open(request))) if !opened => {
                if request.validate(mode, backend.max_lease_seconds()).is_err() {
                    terminal = Some(FailureCode::InvalidRequest);
                    closing = true;
                    continue;
                }
                opened = true;
                expires = Instant::now() + Duration::from_secs(u64::from(request.lifetime_seconds));
                match backend.reserve(user, request.clone()).await {
                    ReserveResult::Reserved(owned) => {
                        if owned.offer().validate(&request, user.uid()).is_err() {
                            lease = Some(owned);
                            terminal = Some(FailureCode::InvalidRequest);
                            closing = true;
                            continue;
                        }
                        expires = expires.min(
                            Instant::now()
                                + Duration::from_secs(u64::from(owned.offer().lifetime_seconds)),
                        );
                        let _ = lease_tx.send_replace(Some(owned.offer().lease_id));
                        let offer = owned.offer().clone();
                        lease = Some(owned);
                        owner_deadline =
                            Instant::now() + Duration::from_secs(OWNER_DEADLINE_SECONDS);
                        if !control(&output_control, HelperControl::Offer(offer), false).await {
                            terminal = Some(FailureCode::OwnerDisconnected);
                            closing = true;
                        }
                    }
                    ReserveResult::Failed {
                        code,
                        cleanup: retained,
                    } => {
                        lease = retained;
                        terminal = Some(code);
                        closing = true;
                    }
                }
            }
            Event::Control(Some(ClientControl::Activate { lease_id }))
                if !active
                    && lease
                        .as_ref()
                        .is_some_and(|owned| owned.offer().lease_id == lease_id) =>
            {
                let owned = lease.as_mut().expect("matched lease");
                match owned
                    .activate(fault_rx.clone(), expires.min(owner_deadline))
                    .await
                {
                    Ok(())
                        if fault_rx.borrow().is_none()
                            && Instant::now() < expires.min(owner_deadline) =>
                    {
                        active = true;
                        if !control(&output_control, HelperControl::Ready { lease_id }, false).await
                        {
                            terminal = Some(FailureCode::OwnerDisconnected);
                            closing = true;
                        }
                    }
                    Ok(()) => {
                        terminal = Some(FailureCode::Cancelled);
                        closing = true;
                    }
                    Err(code) => {
                        terminal = Some(code);
                        closing = true;
                    }
                }
            }
            Event::Control(Some(ClientControl::Ping { lease_id, sequence }))
                if lease
                    .as_ref()
                    .is_some_and(|owned| owned.offer().lease_id == lease_id)
                    && sequence > last_ping =>
            {
                last_ping = sequence;
                owner_deadline = Instant::now() + Duration::from_secs(OWNER_DEADLINE_SECONDS);
                if !control(
                    &output_control,
                    HelperControl::Pong { lease_id, sequence },
                    false,
                )
                .await
                {
                    terminal = Some(FailureCode::OwnerDisconnected);
                    closing = true;
                }
            }
            Event::Control(Some(ClientControl::Close { lease_id }))
                if lease
                    .as_ref()
                    .is_some_and(|owned| owned.offer().lease_id == lease_id) =>
            {
                terminal = Some(FailureCode::Cancelled);
                closing = true;
            }
            Event::Control(_) | Event::Packet(None) => {
                terminal = Some(FailureCode::InvalidRequest);
                closing = true;
            }
            Event::Packet(Some(packet)) if active => {
                let owned = lease.as_ref().expect("active lease");
                match validate_packet(&packet, owned.offer(), true) {
                    Ok(()) => {
                        let sent = tokio::select! {
                            _ = fault_rx.changed() => None,
                            sent = timeout(Duration::from_millis(100), owned.send(&packet)) => Some(sent),
                        };
                        match sent {
                            Some(Ok(Ok(count))) if count == packet.len() => {}
                            Some(Err(_)) => drops += 1,
                            _ => {
                                terminal = Some(FailureCode::OwnerDisconnected);
                                closing = true;
                            }
                        }
                    }
                    Err(Error::PolicyDrop) => drops += 1,
                    Err(_) => {
                        terminal = Some(FailureCode::InvalidRequest);
                        closing = true;
                    }
                }
            }
            Event::Packet(Some(_)) => {
                terminal = Some(FailureCode::InvalidRequest);
                closing = true;
            }
            Event::Network(Ok(count)) if count <= MAX_PACKET => {
                let owned = lease.as_ref().expect("active receive");
                match validate_packet(&buffer[..count], owned.offer(), false) {
                    Ok(()) => {
                        if output_packet.try_send(buffer[..count].to_vec()).is_err() {
                            drops += 1;
                        }
                    }
                    Err(Error::PolicyDrop) => drops += 1,
                    Err(_) => {
                        terminal = Some(FailureCode::InvalidRequest);
                        closing = true;
                    }
                }
            }
            Event::Network(_) => {
                terminal = Some(FailureCode::SetupFailed);
                closing = true;
            }
        }
    }
    finished_tx.send_replace(true);
    drop(output_control);
    drop(output_packet);
    let reader_joined = reader_job.await.is_ok();
    let writer_result = writer_job.await;
    RunOutcome {
        cleanup,
        terminal,
        packet_drops: drops,
        reader_joined,
        writer_joined: writer_result.is_ok(),
        closure_receipt_sent: writer_result.unwrap_or(false),
    }
}
