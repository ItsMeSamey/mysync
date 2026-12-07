//! Explicit native host enrollment. One retained helper/TUN serves bounded peer grants.
//! This consumes the real coordinator; no incoming frame or restored store starts a helper.
use super::{CenteralService, Slot, coordinator, owner};
use centeral_sdk::device_names::NameTarget;
use centeral_vpn::mesh_frontend::{
    Delivery, Event, Host, HostConfig, NameAnswer, PeerConfig, PeerKey, StopSignal,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, watch},
    task::JoinHandle,
    time::Instant,
};
type Result<T> = std::result::Result<T, String>;
const MAX_PEERS: usize = 32;
const SETUP: Duration = Duration::from_secs(60);
const STOP_WAIT: Duration = Duration::from_secs(20);

/// Created only after the ordinary caller explicitly chooses native mesh for this
/// already negotiated own-device coordinator. It grants no access by itself.
pub(super) struct Review {
    device_names: bool,
    exact_device_names: bool,
    caller_epoch: Option<u64>,
    coordinator: Arc<coordinator::Coordinator>,
    binding: owner::NativeBinding,
}
impl Review {
    pub(super) fn with_device_names(mut self) -> Self {
        self.device_names = true;
        self
    }
    pub(super) fn with_exact_device_names(mut self, requested: bool) -> Self {
        self.device_names = requested;
        self.exact_device_names = true;
        self
    }
    pub(super) fn for_caller(mut self, epoch: u64) -> Self {
        self.caller_epoch = Some(epoch);
        self
    }
    pub(super) async fn capture(
        service: &CenteralService,
        coordinator: Arc<coordinator::Coordinator>,
    ) -> Result<Self> {
        let binding = coordinator
            .native_binding(service)
            .await?
            .ok_or("mesh coordinator busy; review again")?;
        Ok(Self {
            device_names: false,
            exact_device_names: false,
            caller_epoch: None,
            coordinator,
            binding,
        })
    }
    async fn check(&self, service: &CenteralService) -> Result<bool> {
        let Some(current) = self.coordinator.native_binding(service).await? else {
            return Ok(false);
        };
        if current != self.binding {
            return Err("native mesh reviewed binding or underlays changed".into());
        }
        Ok(true)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    ConsentAndSetup,
    HostOwned,
    Active,
    Stopping,
    CleanupPending,
    Closed,
}
#[derive(Clone, Debug)]
pub(super) struct Status {
    pub phase: Phase,
    pub installed_peers: BTreeMap<[u8; 32], Ipv4Addr>,
    pub write_acks: u64,
    pub write_failures: u64,
    pub unknown_deliveries: u64,
    pub error: Option<String>,
    pub child_exit: Option<String>,
    pub names_configured: bool,
}
#[derive(Default)]
struct Job {
    handle: Option<JoinHandle<()>>,
    joined: bool,
    panic: Option<String>,
}
struct Member {
    review: Review,
    key: PeerKey,
    stop_sent: bool,
    deadline: Instant,
}
#[derive(Default)]
struct Owned {
    host: Option<Host<owner::Packet>>,
    config: Option<HostConfig>,
    members: BTreeMap<[u8; 32], Member>,
    pending: VecDeque<Review>,
    sequence: u64,
    host_owned: bool,
    stop_sent: bool,
    cleanup_pending: bool,
    channel_ended: bool,
    retry_seen: u64,
    next_heartbeat: Option<Instant>,
    next_device: Option<[u8; 32]>,
    name_queries: VecDeque<(u64, NameTarget)>,
    name_turn: bool,
}
pub(super) struct NativeHost {
    device_names: bool,
    name_account: [u8; 32],
    name_local: [u8; 32],
    admission: StopSignal,
    stop: watch::Sender<bool>,
    retry: watch::Sender<u64>,
    commands: mpsc::Sender<Review>,
    // Non-owning control references permit immediate gate closure without the actor lock.
    controls: Mutex<BTreeMap<[u8; 32], Arc<coordinator::Coordinator>>>,
    owned: AsyncMutex<Owned>,
    job: AsyncMutex<Job>,
    status: Mutex<Status>,
}
struct CloseAdmission(Arc<NativeHost>);
impl Drop for CloseAdmission {
    fn drop(&mut self) {
        self.0.request_stop();
    }
}
impl Slot {
    /// Explicit native action, separate from store enablement and session negotiation.
    pub(super) fn start_native(
        &self,
        service: &CenteralService,
        review: Review,
    ) -> Result<Arc<NativeHost>> {
        let mut slot = self.inner.lock().map_err(|_| "mesh slot poisoned")?;
        if slot.stopped
            || review
                .caller_epoch
                .is_some_and(|epoch| epoch != slot.caller_epoch)
            || slot.native.is_some()
            || slot.platform.is_some()
        {
            return Err("original native mesh host still owned".into());
        }
        let (stop, _) = watch::channel(false);
        let (retry, _) = watch::channel(0);
        let (commands, receiver) = mpsc::channel(MAX_PEERS);
        let remote = review.binding.peer_device;
        let native = Arc::new(NativeHost {
            device_names: review.device_names,
            name_account: review.binding.account,
            name_local: review.binding.local_device,
            admission: StopSignal::default(),
            stop,
            retry,
            commands,
            controls: Mutex::new(BTreeMap::from([(remote, review.coordinator.clone())])),
            owned: AsyncMutex::new(Owned::default()),
            job: AsyncMutex::new(Job::default()),
            status: Mutex::new(Status {
                phase: Phase::ConsentAndSetup,
                installed_peers: BTreeMap::new(),
                write_acks: 0,
                write_failures: 0,
                unknown_deliveries: 0,
                error: None,
                child_exit: None,
                names_configured: false,
            }),
        });
        slot.native = Some(native.clone());
        let worker = native.clone();
        let service = service.clone();
        let close = CloseAdmission(native.clone());
        native
            .job
            .try_lock()
            .map_err(|_| "new native job unexpectedly locked")?
            .handle = Some(tokio::spawn(async move {
            let _close = close;
            let mut owned = worker.owned.lock().await;
            if let Err(error) = worker.run(&service, &mut owned, review, receiver).await {
                worker.note_error(error);
                worker.request_stop();
                if let Err(error) = worker.drain(&mut owned).await {
                    worker.note_error(error);
                    worker
                        .status
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .phase = Phase::CleanupPending;
                }
            }
        }));
        Ok(native)
    }
    pub(super) async fn stop_native(&self) -> Result<()> {
        let native = self
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?
            .native
            .clone();
        if let Some(native) = native {
            native.stop_and_join().await?;
            let mut slot = self.inner.lock().map_err(|_| "mesh slot poisoned")?;
            if slot
                .native
                .as_ref()
                .is_some_and(|saved| Arc::ptr_eq(saved, &native))
            {
                slot.native.take();
            }
        }
        Ok(())
    }
}
impl NativeHost {
    pub(super) fn device_names_requested(&self) -> bool {
        self.device_names
    }
    pub(super) fn resolved_name(&self, device: [u8; 32]) -> Option<String> {
        let status = self.status();
        (self.device_names
            && status.names_configured
            && status.phase == Phase::Active
            && (status.installed_peers.contains_key(&device) || device == self.name_local))
            .then(|| centeral_vpn::mesh_frontend::device_hostname(&self.name_account, &device))
    }
    pub(super) fn contains_peer(&self, device: [u8; 32]) -> bool {
        self.controls
            .lock()
            .is_ok_and(|controls| controls.contains_key(&device))
    }
    pub(super) fn installed_routes(&self) -> BTreeMap<String, (Ipv4Addr, Option<String>)> {
        let status = self.status();
        if self.admission.is_closed() || status.phase != Phase::Active {
            return BTreeMap::new();
        }
        let names = self.device_names && status.names_configured;
        status
            .installed_peers
            .into_iter()
            .map(|(device, address)| {
                let name = names.then(|| {
                    centeral_vpn::mesh_frontend::device_hostname(&self.name_account, &device)
                });
                (hex::encode(device), (address, name))
            })
            .collect()
    }
    pub(super) fn installed_peer_address(&self, peer: [u8; 32]) -> Option<Ipv4Addr> {
        let status = self.status();
        if self.admission.is_closed() || status.phase != Phase::Active {
            return None;
        }
        status.installed_peers.get(&peer).copied()
    }
    pub(super) fn status(&self) -> Status {
        // Read membership and installed values under the same ordering as PeerClosed.
        let controls = self.controls.lock().unwrap_or_else(|e| e.into_inner());
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        status.installed_peers.retain(|device, _| {
            controls
                .get(device)
                .is_some_and(|coordinator| !coordinator.stopping())
        });
        if status.installed_peers.is_empty() && status.phase == Phase::Active {
            status.phase = Phase::HostOwned;
        }
        status
    }
    fn remove_peer_control(&self, device: [u8; 32]) -> Result<()> {
        // A replacement cannot enter controls until the original installed value is retired.
        let mut controls = self
            .controls
            .lock()
            .map_err(|_| "native controls poisoned")?;
        controls.remove(&device);
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .installed_peers
            .remove(&device);
        Ok(())
    }
    fn note_error(&self, error: String) {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).error = Some(error);
    }
    pub(super) fn request_stop(&self) {
        self.admission.close();
        self.stop.send_replace(true);
        for coordinator in self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            coordinator.request_stop();
        }
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.installed_peers.clear();
        status.names_configured = false;
        if status.phase != Phase::Closed {
            status.phase = Phase::Stopping;
        }
    }
    /// New peers share the same original helper, local address and MTU. No host reopening.
    pub(super) fn add_reviewed(&self, review: Review) -> Result<()> {
        if (review.device_names && !self.device_names)
            || (review.exact_device_names && review.device_names != self.device_names)
        {
            return Err("Disconnect the original native host before changing device names".into());
        }
        let mut controls = self
            .controls
            .lock()
            .map_err(|_| "native controls poisoned")?;
        if *self.stop.borrow()
            || controls.len() >= MAX_PEERS
            || controls.contains_key(&review.binding.peer_device)
        {
            return Err("native mesh stopped, full, or peer still owned".into());
        }
        let device = review.binding.peer_device;
        let coordinator = review.coordinator.clone();
        self.commands
            .try_send(review)
            .map_err(|_| "native mesh control queue full or closed")?;
        controls.insert(device, coordinator);
        Ok(())
    }
    /// Explicit retry requests only the original stopped helper's cleanup operation.
    pub(super) fn retry_cleanup(&self) -> Result<()> {
        self.request_stop();
        let next = self
            .retry
            .borrow()
            .checked_add(1)
            .ok_or("native cleanup retry exhausted")?;
        self.retry.send_replace(next);
        Ok(())
    }
    pub(super) async fn stop_and_join(&self) -> Result<()> {
        self.retry_cleanup()?;
        let mut job = self.job.lock().await;
        if !job.joined {
            let handle = job
                .handle
                .as_mut()
                .ok_or("native helper task ownership missing")?;
            match tokio::time::timeout(STOP_WAIT, handle).await {
                Err(_) => {
                    return Err(
                        "native helper closure remains pending; original task retained".into(),
                    );
                }
                Ok(Err(error)) => job.panic = Some(format!("native helper task failed: {error}")),
                Ok(Ok(())) => {}
            }
            job.handle.take();
            job.joined = true;
        }
        let mut owned = self.owned.lock().await;
        if owned
            .host
            .as_ref()
            .is_some_and(|host| !host.cleanup_complete())
        {
            // The original worker has really joined. Recover its retained channel/child,
            // never launch a replacement. Cancelling this borrowed drain leaves Owned.
            tokio::time::timeout(STOP_WAIT, self.drain(&mut owned))
                .await
                .map_err(|_| "native cleanup remains pending after original task join")??;
        }
        if let Some(error) = &job.panic {
            return Err(error.clone());
        }
        if owned
            .host
            .as_ref()
            .is_some_and(|host| !host.cleanup_complete())
        {
            return Err("native helper root cleanup or original child exit unresolved".into());
        }
        if self.status().phase != Phase::Closed {
            return Err("native helper lifecycle did not close".into());
        }
        Ok(())
    }
    async fn run(
        &self,
        service: &CenteralService,
        owned: &mut Owned,
        first: Review,
        mut commands: mpsc::Receiver<Review>,
    ) -> Result<()> {
        if !first.check(service).await? {
            return Err("native review is temporarily busy; no helper launched".into());
        }
        let config = host_config(&first.binding)?;
        {
            // Excludes service retirement across child spawn and publication. No await or
            // fallible work after launch before the original Host enters retained Owned.
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "mesh slot poisoned")?;
            if slot.stopped || *self.stop.borrow() {
                return Err("native mesh stopped before launch".into());
            }
            owned.host = Some(Host::launch(config.clone(), self.admission.clone())?);
        }
        owned.config = Some(config);
        let opened = owned
            .host
            .as_mut()
            .ok_or("original native host missing")?
            .open_channel_with_device_names(first.binding.underlays.clone(), self.device_names);
        owned.pending.push_back(first);
        if let Err(error) = opened {
            self.note_error(error);
            self.request_stop();
            owned.channel_ended = true;
        }
        let setup_deadline = Instant::now() + SETUP;
        let mut stopped = self.stop.subscribe();
        let mut retry = self.retry.subscribe();
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            if *stopped.borrow() {
                owned
                    .host
                    .as_mut()
                    .ok_or("native host missing")?
                    .stop_admission();
                if owned
                    .host
                    .as_ref()
                    .is_some_and(|host| !host.native_open_possible())
                {
                    owned.channel_ended = true;
                }
            }
            if !*stopped.borrow() && !owned.host_owned && Instant::now() >= setup_deadline {
                self.note_error("native consent/setup deadline elapsed".into());
                self.request_stop();
            }
            let retry_now = *retry.borrow();
            if retry_now != owned.retry_seen {
                owned.retry_seen = retry_now;
                owned.stop_sent = false;
                owned.cleanup_pending = false;
            }
            if *stopped.borrow()
                && !owned.stop_sent
                && !owned.cleanup_pending
                && !owned.channel_ended
            {
                let host = owned.host.as_mut().ok_or("native host missing")?;
                if host.can_send() {
                    host.stop_host()?;
                    owned.stop_sent = true;
                }
            }
            if owned.channel_ended || owned.host.as_ref().is_some_and(Host::native_closed) {
                let host = owned.host.as_mut().ok_or("native host missing")?;
                host.stop_admission();
                let _ = host.close_channel().await;
                let joined = host
                    .wait_original(Instant::now() + Duration::from_millis(20))
                    .await?;
                self.receipts(host);
                if joined {
                    self.status
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .child_exit = host.child_exit().map(str::to_owned);
                    if !host.cleanup_complete() {
                        return Err("original helper exited without native cleanup receipt".into());
                    }
                    self.mark_closed();
                    return Ok(());
                }
            }
            if owned.host.as_ref().is_some_and(Host::cleanup_complete) {
                self.mark_closed();
                return Ok(());
            }
            if !*stopped.borrow() {
                tokio::select! {
                    result = self.pump(service, owned) => if let Err(error) = result { self.note_error(error); self.request_stop(); },
                    _ = stopped.changed() => {},
                }
            }
            enum Next {
                Event(Result<Event>),
                Tick,
                Stop,
                Retry,
                Add(Option<Box<Review>>),
            }
            let event = {
                let host = owned.host.as_mut().ok_or("native host missing")?;
                tokio::select! {
                    event = host.progress(), if !owned.channel_ended => Next::Event(event),
                    _ = tick.tick() => Next::Tick,
                    _ = stopped.changed() => Next::Stop,
                    _ = retry.changed() => Next::Retry,
                    add = commands.recv(), if !*stopped.borrow() => Next::Add(add.map(Box::new)),
                }
            };
            match event {
                Next::Stop | Next::Retry => {}
                Next::Add(Some(review)) => {
                    if owned.pending.len() + owned.members.len() >= MAX_PEERS {
                        self.request_stop();
                    } else {
                        owned.pending.push_back(*review);
                    }
                }
                Next::Add(None) => self.request_stop(),
                Next::Event(Err(error)) => {
                    self.note_error(error);
                    self.request_stop();
                    owned.channel_ended = true;
                }
                Next::Event(Ok(event)) => self.event(service, owned, event).await?,
                Next::Tick => {}
            }
            if let Some(host) = owned.host.as_mut() {
                self.receipts(host);
            }
        }
    }
    async fn drain(&self, owned: &mut Owned) -> Result<()> {
        self.request_stop();
        let Some(host) = owned.host.as_mut() else {
            self.mark_closed();
            return Ok(());
        };
        host.stop_admission();
        if !host.native_open_possible() {
            owned.channel_ended = true;
        }
        let mut retry = self.retry.subscribe();
        loop {
            let observed = *retry.borrow();
            if observed != owned.retry_seen {
                owned.retry_seen = observed;
                owned.stop_sent = false;
                owned.cleanup_pending = false;
            }
            if !owned.channel_ended
                && !host.native_closed()
                && !owned.stop_sent
                && !owned.cleanup_pending
                && host.can_send()
            {
                if let Err(error) = host.stop_host() {
                    self.note_error(error);
                    owned.channel_ended = true;
                } else {
                    owned.stop_sent = true;
                }
            }
            if owned.channel_ended || host.native_closed() {
                let _ = host.close_channel().await;
                if host
                    .wait_original(Instant::now() + Duration::from_millis(20))
                    .await?
                {
                    self.receipts(host);
                    self.status
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .child_exit = host.child_exit().map(str::to_owned);
                    if !host.cleanup_complete() {
                        return Err(
                            "helper exit observed; exact native cleanup remains unknown".into()
                        );
                    }
                    self.mark_closed();
                    return Ok(());
                }
            }
            let event = tokio::select! {
                event = host.progress(), if !owned.channel_ended => Some(event),
                _ = retry.changed() => None,
                _ = tokio::time::sleep(Duration::from_millis(25)) => None,
            };
            match event {
                Some(Ok(Event::CleanupPending)) => {
                    owned.cleanup_pending = true;
                    self.status.lock().unwrap_or_else(|e| e.into_inner()).phase =
                        Phase::CleanupPending;
                }
                Some(Ok(Event::ChannelEnded)) => owned.channel_ended = true,
                Some(Err(error)) => {
                    self.note_error(error);
                    owned.channel_ended = true;
                }
                _ => {}
            }
            self.receipts(host);
        }
    }
    fn receipts(&self, host: &mut Host<owner::Packet>) {
        let receipts = host.take_receipts();
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        for receipt in receipts {
            match receipt.delivery {
                Delivery::Written { .. } => status.write_acks = status.write_acks.saturating_add(1),
                Delivery::Failed => status.write_failures = status.write_failures.saturating_add(1),
                Delivery::UnknownAfterWriterClosure => {
                    status.unknown_deliveries = status.unknown_deliveries.saturating_add(1)
                }
                _ => status.unknown_deliveries = status.unknown_deliveries.saturating_add(1),
            }
        }
    }
    fn mark_closed(&self) {
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.installed_peers.clear();
        status.names_configured = false;
        status.phase = Phase::Closed;
    }
    async fn event(
        &self,
        service: &CenteralService,
        owned: &mut Owned,
        event: Event,
    ) -> Result<()> {
        match event {
            Event::NameQuery { id, device } => {
                if !self.device_names {
                    return Err("unrequested original DNS query".into());
                }
                if owned.name_queries.len() >= 16 {
                    return Ok(());
                }
                if !*self.stop.borrow() {
                    owned
                        .name_queries
                        .push_back((id, NameTarget::Device(device)));
                }
            }
            Event::NameAliasQuery { id, label } => {
                if !self.device_names
                    || !owned
                        .host
                        .as_ref()
                        .is_some_and(|host| host.name_aliases_enabled())
                {
                    return Err("unrequested original DNS alias query".into());
                }
                if centeral_sdk::device_names::alias_label(&label).as_deref()
                    != Some(label.as_str())
                {
                    return Err("invalid original DNS alias query".into());
                }
                if owned.name_queries.len() >= 16 {
                    return Ok(());
                }
                if !*self.stop.borrow() {
                    owned.name_queries.push_back((id, NameTarget::Alias(label)));
                }
            }
            Event::NamesConfigured => {
                if !self.device_names {
                    return Err("unrequested DNS configuration receipt".into());
                }
                if !*self.stop.borrow() {
                    self.status
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .names_configured = true;
                }
            }
            Event::HostOwned { .. } => {
                owned.host_owned = true;
                owned.next_heartbeat = Some(Instant::now());
                if !*self.stop.borrow() {
                    self.status.lock().unwrap_or_else(|e| e.into_inner()).phase = Phase::HostOwned;
                }
            }
            Event::PeerInstalled(key) => {
                owned
                    .members
                    .values()
                    .find(|member| member.key == key)
                    .ok_or("native install has no coordinator")?;
                // A fresh pump validation combines this real installation with the
                // current account, policy, session and transport before reporting Active.
            }
            Event::Packet { peer, bytes } => {
                let member = owned
                    .members
                    .values()
                    .find(|member| member.key == peer)
                    .ok_or("native packet has no coordinator")?;
                if !member.review.coordinator.stopping() {
                    let result = member.review.coordinator.native_send(service, bytes).await;
                    if let Err(error) = result {
                        self.note_error(error);
                        member.review.coordinator.request_stop();
                    }
                }
            }
            Event::PeerClosed(key) => {
                let device = owned
                    .members
                    .iter()
                    .find(|(_, member)| member.key == key)
                    .map(|(device, _)| *device)
                    .ok_or("native close has no coordinator")?;
                owned.members.remove(&device);
                self.remove_peer_control(device)?;
            }
            Event::HostClosed => {
                self.request_stop();
            }
            Event::CleanupPending => {
                self.request_stop();
                owned.cleanup_pending = true;
                self.status.lock().unwrap_or_else(|e| e.into_inner()).phase = Phase::CleanupPending;
                self.note_error(
                    "original helper retains native cleanup debt; explicit retry required".into(),
                );
            }
            Event::ChannelEnded => {
                if owned
                    .host
                    .as_ref()
                    .is_some_and(|host| !host.native_closed())
                {
                    self.note_error(
                        "original helper channel ended before native closure receipt".into(),
                    );
                }
                self.request_stop();
                owned.channel_ended = true;
            }
            Event::HelperFailed => {
                self.note_error("original native helper rejected operation".into());
                self.request_stop();
            }
            Event::HelperStarted
            | Event::LocalFrameFlushed
            | Event::WriteSettled
            | Event::PeerQuiesced(_) => {}
            _ => return Err("unsupported native helper event".into()),
        }
        Ok(())
    }
    async fn pump(&self, service: &CenteralService, owned: &mut Owned) -> Result<()> {
        let peer_addresses = owned.members_addresses();
        let config = owned.config.as_ref().ok_or("host config missing")?;
        let host = owned.host.as_mut().ok_or("native host missing")?;
        if !host.can_send() {
            return Ok(());
        }
        let mut live = Vec::new();
        let mut installed_addresses = BTreeMap::new();
        // Control invalidation precedes packet selection; one busy peer cannot hide
        // another peer's revocation. Actual data dequeue revalidates again below.
        for (device, member) in &mut owned.members {
            if member.review.coordinator.stopping()
                || Instant::now() >= member.deadline && !host.peer_installed(member.key)
            {
                member.review.coordinator.request_stop();
            } else {
                match member.review.coordinator.native_binding(service).await {
                    Ok(Some(current))
                        if same_peer(&current, &member.review.binding)
                            && underlays_safe(config, &peer_addresses, &current.underlays) =>
                    {
                        if host.peer_installed(member.key) {
                            live.push(*device);
                            installed_addresses
                                .insert(*device, addresses(&member.review.binding).1);
                        }
                    }
                    Ok(None) => {}
                    _ => member.review.coordinator.request_stop(),
                }
            }
            if member.review.coordinator.stopping() {
                self.status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .installed_peers
                    .remove(device);
                if !member.stop_sent {
                    host.stop_peer(member.key)?;
                    member.stop_sent = true;
                    return Ok(());
                }
            }
        }
        {
            let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            status.installed_peers = installed_addresses;
            // A busy validation pass is not a cached authority or native Ready.
            if !live.is_empty() {
                status.phase = Phase::Active;
            } else if status.phase == Phase::Active {
                status.phase = Phase::HostOwned;
            }
        }
        if owned
            .next_heartbeat
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            host.heartbeat()?;
            owned.next_heartbeat = Some(Instant::now() + Duration::from_secs(15));
            return Ok(());
        }
        if owned.host_owned
            && let Some(review) = owned.pending.front()
        {
            if review.coordinator.stopping() {
                let review = owned
                    .pending
                    .pop_front()
                    .ok_or("native pending review missing")?;
                self.controls
                    .lock()
                    .map_err(|_| "native controls poisoned")?
                    .remove(&review.binding.peer_device);
                return Ok(());
            }
            if !review.check(service).await? {
                return Ok(());
            }
            let next = owned
                .sequence
                .checked_add(1)
                .ok_or("native peer sequence exhausted")?;
            let peer = peer_config(config, &review.binding, next)?;
            let key = host.add_peer(peer, review.binding.underlays.clone())?;
            owned.sequence = next;
            let review = owned
                .pending
                .pop_front()
                .ok_or("native pending review missing")?;
            owned.members.insert(
                review.binding.peer_device,
                Member {
                    review,
                    key,
                    stop_sent: false,
                    deadline: Instant::now() + SETUP,
                },
            );
            return Ok(());
        }
        // Alternate DNS and packet opportunities; local queries cannot monopolize the sender.
        owned.name_turn = !owned.name_turn;
        if owned.name_turn
            && let Some((id, target)) = owned.name_queries.pop_front()
        {
            let alias = match &target {
                NameTarget::Alias(label) => Some(label.as_str()),
                _ => None,
            };
            let resolved = match &target {
                NameTarget::Device(device) => Ok(Some(*device)),
                NameTarget::Alias(label) => owned
                    .members
                    .first_key_value()
                    .ok_or(NameAnswer::Unavailable)
                    .and_then(|(_, member)| {
                        super::platform_packets::alias_device(
                            service,
                            &member.review.binding,
                            label,
                        )
                    }),
            };
            let (device, answer) = match resolved {
                Err(answer) => (None, answer),
                Ok(None) => (None, NameAnswer::NotFound),
                Ok(Some(device)) => {
                    let selected = if device == config.local_device {
                        live.first().copied()
                    } else {
                        live.contains(&device).then_some(device)
                    };
                    let answer = if let Some(selected) = selected {
                        let member = owned
                            .members
                            .get(&selected)
                            .ok_or("DNS member disappeared")?;
                        let answer = current_name_answer(
                            service,
                            &member.review.coordinator,
                            &member.review.binding,
                            device,
                        )
                        .await;
                        if let Some(label) = alias {
                            // No awaited work after this mutable-name check. Do not
                            // redirect an in-flight name to a newly matching device.
                            if member.review.coordinator.stopping() {
                                NameAnswer::Unavailable
                            } else {
                                super::platform_packets::checked_alias_answer(
                                    service,
                                    &member.review.binding,
                                    label,
                                    Some(device),
                                    answer,
                                )
                            }
                        } else {
                            answer
                        }
                    } else if owned.members.contains_key(&device) || device == config.local_device {
                        NameAnswer::Unavailable
                    } else {
                        NameAnswer::NotFound
                    };
                    (Some(device), answer)
                }
            };
            if alias.is_some() {
                let selected = matches!(answer, NameAnswer::Address(_))
                    .then_some(device)
                    .flatten();
                host.answer_alias(id, selected, answer)?;
            } else {
                host.answer_name(id, answer)?;
            }
            return Ok(());
        }
        if !host.has_packet_capacity() {
            return Ok(());
        }
        // Aggregate bounded writes are shared fairly, not one helper/queue per peer.
        if let Some(previous) = owned.next_device {
            let start = live
                .iter()
                .position(|device| *device > previous)
                .unwrap_or(0);
            live.rotate_left(start);
        }
        for device in live {
            let member = owned
                .members
                .get(&device)
                .ok_or("native member disappeared")?;
            if let Some(packet) = member.review.coordinator.native_receive(service).await? {
                host.queue_packet(member.key, packet.bytes().to_vec(), packet)?;
                owned.next_device = Some(device);
                return Ok(());
            }
        }
        Ok(())
    }
}
impl Owned {
    fn members_addresses(&self) -> Vec<Ipv4Addr> {
        self.members
            .values()
            .map(|member| addresses(&member.review.binding).1)
            .collect()
    }
}
fn addresses(binding: &owner::NativeBinding) -> (Ipv4Addr, Ipv4Addr) {
    if binding.local_device == binding.agreement.initiator {
        (
            binding.agreement.initiator_address,
            binding.agreement.responder_address,
        )
    } else {
        (
            binding.agreement.responder_address,
            binding.agreement.initiator_address,
        )
    }
}
fn host_config(binding: &owner::NativeBinding) -> Result<HostConfig> {
    let provider: [u8; 16] = hex::decode(&binding.provider_instance)
        .map_err(|_| "invalid Provider instance")?
        .try_into()
        .map_err(|_| "invalid Provider instance length")?;
    Ok(HostConfig {
        version: 1,
        lease: rand::random(),
        account: binding.account,
        local_device: binding.local_device,
        provider_instance: provider,
        local: addresses(binding).0,
        mtu: binding.agreement.mtu,
    })
}
fn peer_config(
    host: &HostConfig,
    binding: &owner::NativeBinding,
    sequence: u64,
) -> Result<PeerConfig> {
    let expected = host_config(binding)?;
    if expected.account != host.account
        || expected.local_device != host.local_device
        || expected.provider_instance != host.provider_instance
        || expected.local != host.local
        || expected.mtu != host.mtu
    {
        return Err("native peer needs the same retained host identity/address/MTU".into());
    }
    let digest = Sha256::digest(serde_json::to_vec(&binding.agreement).map_err(|e| e.to_string())?);
    Ok(PeerConfig {
        version: 1,
        host_lease: host.lease,
        grant_sequence: sequence,
        lease: rand::random(),
        account: host.account,
        local_device: host.local_device,
        peer_device: binding.peer_device,
        provider_instance: host.provider_instance,
        session: binding.session.clone(),
        generation: binding.generation,
        policy_revision: binding.policy_revision,
        agreement_digest: digest.into(),
        local: host.local,
        peer: addresses(binding).1,
        mtu: binding.agreement.mtu,
    })
}
fn same_peer(current: &owner::NativeBinding, saved: &owner::NativeBinding) -> bool {
    current.account == saved.account
        && current.local_device == saved.local_device
        && current.peer_device == saved.peer_device
        && current.provider_instance == saved.provider_instance
        && current.session == saved.session
        && current.generation == saved.generation
        && current.policy_revision == saved.policy_revision
        && current.agreement == saved.agreement
}
fn underlays_safe(host: &HostConfig, peers: &[Ipv4Addr], underlays: &[std::net::IpAddr]) -> bool {
    !underlays.is_empty()
        && underlays.len() <= 128
        && underlays.iter().all(|address| match address {
            std::net::IpAddr::V4(address) => *address != host.local && !peers.contains(address),
            std::net::IpAddr::V6(_) => true,
        })
}

#[cfg(test)]
#[path = "native_host_tests.rs"]
pub(super) mod tests;

/// Query-time authority observation, independent of DNS transport and native installation.
/// The helper separately checks its installed spec and delivery admission fence.
pub(super) async fn current_name_answer(
    service: &CenteralService,
    actor: &coordinator::Coordinator,
    saved: &owner::NativeBinding,
    device: [u8; 32],
) -> NameAnswer {
    if actor.stopping() {
        return NameAnswer::Unavailable;
    }
    match actor.native_binding(service).await {
        Ok(Some(current)) if same_peer(&current, saved) => {
            if device == current.local_device {
                NameAnswer::Address(addresses(&current).0)
            } else if device == current.peer_device {
                NameAnswer::Address(addresses(&current).1)
            } else {
                NameAnswer::NotFound
            }
        }
        _ => NameAnswer::Unavailable,
    }
}
