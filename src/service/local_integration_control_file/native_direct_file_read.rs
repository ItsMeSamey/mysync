// SPDX-License-Identifier: MIT
//! Private source fragment for service/local_integration_control_file.rs.
//! The typed operation is captured once before the existing durable native
//! ledger admits the exact offer. All observation methods use the original
//! service owner + same operation and fixed historical FILE_APP only.
use super::*;
use centeral_sdk::{
    file_transfer::TransferOffer,
    protocol::{SessionOperationId, SessionPeerRecord, SessionWriteContext},
};
use std::{sync::Mutex as StdMutex, time::Duration};

pub(super) enum NativeFileQuery {
    Missing,
    Session(SessionRecord),
    Retired,
}
pub(super) struct NativeDirectFileRead {
    service: CenteralService,
    reviewed: ControlReviewedFileOwner,
    offer: TransferOffer,
    generation: String,
    operation: StdMutex<Option<SessionOperationId>>,
    scan_after: StdMutex<u64>,
}
impl NativeDirectFileRead {
    pub(super) fn new(
        service: CenteralService,
        reviewed: ControlReviewedFileOwner,
        offer: TransferOffer,
        generation: String,
    ) -> Result<Self, String> {
        offer.validate().map_err(|e| e.to_string())?;
        Ok(Self {
            service,
            reviewed,
            offer,
            generation,
            operation: StdMutex::new(None),
            scan_after: StdMutex::new(0),
        })
    }
    // Only the direct sender's existing owned Journal generates operation,
    // target, and metadata. External mode7 frames cannot supply operation ID.
    pub(super) fn claim_operation(
        &self,
        operation: &SessionOperationId,
        target: &Target,
        metadata: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        if !operation.is_valid()
            || target
                != &(Target::Device {
                    device_id: self.reviewed.peer.clone(),
                })
            || self.offer.metadata().map_err(|e| e.to_string())? != *metadata
        {
            return Err("Original Control file offer changed".into());
        }
        let mut slot = self
            .operation
            .lock()
            .map_err(|_| "Original Control file operation unavailable")?;
        if slot.is_some() {
            return Err("Original Control file operation already admitted".into());
        }
        *slot = Some(operation.clone());
        Ok(())
    }
    pub(super) fn operation(&self) -> Result<SessionOperationId, String> {
        self.operation
            .lock()
            .map_err(|_| "Original Control file operation unavailable")?
            .clone()
            .ok_or_else(|| "Original Control file operation not admitted".into())
    }
    // Cleanup must still settle the original durable ledger if its peer or
    // app registration is revoked. The native close/retire hooks bind the
    // original immutable offer and same account/local/provider generation;
    // active operations separately require the complete current review.
    fn same_generation(&self, state: &ServiceState) -> Result<(), String> {
        if state.local_public_key != self.reviewed.account
            || state.current_device_id != self.reviewed.local
        {
            return Err("Original Control file account or local device changed".into());
        }
        if state
            .session_write_generation
            .as_ref()
            .and_then(|g| g.current_for(&self.service.provider_write_generation))
            != Some(self.generation.as_str())
        {
            return Err("Original Control provider generation changed".into());
        }
        Ok(())
    }
    fn check(&self, state: &ServiceState) -> Result<(), String> {
        self.same_generation(state)?;
        self.reviewed
            .check_original_locked(&self.service, state)
            .map_err(str::to_string)
    }
    fn exact_session_locked(
        &self,
        state: &ServiceState,
        operation: &SessionOperationId,
        active: bool,
    ) -> Result<Option<SessionRecord>, String> {
        if active {
            self.check(state)?;
        } else {
            self.same_generation(state)?;
        }
        if self.operation()? != *operation {
            return Err("Original Control file operation changed".into());
        }
        let Some(namespace) = state
            .session_operations
            .get(FILE_APP)
            .and_then(|rows| rows.get(&operation.namespace))
        else {
            return Ok(None);
        };
        if namespace.native_owner != Some(session_operation::NativeSessionOwner::ControlFile) {
            return Err("Original Control file owner kind changed".into());
        }
        let Some(id) = namespace.sessions.get(&operation.sequence) else {
            return Ok(None);
        };
        let mut sessions = state
            .sessions
            .iter()
            .filter(|row| row.id == *id && row.owner_app == FILE_APP);
        let session = sessions
            .next()
            .ok_or("Original Control file session unavailable")?;
        if sessions.next().is_some()
            || !session_operation::native_file_operation(state, operation, session, &self.offer)
        {
            return Err("Original Control file session changed".into());
        }
        Ok(Some(session.clone()))
    }
    fn session_locked(&self, state: &ServiceState, id: &str) -> Result<SessionRecord, String> {
        let operation = self.operation()?;
        let row = self
            .exact_session_locked(state, &operation, true)?
            .ok_or("Original Control file session unavailable")?;
        if row.id != id {
            return Err("Original Control file session changed".into());
        }
        Ok(row)
    }
    pub(super) async fn identity(&self) -> Result<(String, String), String> {
        let state = self.service.state.lock().await;
        self.same_generation(&state)?;
        Ok((self.reviewed.account.clone(), self.reviewed.local.clone()))
    }
    pub(super) async fn registration(&self) -> Result<Option<AppRegistrationBinding>, String> {
        let state = self.service.state.lock().await;
        self.check(&state)?;
        Ok(Some(self.reviewed.registration.clone()))
    }
    pub(super) async fn devices(&self) -> Result<Vec<DeviceRecord>, String> {
        let state = self.service.state.lock().await;
        self.check(&state)?;
        Ok(state.devices.clone())
    }
    pub(super) async fn query(
        &self,
        operation: &SessionOperationId,
    ) -> Result<NativeFileQuery, String> {
        // `admit_guarded` may persist the original journal intent and see
        // cancellation before invoking admit. Its own cleanup query is then
        // the first exact operation ID observed by this single-use actor.
        // No external caller can name this journal operation; claiming it
        // only enables observation/retirement, never a fresh admission.
        if !operation.is_valid() {
            return Err("Original Control file operation invalid".into());
        }
        {
            let mut slot = self
                .operation
                .lock()
                .map_err(|_| "Original Control file operation unavailable")?;
            match slot.as_ref() {
                Some(original) if original != operation => {
                    return Err("Original Control file operation changed".into());
                }
                None => *slot = Some(operation.clone()),
                _ => {}
            }
        }
        let state = self.service.state.lock().await;
        self.same_generation(&state)?;
        if let Some(namespace) = state
            .session_operations
            .get(FILE_APP)
            .and_then(|rows| rows.get(&operation.namespace))
        {
            if namespace.native_owner != Some(session_operation::NativeSessionOwner::ControlFile) {
                return Err("Original Control file owner kind changed".into());
            }
            if namespace.retired_through >= operation.sequence {
                return Ok(NativeFileQuery::Retired);
            }
        }
        Ok(match self.exact_session_locked(&state, operation, false)? {
            Some(row) => NativeFileQuery::Session(row),
            None => NativeFileQuery::Missing,
        })
    }
    pub(super) async fn current_session(&self, id: &str) -> Result<Option<SessionRecord>, String> {
        let state = self.service.state.lock().await;
        let row = self.exact_session_locked(&state, &self.operation()?, true)?;
        if row.as_ref().is_some_and(|row| row.id != id) {
            return Err("Original Control file session changed".into());
        }
        Ok(row)
    }
    pub(super) async fn retirement_session(
        &self,
        id: &str,
    ) -> Result<Option<SessionRecord>, String> {
        let state = self.service.state.lock().await;
        let row = self.exact_session_locked(&state, &self.operation()?, false)?;
        if row.as_ref().is_some_and(|row| row.id != id) {
            return Err("Original Control file session changed".into());
        }
        Ok(row)
    }
    pub(super) async fn session_peer(&self, id: &str) -> Result<SessionPeerRecord, String> {
        let state = self.service.state.lock().await;
        let session = self.session_locked(&state, id)?;
        let [route] = state
            .session_routes
            .get(id)
            .ok_or("Original Control authenticated route unavailable")?
            .as_slice()
        else {
            return Err("Original Control authenticated route changed".into());
        };
        if session.status != SessionStatus::Open
            || route.status != SessionStatus::Open
            || !route.initiated_by_local
            || route.account_public_key != self.reviewed.account
            || route.device_id.as_deref() != Some(self.reviewed.peer.as_str())
        {
            return Err("Original Control authenticated route changed".into());
        }
        Ok(SessionPeerRecord {
            session_id: id.into(),
            account_public_key: route.account_public_key.clone(),
            device_id: self.reviewed.peer.clone(),
            initiated_by_local: true,
        })
    }
    pub(super) async fn session_write_context(
        &self,
        id: &str,
    ) -> Result<SessionWriteContext, String> {
        let state = self.service.state.lock().await;
        let _row = self.session_locked(&state, id)?;
        let context = self
            .service
            .current_session_write_context(&state, FILE_APP, id)
            .ok_or("Original Control guarded route unavailable")?;
        if context.expected_account != self.reviewed.account
            || context.expected_local_device != self.reviewed.local
            || context.expected_peer_device != self.reviewed.peer
            || !context.expected_initiated_by_local
            || context.expected_protocol != PROTOCOL
        {
            return Err("Original Control guarded route changed".into());
        }
        Ok(context)
    }
    // Read the same original app event queue without exposing unrelated
    // events to the actor. Maintain a private scan cursor so an irrelevant
    // row never causes endless repeated polling of that same row.
    pub(super) async fn wait_events(
        &self,
        after: u64,
        limit: u32,
        timeout: Duration,
    ) -> Result<Vec<EventRecord>, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let app_notify = self.service.app_event_notifier(FILE_APP);
        loop {
            let global = self.service.event_notify.notified();
            let app = app_notify.notified();
            tokio::pin!(global);
            tokio::pin!(app);
            global.as_mut().enable();
            app.as_mut().enable();
            let (rows, has_more) = {
                let state = self.service.state.lock().await;
                let operation = self.operation()?;
                let row = self
                    .exact_session_locked(&state, &operation, true)?
                    .ok_or("Original Control file session unavailable")?;
                let mut cursor = self
                    .scan_after
                    .lock()
                    .map_err(|_| "Original Control event cursor unavailable")?;
                let rows = events_after(
                    &state,
                    FILE_APP,
                    (*cursor).max(after),
                    limit.min(MAX_EVENT_POLL),
                );
                if let Some(last) = rows.last() {
                    *cursor = last.sequence;
                }
                let had = !rows.is_empty();
                let rows = rows
                    .into_iter()
                    .filter(|event| match &event.event {
                        Event::SessionData { session_id, .. } => session_id == &row.id,
                        Event::SessionChanged(session) => {
                            session.id == row.id && session.owner_app == FILE_APP
                        }
                        _ => false,
                    })
                    .collect::<Vec<_>>();
                (rows, had)
            };
            if !rows.is_empty() || tokio::time::Instant::now() >= deadline {
                return Ok(rows);
            }
            if has_more {
                continue;
            }
            if tokio::time::timeout_at(deadline, async {
                tokio::select! {_=global=>{},_=app=>{}}
            })
            .await
            .is_err()
            {
                return Ok(Vec::new());
            }
        }
    }
    pub(super) fn set_open_cursor(&self, cursor: u64) -> Result<(), String> {
        *self
            .scan_after
            .lock()
            .map_err(|_| "Original Control event cursor unavailable")? = cursor;
        Ok(())
    }
}

use crate::direct_file_sender::{
    DirectFileApi, NativeOperationApi, NativeOperationFailure, PublicReceipt, Scope,
};
use std::{
    fs::File,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(super) struct NativeDirectFileApi {
    read: NativeDirectFileRead,
    stop: Arc<AtomicBool>,
    endpoint_marker: String,
    original_route: StdMutex<Option<PeerReplayRequest>>,
}
fn operation_failure(message: String) -> NativeOperationFailure {
    NativeOperationFailure {
        code: None,
        message,
    }
}
impl NativeOperationApi for NativeDirectFileApi {
    async fn current_identity(&self) -> Result<(String, String), NativeOperationFailure> {
        self.read.identity().await.map_err(operation_failure)
    }
    async fn admit(
        &self,
        operation: SessionOperationId,
        target: Target,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord, NativeOperationFailure> {
        self.read
            .claim_operation(&operation, &target, &metadata)
            .map_err(operation_failure)?;
        // Only the actual original peer queue admission may publish an Open.
        // Cancellation after commitment is not a reason to reopen/retry.
        let effect = self
            .read
            .service
            .open_native_control_file(
                operation,
                &self.read.reviewed,
                &self.read.offer,
                &self.read.generation,
                std::time::Instant::now() + Duration::from_secs(40),
                |state| {
                    if self.stop.load(Ordering::Acquire) {
                        return Err("Original Control transfer stopped".into());
                    }
                    self.read.check(state)
                },
            )
            .await
            .map_err(operation_failure)?;
        let (session, route, cursor) = effect;
        *self.original_route.lock().map_err(|_| {
            operation_failure("Original Control route receipt unavailable".into())
        })? = Some(route);
        self.read
            .set_open_cursor(cursor)
            .map_err(operation_failure)?;
        Ok(session)
    }
    async fn query(
        &self,
        operation: SessionOperationId,
    ) -> Result<Option<SessionRecord>, NativeOperationFailure> {
        match self
            .read
            .query(&operation)
            .await
            .map_err(operation_failure)?
        {
            NativeFileQuery::Missing => Ok(None),
            NativeFileQuery::Session(row) => Ok(Some(row)),
            NativeFileQuery::Retired => Err(NativeOperationFailure {
                code: Some("operation_retired".into()),
                message: "Original Control file operation retired".into(),
            }),
        }
    }
    async fn close(&self, id: &str) -> Result<(), NativeOperationFailure> {
        let operation = self.read.operation().map_err(operation_failure)?;
        let identity = self
            .read
            .retirement_session(id)
            .await
            .map_err(operation_failure)?
            .ok_or_else(|| {
                operation_failure(
                    "Original Control file session missing; retirement not proved".into(),
                )
            })?;
        let route = self
            .original_route
            .lock()
            .map_err(|_| operation_failure("Original Control route receipt unavailable".into()))?
            .clone();
        // Deliberately no stop gate: cancellation must retain and settle the
        // original operation. Without its proven route, only exact local
        // retirement is permitted by the native hook; never remote rollback.
        self.read
            .service
            .close_native_control_file(
                &operation,
                &self.read.reviewed,
                &self.read.offer,
                &identity,
                &self.read.generation,
                route.as_ref(),
            )
            .await
            .map_err(operation_failure)
    }
    async fn retire(&self, namespace: &str, sequence: u64) -> Result<(), NativeOperationFailure> {
        let operation = self.read.operation().map_err(operation_failure)?;
        if operation.namespace != namespace || operation.sequence != sequence {
            return Err(operation_failure(
                "Original Control operation changed".into(),
            ));
        }
        match self
            .read
            .service
            .retire_native_control_file_operation(
                &operation,
                &self.read.reviewed,
                &self.read.offer,
                &self.read.generation,
            )
            .await
        {
            Response::Applied => Ok(()),
            Response::Error { code, message } => Err(NativeOperationFailure {
                code: Some(code),
                message,
            }),
            _ => Err(operation_failure(
                "Original Control retirement receipt unavailable".into(),
            )),
        }
    }
}
impl DirectFileApi for NativeDirectFileApi {
    async fn account_id(&self) -> Result<String, String> {
        Ok(self.read.identity().await?.0)
    }
    async fn app_registration_binding(&self) -> Result<Option<AppRegistrationBinding>, String> {
        self.read.registration().await
    }
    async fn devices(&self) -> Result<Vec<DeviceRecord>, String> {
        self.read.devices().await
    }
    async fn current_session(&self, id: &str) -> Result<Option<SessionRecord>, String> {
        self.read.current_session(id).await
    }
    async fn session_peer(&self, id: &str) -> Result<SessionPeerRecord, String> {
        self.read.session_peer(id).await
    }
    async fn session_write_context(&self, id: &str) -> Result<SessionWriteContext, String> {
        self.read.session_write_context(id).await
    }
    async fn session_write_if_current(
        &self,
        context: SessionWriteContext,
        payload: Vec<u8>,
    ) -> Result<(), String> {
        let operation = self.read.operation()?;
        self.read
            .service
            .send_native_control_file_payload(
                &operation,
                &self.read.reviewed,
                &self.read.offer,
                &context,
                payload,
                |state| {
                    if self.stop.load(Ordering::Acquire) {
                        return Err("Original Control transfer stopped".into());
                    }
                    self.read.check(state)
                },
            )
            .await
            .map_err(|(_committed, error)| error)
    }
    async fn verify_retirement(
        &self,
        scope: &Scope,
        registration: &AppRegistrationBinding,
        peer: &str,
        peer_added_at: u64,
    ) -> Result<(), String> {
        if scope.account_id != self.read.reviewed.account
            || scope.device_id != self.read.reviewed.local
            || scope.endpoint_marker != self.endpoint_marker
            || registration != &self.read.reviewed.registration
            || peer != self.read.reviewed.peer
            || peer_added_at != self.read.reviewed.peer_added_at
        {
            return Err("Original Control retirement binding changed".into());
        }
        let state = self.read.service.state.lock().await;
        self.read.same_generation(&state)
    }
    async fn wait_events(
        &self,
        after: u64,
        limit: u32,
        timeout: Duration,
    ) -> Result<Vec<EventRecord>, String> {
        self.read.wait_events(after, limit, timeout).await
    }
}

/// Provider actor supplies the actual original DesktopSocket endpoint marker
/// (existing account-helper derivation), current provider-generation identity,
/// private config and exact descriptor. No public command supplies these.
pub(in crate::service) async fn run_native_control_file(
    service: CenteralService,
    reviewed: ControlReviewedFileOwner,
    offer: TransferOffer,
    provider_generation: String,
    endpoint_marker: String,
    private_config: &Path,
    source: File,
    stop: Arc<AtomicBool>,
    report: Arc<dyn Fn(PublicReceipt) + Send + Sync>,
) -> Result<(), String> {
    if !hex(&endpoint_marker, 64) {
        return Err("Original Control endpoint generation unavailable".into());
    }
    let scope = Scope {
        account_id: reviewed.account.clone(),
        device_id: reviewed.local.clone(),
        endpoint_marker: endpoint_marker.clone(),
    };
    let peer = reviewed.peer.clone();
    let peer_added_at = reviewed.peer_added_at;
    let registration = reviewed.registration.clone();
    let api = NativeDirectFileApi {
        read: NativeDirectFileRead::new(service, reviewed, offer.clone(), provider_generation)?,
        stop: stop.clone(),
        endpoint_marker,
        original_route: StdMutex::new(None),
    };
    direct_file_sender::run_native_direct_file(
        api,
        private_config,
        scope,
        peer,
        peer_added_at,
        registration,
        offer,
        source,
        stop,
        report,
    )
    .await
}
