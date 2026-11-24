//! Staged foreground pending-request actor using the unprivileged helper frontend.
//! This replaces the direct-TUN host.rs variant in the GUI; do not instantiate both.
#[path = "helper_host_recovery.rs"]
mod recovery;
use crate::helper_client::{
    HelperExitControl, HelperExitOutcome, HelperExitOwner, HelperExitPhase, HelperExitRequest,
};
use centeral_sdk::vpn::{ExitDestinationPolicy, ExitNodeGrant, PROTOCOL};
use centeral_sdk::{
    Client,
    protocol::{Event, SessionPeerRecord, SessionRecord, SessionStatus, SessionTransport},
};
pub use recovery::{
    HostRecoveryDebt, HostRecoveryInspection, HostRecoveryOutcome, HostRecoveryOwner,
    OriginalProviderClosure, inspect_host_recovery, start_host_recovery,
};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
type Result<T> = std::result::Result<T, String>;
static HOST_OWNED: AtomicBool = AtomicBool::new(false);
struct OwnerGuard;
impl Drop for OwnerGuard {
    fn drop(&mut self) {
        HOST_OWNED.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug)]
pub struct PendingRequest {
    pub session_id: String,
    pub peer: SessionPeerRecord,
}
#[derive(Clone, Debug)]
pub struct Approval {
    pub request: PendingRequest,
    pub access: ExitDestinationPolicy,
    pub expires_at_unix_seconds: u64,
    /// Explicit per-request consent to the displayed exit-provided DNS endpoints.
    pub dns_service: Option<centeral_sdk::vpn::DnsServiceCapability>,
}
#[derive(Clone)]
pub struct HostConfiguration {
    pub audit_directory: PathBuf,
    pub mtu: u16,
    pub dns: Vec<IpAddr>,
    /// Opt in only with an explicitly configured root-owned ULA pool.
    pub enable_ipv6: bool,
    /// Derived from the retained OS DNS policy; does not itself approve a peer.
    pub dns_service: Option<centeral_sdk::vpn::DnsServiceCapability>,
}
impl HostConfiguration {
    fn helper_request(
        &self,
        client: Arc<Client>,
        owner_account: String,
        session: SessionRecord,
        peer: SessionPeerRecord,
        grant: ExitNodeGrant,
        audit_directory: PathBuf,
    ) -> HelperExitRequest {
        HelperExitRequest {
            client,
            owner_account,
            session,
            peer,
            grant,
            mtu: self.mtu,
            dns: self.dns.clone(),
            enable_ipv6: self.enable_ipv6,
            audit_directory,
        }
    }
}

#[derive(Clone, Debug)]
pub enum HostPhase {
    Listening,
    Session(HelperExitPhase),
    Blocked(String),
    Stopped,
}
#[derive(Clone, Debug)]
pub struct HostState {
    pub phase: HostPhase,
    pub pending: Vec<PendingRequest>,
    pub last_outcome: Option<HelperExitOutcome>,
}
struct Context {
    client: Arc<Client>,
    account: String,
    device: String,
    config: HostConfiguration,
}
#[derive(Clone)]
struct ActiveControl {
    session_id: String,
    control: HelperExitControl,
}
enum Command {
    Approve(Approval, oneshot::Sender<Result<()>>),
    Reject(PendingRequest, oneshot::Sender<Result<()>>),
    WaitClosed(String, oneshot::Sender<Result<Option<HelperExitOutcome>>>),
}
/// Cloneable controls hold no JoinHandle and never keep a mutex locked across an await.
#[derive(Clone)]
pub struct HostControls {
    commands: mpsc::Sender<Command>,
    shutdown: watch::Sender<bool>,
    state: watch::Receiver<HostState>,
    active: Arc<Mutex<Option<ActiveControl>>>,
}
impl HostControls {
    pub fn subscribe(&self) -> watch::Receiver<HostState> {
        self.state.clone()
    }
    pub async fn approve(&self, approval: Approval) -> Result<()> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::Approve(approval, reply))
            .await
            .map_err(|_| "VPN host owner stopped")?;
        response
            .await
            .map_err(|_| "VPN approval outcome unavailable")?
    }
    /// Explicit Decline: only the original Provider's pending session is rejected; no helper starts.
    pub async fn reject(&self, request: PendingRequest) -> Result<()> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::Reject(request, reply))
            .await
            .map_err(|_| "VPN host owner stopped")?;
        response
            .await
            .map_err(|_| "VPN rejection outcome unavailable")?
    }
    pub async fn stop_session(&self) -> Result<Option<HelperExitOutcome>> {
        let active = self
            .active
            .lock()
            .map_err(|_| "VPN control ownership unavailable")?
            .clone();
        let Some(active) = active else {
            return Ok(None);
        };
        active.control.request_stop();
        let (reply, response) = oneshot::channel();
        self.commands
            .send(Command::WaitClosed(active.session_id, reply))
            .await
            .map_err(|_| "VPN host owner stopped")?;
        response
            .await
            .map_err(|_| "VPN closure outcome unavailable")?
    }
    pub fn retry_cleanup(&self) -> Result<()> {
        let active = self
            .active
            .lock()
            .map_err(|_| "VPN control ownership unavailable")?
            .clone();
        active
            .ok_or("No live helper cleanup owner remains")?
            .control
            .request_retry_cleanup()
    }
    pub fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
        if let Ok(active) = self.active.lock()
            && let Some(active) = active.as_ref()
        {
            active.control.request_stop();
        }
    }
}
#[must_use = "retain the owner and await shutdown before replacing the account/Provider"]
pub struct HelperHostController {
    controls: HostControls,
    task: Option<JoinHandle<Result<()>>>,
    completion: Option<Result<()>>,
}
impl HelperHostController {
    pub async fn start(client: Client, account: String, config: HostConfiguration) -> Result<Self> {
        if HOST_OWNED
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("A VPN host actor is already owned by this process".into());
        }
        let guard = OwnerGuard;
        if !matches!(
            client.app_id(),
            "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
        ) || !config.audit_directory.is_absolute()
            || !config.audit_directory.is_dir()
        {
            return Err("Invalid foreground VPN host context".into());
        }
        let client = Arc::new(
            client
                .pin_provider_generation()
                .await
                .map_err(|e| e.to_string())?,
        );
        let devices = client.devices().await.map_err(|e| e.to_string())?;
        let current = devices
            .iter()
            .filter(|device| device.current && !device.revoked)
            .collect::<Vec<_>>();
        let [device] = current.as_slice() else {
            return Err("Original VPN host device is unavailable".into());
        };
        let context = Context {
            client,
            account,
            device: device.id.clone(),
            config,
        };
        context.check_owner().await?;
        context
            .client
            .register_app("Centeral Network", vec![PROTOCOL.into()])
            .await
            .map_err(|e| e.to_string())?;
        let blocker = unresolved(&context.config.audit_directory)?;
        let (published, state) = watch::channel(HostState {
            phase: blocker.map_or(HostPhase::Listening, HostPhase::Blocked),
            pending: vec![],
            last_outcome: None,
        });
        let (commands, receiver) = mpsc::channel(8);
        let (shutdown, stopped) = watch::channel(false);
        let active = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&active);
        let controls = HostControls {
            commands,
            shutdown,
            state,
            active,
        };
        let task = tokio::spawn(async move {
            let _guard = guard;
            actor(context, receiver, stopped, published, shared).await
        });
        Ok(Self {
            controls,
            task: Some(task),
            completion: None,
        })
    }
    pub fn controls(&self) -> HostControls {
        self.controls.clone()
    }
    pub async fn shutdown(&mut self) -> Result<()> {
        self.controls.request_shutdown();
        if let Some(task) = self.task.as_mut() {
            let result = task
                .await
                .map_err(|_| "VPN host actor did not close normally".to_owned())
                .and_then(|r| r);
            self.task.take();
            self.completion = Some(result);
        }
        self.completion
            .clone()
            .unwrap_or_else(|| Err("VPN host has no join observation".into()))
    }
    pub fn is_quiescent(&self) -> bool {
        self.task.is_none() && matches!(&self.completion, Some(Ok(())))
    }
    pub fn shutdown_error(&self) -> Option<&str> {
        self.completion
            .as_ref()
            .and_then(|r| r.as_ref().err().map(String::as_str))
    }
}
impl Drop for HelperHostController {
    fn drop(&mut self) {
        self.controls.request_shutdown();
    }
}

struct Running {
    owner: HelperExitOwner,
    control: ActiveControl,
    progress: watch::Receiver<HelperExitPhase>,
}
struct Listener {
    sequence: u64,
    peer_cursor: usize,
    candidates: BTreeMap<String, SessionRecord>,
}
impl Context {
    async fn check_owner(&self) -> Result<()> {
        let (account, _) = self.client.identity().await.map_err(|e| e.to_string())?;
        if account != self.account {
            return Err("The pinned VPN host account changed".into());
        }
        Ok(())
    }
    async fn verify_request(
        &self,
        request: &PendingRequest,
        listener: &Listener,
    ) -> Result<SessionRecord> {
        let session = listener
            .candidates
            .get(&request.session_id)
            .ok_or("VPN request is no longer pending")?
            .clone();
        self.check_owner().await?;
        let peer = self
            .client
            .session_peer(&session.id)
            .await
            .map_err(|e| e.to_string())?;
        if peer != request.peer || peer.initiated_by_local || peer.session_id != session.id {
            return Err("VPN request peer changed; review the new request".into());
        }
        Ok(session)
    }
    async fn approve(
        &self,
        approval: Approval,
        listener: &Listener,
        stopped: &watch::Receiver<bool>,
    ) -> Result<Running> {
        if *stopped.borrow() {
            return Err("VPN host is shutting down".into());
        }
        if let Some(reason) = unresolved(&self.config.audit_directory)? {
            return Err(reason);
        }
        let session = self.verify_request(&approval.request, listener).await?;
        if *stopped.borrow() {
            return Err("VPN approval cancelled before helper launch".into());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "Clock precedes epoch")?
            .as_secs();
        if approval.expires_at_unix_seconds <= now {
            return Err("VPN approval has expired".into());
        }
        if approval.dns_service != self.config.dns_service {
            return Err("DNS approval no longer matches this host configuration".into());
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| "Cannot allocate VPN grant identity")?;
        let grant_id: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let directory = self.config.audit_directory.join(&grant_id);
        std::fs::create_dir(&directory).map_err(|e| e.to_string())?;
        let grant = ExitNodeGrant {
            grant_id,
            account_public_key: approval.request.peer.account_public_key.clone(),
            device_id: approval.request.peer.device_id.clone(),
            expires_at_unix_seconds: approval.expires_at_unix_seconds,
            destination_policy: approval.access,
            dns_service: approval.dns_service.clone(),
        };
        let request = self.config.helper_request(
            Arc::clone(&self.client),
            self.account.clone(),
            session,
            approval.request.peer,
            grant,
            directory.clone(),
        );
        let owner = match HelperExitOwner::spawn(request) {
            Ok(owner) => owner,
            Err(error) => {
                // No owner/task/helper was spawned on Err. Remove only this still-empty directory.
                let _ = std::fs::remove_dir(&directory);
                return Err(error);
            }
        };
        let handle = owner.control_handle();
        if *stopped.borrow() {
            handle.request_stop();
        }
        Ok(Running {
            progress: handle.subscribe(),
            control: ActiveControl {
                session_id: approval.request.session_id,
                control: handle,
            },
            owner,
        })
    }
}
fn accepting_requests(phase: &HostPhase, closing: bool, running: bool) -> bool {
    matches!(phase, HostPhase::Listening) && !closing && !running
}
async fn publish_availability(context: &Context, accepting: bool) {
    // Advisory reporting must not take ownership of helper cleanup or prevent it.
    // The timestamped lease expires even if this IPC response is lost.
    let _ = tokio::time::timeout(
        Duration::from_millis(600),
        context
            .client
            .set_vpn_host_availability(&context.account, &context.device, accepting),
    )
    .await;
}
async fn actor(
    context: Context,
    mut commands: mpsc::Receiver<Command>,
    mut stopped: watch::Receiver<bool>,
    published: watch::Sender<HostState>,
    shared: Arc<Mutex<Option<ActiveControl>>>,
) -> Result<()> {
    let mut listener = Listener {
        sequence: 0,
        peer_cursor: 0,
        candidates: BTreeMap::new(),
    };
    let mut running: Option<Running> = None;
    let mut waiters = Vec::<oneshot::Sender<Result<Option<HelperExitOutcome>>>>::new();
    let mut closing = false;
    let mut commands_closed = false;
    let mut terminal_error = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *stopped.borrow() {
            closing = true;
        }
        let accepting = accepting_requests(&published.borrow().phase, closing, running.is_some());
        publish_availability(&context, accepting).await;
        if *stopped.borrow() {
            closing = true;
        }
        if closing {
            publish_availability(&context, false).await;
            if let Some(run) = running.as_ref() {
                run.control.control.request_stop();
            } else {
                break;
            }
        }
        // Joining is cancellation-safe: helper owner retains its actual task whenever another
        // select branch wins. UI controls remain independently usable during CleanupPending.
        enum Action {
            Joined(Result<HelperExitOutcome>),
            Command(Option<Command>),
            Tick,
            Shutdown,
        }
        let action = tokio::select! {
            outcome = async { match running.as_mut() { Some(run) => run.owner.join().await, None => std::future::pending().await } } => Action::Joined(outcome),
            command = commands.recv(), if !commands_closed => Action::Command(command),
            _ = stopped.changed(), if !closing => Action::Shutdown,
            _ = tick.tick() => Action::Tick,
        };
        match action {
            Action::Shutdown => {
                closing = true;
            }
            Action::Command(None) => {
                commands_closed = true;
                closing = true;
            }
            Action::Joined(result) => {
                running.take();
                *shared
                    .lock()
                    .map_err(|_| "VPN control ownership unavailable")? = None;
                for waiter in waiters.drain(..) {
                    let _ = waiter.send(result.clone().map(Some));
                }
                match result {
                    Ok(outcome) => {
                        let clean = outcome.clean();
                        published.send_modify(|s| {
                            s.last_outcome = Some(outcome);
                            s.phase = if clean {
                                HostPhase::Listening
                            } else {
                                HostPhase::Blocked(
                                    "Helper or original session cleanup remains unconfirmed".into(),
                                )
                            };
                        });
                        if !clean {
                            terminal_error = Some(
                                "Helper or original session cleanup remains unconfirmed".into(),
                            );
                        }
                    }
                    Err(error) => {
                        terminal_error = Some(error.clone());
                        published.send_modify(|s| s.phase = HostPhase::Blocked(error));
                    }
                }
            }
            Action::Command(Some(Command::Approve(approval, reply))) => {
                publish_availability(&context, false).await;
                let result = if closing || running.is_some() {
                    Err("VPN host is closing or already has one active lease".into())
                } else {
                    context.approve(approval, &listener, &stopped).await
                };
                let result = result.map(|run| {
                    let id = run.control.session_id.clone();
                    *shared.lock().expect("owned short control mutex") = Some(run.control.clone());
                    if *stopped.borrow() {
                        run.control.control.request_stop();
                    }
                    listener.candidates.remove(&id);
                    published.send_modify(|s| {
                        s.pending.retain(|p| p.session_id != id);
                        s.phase = HostPhase::Session(run.progress.borrow().clone());
                    });
                    running = Some(run);
                });
                let _ = reply.send(result);
            }
            Action::Command(Some(Command::Reject(request, reply))) => {
                let result = async {
                    if closing || *stopped.borrow() {
                        return Err("VPN host is shutting down".into());
                    }
                    let session = context.verify_request(&request, &listener).await?;
                    if *stopped.borrow() {
                        return Err("VPN decline cancelled before dispatch".into());
                    }
                    // Provider only permits Requested->Rejected; stale Open/Closed states fail.
                    // Await this exact dispatch response; no cancellation/replay of an uncertain reject.
                    context
                        .client
                        .reject_session(&session.id)
                        .await
                        .map_err(|e| e.to_string())?;
                    listener.candidates.remove(&session.id);
                    published.send_modify(|s| s.pending.retain(|p| p.session_id != session.id));
                    Ok(())
                }
                .await;
                let _ = reply.send(result);
            }
            Action::Command(Some(Command::WaitClosed(session, reply))) => {
                if running
                    .as_ref()
                    .is_some_and(|run| run.control.session_id == session)
                {
                    waiters.push(reply);
                } else {
                    let outcome = published
                        .borrow()
                        .last_outcome
                        .clone()
                        .filter(|outcome| outcome.session_id == session);
                    let _ = reply.send(
                        outcome
                            .map(Some)
                            .ok_or_else(|| "Exact VPN closure is no longer owned".into()),
                    );
                }
            }
            Action::Tick => {
                if let Some(run) = running.as_ref() {
                    published.send_modify(|s| {
                        s.phase = HostPhase::Session(run.progress.borrow().clone())
                    });
                    continue;
                }
                let refreshed = tokio::time::timeout(
                    Duration::from_secs(5),
                    refresh(&context, &mut listener, &published),
                )
                .await;
                if !matches!(refreshed, Ok(Ok(()))) {
                    terminal_error = Some(
                        "Original Provider pending-request refresh failed or timed out".into(),
                    );
                    closing = true;
                }
            }
        }
    }
    if let Some(error) = terminal_error {
        published.send_modify(|s| s.phase = HostPhase::Blocked(error.clone()));
        return Err(error);
    }
    if let Some(reason) = unresolved(&context.config.audit_directory)? {
        published.send_modify(|s| s.phase = HostPhase::Blocked(reason.clone()));
        return Err(reason);
    }
    published.send_modify(|s| {
        s.phase = HostPhase::Stopped;
        s.pending.clear();
    });
    Ok(())
}
async fn refresh(
    context: &Context,
    listener: &mut Listener,
    published: &watch::Sender<HostState>,
) -> Result<()> {
    context.check_owner().await?;
    for record in context
        .client
        .poll_events(listener.sequence, 256)
        .await
        .map_err(|e| e.to_string())?
    {
        if record.sequence <= listener.sequence {
            return Err("VPN event sequence did not advance".into());
        }
        listener.sequence = record.sequence;
        if let Event::SessionRequested(session) | Event::SessionChanged(session) = record.event
            && session.owner_app == context.client.app_id()
            && session.protocol == PROTOCOL
            && session.transport == SessionTransport::Datagram
        {
            if session.status == SessionStatus::Requested {
                if listener.candidates.len() < 64 || listener.candidates.contains_key(&session.id) {
                    listener.candidates.insert(session.id.clone(), session);
                }
            } else {
                listener.candidates.remove(&session.id);
            }
        }
    }
    let selected: Vec<_> = listener
        .candidates
        .values()
        .cycle()
        .skip(listener.peer_cursor % listener.candidates.len().max(1))
        .take(listener.candidates.len().min(4))
        .cloned()
        .collect();
    listener.peer_cursor = listener.peer_cursor.wrapping_add(selected.len());
    let mut pending: Vec<_> = published
        .borrow()
        .pending
        .iter()
        .filter(|p| listener.candidates.contains_key(&p.session_id))
        .cloned()
        .collect();
    for session in selected {
        pending.retain(|p| p.session_id != session.id);
        if let Ok(peer) = context.client.session_peer(&session.id).await
            && peer.session_id == session.id
            && !peer.initiated_by_local
        {
            pending.push(PendingRequest {
                session_id: session.id,
                peer,
            });
        }
    }
    published.send_modify(|s| s.pending = pending);
    Ok(())
}
fn unresolved(directory: &Path) -> Result<Option<String>> {
    Ok(inspect_host_recovery(directory, None)?.blocker_message())
}

#[cfg(test)]
#[path = "host-lifecycle-tests.rs"]
mod lifecycle_tests;
