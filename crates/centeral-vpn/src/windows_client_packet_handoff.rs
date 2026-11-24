//! Single-consumer transfer from the ordinary client's confirmed Established path.
use super::*;
use tokio::sync::oneshot;

/// Minted by the original client only after route acquisition, peer confirmation
/// and successful opening of its pinned Provider's single binary consumer.
/// This scope identifies the packet session; it cannot prove route cleanup.
pub struct WindowsForwardingActivation {
    attempt: WindowsPacketAttempt,
    provider: Arc<Client>,
    binding: VpnPacketBinding,
}
impl WindowsForwardingActivation {
    pub(super) fn new(provider: Arc<Client>, binding: VpnPacketBinding) -> Self {
        Self {
            provider,
            binding,
            attempt: WindowsPacketAttempt(Default::default()),
        }
    }
    pub fn attempt(&self) -> &WindowsPacketAttempt {
        &self.attempt
    }
    pub fn provider(&self) -> &Arc<Client> {
        &self.provider
    }
    pub fn binding(&self) -> &VpnPacketBinding {
        &self.binding
    }
}

pub struct EstablishedWindowsPacketLane {
    activation: WindowsForwardingActivation,
    lane: VpnPacketLane,
}
impl EstablishedWindowsPacketLane {
    pub(super) fn new(activation: WindowsForwardingActivation, lane: VpnPacketLane) -> Self {
        Self { activation, lane }
    }
    pub fn attempt(&self) -> &WindowsPacketAttempt {
        self.activation.attempt()
    }
    pub fn provider_is(&self, provider: &Arc<Client>) -> bool {
        Arc::ptr_eq(self.activation.provider(), provider)
    }
    pub fn binding(&self) -> &VpnPacketBinding {
        self.activation.binding()
    }
    pub fn into_parts(self) -> (VpnPacketBinding, VpnPacketLane) {
        (self.activation.binding, self.lane)
    }
}

/// Tracks both the original VPN lifetime and withdrawal of this particular handoff.
#[derive(Clone)]
pub struct WindowsPacketStop {
    vpn: StopContext,
    withdrawn: watch::Receiver<bool>,
}
impl WindowsPacketStop {
    pub fn requested(&self) -> bool {
        self.vpn.requested() || revoked(&self.withdrawn)
    }
    pub async fn cancelled(mut self) {
        if self.requested() {
            return;
        }
        tokio::select! {
            _ = self.vpn.cancelled() => {},
            _ = self.withdrawn.wait_for(|withdrawn| *withdrawn) => {},
        }
    }
}

pub struct WindowsPacketHandoff {
    lane: EstablishedWindowsPacketLane,
    stop: WindowsPacketStop,
    /// Sent once after the original helper has accepted this transfer.
    started: oneshot::Sender<()>,
    /// Sent after the final possible exchange and original lane close have settled.
    completion: WindowsPacketReporter,
}

impl WindowsPacketHandoff {
    pub fn lane(&self) -> &EstablishedWindowsPacketLane {
        &self.lane
    }
    pub fn stop(&self) -> &WindowsPacketStop {
        &self.stop
    }
    pub fn started_receiver_closed(&self) -> bool {
        self.started.is_closed()
    }
    pub fn into_parts(
        self,
    ) -> (
        EstablishedWindowsPacketLane,
        WindowsPacketStop,
        oneshot::Sender<()>,
        WindowsPacketReporter,
    ) {
        (self.lane, self.stop, self.started, self.completion)
    }
}

/// Read-only original attempt identity. Equal packet metadata may be retried.
#[derive(Clone)]
pub struct WindowsPacketAttempt(
    super::super::windows_packet_settlement::Attempt<WindowsPacketCompletion>,
);
impl WindowsPacketAttempt {
    pub fn same_attempt(&self, other: &Self) -> bool {
        self.0.same_attempt(&other.0)
    }
    pub fn observed(&self) -> Option<WindowsPacketCompletion> {
        self.0.observed()
    }
}

/// The sole reporting capability is moved into the original worker's envelope.
pub struct WindowsPacketReporter {
    attempt: WindowsPacketAttempt,
    notification: oneshot::Sender<WindowsPacketCompletion>,
}
impl WindowsPacketReporter {
    pub fn send(
        self,
        report: WindowsPacketCompletion,
    ) -> std::result::Result<(), WindowsPacketCompletion> {
        self.attempt.0.publish(self.notification, report)
    }
}

#[derive(Clone)]
pub struct WindowsPacketCompletion {
    pub lane_closed: bool,
    pub dropped_packets: u64,
    pub failed: bool,
}

impl WindowsPacketCompletion {
    pub(in crate::client) fn record(self, outcome: &mut Outcome) {
        outcome.io_workers_joined = true;
        outcome.packet_lane_closed = self.lane_closed;
        outcome.dropped_packets += self.dropped_packets;
        outcome.io_worker_failed |= self.failed || !self.lane_closed;
    }
}

pub(super) async fn forward<L: ClientNetworkLease, J: AdmissionJournal>(
    owner: &mut Cleanup<L, J>,
    sender: mpsc::Sender<WindowsPacketHandoff>,
    mut lane: EstablishedWindowsPacketLane,
    stop: StopContext,
    status: &watch::Sender<Status>,
) -> Result<()> {
    let lease = owner.lease.as_ref().ok_or(Failure::Backend)?;
    let (started, started_rx) = oneshot::channel();
    let (notification, mut completed) = oneshot::channel();
    let attempt = lane.attempt().clone();
    let completion = WindowsPacketReporter {
        attempt: attempt.clone(),
        notification,
    };
    // There is one owner and one opportunity to transfer. A full or closed queue
    // cannot safely accept a retry on a replacement operation.
    let permit = if stop.requested() {
        None
    } else {
        sender.try_reserve().ok()
    };
    let Some(permit) = permit else {
        lease.stop_packets();
        owner.outcome.packet_lane_closed = lane.lane.close().await.is_ok();
        owner.outcome.io_worker_failed |= !owner.outcome.packet_lane_closed;
        return Err(if stop.requested() {
            stop.failure()
        } else {
            Failure::Backend
        });
    };
    owner.outcome.io_workers_joined = false;
    let (withdraw, withdrawn) = watch::channel(false);
    permit.send(WindowsPacketHandoff {
        lane,
        stop: WindowsPacketStop {
            vpn: stop.clone(),
            withdrawn,
        },
        started,
        completion,
    });
    // The original registry retains the worker. Bound the caller's post-Stop wait,
    // then leave the same completion in Cleanup for settlement before any route step.
    let admission_deadline = Instant::now() + Duration::from_secs(15);
    let mut started_rx = Some(started_rx);
    let settled = loop {
        tokio::select! {
            biased;
            _ = stop.clone().cancelled() => {
                withdraw.send_replace(true);
                lease.stop_packets();
                break tokio::time::timeout(Duration::from_secs(15), &mut completed).await.ok();
            }
            report = &mut completed => break Some(report),
            _ = tokio::time::sleep_until(admission_deadline), if started_rx.is_some() => {
                withdraw.send_replace(true);
                lease.stop_packets();
                break None;
            }
            started = async { started_rx.as_mut().expect("start receiver present").await },
                if started_rx.is_some() => {
                started_rx = None;
                if started.is_err() { withdraw.send_replace(true); lease.stop_packets(); break None; }
                if !stop.requested() { status.send_replace(Status::Connected); }
            }
        }
    };
    withdraw.send_replace(true);
    lease.stop_packets();
    if let Some(Ok(report)) = settled {
        report.record(&mut owner.outcome);
    } else {
        owner.windows_completion = Some((completed, attempt));
        return Err(Failure::CleanupPending);
    }
    let terminal = if stop.requested() {
        stop.failure()
    } else {
        Failure::Backend
    };
    Err(terminal_after_join(
        terminal,
        owner.outcome.io_worker_failed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delayed_receiver_sees_withdrawal_while_original_vpn_remains_current() {
        let (_user, user) = watch::channel(false);
        let (_owner, owner) = watch::channel(None);
        let (_exclusion, exclusion) = watch::channel(false);
        let vpn = StopContext {
            user,
            owner,
            exclusion,
        };
        let (withdraw, withdrawn) = watch::channel(false);
        let handoff = WindowsPacketStop {
            vpn: vpn.clone(),
            withdrawn,
        };
        assert!(!handoff.requested());
        withdraw.send_replace(true);
        assert!(!vpn.requested());
        assert!(handoff.requested());
        tokio::time::timeout(Duration::from_secs(1), handoff.cancelled())
            .await
            .unwrap();
    }
}
