//! Session-operation RPC orchestration. Journal ownership outlives every uncertain call.
use super::operation_journal::{Handle, Intent, Journal, RetirementEvidence, Scope};
use super::{APP_ID, Context, PROTOCOL};
use centeral_sdk::{
    Client,
    protocol::{SessionOperationId, SessionRecord, SessionStatus, SessionTransport, Target},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub(crate) struct Failure {
    pub code: Option<String>,
    pub message: String,
}
impl From<centeral_sdk::Error> for Failure {
    fn from(error: centeral_sdk::Error) -> Self {
        let code = match &error {
            centeral_sdk::Error::Rejected { code, .. } => Some(code.clone()),
            _ => None,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }
}
impl Failure {
    fn is(&self, code: &str) -> bool {
        self.code.as_deref() == Some(code)
    }
}

pub(crate) trait SessionApi: Sync {
    fn current_identity(&self) -> impl Future<Output = Result<(String, String), Failure>> + Send;
    fn admit(
        &self,
        operation: SessionOperationId,
        target: Target,
        metadata: BTreeMap<String, String>,
    ) -> impl Future<Output = Result<SessionRecord, Failure>> + Send;
    fn query(
        &self,
        operation: SessionOperationId,
    ) -> impl Future<Output = Result<Option<SessionRecord>, Failure>> + Send;
    fn close(&self, id: &str) -> impl Future<Output = Result<(), Failure>> + Send;
    fn retire(
        &self,
        namespace: &str,
        sequence: u64,
    ) -> impl Future<Output = Result<(), Failure>> + Send;
}
impl SessionApi for Client {
    async fn current_identity(&self) -> Result<(String, String), Failure> {
        let account = Client::identity(self).await.map_err(Failure::from)?.0;
        let devices = self
            .devices()
            .await
            .map_err(Failure::from)?
            .into_iter()
            .filter(|device| device.current && !device.revoked)
            .collect::<Vec<_>>();
        if devices.len() != 1 {
            return Err(Failure {
                code: None,
                message: "The current Provider device cannot be identified uniquely".into(),
            });
        }
        Ok((account, devices[0].id.clone()))
    }
    async fn admit(
        &self,
        operation: SessionOperationId,
        target: Target,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord, Failure> {
        self.open_session_idempotent(
            operation,
            target,
            PROTOCOL,
            SessionTransport::ReliableStream,
            metadata,
        )
        .await
        .map_err(Failure::from)
    }
    async fn query(&self, operation: SessionOperationId) -> Result<Option<SessionRecord>, Failure> {
        self.session_operation(operation)
            .await
            .map_err(Failure::from)
    }
    async fn close(&self, id: &str) -> Result<(), Failure> {
        self.close_session(id).await.map_err(Failure::from)
    }
    async fn retire(&self, namespace: &str, sequence: u64) -> Result<(), Failure> {
        self.retire_session_operations_through(namespace, sequence)
            .await
            .map_err(Failure::from)
    }
}

pub(super) fn endpoint_marker(context: &Context) -> String {
    let mut digest = Sha256::new();
    digest.update(b"centeral.files.pinned-provider.v1\0");
    digest.update(context.endpoint.port.to_le_bytes());
    digest.update(context.endpoint.token.as_bytes());
    hex::encode(digest.finalize())
}
pub(super) async fn live_scope(api: &impl SessionApi, context: &Context) -> Result<Scope, String> {
    let (account_id, device_id) = api
        .current_identity()
        .await
        .map_err(|error| error.message)?;
    if account_id != context.account_id {
        return Err("The Provider account changed before file-transfer admission".into());
    }
    Ok(Scope {
        account_id,
        device_id,
        endpoint_marker: endpoint_marker(context),
    })
}
async fn verify_scope(api: &impl SessionApi, scope: &Scope) -> Result<(), String> {
    let (account, device) = api
        .current_identity()
        .await
        .map_err(|error| error.message)?;
    if account != scope.account_id || device != scope.device_id {
        return Err(
            "The Provider account or device changed; retain the original transfer recovery owner"
                .into(),
        );
    }
    Ok(())
}
fn validate_session(intent: &Intent, session: &SessionRecord) -> Result<(), String> {
    if session.id.is_empty()
        || session.owner_app != APP_ID
        || session.target != intent.target
        || session.protocol != PROTOCOL
        || session.transport != SessionTransport::ReliableStream
        || session.metadata != intent.metadata
    {
        return Err(
            "The Provider session does not match the durable file-transfer operation".into(),
        );
    }
    if intent.observed.as_ref().is_some_and(|previous| {
        previous.id != session.id || previous.created_at != session.created_at
    }) {
        return Err(
            "The Provider returned a different session for the same durable operation".into(),
        );
    }
    Ok(())
}
fn same_owner(left: &Scope, right: &Scope) -> bool {
    left.account_id == right.account_id && left.device_id == right.device_id
}
fn same_generation(intent: &Intent, current: &Scope) -> bool {
    same_owner(&intent.origin, current)
        && (intent.origin.endpoint_marker == current.endpoint_marker
            || intent.verified_scope.as_ref().is_some_and(|scope| {
                same_owner(scope, current) && scope.endpoint_marker == current.endpoint_marker
            }))
}
fn retired_barrier_is_evidence(intent: &Intent, current: &Scope) -> bool {
    // The durable Retire intent predates this read. No new-generation mutation
    // is performed to manufacture the barrier being used as evidence.
    same_owner(&intent.origin, current)
        && intent
            .retire_intent
            .as_ref()
            .is_some_and(|scope| same_owner(scope, &intent.origin))
}

/// Allocate and flush one exact intent before the first admission RPC.
/// Any error leaves its operation reserved; the caller must settle it before another open.
#[cfg(test)]
pub(super) async fn admit(
    journal: &Journal,
    api: &impl SessionApi,
    scope: &Scope,
    transfer_id: String,
    target: Target,
    metadata: BTreeMap<String, String>,
) -> Result<(Handle, SessionRecord), String> {
    admit_guarded(
        journal,
        api,
        scope,
        transfer_id,
        target,
        metadata,
        &AtomicBool::new(false),
    )
    .await
}
pub(super) async fn admit_guarded(
    journal: &Journal,
    api: &impl SessionApi,
    scope: &Scope,
    transfer_id: String,
    target: Target,
    metadata: BTreeMap<String, String>,
    stop: &AtomicBool,
) -> Result<(Handle, SessionRecord), String> {
    if stop.load(Ordering::SeqCst) {
        return Err("File transfers are shutting down".into());
    }
    journal.reconcile_write().await?;
    verify_scope(api, scope).await?;
    let intent = journal
        .begin(transfer_id, target, metadata, scope.clone())
        .await?;
    verify_scope(api, scope).await?;
    if stop.load(Ordering::SeqCst) {
        return Err(
            "File transfers stopped before session admission; retained intent needs retirement"
                .into(),
        );
    }
    let result = api
        .admit(
            intent.handle.operation.clone(),
            intent.target.clone(),
            intent.metadata.clone(),
        )
        .await;
    let session = match result {
        Ok(session) => session,
        Err(error) => {
            return Err(format!(
                "File-session admission is unresolved; its durable operation is retained: {}",
                error.message
            ));
        }
    };
    // Keep the actual returned identifier even when persistence or validation fails.
    journal.observe(&intent.handle, session.clone()).await?;
    validate_session(&intent, &session)?;
    journal.mark_verified(&intent.handle, scope.clone()).await?;
    Ok((intent.handle, session))
}

/// Close/retire an earlier attempt before a fresh stream decoder or admission is created.
/// This proves local admission closure, not remote delivery or destination cleanup.
pub(super) async fn settle_transfer(
    journal: &Journal,
    api: &impl SessionApi,
    scope: &Scope,
    transfer_id: &str,
) -> Result<(), String> {
    reconcile_or_close(journal, api, scope).await?;
    if let Some(intent) = journal.pending_for_transfer(transfer_id).await? {
        settle(journal, api, scope, intent.handle).await?;
    }
    Ok(())
}
/// Exact recovery lane only. Unlike the legacy aggregate close-only fallback,
/// an interrupted journal write cannot cause another pending lane to be
/// inspected or closed by this old-offer cleanup owner.
pub(super) async fn settle_exact_retained(journal:&Journal,api:&impl SessionApi,current:&Scope,expected:&Intent)->Result<(),String>{
    journal.reconcile_write().await?;
    if journal.pending_for_transfer(&expected.transfer_id).await?.as_ref()!=Some(expected){
        return Err("Original retained operation changed before retirement".into());
    }
    settle(journal,api,current,expected.handle.clone()).await
}
pub(super) async fn settle_all(
    journal: &Journal,
    api: &impl SessionApi,
    scope: &Scope,
) -> Result<(), String> {
    reconcile_or_close(journal, api, scope).await?;
    let mut errors = Vec::new();
    for intent in journal.pending().await? {
        if let Err(error) = settle(journal, api, scope, intent.handle).await {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "File-session operation cleanup remains pending: {}",
            errors.join("; ")
        ))
    }
}
async fn reconcile_or_close(
    journal: &Journal,
    api: &impl SessionApi,
    scope: &Scope,
) -> Result<(), String> {
    let Err(storage_error) = journal.reconcile_write().await else {
        return Ok(());
    };
    // A successful Close cannot repair uncertain durable state. Keep the owner
    // and the original storage failure even when every observed session closes.
    if let Err(error) = verify_scope(api, scope).await {
        return Err(format!(
            "{storage_error}; close-only identity check: {error}"
        ));
    }
    let candidates = journal
        .cleanup_candidates()
        .await
        .map_err(|error| format!("{storage_error}; retained cleanup evidence: {error}"))?;
    let mut errors = vec![storage_error];
    for intent in candidates {
        if !same_owner(&intent.origin, scope) {
            errors.push("Retained operation belongs to a different account or device".into());
            continue;
        }
        match api.query(intent.handle.operation.clone()).await {
            Ok(Some(session)) => {
                if let Err(error) = validate_session(&intent, &session) {
                    errors.push(error);
                    continue;
                }
                if let Err(error) = verify_scope(api, scope).await {
                    errors.push(error);
                    break;
                }
                if let Err(error) = api.close(&session.id).await {
                    errors.push(error.message);
                }
            }
            Ok(None) => {
                // An earlier observed exact session is safe to close only on
                // the same pinned generation; absence supplies no continuity.
                if same_generation(&intent, scope)
                    && let Some(session) = &intent.observed
                {
                    if let Err(error) = validate_session(&intent, session) {
                        errors.push(error);
                        continue;
                    }
                    if let Err(error) = verify_scope(api, scope).await {
                        errors.push(error);
                        break;
                    }
                    if let Err(error) = api.close(&session.id).await {
                        errors.push(error.message);
                    }
                }
            }
            Err(error) => errors.push(error.message),
        }
    }
    Err(format!(
        "Transfer storage remains unresolved after close-only cleanup: {}",
        errors.join("; ")
    ))
}

async fn settle(
    journal: &Journal,
    api: &impl SessionApi,
    current: &Scope,
    handle: Handle,
) -> Result<(), String> {
    verify_scope(api, current).await?;
    journal.mark_closing(&handle).await?;
    // An original Open can arrive between a missing query and retirement. A
    // bounded retry resolves that exact race; failure retains the same intent.
    for _ in 0..3 {
        let intent = journal
            .pending()
            .await?
            .into_iter()
            .find(|intent| intent.handle == handle)
            .ok_or("The retained operation disappeared before retirement")?;
        verify_scope(api, current).await?;
        match api.query(handle.operation.clone()).await {
            Ok(Some(session)) => {
                journal.observe(&handle, session.clone()).await?;
                validate_session(&intent, &session)?;
                journal.mark_verified(&handle, current.clone()).await?;
                if !matches!(
                    session.status,
                    SessionStatus::Closed | SessionStatus::Rejected
                ) {
                    verify_scope(api, current).await?;
                    api.close(&session.id).await.map_err(|error| {
                        format!(
                            "The observed file session still needs closure: {}",
                            error.message
                        )
                    })?;
                    continue; // Query the durable terminal record before retirement.
                }
            }
            Ok(None) => {
                if !same_generation(&intent, current) || intent.observed.is_some() {
                    return Err("No operation receipt exists in this Provider history. The original unresolved admission is retained; no replacement session was opened.".into());
                }
                // Same pinned owner, still-unobserved operation: retirement fences
                // a delayed original Open instead of treating None as successful closure.
            }
            Err(error) if error.is("operation_retired") => {
                if !retired_barrier_is_evidence(&intent, current) {
                    return Err("A retired response has no matching durable retirement intent; original operation ownership is retained".into());
                }
                journal
                    .finish_retired(
                        &handle,
                        current.clone(),
                        RetirementEvidence::RetiredBarrierObserved,
                    )
                    .await?;
                return Ok(());
            }
            Err(error) => {
                return Err(format!(
                    "Cannot reconcile the retained file-session operation: {}",
                    error.message
                ));
            }
        }
        // Only a same-generation missing receipt or an exact immutable SessionRecord
        // above permits this mutation. A replacement Provider returning None cannot.
        verify_scope(api, current).await?;
        journal.mark_retire_intent(&handle, current.clone()).await?;
        match api
            .retire(&handle.operation.namespace, handle.operation.sequence)
            .await
        {
            Ok(()) => {
                journal
                    .finish_retired(
                        &handle,
                        current.clone(),
                        RetirementEvidence::RetireAcknowledged,
                    )
                    .await?;
                return Ok(());
            }
            Err(error) if error.is("operation_active") => continue,
            Err(error) => {
                return Err(format!(
                    "Retirement outcome is unresolved; the same operation remains owned: {}",
                    error.message
                ));
            }
        }
    }
    Err("The original admission is still racing cleanup. Retry cleanup for this same operation; no replacement was created.".into())
}

#[cfg(test)]
#[path = "transfers_operation_driver_tests.rs"]
mod tests;
