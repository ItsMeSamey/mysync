//! Private Provider ownership actor. Integrators must supply the actual Swarm driver.
//! This module never constructs a standalone runtime or accepts caller-created readiness.
#![forbid(unsafe_code)]
use super::underlay_api::*;
use super::underlay_wire::*;
use centeral_sdk::vpn::ClientConfiguration;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::UnixStream,
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::Instant,
};

pub(crate) type Work<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
pub(crate) type Outcome<T> = Result<T, &'static str>;
const MAX_OPERATIONS: usize = 64;
const EVENT_CAPACITY: usize = 32;

/// Constructed only by authenticated service dispatch. Desktop app_id is an
/// ownership label inside the OS-user boundary; Android dispatch must verify Binder package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Caller {
    pub os_uid: u32,
    pub app_id: String,
}

pub(crate) trait Authority: Send + Sync {
    /// Re-read the original account and actual open SessionRecord/SessionPeerRecord.
    /// Require owner app, authenticated actual peer, VPN protocol/transport, selected
    /// access, and digest of negotiated config. Never derive identity from the request.
    /// Subscribe while holding the same service-state lock as validation. This
    /// retained watch becomes true on account/session/peer/config/ACL invalidation;
    /// dropping its sender also revokes the lease. Revalidation returns a fresh watch.
    fn validate(
        &self,
        caller: Caller,
        intent: PrepareUnderlay,
    ) -> Work<Outcome<watch::Receiver<bool>>>;
    /// Require actual original sessions terminal before removing negotiation
    /// proof and generation guards; a still-open session is not retired.
    fn retire_closed_sessions(&self, caller: Caller, sessions: Vec<String>) -> Work<Outcome<()>>;
}

/// Trusted adapter boundary, not an SDK API. Each method owns its operation until
/// completion. All original FDs, resolver tasks and partial helper writes stay here.
pub(crate) trait Driver: Send + Sync {
    /// The actor already verified SO_PEERCRED and consumed its one-use ticket.
    /// Retain stream and start owned reader/writer tasks; send Accepted exactly once.
    fn accept_helper(&self, stream: UnixStream, accepted: Accepted) -> Outcome<()>;
    /// Pin this authenticated root helper allocation; never replace it later.
    fn protect(&self, binding: LeaseBinding, policy: AllocatedPolicy) -> Work<Outcome<()>>;
    /// Must inspect actual retained UnderlayCoverageLease::is_ready(), its revoke
    /// watch, protected resolver and each original socket's independent mark readback.
    fn coverage_is_ready(&self) -> bool;
    /// Revoke new publication/admission synchronously even while protect is pending.
    fn revoke_admission(&self);
    /// Queue on the owned control writer; failed/uncertain sends retain the writer.
    fn send_control(&self, packet: ControlPacket) -> Outcome<()>;
    /// Remove/verify owned routes and DNS, join resolver work, restore exact marks,
    /// then release actual coverage lease. false/error retains ALL unresolved owners.
    /// EOF is not a cleanup receipt. This method is retried on the SAME driver.
    fn cleanup(&self) -> Work<Outcome<bool>>;
    /// Historical worker failure is separate from actual retained cleanup debt.
    /// Return stable non-secret codes; resources may be Closed with diagnostics.
    fn diagnostics(&self) -> Vec<&'static str> {
        vec![]
    }
}

pub(crate) enum DriverEvent {
    /// Listener accepts and bounds Hello before publishing; the stream is the
    /// actual post-exec accepted socket. The listener never trusts claimed PIDs.
    Attachment {
        stream: UnixStream,
        hello: Hello,
    },
    /// Emitted only by the owned reader of the accepted authenticated helper stream.
    PolicyOffer {
        binding: LeaseBinding,
        policy: AllocatedPolicy,
    },
    Revoked,
}
pub(crate) struct OpenedDriver {
    pub driver: Arc<dyn Driver>,
    pub listener_path: String,
    pub ticket: HandoffTicket,
    pub events: mpsc::Receiver<DriverEvent>,
}
pub(crate) trait DriverFactory: Send + Sync {
    /// Reserve the actual shared Swarm, bind a private 0700 directory/0600 Unix
    /// listener, and generate a fresh OS-random ticket and lease ID. No marks/routes.
    /// Failed construction must retain/close its own partial resources before error.
    fn open(
        &self,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
    ) -> Outcome<OpenedDriver>;
    fn fresh_lease_id(&self) -> String;
    /// Failed listener construction may retain owned filesystem cleanup debt.
    /// false/error keeps that factory and the Provider shutdown barrier alive.
    fn cleanup_failed_open(&self) -> Work<Outcome<bool>>;
}

struct Lease {
    caller: Caller,
    intent: PrepareUnderlay,
    expires: Instant,
    prepared: PreparedUnderlay,
    driver: Arc<dyn Driver>,
    helper_pid: Mutex<Option<u32>>,
    admission: Mutex<()>,
    stop: watch::Sender<bool>,
    status: watch::Sender<UnderlayStatus>,
    authority_revoked: watch::Receiver<bool>,
    join: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    join_error: Mutex<Option<&'static str>>,
}
impl Lease {
    fn suspend(&self) {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.status.borrow().phase == UnderlayPhase::Closed {
            return;
        }
        self.driver.revoke_admission();
        self.status.send_modify(|status| {
            if status.phase != UnderlayPhase::Closed {
                status.phase = UnderlayPhase::Suspended;
                status.cleanup_pending = true;
            }
        });
    }
    fn request_stop(&self) {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.status.borrow().phase == UnderlayPhase::Closed {
            return;
        }
        self.driver.revoke_admission();
        self.stop.send_replace(true);
        self.status.send_modify(|status| {
            if status.phase != UnderlayPhase::Closed {
                status.phase = UnderlayPhase::Revoked;
                status.cleanup_pending = true;
            }
        });
    }
    async fn join(&self) -> Outcome<()> {
        let mut handle = self.join.lock().await;
        if let Some(task) = handle.as_mut() {
            // Await by reference; cancellation leaves this exact task owned here.
            let result = task.await;
            *handle = None;
            if result.is_err() {
                *self.join_error.lock().map_err(|_| "join result poisoned")? =
                    Some("underlay actor failed; ownership unresolved");
            }
        }
        match *self.join_error.lock().map_err(|_| "join result poisoned")? {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
struct Ledger {
    stopping: bool,
    leases: Vec<Arc<Lease>>,
    next_epoch: u64,
    retired: Vec<(Caller, String, u64)>,
}

/// Retain one owner in CenteralService and ServiceRuntimeTasks for each actual Swarm.
/// Closed records are retired only by an explicit caller namespace high-water mark.
/// The watermark outlives all removed operations; no silent eviction permits replay.
pub(crate) struct ProviderUnderlay {
    instance: String,
    generation: u64,
    account_id: String,
    provider_uid: u32,
    provider_pid: u32,
    authority: Arc<dyn Authority>,
    factory: Arc<dyn DriverFactory>,
    ledger: Mutex<Ledger>,
}
impl ProviderUnderlay {
    pub fn new(
        instance: String,
        generation: u64,
        account_id: String,
        provider_uid: u32,
        provider_pid: u32,
        authority: Arc<dyn Authority>,
        factory: Arc<dyn DriverFactory>,
    ) -> Outcome<Self> {
        if instance.is_empty() || generation == 0 || provider_uid == 0 || provider_pid == 0 {
            return Err("invalid Provider identity");
        }
        Ok(Self {
            instance,
            generation,
            account_id,
            provider_uid,
            provider_pid,
            authority,
            factory,
            ledger: Mutex::new(Ledger {
                stopping: false,
                leases: vec![],
                next_epoch: 1,
                retired: vec![],
            }),
        })
    }

    pub fn identity(&self) -> UnderlayProviderIdentity {
        UnderlayProviderIdentity {
            provider_instance_id: self.instance.clone(),
            provider_generation: self.generation,
            account_id: self.account_id.clone(),
            provider_uid: self.provider_uid,
            provider_pid: self.provider_pid,
        }
    }

    pub async fn prepare(
        &self,
        caller: Caller,
        intent: PrepareUnderlay,
    ) -> Outcome<PreparedUnderlay> {
        if intent.provider_instance_id != self.instance
            || intent.provider_generation != self.generation
            || intent.account_id != self.account_id
            || caller.os_uid != self.provider_uid
            || !intent.operation_id.is_valid()
            || !(1..=120).contains(&intent.attach_timeout_secs)
        {
            return Err("invalid underlay intent");
        }
        if intent
            .configuration
            .digest()
            .map_err(|_| "invalid VPN configuration")?
            != intent.config_digest
        {
            return Err("VPN configuration digest mismatch");
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system time unavailable")?
            .as_secs();
        let remaining = intent
            .configuration
            .expires_at_unix_seconds
            .checked_sub(now)
            .ok_or("VPN configuration expired")?;
        if remaining == 0 || remaining > 3600 {
            return Err("VPN configuration lease outside bound");
        }
        let expires = Instant::now() + Duration::from_secs(remaining);
        // Cancellation here creates no owner. Once this completes there is no await
        // until the actor and its join handle have both entered retained storage.
        let authority_revoked = self
            .authority
            .validate(caller.clone(), intent.clone())
            .await?;
        if *authority_revoked.borrow() || authority_revoked.has_changed().is_err() {
            return Err("underlay authority revoked");
        }
        let mut ledger = self.ledger.lock().map_err(|_| "underlay ledger poisoned")?;
        if ledger.retired.iter().any(|(owner, namespace, through)| {
            owner == &caller
                && namespace == &intent.operation_id.namespace
                && intent.operation_id.sequence <= *through
        }) {
            return Err("underlay operation permanently retired");
        }
        if let Some(existing) = ledger.leases.iter().find(|lease| {
            lease.caller == caller && lease.intent.operation_id == intent.operation_id
        }) {
            return if existing.intent == intent {
                Ok(existing.prepared.clone())
            } else {
                Err("operation conflicts with retained intent")
            };
        }
        if ledger.stopping {
            return Err("Provider is stopping");
        }
        if ledger.leases.len() >= MAX_OPERATIONS {
            return Err("underlay operation ledger full");
        }
        if ledger
            .leases
            .iter()
            .any(|lease| lease.status.borrow().phase != UnderlayPhase::Closed)
        {
            return Err("actual runtime already owns an underlay");
        }
        let epoch = ledger.next_epoch;
        ledger.next_epoch = epoch.checked_add(1).ok_or("underlay epoch exhausted")?;
        let binding = LeaseBinding {
            provider_instance_id: self.instance.clone(),
            provider_generation: self.generation,
            account_id: intent.account_id.clone(),
            session_id: intent.session_id.clone(),
            owner_app_id: caller.app_id.clone(),
            peer_id: intent.peer_id.clone(),
            peer_account_id: intent.peer_account_id.clone(),
            operation_id: intent.operation_id.clone(),
            lease_id: self.factory.fresh_lease_id(),
            underlay_epoch: epoch,
            config_digest: intent.config_digest.clone(),
        };
        if !binding.is_valid() {
            return Err("invalid underlay binding");
        }
        let opened = self.factory.open(&binding, &intent.configuration)?;
        let prepared = PreparedUnderlay {
            binding: binding.clone(),
            listener_path: opened.listener_path,
            provider_uid: self.provider_uid,
            provider_pid: self.provider_pid,
            ticket: opened.ticket,
            attach_timeout_secs: intent.attach_timeout_secs,
        };
        let (stop, stopped) = watch::channel(false);
        let (status, _) = watch::channel(UnderlayStatus {
            binding,
            phase: UnderlayPhase::WaitingForHelper,
            coverage_revision: 0,
            helper_bound: false,
            cleanup_pending: false,
            diagnostics: vec![],
        });
        let lease = Arc::new(Lease {
            caller,
            intent,
            expires,
            prepared: prepared.clone(),
            driver: opened.driver,
            helper_pid: Mutex::new(None),
            admission: Mutex::new(()),
            stop,
            status,
            authority_revoked,
            join: tokio::sync::Mutex::new(None),
            join_error: Mutex::new(None),
        });
        let task = tokio::spawn(run(
            lease.clone(),
            self.authority.clone(),
            stopped,
            opened.events,
        ));
        *lease
            .join
            .try_lock()
            .map_err(|_| "new actor join lock unavailable")? = Some(task);
        ledger.leases.push(lease);
        Ok(prepared)
    }

    fn find(&self, caller: &Caller, query: &UnderlayQuery) -> Outcome<Option<Arc<Lease>>> {
        if query.provider_instance_id != self.instance
            || query.provider_generation != self.generation
        {
            return Err("Provider generation changed");
        }
        let ledger = self.ledger.lock().map_err(|_| "underlay ledger poisoned")?;
        Ok(ledger
            .leases
            .iter()
            .find(|lease| {
                &lease.caller == caller && lease.intent.operation_id == query.operation_id
            })
            .cloned())
    }
    pub fn get(&self, caller: &Caller, query: &UnderlayQuery) -> Outcome<Option<UnderlayStatus>> {
        Ok(self
            .find(caller, query)?
            .map(|lease| lease.status.borrow().clone()))
    }
    pub fn bind(&self, caller: &Caller, request: BindUnderlayHelper) -> Outcome<UnderlayStatus> {
        let query = query_for(&request.binding);
        let lease = self
            .find(caller, &query)?
            .ok_or("unknown underlay operation")?;
        if lease.prepared.binding != request.binding
            || request.retained_child_pid == 0
            || *lease.stop.borrow()
            || !matches!(
                lease.status.borrow().phase,
                UnderlayPhase::WaitingForHelper | UnderlayPhase::Protecting | UnderlayPhase::Ready
            )
        {
            return Err("invalid helper binding");
        }
        let mut pid = lease
            .helper_pid
            .lock()
            .map_err(|_| "helper binding poisoned")?;
        match *pid {
            Some(existing) if existing != request.retained_child_pid => {
                return Err("helper already bound");
            }
            _ => *pid = Some(request.retained_child_pid),
        }
        Ok(lease.status.borrow().clone())
    }
    pub fn stop(&self, caller: &Caller, binding: &LeaseBinding) -> Outcome<UnderlayStatus> {
        let lease = self
            .find(caller, &query_for(binding))?
            .ok_or("unknown underlay operation")?;
        if &lease.prepared.binding != binding {
            return Err("underlay binding changed");
        }
        lease.request_stop();
        Ok(lease.status.borrow().clone())
    }
    pub fn request_shutdown(&self) -> Outcome<()> {
        let mut ledger = self.ledger.lock().map_err(|_| "underlay ledger poisoned")?;
        ledger.stopping = true;
        for lease in &ledger.leases {
            lease.request_stop();
        }
        Ok(())
    }
    pub async fn retire_operations(
        &self,
        caller: Caller,
        request: RetireUnderlayOperationsThrough,
    ) -> Outcome<()> {
        if request.provider_instance_id != self.instance
            || request.provider_generation != self.generation
            || caller.os_uid != self.provider_uid
            || !centeral_sdk::protocol::SessionOperationId::valid_namespace(&request.namespace)
            || request.through == 0
        {
            return Err("invalid underlay retirement prefix");
        }
        let selected = {
            let ledger = self.ledger.lock().map_err(|_| "underlay ledger poisoned")?;
            ledger
                .leases
                .iter()
                .filter(|lease| {
                    lease.caller == caller
                        && lease.intent.operation_id.namespace == request.namespace
                        && lease.intent.operation_id.sequence <= request.through
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        if selected
            .iter()
            .any(|lease| lease.status.borrow().phase != UnderlayPhase::Closed)
        {
            return Err("underlay operation cleanup is not closed");
        }
        for lease in &selected {
            lease.join().await?;
        }
        let sessions = selected
            .iter()
            .map(|lease| lease.intent.session_id.clone())
            .collect();
        self.authority
            .retire_closed_sessions(caller.clone(), sessions)
            .await?;
        let mut ledger = self.ledger.lock().map_err(|_| "underlay ledger poisoned")?;
        // Admission may have raced the awaits. Include every matching record in
        // this final atomic check before advancing the permanent watermark.
        let matches = |lease: &Arc<Lease>| {
            lease.caller == caller
                && lease.intent.operation_id.namespace == request.namespace
                && lease.intent.operation_id.sequence <= request.through
        };
        if ledger.leases.iter().any(|lease| {
            matches(lease)
                && (lease.status.borrow().phase != UnderlayPhase::Closed
                    || !selected.iter().any(|joined| Arc::ptr_eq(joined, lease)))
        }) {
            return Err("underlay operation still owns cleanup");
        }
        if let Some((_, _, through)) = ledger
            .retired
            .iter_mut()
            .find(|(owner, namespace, _)| owner == &caller && namespace == &request.namespace)
        {
            *through = (*through).max(request.through);
        } else {
            if ledger.retired.len() >= MAX_OPERATIONS {
                return Err("underlay retirement namespace capacity reached");
            }
            ledger
                .retired
                .push((caller.clone(), request.namespace.clone(), request.through));
        }
        ledger.leases.retain(|lease| !matches(lease));
        Ok(())
    }
    pub fn retired_through(
        &self,
        caller: &Caller,
        query: &UnderlayRetirementQuery,
    ) -> Outcome<u64> {
        if query.provider_instance_id != self.instance
            || query.provider_generation != self.generation
            || caller.os_uid != self.provider_uid
            || !centeral_sdk::protocol::SessionOperationId::valid_namespace(&query.namespace)
        {
            return Err("invalid underlay retirement query");
        }
        let ledger = self.ledger.lock().map_err(|_| "underlay ledger poisoned")?;
        Ok(ledger
            .retired
            .iter()
            .find(|(owner, namespace, _)| owner == caller && namespace == &query.namespace)
            .map_or(0, |(_, _, through)| *through))
    }
    /// Physical/session authority loss closes packet admission while retaining
    /// fail-closed routes and coverage. Explicit Stop/shutdown requests cleanup.
    pub fn suspend_session(&self, session_id: &str) {
        let ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for lease in &ledger.leases {
            if lease.intent.session_id == session_id {
                lease.suspend();
            }
        }
    }
    pub async fn shutdown(&self) -> Outcome<()> {
        self.request_shutdown()?;
        let leases = self
            .ledger
            .lock()
            .map_err(|_| "underlay ledger poisoned")?
            .leases
            .clone();
        for lease in leases {
            lease.join().await?;
        }
        loop {
            if matches!(self.factory.cleanup_failed_open().await, Ok(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok(())
    }
}
fn query_for(binding: &LeaseBinding) -> UnderlayQuery {
    UnderlayQuery {
        provider_instance_id: binding.provider_instance_id.clone(),
        provider_generation: binding.provider_generation,
        operation_id: binding.operation_id.clone(),
    }
}

fn ticket_matches(a: &HandoffTicket, b: &HandoffTicket) -> bool {
    a.0.iter()
        .zip(b.0)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn validate_attachment(lease: &Lease, stream: &UnixStream, hello: &Hello) -> Outcome<()> {
    let credentials = stream
        .peer_cred()
        .map_err(|_| "cannot observe helper kernel credentials")?;
    let expected_pid = *lease
        .helper_pid
        .lock()
        .map_err(|_| "helper binding poisoned")?;
    if credentials.uid() != 0
        || credentials.pid().and_then(|pid| u32::try_from(pid).ok()) != expected_pid
        || expected_pid.is_none()
    {
        return Err("helper kernel identity mismatch");
    }
    if hello.binding != lease.prepared.binding
        || !ticket_matches(&hello.ticket, &lease.prepared.ticket)
    {
        return Err("helper capability mismatch");
    }
    Ok(())
}

enum Completion {
    Protect(Outcome<()>),
    Revalidate(Outcome<watch::Receiver<bool>>),
    Cleanup(Outcome<bool>),
}
async fn run(
    lease: Arc<Lease>,
    authority: Arc<dyn Authority>,
    mut stopped: watch::Receiver<bool>,
    mut events: mpsc::Receiver<DriverEvent>,
) {
    let deadline =
        Instant::now() + Duration::from_secs(u64::from(lease.intent.attach_timeout_secs));
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut work = JoinSet::new();
    let mut attached = false;
    let mut pending_attachment: Option<(UnixStream, Hello)> = None;
    let mut policy: Option<AllocatedPolicy> = None;
    let mut closing = false;
    let mut ever_ready = false;
    let mut cleanup_requested = false;
    let mut revocation_published = false;
    let mut authority_revoked = lease.authority_revoked.clone();
    let mut events_closed = false;
    let mut retry_at = Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed(), if !cleanup_requested => { closing = true; cleanup_requested = true; }
            _ = authority_revoked.changed(), if !closing => { closing = true; }
            _ = tick.tick() => {
                if Instant::now() >= lease.expires
                    || (lease.status.borrow().phase != UnderlayPhase::Ready && Instant::now() >= deadline)
                    || (lease.status.borrow().phase == UnderlayPhase::Ready && !lease.driver.coverage_is_ready()) {
                    closing = true;
                }
            }
            event = events.recv(), if !events_closed => {
                match event {
                    Some(DriverEvent::Attachment { stream, hello }) if !closing && !attached => {
                        let awaiting_bind = lease.helper_pid.lock().map(|pid| pid.is_none()).unwrap_or(false);
                        if awaiting_bind && pending_attachment.is_none() {
                            pending_attachment = Some((stream, hello));
                        } else if validate_attachment(&lease, &stream, &hello).is_ok() {
                            // Consume before entering adapter code: failure cannot mint another owner.
                            attached = true;
                            lease.status.send_modify(|s| s.helper_bound = true);
                            if lease.driver.accept_helper(stream, Accepted { binding: lease.prepared.binding.clone() }).is_err() {
                                closing = true;
                            }
                        }
                    }
                    Some(DriverEvent::Attachment { .. }) => {},
                    Some(DriverEvent::PolicyOffer { binding, policy: offered }) if !closing && attached => {
                        if binding != lease.prepared.binding || policy.is_some() || offered.transport_mark == 0
                            || offered.route_table == 0 || offered.rule_priority == 0 { closing = true; }
                        else {
                            policy = Some(offered);
                            lease.status.send_modify(|s| s.phase = UnderlayPhase::Protecting);
                            let driver = lease.driver.clone();
                            work.spawn(async move { Completion::Protect(driver.protect(binding, offered).await) });
                        }
                    }
                    Some(DriverEvent::PolicyOffer { .. }) | Some(DriverEvent::Revoked) => { closing = true; }
                    None => { events_closed = true; closing = true; }
                }
            }
            result = work.join_next(), if !work.is_empty() => {
                match result {
                    Some(Ok(Completion::Protect(Ok(())))) if !closing => {
                        let authority = authority.clone();
                        let caller = lease.caller.clone();
                        let intent = lease.intent.clone();
                        work.spawn(async move { Completion::Revalidate(authority.validate(caller, intent).await) });
                    }
                    Some(Ok(Completion::Revalidate(Ok(fresh)))) if !closing && !*fresh.borrow()
                        && !*authority_revoked.borrow() && !*stopped.borrow() && lease.driver.coverage_is_ready() => {
                        let _admission = lease.admission.lock().unwrap_or_else(|error| error.into_inner());
                        if *stopped.borrow() || *fresh.borrow() || fresh.has_changed().is_err()
                            || *authority_revoked.borrow() || authority_revoked.has_changed().is_err()
                            || Instant::now() >= lease.expires || Instant::now() >= deadline
                            || !lease.driver.coverage_is_ready() {
                            closing = true;
                        } else if let Some(policy) = policy {
                            let mut status = lease.status.borrow().clone();
                            status.coverage_revision += 1;
                            let packet = ControlPacket::UnderlayReady { binding: status.binding.clone(),
                                coverage_revision: status.coverage_revision, policy };
                            // Delivery may be uncertain after writer admission. From this
                            // point, only explicit Stop may remove fail-closed routing.
                            ever_ready = true;
                            if lease.driver.send_control(packet).is_ok() {
                                status.phase = UnderlayPhase::Ready;
                                lease.status.send_replace(status);
                            } else { closing = true; }
                        } else { closing = true; }
                    }
                    Some(Ok(Completion::Cleanup(Ok(true)))) => {
                        let _admission = lease.admission.lock().unwrap_or_else(|error| error.into_inner());
                        lease.status.send_modify(|s| { s.phase = UnderlayPhase::Closed; s.cleanup_pending = false;
                            s.diagnostics = diagnostics(&*lease.driver); });
                        break;
                    }
                    Some(Ok(Completion::Cleanup(_))) => {
                        lease.status.send_modify(|s| { s.phase = UnderlayPhase::CleanupPending; s.cleanup_pending = true;
                            s.diagnostics = diagnostics(&*lease.driver); });
                        retry_at = Instant::now() + Duration::from_secs(1);
                    }
                    _ => { closing = true; }
                }
            }
        }
        if *stopped.borrow() {
            closing = true;
            cleanup_requested = true;
        }
        if *authority_revoked.borrow() {
            closing = true;
        }
        if closing && !ever_ready {
            cleanup_requested = true;
        }
        if !closing
            && !attached
            && lease
                .helper_pid
                .lock()
                .map(|pid| pid.is_some())
                .unwrap_or(false)
            && let Some((stream, hello)) = pending_attachment.take()
            && validate_attachment(&lease, &stream, &hello).is_ok()
        {
            attached = true;
            lease.status.send_modify(|s| s.helper_bound = true);
            if lease
                .driver
                .accept_helper(
                    stream,
                    Accepted {
                        binding: lease.prepared.binding.clone(),
                    },
                )
                .is_err()
            {
                closing = true;
            }
        }
        if closing {
            pending_attachment.take();
            lease.driver.revoke_admission();
            if !revocation_published {
                revocation_published = true;
                let mut status = lease.status.borrow().clone();
                status.phase = if cleanup_requested {
                    UnderlayPhase::Revoked
                } else {
                    UnderlayPhase::Suspended
                };
                status.cleanup_pending = true;
                status.coverage_revision += 1;
                if let Some(policy) = policy {
                    let _ = lease.driver.send_control(ControlPacket::UnderlayRevoked {
                        binding: status.binding.clone(),
                        coverage_revision: status.coverage_revision,
                        policy,
                    });
                }
                lease.status.send_replace(status);
            }
            // Never cancel an in-flight protect/revalidation. Its retained work must
            // finish before cleanup can account for partial marks and ownership.
            if cleanup_requested && work.is_empty() && Instant::now() >= retry_at {
                lease
                    .status
                    .send_modify(|s| s.phase = UnderlayPhase::Closing);
                let driver = lease.driver.clone();
                work.spawn(async move { Completion::Cleanup(driver.cleanup().await) });
            }
        }
    }
}

/// Drivers use this bounded channel for listener/reader events. They must retain and
/// join producer tasks; queue capacity is not permission to detach socket workers.
pub(crate) fn event_channel() -> (mpsc::Sender<DriverEvent>, mpsc::Receiver<DriverEvent>) {
    mpsc::channel(EVENT_CAPACITY)
}

fn diagnostics(driver: &dyn Driver) -> Vec<String> {
    driver
        .diagnostics()
        .into_iter()
        .take(8)
        .map(|code| {
            if code.len() <= 96
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                code.to_string()
            } else {
                "underlay_worker_error".to_string()
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "actor_tests.rs"]
mod tests;
