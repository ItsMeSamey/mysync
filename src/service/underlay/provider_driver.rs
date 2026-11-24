//! Private concrete Provider driver. Uses the original Swarm runtime and one helper pump.
//! Construction and execution are authored here but have not been run in qualification.
#![forbid(unsafe_code)]
use super::{
    driver_runtime::RuntimeCoverage,
    helper_broker::{BrokerTransport, HelperBroker},
    helper_pump::{HelperPump, read_initial_hello},
    owned_client_link::OwnedClientLinkOperation,
    underlay_actor::{Driver, DriverEvent, DriverFactory, OpenedDriver, event_channel},
    underlay_dns_discovery::{DnsPrerequisite, UnderlayDnsDiscovery},
    underlay_wire::*,
};
use centeral_sdk::{
    underlay::VpnDnsUnavailable,
    vpn::{ClientConfiguration, DnsServiceCapability},
};
use libudx::RuntimeHandle;
use std::{
    fs::{self, DirBuilder},
    future::Future,
    io,
    net::IpAddr,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{Mutex as AsyncMutex, mpsc, watch},
    task::JoinHandle,
};
type Work<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
type Outcome<T> = Result<T, &'static str>;
type CoreSnapshot = (
    Option<Arc<HelperPump>>,
    Option<Arc<HelperBroker>>,
    Option<AllocatedPolicy>,
);

#[derive(Clone, Copy)]
struct Identity {
    device: u64,
    inode: u64,
}
impl Identity {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
    fn matches(self, metadata: &fs::Metadata) -> bool {
        self.device == metadata.dev() && self.inode == metadata.ino()
    }
}
struct ListenerArtifacts {
    directory: PathBuf,
    directory_identity: Option<Identity>,
    socket: Option<(PathBuf, Identity)>,
    socket_identity_unknown: bool,
    directory_removed: bool,
}
impl ListenerArtifacts {
    fn cleanup(&mut self) -> io::Result<bool> {
        if self.directory_identity.is_none() || self.socket_identity_unknown {
            return Err(io::Error::other(
                "Created listener path identity is unresolved; preserve it",
            ));
        }
        if let Some((path, identity)) = &self.socket {
            match fs::symlink_metadata(path) {
                Ok(metadata) if identity.matches(&metadata) && metadata.file_type().is_socket() => {
                    fs::remove_file(path)?
                }
                Ok(_) => {
                    return Err(io::Error::other(
                        "Private listener path was replaced; preserve replacement",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            self.socket = None;
        }
        if !self.directory_removed {
            match fs::symlink_metadata(&self.directory) {
                Ok(metadata)
                    if self
                        .directory_identity
                        .is_some_and(|identity| identity.matches(&metadata))
                        && metadata.is_dir() =>
                {
                    fs::remove_dir(&self.directory)?
                }
                Ok(_) => {
                    return Err(io::Error::other(
                        "Private listener directory was replaced; preserve replacement",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            self.directory_removed = true;
        }
        Ok(true)
    }
}

// The factory owns this directory only when its own exclusive create succeeded.
// No directory mutation occurs during async construction.
fn ensure_private_parent(
    path: &Path,
    expected_uid: u32,
    owned: &mut Option<ListenerArtifacts>,
) -> io::Result<()> {
    if let Some(owner) = owned.as_ref() {
        let metadata = fs::symlink_metadata(path)?;
        if !owner
            .directory_identity
            .is_some_and(|identity| identity.matches(&metadata))
            || owner.directory_removed
        {
            return Err(io::Error::other(
                "Owned Provider directory identity changed",
            ));
        }
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::other("Provider directory has no parent"))?;
            let parent_metadata = fs::symlink_metadata(parent)?;
            if !parent_metadata.is_dir()
                || parent_metadata.file_type().is_symlink()
                || parent_metadata.uid() != expected_uid
            {
                return Err(io::Error::other(
                    "Provider IPC parent is unavailable or changed",
                ));
            }
            match DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {
                    let receipt = owned.insert(ListenerArtifacts {
                        directory: path.to_owned(),
                        directory_identity: None,
                        socket: None,
                        socket_identity_unknown: false,
                        directory_removed: false,
                    });
                    let metadata = fs::symlink_metadata(path)?;
                    receipt.directory_identity = Some(Identity::of(&metadata));
                    metadata
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    fs::symlink_metadata(path)?
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    if metadata.uid() != expected_uid
        || !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(io::Error::other(
            "Provider listener parent must be its private directory",
        ));
    }
    Ok(())
}

struct FactoryState {
    actual_runtime: Arc<RuntimeHandle>,
    private_parent: PathBuf,
    expected_uid: u32,
    receipt_timeout: Duration,
    dns: AsyncMutex<UnderlayDnsDiscovery>,
    last_dns_revision: AtomicU64,
    stopping: AtomicBool,
    shutdown: AsyncMutex<()>,
    parent_owner: Mutex<Option<ListenerArtifacts>>,
    active: Mutex<Option<Arc<Core>>>,
    failed: Mutex<Vec<ListenerArtifacts>>,
}
#[derive(Clone)]
pub(crate) struct ConcreteDriverFactory {
    state: Arc<FactoryState>,
}
impl ConcreteDriverFactory {
    /// DNS discovery may initially be unavailable. Its ordinary monitor is still
    /// retained, so a later operation can observe recovery without a second one.
    /// All fallible checks precede the await. Discovery spawns its monitor only
    /// immediately before returning; this function performs no later await or I/O.
    pub async fn connect(
        actual_runtime: Arc<RuntimeHandle>,
        private_parent: PathBuf,
        expected_uid: u32,
        receipt_timeout: Duration,
    ) -> io::Result<Self> {
        if expected_uid == 0 || receipt_timeout.is_zero() || private_parent.parent().is_none() {
            return Err(io::Error::other(
                "Invalid Provider underlay factory configuration",
            ));
        }
        let dns = UnderlayDnsDiscovery::connect().await;
        Ok(Self {
            state: Arc::new(FactoryState {
                actual_runtime,
                private_parent,
                expected_uid,
                receipt_timeout,
                dns: AsyncMutex::new(dns),
                last_dns_revision: AtomicU64::new(0),
                stopping: AtomicBool::new(false),
                shutdown: AsyncMutex::new(()),
                parent_owner: Mutex::new(None),
                active: Mutex::new(None),
                failed: Mutex::new(Vec::new()),
            }),
        })
    }
    /// Projects only the retained monitor's current cache, without live bus I/O.
    pub fn dns_service_status(&self) -> (u64, Result<DnsServiceCapability, VpnDnsUnavailable>) {
        if self.state.stopping.load(Ordering::Acquire) {
            return (
                self.state.last_dns_revision.load(Ordering::Acquire),
                Err(VpnDnsUnavailable::DiscoveryUnavailable),
            );
        }
        let Ok(dns) = self.state.dns.try_lock() else {
            return (
                self.state.last_dns_revision.load(Ordering::Acquire),
                Err(VpnDnsUnavailable::DiscoveryUnavailable),
            );
        };
        let (revision, observed) = dns.service_status();
        self.state
            .last_dns_revision
            .fetch_max(revision, Ordering::AcqRel);
        let result = observed
            .map_err(|reason| match reason {
                DnsPrerequisite::NoConfiguredUpstream => VpnDnsUnavailable::NoUsableUpstream,
                DnsPrerequisite::UnsupportedPolicy | DnsPrerequisite::PolicyBounds => {
                    VpnDnsUnavailable::UnsupportedPolicy
                }
                _ => VpnDnsUnavailable::DiscoveryUnavailable,
            })
            .and_then(|addresses| {
                let capability = DnsServiceCapability {
                    mode: Default::default(),
                    resolver_addresses: addresses.into_iter().map(IpAddr::V4).collect(),
                };
                capability
                    .validate()
                    .map_err(|_| VpnDnsUnavailable::UnsupportedPolicy)?;
                Ok(capability)
            });
        if self.state.stopping.load(Ordering::Acquire) {
            return (revision, Err(VpnDnsUnavailable::DiscoveryUnavailable));
        }
        (revision, result)
    }
    fn clean_failed(&self) -> Outcome<bool> {
        let mut failed = self
            .state
            .failed
            .lock()
            .map_err(|_| "failed listener ownership poisoned")?;
        while let Some(artifact) = failed.last_mut() {
            if artifact.cleanup().is_err() {
                return Ok(false);
            }
            failed.pop();
        }
        Ok(true)
    }
    /// Actor shutdown must first close the actual driver. Cancellation retains
    /// the monitor handle inside its original discovery owner for the next join.
    pub async fn shutdown_monitor(&self) -> io::Result<bool> {
        self.state.stopping.store(true, Ordering::Release);
        let _shutdown = self.state.shutdown.lock().await;
        if self
            .state
            .active
            .lock()
            .map_err(|_| io::Error::other("runtime ownership poisoned"))?
            .as_ref()
            .is_some_and(|core| !core.closed.load(Ordering::Acquire))
        {
            return Ok(false);
        }
        if !self.clean_failed().map_err(io::Error::other)? {
            return Ok(false);
        }
        if !self.state.dns.lock().await.shutdown().await? {
            return Ok(false);
        }
        let mut parent = self
            .state
            .parent_owner
            .lock()
            .map_err(|_| io::Error::other("directory ownership poisoned"))?;
        if let Some(owner) = parent.as_mut() {
            if !owner.cleanup()? {
                return Ok(false);
            }
            parent.take();
        }
        self.state
            .active
            .lock()
            .map_err(|_| io::Error::other("runtime ownership poisoned"))?
            .take();
        Ok(true)
    }
}
impl DriverFactory for ConcreteDriverFactory {
    fn fresh_lease_id(&self) -> String {
        let mut bytes = [0_u8; 16];
        if getrandom::fill(&mut bytes).is_err() {
            return String::new();
        }
        let mut text = String::with_capacity(32);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for value in bytes {
            text.push(char::from(HEX[usize::from(value >> 4)]));
            text.push(char::from(HEX[usize::from(value & 15)]));
        }
        text
    }
    fn open(
        &self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
    ) -> Outcome<OpenedDriver> {
        if self.state.stopping.load(Ordering::Acquire) {
            return Err("Provider DNS monitor is closing");
        }
        if !self.clean_failed()? {
            return Err("Previous private listener cleanup remains owned");
        }
        let mut active = self
            .state
            .active
            .lock()
            .map_err(|_| "runtime reservation poisoned")?;
        if self.state.stopping.load(Ordering::Acquire) {
            return Err("Provider DNS monitor is closing");
        }
        if active
            .as_ref()
            .is_some_and(|core| !core.closed.load(Ordering::Acquire))
        {
            return Err("Original runtime still has an active helper owner");
        }
        if binding.lease_id.len() != 32
            || !binding
                .lease_id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("Invalid private listener identity");
        }
        let dns_lease = self
            .state
            .dns
            .try_lock()
            .map_err(|_| "Provider DNS discovery is closing")?
            .snapshot()
            .map_err(|_| "A supported current system DNS policy is unavailable")?;
        let runtime = RuntimeCoverage::new(
            self.state.actual_runtime.clone(),
            binding.clone(),
            configuration.clone(),
            dns_lease,
            self.state.receipt_timeout,
        )
        .map_err(|_| "Unsupported or invalid protected underlay configuration")?;
        // Reserve the task slot before any filesystem creation. Lock failure cannot
        // discard a listener path receipt, and the slot stays locked through spawn.
        let listener_slot = Arc::new(AsyncMutex::new(OwnedTask::default()));
        let mut listener_owner = listener_slot
            .try_lock()
            .map_err(|_| "New listener task owner unavailable")?;
        ensure_private_parent(
            &self.state.private_parent,
            self.state.expected_uid,
            &mut *self
                .state
                .parent_owner
                .lock()
                .map_err(|_| "Provider directory ownership poisoned")?,
        )
        .map_err(|_| "Cannot create or verify the private Provider underlay directory")?;
        let parent = fs::symlink_metadata(&self.state.private_parent)
            .map_err(|_| "Cannot inspect private listener parent")?;
        if !parent.is_dir()
            || parent.file_type().is_symlink()
            || parent.uid() != self.state.expected_uid
            || parent.mode() & 0o777 != 0o700
        {
            return Err("Private listener parent changed");
        }
        let directory = self
            .state
            .private_parent
            .join(format!("u-{}", binding.lease_id));
        let path = directory.join("control");
        let text = path.to_str().ok_or("Private listener path is not UTF-8")?;
        // Linux sockaddr_un path includes a terminating NUL. Reject rather than use
        // an unrelated fallback directory or an abstract/global socket namespace.
        if text.len() >= 108 {
            return Err("Existing Provider runtime path is too long for its private Unix listener");
        }
        // Every failed setup must retain any artifact whose cleanup is unresolved.
        // Obtain its storage before creating an artifact rather than after cleanup fails.
        let mut failed = self
            .state
            .failed
            .lock()
            .map_err(|_| "failed listener ownership poisoned")?;
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|_| "Cannot create exclusive private listener directory")?;
        let mut artifacts = ListenerArtifacts {
            directory: directory.clone(),
            directory_identity: None,
            socket: None,
            socket_identity_unknown: false,
            directory_removed: false,
        };
        let setup = (|| -> io::Result<UnixListener> {
            let metadata = fs::symlink_metadata(&directory)?;
            artifacts.directory_identity = Some(Identity::of(&metadata));
            if metadata.uid() != self.state.expected_uid
                || metadata.mode() & 0o777 != 0o700
                || !metadata.is_dir()
            {
                return Err(io::Error::other("New listener directory is not private"));
            }
            let listener = std::os::unix::net::UnixListener::bind(&path)?;
            artifacts.socket_identity_unknown = true;
            let socket = fs::symlink_metadata(&path)?;
            artifacts.socket = Some((path.clone(), Identity::of(&socket)));
            artifacts.socket_identity_unknown = false;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            let confirmed = fs::symlink_metadata(&path)?;
            if !socket.file_type().is_socket()
                || socket.uid() != self.state.expected_uid
                || !Identity::of(&socket).matches(&confirmed)
                || confirmed.mode() & 0o777 != 0o600
            {
                return Err(io::Error::other("Private listener socket identity changed"));
            }
            listener.set_nonblocking(true)?;
            UnixListener::from_std(listener)
        })();
        let listener = match setup {
            Ok(listener) => listener,
            Err(_) => {
                if artifacts.cleanup().is_err() {
                    failed.push(artifacts);
                }
                return Err("Private listener setup failed; retained cleanup was attempted");
            }
        };
        let mut ticket = [0; 32];
        if getrandom::fill(&mut ticket).is_err() {
            drop(listener);
            if artifacts.cleanup().is_err() {
                failed.push(artifacts);
            }
            return Err("Cannot allocate private helper ticket");
        }
        drop(failed);
        let (events, receive) = event_channel();
        let (stop, stopped) = watch::channel(false);
        let core = Arc::new(Core {
            binding: binding.clone(),
            runtime: Arc::new(runtime),
            expected_uid: self.state.expected_uid,
            events,
            stop,
            closed: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            listener: listener_slot.clone(),
            coordinator: AsyncMutex::new(OwnedTask::default()),
            cleanup: AsyncMutex::new(()),
            artifacts: Mutex::new(Some(artifacts)),
            diagnostics: Mutex::new(Vec::new()),
            owned_link: AsyncMutex::new(OwnedClientLinkOperation::default()),
            link_pending: AtomicBool::new(false),
        });
        let listener_core = Arc::downgrade(&core);
        listener_owner.task = Some(tokio::spawn(listen(listener, stopped, listener_core)));
        drop(listener_owner);
        *active = Some(core.clone());
        Ok(OpenedDriver {
            driver: Arc::new(ConcreteDriver { core }),
            listener_path: text.to_owned(),
            ticket: HandoffTicket(ticket),
            events: receive,
        })
    }
    fn cleanup_failed_open(&self) -> Work<Outcome<bool>> {
        let factory = self.clone();
        Box::pin(async move { factory.clean_failed() })
    }
}

#[derive(Default)]
struct State {
    pump: Option<Arc<HelperPump>>,
    broker: Option<Arc<HelperBroker>>,
    policy: Option<AllocatedPolicy>,
    last_revision: u64,
    release_sent: bool,
    release_accepted: bool,
    preparation_closed: bool,
}
struct Core {
    binding: LeaseBinding,
    runtime: Arc<RuntimeCoverage>,
    expected_uid: u32,
    events: mpsc::Sender<DriverEvent>,
    stop: watch::Sender<bool>,
    closed: AtomicBool,
    state: Mutex<State>,
    listener: Arc<AsyncMutex<OwnedTask>>,
    coordinator: AsyncMutex<OwnedTask>,
    cleanup: AsyncMutex<()>,
    artifacts: Mutex<Option<ListenerArtifacts>>,
    diagnostics: Mutex<Vec<&'static str>>,
    owned_link: AsyncMutex<OwnedClientLinkOperation>,
    link_pending: AtomicBool,
}
impl Core {
    fn record(&self, code: &'static str) {
        if let Ok(mut diagnostics) = self.diagnostics.lock()
            && diagnostics.len() < 8
            && !diagnostics.contains(&code)
        {
            diagnostics.push(code);
        }
    }
    fn revoke(&self) {
        self.stop.send_replace(true);
        self.runtime.revoke();
        // Loss while intent remains enabled suspends fail-closed policy. Only
        // close(), entered by explicit Stop or pre-Ready failure, requests normal
        // helper teardown; revocation is never an implicit return to plain routes.
    }
    fn snapshot(&self) -> Outcome<CoreSnapshot> {
        let state = self.state.lock().map_err(|_| "driver state poisoned")?;
        Ok((state.pump.clone(), state.broker.clone(), state.policy))
    }
    async fn request_owned_link(
        &self,
        binding: LeaseBinding,
        policy: AllocatedPolicy,
        ifindex: u32,
        name: String,
    ) -> Outcome<()> {
        let selected = self
            .state
            .lock()
            .map_err(|_| "driver state poisoned")?
            .policy;
        let mut operation = self.owned_link.lock().await;
        let allowed = !*self.stop.borrow() && self.runtime.is_ready();
        let result = operation.request(
            &self.binding,
            selected,
            binding,
            policy,
            ifindex,
            name,
            self.runtime.dns_policy_lease(),
            allowed,
        );
        self.link_pending
            .store(operation.is_pending(), Ordering::Release);
        result
    }
    async fn settle_owned_link(&self, cleanup: bool) -> Outcome<bool> {
        let (pump, broker, _) = self.snapshot()?;
        // Only the original authenticated helper's terminal receipt can release
        // a registration after an acceptance may have entered the write queue.
        let helper_dns_closed = *self.stop.borrow()
            && broker
                .as_ref()
                .is_some_and(|broker| broker.cleanup_status().borrow().dns_removed);
        let mut operation = self.owned_link.lock().await;
        let Some(pump) = pump else {
            return if operation.has_ownership() || operation.is_pending() {
                Err("Original registration reply channel is unavailable")
            } else {
                Ok(true)
            };
        };
        let result = operation
            .settle(
                cleanup,
                helper_dns_closed,
                || !*self.stop.borrow() && self.runtime.is_ready(),
                &pump,
            )
            .await;
        self.link_pending
            .store(operation.is_pending(), Ordering::Release);
        result
    }
    async fn close(&self) -> Outcome<bool> {
        let _cleanup = self.cleanup.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Ok(true);
        }
        self.revoke();
        if join_task(&self.listener).await.is_err() {
            self.record("listener_worker_failed");
        }
        let (pump, broker, policy) = self.snapshot()?;
        if let Some(broker) = &broker {
            broker
                .request_stop()
                .map_err(|_| "Helper stop remains pending")?;
        }
        if !self
            .runtime
            .close_resolver()
            .await
            .map_err(|_| "Protected resolver cleanup remains pending")?
        {
            return Ok(false);
        }
        // A helper may hold its down TUN while waiting for registration delivery.
        // Resolve that exact request before requiring complete route/TUN teardown.
        if !self.settle_owned_link(true).await? {
            return Ok(false);
        }
        if let Some(broker) = &broker {
            let receipt = *broker.cleanup_status().borrow();
            if !receipt.routes_removed || !receipt.dns_removed {
                return Ok(false);
            }
            if !self
                .runtime
                .release_after_routes()
                .await
                .map_err(|_| "Actual runtime coverage cleanup remains pending")?
            {
                return Ok(false);
            }
            if !broker
                .all_operations_released()
                .map_err(|_| "Helper descriptor ledger unavailable")?
            {
                return Ok(false);
            }
            if !broker.cleanup_status().borrow().helper_complete() {
                return Ok(false);
            }
        }
        if let (Some(pump), Some(policy)) = (&pump, policy) {
            let mut state = self.state.lock().map_err(|_| "driver state poisoned")?;
            if !state.release_sent {
                pump.enqueue_control(ControlPacket::UnderlayReleased {
                    binding: self.binding.clone(),
                    coverage_revision: state.last_revision,
                    policy,
                })
                .map_err(|_| "Final underlay release write remains pending")?;
                state.release_sent = true;
            }
            if !state.release_accepted {
                return Ok(false);
            }
        } else if pump.is_some()
            && !self
                .state
                .lock()
                .map_err(|_| "driver state poisoned")?
                .preparation_closed
        {
            // A connected helper may still be reserving a policy. Its EOF cannot
            // establish that no allocation was made; wait for actual status/offer.
            return Ok(false);
        }
        if let Some(pump) = pump {
            pump.request_close();
            if pump.join().await.is_err() {
                self.record("helper_pump_failed_after_release");
            }
            if join_task(&self.coordinator).await.is_err() {
                self.record("helper_coordinator_failed");
            }
        }
        let mut artifacts = self
            .artifacts
            .lock()
            .map_err(|_| "listener artifact ownership poisoned")?;
        if let Some(owner) = artifacts.as_mut() {
            if !owner
                .cleanup()
                .map_err(|_| "Exact private listener cleanup remains pending")?
            {
                return Ok(false);
            }
            artifacts.take();
        }
        self.closed.store(true, Ordering::Release);
        Ok(true)
    }
}
struct ConcreteDriver {
    core: Arc<Core>,
}
impl Driver for ConcreteDriver {
    fn accept_helper(&self, stream: UnixStream, accepted: Accepted) -> Outcome<()> {
        if accepted.binding != self.core.binding || *self.core.stop.borrow() {
            return Err("Helper attachment changed or stopped");
        }
        let mut state = self
            .core
            .state
            .lock()
            .map_err(|_| "driver state poisoned")?;
        if state.pump.is_some() {
            return Err("Original helper is already attached");
        }
        let mut coordinator_owner = self
            .core
            .coordinator
            .try_lock()
            .map_err(|_| "new coordinator join owner unavailable")?;
        let (pump, receiver) = HelperPump::start(stream);
        state.pump = Some(pump.clone());
        let coordinator_core = Arc::downgrade(&self.core);
        let task = tokio::spawn(coordinate(coordinator_core, pump.clone(), receiver));
        coordinator_owner.task = Some(task);
        pump.enqueue_control(ControlPacket::Accepted(accepted))
            .map_err(|_| "Helper acceptance write remains pending")
    }
    fn protect(&self, binding: LeaseBinding, policy: AllocatedPolicy) -> Work<Outcome<()>> {
        let core = self.core.clone();
        Box::pin(async move {
            if binding != core.binding || *core.stop.borrow() {
                return Err("Underlay protection binding changed or stopped");
            }
            let (_, broker, selected) = core.snapshot()?;
            if selected != Some(policy) {
                return Err("Original helper policy offer changed");
            }
            core.runtime
                .prepare(broker.ok_or("Original helper broker unavailable")?)
                .await
                .map_err(|_| "Actual underlay protection failed; original owner retained")
        })
    }
    fn coverage_is_ready(&self) -> bool {
        !*self.core.stop.borrow() && self.core.runtime.is_ready()
    }
    fn revoke_admission(&self) {
        self.core.revoke();
    }
    fn send_control(&self, packet: ControlPacket) -> Outcome<()> {
        let mut state = self
            .core
            .state
            .lock()
            .map_err(|_| "driver state poisoned")?;
        let revision = match &packet {
            ControlPacket::UnderlayReady {
                binding,
                coverage_revision,
                policy,
            }
            | ControlPacket::UnderlayRevoked {
                binding,
                coverage_revision,
                policy,
            } => {
                if binding != &self.core.binding
                    || Some(*policy) != state.policy
                    || *coverage_revision <= state.last_revision
                {
                    return Err("Underlay control binding/revision changed");
                }
                if matches!(&packet, ControlPacket::UnderlayReady { .. })
                    && (*self.core.stop.borrow() || !self.core.runtime.is_ready())
                {
                    return Err("Actual DNS or underlay coverage is no longer ready");
                }
                *coverage_revision
            }
            _ => return Err("Unexpected actor control packet"),
        };
        state
            .pump
            .as_ref()
            .ok_or("Original helper pump unavailable")?
            .enqueue_control(packet)
            .map_err(|_| "Underlay control write remains pending")?;
        state.last_revision = revision;
        Ok(())
    }
    fn cleanup(&self) -> Work<Outcome<bool>> {
        let core = self.core.clone();
        Box::pin(async move {
            let result = core.close().await;
            if result.is_err() {
                core.record("underlay_cleanup_pending");
            }
            result
        })
    }
    fn diagnostics(&self) -> Vec<&'static str> {
        self.core
            .diagnostics
            .lock()
            .map(|diagnostics| diagnostics.clone())
            .unwrap_or_else(|_| vec!["driver_diagnostics_unavailable"])
    }
}

async fn listen(
    listener: UnixListener,
    mut stopped: watch::Receiver<bool>,
    core: Weak<Core>,
) -> Outcome<()> {
    loop {
        if *stopped.borrow() {
            return Ok(());
        }
        let accepted = tokio::select! {
            biased;
            result = stopped.changed() => { if result.is_err() || *stopped.borrow() { return Ok(()); } else { continue; } }
            result = listener.accept() => result.map_err(|_| "Private listener accept failed")?,
        };
        let (stream, _) = accepted;
        let hello = tokio::select! {
            biased;
            result = stopped.changed() => { let _ = result; return Ok(()); }
            result = tokio::time::timeout(Duration::from_secs(5), read_initial_hello(&stream)) => match result {
                Ok(Ok(hello)) => hello,
                _ => continue,
            },
        };
        let Some(core) = core.upgrade() else {
            return Ok(());
        };
        if core
            .events
            .try_send(DriverEvent::Attachment { stream, hello })
            .is_err()
        {
            core.revoke();
            return Err("Private listener event queue is unavailable");
        }
    }
}

async fn coordinate(
    core: Weak<Core>,
    pump: Arc<HelperPump>,
    mut incoming: mpsc::Receiver<ControlPacket>,
) -> Outcome<()> {
    let mut lost = pump.lost();
    loop {
        let registration_pending = core
            .upgrade()
            .is_some_and(|core| core.link_pending.load(Ordering::Acquire));
        let packet = tokio::select! {
            biased;
            result = lost.changed() => {
                if result.is_err() || *lost.borrow() {
                    if let Some(core) = core.upgrade() {
                        let accepted = core.state.lock().map(|state| state.release_accepted || state.preparation_closed).unwrap_or(false);
                        if accepted { return Ok(()); }
                        core.revoke(); let _ = core.events.try_send(DriverEvent::Revoked);
                    }
                    return Err("Original helper transport closed before final receipt");
                }
                continue;
            }
            settled = async {
                let Some(owner) = core.upgrade() else { return Ok(true); };
                let result = owner.settle_owned_link(false).await;
                if !matches!(result, Ok(true)) { tokio::time::sleep(Duration::from_millis(100)).await; }
                result
            }, if registration_pending => {
                if let Err(error) = settled
                    && let Some(owner) = core.upgrade() {
                    owner.record(error);
                    let first = !*owner.stop.borrow();
                    owner.revoke();
                    if first { let _ = owner.events.try_send(DriverEvent::Revoked); }
                }
                continue;
            }
            packet = incoming.recv() => match packet { Some(packet) => packet, None => {
                if let Some(core) = core.upgrade() {
                    if core.state.lock().map(|state| state.release_accepted || state.preparation_closed).unwrap_or(false) { return Ok(()); }
                    core.revoke();
                }
                return Err("Helper packet receiver closed before final receipt");
            } },
        };
        let Some(core) = core.upgrade() else {
            return Ok(());
        };
        if let ControlPacket::OwnedClientLink {
            binding,
            policy,
            ifindex,
            name,
        } = packet
        {
            if let Err(error) = core
                .request_owned_link(binding, policy, ifindex, name)
                .await
            {
                core.record(error);
                let first = !*core.stop.borrow();
                core.revoke();
                if first {
                    let _ = core.events.try_send(DriverEvent::Revoked);
                }
            }
            continue;
        }
        let result = (|| -> Outcome<()> {
            match packet {
                ControlPacket::PolicyOffer { binding, policy } => {
                    if binding != core.binding {
                        return Err("Helper policy binding changed");
                    }
                    let mut state = core.state.lock().map_err(|_| "driver state poisoned")?;
                    if state.preparation_closed {
                        return Err("Policy offer follows terminal preparation closure");
                    }
                    if let Some(original) = state.policy {
                        return if original == policy {
                            Ok(())
                        } else {
                            Err("Helper allocation changed")
                        };
                    }
                    let broker = Arc::new(
                        HelperBroker::new(binding.clone(), policy, core.expected_uid, pump.clone())
                            .map_err(|_| "Invalid actual helper allocation")?,
                    );
                    state.policy = Some(policy);
                    state.broker = Some(broker.clone());
                    if !*core.stop.borrow() {
                        core.events
                            .try_send(DriverEvent::PolicyOffer { binding, policy })
                            .map_err(|_| "Policy offer event queue unavailable")?;
                    }
                    Ok(())
                }
                ControlPacket::PreparationClosed { binding } => {
                    let mut state = core.state.lock().map_err(|_| "driver state poisoned")?;
                    if binding != core.binding
                        || state.policy.is_some()
                        || state.broker.is_some()
                        || state.release_sent
                    {
                        return Err("Preparation closure cannot replace an offered policy");
                    }
                    state.preparation_closed = true;
                    drop(state);
                    if !*core.stop.borrow() {
                        core.revoke();
                        let _ = core.events.try_send(DriverEvent::Revoked);
                    }
                    Ok(())
                }
                ControlPacket::Rejected { .. } => {
                    core.record("helper_rejected_operation");
                    core.revoke();
                    let _ = core.events.try_send(DriverEvent::Revoked);
                    // Keep reading: a real PreparationClosed/cleanup receipt may
                    // follow this rejection on the same retained helper channel.
                    Ok(())
                }
                ControlPacket::UnderlayReleaseAccepted {
                    binding,
                    policy,
                    coverage_revision,
                } => {
                    let mut state = core.state.lock().map_err(|_| "driver state poisoned")?;
                    if !state.release_sent
                        || binding != core.binding
                        || state.policy != Some(policy)
                        || state.last_revision != coverage_revision
                    {
                        return Err("Final helper release receipt changed");
                    }
                    state.release_accepted = true;
                    Ok(())
                }
                packet @ ControlPacket::HelperHealthLost { .. } => {
                    let broker = core
                        .state
                        .lock()
                        .map_err(|_| "driver state poisoned")?
                        .broker
                        .clone()
                        .ok_or("Helper health event precedes allocator offer")?;
                    broker
                        .observe(packet)
                        .map_err(|_| "Helper health event binding changed")?;
                    core.revoke();
                    core.events
                        .try_send(DriverEvent::Revoked)
                        .map_err(|_| "Helper health event queue unavailable")
                }
                packet @ (ControlPacket::DescriptorStatus { .. }
                | ControlPacket::CleanupStatus { .. }) => {
                    let broker = core
                        .state
                        .lock()
                        .map_err(|_| "driver state poisoned")?
                        .broker
                        .clone()
                        .ok_or("Helper status precedes allocator offer")?;
                    broker
                        .observe(packet)
                        .map_err(|_| "Helper descriptor/cleanup receipt changed")
                }
                _ => Err("Unexpected authenticated helper packet"),
            }
        })();
        if let Err(error) = result {
            core.revoke();
            let _ = core.events.try_send(DriverEvent::Revoked);
            return Err(error);
        }
    }
}
#[derive(Default)]
struct OwnedTask {
    task: Option<JoinHandle<Outcome<()>>>,
    result: Option<Outcome<()>>,
}
async fn join_task(owner: &AsyncMutex<OwnedTask>) -> Outcome<()> {
    let mut owner = owner.lock().await;
    if let Some(task) = owner.task.as_mut() {
        let result = task.await.unwrap_or(Err("Retained driver worker failed"));
        owner.task = None;
        owner.result = Some(result);
    }
    owner.result.unwrap_or(Ok(()))
}

#[cfg(test)]
#[path = "provider_driver_tests.rs"]
mod tests;
