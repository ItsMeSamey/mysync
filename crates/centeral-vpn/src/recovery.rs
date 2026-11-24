//! Restart cleanup for one durably bound VPN operation; never opens a session.
//! A genuine original Provider Closed receipt covers route/DNS cleanup, TUN and
//! mark release, UDX coverage release, terminal helper allocation and joined
//! Provider/listener workers. Retiring that exact prefix also prevents delayed
//! Prepare from reapplying it. The prior GUI's Child::wait result is separate and
//! cannot be reconstructed by this module, by EOF, or by process absence.
#![forbid(unsafe_code)]

use crate::client::{AdmissionJournal, ProviderBinding};
use crate::journal::{
    OwnedAdmissionJournal, PendingRecord, RecoveryProgress, SessionRetirementEvidence,
};
use centeral_sdk::protocol::{SessionOperationId, SessionRecord, SessionStatus};
use centeral_sdk::underlay::{
    LeaseBinding, RetireUnderlayOperationsThrough, UnderlayPhase, UnderlayProviderIdentity,
    UnderlayQuery, UnderlayRetirementQuery, UnderlayStatus,
};
use centeral_sdk::{Client, Error};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::OnceCell;

const RPC_WAIT: Duration = Duration::from_secs(3);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryState {
    NoPending,
    Observed,
    Closed,
}
#[derive(Clone, Debug)]
pub struct RecoveryOutcome {
    pub state: RecoveryState,
    pub operation: Option<SessionOperationId>,
    pub provider: Option<ProviderBinding>,
    pub evidence: Option<RecoveryProgress>,
    pub local_network_and_admission_closed: bool,
    /// Always false for this restarted GUI. It is not a remaining live-resource
    /// gate once the complete authenticated network/admission barriers exist.
    pub original_child_join_observed: bool,
}
impl RecoveryOutcome {
    fn from_pending(pending: &PendingRecord, state: RecoveryState) -> Self {
        Self {
            state,
            operation: Some(pending.operation.clone()),
            provider: pending.provider.clone(),
            evidence: Some(pending.recovery.clone()),
            local_network_and_admission_closed: state == RecoveryState::Closed,
            original_child_join_observed: false,
        }
    }
    fn none() -> Self {
        Self {
            state: RecoveryState::NoPending,
            operation: None,
            provider: None,
            evidence: None,
            local_network_and_admission_closed: false,
            original_child_join_observed: false,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryError {
    Journal,
    LegacyUnbound,
    ProviderUnavailable,
    ProviderChanged,
    SessionMismatch,
    UnderlayMismatch,
    InconsistentHistory,
    NetworkCleanupPending,
    SessionCleanupPending,
    UnderlayRetirementPending,
    SessionRetirementPending,
}
impl std::fmt::Display for RecoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Journal => "VPN recovery history needs attention; its operation remains retained",
            Self::LegacyUnbound => {
                "This VPN session requires its original connection owner to finish cleanup"
            }
            Self::ProviderUnavailable => {
                "The original connection service is unavailable; VPN cleanup remains pending"
            }
            Self::ProviderChanged => "VPN cleanup requires the original connection service",
            Self::SessionMismatch | Self::UnderlayMismatch | Self::InconsistentHistory => {
                "The saved VPN session could not be matched safely; its state was preserved"
            }
            Self::NetworkCleanupPending => "VPN network cleanup is still pending",
            Self::SessionCleanupPending => "The VPN connection is still closing",
            Self::UnderlayRetirementPending | Self::SessionRetirementPending => {
                "VPN shutdown confirmation is still pending"
            }
        })
    }
}
impl std::error::Error for RecoveryError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RpcError {
    Unavailable,
    SessionRetired,
}
fn rpc_error(error: Error) -> RpcError {
    match error {
        Error::Rejected { code, .. } if code == "operation_retired" => RpcError::SessionRetired,
        _ => RpcError::Unavailable,
    }
}
trait RecoveryApi: Send + Sync {
    fn app_id(&self) -> &str;
    fn identity(&self) -> impl Future<Output = Result<UnderlayProviderIdentity, RpcError>> + Send;
    fn session(
        &self,
        operation: SessionOperationId,
    ) -> impl Future<Output = Result<Option<SessionRecord>, RpcError>> + Send;
    fn underlay(
        &self,
        query: UnderlayQuery,
    ) -> impl Future<Output = Result<Option<UnderlayStatus>, RpcError>> + Send;
    fn underlay_retired(
        &self,
        query: UnderlayRetirementQuery,
    ) -> impl Future<Output = Result<u64, RpcError>> + Send;
    fn stop_underlay(
        &self,
        binding: LeaseBinding,
    ) -> impl Future<Output = Result<UnderlayStatus, RpcError>> + Send;
    fn close_session(&self, id: &str) -> impl Future<Output = Result<(), RpcError>> + Send;
    fn retire_underlay(
        &self,
        request: RetireUnderlayOperationsThrough,
    ) -> impl Future<Output = Result<(), RpcError>> + Send;
    fn retire_session(
        &self,
        operation: &SessionOperationId,
    ) -> impl Future<Output = Result<(), RpcError>> + Send;
}
struct SdkApi {
    source: Arc<Client>,
    pinned: OnceCell<Client>,
}
impl SdkApi {
    async fn pinned(&self) -> Result<&Client, RpcError> {
        self.pinned
            .get_or_try_init(|| async {
                self.source
                    .pin_provider_generation()
                    .await
                    .map_err(rpc_error)
            })
            .await
    }
}
impl RecoveryApi for SdkApi {
    fn app_id(&self) -> &str {
        self.source.app_id()
    }
    async fn identity(&self) -> Result<UnderlayProviderIdentity, RpcError> {
        self.pinned()
            .await?
            .underlay_provider_identity()
            .await
            .map_err(rpc_error)
    }
    async fn session(
        &self,
        operation: SessionOperationId,
    ) -> Result<Option<SessionRecord>, RpcError> {
        self.pinned()
            .await?
            .session_operation(operation)
            .await
            .map_err(rpc_error)
    }
    async fn underlay(&self, query: UnderlayQuery) -> Result<Option<UnderlayStatus>, RpcError> {
        self.pinned()
            .await?
            .underlay_status(query)
            .await
            .map_err(rpc_error)
    }
    async fn underlay_retired(&self, query: UnderlayRetirementQuery) -> Result<u64, RpcError> {
        self.pinned()
            .await?
            .underlay_retired_through(query)
            .await
            .map_err(rpc_error)
    }
    async fn stop_underlay(&self, binding: LeaseBinding) -> Result<UnderlayStatus, RpcError> {
        self.pinned()
            .await?
            .stop_underlay(binding)
            .await
            .map_err(rpc_error)
    }
    async fn close_session(&self, id: &str) -> Result<(), RpcError> {
        self.pinned()
            .await?
            .close_session(id)
            .await
            .map_err(rpc_error)
    }
    async fn retire_underlay(
        &self,
        request: RetireUnderlayOperationsThrough,
    ) -> Result<(), RpcError> {
        self.pinned()
            .await?
            .retire_underlay_operations_through(request)
            .await
            .map_err(rpc_error)
    }
    async fn retire_session(&self, operation: &SessionOperationId) -> Result<(), RpcError> {
        self.pinned()
            .await?
            .retire_session_operations_through(&operation.namespace, operation.sequence)
            .await
            .map_err(rpc_error)
    }
}
async fn bounded<T>(future: impl Future<Output = Result<T, RpcError>>) -> Result<T, RpcError> {
    tokio::time::timeout(RPC_WAIT, future)
        .await
        .map_err(|_| RpcError::Unavailable)?
}

/// One bounded reconciliation pass through ordinary authenticated APIs. The
/// caller retains the journal lock and repeats this same operation when pending.
/// `disable=false` performs no Stop, Close, or retirement RPC, preserving the
/// fail-closed transport-loss policy. This function never calls Open or Prepare.
pub async fn recover(
    source: Arc<Client>,
    journal: Arc<OwnedAdmissionJournal>,
    disable: bool,
) -> Result<RecoveryOutcome, RecoveryError> {
    let api = SdkApi {
        source,
        pinned: OnceCell::new(),
    };
    recover_with(&api, &journal, disable).await
}
async fn persist(
    journal: &OwnedAdmissionJournal,
    pending: &PendingRecord,
) -> Result<(), RecoveryError> {
    journal
        .record_recovery(&pending.operation, pending.recovery.clone())
        .await
        .map_err(|_| RecoveryError::Journal)
}
fn query(pending: &PendingRecord, provider: &ProviderBinding) -> UnderlayQuery {
    UnderlayQuery {
        provider_instance_id: provider.identity.provider_instance_id.clone(),
        provider_generation: provider.identity.provider_generation,
        operation_id: pending.operation.clone(),
    }
}
fn watermark_query(pending: &PendingRecord, provider: &ProviderBinding) -> UnderlayRetirementQuery {
    UnderlayRetirementQuery {
        provider_instance_id: provider.identity.provider_instance_id.clone(),
        provider_generation: provider.identity.provider_generation,
        namespace: pending.operation.namespace.clone(),
    }
}
fn observe_underlay(
    pending: &mut PendingRecord,
    status: UnderlayStatus,
) -> Result<(), RecoveryError> {
    if !pending.matches_underlay(&status) {
        return Err(RecoveryError::UnderlayMismatch);
    }
    if let Some(previous) = &pending.recovery.underlay {
        if previous.binding != status.binding {
            return Err(RecoveryError::UnderlayMismatch);
        }
        if previous.phase == UnderlayPhase::Closed {
            if status.phase != UnderlayPhase::Closed || status.cleanup_pending {
                return Err(RecoveryError::InconsistentHistory);
            }
            return Ok(()); // Retain the first actual terminal receipt unchanged.
        }
    }
    pending.session_id = Some(status.binding.session_id.clone());
    pending.recovery.underlay = Some(status);
    Ok(())
}
fn observe_session(
    pending: &mut PendingRecord,
    session: SessionRecord,
) -> Result<(), RecoveryError> {
    if !pending.matches_session(&session) {
        return Err(RecoveryError::SessionMismatch);
    }
    if let Some(previous) = &pending.recovery.session {
        let mut expected = previous.clone();
        expected.status = session.status;
        if expected != session {
            return Err(RecoveryError::SessionMismatch);
        }
        if terminal(previous.status) && !terminal(session.status) {
            return Err(RecoveryError::InconsistentHistory);
        }
    }
    pending.session_id = Some(session.id.clone());
    pending.recovery.session = Some(session);
    Ok(())
}
fn terminal(status: SessionStatus) -> bool {
    matches!(status, SessionStatus::Closed | SessionStatus::Rejected)
}
async fn finish(
    journal: &OwnedAdmissionJournal,
    pending: &PendingRecord,
) -> Result<RecoveryOutcome, RecoveryError> {
    if !pending.recovery.admission_closed(&pending.operation) {
        return Err(RecoveryError::InconsistentHistory);
    }
    persist(journal, pending).await?;
    journal
        .retired(&pending.operation)
        .await
        .map_err(|_| RecoveryError::Journal)?;
    Ok(RecoveryOutcome::from_pending(
        pending,
        RecoveryState::Closed,
    ))
}
async fn recover_with(
    api: &impl RecoveryApi,
    journal: &OwnedAdmissionJournal,
    disable: bool,
) -> Result<RecoveryOutcome, RecoveryError> {
    journal
        .reconcile_write()
        .await
        .map_err(|_| RecoveryError::Journal)?;
    let Some(mut pending) = journal
        .pending()
        .await
        .map_err(|_| RecoveryError::Journal)?
    else {
        let receipt = journal
            .latest_retirement()
            .await
            .map_err(|_| RecoveryError::Journal)?;
        return Ok(match receipt {
            Some(receipt)
                if receipt.retired.provider.is_some()
                    && receipt
                        .retired
                        .recovery
                        .admission_closed(&receipt.retired.operation) =>
            {
                RecoveryOutcome::from_pending(&receipt.retired, RecoveryState::Closed)
            }
            _ => RecoveryOutcome::none(),
        });
    };
    let provider = pending
        .provider
        .clone()
        .ok_or(RecoveryError::LegacyUnbound)?;
    if api.app_id() != provider.app_id || !provider.valid_for(&pending.intent().request) {
        return Err(RecoveryError::ProviderChanged);
    }
    let live = bounded(api.identity())
        .await
        .map_err(|_| RecoveryError::ProviderUnavailable)?;
    if live != provider.identity {
        return Err(RecoveryError::ProviderChanged);
    }

    let status = bounded(api.underlay(query(&pending, &provider)))
        .await
        .map_err(|_| RecoveryError::ProviderUnavailable)?;
    if let Some(status) = status {
        observe_underlay(&mut pending, status)?;
    }
    let through = bounded(api.underlay_retired(watermark_query(&pending, &provider)))
        .await
        .map_err(|_| RecoveryError::ProviderUnavailable)?;
    if through >= pending.operation.sequence {
        pending.recovery.underlay_retired_through = Some(through);
    } else if pending.recovery.underlay_retired_through.is_some() {
        return Err(RecoveryError::InconsistentHistory);
    }
    let mut session_retired = false;
    let mut session_observed = false;
    match bounded(api.session(pending.operation.clone())).await {
        Ok(Some(session)) => {
            observe_session(&mut pending, session)?;
            session_observed = true;
        }
        Ok(None) => {
            if pending.session_id.is_some() {
                return Err(RecoveryError::InconsistentHistory);
            }
        }
        Err(RpcError::SessionRetired) => session_retired = true,
        Err(_) => return Err(RecoveryError::ProviderUnavailable),
    }
    if pending.recovery.session_retired.is_some() && !session_retired {
        return Err(RecoveryError::InconsistentHistory);
    }
    if session_retired && pending.recovery.underlay_retired_through.is_some() {
        if pending.recovery.session_retired.is_none() {
            pending.recovery.session_retired = Some(SessionRetirementEvidence::ObservedBarrier);
        }
        return finish(journal, &pending).await;
    }
    persist(journal, &pending).await?;
    if !disable {
        return Ok(RecoveryOutcome::from_pending(
            &pending,
            RecoveryState::Observed,
        ));
    }
    pending.recovery.disable_requested = true;
    persist(journal, &pending).await?; // durable explicit-disable intent before any mutation

    if pending.recovery.underlay_retired_through.is_none()
        && let Some(status) = pending.recovery.underlay.clone()
    {
        if status.phase != UnderlayPhase::Closed || status.cleanup_pending {
            let stopped = bounded(api.stop_underlay(status.binding))
                .await
                .map_err(|_| RecoveryError::NetworkCleanupPending)?;
            observe_underlay(&mut pending, stopped)?;
            persist(journal, &pending).await?;
            let observed = bounded(api.underlay(query(&pending, &provider)))
                .await
                .map_err(|_| RecoveryError::NetworkCleanupPending)?;
            let observed = observed.ok_or(RecoveryError::NetworkCleanupPending)?;
            observe_underlay(&mut pending, observed)?;
            persist(journal, &pending).await?;
        }
        if !pending
            .recovery
            .underlay
            .as_ref()
            .is_some_and(|status| status.phase == UnderlayPhase::Closed && !status.cleanup_pending)
        {
            return Err(RecoveryError::NetworkCleanupPending);
        }
    }
    if !session_retired && session_observed {
        let observed = pending
            .recovery
            .session
            .as_ref()
            .ok_or(RecoveryError::SessionMismatch)?;
        if !terminal(observed.status) {
            bounded(api.close_session(&observed.id))
                .await
                .map_err(|_| RecoveryError::SessionCleanupPending)?;
            match bounded(api.session(pending.operation.clone())).await {
                Ok(Some(session)) => observe_session(&mut pending, session)?,
                Err(RpcError::SessionRetired) => session_retired = true,
                _ => return Err(RecoveryError::SessionCleanupPending),
            }
            persist(journal, &pending).await?;
        }
        if !session_retired
            && !pending
                .recovery
                .session
                .as_ref()
                .is_some_and(|session| terminal(session.status))
        {
            return Err(RecoveryError::SessionCleanupPending);
        }
    }
    if pending.recovery.underlay_retired_through.is_none() {
        let retirement = RetireUnderlayOperationsThrough {
            provider_instance_id: provider.identity.provider_instance_id.clone(),
            provider_generation: provider.identity.provider_generation,
            namespace: pending.operation.namespace.clone(),
            through: pending.operation.sequence,
        };
        // This also fences an absent Prepare. A racing live actor rejects the
        // retirement; the next pass queries that original actor instead of replaying it.
        bounded(api.retire_underlay(retirement))
            .await
            .map_err(|_| RecoveryError::UnderlayRetirementPending)?;
        let through = bounded(api.underlay_retired(watermark_query(&pending, &provider)))
            .await
            .map_err(|_| RecoveryError::UnderlayRetirementPending)?;
        if through < pending.operation.sequence {
            return Err(RecoveryError::UnderlayRetirementPending);
        }
        pending.recovery.underlay_retired_through = Some(through);
        persist(journal, &pending).await?;
    }
    if session_retired {
        pending.recovery.session_retired = Some(SessionRetirementEvidence::ObservedBarrier);
    } else {
        pending.recovery.session_retire_requested = true;
        persist(journal, &pending).await?;
        bounded(api.retire_session(&pending.operation))
            .await
            .map_err(|_| RecoveryError::SessionRetirementPending)?;
        // A success response is a barrier; still query the same operation so a
        // contradictory current record cannot be mistaken for closure.
        match bounded(api.session(pending.operation.clone())).await {
            Err(RpcError::SessionRetired) => {
                pending.recovery.session_retired = Some(SessionRetirementEvidence::Acknowledged)
            }
            _ => return Err(RecoveryError::SessionRetirementPending),
        }
    }
    finish(journal, &pending).await
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
