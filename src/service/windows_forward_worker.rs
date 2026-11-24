//! Owned Windows forwarding against the original already-admitted SDK lane.
#![forbid(unsafe_code)]
use super::super::windows_adapter_first_write::FirstCommandWriter;
use centeral_sdk::{
    Client,
    underlay::LeaseBinding,
    vpn::ClientConfiguration,
    vpn_packet_lane::{VpnPacketBinding, VpnPacketLane},
};
use centeral_vpn::{
    client::{
        WindowsForwardingActivation, WindowsPacketAttempt, WindowsPacketCompletion,
        WindowsPacketHandoff, WindowsPacketReporter, WindowsPacketStop,
    },
    windows_adapter_protocol::{
        AdapterMessage, AdapterReceipt, windows_forward_wire::IO_WAIT, write_adapter_message,
    },
};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Notify, mpsc},
};
#[path = "windows_forward_batches.rs"]
mod batches;
use batches::forward_batches;

struct Registration {
    provider: Arc<Client>,
    binding: VpnPacketBinding,
    attempt: WindowsPacketAttempt,
    receiver: mpsc::Receiver<WindowsPacketHandoff>,
}

#[derive(Default)]
struct Slot {
    registration: Option<Registration>,
    claimed: bool,
    retiring: bool,
}

#[derive(Default)]
pub(super) struct Owner {
    slot: Mutex<Slot>,
    recorded: Notify,
    attempted: AtomicBool,
}

impl Owner {
    /// Called only by the original in-process route lease after its actual
    /// Ready acquisition and an explicit forwarding purpose. Setup never calls it.
    pub(super) fn register(
        &self,
        activation: &WindowsForwardingActivation,
        lease: &LeaseBinding,
        configuration: &ClientConfiguration,
    ) -> io::Result<mpsc::Sender<WindowsPacketHandoff>> {
        if !scope(activation.binding(), lease, configuration) {
            return Err(bad());
        }
        let mut slot = self.slot.lock().map_err(|_| bad())?;
        if slot.retiring || slot.claimed || slot.registration.is_some() {
            return Err(bad());
        }
        let (sender, receiver) = mpsc::channel(1);
        slot.registration = Some(Registration {
            provider: activation.provider().clone(),
            binding: activation.binding().clone(),
            attempt: activation.attempt().clone(),
            receiver,
        });
        self.recorded.notify_one();
        Ok(sender)
    }

    pub(super) fn attempted(&self) -> bool {
        self.attempted.load(Ordering::Acquire)
    }

    /// Do not dequeue inside a selectable path unless returning the actual
    /// transferred lane. A dropped wait leaves the envelope in the same slot.
    pub(super) async fn take(&self) -> io::Result<Option<Offered>> {
        loop {
            let notified = self.recorded.notified();
            let registered = {
                let mut slot = self.slot.lock().map_err(|_| bad())?;
                if slot.retiring || slot.claimed {
                    return Ok(None);
                }
                if let Some(registration) = slot.registration.as_mut() {
                    match registration.receiver.try_recv() {
                        Ok(handoff) => {
                            let provider = registration.provider.clone();
                            let expected = registration.binding.clone();
                            let attempt = registration.attempt.clone();
                            slot.claimed = true;
                            if let Some(registration) = slot.registration.as_mut() {
                                registration.receiver.close();
                            }
                            return Ok(Some(Offered {
                                provider,
                                expected,
                                attempt,
                                handoff,
                            }));
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            slot.registration = None;
                        }
                        Err(mpsc::error::TryRecvError::Empty) => {}
                    }
                }
                slot.registration.is_some()
            };
            if registered {
                // The client performs a bounded mpsc transfer, not a callback.
                tokio::select! { _=notified=>{}, _=tokio::time::sleep(Duration::from_millis(25))=>{} }
            } else {
                notified.await;
            }
        }
    }

    pub(super) async fn drain(&self) -> io::Result<()> {
        let registration = {
            let mut slot = self.slot.lock().map_err(|_| bad())?;
            slot.retiring = true;
            slot.registration.take()
        };
        self.recorded.notify_one();
        if let Some(mut registration) = registration {
            registration.receiver.close();
            if let Some(handoff) = registration.receiver.recv().await {
                Self::reject(handoff, false).await;
            }
        }
        Ok(())
    }

    async fn reject(handoff: WindowsPacketHandoff, failed: bool) {
        let (lane, _, _, completion) = handoff.into_parts();
        let (_, mut lane) = lane.into_parts();
        let lane_closed = lane.close().await.is_ok();
        let _ = completion.send(WindowsPacketCompletion {
            lane_closed,
            dropped_packets: 0,
            failed: failed || !lane_closed,
        });
    }

    pub(super) async fn admit(
        &self,
        offered: Offered,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
        current: &impl Fn() -> io::Result<()>,
    ) -> io::Result<Option<Transfer>> {
        let Offered {
            provider,
            expected,
            attempt,
            handoff,
        } = offered;
        let valid = handoff.lane().provider_is(&provider)
            && handoff.lane().attempt().same_attempt(&attempt)
            && handoff.lane().binding() == &expected
            && scope(handoff.lane().binding(), binding, configuration);
        if !valid
            || handoff.stop().requested()
            || handoff.started_receiver_closed()
            || current().is_err()
        {
            Self::reject(handoff, !valid).await;
            let mut slot = self.slot.lock().map_err(|_| bad())?;
            if !slot.retiring && !self.attempted() {
                slot.registration = None;
                slot.claimed = false;
            }
            return Ok(None);
        }
        let (lane, stop, started, completion) = handoff.into_parts();
        let (scope, lane) = lane.into_parts();
        Ok(Some(Transfer {
            scope,
            lane,
            stop,
            started: Some(started),
            completion,
            drops: 0,
            helper_stopped: false,
        }))
    }

    pub(super) async fn start(
        &self,
        transfer: &Transfer,
        write: &mut (impl AsyncWrite + Unpin),
        binding: &LeaseBinding,
        adapter: AdapterReceipt,
        current: &(impl Fn() -> io::Result<()> + Sync),
        stop: tokio::sync::watch::Receiver<bool>,
        expires: tokio::time::Instant,
    ) -> io::Result<bool> {
        let check = || {
            if transfer.withdrawn() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            current()
        };
        let deadline = expires.min(tokio::time::Instant::now() + IO_WAIT);
        let submitted = || self.attempted.store(true, Ordering::Release);
        let mut guarded = FirstCommandWriter {
            stream: write,
            stop,
            deadline,
            attempted: false,
            before_poll: &check,
            on_submit: &submitted,
        };
        let start = AdapterMessage::StartForwarding {
            binding: binding.clone(),
            adapter,
        };
        let sent = tokio::time::timeout_at(deadline, write_adapter_message(&mut guarded, &start))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))
            .and_then(|result| result);
        match sent {
            Ok(()) => Ok(true),
            Err(error) if guarded.attempted => Err(error),
            Err(_) => Ok(false),
        }
    }

    pub(super) async fn settle(mut transfer: Transfer, failed: bool, helper_joined: bool) {
        let lane_closed = transfer.lane.close().await.is_ok();
        if helper_joined {
            // The unique reporter escrows this exact attempt before notification.
            // A later registration cannot replace or observe this result.
            let _ = transfer.completion.send(WindowsPacketCompletion {
                lane_closed,
                dropped_packets: transfer.drops,
                failed: failed || !lane_closed,
            });
        }
        // An uncertain helper leaves the attempt unwritten even if its SDK lane
        // closed. Dropping the reporter does not manufacture a join receipt.
    }

    pub(super) fn reset_unstarted(&self) -> io::Result<()> {
        let mut slot = self.slot.lock().map_err(|_| bad())?;
        if !slot.retiring && !self.attempted() {
            slot.registration = None;
            slot.claimed = false;
        }
        Ok(())
    }
}

pub(super) struct Offered {
    provider: Arc<Client>,
    expected: VpnPacketBinding,
    attempt: WindowsPacketAttempt,
    handoff: WindowsPacketHandoff,
}

pub(super) struct Transfer {
    scope: VpnPacketBinding,
    lane: VpnPacketLane,
    stop: WindowsPacketStop,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    completion: WindowsPacketReporter,
    drops: u64,
    helper_stopped: bool,
}
impl Transfer {
    fn withdrawn(&self) -> bool {
        self.stop.requested()
            || self
                .started
                .as_ref()
                .is_some_and(|sender| sender.is_closed())
    }

    pub(super) fn helper_stopped(&self) -> bool {
        self.helper_stopped
    }

    pub(super) async fn run(
        &mut self,
        read: &mut (impl AsyncRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
        current: &(impl Fn() -> io::Result<()> + Sync),
        signal: tokio::sync::watch::Receiver<bool>,
        expires: tokio::time::Instant,
    ) -> io::Result<()> {
        let withdrawn = self.withdrawn();
        let started = self.started.take();
        let mut acknowledged = !withdrawn && current().is_ok();
        if let Some(started) = started {
            if acknowledged {
                acknowledged = started.send(()).is_ok();
            }
        }
        let stop = &self.stop;
        forward_batches(
            read,
            write,
            &mut self.lane,
            &self.scope,
            &mut self.drops,
            &mut self.helper_stopped,
            || acknowledged && !stop.requested() && current().is_ok(),
            signal,
            expires,
        )
        .await
    }
}

fn scope(
    packet: &VpnPacketBinding,
    lease: &LeaseBinding,
    configuration: &ClientConfiguration,
) -> bool {
    packet.validate().is_ok()
        && packet.account_public_key == lease.account_id
        && packet.session_id == lease.session_id
        && packet.peer_account == lease.peer_account_id
        && packet.peer_device == lease.peer_id
        && packet.network == configuration.network
        && packet.access == configuration.access
        && configuration.digest().ok().as_deref() == Some(lease.config_digest.as_str())
    // packet.operation and after_sequence are from the originating Established
    // client; the independent underlay operation ID must never substitute them.
}

fn bad() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original Windows packet forwarding unavailable",
    )
}
