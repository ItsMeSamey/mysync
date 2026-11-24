//! Explicit Linux subnet owner retained by the actual packet enrollment.
//! Status remains Unsupported until the complete installed backend is qualified.
use super::*;
use centeral_vpn::subnet_helper::{
    actor::{Event, Settlement},
    frontend::Progress,
    role::{OriginalChild, OwnerProgress},
    spec::{FAMILY, Fields, Role, Spec},
};
use std::{
    net::IpAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::watch, task::JoinHandle, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSubnetConsumerPhase {
    Preparing,
    AwaitingConsent,
    Prepared,
    EnabledReceipt,
    CleanupPending,
    Closed,
}
/// Original-owner observations, not an operational forwarding qualification.
#[derive(Clone, Debug)]
pub struct DeviceSubnetConsumerSnapshot {
    pub plan: DeviceSubnetNativePlan,
    pub phase: DeviceSubnetConsumerPhase,
    pub operation_error: Option<String>,
    pub router_notice: Option<String>,
    pub cleanup_error: Option<String>,
    pub transit: DeviceSubnetTransit,
}
#[derive(Clone)]
pub struct DeviceSubnetConsumerHandle {
    original: Arc<Consumer>,
}
impl DeviceSubnetConsumerHandle {
    pub fn snapshot(&self) -> Result<DeviceSubnetConsumerSnapshot> {
        self.original.snapshot()
    }
    pub fn request_stop(&self) {
        self.original.request_stop();
    }
    /// Joins this original owner; cancellation retains its job and cleanup for retry.
    pub async fn join(&self) -> Result<()> {
        self.original.join().await
    }
}

struct Owned {
    prepared: Option<DeviceSubnetNativePrepared>,
    lease: Option<DeviceSubnetNativeLease>,
    cleanup: Option<DeviceSubnetNativeCleanup>,
    child: Option<OriginalChild>,
    spec: Option<Spec>,
    pending_from_tun: Option<Vec<u8>>,
    route: Option<crate::net::NativeRouteGuard>,
    prepared_link: Option<centeral_vpn::ip_plan::OwnedLinkName>,
}
pub(super) struct Consumer {
    stop: watch::Sender<bool>,
    owned: AsyncMutex<Owned>,
    job: AsyncMutex<Option<JoinHandle<()>>>,
    closed: AtomicBool,
    status: Mutex<DeviceSubnetConsumerSnapshot>,
}
impl Consumer {
    fn snapshot(&self) -> Result<DeviceSubnetConsumerSnapshot> {
        self.status
            .lock()
            .map(|status| status.clone())
            .map_err(|_| "Original consumer status poisoned".into())
    }
    fn phase(&self, phase: DeviceSubnetConsumerPhase) {
        if let Ok(mut status) = self.status.lock()
            && status.phase != DeviceSubnetConsumerPhase::Closed
            && (status.phase != DeviceSubnetConsumerPhase::CleanupPending
                || phase == DeviceSubnetConsumerPhase::Closed)
        {
            status.phase = phase;
        }
    }
    fn record_error(&self, error: String, cleanup: bool) {
        if let Ok(mut status) = self.status.lock() {
            let target = if cleanup {
                &mut status.cleanup_error
            } else {
                &mut status.operation_error
            };
            if target.is_none() {
                *target = Some(error);
            }
        }
    }
    /// These precommit waits own no detached operation. Stop cancels lock acquisition,
    /// while packet bytes and original child/cleanup stay in Owned outside the future.
    async fn until_stopped<T>(
        &self,
        gate: &Arc<crate::service::device_mesh::owner::Gate>,
        work: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut stop = self.stop.subscribe();
        let stopped = async {
            loop {
                if *stop.borrow_and_update() {
                    return;
                }
                if stop.changed().await.is_err() {
                    return;
                }
            }
        };
        let admission_closed = async {
            loop {
                let changed = gate.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if gate.closed() {
                    return;
                }
                changed.await;
            }
        };
        tokio::select! {
            biased;
            _ = stopped => Err("Original native consumer stopped".into()),
            _ = admission_closed => Err("Original subnet admission closed".into()),
            result = work => result,
        }
    }
    fn start(prepared: DeviceSubnetNativePrepared) -> Result<Arc<Self>> {
        let original = prepared
            .original
            .as_ref()
            .ok_or("Original subnet preparation consumed")?;
        if original.packet.peer.gate.closed() {
            return Err("Original subnet consumer admission stopped".into());
        }
        let writer = original.writer.clone();
        let status = Mutex::new(DeviceSubnetConsumerSnapshot {
            plan: original.plan.clone(),
            phase: DeviceSubnetConsumerPhase::Preparing,
            operation_error: None,
            router_notice: None,
            cleanup_error: None,
            transit: DeviceSubnetTransit::Unsupported,
        });
        let (stop, _) = watch::channel(false);
        let owner = Arc::new(Self {
            stop,
            owned: AsyncMutex::new(Owned {
                prepared: Some(prepared),
                lease: None,
                cleanup: None,
                child: None,
                spec: None,
                pending_from_tun: None,
                route: None,
                prepared_link: None,
            }),
            job: AsyncMutex::new(None),
            closed: AtomicBool::new(false),
            status,
        });
        let mut registered = writer
            .consumer
            .lock()
            .map_err(|_| "Subnet native consumer owner poisoned")?;
        if registered.is_some() {
            return Err("Original consumer already owned".into());
        }
        *registered = Some(owner.clone());
        let mut job = owner
            .job
            .try_lock()
            .map_err(|_| "New consumer job unexpectedly borrowed")?;
        let running = owner.clone();
        *job = Some(tokio::spawn(async move {
            let mut owned = running.owned.lock().await;
            if let Err(error) = running.drive(&mut owned).await {
                running.record_error(error, false);
            }
            running.request_stop();
            if let Err(error) = running.retire(&mut owned).await {
                running.record_error(error, true);
            }
        }));
        drop(job);
        drop(registered);
        Ok(owner)
    }
    pub(super) fn settled(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    pub(super) fn request_stop(&self) {
        self.stop.send_replace(true);
        self.phase(DeviceSubnetConsumerPhase::CleanupPending);
    }
    pub(super) async fn join(&self) -> Result<()> {
        self.request_stop();
        let mut job = self.job.lock().await;
        if let Some(original) = job.as_mut() {
            if original.await.is_err() {
                // Retained Owned still contains the original child and cleanup.
                job.take();
                self.record_error("Original native consumer task panicked".into(), false);
                return Err("Original native consumer task panicked; cleanup retained".into());
            }
            job.take();
        }
        if self.settled() {
            return Ok(());
        }
        let mut owned = self.owned.lock().await;
        let result = self.retire(&mut owned).await;
        if let Err(error) = &result {
            self.record_error(error.clone(), true);
        }
        result
    }
    async fn drive(&self, owned: &mut Owned) -> Result<()> {
        if *self.stop.borrow() {
            return Ok(());
        }
        let prepared = owned
            .prepared
            .take()
            .ok_or("Original consumer preparation absent")?;
        let gate = prepared
            .original
            .as_ref()
            .ok_or("Original preparation consumed")?
            .packet
            .peer
            .gate
            .clone();
        let (lease, cleanup) = self.until_stopped(&gate, prepared.activate()).await?;
        // Both returned capabilities are retained before any further await/creation.
        owned.cleanup = Some(cleanup);
        owned.lease = Some(lease);
        let lease = owned.lease.as_ref().expect("retained lease");
        let service = lease.original.packet.controller.service(false)?;
        let peer = &lease.original.packet.peer;
        let route_gate = peer.gate.clone();
        owned.route = Some(
            service
                .network
                .as_ref()
                .ok_or("Subnet network unavailable")?
                .bind_native_route(
                    peer.reviewed.binding.remote,
                    peer.reviewed
                        .binding
                        .generation
                        .ok_or("Original subnet generation absent")?,
                    move || route_gate.close(),
                )?,
        );
        owned.route.as_ref().expect("retained route").validate()?;
        let underlays = self.until_stopped(&gate, current_underlays(lease)).await?;
        let spec = make_spec(lease.plan(), underlays)?;
        if *self.stop.borrow() {
            return Ok(());
        }
        self.until_stopped(&gate, lease.validate_current()).await?;
        owned.spec = Some(spec.clone());
        self.phase(DeviceSubnetConsumerPhase::AwaitingConsent);
        owned.child = Some(
            OriginalChild::launch_with_ordinary_consent(spec)
                .map_err(|_| "Ordinary installed subnet helper unavailable")?,
        );
        if *self.stop.borrow() {
            return Ok(());
        }
        owned
            .child
            .as_mut()
            .expect("retained child")
            .open_original_channel()?;
        let mut stop = self.stop.subscribe();
        let mut next_check = Instant::now();
        loop {
            if *stop.borrow_and_update() {
                return Ok(());
            }
            let lease = owned.lease.as_ref().expect("retained lease");
            owned
                .route
                .as_ref()
                .ok_or("Original native route absent")?
                .validate()?;
            if Instant::now() >= next_check {
                self.until_stopped(&gate, lease.validate_current()).await?;
                if self.until_stopped(&gate, current_underlays(lease)).await?
                    != owned
                        .spec
                        .as_ref()
                        .expect("retained spec")
                        .fields()
                        .underlays
                {
                    return Err("Original consumer transport underlays changed".into());
                }
                if owned.prepared_link.is_none() {
                    owned
                        .child
                        .as_mut()
                        .expect("retained child")
                        .channel_mut()?
                        .heartbeat(now_ms()?)?;
                }
                next_check = Instant::now() + Duration::from_secs(1);
            }
            if let Some(bytes) = owned.pending_from_tun.as_ref() {
                // No detached send: the original packet path admits synchronously after its locks.
                self.until_stopped(&gate, lease.send_retained(bytes))
                    .await?;
                owned.pending_from_tun.take();
            }
            let child = owned.child.as_mut().expect("retained child");
            if owned.prepared_link.is_some() && child.channel_mut()?.can_queue_enable() {
                // A Prepared receipt can race a partially flushed heartbeat. Retain
                // its intent until the original frame finishes, then revalidate.
                self.until_stopped(&gate, lease.validate_current()).await?;
                owned
                    .route
                    .as_ref()
                    .ok_or("Original native route absent")?
                    .validate()?;
                if self.until_stopped(&gate, current_underlays(lease)).await?
                    != owned
                        .spec
                        .as_ref()
                        .expect("retained spec")
                        .fields()
                        .underlays
                    || *stop.borrow()
                {
                    return Err("Original consumer authority changed before Enable".into());
                }
                child.channel_mut()?.enable_after_verification(now_ms()?)?;
                owned.prepared_link.take();
            }
            if child.channel_mut()?.can_queue_write()
                && let Some(write) = self.until_stopped(&gate, lease.poll()).await?
            {
                child
                    .channel_mut()?
                    .queue_write(write.id, write.bytes, now_ms()?)?;
            }
            let waiting_for_packet = child.channel_mut()?.can_queue_write();
            tokio::select! {
                _ = stop.changed() => {},
                _ = lease.wait_stopping() => return Ok(()),
                _ = lease.wait_packet(), if waiting_for_packet => {},
                _ = tokio::time::sleep_until(next_check) => {},
                progress = child.progress_or_wait(Instant::now() + Duration::from_secs(20)) => {
                    match progress? {
                        OwnerProgress::Channel(Progress::Received(Event::PreparedNeedsVerification(link))) => {
                            owned.prepared_link = Some(link);
                            self.phase(DeviceSubnetConsumerPhase::Prepared);
                        }
                        OwnerProgress::Channel(Progress::Received(Event::EnabledClaim)) =>
                            self.phase(DeviceSubnetConsumerPhase::EnabledReceipt),
                        OwnerProgress::Channel(Progress::Received(Event::Packet { bytes, .. })) => {
                            owned.pending_from_tun = Some(bytes);
                        }
                        OwnerProgress::Channel(Progress::Received(Event::Settled { id, outcome })) => {
                            apply_settlement(lease, child, id, outcome)?;
                        }
                        OwnerProgress::Channel(Progress::Received(Event::RouterStatus(observation))) => {
                            // This is a bound, nonterminal observation; never set an
                            // operation error or stop the original packet/session owner.
                            if let Ok(mut status) = self.status.lock()
                                && status.phase == DeviceSubnetConsumerPhase::EnabledReceipt {
                                status.router_notice = observation.notice().map(str::to_owned);
                            }
                        }
                        OwnerProgress::Channel(Progress::Received(Event::Failed(code))) =>
                            return Err(format!("Original subnet helper reported {code:?}")),
                        OwnerProgress::Channel(Progress::ReadClosed)
                        | OwnerProgress::Child(_) | OwnerProgress::OriginalIoRetired
                        | OwnerProgress::OutgoingCloseUnresolved =>
                            return Err("Original subnet helper ended before requested Stop".into()),
                        _ => {}
                    }
                }
            }
        }
    }
    async fn retire(&self, owned: &mut Owned) -> Result<()> {
        self.request_stop();
        if let Some(prepared) = owned.prepared.take() {
            drop(prepared);
        }
        if let Some(lease) = &owned.lease {
            lease.request_stop();
        }
        owned.pending_from_tun.take();
        owned.prepared_link.take();
        if let Some(child) = &mut owned.child {
            child.request_stop();
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if Instant::now() >= deadline {
                    return Err("Original consumer cleanup pending".into());
                }
                // Handoff failure keeps the actual child. The role owner permits this
                // ordinary consent cancellation only when no channel was exposed.
                if child.channel_mut().is_err() {
                    if child.cancel_before_handoff(deadline).await.is_err() {
                        // A failed once-only transport conversion cannot re-enter
                        // consent cancellation; reconcile that same original child.
                        match child
                            .wait_original(deadline)
                            .await
                            .map_err(|_| "Original consumer consent closure pending")?
                        {
                            centeral_vpn::helper_launcher::ChildCompletion::Exited(_) => {}
                            centeral_vpn::helper_launcher::ChildCompletion::Pending { .. } => {
                                return Err("Original consumer child remains owned".into());
                            }
                        }
                    }
                    break;
                }
                match child.progress_or_wait(deadline).await? {
                    OwnerProgress::Channel(Progress::Received(Event::Settled { id, outcome })) => {
                        apply_settlement(
                            owned.lease.as_ref().ok_or("Original lease absent")?,
                            child,
                            id,
                            outcome,
                        )?;
                    }
                    OwnerProgress::OriginalIoRetired => break,
                    OwnerProgress::DrainPending | OwnerProgress::OutgoingCloseUnresolved => {
                        return Err("Original consumer I/O cleanup pending".into());
                    }
                    _ => {}
                }
            }
            if !child.actual_child_exit_observed() {
                return Err("Original consumer child remains owned".into());
            }
            // Only after actual original exit and original reader drain can missing ACKs
            // become unknown. A protocol claim alone never calls writer_joined.
            if let Some(cleanup) = &owned.cleanup {
                cleanup.writer_joined().await?;
            }
            if !child.protocol_resource_closure_observed() {
                return Err("Original consumer route cleanup lacks its exact receipt".into());
            }
        } else if let Some(cleanup) = &owned.cleanup {
            // Launch never returned a child; this owner created no descriptor or task.
            cleanup.writer_joined().await?;
        }
        owned.child.take();
        owned.cleanup.take();
        owned.lease.take();
        owned.spec.take();
        owned.route.take();
        self.closed.store(true, Ordering::Release);
        self.phase(DeviceSubnetConsumerPhase::Closed);
        Ok(())
    }
}
fn apply_settlement(
    lease: &DeviceSubnetNativeLease,
    child: &mut OriginalChild,
    id: u64,
    outcome: Settlement,
) -> Result<()> {
    lease.settle_write(
        id,
        match outcome {
            Settlement::Written => DeviceSubnetWriteOutcome::Written,
            Settlement::NotAttempted => DeviceSubnetWriteOutcome::NotAttempted,
        },
    )?;
    child.channel_mut()?.settlement_applied(id, outcome)
}
async fn current_underlays(lease: &DeviceSubnetNativeLease) -> Result<Vec<IpAddr>> {
    let service = lease.original.packet.controller.service(false)?;
    let mut underlays = service
        .network
        .as_ref()
        .ok_or("Subnet network unavailable")?
        .native_underlay_destinations()?;
    underlays.sort();
    underlays.dedup();
    lease.validate_current().await?;
    Ok(underlays)
}
fn identity<const N: usize>(value: &str) -> Result<[u8; N]> {
    hex::decode(value)
        .map_err(|_| "Invalid original subnet identity")?
        .try_into()
        .map_err(|_| "Original subnet identity length differs".into())
}
fn make_spec(plan: &DeviceSubnetNativePlan, underlays: Vec<IpAddr>) -> Result<Spec> {
    bound_spec(plan, underlays, rand::random())
}
// Bind helper comparison fields to the original packet plan. This constructor
// grants no native admission; the original reviewed enrollment owns admission.
fn bound_spec(
    plan: &DeviceSubnetNativePlan,
    underlays: Vec<IpAddr>,
    allocation: [u8; 16],
) -> Result<Spec> {
    let role = match plan.role {
        DeviceSubnetNativeRole::Consumer => Role::Consumer,
        DeviceSubnetNativeRole::Router => Role::Router,
    };
    Spec::new(Fields {
        family: FAMILY.into(),
        allocation,
        role,
        account: identity(&plan.account)?,
        local_device: identity(&plan.local_device)?,
        remote_device: identity(&plan.remote_device)?,
        provider_instance: identity(&plan.provider_instance)?,
        session: plan.session.clone(),
        generation: plan.generation,
        local_address: plan.local_address,
        consumer_address: plan.consumer_address,
        prefix: plan.prefix,
        mtu: plan.mtu,
        grant_revision: plan.grant_revision,
        publication_revision: plan.publication_revision,
        expires_at_ms: plan.expires_at_ms,
        underlays,
    })
}
fn now_ms() -> Result<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "Original consumer clock unavailable")?
            .as_millis(),
    )
    .map_err(|_| "Original consumer clock exceeds bound".into())
}
impl DeviceSubnetNativePrepared {
    /// Explicit ordinary-consent action on this already negotiated consumer capability.
    /// No restored state, advertisement, import, or status read calls this operation.
    /// The enrollment retains the original child and cleanup even if this result is lost.
    pub fn start_linux_consumer(self) -> Result<DeviceSubnetConsumerHandle> {
        if self.plan().role != DeviceSubnetNativeRole::Consumer {
            return Err("Native consumer entry requires the original Consumer role".into());
        }
        self.start_linux_native()
    }
    /// Called only by the explicit reviewed session workflow after negotiation.
    /// Both roles retain the same owner and request their fixed ordinary consent action.
    pub(in crate::service::device_mesh) fn start_linux_native(
        self,
    ) -> Result<DeviceSubnetConsumerHandle> {
        Consumer::start(self).map(|original| DeviceSubnetConsumerHandle { original })
    }
}

#[cfg(test)]
pub(super) async fn stop_while_original_state_is_held(
    prepared: DeviceSubnetNativePrepared,
    service: &CenteralService,
) -> Result<()> {
    // The real paired fixture supplies its actual negotiated preparation and State.
    // Activation cannot complete or launch a helper while this exact lock is held.
    let held_state = service.state.lock().await;
    let owner = prepared.start_linux_native()?.original;
    let entered = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if owner.owned.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let handle = DeviceSubnetConsumerHandle {
        original: owner.clone(),
    };
    // Status stays observable while drive owns its long-lived capability mutex.
    let before_stop = handle.snapshot();
    owner.request_stop();
    let stopping = handle.snapshot();
    let stopped_while_held = matches!(
        tokio::time::timeout(Duration::from_secs(2), owner.join()).await,
        Ok(Ok(()))
    );
    drop(held_state);
    // Attempt original cleanup even if the assertion being tested failed.
    let cleanup = tokio::time::timeout(Duration::from_secs(5), owner.join())
        .await
        .map_err(|_| "Original test consumer cleanup deadline")?;
    cleanup?;
    let owned = owner.owned.lock().await;
    let closed = handle.snapshot();
    if !entered
        || !stopped_while_held
        || !owner.settled()
        || owned.child.is_some()
        || owned.lease.is_some()
        || owned.cleanup.is_some()
        || !matches!(
            before_stop,
            Ok(DeviceSubnetConsumerSnapshot {
                phase: DeviceSubnetConsumerPhase::Preparing,
                ..
            })
        )
        || !matches!(
            stopping,
            Ok(DeviceSubnetConsumerSnapshot {
                phase: DeviceSubnetConsumerPhase::CleanupPending,
                ..
            })
        )
        || !matches!(
            closed,
            Ok(DeviceSubnetConsumerSnapshot {
                phase: DeviceSubnetConsumerPhase::Closed,
                transit: DeviceSubnetTransit::Unsupported,
                cleanup_error: None,
                ..
            })
        )
    {
        return Err(
            "Consumer Stop waited for held original State or retained unstarted ownership".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod role_contract_tests {
    use super::*;

    fn router_plan() -> DeviceSubnetNativePlan {
        DeviceSubnetNativePlan {
            role: DeviceSubnetNativeRole::Router,
            account: hex::encode([1; 32]),
            local_device: hex::encode([2; 32]),
            remote_device: hex::encode([3; 32]),
            provider_instance: hex::encode([4; 16]),
            session: "original-incoming-session".into(),
            generation: 7,
            local_address: "100.64.0.3".parse().unwrap(),
            consumer_address: "100.64.0.2".parse().unwrap(),
            prefix: centeral_sdk::subnet::Ipv4Prefix::new("192.168.40.0".parse().unwrap(), 24)
                .unwrap(),
            mtu: 1280,
            grant_revision: 11,
            publication_revision: 13,
            expires_at_ms: u64::MAX,
        }
    }

    #[test]
    fn router_plan_keeps_local_and_consumer_addresses_distinct_without_native_admission() {
        let mut plan = router_plan();
        let underlays = vec!["198.51.100.2".parse().unwrap()];
        let spec = bound_spec(&plan, underlays.clone(), [5; 16]).unwrap();
        assert_eq!(spec.fields().role, Role::Router);
        assert_eq!(spec.fields().local_address, plan.local_address);
        assert_eq!(spec.fields().consumer_address, plan.consumer_address);
        assert_eq!(
            make_spec(&plan, underlays.clone()).unwrap().fields().role,
            Role::Router
        );
        plan.local_address = plan.consumer_address;
        assert!(bound_spec(&plan, underlays.clone(), [5; 16]).is_err());
        plan.role = DeviceSubnetNativeRole::Consumer;
        assert_eq!(
            make_spec(&plan, underlays).unwrap().fields().role,
            Role::Consumer
        );
    }

    #[test]
    fn original_router_binding_keeps_session_authority_and_rejects_foreign_underlay_scope() {
        let plan = router_plan();
        let spec = bound_spec(&plan, vec!["198.51.100.2".parse().unwrap()], [5; 16]).unwrap();
        let fields = spec.fields();
        assert_eq!(
            (
                fields.account,
                fields.local_device,
                fields.remote_device,
                fields.provider_instance
            ),
            ([1; 32], [2; 32], [3; 32], [4; 16])
        );
        assert_eq!(
            (
                &fields.session,
                fields.generation,
                fields.prefix,
                fields.grant_revision,
                fields.publication_revision,
                fields.expires_at_ms
            ),
            (&plan.session, 7, plan.prefix, 11, 13, u64::MAX)
        );
        assert!(bound_spec(&plan, vec!["192.168.40.2".parse().unwrap()], [5; 16]).is_err());
    }
}
