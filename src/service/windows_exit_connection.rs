//! Explicit IPv4 exit connection using the original local Provider and packaged helper.
use super::{
    ServiceRuntime, WindowsAdapterLaunch, windows_adapter_launcher::WindowsActivationBootstrap,
};
use centeral_sdk::{
    Client, Endpoint,
    protocol::SessionPeerRecord,
    underlay::{
        LeaseBinding, PrepareUnderlay, RetireUnderlayOperationsThrough, UnderlayPhase,
        UnderlayRetirementQuery, UnderlayStatus, WindowsUnderlayProviderIdentity,
    },
    vpn::{ClientDnsPolicy, ExitNetwork},
};
use centeral_vpn::{
    client::{
        self, Acquisition, ClientNetworkLease, ClientRouteBackend, ExclusionLifetime, Failure,
        Protection, ReleasedUnderlayProof, RouteClosure, StopContext, Suspension,
        TransportExclusionGuard, WindowsForwardingActivation, WindowsPacketHandoff,
        WindowsReviewedActivation, windows_admission_client::WindowsAdmissionClient,
    },
    windows_admission_journal::WindowsAdmissionJournal,
};
use std::{
    future::Future,
    io,
    net::Ipv4Addr,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, sleep, timeout},
};

type Result<T> = std::result::Result<T, Failure>;
const WAIT: Duration = Duration::from_secs(10);
pub struct WindowsExitOptions {
    pub dns_policy: ClientDnsPolicy,
    pub expires_at_unix_seconds: u64,
    pub action: WindowsExitAction,
}
/// Removing prior owned DNS policy is a separate user action and never starts a new tunnel.
pub enum WindowsExitAction {
    /// Route eligible IPv4 traffic through the exit. IPv6 continues on its existing routes.
    ConnectIpv4Only {
        bootstrap: WindowsActivationBootstrap,
        route_observation: Ipv4Addr,
    },
    RecoverPreviousDns,
}
struct Original {
    sdk: Arc<Client>,
    runtime: ServiceRuntime,
    launch: WindowsAdapterLaunch,
    intent: PrepareUnderlay,
    sample: Option<Ipv4Addr>,
    binding: OnceLock<LeaseBinding>,
    helper_failed: AtomicBool,
}
impl Original {
    fn matches(&self, b: &LeaseBinding) -> bool {
        let i = &self.intent;
        b.is_valid()
            && b.owner_app_id == self.sdk.app_id()
            && b.provider_instance_id == i.provider_instance_id
            && b.provider_generation == i.provider_generation
            && b.account_id == i.account_id
            && b.operation_id == i.operation_id
            && b.session_id == i.session_id
            && b.peer_account_id == i.peer_account_id
            && b.peer_id == i.peer_id
            && b.config_digest == i.config_digest
    }
}
struct Activation {
    runtime: ServiceRuntime,
    endpoint: Endpoint,
    options: Option<WindowsExitOptions>,
    request: client::Request,
    user: watch::Receiver<bool>,
    owner: watch::Receiver<Option<client::DisconnectIntent>>,
    shared: Arc<OnceLock<Arc<Original>>>,
}
struct Network {
    shared: Arc<OnceLock<Arc<Original>>>,
}
pub struct WindowsExitLease {
    original: Arc<Original>,
    binding: LeaseBinding,
}
impl ServiceRuntime {
    /// Start the selected Windows operation. For `ConnectIpv4Only`, routing-ready and
    /// connected statuses describe IPv4 coverage. DNS policy does not extend that
    /// coverage to IPv6. Incomplete cleanup remains in the completion owner.
    pub async fn connect_windows_exit_from_user_action(
        &self,
        app_id: &str,
        endpoint: Endpoint,
        request: client::Request,
        options: WindowsExitOptions,
        signals: client::LifecycleSignals,
    ) -> Result<client::Completion<WindowsExitLease, WindowsAdmissionJournal>> {
        if endpoint.port != self.port() {
            return Err(Failure::OwnerChanged);
        }
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or(Failure::Provider)?;
        let sdk = Client::from_pinned_endpoint(app_id, endpoint.clone())
            .map_err(|_| Failure::Provider)?;
        let connection = WindowsAdmissionClient::open(&service.base_path, &sdk, &request).await?;
        let (policy, expiry) = (options.dns_policy, options.expires_at_unix_seconds);
        let shared = Arc::new(OnceLock::new());
        let activation = Activation {
            runtime: self.clone(),
            endpoint,
            request: request.clone(),
            options: Some(options),
            user: signals.user_stop.clone(),
            owner: signals.owner_revoked.clone(),
            shared: shared.clone(),
        };
        connection
            .run_reviewed(
                request,
                policy,
                expiry,
                activation,
                Network { shared },
                signals,
            )
            .await
    }
}
enum Started {
    Protected(TransportExclusionGuard),
    Recovered(TransportExclusionGuard),
}
impl Activation {
    fn cancelled(&self) -> bool {
        *self.user.borrow()
            || self.user.has_changed().is_err()
            || self.owner.borrow().is_some()
            || self.owner.has_changed().is_err()
    }
    async fn start(
        &mut self,
        sdk: Arc<Client>,
        peer: &SessionPeerRecord,
        identity: WindowsUnderlayProviderIdentity,
        intent: PrepareUnderlay,
    ) -> Result<Started> {
        let options = self.options.take().ok_or(Failure::Protocol)?;
        if self.cancelled() {
            return Err(Failure::Cancelled);
        }
        if matches!(&options.action, WindowsExitAction::ConnectIpv4Only { .. })
            && intent.configuration.network.ipv6.is_some()
        {
            return Err(Failure::AddressFamilyMismatch {
                require_ipv6: false,
            });
        }
        if intent.configuration.access != self.request.access
            || intent.configuration.dns_policy != options.dns_policy
            || intent.configuration.expires_at_unix_seconds != options.expires_at_unix_seconds
        {
            return Err(Failure::Protocol);
        }
        let current = timeout(WAIT, sdk.windows_underlay_provider_identity())
            .await
            .map_err(|_| Failure::HandshakeTimeout)?
            .map_err(|_| Failure::Provider)?;
        if current != identity || current.account_id != self.request.own_account || self.cancelled()
        {
            return Err(Failure::OwnerChanged);
        }
        let launch = self
            .runtime
            .reserve_windows_adapter_launch(sdk.app_id(), self.endpoint.clone(), intent.clone())
            .map_err(|_| Failure::Backend)?;
        let sample = match &options.action {
            WindowsExitAction::ConnectIpv4Only {
                route_observation, ..
            } => Some(*route_observation),
            WindowsExitAction::RecoverPreviousDns => None,
        };
        let original = Arc::new(Original {
            sdk: sdk.clone(),
            runtime: self.runtime.clone(),
            launch,
            intent,
            sample,
            binding: OnceLock::new(),
            helper_failed: AtomicBool::new(false),
        });
        self.shared
            .set(original.clone())
            .map_err(|_| Failure::CleanupPending)?;
        let end = Instant::now() + Duration::from_secs(30);
        let recovery = matches!(&options.action, WindowsExitAction::RecoverPreviousDns);
        let submit = async {
            match options.action {
                WindowsExitAction::ConnectIpv4Only {
                    bootstrap,
                    route_observation,
                } => {
                    original
                        .launch
                        .start_ipv4_activation_from_user_action(
                            &self.runtime,
                            end,
                            bootstrap,
                            route_observation,
                        )
                        .await
                }
                WindowsExitAction::RecoverPreviousDns => {
                    original
                        .launch
                        .recover_ipv4_dns_from_user_action(&self.runtime, end)
                        .await
                }
            }
        };
        let binding = tokio::select! {biased; _=self.user.wait_for(|v|*v)=>return Err(Failure::Cancelled), _=self.owner.wait_for(Option::is_some)=>return Err(Failure::OwnerChanged), result=submit=>result.map_err(|_|Failure::Backend)?,};
        if !original.matches(&binding) {
            return Err(Failure::OwnerChanged);
        }
        original
            .binding
            .set(binding.clone())
            .map_err(|_| Failure::CleanupPending)?;
        if recovery {
            use centeral_vpn::windows_adapter_protocol::Ipv4DnsRecoveryOutcome;
            loop {
                if self.cancelled() {
                    return Err(Failure::Cancelled);
                }
                if Instant::now() >= end {
                    return Err(Failure::WindowsDnsCleanupNeeded);
                }
                match self
                    .runtime
                    .windows_ipv4_dns_recovery_status(&binding)
                    .map_err(|_| Failure::Provider)?
                {
                    Some(Ipv4DnsRecoveryOutcome::Reconciled) => {
                        let (_, revoked) = watch::channel(true);
                        return Ok(Started::Recovered(client::retain_windows_operation(
                            sdk,
                            peer.clone(),
                            revoked,
                            Box::new(Lifetime::new(original)),
                        )));
                    }
                    Some(Ipv4DnsRecoveryOutcome::Declined) => return Err(Failure::Cancelled),
                    Some(Ipv4DnsRecoveryOutcome::Pending) => {
                        return Err(Failure::WindowsDnsCleanupNeeded);
                    }
                    None => sleep(Duration::from_millis(100)).await,
                }
            }
        }
        let revocation = self
            .runtime
            .windows_ipv4_activation_revocation(&binding)
            .map_err(|_| Failure::OwnerChanged)?;
        let mut guard = client::retain_windows_operation(
            sdk,
            peer.clone(),
            revocation,
            Box::new(Lifetime::new(original.clone())),
        );
        loop {
            if self.cancelled() {
                return Err(Failure::Cancelled);
            }
            if Instant::now() >= end {
                return Err(Failure::HandshakeTimeout);
            }
            use super::windows_adapter_stage::WindowsIpv4ActivationStatus as Phase;
            match self.runtime.windows_ipv4_activation_status(&binding) {
                Ok(Phase::CleanupNeeded) => return Err(Failure::WindowsDnsCleanupNeeded),
                Ok(Phase::DnsJournalInaccessible) => {
                    return Err(Failure::WindowsDnsJournalInaccessible);
                }
                Ok(Phase::Declined) => return Err(Failure::Cancelled),
                Ok(Phase::Unavailable) => {
                    return Err(Failure::DnsPolicyUnavailable {
                        policy: original.intent.configuration.dns_policy,
                    });
                }
                _ => {}
            }
            match original
                .launch
                .original_status(end)
                .await
                .map_err(|_| Failure::Provider)?
            {
                Some(status) if status.binding != binding => return Err(Failure::OwnerChanged),
                Some(status) if status.phase == UnderlayPhase::Ready => break,
                Some(status)
                    if matches!(
                        status.phase,
                        UnderlayPhase::Preparing
                            | UnderlayPhase::WaitingForHelper
                            | UnderlayPhase::Protecting
                    ) => {}
                _ => return Err(Failure::UnsupportedExclusion),
            }
            sleep(Duration::from_millis(100)).await;
        }
        guard
            .verify_windows_socket_protection(&original.intent, &binding)
            .await?;
        Ok(Started::Protected(guard))
    }
}
impl WindowsReviewedActivation for Activation {
    async fn cleanup_needed(
        &mut self,
        sdk: Arc<Client>,
        peer: &SessionPeerRecord,
        identity: WindowsUnderlayProviderIdentity,
        intent: PrepareUnderlay,
    ) -> Protection {
        if !self
            .options
            .as_ref()
            .is_some_and(|o| matches!(o.action, WindowsExitAction::RecoverPreviousDns))
        {
            return Protection::Failed {
                failure: Failure::WindowsDnsCleanupNeeded,
                retained: None,
            };
        }
        self.activate(sdk, peer, identity, intent).await
    }
    async fn activate(
        &mut self,
        sdk: Arc<Client>,
        peer: &SessionPeerRecord,
        identity: WindowsUnderlayProviderIdentity,
        intent: PrepareUnderlay,
    ) -> Protection {
        match self.start(sdk.clone(), peer, identity, intent).await {
            Ok(Started::Protected(guard)) => Protection::Ready(guard),
            Ok(Started::Recovered(guard)) => Protection::PreviousDnsRestored(guard),
            Err(failure) => Protection::Failed {
                failure,
                retained: self.shared.get().map(|original| {
                    let (_, revoked) = watch::channel(true);
                    client::retain_windows_operation(
                        sdk,
                        peer.clone(),
                        revoked,
                        Box::new(Lifetime::new(original.clone())),
                    )
                }),
            },
        }
    }
}

struct Lifetime {
    original: Arc<Original>,
    closed: Option<UnderlayStatus>,
    joined: bool,
}
impl Lifetime {
    fn new(original: Arc<Original>) -> Self {
        Self {
            original,
            closed: None,
            joined: false,
        }
    }
}
impl ExclusionLifetime for Lifetime {
    fn release(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>> {
        Box::pin(async move {
            let end = Instant::now() + WAIT;
            if !self.joined {
                let exit = self
                    .original
                    .launch
                    .stop_and_join(end)
                    .await
                    .map_err(|_| Failure::CleanupPending)?;
                if exit.is_some_and(|s| !s.success()) {
                    self.original.helper_failed.store(true, Ordering::Release);
                }
                self.joined = true;
            }
            let observed = self
                .original
                .launch
                .original_status(end)
                .await
                .map_err(|_| Failure::Provider)?;
            match observed {
                Some(s)
                    if s.phase == UnderlayPhase::Closed
                        && !s.cleanup_pending
                        && self.original.matches(&s.binding)
                        && self.original.binding.get().is_none_or(|b| b == &s.binding) =>
                {
                    self.closed = Some(s);
                    Ok(true)
                }
                None if self
                    .original
                    .launch
                    .verified_no_prepare_after_join(end)
                    .await
                    .map_err(|_| Failure::Provider)? =>
                {
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }
    fn closed_status(&self) -> Option<UnderlayStatus> {
        self.closed.clone()
    }
    fn retire_after_session(&mut self) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + '_>> {
        Box::pin(async move {
            if !self.joined {
                return Ok(false);
            }
            let i = &self.original.intent;
            let r = RetireUnderlayOperationsThrough {
                provider_instance_id: i.provider_instance_id.clone(),
                provider_generation: i.provider_generation,
                namespace: i.operation_id.namespace.clone(),
                through: i.operation_id.sequence,
            };
            let query = UnderlayRetirementQuery {
                provider_instance_id: r.provider_instance_id.clone(),
                provider_generation: r.provider_generation,
                namespace: r.namespace.clone(),
            };
            let _ = timeout(
                WAIT,
                self.original
                    .sdk
                    .retire_windows_underlay_operations_through(r),
            )
            .await;
            let observed = timeout(
                WAIT,
                self.original.sdk.windows_underlay_retired_through(query),
            )
            .await
            .map_err(|_| Failure::HandshakeTimeout)?
            .map_err(|_| Failure::Provider)?;
            Ok(observed >= i.operation_id.sequence)
        })
    }
}

fn stop_failure(reason: client::DisconnectIntent) -> Failure {
    match reason {
        client::DisconnectIntent::DisableRequested => Failure::Cancelled,
        client::DisconnectIntent::TransportLost => Failure::OwnerChanged,
    }
}
impl ClientRouteBackend for Network {
    type Lease = WindowsExitLease;
    async fn acquire(
        &mut self,
        network: &ExitNetwork,
        proof: &TransportExclusionGuard,
        stop: StopContext,
        deadline: Instant,
    ) -> Acquisition<Self::Lease> {
        use super::windows_adapter_stage::WindowsIpv4ActivationStatus as Phase;
        let Some(original) = self.shared.get().cloned() else {
            return Acquisition::Failed {
                failure: Failure::Backend,
                cleanup: None,
            };
        };
        let Some(binding) = original.binding.get().cloned() else {
            return Acquisition::Failed {
                failure: Failure::CleanupPending,
                cleanup: None,
            };
        };
        let lease = WindowsExitLease { original, binding };
        let failure = loop {
            if let Some(reason) = stop.reason() {
                break stop_failure(reason);
            }
            if Instant::now() >= deadline {
                break Failure::HandshakeTimeout;
            }
            if !proof.valid_for_underlay(&lease.binding)
                || lease.original.intent.configuration.network != *network
            {
                break Failure::OwnerChanged;
            }
            match lease
                .original
                .runtime
                .windows_ipv4_activation_status(&lease.binding)
            {
                Ok(Phase::EffectiveIpv4 { source, sample, .. })
                    if source == network.ipv4 && Some(sample) == lease.original.sample =>
                {
                    return Acquisition::Ready(lease);
                }
                Ok(Phase::AwaitingLocalDecision | Phase::OriginalProtected) => {}
                Ok(Phase::DnsJournalInaccessible) => break Failure::WindowsDnsJournalInaccessible,
                Ok(Phase::CleanupNeeded) => {
                    break Failure::WindowsDnsCleanupNeeded;
                }
                Ok(Phase::Unavailable) => {
                    break Failure::DnsPolicyUnavailable {
                        policy: lease.original.intent.configuration.dns_policy,
                    };
                }
                Ok(Phase::Declined) => break Failure::Cancelled,
                _ => break Failure::Backend,
            }
            tokio::select! {_=stop.clone().cancelled()=>break stop.reason().map(stop_failure).unwrap_or(Failure::OwnerChanged),_=sleep(Duration::from_millis(50))=>{}}
        };
        Acquisition::Failed {
            failure,
            cleanup: Some(lease),
        }
    }
}
impl ClientNetworkLease for WindowsExitLease {
    fn windows_packet_forwarder(
        &self,
        activation: &WindowsForwardingActivation,
    ) -> io::Result<Option<mpsc::Sender<WindowsPacketHandoff>>> {
        self.original
            .runtime
            .register_windows_packet_forwarder(&self.binding, activation)
            .map(Some)
            .map_err(io::Error::other)
    }
    fn stop_packets(&self) {
        self.original
            .runtime
            .stop_windows_ipv4_packets(&self.binding);
    }
    async fn recv(&self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
    async fn send(&self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
    async fn suspend_forwarding(&mut self) -> Suspension {
        self.original
            .runtime
            .suspend_windows_ipv4_activation(&self.binding, Instant::now() + WAIT)
            .await
            .unwrap_or_default()
    }
    async fn shutdown(&mut self) -> RouteClosure {
        self.original
            .runtime
            .retire_windows_ipv4_activation(&self.binding, Instant::now() + WAIT)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }
    async fn finish_after_exclusion(
        &mut self,
        proof: &ReleasedUnderlayProof,
    ) -> Option<RouteClosure> {
        if !proof.valid_for(&self.binding) {
            return None;
        }
        self.original
            .runtime
            .retire_windows_ipv4_activation(&self.binding, Instant::now() + WAIT)
            .await
            .ok()
            .flatten()
    }
    fn lifecycle_failed(&self) -> bool {
        self.original.helper_failed.load(Ordering::Acquire)
    }
}
