//! Durable caller operation identities for retrying uncertain session admission.

use super::*;
use centeral_sdk::protocol::SessionOperationId;

const MAX_APPLICATION_OPERATION_NAMESPACES: usize = 64;

pub(super) type DispatchLocks = HashMap<String, std::sync::Weak<Mutex<()>>>;

#[cfg(test)]
#[derive(Default)]
pub(super) struct DispatchTestHook {
    pub(super) reached: Notify,
    pub(super) release: Notify,
    pub(super) pause_dispatch: bool,
    pub(super) dispatch_reached: Notify,
    pub(super) dispatch_release: Notify,
    pub(super) dispatch_attempts: std::sync::atomic::AtomicUsize,
    pub(super) dispatch_continued: std::sync::atomic::AtomicUsize,
}

/// The existing durable operation ledger distinguishes only local typed
/// native owners. No caller/peer supplied metadata can choose this kind.
#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="snake_case")]
pub(super) enum NativeSessionOwner{ReviewedRead,ControlFile}
const NATIVE_READ_APP:&str="centeral.shared-folders";
const NATIVE_FILE_APP:&str="com.smallthingz.centeral.files";
impl NativeSessionOwner{
    fn app(self)->&'static str{match self{Self::ReviewedRead=>NATIVE_READ_APP,Self::ControlFile=>NATIVE_FILE_APP}}
    fn accepts_session(self,session:&SessionRecord)->bool{
        if session.owner_app!=self.app()||session.transport!=SessionTransport::ReliableStream||!matches!(session.target,Target::Device{..}){
            return false;
        }
        match self{
            Self::ReviewedRead=>session.protocol==centeral_sdk::live_folder::PROTOCOL,
            Self::ControlFile=>session.protocol==centeral_sdk::file_transfer::PROTOCOL
                &&session.metadata.len()==1&&centeral_sdk::file_transfer::TransferOffer::from_metadata(&session.metadata).is_ok(),
        }
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct SessionOperationNamespace {
    pub(super) retired_through: u64,
    pub(super) sessions: BTreeMap<u64, String>,
    /// Existing native ledger, one explicitly typed local owner kind.
    /// Absence retains the original generic namespace shape. The private
    /// reviewed-read prototype was not deployed; no legacy native alias.
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub(super) native_owner:Option<NativeSessionOwner>,
}
pub(super) fn native_owned_namespace(state:&ServiceState,app:&str,namespace:&str)->bool{
    state.session_operations.get(app).and_then(|rows|rows.get(namespace)).is_some_and(|row|row.native_owner.is_some())
}
pub(super) fn native_session_owner(state:&ServiceState,app:&str,id:&str)->Option<NativeSessionOwner>{
    state.session_operations.get(app).into_iter().flat_map(BTreeMap::values)
        .find_map(|row|row.native_owner.filter(|owner|owner.app()==app&&row.sessions.values().any(|session|session==id)))
}
pub(super) fn native_read_session(state:&ServiceState,app:&str,id:&str)->bool{
    native_session_owner(state,app,id)==Some(NativeSessionOwner::ReviewedRead)
}
fn native_owned_operation(state:&ServiceState,owner:NativeSessionOwner,operation:&SessionOperationId,session:&str)->bool{
    operation.is_valid()&&state.session_operations.get(owner.app())
        .and_then(|rows|rows.get(&operation.namespace))
        .is_some_and(|row|row.native_owner==Some(owner)&&row.retired_through<operation.sequence
            &&row.sessions.get(&operation.sequence).is_some_and(|id|id==session))
}
fn native_read_operation(state:&ServiceState,operation:&SessionOperationId,session:&str)->bool{
    native_owned_operation(state,NativeSessionOwner::ReviewedRead,operation,session)
}
/// Future original file actor admission checks its immutable offered bytes
/// as well as the same durable native operation and selected file identity.
pub(super) fn native_file_operation(state:&ServiceState,operation:&SessionOperationId,session:&SessionRecord,
    offer:&centeral_sdk::file_transfer::TransferOffer)->bool{
    native_owned_operation(state,NativeSessionOwner::ControlFile,operation,&session.id)
        &&NativeSessionOwner::ControlFile.accepts_session(session)
        &&centeral_sdk::file_transfer::TransferOffer::from_metadata(&session.metadata).is_ok_and(|stored|stored==*offer)
        &&state.sessions.iter().any(|row|row==session)
}


fn namespace_count(state: &ServiceState) -> usize {
    state
        .session_operations
        .values()
        .fold(0usize, |count, namespaces| {
            count.saturating_add(namespaces.len())
        })
}

fn operation_count(state: &ServiceState) -> usize {
    state
        .session_operations
        .values()
        .flat_map(BTreeMap::values)
        .fold(0usize, |count, namespace| {
            count.saturating_add(namespace.sessions.len())
        })
}

fn namespace_admission_available(state: &ServiceState, app_id: &str, namespace: &str) -> bool {
    state
        .session_operations
        .get(app_id)
        .is_some_and(|namespaces| namespaces.contains_key(namespace))
        || (namespace_count(state) < MAX_DURABLE_SESSIONS
            && state
                .session_operations
                .get(app_id)
                .map_or(0, BTreeMap::len)
                < MAX_APPLICATION_OPERATION_NAMESPACES)
}

fn restore_namespace(
    state: &mut ServiceState,
    app_id: &str,
    namespace: &str,
    previous: Option<SessionOperationNamespace>,
) {
    if let Some(previous) = previous {
        state
            .session_operations
            .entry(app_id.into())
            .or_default()
            .insert(namespace.into(), previous);
    } else if let Some(namespaces) = state.session_operations.get_mut(app_id) {
        namespaces.remove(namespace);
        if namespaces.is_empty() {
            state.session_operations.remove(app_id);
        }
    }
}

pub(super) fn pinned_session_ids(state: &ServiceState) -> HashSet<String> {
    state
        .session_operations
        .values()
        .flat_map(BTreeMap::values)
        .flat_map(|namespace| namespace.sessions.values().cloned())
        .collect()
}

pub(super) fn valid_operation_state(state: &ServiceState) -> bool {
    if namespace_count(state) > MAX_DURABLE_SESSIONS
        || operation_count(state) > MAX_DURABLE_SESSIONS
    {
        return false;
    }
    let sessions = state
        .sessions
        .iter()
        .map(|session| (session.id.as_str(), session))
        .collect::<HashMap<_, _>>();
    let mut indexed = HashSet::new();
    for (app_id, namespaces) in &state.session_operations {
        if !validate_app_id(app_id) || namespaces.len() > MAX_APPLICATION_OPERATION_NAMESPACES {
            return false;
        }
        let mut app_operations = 0usize;
        for (namespace_id, namespace) in namespaces {
            if !SessionOperationId::valid_namespace(namespace_id)
                || (namespace.native_owner.is_some_and(|owner|owner.app()!=app_id)) {
                return false;
            }
            app_operations = app_operations.saturating_add(namespace.sessions.len());
            if app_operations > MAX_DURABLE_SESSIONS {
                return false;
            }
            for (sequence, session_id) in &namespace.sessions {
                if *sequence == 0
                    || *sequence <= namespace.retired_through
                    || !indexed.insert(session_id.as_str())
                {
                    return false;
                }
                if !sessions
                    .get(session_id.as_str())
                    .is_some_and(|session| session.owner_app == *app_id
                        && namespace.native_owner.is_none_or(|owner|owner.accepts_session(session)))
                {
                    return false;
                }
                if !state
                    .session_routes
                    .get(session_id)
                    .is_some_and(|routes| routes.iter().all(|route| route.initiated_by_local)
                        &&(namespace.native_owner!=Some(NativeSessionOwner::ControlFile)
                            ||matches!(routes.as_slice(),[route] if route.account_public_key==state.local_public_key
                                &&sessions.get(session_id.as_str()).is_some_and(|session|matches!(&session.target,Target::Device{device_id} if route.device_id.as_ref()==Some(device_id))))))
                {
                    return false;
                }
            }
        }
    }
    true
}

impl CenteralService {
    pub(super) async fn session_operation_is_indexed(&self, session_id: &str) -> bool {
        let state = self.state.lock().await;
        state
            .session_operations
            .values()
            .flat_map(BTreeMap::values)
            .any(|namespace| namespace.sessions.values().any(|id| id == session_id))
    }

    pub(super) fn session_operation_dispatch_lock(&self, app_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self
            .session_operation_dispatch_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = locks.get(app_id).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(app_id.into(), Arc::downgrade(&lock));
        lock
    }

    pub(super) async fn session_operation_guard_for_session(
        &self,
        session_id: &str,
        expected_app: Option<&str>,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let app_id = {
            let state = self.state.lock().await;
            let session = state
                .sessions
                .iter()
                .find(|session| session.id == session_id)?;
            if expected_app.is_some_and(|app| app != session.owner_app) {
                return None;
            }
            if !state
                .session_operations
                .get(&session.owner_app)
                .is_some_and(|namespaces| {
                    namespaces
                        .values()
                        .any(|namespace| namespace.sessions.values().any(|id| id == session_id))
                })
            {
                return None;
            }
            session.owner_app.clone()
        };
        Some(
            self.session_operation_dispatch_lock(&app_id)
                .lock_owned()
                .await,
        )
    }

    pub(super) async fn get_session_operation(
        &self,
        app_id: &str,
        operation: SessionOperationId,
    ) -> Response {
        if !validate_app_id(app_id) || !operation.is_valid() {
            return rejected("operation_id", "invalid session operation identity");
        }
        let state = self.state.lock().await;
        if native_owned_namespace(&state,app_id,&operation.namespace){
            return rejected("operation_reserved","Original typed status requires its native owner");
        }
        let Some(namespace) = state
            .session_operations
            .get(app_id)
            .and_then(|namespaces| namespaces.get(&operation.namespace))
        else {
            return Response::SessionOperation(None);
        };
        if operation.sequence <= namespace.retired_through {
            return rejected(
                "operation_retired",
                "session operation has been retired and cannot be reused",
            );
        }
        let Some(session_id) = namespace.sessions.get(&operation.sequence) else {
            return Response::SessionOperation(None);
        };
        match state
            .sessions
            .iter()
            .find(|session| session.id == *session_id && session.owner_app == app_id)
        {
            Some(session) => Response::SessionOperation(Some(session.clone())),
            None => rejected(
                "operation_state",
                "session operation receipt has no matching session",
            ),
        }
    }

    pub(super) async fn open_session_idempotent(
        &self,
        app_id: &str,
        operation: SessionOperationId,
        target: Target,
        protocol: String,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
    ) -> Response {
        self.open_session_idempotent_guarded(
            app_id, operation, target, protocol, transport, metadata, None,
        )
        .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Keep the existing protocol request fields intact while adding the private original UDP owner fence"
    )]
    pub(super) async fn open_session_idempotent_for_udp(
        &self,
        app_id: &str,
        operation: SessionOperationId,
        target: Target,
        protocol: String,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
        authority: &persistent_operations::UdpChildAuthority,
    ) -> Response {
        self.open_session_idempotent_guarded(
            app_id,
            operation,
            target,
            protocol,
            transport,
            metadata,
            Some(authority),
        )
        .await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Keep the existing protocol request fields intact while adding the private original UDP owner fence"
    )]
    async fn open_session_idempotent_guarded(
        &self,
        app_id: &str,
        operation: SessionOperationId,
        target: Target,
        protocol: String,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
        udp_authority: Option<&persistent_operations::UdpChildAuthority>,
    ) -> Response {
        if !validate_app_id(app_id) || !operation.is_valid() {
            return rejected("operation_id", "invalid session operation identity");
        }
        if !validate_protocol(&protocol) {
            return rejected("protocol", "invalid application protocol id");
        }
        if !session_metadata_within_limits(&metadata) {
            return rejected("metadata", "session metadata exceeds provider limits");
        }
        if centeral_sdk::android_upload_only::is_dedicated_metadata(&metadata) {
            return rejected(
                "reserved_upload",
                "upload-only initial Open requires original typed selection",
            );
        }
        let _dispatch = self
            .session_operation_dispatch_lock(app_id)
            .lock_owned()
            .await;
        let _registration = if udp_authority.is_some() {
            Some(self.controlled.registration_gate.lock().await)
        } else {
            None
        };
        let mut state = self.state.lock().await;
        if native_owned_namespace(&state,app_id,&operation.namespace){
            return rejected("operation_reserved","Original typed operation requires its native owner");
        }
        if udp_authority.is_none()&&Self::udp_internal_namespace(&state,app_id,&operation.namespace){
            return rejected(
                "operation_reserved",
                "session namespace belongs to a retained UDP listener",
            );
        }

        if let Some(authority) = udp_authority {
            if let Err(error) = self.validate_udp_child_authority(&state, app_id, authority, true) {
                return rejected("udp_owner_changed", &error);
            }
            if authority.operation_id != operation
                || transport != SessionTransport::Datagram
                || protocol != "centeral.tunnel.udp"
                || !self.udp_child_request_matches(&state, app_id, authority, &target, &metadata)
            {
                return rejected("udp_owner_changed", "UDP child request changed");
            }
        }
        if let Some(namespace) = state
            .session_operations
            .get(app_id)
            .and_then(|namespaces| namespaces.get(&operation.namespace))
        {
            if operation.sequence <= namespace.retired_through {
                return rejected(
                    "operation_retired",
                    "session operation has been retired and cannot be reused",
                );
            }
            if let Some(session_id) = namespace.sessions.get(&operation.sequence) {
                let Some(session) = state
                    .sessions
                    .iter()
                    .find(|session| session.id == *session_id && session.owner_app == app_id)
                    .cloned()
                else {
                    return rejected(
                        "operation_state",
                        "session operation receipt has no matching session",
                    );
                };
                if session.target != target
                    || session.protocol != protocol
                    || session.transport != transport
                    || session.metadata != metadata
                {
                    return rejected(
                        "operation_mismatch",
                        "session operation was already used with different arguments",
                    );
                }
                drop(state);
                drop(_registration);
                self.resend_requested_operation(&session).await;
                return Response::Session(session);
            }
        }
        if !namespace_admission_available(&state, app_id, &operation.namespace)
            || operation_count(&state) >= MAX_DURABLE_SESSIONS
        {
            return rejected("operation_limit", "session operation receipt limit reached");
        }
        let app_operations = state
            .session_operations
            .get(app_id)
            .into_iter()
            .flat_map(BTreeMap::values)
            .fold(0usize, |count, namespace| {
                count.saturating_add(namespace.sessions.len())
            });
        if app_operations >= MAX_DURABLE_SESSIONS {
            return rejected(
                "operation_limit",
                "application session operation receipt limit reached",
            );
        }
        if let Err(response) = Self::validate_target(&state, &target) {
            return *response;
        }
        let routes = Self::target_session_routes(&state, &target);
        let Some(capacity) = Self::ensure_session_capacity(&mut state) else {
            return rejected("session_limit", "durable session limit reached");
        };
        let session = SessionRecord {
            id: new_id(),
            owner_app: app_id.into(),
            target,
            protocol,
            transport,
            status: SessionStatus::Requested,
            metadata,
            created_at: unix_millis(),
        };
        let previous_routes = state.session_routes.insert(session.id.clone(), routes);
        state.sessions.push(session.clone());
        let event =
            push_event_with_rollback(&mut state, app_id, Event::SessionChanged(session.clone()));
        let namespace_was_present = state
            .session_operations
            .get(app_id)
            .is_some_and(|namespaces| namespaces.contains_key(&operation.namespace));
        state
            .session_operations
            .entry(app_id.into())
            .or_default()
            .entry(operation.namespace.clone())
            .or_default()
            .sessions
            .insert(operation.sequence, session.id.clone());
        if let Err(error) = local_integration::persist_session(self, &mut state, &session) {
            if namespace_was_present {
                state
                    .session_operations
                    .get_mut(app_id)
                    .unwrap()
                    .get_mut(&operation.namespace)
                    .unwrap()
                    .sessions
                    .remove(&operation.sequence);
            } else {
                restore_namespace(&mut state, app_id, &operation.namespace, None);
            }
            restore_new_session(
                &mut state,
                NewSessionRollback {
                    session_id: session.id.clone(),
                    previous_routes,
                    capacity,
                    event,
                },
            );
            return rejected("storage", &error);
        }
        drop(state);
        drop(_registration);
        self.resend_requested_operation(&session).await;
        Response::Session(session)
    }

    /// Dedicated new-file-only initial Open from a one-use original direct
    /// discovery selection. Never resends an existing operation or a new
    /// transport generation. Original durable receipt remains status-only.
    #[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
    pub(super) async fn open_android_upload_selected(
        &self,
        app_id: &str,
        selection_token: String,
        operation: SessionOperationId,
    ) -> Response {
        use centeral_sdk::{android_upload_only as wire, live_folder_upload as upload};
        if !cfg!(target_os = "linux")
            || self.local_package_principal.is_some()
            || app_id != wire::APP
            || !operation.is_valid()
        {
            return rejected("upload_owner", "original desktop upload requester required");
        }
        let _dispatch = self
            .session_operation_dispatch_lock(app_id)
            .lock_owned()
            .await;
        let (session, route) = {
            let mut state = self.state.lock().await;
            if native_owned_namespace(&state,app_id,&operation.namespace){
                return rejected("operation_reserved","Original typed operation requires its native owner");
            }
            if Self::udp_internal_namespace(&state, app_id, &operation.namespace) {
                return rejected(
                    "operation_reserved",
                    "session namespace belongs to retained UDP listener",
                );
            }
            // Existing operation is status-only even with a fresh selection;
            // caller must Get exact original ledger, never re-open/replay.
            if state
                .session_operations
                .get(app_id)
                .and_then(|rows| rows.get(&operation.namespace))
                .is_some_and(|row| {
                    operation.sequence <= row.retired_through
                        || row.sessions.contains_key(&operation.sequence)
                })
            {
                return rejected("operation_exists", "original upload Open is status-only");
            }
            let selected =
                match self
                    .android_upload_discovery
                    .take_selection(self, &state, &selection_token)
                {
                    Ok(selected) => selected,
                    Err(_) => {
                        return rejected("upload_selection", "original upload selection changed");
                    }
                };
            let target = Target::Device {
                device_id: hex::encode(selected.route.peer),
            };
            let mut metadata = BTreeMap::from([
                (
                    "centeral.live_folder.export_id".into(),
                    selected.offer.scope.export.clone(),
                ),
                (
                    "centeral.live_folder.export_revision".into(),
                    selected.offer.scope.revision.to_string(),
                ),
                (
                    wire::OUTGOING_MARKER.into(),
                    wire::OUTGOING_MARKER_VALUE.into(),
                ),
            ]);
            if selected
                .offer
                .scope
                .profile
                .bind_metadata(&mut metadata)
                .is_err()
                || !session_metadata_within_limits(&metadata)
            {
                return rejected(
                    "upload_selection",
                    "original selected upload metadata invalid",
                );
            }
            if !namespace_admission_available(&state, app_id, &operation.namespace)
                || operation_count(&state) >= MAX_DURABLE_SESSIONS
            {
                return rejected(
                    "operation_limit",
                    "original upload operation ledger capacity",
                );
            }
            let app_operations = state
                .session_operations
                .get(app_id)
                .into_iter()
                .flat_map(BTreeMap::values)
                .fold(0usize, |count, row| {
                    count.saturating_add(row.sessions.len())
                });
            if app_operations >= MAX_DURABLE_SESSIONS {
                return rejected(
                    "operation_limit",
                    "original upload application operation ledger capacity",
                );
            }
            if let Err(response) = Self::validate_target(&state, &target) {
                return *response;
            }
            let routes = Self::target_session_routes(&state, &target);
            let Some(capacity) = Self::ensure_session_capacity(&mut state) else {
                return rejected("session_limit", "durable session limit reached");
            };
            let session = SessionRecord {
                id: new_id(),
                owner_app: app_id.into(),
                target,
                protocol: upload::PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                metadata,
                created_at: unix_millis(),
            };
            let previous_routes = state.session_routes.insert(session.id.clone(), routes);
            state.sessions.push(session.clone());
            let event = push_event_with_rollback(
                &mut state,
                app_id,
                Event::SessionChanged(session.clone()),
            );
            let namespace_was_present = state
                .session_operations
                .get(app_id)
                .is_some_and(|rows| rows.contains_key(&operation.namespace));
            state
                .session_operations
                .entry(app_id.into())
                .or_default()
                .entry(operation.namespace.clone())
                .or_default()
                .sessions
                .insert(operation.sequence, session.id.clone());
            let outgoing_fence = android_upload_reservations::reserve_outgoing_format(&mut state);
            if let Err(error) = local_integration::persist_session(self, &mut state, &session) {
                android_upload_reservations::restore_uncommitted_outgoing_format(
                    &mut state,
                    outgoing_fence,
                );

                if namespace_was_present {
                    state
                        .session_operations
                        .get_mut(app_id)
                        .unwrap()
                        .get_mut(&operation.namespace)
                        .unwrap()
                        .sessions
                        .remove(&operation.sequence);
                } else {
                    restore_namespace(&mut state, app_id, &operation.namespace, None);
                }
                restore_new_session(
                    &mut state,
                    NewSessionRollback {
                        session_id: session.id.clone(),
                        previous_routes,
                        capacity,
                        event,
                    },
                );
                return rejected("storage", &error);
            }
            // File commit already happened. No rollback after an unconfirmed
            // directory barrier and no dispatch/replay of uncertain initial Open.
            if sync_service_state_directory(&self.base_path).is_err() {
                self.notify_app_event(app_id);
                return rejected(
                    "upload_open_uncertain",
                    "original upload operation durable barrier unconfirmed; query original status only",
                );
            }
            let route = selected.route.clone();
            if self
                .android_upload_discovery
                .retain_outgoing(self, &state, selected, operation.clone(), &session)
                .is_err()
            {
                self.notify_app_event(app_id);
                return rejected(
                    "upload_open_uncertain",
                    "original upload operation retained without current transport",
                );
            }
            (session, route)
        };
        self.notify_app_event(app_id);
        let frame = PeerFrame::SessionRequest {
            app_id: app_id.into(),
            session: session.clone(),
        };
        let Ok((bytes, _permit)) = self
            .serialize_peer_value(&frame, "Original upload request exceeds peer frame")
            .await
        else {
            return rejected(
                "upload_open_uncertain",
                "original upload operation retained without dispatch",
            );
        };
        let Some(network) = self.network.as_ref() else {
            return rejected("upload_open_uncertain", "original upload transport absent");
        };
        let Ok(reservation) = network
            .reserve_shared(route.peer, Some(route.generation), bytes)
            .await
        else {
            return rejected("upload_open_uncertain", "original upload transport changed");
        };
        let pending = {
            let state = self.state.lock().await;
            if !route.current(self, &state)
                || !self.android_upload_discovery.outgoing_current(
                    self,
                    &state,
                    &session,
                    &operation,
                    route.generation,
                )
                || !state.sessions.iter().any(|row| row == &session)
                || !state
                    .session_operations
                    .get(app_id)
                    .and_then(|rows| rows.get(&operation.namespace))
                    .is_some_and(|row| row.sessions.get(&operation.sequence) == Some(&session.id))
            {
                return rejected(
                    "upload_open_uncertain",
                    "original upload operation changed before queue commit",
                );
            }
            let Ok(pending) = reservation.commit() else {
                return rejected(
                    "upload_open_uncertain",
                    "original upload queue commit unconfirmed",
                );
            };
            pending
        };
        if pending.wait().await.is_err() {
            return rejected(
                "upload_open_uncertain",
                "original upload delivery uncertain; query original status only",
            );
        }
        Response::Session(session)
    }

    /// One-use direct selected READ Open. The original executable lease and
    /// catalog selection must be current at both durable admission and the
    /// actual original peer queue commit. No generic operation resend.
    #[cfg(any(all(target_os="linux",feature="desktop-provider-owner"),all(any(target_os="linux",target_os="android"),feature="android-native-specialized")))]
    pub(super) async fn open_native_read_selected(&self,
        operation:SessionOperationId, selected:&centeral_sdk::live_folder_catalog::ReadSelection,
        registration:&centeral_sdk::app_unregister::AppRegistrationBinding,
        local:&str, provider_generation:&str, deadline:std::time::Instant,
        admit:impl FnMut(&ServiceState)->Result<(),String>)
        ->Result<(SessionRecord,PeerReplayRequest,u64),String>{
        if selected.resource.app_id!=NATIVE_READ_APP || selected.descriptor.host_account!=registration.account_public_key {
            return Err("Original native read selection invalid".into());
        }
        self.open_native_owned_session(NativeSessionOwner::ReviewedRead,operation,
            &selected.descriptor.host_device,registration,local,provider_generation,
            centeral_sdk::live_folder::PROTOCOL,BTreeMap::from([
                ("centeral.live_folder.export_id".into(),selected.descriptor.export_id.clone()),
                ("centeral.live_folder.export_revision".into(),selected.descriptor.export_revision.to_string())
            ]),deadline,|state|folder_read_advertisement::reviewed_read_current(state,selected),admit).await
    }

    /// Only the original reviewed Control file actor supplies this immutable
    /// offer and peer. The common native ledger allocates/dispatches once;
    /// a prior receipt is queried, never submitted again.
    #[cfg(all(target_os="linux",feature="desktop-native-control-file"))]
    pub(super) async fn open_native_control_file(&self,operation:SessionOperationId,
        owner:&local_integration::control_file::ControlReviewedFileOwner,
        offer:&centeral_sdk::file_transfer::TransferOffer,provider_generation:&str,
        deadline:std::time::Instant,admit:impl FnMut(&ServiceState)->Result<(),String>)
        ->Result<(SessionRecord,PeerReplayRequest,u64),String>{
        offer.validate().map_err(|_|"Original Control file offer invalid")?;
        let metadata=offer.metadata().map_err(|_|"Original Control file offer invalid")?;
        self.open_native_owned_session(NativeSessionOwner::ControlFile,operation,&owner.peer,
            &owner.registration,&owner.local,provider_generation,centeral_sdk::file_transfer::PROTOCOL,
            metadata,deadline,|state|owner.check_original_locked(self,state).is_ok(),admit).await
    }

    #[cfg(any(all(target_os="linux",feature="desktop-provider-owner"),all(any(target_os="linux",target_os="android"),feature="android-native-specialized")))]
    async fn open_native_owned_session(&self,owner:NativeSessionOwner,operation:SessionOperationId,
        device:&str,registration:&centeral_sdk::app_unregister::AppRegistrationBinding,
        local:&str,provider_generation:&str,protocol:&str,metadata:BTreeMap<String,String>,
        deadline:std::time::Instant,scope_current:impl Fn(&ServiceState)->bool,
        mut admit:impl FnMut(&ServiceState)->Result<(),String>)
        ->Result<(SessionRecord,PeerReplayRequest,u64),String>{
        let app=owner.app();
        if !operation.is_valid() || registration.validate_for(app).is_err()
            || self.local_package_principal.is_some() || self.native_execution_request.is_some(){
            return Err("Original native session owner invalid".into());
        }
        let owner_current=|state:&ServiceState|->bool{
            state.current_device_id==local && state.local_public_key==registration.account_public_key
                && state.devices.iter().filter(|d|d.current&&!d.revoked).map(|d|d.id.as_str()).eq([local])
                && state.session_write_generation.as_ref().and_then(|g|g.current_for(&self.provider_write_generation))==Some(provider_generation)
                && self.app_registration_binding(state,app).ok().flatten().as_ref()==Some(registration)
                && scope_current(state)
        };
        let _dispatch=self.session_operation_dispatch_lock(app).lock_owned().await;
        let (session,route,cursor,barrier_ok)={
            let mut state=self.state.lock().await;
            if std::time::Instant::now()>=deadline || !owner_current(&state) || admit(&state).is_err(){
                return Err("Original native session owner or selection changed".into());
            }
            if Self::udp_internal_namespace(&state,app,&operation.namespace){
                return Err("Original read operation namespace reserved".into());
            }
            let previous=state.session_operations.get(app).and_then(|rows|rows.get(&operation.namespace)).cloned();
            if previous.as_ref().is_some_and(|row|row.native_owner!=Some(owner)||operation.sequence<=row.retired_through||row.sessions.contains_key(&operation.sequence)){
                return Err("Original native session operation already used or belongs to another owner".into());
            }
            if !namespace_admission_available(&state,app,&operation.namespace)||operation_count(&state)>=MAX_DURABLE_SESSIONS
                ||state.session_operations.get(app).into_iter().flat_map(BTreeMap::values).map(|r|r.sessions.len()).sum::<usize>()>=MAX_DURABLE_SESSIONS{
                return Err("Original native session durable operation limit".into());
            }
            let target=Target::Device{device_id:device.to_owned()};
            Self::validate_target(&state,&target).map_err(|_|"Original native session target unavailable")?;
            let peer=decode_public_key(device).map_err(|_|"Original native session device invalid")?;
            let route=self.own_device_route(&state,peer).filter(|r|r.account==registration.account_public_key)
                .ok_or("Original native session transport unavailable")?;
            let routes=Self::target_session_routes(&state,&target);
            let session=SessionRecord{id:new_id(),owner_app:app.into(),target,protocol:protocol.into(),
                transport:SessionTransport::ReliableStream,status:SessionStatus::Requested,
                metadata,created_at:unix_millis()};
            if !owner.accepts_session(&session){return Err("Original native session scope invalid".into());}
            let capacity=Self::ensure_session_capacity(&mut state).ok_or("Durable native session limit")?;
            let cursor=state.next_event_sequence;
            let previous_routes=state.session_routes.insert(session.id.clone(),routes);
            state.sessions.push(session.clone());
            let event=push_event_with_rollback(&mut state,app,Event::SessionChanged(session.clone()));
            let row=state.session_operations.entry(app.into()).or_default().entry(operation.namespace.clone()).or_default();
            row.native_owner=Some(owner);
            row.sessions.insert(operation.sequence,session.id.clone());
            if let Err(error)=admit(&state).and_then(|_|local_integration::persist_session(self,&mut state,&session)){
                restore_namespace(&mut state,app,&operation.namespace,previous);
                restore_new_session(&mut state,NewSessionRollback{session_id:session.id.clone(),previous_routes,capacity,event});
                return Err(error);
            }
            // Durable commit already occurred. Never roll it back or resend
            // after unconfirmed barrier. The exact ledger can only retire.
            let barrier_ok=sync_service_state_directory(&self.base_path).is_ok();
            (session,route,cursor,barrier_ok)
        };
        self.notify_app_event(app);
        if !barrier_ok{
            let _=self.retire_native_owned_local(owner,&session,&operation,registration,local,provider_generation).await;
            return Err("Original native session Open retained; durable barrier unconfirmed".into());
        }
        let sent=tokio::time::timeout_at(deadline.into(),async{
            let (bytes,_permit)=self.serialize_peer_value(&PeerFrame::SessionRequest{
                app_id:app.into(),session:session.clone()},"Native session Open frame exceeds bound").await?;
            self.send_own_device_bytes_with_admission(&route,bytes,false,|state|{
                if !owner_current(state)||!native_owned_operation(state,owner,&operation,&session.id)
                    ||!state.sessions.iter().any(|row|row==&session)
                    ||!state.session_routes.get(&session.id).is_some_and(|routes|matches!(routes.as_slice(),[r] if r.initiated_by_local&&r.status==SessionStatus::Requested&&r.device_id.as_deref()==Some(device)&&r.account_public_key==registration.account_public_key)){
                    return Err("Original native session selection changed before queue commit".into());
                }
                admit(state)
            }).await.map_err(|(_,error)|error)
        }).await.unwrap_or_else(|_|Err("Original native session Open timed out".into()));
        if let Err(error)=sent{
            let _=self.retire_native_owned_local(owner,&session,&operation,registration,local,provider_generation).await;
            return Err(error);
        }
        Ok((session,route,cursor))
    }

    /// Local durable retirement of an exact native read operation, including
    /// pre-accept failure. No new transport route or file access is selected.
    #[cfg(any(all(target_os="linux",feature="desktop-provider-owner"),all(any(target_os="linux",target_os="android"),feature="android-native-specialized")))]
    pub(super) async fn retire_native_read_local(&self,identity:&SessionRecord,operation:&SessionOperationId,
        registration:&centeral_sdk::app_unregister::AppRegistrationBinding,local:&str,provider_generation:&str)->Result<(),String>{
        self.retire_native_owned_local(NativeSessionOwner::ReviewedRead,identity,operation,registration,local,provider_generation).await
    }

    /// Close an original exact typed local session only; no replacement Open.
    #[cfg(any(all(target_os="linux",feature="desktop-provider-owner"),all(any(target_os="linux",target_os="android"),feature="android-native-specialized")))]
    async fn retire_native_owned_local(&self,kind:NativeSessionOwner,identity:&SessionRecord,operation:&SessionOperationId,
        registration:&centeral_sdk::app_unregister::AppRegistrationBinding,local:&str,provider_generation:&str)->Result<(),String>{
        let mut state=self.state.lock().await;
        if state.current_device_id!=local ||state.local_public_key!=registration.account_public_key
            ||state.session_write_generation.as_ref().and_then(|g|g.current_for(&self.provider_write_generation))!=Some(provider_generation)
            ||self.app_registration_binding(&state,kind.app()).ok().flatten().as_ref()!=Some(registration)
            ||!native_owned_operation(&state,kind,operation,&identity.id)||!kind.accepts_session(identity){
            return Err("Original native session retirement owner changed".into());
        }
        let current=state.sessions.iter().find(|row|Self::same_session_identity(row,identity))
            .ok_or("Original native session disappeared")?;
        if matches!(current.status,SessionStatus::Closed|SessionStatus::Rejected){return Ok(());}
        let rollback=snapshot_existing_session_state(&state,kind.app(),&identity.id).ok_or("Original native session disappeared")?;
        let (_,event)=Self::update_session(&mut state,kind.app(),&identity.id,SessionStatus::Closed)
            .map_err(|_|"Original native session retirement changed")?;
        if let Err(error)=self.persist(&state){
            restore_existing_session_state(&mut state,rollback);
            if let Some(event)=event{restore_app_event_push(&mut state,event);}
            return Err(error);
        }
        if sync_service_state_directory(&self.base_path).is_err(){return Err("Original native session retirement barrier unconfirmed".into());}
        Ok(())
    }

    #[cfg(all(target_os="linux",feature="desktop-native-control-file"))]
    pub(super) async fn close_native_control_file(&self,operation:&SessionOperationId,
        owner:&local_integration::control_file::ControlReviewedFileOwner,
        offer:&centeral_sdk::file_transfer::TransferOffer,identity:&SessionRecord,
        provider_generation:&str,original_route:Option<&PeerReplayRequest>)->Result<(),String>{
        let app=NATIVE_FILE_APP;
        let original=|state:&ServiceState|->bool{
            state.local_public_key==owner.account&&state.current_device_id==owner.local
                &&state.session_write_generation.as_ref().and_then(|g|g.current_for(&self.provider_write_generation))==Some(provider_generation)
                &&native_owned_operation(state,NativeSessionOwner::ControlFile,operation,&identity.id)
                &&NativeSessionOwner::ControlFile.accepts_session(identity)
                &&centeral_sdk::file_transfer::TransferOffer::from_metadata(&identity.metadata).is_ok_and(|v|v==*offer)
                &&matches!(&identity.target,Target::Device{device_id} if device_id==&owner.peer)
                &&state.sessions.iter().any(|row|Self::same_session_identity(row,identity))
                &&state.session_routes.get(&identity.id).is_some_and(|routes|matches!(routes.as_slice(),[r] if r.initiated_by_local&&r.account_public_key==owner.account&&r.device_id.as_deref()==Some(owner.peer.as_str())))
        };
        let _dispatch=self.session_operation_dispatch_lock(app).lock_owned().await;
        {
            let mut state=self.state.lock().await;
            if !original(&state){return Err("Original Control file closure owner changed".into());}
            if state.sessions.iter().any(|row|Self::same_session_identity(row,identity)&&matches!(row.status,SessionStatus::Closed|SessionStatus::Rejected)){
                return Ok(());
            }
            let rollback=snapshot_existing_session_state(&state,app,&identity.id).ok_or("Original Control file session absent")?;
            let (_,event)=Self::update_session(&mut state,app,&identity.id,SessionStatus::Closed)
                .map_err(|_|"Original Control file closure changed")?;
            if let Err(error)=self.persist(&state){
                restore_existing_session_state(&mut state,rollback);
                if let Some(event)=event{restore_app_event_push(&mut state,event);}
                return Err(error);
            }
            if sync_service_state_directory(&self.base_path).is_err(){return Err("Original Control file closure barrier unconfirmed".into());}
        }
        self.notify_app_event(app);
        // Terminal-only best effort on the original known authenticated peer
        // generation. Closure receipt is local; never implies remote save.
        if let Some(route)=original_route.filter(|r|r.account==owner.account&&hex::encode(r.peer)==owner.peer){
            let frame=PeerFrame::SessionState{app_id:app.into(),session_id:identity.id.clone(),status:SessionStatus::Closed};
            if let Ok((bytes,_permit))=self.serialize_peer_value(&frame,"Control file closure frame").await{
                let _=self.send_own_device_bytes_with_admission(route,bytes,false,|state|{
                    if original(state)&&state.sessions.iter().any(|row|Self::same_session_identity(row,identity)&&row.status==SessionStatus::Closed){Ok(())}
                    else{Err("Original Control file closure changed".into())}
                }).await;
            }
        }
        Ok(())
    }

    /// The provider-owned Journal has already retained this exact operation
    /// and positively queried its original ledger. A missing same-generation
    /// receipt may be fenced; unknown/foreign history is never recast.
    #[cfg(all(target_os="linux",feature="desktop-native-control-file"))]
    pub(super) async fn retire_native_control_file_operation(&self,operation:&SessionOperationId,
        owner:&local_integration::control_file::ControlReviewedFileOwner,
        offer:&centeral_sdk::file_transfer::TransferOffer,provider_generation:&str)->Response{
        let app=NATIVE_FILE_APP;
        if !operation.is_valid()||offer.validate().is_err(){return rejected("operation_id","Original Control file operation invalid");}
        let _dispatch=self.session_operation_dispatch_lock(app).lock_owned().await;
        let mut state=self.state.lock().await;
        if state.local_public_key!=owner.account||state.current_device_id!=owner.local
            ||state.session_write_generation.as_ref().and_then(|g|g.current_for(&self.provider_write_generation))!=Some(provider_generation)
            ||Self::udp_internal_namespace(&state,app,&operation.namespace){
            return rejected("operation_reserved","Original Control file retirement owner changed");
        }
        let previous=state.session_operations.get(app).and_then(|rows|rows.get(&operation.namespace)).cloned();
        if let Some(row)=&previous{
            if row.native_owner!=Some(NativeSessionOwner::ControlFile){
                return rejected("operation_reserved","Original Control file native namespace changed");
            }
            if operation.sequence<=row.retired_through{return Response::Applied;}
            // No unrelated offer may be retired by this specialized owner.
            for (sequence,id) in row.sessions.range(..=operation.sequence){
                if *sequence!=operation.sequence||!state.sessions.iter().any(|current|
                    current.id==*id&&NativeSessionOwner::ControlFile.accepts_session(current)
                    &&matches!(&current.target,Target::Device{device_id} if device_id==&owner.peer)
                    &&centeral_sdk::file_transfer::TransferOffer::from_metadata(&current.metadata).is_ok_and(|v|v==*offer)){
                    return rejected("operation_reserved","Original Control file prefix contains a different owner");
                }
            }
        }
        let (_,changed)=match Self::advance_session_operation_prefix(&mut state,app,operation.namespace.clone(),operation.sequence){
            Ok(value)=>value,Err(response)=>return *response,
        };
        if !changed{return Response::Applied;}
        let row=state.session_operations.get_mut(app).and_then(|rows|rows.get_mut(&operation.namespace)).expect("advanced operation prefix");
        row.native_owner=Some(NativeSessionOwner::ControlFile);
        if let Err(error)=self.persist(&state){
            restore_namespace(&mut state,app,&operation.namespace,previous);
            return rejected("storage",&error);
        }
        if sync_service_state_directory(&self.base_path).is_err(){
            return rejected("storage","Original Control file retirement barrier unconfirmed");
        }
        Response::Applied
    }

    async fn resend_requested_operation(&self, expected: &SessionRecord) {
        if centeral_sdk::android_upload_only::is_dedicated_metadata(&expected.metadata) {
            return;
        }

        // Re-read immediately before dispatch. A retry never allocates a session
        // and never replays unrelated application sessions.
        let (session, peers) = {
            let state = self.state.lock().await;
            if native_session_owner(&state,&expected.owner_app,&expected.id).is_some(){return;}
            let Some(session) = state.sessions.iter().find(|session| {
                session.id == expected.id
                    && session.owner_app == expected.owner_app
                    && matches!(
                        session.status,
                        SessionStatus::Requested | SessionStatus::Open
                    )
            }) else {
                return;
            };
            if Self::validate_target(&state, &session.target).is_err() {
                return;
            }
            (
                session.clone(),
                self.resolve_target_transports(&state, &session.target),
            )
        };
        #[cfg(test)]
        if let Some(hook) = &self.session_operation_dispatch_test_hook {
            hook.reached.notify_one();
            hook.release.notified().await;
        }
        {
            let state = self.state.lock().await;
            if !state.sessions.iter().any(|current| {
                matches!(
                    current.status,
                    SessionStatus::Requested | SessionStatus::Open
                ) && Self::same_session_identity(current, &session)
            }) || Self::validate_target(&state, &session.target).is_err()
            {
                return;
            }
        }
        if let Err(error) = self
            .send_scoped_session_operation_frame(peers, Self::operation_request_frame(&session))
            .await
        {
            tracing::debug!(%error, session_id = %session.id, "idempotent session request retained for retry or reconnect");
        }
    }

    fn operation_request_frame(session: &SessionRecord) -> PeerFrame {
        let mut request = session.clone();
        // Aggregate Open can coexist with other peers still awaiting admission.
        request.status = SessionStatus::Requested;
        PeerFrame::SessionRequest {
            app_id: request.owner_app.clone(),
            session: request,
        }
    }

    pub(super) fn operation_request_peer_is_current(
        &self,
        state: &ServiceState,
        expected: &SessionRecord,
        peer: [u8; 32],
    ) -> bool {
        if centeral_sdk::android_upload_only::is_dedicated_metadata(&expected.metadata)
            || native_session_owner(state,&expected.owner_app,&expected.id).is_some() {
            return false;
        }

        self.udp_child_dispatch_current(state, expected)
            && state.sessions.iter().any(|record| {
                matches!(
                    record.status,
                    SessionStatus::Requested | SessionStatus::Open
                ) && Self::same_session_identity(record, expected)
            })
            && Self::validate_target(state, &expected.target).is_ok()
            && state
                .session_routes
                .get(&expected.id)
                .is_some_and(|routes| {
                    routes.iter().any(|route| {
                        route.initiated_by_local
                            && route.status == SessionStatus::Requested
                            && self.session_route_matches_peer(route, &expected.target, peer)
                    })
                })
    }

    /// Keep every send future in the dispatch owner's task. In particular, do
    /// not use the legacy multi-peer JoinSet here: aborting its owner requests
    /// child cancellation but does not join children before the app gate drops.
    pub(super) async fn send_scoped_session_operation_frame(
        &self,
        mut peers: Vec<[u8; 32]>,
        frame: PeerFrame,
    ) -> Result<(), String> {
        #[cfg(test)]
        if let Some(hook) = &self.session_operation_dispatch_test_hook {
            hook.dispatch_attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if hook.pause_dispatch {
                hook.dispatch_reached.notify_one();
                hook.dispatch_release.notified().await;
            }
            hook.dispatch_continued
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        peers.sort_unstable();
        peers.dedup();
        if peers.is_empty() {
            return Err("no peer target provided".into());
        }
        let (bytes, _serialization_permit) = self
            .serialize_peer_value(&frame, "peer frame exceeds maximum size")
            .await?;
        let mut sent = false;
        let mut last_error = None;
        for peer in peers {
            let current = {
                let state = self.state.lock().await;
                match &frame {
                    PeerFrame::SessionRequest { app_id, session } => {
                        session.owner_app == *app_id
                            && session.status == SessionStatus::Requested
                            && self.operation_request_peer_is_current(&state, session, peer)
                            && self
                                .resolve_target_transports(&state, &session.target)
                                .contains(&peer)
                    }
                    PeerFrame::SessionState {
                        app_id,
                        session_id,
                        status,
                    } => state
                        .sessions
                        .iter()
                        .find(|session| session.id == *session_id && session.owner_app == *app_id)
                        .is_some_and(|session| {
                            !centeral_sdk::android_upload_only::is_dedicated_metadata(
                                &session.metadata,
                            ) && session.status == *status
                                && state.session_routes.get(session_id).is_some_and(|routes| {
                                    routes.iter().any(|route| {
                                        self.session_route_matches_peer(
                                            route,
                                            &session.target,
                                            peer,
                                        )
                                    })
                                })
                        }),
                    _ => return Err("unsupported scoped session operation frame".into()),
                }
            };
            if !current {
                continue;
            }
            // The single-peer branch does not spawn a task. Cancellation either
            // drops an uncommitted reservation or leaves an already ordered frame.
            let result = match &frame {
                PeerFrame::SessionRequest { session, .. }
                    if matches!(session.target, Target::Device { .. }) =>
                {
                    self.send_own_session_request(peer, session, bytes.clone(), true)
                        .await
                }
                _ => self.send_transport_bytes_to(&[peer], bytes.clone()).await,
            };
            match result {
                Ok(()) => sent = true,
                Err(error) => last_error = Some(error),
            }
        }
        if sent {
            Ok(())
        } else {
            Err(last_error.unwrap_or_else(|| "no current operation peer accepted dispatch".into()))
        }
    }

    pub(super) fn advance_session_operation_prefix(
        state: &mut ServiceState,
        app_id: &str,
        namespace_id: String,
        through: u64,
    ) -> Result<(Option<SessionOperationNamespace>, bool), Box<Response>> {
        let previous = state
            .session_operations
            .get(app_id)
            .and_then(|namespaces| namespaces.get(&namespace_id))
            .cloned();
        if let Some(namespace) = &previous {
            if through <= namespace.retired_through {
                return Ok((previous, false));
            }
            for session_id in namespace.sessions.range(..=through).map(|(_, id)| id) {
                let Some(session) = state
                    .sessions
                    .iter()
                    .find(|session| session.id == *session_id && session.owner_app == app_id)
                else {
                    return Err(Box::new(rejected(
                        "operation_state",
                        "session operation receipt has no matching session",
                    )));
                };
                if !matches!(
                    session.status,
                    SessionStatus::Closed | SessionStatus::Rejected
                ) || state.session_routes.get(session_id).is_none_or(|routes| {
                    routes.iter().any(|route| {
                        !matches!(
                            route.status,
                            SessionStatus::Closed | SessionStatus::Rejected
                        )
                    })
                }) {
                    return Err(Box::new(rejected(
                        "operation_active",
                        "cannot retire a prefix containing an active session",
                    )));
                }
            }
        }
        if !namespace_admission_available(state, app_id, &namespace_id) {
            return Err(Box::new(rejected(
                "operation_limit",
                "session operation namespace limit reached",
            )));
        }
        let namespace = state
            .session_operations
            .entry(app_id.into())
            .or_default()
            .entry(namespace_id.clone())
            .or_default();
        namespace.sessions.retain(|sequence, _| *sequence > through);
        namespace.retired_through = through;
        Ok((previous, true))
    }

    pub(super) async fn retire_session_operations_through(
        &self,
        app_id: &str,
        namespace_id: String,
        through: u64,
    ) -> Response {
        if !validate_app_id(app_id)
            || !SessionOperationId::valid_namespace(&namespace_id)
            || through == 0
        {
            return rejected(
                "operation_id",
                "invalid session operation retirement prefix",
            );
        }
        let _dispatch = self
            .session_operation_dispatch_lock(app_id)
            .lock_owned()
            .await;
        let mut state = self.state.lock().await;
        if native_owned_namespace(&state,app_id,&namespace_id){
            return rejected("operation_reserved","Original typed retirement requires its native owner");
        }
        if Self::udp_internal_namespace(&state, app_id, &namespace_id) {
            return rejected(
                "operation_reserved",
                "session namespace belongs to a retained UDP listener",
            );
        }

        let (previous, changed) = match Self::advance_session_operation_prefix(
            &mut state,
            app_id,
            namespace_id.clone(),
            through,
        ) {
            Ok(value) => value,
            Err(response) => return *response,
        };
        if !changed {
            return Response::Applied;
        }
        if let Err(error) = self.persist(&state) {
            restore_namespace(&mut state, app_id, &namespace_id, previous);
            return rejected("storage", &error);
        }
        Response::Applied
    }
}

#[cfg(test)]
#[path = "session_operation_tests.rs"]
mod tests;
