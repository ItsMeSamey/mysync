//! Device-bound VPN controls. Opening this actor never hosts or installs a route.
use super::Context;
pub use centeral_sdk::vpn::DnsServiceCapability;
pub use centeral_sdk::vpn::ExitDestinationPolicy as Access;
use centeral_sdk::vpn::{ClientDnsPolicy, HostAvailability, HostAvailabilityObservation};
use centeral_sdk::{
    Client,
    protocol::{ConnectionMetricRecord, ConnectionStatus, DeviceRecord},
};
use centeral_vpn::{
    client as vpn,
    helper_host::{
        Approval, HelperHostController, HostConfiguration, HostControls, HostRecoveryDebt,
        HostRecoveryInspection, HostRecoveryOutcome, HostRecoveryOwner, HostState,
        OriginalProviderClosure,
    },
    journal::OwnedAdmissionJournal,
};
#[path = "network_vpn_client.rs"]
mod client_flow;
#[cfg(test)]
#[path = "network_vpn_host_recovery_tests.rs"]
mod host_recovery_tests;
#[cfg(test)]
pub(crate) use host_recovery_tests::signal_fixture as host_recovery_signal_fixture;
#[cfg(test)]
#[path = "network_vpn_core_tests.rs"]
mod tests;
use std::{
    collections::BTreeSet,
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

#[cfg(not(feature = "qa-app-id"))]
const APP_ID: &str = "com.smallthingz.centeral.network";
#[cfg(feature = "qa-app-id")]
const APP_ID: &str = "com.smallthingz.centeral.network.qa";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitIdentity {
    pub name: String,
    pub account_id: String,
    pub device_id: String,
}
const DISCOVERY_WAVE: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryTarget {
    pub exit: ExitIdentity,
    generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailabilityWave {
    pub id: u64,
    pub start: usize,
    pub total: usize,
    rows: Vec<(
        DiscoveryTarget,
        Option<(HostAvailability, std::time::Instant)>,
    )>,
}

impl AvailabilityWave {
    pub fn checked(&self) -> usize {
        self.rows.len()
    }

    pub fn next(&self) -> usize {
        let end = self.start + self.checked();
        if self.checked() > 0 && end < self.total {
            end
        } else {
            0
        }
    }

    pub(super) fn known(
        &self,
        exit: &ExitIdentity,
        now: std::time::Instant,
    ) -> Option<HostAvailability> {
        self.rows
            .iter()
            .find(|(target, _)| &target.exit == exit)
            .and_then(|(_, report)| *report)
            .filter(|(_, expiry)| *expiry > now)
            .map(|(availability, _)| availability)
    }

    pub fn first_accepting(&self, now: std::time::Instant) -> Option<&ExitIdentity> {
        self.rows
            .iter()
            .map(|(target, _)| &target.exit)
            .find(|exit| self.known(exit, now) == Some(HostAvailability::Accepting))
    }
}

fn own_discovery_targets(
    exits: &[ExitIdentity],
    metrics: &[ConnectionMetricRecord],
    devices: &[DeviceRecord],
    account: &str,
    local: &str,
) -> Vec<DiscoveryTarget> {
    let mut current = devices.iter().filter(|row| row.current && !row.revoked);
    if !current.next().is_some_and(|row| row.id == local) || current.next().is_some() {
        return Vec::new();
    }
    exits
        .iter()
        .filter_map(|exit| {
            if exit.account_id != account || exit.device_id == local {
                return None;
            }
            let mut linked = devices.iter().filter(|row| row.id == exit.device_id);
            if !linked
                .next()
                .is_some_and(|row| !row.current && !row.revoked)
                || linked.next().is_some()
            {
                return None;
            }
            let mut routes = metrics
                .iter()
                .filter(|row| row.account_public_key == account && row.device_id == exit.device_id);
            let generation = routes.next()?.generation;
            (generation != 0 && routes.next().is_none()).then(|| DiscoveryTarget {
                exit: exit.clone(),
                generation,
            })
        })
        .collect()
}

async fn discover_wave<F, Fut>(
    wave: &mut AvailabilityWave,
    targets: &[DiscoveryTarget],
    cancel: &AtomicBool,
    mut read: F,
) where
    F: FnMut(DiscoveryTarget) -> Fut,
    Fut: std::future::Future<Output = Option<HostAvailabilityObservation>>,
{
    let stop_scheduling = tokio::time::Instant::now() + Duration::from_millis(1_500);
    let mut read_started = Vec::with_capacity(DISCOVERY_WAVE);
    let current =
        || !cancel.load(Ordering::SeqCst) && tokio::time::Instant::now() < stop_scheduling;
    let fresh = |target: &DiscoveryTarget,
                 start: std::time::Instant,
                 report: Option<HostAvailabilityObservation>| {
        let report = report?;
        (report.generation == target.generation
            && (1..=2_000).contains(&report.valid_for_millis)
            && report.availability != HostAvailability::Unknown)
            .then(|| {
                (
                    report.availability,
                    start + Duration::from_millis(report.valid_for_millis),
                )
            })
            .filter(|(_, until)| *until > std::time::Instant::now())
    };
    for target in targets.iter().skip(wave.start).take(DISCOVERY_WAVE) {
        if !current() {
            return;
        }
        let start = std::time::Instant::now();
        let report = read(target.clone()).await;
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        wave.rows
            .push((target.clone(), fresh(target, start, report)));
        read_started.push(start);
    }
    if !current() || !wave.rows.iter().any(|(_, report)| report.is_none()) {
        return;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for ((target, value), first_read) in wave.rows.iter_mut().zip(read_started) {
        if !current() {
            return;
        }
        if value.is_some() || first_read.elapsed() >= Duration::from_secs(1) {
            continue;
        }
        let start = std::time::Instant::now();
        let report = read(target.clone()).await;
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        *value = fresh(target, start, report);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRequest {
    pub session_id: String,
    pub account_id: String,
    pub device_id: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostDnsReview {
    pub capability: DnsServiceCapability,
    pub provider_instance_id: String,
    pub provider_generation: u64,
    pub policy_revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostGrant {
    pub request: HostRequest,
    pub access: Access,
    pub expires_at_unix_seconds: u64,
    pub dns_service: Option<DnsServiceCapability>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ClientPhase {
    #[default]
    Idle,
    Connecting,
    WaitingForApproval,
    Configuring,
    Connected,
    Stopping,
    Suspended,
    CleanupPending,
    Failed,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HostPhase {
    #[default]
    Disabled,
    Listening,
    Preparing,
    Active,
    CleanupPending,
    Blocked,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub loading: bool,
    pub local_device: Option<String>,
    /// Authenticated connected devices, not an assertion that a host is listening.
    pub exits: Vec<ExitIdentity>,
    pub discovery_targets: Vec<DiscoveryTarget>,
    pub discovery_result: Option<AvailabilityWave>,
    pub host_availability: Option<(
        ExitIdentity,
        HostAvailabilityObservation,
        std::time::Instant,
    )>,
    pub selected_exit: Option<ExitIdentity>,
    pub client: ClientPhase,
    pub host: HostPhase,
    /// Address families configured for the currently retained host actor.
    pub host_enable_ipv6: Option<bool>,
    pub host_stops_completed: u64,
    pub requests: Vec<HostRequest>,
    pub setup_issues: Vec<String>,
    pub setup_unverified: Vec<String>,
    pub can_connect: bool,
    pub can_host: bool,
    pub error: Option<String>,
    pub cleanup_pending: bool,
    pub cleanup_retryable: bool,
    pub host_recovery_running: bool,
    pub active_access: Option<Access>,
    pub active_require_ipv6: Option<bool>,
    pub active_expires_at: Option<u64>,
    pub host_grant: Option<HostGrant>,
    pub host_dns: Option<HostDnsReview>,
}
impl Snapshot {
    pub fn availability(&self, exit: &ExitIdentity, now: std::time::Instant) -> HostAvailability {
        self.host_availability
            .as_ref()
            .filter(|(observed, _, until)| {
                observed.account_id == exit.account_id
                    && observed.device_id == exit.device_id
                    && *until > now
                    && until.saturating_duration_since(now) <= Duration::from_secs(2)
            })
            .map_or(HostAvailability::Unknown, |(_, report, _)| {
                report.availability
            })
    }

    pub fn system_dns_review(
        &self,
        exit: &ExitIdentity,
        now: std::time::Instant,
    ) -> Option<vpn::SystemDnsReview> {
        let (observed, report, _) = self.host_availability.as_ref()?;
        if self.availability(exit, now) != HostAvailability::Accepting {
            return None;
        }
        vpn::SystemDnsReview::observed(
            self.local_device.as_deref()?,
            &observed.account_id,
            &observed.device_id,
            report,
        )
    }
}
#[derive(Clone, Debug)]
pub enum Command {
    Refresh,
    ObserveExit(ExitIdentity),
    DiscoverOwnAvailability {
        id: u64,
        start: usize,
        cancel: Arc<AtomicBool>,
    },
    StartHosting {
        enable_ipv6: bool,
    },
    StopHosting,
    Connect {
        exit: ExitIdentity,
        require_ipv6: bool,
        system_dns: Option<vpn::SystemDnsReview>,
        access: Access,
        expires_at_unix_seconds: u64,
    },
    Disconnect,
    Approve {
        request: HostRequest,
        access: Access,
        expires_at_unix_seconds: u64,
        dns_review: Option<HostDnsReview>,
        enable_ipv6: bool,
    },
    Reject(HostRequest),
    RetryCleanup,
}
struct Request {
    command: Command,
    reply: oneshot::Sender<Result<(), String>>,
}
#[derive(Default)]
struct Controls {
    client: Option<client_flow::Controls>,
    host: Option<HostControls>,
}
impl Controls {
    fn stop(&self) {
        if let Some(client) = &self.client {
            client.request_stop();
        }
        if let Some(host) = &self.host {
            host.request_shutdown();
        }
    }
    fn retry_host(&self) {
        if let Some(host) = &self.host {
            let _ = host.retry_cleanup();
        }
    }
}
struct Owner {
    _profile_lock: Arc<File>,
    commands: mpsc::Sender<Request>,
    closing: Arc<AtomicBool>,
    disconnect: Arc<AtomicBool>,
    host_stop: Arc<AtomicBool>,
    retry: Arc<AtomicBool>,
    stop: watch::Sender<bool>,
    controls: Arc<StdMutex<Controls>>,
    snapshot: watch::Receiver<Snapshot>,
    join: Mutex<Option<JoinHandle<Result<(), String>>>>,
    joined: Mutex<Option<Result<(), String>>>,
}
#[derive(Clone)]
pub struct Engine(Arc<Owner>);
impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NetworkEngine { provider: <pinned> }")
    }
}
impl Engine {
    pub async fn open(context: Context) -> Result<Self, String> {
        let config = context.config_dir.clone();
        let account = context.account_id.clone();
        let (root, lock) = tokio::task::spawn_blocking(move || prepare_profile(&config, &account))
            .await
            .map_err(display)??;
        let lock = Arc::new(lock);
        let journal_path = root.join("client");
        let journal =
            match tokio::task::spawn_blocking(move || OwnedAdmissionJournal::open(&journal_path))
                .await
            {
                Ok(result) => result.map(Arc::new).map_err(display),
                Err(error) => Err(display(error)),
            };
        let host_audit = root.join("host");
        let host_account = context.account_id.clone();
        let inspection = tokio::task::spawn_blocking(move || {
            centeral_vpn::helper_host::inspect_host_recovery(&host_audit, Some(&host_account))
        })
        .await
        .map_err(display)
        .and_then(|result| result);
        let (host_recovery, host_recovery_debts) = match inspection {
            Ok(inspection) => (inspection.blocker_message(), inspection.debts),
            Err(error) => (Some(error), Vec::new()),
        };
        let controls = Arc::new(StdMutex::new(Controls::default()));
        let closing = Arc::new(AtomicBool::new(false));
        let disconnect = Arc::new(AtomicBool::new(false));
        let host_stop = Arc::new(AtomicBool::new(false));
        let retry = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = watch::channel(false);
        let (commands, requests) = mpsc::channel(8);
        let (published, snapshot) = watch::channel(Snapshot {
            loading: true,
            ..Snapshot::default()
        });
        let mut actor = Actor {
            _profile_lock: lock.clone(),
            context,
            root,
            client: None,
            device: None,
            journal: journal.as_ref().ok().cloned(),
            journal_error: journal.err(),
            client_flow: None,
            host: None,
            host_state: None,
            host_join: None,
            host_join_error: None,
            host_recovery,
            host_recovery_debts,
            host_recovery_owner: None,
            host_recovery_selected: None,
            host_recovery_wait_failed: false,
            host_recovery_evidence: None,
            #[cfg(test)]
            host_recovery_test_inspection: None,
            host_dns_binding: None,
            next_dns_check: tokio::time::Instant::now(),
            observed_exit: None,
            next_availability_check: tokio::time::Instant::now(),
            disable_client: false,
            recovery_operation: None,
            recovery_retry_due: false,
            recovery_evidence: None,
            state: Snapshot {
                loading: true,
                ..Snapshot::default()
            },
            controls: controls.clone(),
            closing: closing.clone(),
            disconnect: disconnect.clone(),
            host_stop: host_stop.clone(),
            retry: retry.clone(),
        };
        let join = tokio::spawn(async move { actor.run(requests, stopped, published).await });
        Ok(Self(Arc::new(Owner {
            _profile_lock: lock,
            commands,
            closing,
            disconnect,
            host_stop,
            retry,
            stop,
            controls,
            snapshot,
            join: Mutex::new(Some(join)),
            joined: Mutex::new(None),
        })))
    }
    pub fn snapshot(&self) -> Snapshot {
        self.0.snapshot.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.0.snapshot.clone()
    }
    pub fn request_stop(&self) {
        self.0.closing.store(true, Ordering::SeqCst);
        self.0.stop.send_replace(true);
        if let Ok(controls) = self.0.controls.lock() {
            controls.stop();
        }
    }
    pub fn request_disconnect(&self) {
        self.0.disconnect.store(true, Ordering::SeqCst);
        if let Ok(controls) = self.0.controls.lock()
            && let Some(client) = &controls.client
        {
            client.request_stop();
        }
    }
    pub fn request_stop_host(&self) {
        self.0.host_stop.store(true, Ordering::SeqCst);
        if let Ok(controls) = self.0.controls.lock()
            && let Some(host) = &controls.host
        {
            host.request_shutdown();
        }
    }
    pub fn request_cleanup_retry(&self) {
        self.0.retry.store(true, Ordering::SeqCst);
        if let Ok(controls) = self.0.controls.lock() {
            controls.retry_host();
        }
    }
    /// Construct this owned future synchronously when accepting the UI action,
    /// so a later Stop cannot be erased when its asynchronous work first polls.
    pub fn command(
        &self,
        command: Command,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
        let immediate = match &command {
            Command::Disconnect => {
                self.request_disconnect();
                Some(Ok(()))
            }
            Command::StopHosting => {
                self.request_stop_host();
                Some(Ok(()))
            }
            Command::RetryCleanup => {
                self.request_cleanup_retry();
                Some(Ok(()))
            }
            _ if self.0.closing.load(Ordering::SeqCst) => Some(Err(
                "Network controls are closing; retry the original cleanup".into(),
            )),
            _ => None,
        };
        // Reset only at the explicit new action's admission, before it queues.
        // A later Stop remains set while that action awaits its backend.
        if immediate.is_none() && matches!(command, Command::Connect { .. }) {
            self.0.disconnect.store(false, Ordering::SeqCst);
        }
        if immediate.is_none() && matches!(command, Command::StartHosting { .. }) {
            self.0.host_stop.store(false, Ordering::SeqCst);
        }
        let engine = self.clone();
        async move {
            if let Some(result) = immediate {
                return result;
            }
            if engine.0.closing.load(Ordering::SeqCst) {
                return Err("Network controls closed before this action started".into());
            }
            if (matches!(command, Command::Connect { .. })
                && engine.0.disconnect.load(Ordering::SeqCst))
                || (matches!(command, Command::StartHosting { .. })
                    && engine.0.host_stop.load(Ordering::SeqCst))
            {
                return Err("The VPN request was cancelled before it started".into());
            }
            let (reply, response) = oneshot::channel();
            engine
                .0
                .commands
                .send(Request { command, reply })
                .await
                .map_err(|_| "Network owner stopped")?;
            response
                .await
                .map_err(|_| "Network action outcome is unavailable")?
        }
    }
    pub async fn shutdown(&self) -> Result<(), String> {
        self.request_stop();
        if let Ok(controls) = self.0.controls.lock() {
            controls.retry_host();
        }
        let mut state = self.subscribe();
        loop {
            let finished = self
                .0
                .join
                .lock()
                .await
                .as_ref()
                .is_none_or(JoinHandle::is_finished);
            if finished {
                break;
            }
            let snapshot = state.borrow().clone();
            if snapshot.cleanup_pending
                && let Some(error) = snapshot.error
            {
                return Err(error);
            }
            if state.changed().await.is_err() {
                break;
            }
        }
        let mut join = self.0.join.lock().await;
        if let Some(handle) = join.as_mut() {
            let result = handle
                .await
                .map_err(|error| format!("Network actor join failed: {error}"))
                .and_then(|result| result);
            *self.0.joined.lock().await = Some(result);
            join.take();
        }
        self.0
            .joined
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| Err("Network owner closure is unconfirmed".into()))
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::SeqCst);
        self.stop.send_replace(true);
        if let Ok(controls) = self.controls.lock() {
            controls.stop();
        }
    }
}
enum OwnedHostRecovery {
    Native(HostRecoveryOwner),
    #[cfg(test)]
    Fixture(host_recovery_tests::HostRecoveryFixture),
}
impl OwnedHostRecovery {
    async fn wait(&mut self) -> Result<HostRecoveryOutcome, String> {
        match self {
            Self::Native(owner) => owner.wait().await,
            #[cfg(test)]
            Self::Fixture(owner) => owner.wait().await,
        }
    }
    async fn join_after_worker_failure(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<bool, String> {
        match self {
            Self::Native(owner) => owner.join_after_worker_failure(deadline).await,
            #[cfg(test)]
            Self::Fixture(owner) => owner.join_after_worker_failure(deadline).await,
        }
    }
}
struct Actor {
    // The actor retains exclusivity after the last UI handle requests stop.
    _profile_lock: Arc<File>,
    context: Context,
    root: PathBuf,
    client: Option<Arc<Client>>,
    device: Option<String>,
    journal: Option<Arc<OwnedAdmissionJournal>>,
    journal_error: Option<String>,
    client_flow: Option<client_flow::Flow>,
    host: Option<HelperHostController>,
    host_state: Option<watch::Receiver<HostState>>,
    host_join: Option<JoinHandle<(HelperHostController, Result<(), String>)>>,
    host_join_error: Option<String>,
    host_recovery: Option<String>,
    host_recovery_debts: Vec<HostRecoveryDebt>,
    host_recovery_owner: Option<OwnedHostRecovery>,
    host_recovery_selected: Option<HostRecoveryDebt>,
    host_recovery_wait_failed: bool,
    host_recovery_evidence: Option<HostRecoveryOutcome>,
    #[cfg(test)]
    host_recovery_test_inspection: Option<Result<HostRecoveryInspection, String>>,
    host_dns_binding: Option<HostDnsReview>,
    next_dns_check: tokio::time::Instant,
    observed_exit: Option<ExitIdentity>,
    next_availability_check: tokio::time::Instant,
    disable_client: bool,
    recovery_operation: Option<centeral_sdk::protocol::SessionOperationId>,
    recovery_retry_due: bool,
    recovery_evidence: Option<centeral_vpn::recovery::RecoveryOutcome>,
    state: Snapshot,
    controls: Arc<StdMutex<Controls>>,
    closing: Arc<AtomicBool>,
    disconnect: Arc<AtomicBool>,
    host_stop: Arc<AtomicBool>,
    retry: Arc<AtomicBool>,
}
impl Actor {
    async fn run(
        &mut self,
        mut requests: mpsc::Receiver<Request>,
        mut stopped: watch::Receiver<bool>,
        published: watch::Sender<Snapshot>,
    ) -> Result<(), String> {
        if let Err(error) = self.refresh().await {
            self.state.error = Some(error);
        }
        self.state.loading = false;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut receiver_open = true;
        loop {
            self.observe().await;
            if self.closing.load(Ordering::SeqCst) {
                if !self.disable_client {
                    self.disable_client = true;
                    self.recovery_retry_due = true;
                }
                self.begin_host_shutdown();
                if let Some(flow) = &self.client_flow {
                    flow.controls().request_stop();
                }
                if self.locally_closed().await? {
                    self.state.cleanup_pending = false;
                    self.state.client = ClientPhase::Idle;
                    self.state.host = HostPhase::Disabled;
                    published.send_replace(self.state.clone());
                    requests.close();
                    while let Ok(request) = requests.try_recv() {
                        let _ = request.reply.send(Err(
                            "Network controls closed before this action started".into(),
                        ));
                    }
                    return Ok(());
                }
                self.state.cleanup_pending = true;
            }
            published.send_replace(self.state.clone());
            tokio::select! {
                request = requests.recv(), if receiver_open => {
                    let Some(request) = request else { receiver_open = false; self.closing.store(true, Ordering::SeqCst); continue; };
                    let result = if self.closing.load(Ordering::SeqCst) && !matches!(request.command, Command::RetryCleanup) {
                        Err("Network controls are closing".into())
                    } else { self.command(request.command).await };
                    if let Err(error) = &result { self.state.error = Some(error.clone()); }
                    let _ = request.reply.send(result);
                }
                _ = stopped.changed(), if !self.closing.load(Ordering::SeqCst) => {
                    self.closing.store(true, Ordering::SeqCst);
                }
                _ = tick.tick() => {}
            }
        }
    }
    async fn refresh(&mut self) -> Result<(), String> {
        self.state.loading = true;
        let result = self.refresh_inner().await;
        self.state.loading = false;
        result
    }
    async fn refresh_inner(&mut self) -> Result<(), String> {
        if self.client.is_none() {
            let client = Client::connect_to_endpoint(APP_ID, self.context.endpoint.clone())
                .await
                .map_err(display)?;
            self.client = Some(Arc::new(
                client.pin_provider_generation().await.map_err(display)?,
            ));
        }
        let client = self.client.as_ref().ok_or("Pinned Provider unavailable")?;
        let device =
            match verify_identity(client, &self.context.account_id, self.device.as_deref()).await {
                Ok(device) => device,
                Err(error) => {
                    if let Some(flow) = &self.client_flow {
                        flow.controls().transport_lost();
                    }
                    return Err(error);
                }
            };
        self.device = Some(device.clone());
        let devices = client.devices().await.map_err(display)?;
        let people = client.people().await.map_err(display)?;
        let metrics = client.connection_metrics().await.map_err(display)?;
        let mut exits = Vec::new();
        let mut seen = BTreeSet::new();
        for route in &metrics {
            if route.account_public_key == self.context.account_id && route.device_id == device {
                continue;
            }
            let name = if route.account_public_key == self.context.account_id {
                let Some(record) = devices
                    .iter()
                    .find(|entry| entry.id == route.device_id && !entry.revoked && !entry.current)
                else {
                    continue;
                };
                if record.name.trim().is_empty() {
                    "Unnamed device".to_owned()
                } else {
                    record.name.clone()
                }
            } else {
                let Some(person) = people.iter().find(|person| {
                    person.public_key == route.account_public_key
                        && person.status == ConnectionStatus::Connected
                }) else {
                    continue;
                };
                person
                    .display_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| "Unnamed person".into())
            };
            if seen.insert((route.account_public_key.clone(), route.device_id.clone())) {
                exits.push(ExitIdentity {
                    name,
                    account_id: route.account_public_key.clone(),
                    device_id: route.device_id.clone(),
                });
            }
        }
        exits.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then(a.account_id.cmp(&b.account_id))
                .then(a.device_id.cmp(&b.device_id))
        });
        let targets = own_discovery_targets(
            &exits,
            &metrics,
            &devices,
            &self.context.account_id,
            &device,
        );
        if targets != self.state.discovery_targets {
            self.state.discovery_result = None;
        }
        self.state.discovery_targets = targets;
        self.state.exits = exits;
        let setup =
            tokio::task::spawn_blocking(centeral_vpn::helper_setup::inspect_installed_setup)
                .await
                .map_err(display)?;
        self.state.setup_issues = setup
            .issues
            .iter()
            .map(|issue| format!("Hosting — {}: {}", issue.component, issue.detail))
            .collect();
        self.state.setup_unverified = setup
            .unverified
            .iter()
            .map(|issue| format!("Hosting — {}: {}", issue.component, issue.detail))
            .collect();
        self.state.can_host = setup.can_request_authorization();
        match discover_host_dns(client).await {
            Ok(dns) => self.state.host_dns = Some(dns),
            Err(error) => {
                self.state.host_dns = None;
                self.state.can_host = false;
                self.state
                    .setup_issues
                    .push(format!("Hosting DNS — {error}"));
            }
        }
        // Presence is advisory; the ordinary launcher performs its own trust and consent checks.
        let client_setup = tokio::task::spawn_blocking(inspect_client_setup)
            .await
            .map_err(display)?;
        self.state.can_connect = client_setup.is_empty();
        self.state.setup_issues.extend(client_setup);
        if let Some(error) = &self.host_recovery {
            self.state.can_connect = false;
            self.state.can_host = false;
            self.state.host = HostPhase::Blocked;
            self.state.cleanup_pending = true;
            return Err(format!("A previous VPN host needs recovery: {error}"));
        }
        if let Some(error) = &self.journal_error {
            self.state.can_connect = false;
            self.state.cleanup_pending = true;
            return Err(format!("Retained VPN journal needs recovery: {error}"));
        }
        let journal = self.journal.as_ref().ok_or("VPN journal is unavailable")?;
        if let Some(pending) = journal.pending().await.map_err(display)?
            && self.client_flow.is_none()
        {
            self.recovery_operation = Some(pending.operation);
            if pending.recovery.disable_requested {
                self.disable_client = true;
                self.recovery_retry_due = true;
            }
            self.state.can_connect = false;
            self.state.client = ClientPhase::CleanupPending;
            self.state.cleanup_pending = true;
            return Err("An earlier VPN admission remains recorded. Its original session and route ownership must be reconciled before another connection.".into());
        }
        if self.recovery_operation.is_some() {
            self.state.can_connect = false;
            self.state.cleanup_pending = true;
            return Err("The previous VPN shutdown still needs confirmation".into());
        }
        Ok(())
    }
    async fn command(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Refresh => self.refresh().await,
            Command::DiscoverOwnAvailability { id, start, cancel } => {
                self.discover_own_availability(id, start, &cancel).await;
                Ok(())
            }
            Command::ObserveExit(exit) => {
                if !self
                    .state
                    .exits
                    .iter()
                    .any(|row| row.account_id == exit.account_id && row.device_id == exit.device_id)
                {
                    return Err("The selected device is no longer connected".into());
                }
                self.observed_exit = Some(exit);
                self.state.host_availability = None;
                self.next_availability_check = tokio::time::Instant::now();
                self.observe_availability().await;
                Ok(())
            }
            Command::Connect {
                exit,
                require_ipv6,
                system_dns,
                access,
                expires_at_unix_seconds,
            } => {
                if self.client_flow.is_some() {
                    return Err(
                        "Stop the existing VPN and finish cleanup before connecting again".into(),
                    );
                }
                self.refresh().await?;
                if !self.state.can_connect {
                    return Err("VPN client setup needs attention".into());
                }
                if !self.state.exits.contains(&exit) {
                    return Err(
                        "The selected device is no longer an authenticated connected peer".into(),
                    );
                }
                valid_expiry(expires_at_unix_seconds)?;
                if system_dns.is_some() && (require_ipv6 || access != Access::InternetOnly) {
                    return Err("Android system DNS requires IPv4 internet-only routing".into());
                }
                if self.closing.load(Ordering::SeqCst) || self.disconnect.load(Ordering::SeqCst) {
                    return Err("VPN connection was cancelled before admission".into());
                }
                let client = self
                    .client
                    .as_ref()
                    .ok_or("Pinned Provider unavailable")?
                    .clone();
                verify_identity(&client, &self.context.account_id, self.device.as_deref()).await?;
                if self.closing.load(Ordering::SeqCst) || self.disconnect.load(Ordering::SeqCst) {
                    return Err("VPN connection was cancelled before admission".into());
                }
                let flow = client_flow::Flow::start(
                    client,
                    vpn::Request {
                        own_account: self.context.account_id.clone(),
                        owner_epoch: self.context.generation,
                        exit_account: exit.account_id.clone(),
                        exit_device: exit.device_id.clone(),
                        access,
                        system_dns,
                    },
                    self.journal
                        .as_ref()
                        .ok_or("VPN journal unavailable")?
                        .clone(),
                    expires_at_unix_seconds,
                    ClientDnsPolicy::ExitOnly,
                    require_ipv6,
                )?;
                let controls = flow.controls();
                self.client_flow = Some(flow);
                match self.controls.lock() {
                    Ok(mut shared) => shared.client = Some(controls.clone()),
                    Err(_) => {
                        controls.request_stop();
                        self.disable_client = true;
                        return Err("VPN controls ownership failed; original client remains retained for cleanup".into());
                    }
                }
                self.disable_client = false;
                if self.closing.load(Ordering::SeqCst) || self.disconnect.load(Ordering::SeqCst) {
                    controls.request_stop();
                    self.disable_client = true;
                }
                self.state.selected_exit = Some(exit);
                self.state.active_access = Some(access);
                self.state.active_require_ipv6 = Some(require_ipv6);
                self.state.active_expires_at = Some(expires_at_unix_seconds);
                self.state.client = ClientPhase::Connecting;
                self.state.error = None;
                Ok(())
            }
            Command::Disconnect => {
                self.disable_client = true;
                if let Some(flow) = &self.client_flow {
                    flow.controls().request_stop();
                    self.state.client = ClientPhase::Stopping;
                }
                self.retry_client().await
            }
            Command::StartHosting { enable_ipv6 } => self.start_host(enable_ipv6).await,
            Command::StopHosting => {
                self.begin_host_shutdown();
                Ok(())
            }
            Command::Approve {
                request,
                access,
                expires_at_unix_seconds,
                dns_review,
                enable_ipv6,
            } => {
                if self.state.host_enable_ipv6 != Some(enable_ipv6) {
                    return Err("The host routing mode changed. Review the current request before approving.".into());
                }
                valid_expiry(expires_at_unix_seconds)?;
                let exact = self.exact_request(&request)?;
                let client = self.client.as_ref().ok_or("Pinned Provider unavailable")?;
                verify_identity(client, &self.context.account_id, self.device.as_deref()).await?;
                let fresh_dns = discover_host_dns(client).await?;
                if self.host_dns_binding.as_ref() != Some(&fresh_dns)
                    || dns_review.as_ref() != Some(&fresh_dns)
                {
                    if self.host_dns_binding.as_ref() != Some(&fresh_dns) {
                        self.host_stop.store(true, Ordering::SeqCst);
                        if let Some(host) = &self.host {
                            host.controls().request_shutdown();
                        }
                    }
                    return Err("The exact DNS policy needs review and explicit approval before this request can proceed".into());
                }
                if self.closing.load(Ordering::SeqCst) || self.host_stop.load(Ordering::SeqCst) {
                    return Err("VPN hosting was stopped before request approval".into());
                }
                valid_expiry(expires_at_unix_seconds)?;
                let controls = self
                    .host
                    .as_ref()
                    .ok_or("VPN hosting is not enabled")?
                    .controls();
                controls
                    .approve(Approval {
                        request: exact,
                        access,
                        expires_at_unix_seconds,
                        dns_service: Some(fresh_dns.capability.clone()),
                    })
                    .await?;
                self.state.host_grant = Some(HostGrant {
                    request,
                    access,
                    expires_at_unix_seconds,
                    dns_service: Some(fresh_dns.capability),
                });
                Ok(())
            }
            Command::Reject(request) => {
                let exact = self.exact_request(&request)?;
                self.host
                    .as_ref()
                    .ok_or("VPN hosting is not enabled")?
                    .controls()
                    .reject(exact)
                    .await
            }
            Command::RetryCleanup => {
                if let Ok(controls) = self.controls.lock() {
                    controls.retry_host();
                }
                self.retry_persisted_host().await?;
                self.retry_client().await?;
                if let Some(error) = &self.host_join_error {
                    return Err(error.clone());
                }
                self.state.error = None;
                Ok(())
            }
        }
    }
    fn exact_request(
        &self,
        request: &HostRequest,
    ) -> Result<centeral_vpn::helper_host::PendingRequest, String> {
        self.host_state
            .as_ref()
            .ok_or("VPN hosting is not enabled")?
            .borrow()
            .pending
            .iter()
            .find(|pending| {
                pending.session_id == request.session_id
                    && pending.peer.account_public_key == request.account_id
                    && pending.peer.device_id == request.device_id
            })
            .cloned()
            .ok_or_else(|| {
                "This exact VPN request is no longer pending; review the current request".into()
            })
    }
    fn begin_host_shutdown(&mut self) {
        if self.host_join.is_some() || self.host_join_error.is_some() {
            return;
        }
        if let Some(mut host) = self.host.take() {
            host.controls().request_shutdown();
            self.state.host = HostPhase::CleanupPending;
            self.host_join = Some(tokio::spawn(async move {
                let result = host.shutdown().await;
                (host, result)
            }));
        }
    }
    async fn retry_client(&mut self) -> Result<(), String> {
        if self.client_flow.is_none()
            && self.recovery_operation.is_some()
            && self.recovery_retry_due
        {
            self.recovery_retry_due = false;
            return self.recover_startup().await;
        }
        if let Some(flow) = &mut self.client_flow {
            if flow
                .cleanup(self.disable_client || self.closing.load(Ordering::SeqCst))
                .await?
            {
                if let Some(outcome) = flow.recovery_outcome() {
                    self.recovery_evidence = Some(outcome.clone());
                }
                if let Some(reason) = flow
                    .terminal_reason()
                    .filter(|reason| *reason != vpn::Failure::Cancelled)
                {
                    self.state.error = Some(client_failure(reason).into());
                }
                self.client_flow = None;
                self.controls
                    .lock()
                    .map_err(|_| "VPN controls ownership failed")?
                    .client = None;
                self.state.client = ClientPhase::Idle;
                self.state.active_access = None;
                self.state.active_require_ipv6 = None;
                self.state.active_expires_at = None;
                self.state.selected_exit = None;
            } else {
                self.state.cleanup_pending = true;
            }
        }
        Ok(())
    }
    async fn discover_own_availability(&mut self, id: u64, start: usize, cancel: &AtomicBool) {
        self.state.discovery_result = None;
        if cancel.load(Ordering::SeqCst)
            || self.closing.load(Ordering::SeqCst)
            || !matches!(self.state.client, ClientPhase::Idle | ClientPhase::Failed)
            || self.state.cleanup_pending
            || self.state.loading
        {
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let Some(device) = self.device.as_ref() else {
            return;
        };
        let targets = &self.state.discovery_targets;
        let same_targets = async || {
            if cancel.load(Ordering::SeqCst) || self.closing.load(Ordering::SeqCst) {
                return false;
            }
            let Ok((account, _)) = client.identity().await else {
                return false;
            };
            if account != self.context.account_id || cancel.load(Ordering::SeqCst) {
                return false;
            }
            let Ok(devices) = client.devices().await else {
                return false;
            };
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            let Ok(metrics) = client.connection_metrics().await else {
                return false;
            };
            !cancel.load(Ordering::SeqCst)
                && own_discovery_targets(
                    &self.state.exits,
                    &metrics,
                    &devices,
                    &self.context.account_id,
                    device,
                ) == *targets
        };
        let mut wave = AvailabilityWave {
            id,
            start,
            total: targets.len(),
            rows: Vec::new(),
        };
        if start < targets.len() && same_targets().await {
            let account = &self.context.account_id;
            discover_wave(&mut wave, targets, cancel, |target| async move {
                client
                    .observe_vpn_host_availability(
                        account,
                        device,
                        target.exit.account_id,
                        target.exit.device_id,
                    )
                    .await
                    .ok()
                    .flatten()
            })
            .await;
            if !same_targets().await {
                wave.rows.clear();
            }
        }
        if !cancel.load(Ordering::SeqCst) && !self.closing.load(Ordering::SeqCst) {
            self.state.discovery_result = Some(wave);
        }
    }
    async fn observe_availability(&mut self) {
        if self.closing.load(Ordering::SeqCst) {
            self.observed_exit = None;
            self.state.host_availability = None;
            return;
        }
        if tokio::time::Instant::now() < self.next_availability_check {
            return;
        }
        self.next_availability_check = tokio::time::Instant::now() + Duration::from_secs(1);
        let Some(exit) = self.observed_exit.clone() else {
            return;
        };
        let Some(client) = &self.client else {
            self.state.host_availability = None;
            return;
        };
        let Some(device) = &self.device else {
            self.state.host_availability = None;
            return;
        };
        let started = std::time::Instant::now();
        let observed = tokio::time::timeout(
            Duration::from_millis(400),
            client.observe_vpn_host_availability(
                &self.context.account_id,
                device,
                exit.account_id.clone(),
                exit.device_id.clone(),
            ),
        )
        .await;
        match observed {
            Ok(Ok(Some(report))) => {
                let lifetime = if (1..=2_000).contains(&report.valid_for_millis) {
                    report.valid_for_millis
                } else {
                    0
                };
                self.state.local_device = Some(device.clone());
                self.state.host_availability =
                    Some((exit, report, started + Duration::from_millis(lifetime)));
            }
            Ok(Ok(None)) => {
                self.state.host_availability = None;
                self.observed_exit = None;
                self.state.exits.retain(|row| {
                    row.account_id != exit.account_id || row.device_id != exit.device_id
                });
            }
            _ => self.state.host_availability = None,
        }
    }
    async fn observe(&mut self) {
        self.observe_availability().await;
        if self.host_dns_binding.is_some()
            && self.host_join_error.is_none()
            && !self.host_stop.load(Ordering::SeqCst)
            && !self.closing.load(Ordering::SeqCst)
            && tokio::time::Instant::now() >= self.next_dns_check
        {
            self.next_dns_check = tokio::time::Instant::now() + Duration::from_secs(1);
            let observed = match &self.client {
                Some(client) => discover_host_dns(client).await,
                None => Err("Original Provider DNS monitor is unavailable".into()),
            };
            match observed {
                Ok(binding) if self.host_dns_binding.as_ref() == Some(&binding) => {}
                result => {
                    self.state.error = Some(match result {
                        Err(error) => format!("VPN hosting stopped because its DNS policy is unavailable: {error}"),
                        Ok(_) => "VPN hosting stopped because its DNS policy changed; review the new policy before hosting again".into(),
                    });
                    self.state.can_host = false;
                    self.state.host_dns = None;
                    self.host_stop.store(true, Ordering::SeqCst);
                    if let Some(host) = &self.host {
                        host.controls().request_shutdown();
                    }
                }
            }
        }
        if self.disconnect.load(Ordering::SeqCst) && !self.disable_client {
            self.disable_client = true;
            self.recovery_retry_due = true;
        }
        if self.host_stop.load(Ordering::SeqCst) {
            self.begin_host_shutdown();
        }
        if self.retry.swap(false, Ordering::SeqCst) {
            self.recovery_retry_due = true;
            if let Err(error) = self.retry_persisted_host().await {
                self.state.error = Some(error);
            }
            if let Err(error) = self.retry_client().await {
                self.state.error = Some(error);
            }
        }
        self.observe_host_recovery().await;
        self.state.cleanup_pending = self.journal_error.is_some()
            || self.host_recovery_owner.is_some()
            || self.host_recovery.is_some()
            || self.host_join_error.is_some()
            || self.host_join.is_some()
            || (self.client_flow.is_none() && self.state.client == ClientPhase::CleanupPending);
        self.state.cleanup_retryable = self.host_join.is_some()
            || self.recovery_operation.is_some()
            || (self.host_recovery.is_some()
                && (self.host_recovery_owner.is_none() || self.host_recovery_wait_failed));
        if let Some(flow) = &mut self.client_flow {
            if let Err(error) = flow.poll().await {
                self.state.error = Some(error);
                self.state.cleanup_pending = true;
            }
            self.state.cleanup_retryable |= flow.cleanup_retryable();
            self.state.client = client_phase(
                &flow.status(),
                self.disable_client || self.closing.load(Ordering::SeqCst),
            );
            self.state.cleanup_pending |= matches!(
                self.state.client,
                ClientPhase::CleanupPending | ClientPhase::Suspended
            );
            if self.closing.load(Ordering::SeqCst)
                && self.state.client == ClientPhase::CleanupPending
            {
                self.state.error.get_or_insert_with(|| {
                    "The original VPN cleanup is still waiting for confirmation".into()
                });
            }
            if flow.is_quiescent() {
                if let Some(outcome) = flow.recovery_outcome() {
                    self.recovery_evidence = Some(outcome.clone());
                }
                if let Some(reason) = flow
                    .terminal_reason()
                    .filter(|reason| *reason != vpn::Failure::Cancelled)
                {
                    self.state.error = Some(client_failure(reason).into());
                }
                self.client_flow = None;
                if let Ok(mut controls) = self.controls.lock() {
                    controls.client = None;
                }
                self.state.active_access = None;
                self.state.active_require_ipv6 = None;
                self.state.active_expires_at = None;
                self.state.selected_exit = None;
            }
        }
        if (self.closing.load(Ordering::SeqCst) || self.disable_client)
            && let Err(error) = self.retry_client().await
        {
            self.state.error = Some(error);
        }
        if let Some(state) = &self.host_state {
            let state = state.borrow().clone();
            if state.last_outcome.as_ref().is_some_and(|outcome| {
                outcome.clean()
                    && self
                        .state
                        .host_grant
                        .as_ref()
                        .is_some_and(|grant| grant.request.session_id == outcome.session_id)
            }) {
                self.state.host_grant = None;
            }
            self.state.requests = state
                .pending
                .iter()
                .map(|pending| HostRequest {
                    session_id: pending.session_id.clone(),
                    account_id: pending.peer.account_public_key.clone(),
                    device_id: pending.peer.device_id.clone(),
                })
                .collect();
            self.state.host = match state.phase {
                centeral_vpn::helper_host::HostPhase::Listening => HostPhase::Listening,
                centeral_vpn::helper_host::HostPhase::Session(phase) => match phase {
                    centeral_vpn::helper_client::HelperExitPhase::CleanupPending { .. } => {
                        self.state.cleanup_pending = true;
                        self.state.cleanup_retryable = self.host_join_error.is_none();
                        self.state.error = Some(
                            "VPN host cleanup is waiting for confirmation; retry cleanup".into(),
                        );
                        HostPhase::CleanupPending
                    }
                    centeral_vpn::helper_client::HelperExitPhase::Closing
                    | centeral_vpn::helper_client::HelperExitPhase::WaitingForChild => {
                        HostPhase::CleanupPending
                    }
                    centeral_vpn::helper_client::HelperExitPhase::Forwarding => HostPhase::Active,
                    centeral_vpn::helper_client::HelperExitPhase::Finished => {
                        HostPhase::CleanupPending
                    }
                    _ => HostPhase::Preparing,
                },
                centeral_vpn::helper_host::HostPhase::Blocked(error) => {
                    self.state.error = Some(error);
                    self.state.cleanup_pending = true;
                    HostPhase::Blocked
                }
                centeral_vpn::helper_host::HostPhase::Stopped => HostPhase::Disabled,
            };
        }
        if self.host_join.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = self.host_join.take().expect("checked host join").await;
            match result {
                Ok((host, Ok(()))) if host.is_quiescent() => {
                    self.host_dns_binding = None;
                    if self.state.host_enable_ipv6.take().is_some() {
                        self.state.host_stops_completed += 1;
                    }
                    self.host_state = None;
                    self.state.host = HostPhase::Disabled;
                    self.state.requests.clear();
                    self.state.host_grant = None;
                    if let Ok(mut controls) = self.controls.lock() {
                        controls.host = None;
                    }
                }
                Ok((host, result)) => {
                    let error = result
                        .err()
                        .unwrap_or_else(|| "VPN host closure is unconfirmed".into());
                    self.host = Some(host);
                    self.host_join_error = Some(error.clone());
                    self.state.error = Some(error);
                    self.state.host = HostPhase::Blocked;
                    self.state.cleanup_pending = true;
                }
                Err(error) => {
                    let error = format!(
                        "VPN host join failed; original cleanup ownership remains unresolved: {error}"
                    );
                    self.host_join_error = Some(error.clone());
                    self.state.error = Some(error);
                    self.state.host = HostPhase::Blocked;
                    self.state.cleanup_pending = true;
                }
            }
        }
    }
    async fn inspect_persisted_host(&mut self) -> Result<HostRecoveryInspection, String> {
        #[cfg(test)]
        if let Some(result) = self.host_recovery_test_inspection.take() {
            return result;
        }
        let root = self.root.join("host");
        let account = self.context.account_id.clone();
        tokio::task::spawn_blocking(move || {
            centeral_vpn::helper_host::inspect_host_recovery(&root, Some(&account))
        })
        .await
        .map_err(display)?
    }

    fn apply_host_inspection(&mut self, result: Result<HostRecoveryInspection, String>) {
        match result {
            Ok(inspection) => {
                self.host_recovery = inspection.blocker_message();
                self.host_recovery_debts = inspection.debts;
            }
            Err(error) => {
                // A failed read cannot erase the previously observed exact debts.
                self.host_recovery = Some(error);
            }
        }
    }

    fn recoverable_host_debt(&self) -> Option<&HostRecoveryDebt> {
        self.host_recovery_debts.iter().find(|debt| {
            debt.owner_account.as_deref() == Some(self.context.account_id.as_str())
                && debt
                    .session_id
                    .as_ref()
                    .is_some_and(|session| !session.is_empty())
                && debt.approval_directory.parent() == Some(self.root.join("host").as_path())
        })
    }

    async fn retry_persisted_host(&mut self) -> Result<(), String> {
        if self.host_recovery_owner.is_some() {
            if !self.host_recovery_wait_failed {
                return Ok(());
            }
            let owner = self
                .host_recovery_owner
                .as_mut()
                .expect("checked recovery owner");
            if !owner
                .join_after_worker_failure(tokio::time::Instant::now() + Duration::from_millis(10))
                .await?
            {
                return Err(
                    "The original recovery helper is still finishing; its owner is retained".into(),
                );
            }
            // Actual helper join permits releasing this failed observer, not clearing its debt.
            self.host_recovery_owner = None;
            self.host_recovery_selected = None;
            self.host_recovery_wait_failed = false;
            return Err("The recovery helper has finished. Its cleanup remains unconfirmed; retry to reconcile the same saved approval.".into());
        }
        if self.host_recovery.is_none() {
            return Ok(());
        }
        if self.host.is_some() || self.host_join.is_some() || self.host_join_error.is_some() {
            return Err(
                "Finish the current host owner's cleanup before recovering an earlier approval"
                    .into(),
            );
        }
        let inspection = self.inspect_persisted_host().await;
        let inspection_error = inspection.as_ref().err().cloned();
        self.apply_host_inspection(inspection);
        if let Some(error) = inspection_error {
            return Err(error);
        }
        if self.host_recovery.is_none() {
            self.state.host = HostPhase::Disabled;
            self.state.error = None;
            return Ok(());
        }
        let debt = self.recoverable_host_debt().cloned().ok_or_else(|| {
            "The saved host approval cannot be bound to this account. Its history has been preserved.".to_string()
        })?;
        let client = self
            .client
            .as_ref()
            .ok_or("The original pinned Provider is unavailable")?;
        verify_identity(client, &self.context.account_id, self.device.as_deref()).await?;
        let recovery_client = client.pin_provider_generation().await.map_err(display)?;
        if !client.shares_pinned_provider_generation(&recovery_client) {
            return Err("The original pinned Provider changed before recovery".into());
        }
        // This only launches the existing explicit cleanup/consent path. It never hosts.
        let owner = centeral_vpn::helper_host::start_host_recovery(
            &debt.approval_directory,
            recovery_client,
        )?;
        self.retain_host_recovery(debt, OwnedHostRecovery::Native(owner));
        Ok(())
    }

    fn retain_host_recovery(&mut self, debt: HostRecoveryDebt, owner: OwnedHostRecovery) {
        self.host_recovery_selected = Some(debt);
        self.host_recovery_owner = Some(owner);
        self.host_recovery_wait_failed = false;
        self.state.host_recovery_running = true;
        self.state.host = HostPhase::CleanupPending;
        self.state.can_connect = false;
        self.state.can_host = false;
        self.state.cleanup_pending = true;
        self.state.cleanup_retryable = false;
        self.state.error = None;
    }

    async fn observe_host_recovery(&mut self) {
        if self.host_recovery_wait_failed {
            return;
        }
        let Some(owner) = self.host_recovery_owner.as_mut() else {
            return;
        };
        // wait() is cancellation-safe: a timed-out observation retains the actual
        // original worker/helper in this actor, including throughout window close.
        let result = match tokio::time::timeout(Duration::from_millis(1), owner.wait()).await {
            Err(_) => return,
            Ok(result) => result,
        };
        self.state.host_recovery_running = false;
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.host_recovery_wait_failed = true;
                self.state.error = Some(error);
                return;
            }
        };
        let matches = self.host_recovery_selected.as_ref().is_some_and(|debt| {
            debt.owner_account.as_deref() == Some(outcome.owner_account.as_str())
                && debt.session_id.as_deref() == Some(outcome.session_id.as_str())
        });
        let report_closed = matches
            && outcome.recovery_child_joined
            && outcome.audit_confirmed
            && outcome.local.is_some()
            && outcome.original_provider == OriginalProviderClosure::Confirmed;
        let helper_joined = outcome.recovery_child_joined;
        let failure = if outcome.errors.is_empty() {
            match outcome.original_provider {
                OriginalProviderClosure::HistoricalBindingUnavailable =>
                    "The saved approval does not identify its original connection service. Cleanup cannot yet be confirmed.",
                OriginalProviderClosure::OriginalGenerationUnavailable =>
                    "The original connection service is unavailable. Local cleanup may have finished, but the saved connection still needs confirmation.",
                OriginalProviderClosure::Pending =>
                    "The saved connection has not confirmed cleanup yet.",
                OriginalProviderClosure::Confirmed =>
                    "Local cleanup or its saved result is not yet confirmed.",
            }.to_owned()
        } else {
            outcome.errors.join("; ")
        };
        // Retain the actual result; historical child wait is never inferred here.
        self.host_recovery_evidence = Some(outcome);
        if !helper_joined {
            self.host_recovery_wait_failed = true;
            self.state.error = Some(failure);
            return;
        }
        self.host_recovery_owner = None;
        self.host_recovery_selected = None;
        if !report_closed {
            self.state.error = Some(failure);
            return;
        }
        // The inspector validates the complete persisted binding and receipt, not
        // just the presentation fields above. Old failed receipts stay on disk.
        let inspection = self.inspect_persisted_host().await;
        self.apply_host_inspection(inspection);
        if let Some(error) = &self.host_recovery {
            self.state.error = Some(error.clone());
        } else {
            self.state.error = None;
            self.state.host = HostPhase::Disabled;
        }
    }

    async fn locally_closed(&mut self) -> Result<bool, String> {
        if self.host_recovery_owner.is_some() {
            return Ok(false);
        }
        if let Some(error) = &self.host_recovery {
            self.state.error = Some(format!("A previous VPN host still needs recovery: {error}"));
            return Ok(false);
        }
        if self.client_flow.is_some()
            || self.host.is_some()
            || self.host_join.is_some()
            || self.host_join_error.is_some()
        {
            return Ok(false);
        }
        if let Some(error) = &self.journal_error {
            self.state.error = Some(format!("VPN journal recovery is still required: {error}"));
            return Ok(false);
        }
        let Some(journal) = &self.journal else {
            return Ok(false);
        };
        if let Err(error) = journal.reconcile_write().await {
            self.state.error = Some(display(error));
            return Ok(false);
        }
        match journal.pending().await {
            Ok(None) if self.recovery_operation.is_none() => Ok(true),
            Ok(None) => {
                self.state.error =
                    Some("The previous VPN shutdown still needs confirmation".into());
                Ok(false)
            }
            Ok(Some(pending)) => {
                if self.recovery_operation.as_ref() != Some(&pending.operation) {
                    self.recovery_operation = Some(pending.operation);
                    self.recovery_retry_due = true;
                }
                self.state.error = Some("The original VPN admission remains recorded; cleanup must reconcile that original operation".into());
                Ok(false)
            }
            Err(error) => {
                self.state.error = Some(display(error));
                Ok(false)
            }
        }
    }
    async fn recover_startup(&mut self) -> Result<(), String> {
        let expected = self
            .recovery_operation
            .clone()
            .ok_or("No retained VPN admission is selected")?;
        let journal = self
            .journal
            .as_ref()
            .ok_or("The original VPN journal needs recovery")?
            .clone();
        if self.client.is_none() {
            let client = Client::connect_to_endpoint(APP_ID, self.context.endpoint.clone())
                .await
                .map_err(display)?;
            self.client = Some(Arc::new(
                client.pin_provider_generation().await.map_err(display)?,
            ));
        }
        let client = self
            .client
            .as_ref()
            .ok_or("The original connection service is unavailable")?
            .clone();
        verify_identity(&client, &self.context.account_id, self.device.as_deref()).await?;
        let outcome = centeral_vpn::recovery::recover(
            client,
            journal.clone(),
            self.disable_client || self.closing.load(Ordering::SeqCst),
        )
        .await
        .map_err(display)?;
        // Keep the actual evidence, including unavailable historical child wait,
        // separate from the authenticated closure of every live responsibility.
        self.recovery_evidence = Some(outcome);
        let closed = self.recovery_evidence.as_ref().is_some_and(|outcome| {
            outcome.operation.as_ref() == Some(&expected)
                && outcome.local_network_and_admission_closed
                && outcome.state == centeral_vpn::recovery::RecoveryState::Closed
        });
        if closed && journal.pending().await.map_err(display)?.is_none() {
            self.recovery_operation = None;
            self.state.client = ClientPhase::Idle;
            self.state.cleanup_pending =
                self.host_recovery.is_some() || self.host_join_error.is_some();
            self.state.error = None;
            return Ok(());
        }
        self.state.client = ClientPhase::CleanupPending;
        self.state.cleanup_pending = true;
        Err(
            if self.disable_client || self.closing.load(Ordering::SeqCst) {
                "The previous VPN connection is still finishing cleanup".into()
            } else {
                "A previous VPN connection is still recorded. Disconnect it to finish cleanup before connecting again.".into()
            },
        )
    }
    async fn start_host(&mut self, enable_ipv6: bool) -> Result<(), String> {
        if self.host.is_some() || self.host_join.is_some() || self.host_join_error.is_some() {
            return Err("A VPN host or its cleanup owner is already retained".into());
        }
        self.refresh().await?;
        if !self.state.can_host {
            return Err("VPN hosting setup needs attention".into());
        }
        let client = self.client.as_ref().ok_or("Pinned Provider unavailable")?;
        let (config, dns_binding) =
            discover_host_configuration(client, &self.root.join("host"), enable_ipv6).await?;
        verify_identity(client, &self.context.account_id, self.device.as_deref()).await?;
        if self.closing.load(Ordering::SeqCst) || self.host_stop.load(Ordering::SeqCst) {
            return Err("VPN hosting was cancelled before activation".into());
        }
        let host = HelperHostController::start(
            client.pin_provider_generation().await.map_err(display)?,
            self.context.account_id.clone(),
            config,
        )
        .await?;
        let controls = host.controls();
        self.host_state = Some(controls.subscribe());
        self.host = Some(host);
        self.state.host_enable_ipv6 = Some(enable_ipv6);
        self.host_dns_binding = Some(dns_binding);
        self.next_dns_check = tokio::time::Instant::now();
        match self.controls.lock() {
            Ok(mut shared) => shared.host = Some(controls.clone()),
            Err(_) => {
                controls.request_shutdown();
                return Err(
                    "VPN controls ownership failed; original host remains retained for cleanup"
                        .into(),
                );
            }
        }
        if self.closing.load(Ordering::SeqCst) || self.host_stop.load(Ordering::SeqCst) {
            controls.request_shutdown();
            self.begin_host_shutdown();
        }
        self.state.error = None;
        Ok(())
    }
}
fn client_phase(status: &vpn::Status, disabling: bool) -> ClientPhase {
    match status {
        vpn::Status::Connecting => {
            if disabling {
                ClientPhase::Stopping
            } else {
                ClientPhase::Connecting
            }
        }
        vpn::Status::WaitingForExitApproval => {
            if disabling {
                ClientPhase::Stopping
            } else {
                ClientPhase::WaitingForApproval
            }
        }
        vpn::Status::Configured | vpn::Status::RoutingReady => {
            if disabling {
                ClientPhase::Stopping
            } else {
                ClientPhase::Configuring
            }
        }
        vpn::Status::Connected => {
            if disabling {
                ClientPhase::Stopping
            } else {
                ClientPhase::Connected
            }
        }
        vpn::Status::Suspended(_) => ClientPhase::Suspended,
        vpn::Status::CleanupPending => ClientPhase::CleanupPending,
        vpn::Status::Stopped => ClientPhase::Idle,
        vpn::Status::Failed(_) => ClientPhase::Failed,
    }
}
fn client_failure(reason: vpn::Failure) -> &'static str {
    match reason {
        vpn::Failure::Cancelled => "VPN disconnected",
        vpn::Failure::OwnerChanged => "The original device connection changed",
        vpn::Failure::PeerChanged => "The exit device disconnected or changed",
        vpn::Failure::Provider => "The local connection service is unavailable",
        vpn::Failure::Journal => "VPN connection history needs recovery",
        vpn::Failure::Protocol => "VPN negotiation failed",
        vpn::Failure::DnsReviewChanged => {
            "The exit device's DNS offer changed. Review the connection again."
        }
        vpn::Failure::AddressFamilyMismatch { require_ipv6: true } => {
            "You chose IPv4 and IPv6, but the exit device approved IPv4 only. Review a new request or choose an exit that offers both."
        }
        vpn::Failure::AddressFamilyMismatch {
            require_ipv6: false,
        } => {
            "You chose IPv4 only, but the exit device approved IPv4 and IPv6. Review a new request before changing routing."
        }
        vpn::Failure::UnsupportedExclusion => {
            "This system cannot safely keep the device connection outside the VPN"
        }
        vpn::Failure::Backend => "The system VPN setup or connection failed",
        vpn::Failure::CleanupPending => "VPN cleanup needs retry",
        vpn::Failure::HandshakeTimeout => "The exit device did not finish connecting in time",
        vpn::Failure::PolicyDrop => "The VPN access policy rejected traffic",
    }
}
async fn verify_identity(
    client: &Client,
    account: &str,
    expected_device: Option<&str>,
) -> Result<String, String> {
    if client.identity().await.map_err(display)?.0 != account {
        return Err("The pinned Provider account changed".into());
    }
    let devices = client.devices().await.map_err(display)?;
    let current = devices
        .iter()
        .filter(|device| device.current && !device.revoked)
        .collect::<Vec<_>>();
    if current.len() != 1 || expected_device.is_some_and(|id| current[0].id != id) {
        return Err("The pinned Provider device identity changed or is unavailable".into());
    }
    Ok(current[0].id.clone())
}
fn valid_expiry(expiry: u64) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(display)?
        .as_secs();
    if expiry <= now {
        Err("Choose a future expiration before approving VPN access".into())
    } else {
        Ok(())
    }
}
fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn inspect_client_setup() -> Vec<String> {
    [
        ("VPN client helper", "/usr/libexec/centeral-vpn-helper"),
        ("System authorization", "/usr/bin/pkexec"),
        (
            "VPN client authorization policy",
            "/usr/share/polkit-1/actions/com.smallthingz.centeral.vpn-client.policy",
        ),
    ]
    .into_iter()
    .filter(|&(_, path)| !Path::new(path).is_file())
    .map(|(name, path)| format!("VPN client — {name} is not installed at {path}"))
    .collect()
}
fn prepare_profile(config: &Path, account: &str) -> Result<(PathBuf, File), String> {
    if !config.is_absolute()
        || account.len() != 64
        || !account.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("Invalid owned VPN profile identity".into());
    }
    let root = config.join("network-vpn").join(account);
    for path in [
        config.join("network-vpn"),
        root.clone(),
        root.join("client"),
        root.join("host"),
    ] {
        if !path.exists() {
            let mut builder = std::fs::DirBuilder::new();
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700).create(&path).map_err(display)?;
            File::open(path.parent().ok_or("Missing owned profile parent")?)
                .and_then(|directory| directory.sync_all())
                .map_err(display)?;
        }
        if !std::fs::symlink_metadata(&path).map_err(display)?.is_dir() {
            return Err("VPN profile must use ordinary owned directories".into());
        }
    }
    let lock_path = root.join("owner.lock");
    if std::fs::symlink_metadata(&lock_path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err("VPN owner lock must be an ordinary file".into());
    }
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(display)?;
    lock.try_lock()
        .map_err(|_| "VPN controls are already owned by another Centeral window")?;
    Ok((root, lock))
}
async fn discover_host_dns(client: &Client) -> Result<HostDnsReview, String> {
    let status = tokio::time::timeout(Duration::from_secs(2), client.vpn_dns_service_status())
        .await
        .map_err(|_| "The original Provider DNS monitor did not respond")?
        .map_err(display)?;
    if status.provider_instance_id.is_empty()
        || status.provider_generation == 0
        || status.policy_revision == 0
    {
        return Err("The Provider did not bind DNS to a live policy generation".into());
    }
    let capability = status.capability.ok_or_else(|| {
        format!(
            "System DNS cannot currently be offered for VPN: {}",
            status
                .unavailable
                .map(|reason| match reason {
                    centeral_sdk::underlay::VpnDnsUnavailable::DiscoveryUnavailable =>
                        "the system DNS service is unavailable",
                    centeral_sdk::underlay::VpnDnsUnavailable::NoUsableUpstream =>
                        "the system has no usable upstream DNS server",
                    centeral_sdk::underlay::VpnDnsUnavailable::UnsupportedPolicy =>
                        "this DNS configuration cannot yet be shared safely",
                })
                .unwrap_or("no DNS capability was provided")
        )
    })?;
    capability.validate().map_err(display)?;
    if capability
        .resolver_addresses
        .iter()
        .any(|address| !address.is_ipv4())
    {
        return Err("The current native host requires an explicitly discovered IPv4 DNS service; no resolver was substituted".into());
    }
    Ok(HostDnsReview {
        capability,
        provider_instance_id: status.provider_instance_id,
        provider_generation: status.provider_generation,
        policy_revision: status.policy_revision,
    })
}
async fn discover_host_configuration(
    client: &Client,
    audit: &Path,
    enable_ipv6: bool,
) -> Result<(HostConfiguration, HostDnsReview), String> {
    let binding = discover_host_dns(client).await?;
    let dns = binding
        .capability
        .resolver_addresses
        .iter()
        .map(|address| match address {
            std::net::IpAddr::V4(value) => Ok(std::net::IpAddr::V4(*value)),
            _ => Err("IPv6 host DNS is not supported by this backend".to_owned()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((
        HostConfiguration {
            audit_directory: audit.to_path_buf(),
            mtu: 1280,
            enable_ipv6,
            dns,
            dns_service: Some(binding.capability.clone()),
        },
        binding,
    ))
}

#[cfg(test)]
pub(crate) fn discovery_render_snapshot(account: &str, checked: Option<bool>) -> Snapshot {
    let exit = ExitIdentity {
        name: "Studio gateway".into(),
        account_id: account.into(),
        device_id: "cd".repeat(32),
    };
    let target = DiscoveryTarget {
        exit: exit.clone(),
        generation: 7,
    };
    let discovery_result = checked.map(|valid| AvailabilityWave {
        id: 1,
        start: 0,
        total: 1,
        rows: if valid {
            vec![(
                target.clone(),
                Some((
                    HostAvailability::Accepting,
                    std::time::Instant::now() + Duration::from_secs(2),
                )),
            )]
        } else {
            Vec::new()
        },
    });
    Snapshot {
        exits: vec![exit],
        discovery_targets: vec![target],
        discovery_result,
        can_connect: true,
        ..Snapshot::default()
    }
}
