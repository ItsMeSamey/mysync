//! Private concrete GUI authority, included as a child module of `client`.
//! The frontend owns and joins the whole client operation. Dropping it is not cleanup.
#![forbid(unsafe_code)]

use super::{
    ExclusionAuthority, ExclusionLifetime, Failure, Protection, Result, TransportExclusionGuard,
};
use crate::client_helper_dispatcher::{ClientAccess, ClientBootstrap};
use crate::client_helper_launcher::{ChildWait, ClientHelperChild, launch_with_consent};
use crate::client_network_adapter::PreparedHelperFrontend;
use centeral_sdk::Client;
use centeral_sdk::protocol::{SessionOperationId, SessionPeerRecord, SessionStatus};
use centeral_sdk::underlay::{
    BindUnderlayHelper, LeaseBinding, PrepareUnderlay, PreparedUnderlay,
    RetireUnderlayOperationsThrough, UnderlayPhase, UnderlayProviderIdentity, UnderlayQuery,
    UnderlayRetirementQuery, UnderlayStatus,
};
use centeral_sdk::vpn::{
    ClientConfiguration, ClientDnsPolicy, ExitDestinationPolicy, ExitNetwork, PROTOCOL,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

const RPC_WAIT: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_millis(250);
const STEP: Duration = Duration::from_millis(20);
const JOIN_WAIT: Duration = Duration::from_millis(100);
const ATTACH_SECS: u16 = 120;

/// One authority per journaled client operation and packet backend receiver.
/// The caller supplies its actual selected policy and expiry; no DNS/default expiry
/// or replacement durable operation is invented here.
#[must_use = "retain across canceled protect waiters; join the client operation"]
pub struct GuiExclusionAuthority {
    reviewed_ipv6: Option<bool>,
    access: ExitDestinationPolicy,
    dns_policy: ClientDnsPolicy,
    expires_at_unix_seconds: u64,
    frontend: Option<oneshot::Sender<PreparedHelperFrontend>>,
    pending: Option<Pending>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Pending,
    Ready,
    Failed(Failure),
}

struct AdmissionOutcome {
    handed_off: bool,
    ready: bool,
}

fn admission_outcome(admission: Admission, revoked: bool, monitor_live: bool) -> AdmissionOutcome {
    let handed_off = admission == Admission::Ready;
    AdmissionOutcome {
        handed_off,
        ready: handed_off && !revoked && monitor_live,
    }
}

#[derive(Clone)]
struct Snapshot {
    admission: Admission,
    binding: Option<LeaseBinding>,
    closed: Option<UnderlayStatus>,
    retired_without_helper: bool,
}

#[derive(Clone)]
struct Context {
    provider: Arc<Client>,
    identity: UnderlayProviderIdentity,
    peer: SessionPeerRecord,
    operation: SessionOperationId,
    configuration: ClientConfiguration,
    digest: String,
}

struct Pending {
    context: Context,
    snapshot: watch::Receiver<Snapshot>,
    revoked: watch::Receiver<bool>,
    stop: watch::Sender<bool>,
    worker: JoinHandle<Result<()>>,
}

struct GuiLifetime {
    context: Context,
    snapshot: watch::Receiver<Snapshot>,
    stop: watch::Sender<bool>,
    worker: Option<JoinHandle<Result<()>>>,
    joined: Option<Result<()>>,
    retirement: Option<JoinHandle<Result<bool>>>,
    retired: bool,
}

impl GuiExclusionAuthority {
    pub fn new(
        access: ExitDestinationPolicy,
        dns_policy: ClientDnsPolicy,
        expires_at_unix_seconds: u64,
        frontend: oneshot::Sender<PreparedHelperFrontend>,
    ) -> Result<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Failure::Protocol)?
            .as_secs();
        if expires_at_unix_seconds <= now {
            return Err(Failure::Protocol);
        }
        Ok(Self {
            reviewed_ipv6: None,
            access,
            dns_policy,
            expires_at_unix_seconds,
            frontend: Some(frontend),
            pending: None,
        })
    }

    /// Bind the reviewed address families for the lifetime of this GUI operation.
    pub fn new_with_required_ipv6(
        access: ExitDestinationPolicy,
        dns_policy: ClientDnsPolicy,
        expires_at_unix_seconds: u64,
        frontend: oneshot::Sender<PreparedHelperFrontend>,
        require_ipv6: bool,
    ) -> Result<Self> {
        let mut authority = Self::new(access, dns_policy, expires_at_unix_seconds, frontend)?;
        authority.reviewed_ipv6 = Some(require_ipv6);
        Ok(authority)
    }
}

impl ExclusionAuthority for GuiExclusionAuthority {
    async fn protect(
        &mut self,
        provider: Arc<Client>,
        exact_peer: &SessionPeerRecord,
        network: &ExitNetwork,
        operation: &SessionOperationId,
    ) -> Protection {
        let configuration = ClientConfiguration {
            network: network.clone(),
            access: self.access,
            expires_at_unix_seconds: self.expires_at_unix_seconds,
            dns_policy: self.dns_policy,
        };
        let digest = match configuration.digest() {
            Ok(value) => value,
            Err(_) => return failed(Failure::Protocol),
        };
        if !exact_peer.initiated_by_local || !operation.is_valid() {
            return failed(Failure::Protocol);
        }
        if let Some(pending) = &self.pending {
            if !pending
                .context
                .provider
                .shares_pinned_provider_generation(&provider)
                || pending.context.peer != *exact_peer
                || pending.context.operation != *operation
                || pending.context.configuration != configuration
            {
                // Keep the original worker in this authority; this is not a new admission slot.
                return failed(Failure::CleanupPending);
            }
        } else {
            if self.frontend.is_none() {
                return failed(Failure::CleanupPending);
            }
            if let Some(require_ipv6) = self.reviewed_ipv6
                && network.ipv6.is_some() != require_ipv6
            {
                return failed(Failure::AddressFamilyMismatch { require_ipv6 });
            }
            // This is read-only. No mutation exists if this first identity request fails.
            let identity = match timeout(RPC_WAIT, provider.underlay_provider_identity()).await {
                Ok(Ok(value))
                    if !value.provider_instance_id.is_empty()
                        && value.provider_generation != 0
                        && !value.account_id.is_empty()
                        && value.provider_pid != 0 =>
                {
                    value
                }
                _ => return failed(Failure::Provider),
            };
            let context = Context {
                provider,
                identity,
                peer: exact_peer.clone(),
                operation: operation.clone(),
                configuration,
                digest,
            };
            let (snapshot_tx, snapshot) = watch::channel(Snapshot {
                admission: Admission::Pending,
                binding: None,
                closed: None,
                retired_without_helper: false,
            });
            let (revoked_tx, revoked) = watch::channel(false);
            let (stop, stopped) = watch::channel(false);
            let frontend = self.frontend.take().expect("checked frontend ownership");
            let worker_context = context.clone();
            // The handle is stored before the first await. Canceling this protect waiter
            // cannot abandon an entered Prepare, Bind, or original helper child.
            let worker = tokio::spawn(run_owner(
                worker_context,
                frontend,
                snapshot_tx,
                revoked_tx,
                stopped,
            ));
            self.pending = Some(Pending {
                context,
                snapshot,
                revoked,
                stop,
                worker,
            });
        }
        loop {
            let pending = self.pending.as_mut().expect("retained admission");
            let state = pending.snapshot.borrow().admission;
            if state != Admission::Pending {
                break;
            }
            if pending.snapshot.changed().await.is_err() {
                break;
            }
        }
        let pending = self.pending.take().expect("retained admission");
        let state = pending.snapshot.borrow().clone();
        let outcome = admission_outcome(
            state.admission,
            *pending.revoked.borrow(),
            pending.revoked.has_changed().is_ok() && !pending.worker.is_finished(),
        );
        let failure = match state.admission {
            Admission::Failed(failure) => failure,
            _ => Failure::Provider,
        };
        let guard = TransportExclusionGuard {
            pinned: pending.context.provider.clone(),
            peer: pending.context.peer.clone(),
            binding: state.binding,
            revoked: pending.revoked,
            ready: outcome.ready,
            lifetime: Box::new(GuiLifetime {
                context: pending.context,
                snapshot: pending.snapshot,
                stop: pending.stop,
                worker: Some(pending.worker),
                joined: None,
                retirement: None,
                retired: false,
            }),
        };
        // Ready admission records the completed child handoff. Even a now-invalid
        // guard must enter backend.acquire so its queued original Child is recovered.
        // Guard readiness still rejects activation after revocation or monitor loss.
        if outcome.handed_off {
            Protection::Ready(guard)
        } else {
            Protection::Failed {
                failure,
                retained: Some(guard),
            }
        }
    }
}

impl ExclusionLifetime for GuiLifetime {
    fn closed_status(&self) -> Option<UnderlayStatus> {
        self.snapshot.borrow().closed.clone()
    }

    fn release(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>> {
        Box::pin(async move {
            self.stop.send_replace(true);
            if self.joined.is_none() {
                let Some(worker) = self.worker.as_mut() else {
                    return Err(Failure::CleanupPending);
                };
                match timeout(JOIN_WAIT, worker).await {
                    Err(_) => return Ok(false),
                    Ok(result) => {
                        self.joined = Some(result.unwrap_or(Err(Failure::CleanupPending)));
                        self.worker.take();
                    }
                }
            }
            match self.joined.as_ref() {
                Some(Ok(())) => {
                    let snapshot = self.snapshot.borrow();
                    Ok(snapshot.closed.as_ref().is_some_and(|status| {
                        valid_status(&self.context, status, snapshot.binding.as_ref())
                            && status.phase == UnderlayPhase::Closed
                            && !status.cleanup_pending
                    }) || snapshot.retired_without_helper)
                }
                Some(Err(error)) => Err(*error),
                None => Ok(false),
            }
        })
    }

    fn retire_after_session(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>> {
        Box::pin(async move {
            if self.retired {
                return Ok(true);
            }
            if self.joined != Some(Ok(())) {
                return Ok(false);
            }
            if self.snapshot.borrow().retired_without_helper {
                self.retired = true;
                return Ok(true);
            }
            if self.retirement.is_none() {
                let context = self.context.clone();
                self.retirement = Some(tokio::spawn(async move { retire_once(&context).await }));
            }
            let job = self.retirement.as_mut().expect("retained retirement");
            match timeout(JOIN_WAIT, job).await {
                Err(_) => Ok(false),
                Ok(result) => {
                    self.retirement.take();
                    let retired = result.unwrap_or(Err(Failure::CleanupPending))?;
                    self.retired = retired;
                    Ok(retired)
                }
            }
        })
    }
}

async fn run_owner(
    context: Context,
    frontend: oneshot::Sender<PreparedHelperFrontend>,
    snapshot: watch::Sender<Snapshot>,
    revoked: watch::Sender<bool>,
    stopped: watch::Receiver<bool>,
) -> Result<()> {
    let mut child = None;
    let mut binding = None;
    let admission = admit(
        &context,
        frontend,
        &snapshot,
        &stopped,
        &mut child,
        &mut binding,
    )
    .await;
    match admission {
        Ok(()) => {
            // The packet backend now owns the original child, heartbeats, and data socket.
            // This worker remains the original Provider status monitor until explicit Stop.
            while !stop_requested(&stopped) {
                match status(&context).await {
                    Ok(Some(value)) if valid_status(&context, &value, binding.as_ref()) => {
                        if value.phase == UnderlayPhase::Closed && !value.cleanup_pending {
                            snapshot.send_modify(|state| state.closed = Some(value.clone()));
                        }
                        if value.phase != UnderlayPhase::Ready
                            || !value.helper_bound
                            || value.cleanup_pending
                        {
                            revoked.send_replace(true);
                        }
                    }
                    _ => {
                        revoked.send_replace(true);
                    }
                }
                tokio::time::sleep(RETRY).await;
            }
        }
        Err(error) => {
            revoked.send_replace(true);
            snapshot.send_modify(|state| {
                state.admission = Admission::Failed(error);
            });
        }
    }
    revoked.send_replace(true);
    cleanup(&context, &snapshot, &mut child, &mut binding).await
}

async fn admit(
    context: &Context,
    frontend: oneshot::Sender<PreparedHelperFrontend>,
    snapshot: &watch::Sender<Snapshot>,
    stopped: &watch::Receiver<bool>,
    child: &mut Option<ClientHelperChild>,
    binding: &mut Option<LeaseBinding>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(u64::from(ATTACH_SECS));
    let intent = PrepareUnderlay {
        operation_id: context.operation.clone(),
        provider_instance_id: context.identity.provider_instance_id.clone(),
        provider_generation: context.identity.provider_generation,
        account_id: context.identity.account_id.clone(),
        session_id: context.peer.session_id.clone(),
        peer_account_id: context.peer.account_public_key.clone(),
        peer_id: context.peer.device_id.clone(),
        configuration: context.configuration.clone(),
        config_digest: context.digest.clone(),
        attach_timeout_secs: ATTACH_SECS,
    };
    if stop_requested(stopped) {
        return Err(Failure::Cancelled);
    }
    // A timed-out/error response is UNKNOWN. Never dispatch another Prepare or
    // launch a helper from a later status. Cleanup retains this exact operation.
    let prepared = match timeout(RPC_WAIT, context.provider.prepare_underlay(intent)).await {
        Ok(Ok(value)) => value,
        _ => return Err(Failure::Provider),
    };
    if !valid_prepared(context, &prepared) {
        return Err(Failure::Protocol);
    }
    *binding = Some(prepared.binding.clone());
    snapshot.send_modify(|state| state.binding = binding.clone());
    if stop_requested(stopped) {
        return Err(Failure::Cancelled);
    }
    let access = helper_access(context.configuration.access);
    *child = Some(launch_with_consent(access).map_err(|_| Failure::Backend)?);
    let pid = child.as_ref().expect("original child").process_id();
    let request = BindUnderlayHelper {
        binding: prepared.binding.clone(),
        retained_child_pid: pid,
    };
    let mut bound = match timeout(RPC_WAIT, context.provider.bind_underlay_helper(request)).await {
        Ok(Ok(value)) => {
            valid_status(context, &value, binding.as_ref())
                && value.helper_bound
                && !terminal_or_stopping(value.phase)
                && !value.cleanup_pending
        }
        _ => false,
    };
    // Bind uncertainty is reconciled using only the same operation; no second
    // Bind, child, PID probe, or bootstrap ticket transmission is attempted.
    while !bound {
        check_wait(stopped, deadline)?;
        if child_exited(child.as_mut().expect("original child")).await? {
            return Err(Failure::Backend);
        }
        match status(context).await? {
            Some(value) if valid_status(context, &value, binding.as_ref()) => {
                if terminal_or_stopping(value.phase) {
                    return Err(Failure::Provider);
                }
                bound = value.helper_bound && !value.cleanup_pending;
            }
            Some(_) => return Err(Failure::Protocol),
            None => {}
        }
        if !bound {
            tokio::time::sleep(STEP).await;
        }
    }
    check_wait(stopped, deadline)?;
    child
        .as_mut()
        .expect("original child")
        .begin_bootstrap(&ClientBootstrap {
            binding: prepared.binding.clone(),
            ticket: prepared.ticket,
            provider_listener: prepared.listener_path.into(),
            provider_uid: prepared.provider_uid,
            provider_pid: prepared.provider_pid,
            access,
            configuration: context.configuration.clone(),
        })
        .map_err(|_| Failure::Backend)?;
    let mut last_heartbeat = Instant::now();
    let mut next_status = Instant::now();
    loop {
        check_wait(stopped, deadline)?;
        let original = child.as_mut().expect("original child");
        original.try_progress().map_err(|_| Failure::Backend)?;
        if child_exited(original).await? {
            return Err(Failure::Backend);
        }
        if original.bootstrap_complete() && last_heartbeat.elapsed() >= Duration::from_secs(1) {
            original.heartbeat().map_err(|_| Failure::Backend)?;
            last_heartbeat = Instant::now();
        }
        if Instant::now() >= next_status {
            match status(context).await? {
                Some(value) if valid_status(context, &value, binding.as_ref()) => {
                    if terminal_or_stopping(value.phase) {
                        return Err(Failure::Provider);
                    }
                    if value.phase == UnderlayPhase::Ready
                        && value.helper_bound
                        && !value.cleanup_pending
                        && original.bootstrap_complete()
                    {
                        // Readiness and child liveness are observed on the original owners.
                        if child_exited(original).await? {
                            return Err(Failure::Backend);
                        }
                        check_wait(stopped, deadline)?;
                        let transfer = PreparedHelperFrontend {
                            child: child.take().expect("one original child"),
                            binding: prepared.binding.clone(),
                            configuration: context.configuration.clone(),
                        };
                        if let Err(returned) = frontend.send(transfer) {
                            *child = Some(returned.child);
                            return Err(Failure::Backend);
                        }
                        snapshot.send_modify(|state| state.admission = Admission::Ready);
                        return Ok(());
                    }
                }
                Some(_) => return Err(Failure::Protocol),
                None => return Err(Failure::Provider),
            }
            next_status = Instant::now() + RETRY;
        }
        tokio::time::sleep(STEP).await;
    }
}

async fn cleanup(
    context: &Context,
    snapshot: &watch::Sender<Snapshot>,
    child: &mut Option<ClientHelperChild>,
    binding: &mut Option<LeaseBinding>,
) -> Result<()> {
    // An unhanded child cannot receive Configure from the packet backend. Close
    // its original GUI channel and keep its actual Child until wait confirms exit.
    if let Some(original) = child.as_mut() {
        if original.bootstrap_complete() {
            let _ = original.request_disable();
        }
        original.close_channel();
    }
    loop {
        let already_closed = snapshot.borrow().closed.is_some();
        if !already_closed {
            if let Ok(Some(value)) = status(context).await
                && valid_status(context, &value, binding.as_ref())
            {
                if binding.is_none() {
                    *binding = Some(value.binding.clone());
                    snapshot.send_modify(|state| state.binding = binding.clone());
                }
                if value.phase == UnderlayPhase::Closed && !value.cleanup_pending {
                    snapshot.send_modify(|state| state.closed = Some(value));
                }
            }
            let needs_stop = snapshot.borrow().closed.is_none();
            if needs_stop {
                if let Some(binding) = binding.as_ref() {
                    // Stop is idempotent for this full binding. An ACK other than
                    // actual Closed remains pending; UNKNOWN never means release.
                    if let Ok(Ok(value)) =
                        timeout(RPC_WAIT, context.provider.stop_underlay(binding.clone())).await
                        && valid_status(context, &value, Some(binding))
                        && value.phase == UnderlayPhase::Closed
                        && !value.cleanup_pending
                    {
                        snapshot.send_modify(|state| state.closed = Some(value));
                    }
                } else if child.is_none() && retire_once(context).await.unwrap_or(false) {
                    // The original SDK session is terminal and the original exact
                    // prefix barrier was acknowledged/read back. None alone never closes.
                    snapshot.send_modify(|state| state.retired_without_helper = true);
                }
            }
        }
        let receipt = {
            let state = snapshot.borrow();
            state.closed.is_some() || state.retired_without_helper
        };
        if let Some(original) = child.as_mut()
            && child_exited(original).await.unwrap_or(false)
        {
            child.take();
        }
        if receipt && child.is_none() {
            return Ok(());
        }
        tokio::time::sleep(RETRY).await;
    }
}

async fn status(context: &Context) -> Result<Option<UnderlayStatus>> {
    timeout(
        RPC_WAIT,
        context.provider.underlay_status(UnderlayQuery {
            provider_instance_id: context.identity.provider_instance_id.clone(),
            provider_generation: context.identity.provider_generation,
            operation_id: context.operation.clone(),
        }),
    )
    .await
    .map_err(|_| Failure::Provider)?
    .map_err(|_| Failure::Provider)
}

async fn retire_once(context: &Context) -> Result<bool> {
    let session = timeout(
        RPC_WAIT,
        context
            .provider
            .session_operation(context.operation.clone()),
    )
    .await
    .map_err(|_| Failure::Provider)?
    .map_err(|_| Failure::Provider)?;
    let Some(session) = session else {
        return Ok(false);
    };
    if session.id != context.peer.session_id
        || session.owner_app != context.provider.app_id()
        || session.protocol != PROTOCOL
        || !matches!(
            session.status,
            SessionStatus::Closed | SessionStatus::Rejected
        )
    {
        return Ok(false);
    }
    let retirement = RetireUnderlayOperationsThrough {
        provider_instance_id: context.identity.provider_instance_id.clone(),
        provider_generation: context.identity.provider_generation,
        namespace: context.operation.namespace.clone(),
        through: context.operation.sequence,
    };
    // An uncertain retirement is recovered through its exact namespace highwater.
    let _ = timeout(
        RPC_WAIT,
        context
            .provider
            .retire_underlay_operations_through(retirement),
    )
    .await;
    let through = timeout(
        RPC_WAIT,
        context
            .provider
            .underlay_retired_through(UnderlayRetirementQuery {
                provider_instance_id: context.identity.provider_instance_id.clone(),
                provider_generation: context.identity.provider_generation,
                namespace: context.operation.namespace.clone(),
            }),
    )
    .await
    .map_err(|_| Failure::Provider)?
    .map_err(|_| Failure::Provider)?;
    Ok(through >= context.operation.sequence)
}

fn valid_binding(context: &Context, binding: &LeaseBinding) -> bool {
    binding.is_valid()
        && binding.provider_instance_id == context.identity.provider_instance_id
        && binding.provider_generation == context.identity.provider_generation
        && binding.account_id == context.identity.account_id
        && binding.owner_app_id == context.provider.app_id()
        && binding.session_id == context.peer.session_id
        && binding.peer_account_id == context.peer.account_public_key
        && binding.peer_id == context.peer.device_id
        && binding.operation_id == context.operation
        && binding.config_digest == context.digest
}
fn valid_status(
    context: &Context,
    status: &UnderlayStatus,
    expected: Option<&LeaseBinding>,
) -> bool {
    valid_binding(context, &status.binding)
        && expected.is_none_or(|binding| *binding == status.binding)
}
fn valid_prepared(context: &Context, prepared: &PreparedUnderlay) -> bool {
    valid_binding(context, &prepared.binding)
        && prepared.provider_uid == context.identity.provider_uid
        && prepared.provider_pid == context.identity.provider_pid
        && prepared.attach_timeout_secs == ATTACH_SECS
        && std::path::Path::new(&prepared.listener_path).is_absolute()
}
fn helper_access(access: ExitDestinationPolicy) -> ClientAccess {
    match access {
        ExitDestinationPolicy::InternetOnly => ClientAccess::InternetOnly,
        ExitDestinationPolicy::InternetAndPrivateNetworks => {
            ClientAccess::InternetAndPrivateNetworks
        }
    }
}
fn terminal_or_stopping(phase: UnderlayPhase) -> bool {
    matches!(
        phase,
        UnderlayPhase::Suspended
            | UnderlayPhase::Revoked
            | UnderlayPhase::Closing
            | UnderlayPhase::CleanupPending
            | UnderlayPhase::Closed
    )
}
fn stop_requested(stopped: &watch::Receiver<bool>) -> bool {
    *stopped.borrow() || stopped.has_changed().is_err()
}
fn check_wait(stopped: &watch::Receiver<bool>, deadline: Instant) -> Result<()> {
    if stop_requested(stopped) {
        Err(Failure::Cancelled)
    } else if Instant::now() >= deadline {
        Err(Failure::HandshakeTimeout)
    } else {
        Ok(())
    }
}
async fn child_exited(child: &mut ClientHelperChild) -> Result<bool> {
    match child
        .wait_until(Instant::now())
        .await
        .map_err(|_| Failure::Backend)?
    {
        ChildWait::Exited(_) => Ok(true),
        ChildWait::Pending { .. } => Ok(false),
    }
}
fn failed(failure: Failure) -> Protection {
    Protection::Failed {
        failure,
        retained: None,
    }
}

// Compile-only witnesses. No process, socket, SDK request, or runtime is created.
#[allow(dead_code)]
fn send_witness() {
    fn send_sync<T: Send + Sync>() {}
    fn send<T: Send>() {}
    send_sync::<GuiLifetime>();
    send::<GuiExclusionAuthority>();
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[tokio::test]
    async fn reviewed_address_families_gate_the_first_underlay_request() {
        for required in [false, true] {
            for offered in [false, true] {
                let (frontend, mut receiver) = oneshot::channel();
                let access = ExitDestinationPolicy::InternetOnly;
                let dns = ClientDnsPolicy::ExitOnly;
                let mut authority = GuiExclusionAuthority::new_with_required_ipv6(
                    access,
                    dns,
                    u64::MAX,
                    frontend,
                    required,
                )
                .unwrap();
                let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .unwrap();
                let endpoint = centeral_sdk::Endpoint {
                    port: listener.local_addr().unwrap().port(),
                    token: "ab".repeat(32),
                };
                let provider =
                    Arc::new(Client::from_pinned_endpoint("owned.family", endpoint).unwrap());
                let peer = SessionPeerRecord {
                    session_id: "owned-session".into(),
                    account_public_key: "ac".repeat(32),
                    device_id: "de".repeat(32),
                    initiated_by_local: true,
                };
                let network = ExitNetwork {
                    mtu: 1280,
                    ipv4: "100.90.0.2".parse().unwrap(),
                    ipv6: offered.then(|| "fd44::2".parse().unwrap()),
                    dns: vec!["1.1.1.1".parse().unwrap()],
                    dns_service: None,
                };
                let operation = SessionOperationId {
                    namespace: "42".repeat(16),
                    sequence: 1,
                };
                // The listener declines the first identity read. No helper can be started.
                let (outcome, reached_provider) = {
                    let request = authority.protect(provider, &peer, &network, &operation);
                    tokio::pin!(request);
                    tokio::select! {
                        result = &mut request => (result, false),
                        connection = listener.accept() => {
                            drop(connection.unwrap());
                            (request.await, true)
                        }
                    }
                };
                let expected = if required == offered {
                    Failure::Provider
                } else {
                    Failure::AddressFamilyMismatch {
                        require_ipv6: required,
                    }
                };
                assert!(
                    matches!(outcome, Protection::Failed { failure, retained: None } if failure == expected)
                );
                assert_eq!(reached_provider, required == offered);
                assert_eq!(
                    listener.into_std().unwrap().accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert!(authority.pending.is_none());
                assert!(matches!(
                    receiver.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
            }
        }
    }

    #[test]
    fn completed_handoff_always_enters_acquisition_even_after_monitor_loss() {
        for (revoked, monitor_live) in [(false, true), (true, true), (false, false), (true, false)]
        {
            let outcome = admission_outcome(Admission::Ready, revoked, monitor_live);
            assert!(
                outcome.handed_off,
                "the backend still owns a queued original child"
            );
            assert_eq!(outcome.ready, !revoked && monitor_live);
        }
        for admission in [Admission::Pending, Admission::Failed(Failure::Backend)] {
            let outcome = admission_outcome(admission, false, true);
            assert!(!outcome.handed_off);
            assert!(!outcome.ready);
        }
    }
}
