//! Read-only live-folder authority. No filesystem access or platform root approval.
//! Lock order: service state -> registry -> ticket -> connection registry. No IO
//! or await under these locks. A committed sender is retained by the original
//! Provider, independently of the IPC request that submitted it.
use super::*;
use centeral_sdk::live_folder::{
    self as wire, FolderFilesystemWorkers, FolderOutputSettlement, FolderReadAdmission,
    FolderReadOperation, FolderReadOutputRecord, FolderReadResult, FolderReadTicket,
};
use std::sync::{
    Mutex as SyncMutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::task::JoinHandle;

type Result<T> = std::result::Result<T, String>;
#[cfg(any(all(target_os = "linux", feature = "desktop"), target_os = "android", test))]
#[path = "folder_upload.rs"]
pub(in crate::service) mod upload;
#[cfg(all(test,target_os="linux",feature="mesh-core"))]
pub(super) use upload::android_broker::e2e::TestHost;

/// Internal platform seam, not an IPC approval operation. A future platform
/// controller must retain the actual reviewed root capability and use its own
/// generation as root_identity. Resource metadata alone is never root approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ApprovedExport {
    pub id: String,
    pub revision: u64,
    pub account: String,
    pub device: String,
    pub app: String,
    pub resource: ResourceKey,
    pub public_key: String,
    pub root_identity: String,
}
struct Export {
    approved: ApprovedExport,
    closed: bool,
    retired_revision: u64,
    policy_root: Option<String>,
    uploads: Option<centeral_sdk::live_folder_upload::UploadApproval>,
}
struct SessionClaim {
    app: String,
    account: String,
    export: ApprovedExport,
    session: SessionRecord,
    peer_account: String,
    provider_instance: String,
    policy_revision: u64,
    peer: [u8; 32],
    generation: u64,
    highest: u64,
    retired: u64,
    closed: bool,
    terminal_observed: bool,
}
#[derive(Default)]
struct Tables {
    stopped: bool,
    exports: BTreeMap<String, Export>,
    sessions: BTreeMap<String, SessionClaim>,
    tickets: BTreeMap<String, Arc<Ticket>>,
}
pub(super) struct Registry {
    pub(super) instance: String,
    runtime: SyncMutex<RuntimeState>,
    tables: SyncMutex<Tables>,
    #[cfg(test)]
    before_commit: SyncMutex<Option<Arc<CommitHook>>>,
    #[cfg(all(test, target_os = "linux", feature = "desktop"))]
    before_upload_begin_reply: SyncMutex<Option<Arc<CommitHook>>>,
}
impl Default for Registry {
    fn default() -> Self {
        Self {
            instance: hex::encode(rand::random::<[u8; 16]>()),
            runtime: SyncMutex::new(RuntimeState::default()),
            tables: SyncMutex::new(Tables::default()),
            #[cfg(test)]
            before_commit: SyncMutex::new(None),
            #[cfg(all(test, target_os = "linux", feature = "desktop"))]
            before_upload_begin_reply: SyncMutex::new(None),
        }
    }
}
#[derive(Default)]
struct RuntimeState {
    reserved: bool,
    original: Option<std::sync::Weak<runtime_retirement::Retirement>>,
}
pub(super) struct RuntimeBinding {
    registry: Arc<Registry>,
    bound: bool,
}
impl RuntimeBinding {
    /// Infallible final handoff while the original empty binding is reserved.
    pub(super) fn bind(mut self, runtime: &Arc<runtime_retirement::Retirement>) {
        let mut state = self
            .registry
            .runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.original = Some(Arc::downgrade(runtime));
        state.reserved = false;
        self.bound = true;
    }
}
impl Drop for RuntimeBinding {
    fn drop(&mut self) {
        if !self.bound {
            self.registry
                .runtime
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reserved = false;
        }
    }
}
struct Mutable {
    record: FolderReadTicket,
    sent: u64,
    // One unresolved output at a time. Keep the actual JoinHandle, including a
    // cancelled waiter or task panic, until cleanup has observed its outcome.
    worker: Option<JoinHandle<()>>,
    worker_failure: bool,
}
struct Ticket {
    app: String,
    account: String,
    closed: AtomicBool,
    adapter_claimed: AtomicBool,
    cancelled: watch::Sender<bool>,
    join_gate: Mutex<()>,
    mutable: SyncMutex<Mutable>,
    watcher: SyncMutex<Option<crate::net::ConnectionGenerationGuard>>,
}
impl Ticket {
    fn stop(&self) {
        self.closed.store(true, Ordering::Release);
        self.cancelled.send_replace(true);
    }
    fn snapshot(&self) -> Result<FolderReadTicket> {
        let mut record = self
            .mutable
            .lock()
            .map_err(|_| "folder ticket unavailable")?
            .record
            .clone();
        if self.closed.load(Ordering::Acquire) {
            record.admission = FolderReadAdmission::Closed;
        }
        Ok(record)
    }
    async fn join(&self) -> Result<()> {
        let _join = self.join_gate.lock().await;
        // Poll the retained handle in place: cancellation never takes it away.
        std::future::poll_fn(|cx| {
            use std::{future::Future, pin::Pin, task::Poll};
            let mut inner = match self.mutable.lock() {
                Ok(inner) => inner,
                Err(_) => return Poll::Ready(Err("folder ticket unavailable".into())),
            };
            if inner.worker_failure {
                return Poll::Ready(Err("folder sender ownership unresolved".into()));
            }
            let Some(worker) = inner.worker.as_mut() else {
                return Poll::Ready(Ok(()));
            };
            match Pin::new(worker).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(result) => {
                    inner.worker = None;
                    inner.worker_failure = result.is_err();
                    Poll::Ready(if result.is_ok() {
                        Ok(())
                    } else {
                        Err("folder sender ownership unresolved".into())
                    })
                }
            }
        })
        .await
    }
}

fn approved_current(state: &ServiceState, export: &ApprovedExport) -> bool {
    state.local_public_key == export.account
        && state.current_device_id == export.device
        && export.resource.app_id == export.app
        && CenteralService::app_accepts_protocol(state, &export.app, wire::PROTOCOL)
        && !state.pending_resource_deletions.contains(&export.resource)
        && state.resources.iter().any(|resource| {
            resource.key == export.resource && resource.public_key == export.public_key
        })
        && state
            .resource_owners
            .get(&resource_entity_id(&export.resource))
            == Some(&export.account)
}
fn remote_can_read(
    state: &ServiceState,
    instance: &str,
    export: &ApprovedExport,
    account: &str,
    device: &[u8; 32],
) -> bool {
    if !super::folder_read_policy::allows_read(state, instance, export, account) {
        return false;
    }
    if account == state.local_public_key {
        return state
            .devices
            .iter()
            .any(|row| row.id == hex::encode(device) && !row.revoked);
    }
    state
        .people
        .iter()
        .any(|row| row.public_key == account && row.status == ConnectionStatus::Connected)
        && state.groups.iter().any(|group| {
            group.resources.contains(&export.resource)
                && unique_group_member_index(group, &state.local_public_key)
                    .ok()
                    .flatten()
                    .is_some()
                && unique_group_member_index(group, account)
                    .ok()
                    .flatten()
                    .is_some()
        })
}
fn claim_current(state: &ServiceState, claim: &SessionClaim) -> bool {
    if claim.closed
        || !approved_current(state, &claim.export)
        || claim.policy_revision != super::folder_read_policy::revision(state, &claim.export)
        || !remote_can_read(
            state,
            &claim.provider_instance,
            &claim.export,
            &claim.peer_account,
            &claim.peer,
        )
        || (claim.session.protocol == centeral_sdk::live_folder_upload::PROTOCOL
            && !super::folder_read_policy::allows_upload(
                state,
                &claim.provider_instance,
                &claim.export,
                &claim.peer_account,
            ))
    {
        return false;
    }
    let Some(session) = state
        .sessions
        .iter()
        .find(|row| row.id == claim.session.id && row.owner_app == claim.app)
    else {
        return false;
    };
    let Some([route]) = state.session_routes.get(&session.id).map(Vec::as_slice) else {
        return false;
    };
    CenteralService::same_session_identity(session, &claim.session)
        && session.status == SessionStatus::Open
        && matches!(
            session.protocol.as_str(),
            wire::PROTOCOL | centeral_sdk::live_folder_upload::PROTOCOL
        )
        && session.transport == SessionTransport::ReliableStream
        && !route.initiated_by_local
        && route.status == SessionStatus::Open
        && route.account_public_key == claim.peer_account
        && route.device_id.as_deref() == Some(hex::encode(claim.peer).as_str())
        && CenteralService::incoming_target_allowed(state, &claim.peer_account, &session.target)
}

fn requested_folder_peer(
    state: &ServiceState,
    instance: &str,
    approved: &ApprovedExport,
    requested: &SessionRecord,
) -> Result<(String, [u8; 32])> {
    let current = state
        .sessions
        .iter()
        .find(|row| row.id == requested.id && row.owner_app == approved.app)
        .ok_or("Original folder session unavailable")?;
    let Some([route]) = state.session_routes.get(&requested.id).map(Vec::as_slice) else {
        return Err("Folder session requires one authenticated peer".into());
    };
    let peer = decode_public_key(
        route
            .device_id
            .as_deref()
            .ok_or("Folder peer identity unavailable")?,
    )?;
    if current.status != SessionStatus::Requested
        || requested.status != SessionStatus::Requested
        || !CenteralService::same_session_identity(current, requested)
        || !matches!(
            current.protocol.as_str(),
            wire::PROTOCOL | centeral_sdk::live_folder_upload::PROTOCOL
        )
        || !CenteralService::app_accepts_protocol(state, &approved.app, &current.protocol)
        || (current.protocol == centeral_sdk::live_folder_upload::PROTOCOL
            && !super::folder_read_policy::allows_upload(
                state,
                instance,
                approved,
                &route.account_public_key,
            ))
        || current.transport != SessionTransport::ReliableStream
        || route.initiated_by_local
        || route.status != SessionStatus::Requested
        || current.metadata.get("centeral.live_folder.export_id") != Some(&approved.id)
        || current.metadata.get("centeral.live_folder.export_revision")
            != Some(&approved.revision.to_string())
        || !approved_current(state, approved)
        || !remote_can_read(state, instance, approved, &route.account_public_key, &peer)
        || !CenteralService::incoming_target_allowed(
            state,
            &route.account_public_key,
            &current.target,
        )
    {
        return Err("Original folder request or permission changed".into());
    }
    Ok((route.account_public_key.clone(), peer))
}

impl Registry {
    #[cfg(test)]
    pub(super) fn test_has_original_claim(&self, id: &str) -> bool {
        self.tables.lock().map_or(true, |tables| tables.sessions.contains_key(id))
    }
    pub(super) fn with_active_admission<T>(&self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        let original = {
            let state = self
                .runtime
                .lock()
                .map_err(|_| "folder runtime identity unavailable")?;
            if state.reserved {
                return Err("folder runtime startup is in progress".into());
            }
            state.original.clone()
        };
        match original {
            Some(original) => original
                .upgrade()
                .ok_or("original folder Provider unavailable")?
                .with_active_admission(action),
            None => action(), // In-process fixture/service without a constructed runtime.
        }
    }
    pub(super) fn reserve_runtime_binding(self: &Arc<Self>) -> Result<RuntimeBinding> {
        let mut state = self
            .runtime
            .lock()
            .map_err(|_| "folder runtime identity unavailable")?;
        if state.reserved || state.original.is_some() {
            return Err("folder runtime identity already bound".into());
        }
        state.reserved = true;
        Ok(RuntimeBinding {
            registry: self.clone(),
            bound: false,
        })
    }
    fn retiring(&self) -> bool {
        self.runtime.lock().map_or(true, |state| {
            state.reserved
                || state.original.as_ref().is_some_and(|runtime| {
                    runtime
                        .upgrade()
                        .is_none_or(|runtime| runtime.status() != RetirementStatus::Active)
                })
        })
    }
    /// Called after successful state persistence, while the caller holds state.
    /// Only latches closure/wakes original owners; never reacquires service state.
    pub(super) fn revalidate(&self, state: &ServiceState) {
        let Ok(mut tables) = self.tables.lock() else {
            return;
        };
        for claim in tables.sessions.values_mut() {
            claim.terminal_observed |= state.sessions.iter().any(|session| {
                CenteralService::same_session_identity(session, &claim.session)
                    && matches!(
                        session.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    )
            });
        }
        for export in tables.exports.values_mut() {
            if !approved_current(state, &export.approved) {
                export.closed = true;
            }
        }
        let invalid = tables
            .sessions
            .iter()
            .filter_map(|(id, claim)| {
                (!claim_current(state, claim)
                    || tables
                        .exports
                        .get(&claim.export.id)
                        .is_none_or(|export| export.closed || export.approved != claim.export))
                .then_some(id.clone())
            })
            .collect::<Vec<_>>();
        for id in invalid {
            if let Some(claim) = tables.sessions.get_mut(&id) {
                claim.closed = true;
            }
            for ticket in tables.tickets.values() {
                if ticket
                    .mutable
                    .lock()
                    .is_ok_and(|inner| inner.record.session_id == id)
                {
                    ticket.stop();
                }
            }
        }
    }
    pub(super) fn stop(&self) {
        let Ok(mut tables) = self.tables.lock() else {
            return;
        };
        tables.stopped = true;
        for export in tables.exports.values_mut() {
            export.closed = true;
        }
        for claim in tables.sessions.values_mut() {
            claim.closed = true;
        }
        for ticket in tables.tickets.values() {
            ticket.stop();
        }
    }
    pub(super) async fn join(&self) -> Result<()> {
        self.stop();
        let tickets = self
            .tables
            .lock()
            .map_err(|_| "folder registry unavailable")?
            .tickets
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut errors = Vec::new();
        for ticket in tickets {
            if let Err(error) = ticket.join().await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    fn original(&self, state: &ServiceState, app: &str, id: &str) -> Result<Arc<Ticket>> {
        let tables = self
            .tables
            .lock()
            .map_err(|_| "folder registry unavailable")?;
        let ticket = tables
            .tickets
            .get(id)
            .ok_or("original folder ticket unavailable")?;
        if ticket.app != app || ticket.account != state.local_public_key {
            return Err("folder ticket owner changed".into());
        }
        Ok(ticket.clone())
    }
}

impl CenteralService {
    #[cfg(all(feature="mesh-core",any(target_os="linux",target_os="android")))]
    pub(super) fn read_wake_ready(&self,state:&ServiceState,observed:&ApprovedExport)->bool{
        let Ok(tables)=self.folder_reads.tables.lock()else{return false};
        if tables.stopped{return false}
        tables.exports.values().any(|export|{
            let actual=&export.approved;
            !export.closed&&actual==observed&&actual.app==centeral_sdk::read_wake::APP&&
                actual.account==state.local_public_key&&actual.device==state.current_device_id&&approved_current(state,actual)&&
                export.policy_root.as_deref().is_some_and(|root|super::folder_read_policy::read_wake_own_read(state,&self.persistent_forward_instance,actual,root))&&
                super::folder_read_advertisement::folder_export_descriptor(state,&actual.resource,&actual.public_key,&actual.device)
                    .ok().flatten().is_some_and(|ad|ad.state==centeral_sdk::live_folder_catalog::ExportState::Active&&ad.export_id==actual.id&&ad.export_revision==actual.revision)
        })
    }
    #[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
    pub(super) fn validate_cold_read(&self,state:&ServiceState,export:&ApprovedExport,old_instance:&str,root:&str)->Result<bool>{
        let tables=self.folder_reads.tables.lock().map_err(|_|"Folder registry unavailable")?;
        if tables.stopped||tables.exports.contains_key(&export.id)||tables.sessions.values().any(|claim|claim.export.id==export.id)||
            export.app!=centeral_sdk::read_wake::APP||export.account!=state.local_public_key||export.device!=state.current_device_id||
            !approved_current(state,export){return Err("Original cold READ owner changed or still active".into())}
        let (_,policy_active)=super::folder_read_policy::cold_read_policy(state,&self.persistent_forward_instance,&self.folder_reads.instance,old_instance,export,root)?;
        let ad=super::folder_read_advertisement::folder_export_descriptor(state,&export.resource,&export.public_key,&export.device)?
            .ok_or("Original cold READ advertisement absent")?;
        let entity=resource_entity_id(&export.resource);
        if ad.export_id!=export.id||ad.export_revision!=export.revision||ad.host_account!=export.account||
            state.folder_upload_offers.get(&entity).is_some_and(|rows|rows.contains_key(&export.device))||
            state.folder_upload_alternates.get(&entity).is_some_and(|rows|rows.contains_key(&export.device)){
            return Err("Original cold READ advertisement scope changed".into())
        }
        Ok(policy_active&&ad.state==centeral_sdk::live_folder_catalog::ExportState::Active)
    }
    #[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
    pub(super) async fn retire_cold_read(&self,export:&ApprovedExport,old_instance:&str,root:&str)->Result<bool>{
        let original_active={let state=self.state.lock().await;self.validate_cold_read(&state,export,old_instance,root)?};
        self.withdraw_cold_reviewed_read(export,old_instance,root).await?;
        let frames={
            let mut state=self.state.lock().await;
            self.validate_cold_read(&state,export,old_instance,root)?;
            let ad=super::folder_read_advertisement::folder_export_descriptor(&state,&export.resource,&export.public_key,&export.device)?
                .ok_or("Original cold READ withdrawal missing")?;
            if ad.state!=centeral_sdk::live_folder_catalog::ExportState::Stopped{return Err("Original cold READ withdrawal not durable".into())}
            // No old process worker exists. Retire only exact persisted incoming
            // original READ sessions; never close an outgoing or unrelated route.
            let matching=state.sessions.iter().filter(|row|row.owner_app==export.app&&row.protocol==centeral_sdk::live_folder::PROTOCOL&&
                row.metadata.get("centeral.live_folder.export_id")==Some(&export.id)&&
                row.metadata.get("centeral.live_folder.export_revision")==Some(&export.revision.to_string())&&
                !matches!(row.status,SessionStatus::Closed|SessionStatus::Rejected)).cloned().collect::<Vec<_>>();
            let mut frames=Vec::new();
            for row in matching{
                let routes=state.session_routes.get(&row.id).ok_or("Cold READ route missing")?;
                let [route]=routes.as_slice()else{return Err("Cold READ route ambiguous".into())};
                if route.initiated_by_local||route.controlled.is_some()||route.account_public_key!=export.account||row.transport!=SessionTransport::ReliableStream{
                    return Err("Cold READ route not original incoming".into())
                }
                let device=route.device_id.as_ref().ok_or("Cold READ device absent")?;
                let peer=decode_public_key(device).map_err(|_|"Cold READ device invalid")?;
                let current=self.own_device_route(&state,peer);
                let old=snapshot_existing_session_state(&state,&export.app,&row.id).ok_or("Cold READ session changed")?;
                let (_,event)=Self::update_session(&mut state,&export.app,&row.id,SessionStatus::Closed).map_err(|_|"Cold READ closure changed")?;
                if let Err(error)=self.persist(&state){restore_existing_session_state(&mut state,old);if let Some(event)=event{restore_app_event_push(&mut state,event);}return Err(error)}
                if let Some(current)=current{frames.push((peer,current.generation,PeerFrame::SessionState{app_id:export.app.clone(),session_id:row.id,status:SessionStatus::Closed}));}
            }
            super::folder_read_policy::retire_cold_read_policy(self,&mut state,old_instance,export,root)?;
            self.sync_folder_withdrawal_barrier()?;
            frames
        };
        if let Some(network)=&self.network{
            for (peer,generation,frame) in frames{
                if let Ok((bytes,_permit))=self.serialize_peer_value(&frame,"Cold READ close exceeds peer frame").await{
                    let _=network.send_shared_on_generation(peer,generation,bytes).await;
                }
            }
        }
        Ok(original_active)
    }
    pub(super) fn validate_folder_publication(
        &self,
        state: &ServiceState,
        approved: &ApprovedExport,
        publish: bool,
    ) -> Result<()> {
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "folder registry unavailable")?;
        let export = tables
            .exports
            .get(&approved.id)
            .ok_or("original folder approval unavailable")?;
        if export.approved != *approved
            || approved.account != state.local_public_key
            || approved.device != state.current_device_id
        {
            return Err("original folder publication owner changed".into());
        }
        if publish && (tables.stopped || export.closed || !approved_current(state, approved)) {
            return Err("original folder publication admission closed".into());
        }
        // Withdrawal cannot create access. Its caller compares the exact prior
        // descriptor and storage identity before changing the reserved metadata.
        if let Some(resource) = state
            .resources
            .iter()
            .find(|resource| resource.key == approved.resource)
            && (resource.public_key != approved.public_key
                || state
                    .resource_owners
                    .get(&resource_entity_id(&approved.resource))
                    != Some(&approved.account))
        {
            return Err("original folder publication resource changed".into());
        }
        Ok(())
    }
    /// Cleanup-only recovery observes an existing exact approval; never creates
    /// or revives a lease after an ambiguous platform call.
    pub(super) async fn recover_folder_export(&self, approved: &ApprovedExport) -> Result<bool> {
        let state = self.state.lock().await;
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "folder registry unavailable")?;
        let export = tables
            .exports
            .get(&approved.id)
            .ok_or("original folder approval was not observed")?;
        if export.approved != *approved || approved.account != state.local_public_key {
            return Err("original folder approval identity changed".into());
        }
        Ok(export.closed)
    }
    pub(super) async fn lease_folder_ticket(
        &self,
        approved: &ApprovedExport,
        id: &str,
        require_open: bool,
    ) -> Result<(FolderReadTicket, watch::Receiver<bool>)> {
        let state = self.state.lock().await;
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "folder registry unavailable")?;
        let export = tables
            .exports
            .get(&approved.id)
            .ok_or("original folder export unavailable")?;
        let ticket = tables
            .tickets
            .get(id)
            .ok_or("original folder ticket unavailable")?;
        let record = ticket.snapshot()?;
        let claim = tables
            .sessions
            .get(&record.session_id)
            .ok_or("original folder claim unavailable")?;
        if &export.approved != approved
            || claim.export != *approved
            || record.export_id != approved.id
            || record.export_revision != approved.revision
            || ticket.app != approved.app
            || ticket.account != state.local_public_key
        {
            return Err("original folder ticket owner changed".into());
        }
        if require_open
            && (tables.stopped
                || self.folder_reads.retiring()
                || export.closed
                || ticket.closed.load(Ordering::Acquire)
                || !claim_current(&state, claim))
        {
            return Err("original folder authority retired".into());
        }
        Ok((record, ticket.cancelled.subscribe()))
    }
    pub(super) async fn validate_folder_approval(&self, approved: &ApprovedExport) -> Result<()> {
        let state = self.state.lock().await;
        if approved_current(&state, approved)
            && !self.folder_reads.retiring()
            && !self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?
                .stopped
        {
            Ok(())
        } else {
            Err("original folder approval is unavailable".into())
        }
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(super) async fn validate_folder_adapter_ticket(
        &self,
        approved: &ApprovedExport,
        id: &str,
    ) -> Result<(FolderReadTicket, watch::Receiver<bool>)> {
        self.folder_adapter_ticket(approved, id, false).await
    }
    pub(super) async fn claim_folder_adapter_ticket(
        &self,
        approved: &ApprovedExport,
        id: &str,
    ) -> Result<(FolderReadTicket, watch::Receiver<bool>)> {
        self.folder_adapter_ticket(approved, id, true).await
    }
    async fn folder_adapter_ticket(
        &self,
        approved: &ApprovedExport,
        id: &str,
        claim_io: bool,
    ) -> Result<(FolderReadTicket, watch::Receiver<bool>)> {
        let state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            let export = tables
                .exports
                .get(&approved.id)
                .ok_or("original folder export unavailable")?;
            let ticket = tables
                .tickets
                .get(id)
                .ok_or("original folder ticket unavailable")?;
            let record = ticket.snapshot()?;
            let claim = tables
                .sessions
                .get(&record.session_id)
                .ok_or("original folder claim unavailable")?;
            if tables.stopped
                || export.closed
                || &export.approved != approved
                || claim.export != *approved
                || ticket.app != approved.app
                || ticket.account != state.local_public_key
                || !claim_current(&state, claim)
                || ticket.closed.load(Ordering::Acquire)
                || record.completed
                || record.next_sequence != 1
                || !record.outputs.is_empty()
            {
                return Err("original folder IO admission changed".into());
            }
            if claim_io
                && ticket
                    .adapter_claimed
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                return Err("original folder IO admission was already consumed".into());
            }
            Ok((record, ticket.cancelled.subscribe()))
        })
    }
    pub(super) async fn join_folder_read_output(&self, app: &str, id: &str) -> Result<()> {
        let ticket = {
            let state = self.state.lock().await;
            self.folder_reads.original(&state, app, id)?
        };
        ticket.join().await
    }
    pub(super) async fn stop_and_join_folder_export(
        &self,
        app: &str,
        id: &str,
        revision: u64,
    ) -> Result<()> {
        // Authentication failure still returns before cleanup. Once the exact
        // original admission is closed, policy persistence debt cannot skip joins.
        let policy_error = self.close_folder_admission(app, id, revision).await?;
        let close_error = self
            .close_original_folder_sessions(app, id, revision, None)
            .await
            .err();
        let tickets = {
            let state = self.state.lock().await;
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            let export = tables
                .exports
                .get(id)
                .ok_or("original folder export unavailable")?;
            if export.approved.app != app
                || export.approved.account != state.local_public_key
                || export.approved.revision != revision
            {
                return Err("original folder export owner changed".into());
            }
            let mut tickets = Vec::new();
            for ticket in tables.tickets.values() {
                let inner = ticket
                    .mutable
                    .lock()
                    .map_err(|_| "original folder ticket unavailable")?;
                if inner.record.export_id == id && inner.record.export_revision == revision {
                    tickets.push(ticket.clone());
                }
            }
            tickets
        };
        let mut errors = Vec::new();
        if let Some(error) = policy_error {
            errors.push(error);
        }
        if let Some(error) = close_error {
            errors.push(error);
        }
        for ticket in tickets {
            if let Err(error) = ticket.join().await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    pub(super) async fn validate_folder_cleanup_session(
        &self,
        approved: &ApprovedExport,
        session: &str,
    ) -> Result<()> {
        let state = self.state.lock().await;
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "folder registry unavailable")?;
        let claim = tables
            .sessions
            .get(session)
            .ok_or("original folder session unavailable")?;
        if claim.export != *approved
            || claim.account != state.local_public_key
            || claim.app != approved.app
        {
            return Err("original folder session owner changed".into());
        }
        Ok(())
    }
    pub(super) async fn close_folder_adapter_session(
        &self,
        approved: &ApprovedExport,
        session: &str,
    ) -> Result<()> {
        self.validate_folder_cleanup_session(approved, session)
            .await?;
        self.close_original_folder_sessions(
            &approved.app,
            &approved.id,
            approved.revision,
            Some(session),
        )
        .await
    }
    async fn close_original_folder_sessions(
        &self,
        app: &str,
        id: &str,
        revision: u64,
        only_session: Option<&str>,
    ) -> Result<()> {
        let (frames, mut errors) = {
            let mut state = self.state.lock().await;
            let originals = {
                let tables = self
                    .folder_reads
                    .tables
                    .lock()
                    .map_err(|_| "folder registry unavailable")?;
                let export = tables
                    .exports
                    .get(id)
                    .ok_or("original folder export unavailable")?;
                if export.approved.app != app
                    || export.approved.account != state.local_public_key
                    || export.approved.revision != revision
                {
                    return Err("original folder export owner changed".into());
                }
                tables
                    .sessions
                    .values()
                    .filter(|claim| {
                        claim.export.id == id
                            && claim.export.revision == revision
                            && only_session.is_none_or(|id| id == claim.session.id)
                    })
                    .map(|claim| {
                        (
                            claim.session.clone(),
                            claim.peer,
                            claim.generation,
                            claim.terminal_observed,
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let mut frames = Vec::new();
            let mut errors = Vec::new();
            for (original, peer, generation, terminal_observed) in originals {
                let current = state
                    .sessions
                    .iter()
                    .find(|session| session.id == original.id && session.owner_app == app);
                let Some(current) = current else {
                    if terminal_observed {
                        continue;
                    }
                    errors.push("original folder session closure is unobserved".to_owned());
                    continue;
                };
                if !Self::same_session_identity(current, &original) {
                    errors.push("original folder session identity changed".to_owned());
                    continue;
                }
                if matches!(
                    current.status,
                    SessionStatus::Closed | SessionStatus::Rejected
                ) {
                    continue;
                }
                let rollback = snapshot_existing_session_state(&state, app, &original.id)
                    .ok_or("original folder session unavailable")?;
                let (_, event) =
                    Self::update_session(&mut state, app, &original.id, SessionStatus::Closed)
                        .map_err(|_| "Original folder session transition changed")?;
                // persist revalidates the folder registry; never hold its lock here.
                if let Err(error) = self.persist(&state) {
                    restore_existing_session_state(&mut state, rollback);
                    if let Some(event) = event {
                        restore_app_event_push(&mut state, event);
                    }
                    errors.push(error);
                    continue;
                }
                frames.push((
                    peer,
                    generation,
                    PeerFrame::SessionState {
                        app_id: app.into(),
                        session_id: original.id,
                        status: SessionStatus::Closed,
                    },
                ));
            }
            self.folder_reads.revalidate(&state);
            (frames, errors)
        };
        if let Some(network) = &self.network {
            for (peer, generation, frame) in frames {
                let (bytes, _permit) = match self
                    .serialize_peer_value(&frame, "folder close exceeds peer frame")
                    .await
                {
                    Ok(value) => value,
                    Err(error) => {
                        errors.push(error);
                        continue;
                    }
                };
                // Durable Closed is independently true. A lost close frame is not
                // remote cleanup proof; normal reconnect replays session state.
                let _ = network
                    .send_shared_on_generation(peer, generation, bytes)
                    .await;
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
    /// Explicit whole-export acknowledgement. Stop alone does not erase receipts.
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(super) async fn acknowledge_folder_export_epoch(
        &self,
        approved: &ApprovedExport,
    ) -> Result<()> {
        let prefixes = {
            let state = self.state.lock().await;
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            let export = tables
                .exports
                .get(&approved.id)
                .ok_or("original export unavailable")?;
            if &export.approved != approved
                || !export.closed
                || approved.account != state.local_public_key
            {
                return Err("original closed export unavailable".into());
            }
            let mut prefixes = Vec::new();
            for claim in tables
                .sessions
                .values()
                .filter(|claim| claim.export == *approved)
            {
                if !claim.terminal_observed {
                    return Err("original folder session has not closed".into());
                }
                if claim.highest > 0 {
                    prefixes.push((claim.session.id.clone(), claim.highest));
                }
            }
            prefixes
        };
        for (session, highest) in prefixes {
            if !matches!(
                self.retire_folder_reads(
                    &approved.app,
                    &approved.id,
                    approved.revision,
                    &session,
                    highest
                )
                .await,
                Response::FolderReadsRetired(_)
            ) {
                return Err("original folder receipts remain unacknowledged".into());
            }
        }
        Ok(())
    }
    /// Only called after consuming the actual stopped-root acknowledgement and
    /// new root review. Old session watermarks survive until this atomic advance.
    #[cfg(test)]
    pub(super) async fn replace_folder_export(
        &self,
        previous: &ApprovedExport,
        approved: ApprovedExport,
    ) -> Result<()> {
        self.replace_folder_export_reviewed(previous, approved, |_| Ok(()))
            .await
    }
    #[cfg(test)]
    pub(super) async fn replace_folder_export_reviewed(
        &self,
        previous: &ApprovedExport,
        approved: ApprovedExport,
        review: impl FnOnce(&ServiceState) -> Result<()>,
    ) -> Result<()> {
        self.replace_folder_export_with_policy(previous, approved, None, None, review)
            .await
    }
    #[cfg(any(test, all(target_os = "linux", feature = "desktop")))]
    pub(super) async fn replace_folder_export_with_policy(
        &self,
        previous: &ApprovedExport,
        approved: ApprovedExport,
        policy_root: Option<String>,
        intent: Option<centeral_sdk::live_folder_policy::FolderPolicyUpdate>,
        review: impl FnOnce(&ServiceState) -> Result<()>,
    ) -> Result<()> {
        let mut state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            review(&state)?;
            if policy_root.as_ref().is_some_and(|root| {
                root.len() != 64
                    || !root
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            }) {
                return Err("Invalid adapter root proof".into());
            }
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            if policy_root.is_some()
                && tables.exports.values().any(|export| {
                    !export.closed
                        && export.approved.id != approved.id
                        && export.approved.account == approved.account
                        && export.approved.device == approved.device
                        && export.approved.resource == approved.resource
                        && export.approved.public_key == approved.public_key
                        && export.policy_root == policy_root
                })
            {
                return Err("This proven folder already has an active original export".into());
            }
            let export = tables
                .exports
                .get(&previous.id)
                .ok_or("original export unavailable")?;
            if tables.stopped
                || !export.closed
                || &export.approved != previous
                || approved.id != previous.id
                || approved.revision
                    != previous
                        .revision
                        .checked_add(1)
                        .ok_or("folder revision exhausted")?
                || approved.app != previous.app
                || approved.account != previous.account
                || !approved_current(&state, &approved)
            {
                return Err("original export cannot be replaced".into());
            }
            if tables.sessions.values().any(|claim| {
                claim.export == *previous
                    && (!claim.terminal_observed
                        || claim.retired != claim.highest
                        || state.sessions.iter().any(|session| {
                            session.id == claim.session.id
                                && (!Self::same_session_identity(session, &claim.session)
                                    || !matches!(
                                        session.status,
                                        SessionStatus::Closed | SessionStatus::Rejected
                                    ))
                        }))
            }) {
                return Err("original folder session acknowledgement remains pending".into());
            }
            for ticket in tables.tickets.values() {
                if ticket
                    .mutable
                    .lock()
                    .map_err(|_| "original folder ticket unavailable")?
                    .record
                    .export_id
                    == previous.id
                {
                    return Err("original folder receipts remain owned".into());
                }
            }
            drop(tables);
            self.commit_folder_policy_approval(
                &mut state,
                &approved,
                policy_root.as_deref(),
                intent.as_ref(),
            )?;
            let mut tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            if tables.stopped
                || tables
                    .exports
                    .get(&previous.id)
                    .is_none_or(|export| !export.closed || export.approved != *previous)
            {
                return Err("Original folder closed during policy approval".into());
            }
            tables.sessions.retain(|_, claim| claim.export != *previous);
            tables.exports.insert(
                approved.id.clone(),
                Export {
                    approved,
                    closed: false,
                    retired_revision: previous.revision,
                    policy_root,
                    uploads: None,
                },
            );
            Ok(())
        })
    }
    /// Not externally dispatched: the platform must already own an explicitly
    /// approved root. First-slice fixtures call this exact seam without claiming
    /// a real filesystem attachment or creating a visible Shared folders mode.
    #[allow(dead_code)]
    #[cfg(test)]
    pub(super) async fn approve_folder_export(&self, approved: ApprovedExport) -> Result<()> {
        self.approve_folder_export_reviewed(approved, |_| Ok(()))
            .await
    }
    #[cfg(test)]
    pub(super) async fn approve_folder_export_reviewed(
        &self,
        approved: ApprovedExport,
        review: impl FnOnce(&ServiceState) -> Result<()>,
    ) -> Result<()> {
        self.approve_folder_export_with_policy(approved, None, None, review)
            .await
    }
    pub(super) async fn approve_folder_export_with_policy(
        &self,
        approved: ApprovedExport,
        policy_root: Option<String>,
        intent: Option<centeral_sdk::live_folder_policy::FolderPolicyUpdate>,
        review: impl FnOnce(&ServiceState) -> Result<()>,
    ) -> Result<()> {
        wire::validate_id(&approved.id).map_err(|error| error.to_string())?;
        wire::validate_id(&approved.root_identity).map_err(|error| error.to_string())?;
        if approved.revision == 0 {
            return Err("folder export requires original local resource ownership".into());
        }
        let mut state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            review(&state)?;
            if policy_root.as_ref().is_some_and(|root| {
                root.len() != 64
                    || !root
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            }) {
                return Err("Invalid adapter root proof".into());
            }
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            if policy_root.is_some()
                && tables.exports.values().any(|export| {
                    !export.closed
                        && export.approved.id != approved.id
                        && export.approved.account == approved.account
                        && export.approved.device == approved.device
                        && export.approved.resource == approved.resource
                        && export.approved.public_key == approved.public_key
                        && export.policy_root == policy_root
                })
            {
                return Err("This proven folder already has an active original export".into());
            }
            if tables.stopped || !approved_current(&state, &approved) {
                return Err("folder export unavailable".into());
            }
            if let Some(old) = tables.exports.get(&approved.id) {
                return if !old.closed
                    && old.approved == approved
                    && old.policy_root == policy_root
                    && intent.is_none()
                {
                    Ok(())
                } else {
                    Err("folder export identity already used".into())
                };
            }
            if tables.exports.len() >= wire::MAX_EXPORTS {
                return Err("folder export capacity reached".into());
            }
            drop(tables);
            self.commit_folder_policy_approval(
                &mut state,
                &approved,
                policy_root.as_deref(),
                intent.as_ref(),
            )?;
            let mut tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            if tables.stopped || tables.exports.contains_key(&approved.id) {
                return Err("Original folder closed during policy approval".into());
            }
            tables.exports.insert(
                approved.id.clone(),
                Export {
                    approved,
                    closed: false,
                    retired_revision: 0,
                    policy_root,
                    uploads: None,
                },
            );
            Ok(())
        })
    }
    #[allow(dead_code)]
    pub(super) async fn stop_folder_export(
        &self,
        app: &str,
        export_id: &str,
        revision: u64,
    ) -> Result<()> {
        match self
            .close_folder_admission(app, export_id, revision)
            .await?
        {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    async fn close_folder_admission(
        &self,
        app: &str,
        export_id: &str,
        revision: u64,
    ) -> Result<Option<String>> {
        let mut state = self.state.lock().await;
        let mut tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "folder registry unavailable")?;
        let export = tables
            .exports
            .get_mut(export_id)
            .ok_or("folder export unavailable")?;
        if export.approved.app != app
            || export.approved.account != state.local_public_key
            || export.approved.revision != revision
        {
            return Err("folder export owner changed".into());
        }
        export.closed = true;
        let approved = export.approved.clone();
        drop(tables);
        self.folder_reads.revalidate(&state);
        Ok(self.retire_folder_policy(&mut state, &approved).err())
    }
    /// Publication observes the profile armed on this exact current approval.
    pub(super) fn folder_upload_publication_approval(
        &self,
        state: &ServiceState,
        approved: &ApprovedExport,
    ) -> Result<Option<centeral_sdk::live_folder_upload::UploadApproval>> {
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "Folder registry unavailable")?;
        let export = tables
            .exports
            .get(&approved.id)
            .ok_or("Original folder approval unavailable")?;
        if tables.stopped
            || export.closed
            || export.approved != *approved
            || !approved_current(state, approved)
        {
            return Err("Original folder approval changed".into());
        }
        Ok(export.uploads)
    }
    /// A hosted protocol reply can only enter the specialized read output path,
    /// including before the first ticket and after a closed claim is retired.
    pub(super) fn folder_generic_write_forbidden(
        state: &ServiceState,
        app: &str,
        session_id: &str,
    ) -> bool {
        state.sessions.iter().any(|session| {
            session.id == session_id
                && session.owner_app == app
                && matches!(
                    session.protocol.as_str(),
                    wire::PROTOCOL | centeral_sdk::live_folder_upload::PROTOCOL
                )
        }) && state
            .session_routes
            .get(session_id)
            .is_none_or(|routes| !matches!(routes.as_slice(), [route] if route.initiated_by_local))
    }
    pub(super) fn folder_policy_root(&self, approved: &ApprovedExport) -> Result<Option<String>> {
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "Folder registry unavailable")?;
        let export = tables
            .exports
            .get(&approved.id)
            .ok_or("Original folder unavailable")?;
        if export.approved != *approved {
            return Err("Original folder root changed".into());
        }
        Ok(export.policy_root.clone())
    }
    pub(super) fn folder_policy_export(
        &self,
        state: &ServiceState,
        app: &str,
        target: &centeral_sdk::live_folder_policy::FolderPolicyTarget,
    ) -> Result<ApprovedExport> {
        target
            .validate()
            .map_err(|_| "Invalid folder policy target")?;
        if target.provider_instance != self.persistent_forward_instance {
            return Err("Original Provider changed".into());
        }
        let tables = self
            .folder_reads
            .tables
            .lock()
            .map_err(|_| "Folder registry unavailable")?;
        let export = tables
            .exports
            .get(&target.export_id)
            .ok_or("Approved folder unavailable")?;
        if tables.stopped
            || export.closed
            || export.approved.revision != target.export_revision
            || export.approved.app != app
            || !approved_current(state, &export.approved)
        {
            return Err("Original approved folder owner changed".into());
        }
        Ok(export.approved.clone())
    }
    /// Normal hosted admission creates the original claim before publishing Open,
    /// so Stop also owns sessions which have not submitted their first read.
    pub(super) async fn accept_folder_session(
        &self,
        approved: &ApprovedExport,
        requested: &SessionRecord,
    ) -> Result<()> {
        self.accept_folder_session_guarded(approved, requested, None, |state, _, _, _, _| {
            if super::android_upload_reservations::blocks(state,&approved.app,&requested.id){return Err("Typed Android upload host requires original broker admission".into());} Ok(())
        }).await
    }
    // Exact optional requested-event generation and original platform owner
    // guard, evaluated under service state and folder registry before Open.
    // Existing read and Linux callers retain their prior admission behavior.
    async fn accept_folder_session_guarded<G>(
        &self,
        approved: &ApprovedExport,
        requested: &SessionRecord,
        original_generation: Option<u64>,
        before_open: impl FnOnce(&ServiceState, &Tables, &str, [u8; 32], u64) -> Result<G>,
    ) -> Result<()> {
        let network = self
            .network
            .as_ref()
            .ok_or("Folder peer transport unavailable")?;
        let (account, peer, generation) = {
            let state = self.state.lock().await;
            if original_generation.is_none() && super::android_upload_reservations::blocks(&state, &approved.app, &requested.id) {
                return Err("Typed Android upload host requires original broker admission".into());
            }
            let (account, peer) = requested_folder_peer(
                &state,
                &self.persistent_forward_instance,
                approved,
                requested,
            )?;
            let generation = network
                .connection_generation(&peer)
                .ok_or("Folder peer transport unavailable")?;
            if original_generation.is_some_and(|original| original != generation) {
                return Err("Original folder request generation changed".into());
            }
            (account, peer, generation)
        };
        let frame = PeerFrame::SessionState {
            app_id: approved.app.clone(),
            session_id: requested.id.clone(),
            status: SessionStatus::Open,
        };
        let (bytes, _permit) = self
            .serialize_peer_value(&frame, "Folder session response exceeds peer frame")
            .await?;
        let reservation = network
            .reserve_shared(peer, Some(generation), bytes)
            .await?;
        let mut state = self.state.lock().await;
        let mut pending = self.folder_reads.with_active_admission(|| {
            if original_generation.is_none() && super::android_upload_reservations::blocks(&state, &approved.app, &requested.id) {
                return Err("Typed Android upload host requires original broker admission".into());
            }
            if requested_folder_peer(
                &state,
                &self.persistent_forward_instance,
                approved,
                requested,
            )? != (account.clone(), peer)
            {
                return Err("Original folder peer changed".into());
            }
            let mut tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Folder registry unavailable")?;
            let export = tables
                .exports
                .get(&approved.id)
                .ok_or("Original folder export unavailable")?;
            if tables.stopped
                || export.closed
                || export.approved != *approved
                || (requested.protocol == centeral_sdk::live_folder_upload::PROTOCOL
                    && export.uploads.is_none_or(|profile| {
                        centeral_sdk::live_folder_upload::UploadProfile::from_metadata(
                            &requested.metadata,
                        )
                        .and_then(|requested| profile.for_requested(&requested))
                        .is_err()
                    }))
                || tables.sessions.contains_key(&requested.id)
                || tables.sessions.len() >= MAX_DURABLE_SESSIONS
            {
                return Err("Folder session admission is closed or already owned".into());
            }
            // Original Android owner makes its already-persisted lease live
            // here, while incoming events remain excluded by this state lock.
            let _platform_admission = before_open(&state, &tables, &account, peer, generation)?;
            let rollback = snapshot_existing_session_state(&state, &approved.app, &requested.id)
                .ok_or("Original folder session unavailable")?;
            let (_, event) = Self::update_session(
                &mut state,
                &approved.app,
                &requested.id,
                SessionStatus::Open,
            )
            .map_err(|_| "Original folder session transition changed")?;
            tables.sessions.insert(
                requested.id.clone(),
                SessionClaim {
                    app: approved.app.clone(),
                    account: approved.account.clone(),
                    export: approved.clone(),
                    session: requested.clone(),
                    provider_instance: self.persistent_forward_instance.clone(),
                    policy_revision: super::folder_read_policy::revision(&state, approved),
                    peer_account: account.clone(),
                    peer,
                    generation,
                    highest: 0,
                    retired: 0,
                    closed: false,
                    terminal_observed: false,
                },
            );
            drop(tables);
            if let Err(error) = self.persist(&state) {
                restore_existing_session_state(&mut state, rollback);
                if let Some(event) = event {
                    restore_app_event_push(&mut state, event);
                }
                self.folder_reads
                    .tables
                    .lock()
                    .map_err(|_| "Folder registry unavailable")?
                    .sessions
                    .remove(&requested.id);
                return Err(error);
            }
            // Persisted admission remains owned even if this exact connection
            // fails at commit. The retained host job then closes that claim.
            reservation.commit().map(|pending| pending.retain())
        })?;
        drop(state);
        pending.settle().await
    }
    pub(super) async fn reject_folder_session(
        &self,
        approved: &ApprovedExport,
        requested: &SessionRecord,
    ) -> Result<()> {
        if requested.owner_app != approved.app
            || !matches!(
                requested.protocol.as_str(),
                wire::PROTOCOL | centeral_sdk::live_folder_upload::PROTOCOL
            )
            || requested.transport != SessionTransport::ReliableStream
            || requested.metadata.get("centeral.live_folder.export_id") != Some(&approved.id)
            || requested
                .metadata
                .get("centeral.live_folder.export_revision")
                != Some(&approved.revision.to_string())
        {
            return Err("Folder rejection belongs to another export or protocol".into());
        }
        let network = self
            .network
            .as_ref()
            .ok_or("Folder peer transport unavailable")?;
        let (peer, generation) = {
            let mut state = self.state.lock().await;
            if super::android_upload_reservations::blocks(&state,&approved.app,&requested.id){
                return Err("Typed Android upload host requires original broker rejection".into());
            }
            if state.local_public_key != approved.account {
                return Err("Original folder account changed".into());
            }
            let current = state
                .sessions
                .iter()
                .find(|row| row.id == requested.id && row.owner_app == approved.app)
                .ok_or("Original folder session unavailable")?;
            if !Self::same_session_identity(current, requested) {
                return Err("Original folder request changed".into());
            }
            if matches!(
                current.status,
                SessionStatus::Closed | SessionStatus::Rejected
            ) {
                return Ok(());
            }
            if current.status != SessionStatus::Requested {
                return Err("Original folder request is already admitted".into());
            }
            let Some([route]) = state.session_routes.get(&requested.id).map(Vec::as_slice) else {
                return Err("Original folder route unavailable".into());
            };
            if route.initiated_by_local {
                return Err("Folder request is not incoming".into());
            }
            let peer = decode_public_key(
                route
                    .device_id
                    .as_deref()
                    .ok_or("Folder peer device unavailable")?,
            )?;
            let generation = network
                .connection_generation(&peer)
                .ok_or("Folder peer transport unavailable")?;
            let rollback = snapshot_existing_session_state(&state, &approved.app, &requested.id)
                .ok_or("Original folder session unavailable")?;
            let (_, event) = Self::update_session(
                &mut state,
                &approved.app,
                &requested.id,
                SessionStatus::Rejected,
            )
            .map_err(|_| "Original folder request changed")?;
            if let Err(error) = self.persist(&state) {
                restore_existing_session_state(&mut state, rollback);
                if let Some(event) = event {
                    restore_app_event_push(&mut state, event);
                }
                return Err(error);
            }
            (peer, generation)
        };
        let frame = PeerFrame::SessionState {
            app_id: approved.app.clone(),
            session_id: requested.id.clone(),
            status: SessionStatus::Rejected,
        };
        let (bytes, _permit) = self
            .serialize_peer_value(&frame, "Folder rejection exceeds peer frame")
            .await?;
        let _ = network
            .send_shared_on_generation(peer, generation, bytes)
            .await;
        Ok(())
    }
    pub(super) async fn folder_host_events(
        &self,
        approved: &ApprovedExport,
        after_sequence: u64,
        limit: u32,
        timeout_ms: u64,
    ) -> Result<(u64, Vec<EventRecord>)> {
        if limit == 0 || limit > 128 || timeout_ms > 30_000 {
            return Err("Invalid folder event window".into());
        }
        let Response::Events(events) = self
            .handle(
                &approved.app,
                Request::WaitEvents {
                    after_sequence,
                    limit,
                    timeout_ms,
                },
            )
            .await
        else {
            return Err("Original folder event stream unavailable".into());
        };
        let cursor = events.last().map_or(after_sequence, |event| event.sequence);
        let state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            let tables = self.folder_reads.tables.lock().map_err(|_| "Folder registry unavailable")?;
            let export = tables.exports.get(&approved.id).ok_or("Original folder export unavailable")?;
            if tables.stopped || export.closed || export.approved != *approved || !approved_current(&state, approved) {
                return Err("Original folder export changed".into());
            }
            let events = events.into_iter().filter(|event| match &event.event {
                Event::SessionRequested(session) => session.owner_app == approved.app && session.protocol == wire::PROTOCOL
                    && session.transport == SessionTransport::ReliableStream
                    && session.metadata.get("centeral.live_folder.export_id") == Some(&approved.id)
                    && session.metadata.get("centeral.live_folder.export_revision") == Some(&approved.revision.to_string()),
                Event::SessionChanged(session) => tables.sessions.get(&session.id).is_some_and(|claim|
                    claim.export == *approved && Self::same_session_identity(session, &claim.session)),
                // Commands from the exact existing session remain observable
                // after Read is withdrawn so CloseCopy can release owned IO.
                // Begin/Output still reauthorize every read; this is no IO lease.
                Event::SessionData { session_id, .. } => tables.sessions.get(session_id).is_some_and(|claim|
                    claim.export == *approved
                        && state.sessions.iter().any(|session| Self::same_session_identity(session, &claim.session))
                        && state.session_routes.get(session_id).is_some_and(|routes|
                            matches!(routes.as_slice(), [route] if !route.initiated_by_local
                                && route.account_public_key == claim.peer_account
                                && route.device_id.as_deref() == Some(hex::encode(claim.peer).as_str())))),
                _ => false,
            }).collect();
            Ok((cursor, events))
        })
    }
    async fn begin_folder_read_inner(
        &self,
        app: &str,
        export_id: String,
        export_revision: u64,
        session_id: String,
        request_id: u64,
        operation: FolderReadOperation,
    ) -> Result<FolderReadTicket> {
        wire::validate_id(&export_id).map_err(|error| error.to_string())?;
        operation.validate().map_err(|error| error.to_string())?;
        if request_id == 0 {
            return Err("folder request identifier is zero".into());
        }
        let network = self
            .network
            .as_ref()
            .ok_or("folder peer transport unavailable")?;
        let state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            let mut tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            if tables.stopped {
                return Err("folder Provider stopped".into());
            }
            let export = tables
                .exports
                .get(&export_id)
                .ok_or("approved folder export unavailable")?;
            if export.closed
                || export.approved.app != app
                || export.approved.revision != export_revision
                || !approved_current(&state, &export.approved)
            {
                return Err("approved folder export changed".into());
            }
            let approved = export.approved.clone();
            // Repeated Begin only recovers the exact original ticket; it never
            // creates another IO admission. Caller must inspect state, not reread.
            if let Some(ticket) = tables.tickets.values().find(|ticket| {
                ticket.mutable.lock().is_ok_and(|inner| {
                    inner.record.session_id == session_id && inner.record.request_id == request_id
                })
            }) {
                let record = ticket.snapshot()?;
                if ticket.app != app
                    || ticket.account != state.local_public_key
                    || record.export_id != export_id
                    || record.export_revision != export_revision
                    || record.operation != operation
                {
                    return Err("folder request intent changed".into());
                }
                return Ok(record);
            }
            if tables.tickets.len() >= wire::MAX_TICKETS {
                return Err("folder ticket capacity reached; acknowledge settled reads".into());
            }
            if !tables.sessions.contains_key(&session_id) {
                if tables.sessions.len() >= MAX_DURABLE_SESSIONS {
                    return Err("folder session capacity reached".into());
                }
                let session = state
                    .sessions
                    .iter()
                    .find(|row| row.id == session_id && row.owner_app == app)
                    .ok_or("original folder session unavailable")?
                    .clone();
                if session.protocol != wire::PROTOCOL {
                    return Err("Folder read requires the readonly protocol".into());
                }
                let Some([route]) = state.session_routes.get(&session_id).map(Vec::as_slice) else {
                    return Err("folder session requires one authenticated peer".into());
                };
                let peer = decode_public_key(
                    route
                        .device_id
                        .as_deref()
                        .ok_or("folder peer device unavailable")?,
                )?;
                let generation = network
                    .connection_generation(&peer)
                    .ok_or("folder peer transport unavailable")?;
                let claim = SessionClaim {
                    app: app.into(),
                    account: state.local_public_key.clone(),
                    export: approved.clone(),
                    session,
                    provider_instance: self.persistent_forward_instance.clone(),
                    policy_revision: super::folder_read_policy::revision(&state, &approved),
                    peer_account: route.account_public_key.clone(),
                    peer,
                    generation,
                    highest: 0,
                    retired: 0,
                    closed: false,
                    terminal_observed: false,
                };
                if !claim_current(&state, &claim) {
                    return Err("folder session is not open and authorized".into());
                }
                tables.sessions.insert(session_id.clone(), claim);
            }
            let claim = tables
                .sessions
                .get(&session_id)
                .ok_or("folder claim unavailable")?;
            if claim.export != approved
                || claim.session.protocol != wire::PROTOCOL
                || !claim_current(&state, claim)
                || request_id <= claim.retired
                || request_id <= claim.highest
                || !network.is_current_generation(&claim.peer, claim.generation)
            {
                return Err("folder request or original session retired".into());
            }
            let record = FolderReadTicket {
                id: new_id(),
                export_id,
                export_revision,
                session_id: session_id.clone(),
                request_id,
                operation,
                admission: FolderReadAdmission::Open,
                next_sequence: 1,
                completed: false,
                outputs: Vec::new(),
                provider_outputs_settled: true,
                filesystem_workers: FolderFilesystemWorkers::NotObserved,
            };
            let (cancelled, _) = watch::channel(false);
            let ticket = Arc::new(Ticket {
                app: app.into(),
                account: state.local_public_key.clone(),
                closed: AtomicBool::new(false),
                adapter_claimed: AtomicBool::new(false),
                cancelled,
                join_gate: Mutex::new(()),
                mutable: SyncMutex::new(Mutable {
                    record,
                    sent: 0,
                    worker: None,
                    worker_failure: false,
                }),
                watcher: SyncMutex::new(None),
            });
            let weak = Arc::downgrade(&ticket);
            let watcher =
                network.watch_connection_generation(claim.peer, claim.generation, move || {
                    if let Some(ticket) = weak.upgrade() {
                        ticket.stop();
                    }
                })?;
            *ticket
                .watcher
                .lock()
                .map_err(|_| "folder watcher unavailable")? = Some(watcher);
            if ticket.closed.load(Ordering::Acquire) {
                return Err("folder transport retired during admission".into());
            }
            tables
                .sessions
                .get_mut(&session_id)
                .ok_or("folder claim unavailable")?
                .highest = request_id;
            let record = ticket.snapshot()?;
            tables.tickets.insert(record.id.clone(), ticket);
            Ok(record)
        })
    }
    pub(super) async fn begin_folder_read(
        &self,
        app: &str,
        export_id: String,
        export_revision: u64,
        session_id: String,
        request_id: u64,
        operation: FolderReadOperation,
    ) -> Response {
        match self
            .begin_folder_read_inner(
                app,
                export_id,
                export_revision,
                session_id,
                request_id,
                operation,
            )
            .await
        {
            Ok(record) => Response::FolderRead(record),
            Err(error) => rejected("folder_read", &error),
        }
    }
    /// Internal adapter cancellation subscription. External SDK callers must
    /// observe Get/Close; this does not imply their filesystem worker joined.
    #[allow(dead_code)]
    pub(super) async fn watch_folder_read(
        &self,
        app: &str,
        id: &str,
    ) -> Result<watch::Receiver<bool>> {
        let state = self.state.lock().await;
        Ok(self
            .folder_reads
            .original(&state, app, id)?
            .cancelled
            .subscribe())
    }
    pub(super) async fn get_folder_read(&self, app: &str, id: &str, close: bool) -> Response {
        let ticket = {
            let state = self.state.lock().await;
            match self.folder_reads.original(&state, app, id) {
                Ok(ticket) => {
                    if close {
                        ticket.stop();
                    }
                    ticket
                }
                Err(error) => return rejected("folder_read", &error),
            }
        };
        // Nonblocking recovery is always available; Close does not infer an
        // external filesystem-worker join from local cancellation or output.
        match ticket.snapshot() {
            Ok(record) => Response::FolderRead(record),
            Err(error) => rejected("folder_read", &error),
        }
    }
    pub(super) async fn folder_read_output(
        &self,
        app: &str,
        id: String,
        sequence: u64,
        result: FolderReadResult,
    ) -> Response {
        match self
            .folder_read_output_inner(app, id, sequence, result)
            .await
        {
            Ok(record) => Response::FolderRead(record),
            Err(error) => rejected("folder_read", &error),
        }
    }
    async fn folder_read_output_inner(
        &self,
        app: &str,
        id: String,
        sequence: u64,
        result: FolderReadResult,
    ) -> Result<FolderReadTicket> {
        let ticket = {
            let state = self.state.lock().await;
            self.folder_reads.original(&state, app, &id)?
        };
        let mut stopped = ticket.cancelled.subscribe();
        if *stopped.borrow() {
            return Err("folder ticket closed".into());
        }
        // Reap only the previously finished job before another commit. This
        // never polls or aborts an unresolved previous write as a new operation.
        {
            let inner = ticket
                .mutable
                .lock()
                .map_err(|_| "folder ticket unavailable")?;
            if !inner.record.provider_outputs_settled || inner.worker_failure {
                return Err("original folder output remains unresolved".into());
            }
        }
        ticket.join().await?;
        let (record, sent) = {
            let inner = ticket
                .mutable
                .lock()
                .map_err(|_| "folder ticket unavailable")?;
            if sequence != inner.record.next_sequence
                || inner.record.completed
                || inner.record.outputs.len() >= wire::MAX_OUTPUTS
            {
                return Err(
                    "folder output sequence is unavailable; query the original receipt".into(),
                );
            }
            (inner.record.clone(), inner.sent)
        };
        let (next_sent, terminal) = result
            .validate_for(&record.operation, sent)
            .map_err(|error| error.to_string())?;
        // Preserve the final slot for completion/failure; short reads cannot
        // leave an Open ticket whose terminal output is structurally impossible.
        if sequence == wire::MAX_OUTPUTS as u64 && !terminal {
            return Err("folder output budget requires a terminal result or explicit Close".into());
        }
        let payload = wire::encode_result_frame(&record, sequence, &result)
            .map_err(|error| error.to_string())?;
        if payload.len() > MAX_TUNNEL_STREAM_CHUNK {
            return Err("folder frame exceeds session chunk".into());
        }
        let (peer, generation) = {
            let state = self.state.lock().await;
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            let claim = tables
                .sessions
                .get(&record.session_id)
                .ok_or("folder claim unavailable")?;
            if !claim_current(&state, claim) {
                return Err("folder authority retired".into());
            }
            (claim.peer, claim.generation)
        };
        let frame = SessionPayloadFrameRef {
            frame: "session_payload",
            app_id: app,
            session_id: &record.session_id,
            payload: &payload,
            datagram: false,
        };
        let (bytes, _serialization_permit) = tokio::select! {
            biased;
            _ = wait_cancelled(&mut stopped) => return Err("folder read cancelled".into()),
            value = self.serialize_peer_value(&frame, "folder output exceeds peer frame") => value?,
        };
        let network = self
            .network
            .as_ref()
            .ok_or("folder transport unavailable")?;
        let reservation = tokio::select! {
            biased;
            _ = wait_cancelled(&mut stopped) => return Err("folder read cancelled".into()),
            value = network.reserve_shared(peer, Some(generation), bytes) => value?,
        };
        #[cfg(test)]
        self.folder_read_before_commit().await;
        let executor = tokio::runtime::Handle::try_current()
            .map_err(|_| "folder output executor unavailable")?;
        let state = self.state.lock().await;
        self.folder_reads.with_active_admission(|| {
            let tables = self
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "folder registry unavailable")?;
            let claim = tables
                .sessions
                .get(&record.session_id)
                .ok_or("folder claim unavailable")?;
            let export = tables
                .exports
                .get(&record.export_id)
                .ok_or("folder export unavailable")?;
            let mut inner = ticket
                .mutable
                .lock()
                .map_err(|_| "folder ticket unavailable")?;
            if tables.stopped
                || ticket.closed.load(Ordering::Acquire)
                || export.closed
                || export.approved != claim.export
                || !claim_current(&state, claim)
                || inner.record.next_sequence != sequence
                || inner.record.completed
                || !inner.record.provider_outputs_settled
                || inner.worker.is_some()
                || inner.worker_failure
                || inner.sent != sent
                || claim.peer != peer
                || claim.generation != generation
            {
                return Err("folder authority or sequence changed before output".into());
            }
            let next_sequence = sequence.checked_add(1).ok_or("folder sequence exhausted")?;
            // No await or route lookup between the final permission check and enqueue.
            let mut pending = reservation.commit()?.retain();
            inner.sent = next_sent;
            inner.record.next_sequence = next_sequence;
            inner.record.completed = terminal;
            inner.record.provider_outputs_settled = false;
            inner.record.outputs.push(FolderReadOutputRecord {
                sequence,
                settlement: FolderOutputSettlement::Pending,
                error: None,
            });
            if terminal {
                ticket.stop();
            }
            let owned = ticket.clone();
            // Store the real worker before returning/polling another await. Neither
            // an IPC cancellation nor Close can drop this original acknowledgement.
            inner.worker = Some(executor.spawn(async move {
                let result = pending.settle().await;
                if let Ok(mut inner) = owned.mutable.lock() {
                    if let Some(output) = inner
                        .record
                        .outputs
                        .iter_mut()
                        .find(|output| output.sequence == sequence)
                    {
                        output.settlement = if result.is_ok() {
                            FolderOutputSettlement::Written
                        } else {
                            FolderOutputSettlement::Failed
                        };
                        output.error = result.err().map(|_| "transport".into());
                    }
                    inner.record.provider_outputs_settled = true;
                }
            }));
            let mut snapshot = inner.record.clone();
            if ticket.closed.load(Ordering::Acquire) {
                snapshot.admission = FolderReadAdmission::Closed;
            }
            Ok(snapshot)
        })
    }
    pub(super) async fn retire_folder_reads(
        &self,
        app: &str,
        export_id: &str,
        export_revision: u64,
        session_id: &str,
        through: u64,
    ) -> Response {
        let acknowledged = {
            let state = self.state.lock().await;
            let tables = match self.folder_reads.tables.lock() {
                Ok(tables) => tables,
                Err(_) => return rejected("folder_read", "folder registry unavailable"),
            };
            let Some(export) = tables.exports.get(export_id) else {
                return rejected("folder_read", "original export unavailable");
            };
            if export.approved.app != app
                || export.approved.account != state.local_public_key
                || export_revision == 0
            {
                return rejected("folder_read", "folder export owner changed");
            }
            if export_revision <= export.retired_revision {
                return rejected(
                    "folder_epoch_retired",
                    "original export epoch was explicitly retired",
                );
            }
            let Some(claim) = tables.sessions.get(session_id) else {
                return rejected("folder_read", "original folder claim unavailable");
            };
            if claim.export.id != export_id
                || claim.export.revision != export_revision
                || claim.app != app
                || claim.account != state.local_public_key
                || through == 0
                || through > claim.highest
            {
                return rejected("folder_read", "folder retirement owner or prefix differs");
            }
            let mut tickets = Vec::new();
            for ticket in tables.tickets.values() {
                let inner = match ticket.mutable.lock() {
                    Ok(inner) => inner,
                    Err(_) => return rejected("folder_read", "folder ticket unavailable"),
                };
                if inner.record.session_id == session_id && inner.record.request_id <= through {
                    if !ticket.closed.load(Ordering::Acquire)
                        || !inner.record.provider_outputs_settled
                        || inner.worker_failure
                    {
                        return rejected(
                            "folder_read",
                            "folder retirement still owns unsettled work",
                        );
                    }
                    tickets.push(ticket.clone());
                }
            }
            tickets
        };
        for ticket in acknowledged {
            if let Err(error) = ticket.join().await {
                return rejected("folder_read", &error);
            }
        }
        let state = self.state.lock().await;
        let mut tables = match self.folder_reads.tables.lock() {
            Ok(tables) => tables,
            Err(_) => return rejected("folder_read", "folder registry unavailable"),
        };
        let Some(export) = tables.exports.get(export_id) else {
            return rejected("folder_read", "original export unavailable");
        };
        if export.approved.app != app
            || export.approved.account != state.local_public_key
            || export_revision == 0
        {
            return rejected("folder_read", "folder export owner changed");
        }
        if export_revision <= export.retired_revision {
            return rejected(
                "folder_epoch_retired",
                "original export epoch was explicitly retired",
            );
        }
        let Some(claim) = tables.sessions.get(session_id) else {
            return rejected("folder_read", "original folder claim unavailable");
        };
        if claim.export.id != export_id
            || claim.export.revision != export_revision
            || claim.app != app
            || claim.account != state.local_public_key
            || through == 0
            || through > claim.highest
        {
            return rejected("folder_read", "folder retirement owner or prefix differs");
        }
        let mut remove = Vec::new();
        for (id, ticket) in &tables.tickets {
            let inner = match ticket.mutable.lock() {
                Ok(inner) => inner,
                Err(_) => return rejected("folder_read", "folder ticket unavailable"),
            };
            if inner.record.session_id == session_id && inner.record.request_id <= through {
                if !ticket.closed.load(Ordering::Acquire)
                    || !inner.record.provider_outputs_settled
                    || inner.worker_failure
                    || inner
                        .worker
                        .as_ref()
                        .is_some_and(|worker| !worker.is_finished())
                {
                    return rejected("folder_read", "folder retirement still owns unsettled work");
                }
                remove.push(id.clone());
            }
        }
        // Caller explicitly acknowledges terminal receipts. One high-water per
        // original session prevents old Begin requests from being readmitted.
        if let Some(claim) = tables.sessions.get_mut(session_id) {
            claim.retired = claim.retired.max(through);
        }
        for id in remove {
            tables.tickets.remove(&id);
        }
        Response::FolderReadsRetired(wire::FolderReadsRetired {
            export_id: export_id.into(),
            export_revision,
            session_id: session_id.into(),
            through_request: through,
        })
    }
}
#[cfg(test)]
pub(super) struct CommitHook {
    pub reached: Notify,
    pub release: Notify,
}
/// The desktop LIB fixture selects a successful Begin at the existing upload
/// reserved-output boundary. Drop releases the exact sender on error paths.
#[cfg(all(test, target_os = "linux", feature = "desktop"))]
pub(crate) struct FolderReplyHold {
    hook: Arc<CommitHook>,
    registry: std::sync::Weak<Registry>,
}
#[cfg(all(test, target_os = "linux", feature = "desktop"))]
impl FolderReplyHold {
    pub(crate) async fn reached(&self) {
        self.hook.reached.notified().await;
    }
    pub(crate) fn release(&self) {
        self.hook.release.notify_one();
    }
}
#[cfg(all(test, target_os = "linux", feature = "desktop"))]
impl Drop for FolderReplyHold {
    fn drop(&mut self) {
        self.release();
        if let Some(registry) = self.registry.upgrade()
            && let Ok(mut slot) = registry.before_upload_begin_reply.lock()
            && slot
                .as_ref()
                .is_some_and(|hook| Arc::ptr_eq(hook, &self.hook))
        {
            slot.take();
        }
    }
}
#[cfg(test)]
impl CenteralService {
    /// Hold successful Begin only (Receiving/zero bytes, operation == reply ID),
    /// allowing the production capability recheck to complete first.
    /// Reject a queued hook. Once consumed, the fixture must retain and release
    /// its sole outstanding hold before arming another; this is a one-shot hook.
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) fn hold_folder_upload_begin_reply_for_test(&self) -> Result<FolderReplyHold> {
        let mut slot = self
            .folder_reads
            .before_upload_begin_reply
            .lock()
            .map_err(|_| "Original folder reply hook unavailable")?;
        if slot.is_some() {
            return Err("Original folder reply hook already armed".into());
        }
        let hook = Arc::new(CommitHook {
            reached: Notify::new(),
            release: Notify::new(),
        });
        *slot = Some(hook.clone());
        Ok(FolderReplyHold {
            hook,
            registry: Arc::downgrade(&self.folder_reads),
        })
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    async fn folder_upload_before_commit(
        &self,
        response: &centeral_sdk::live_folder_upload::Response,
    ) {
        use centeral_sdk::live_folder_upload::{Phase, Reply};
        if matches!(&response.reply, Reply::State { receipt }
            if receipt.phase == Phase::Receiving && receipt.bytes == 0 && receipt.operation == response.id)
        {
            let hook = self
                .folder_reads
                .before_upload_begin_reply
                .lock()
                .ok()
                .and_then(|mut hook| hook.take());
            if let Some(hook) = hook {
                hook.reached.notify_one();
                hook.release.notified().await;
            }
        }
        // Preserve the original generic hook used by the Provider regressions.
        self.folder_read_before_commit().await;
    }
    async fn folder_read_before_commit(&self) {
        let hook = self
            .folder_reads
            .before_commit
            .lock()
            .ok()
            .and_then(|mut hook| hook.take());
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.release.notified().await;
        }
    }
}
async fn wait_cancelled(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() || receiver.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
#[path = "folder_read_tests.rs"]
mod tests;
