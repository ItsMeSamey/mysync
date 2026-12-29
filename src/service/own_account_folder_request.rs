//! Inactive opt-in own-account folder requester write/close. Uses the existing
//! typed live-folder request codec and exact durable open ledger. No generic
//! fallback, no new registration/grant, no external account or Android package
//! admission until the dedicated reviewed broker is actually wired.
use super::*;
use centeral_sdk::live_folder::{self as wire};
use centeral_sdk::live_folder_request::{FolderMessage, MAX_REQUEST_BYTES, RequestDecoder};
use centeral_sdk::protocol::OwnAccountFolderContext;
#[cfg(test)]
pub(super) struct CommitHook {
    pub(super) reached: Notify,
    pub(super) release: Notify,
}
const APP: &str = "centeral.shared-folders";
fn denied() -> Response {
    rejected(
        "folder_original_owner_changed",
        "original own-account folder requester no longer current",
    )
}
fn original_operation(state: &ServiceState, app: &str, context: &OwnAccountFolderContext) -> bool {
    context.operation.is_valid()
        && state
            .session_operations
            .get(app)
            .and_then(|rows| rows.get(&context.operation.namespace))
            .is_some_and(|row| {
                row.retired_through < context.operation.sequence
                    && row.sessions.get(&context.operation.sequence)
                        == Some(&context.write.session_id)
            })
}
fn authority(
    service: &CenteralService,
    state: &ServiceState,
    app: &str,
    context: &OwnAccountFolderContext,
) -> Option<(SessionRecord, PeerReplayRequest)> {
    let write = &context.write;
    if !cfg!(target_os = "linux")
        || app != APP
        || service.local_package_principal.is_some()
        || write.local_policy_revision.is_some()
        || !write.expected_initiated_by_local
        || !matches!(
            write.expected_protocol.as_str(),
            wire::PROTOCOL | centeral_sdk::live_folder_upload::PROTOCOL
        )
        || !original_operation(state, app, context)
        || context.registration.validate_for(app).is_err()
        || service
            .app_registration_binding(state, app)
            .ok()
            .flatten()
            .as_ref()
            != Some(&context.registration)
        || service
            .current_session_write_context(state, app, &write.session_id)
            .as_ref()
            != Some(write)
    {
        return None;
    }
    let session = state
        .sessions
        .iter()
        .find(|s| s.owner_app == app && s.id == write.session_id)?
        .clone();
    if !matches!(&session.target,Target::Device{device_id} if device_id==&write.expected_peer_device)
    {
        return None;
    }
    if session.protocol == centeral_sdk::live_folder_upload::PROTOCOL {
        if session
            .metadata
            .get(centeral_sdk::android_upload_only::OUTGOING_MARKER)
            .map(String::as_str)
            != Some(centeral_sdk::android_upload_only::OUTGOING_MARKER_VALUE)
        {
            return None;
        }
        #[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
        if !service.android_upload_discovery.outgoing_current(
            service,
            state,
            &session,
            &context.operation,
            write.peer_transport_generation,
        ) {
            return None;
        }
        #[cfg(not(all(feature = "mesh-core", any(target_os = "linux", target_os = "android"))))]
        return None;
    }
    let peer = decode_public_key(&write.expected_peer_device).ok()?;
    let route = service.open_session_payload_route(state, &session, peer)?;
    service
        .session_write_context_matches(state, &session, &route, write)
        .then_some((session, route))
}
fn exact_route(a: &PeerReplayRequest, b: &PeerReplayRequest) -> bool {
    a.peer == b.peer && a.generation == b.generation && a.account == b.account
}
fn message_matches(session: &SessionRecord, payload: &[u8]) -> bool {
    if session.protocol == centeral_sdk::live_folder_upload::PROTOCOL {
        use centeral_sdk::live_folder_upload as upload;
        // Exactly one original bounded upload request frame. No partial
        // trailing frame, read-protocol downgrade or alternate profile.
        if payload.len() < 9 || payload.len() > upload::MAX_FRAME_BYTES {
            return false;
        }
        let Ok(length) = <[u8; 4]>::try_from(&payload[4..8]) else {
            return false;
        };
        if u32::from_be_bytes(length) as usize != payload.len() - 8 {
            return false;
        }
        let Ok(profile) = upload::UploadProfile::from_metadata(&session.metadata) else {
            return false;
        };
        let Ok(mut decoder) = upload::Decoder::for_profile(profile) else {
            return false;
        };
        return decoder
            .requests(payload)
            .is_ok_and(|frames| frames.len() == 1);
    }
    if payload.is_empty() || payload.len() > MAX_REQUEST_BYTES {
        return false;
    }
    let mut decoder = RequestDecoder::default();
    let Ok(frames) = decoder.push(payload) else {
        return false;
    };
    if decoder.finish().is_err() {
        return false;
    }
    let [message] = frames.as_slice() else {
        return false;
    };
    let (export, revision) = match message {
        FolderMessage::Request { request } => (&request.export_id, request.export_revision),
        FolderMessage::Close { close } => (&close.export_id, close.export_revision),
    };
    session.metadata.get("centeral.live_folder.export_id") == Some(export)
        && session
            .metadata
            .get("centeral.live_folder.export_revision")
            .is_some_and(|value| {
                value.parse::<u64>().ok() == Some(revision) && *value == revision.to_string()
            })
}
fn selected_read_current(state:&ServiceState,app:&str,context:&OwnAccountFolderContext,session:&SessionRecord,selected:&centeral_sdk::live_folder_catalog::ReadSelection)->bool {
    let d=&selected.descriptor;
    app==selected.resource.app_id
        && session.protocol==wire::PROTOCOL
        && context.write.expected_protocol==wire::PROTOCOL
        && d.host_account==context.write.expected_account
        && d.host_device==context.write.expected_peer_device
        && session.metadata.get("centeral.live_folder.export_id")==Some(&d.export_id)
        && session.metadata.get("centeral.live_folder.export_revision")==Some(&d.export_revision.to_string())
        && folder_read_advertisement::reviewed_read_current(state,selected)
}
/// Actual no-effect original selected read query under the same native state
/// lock. No new context, registration, grant, route/operation or worker.
pub(super) async fn check_read(service:&CenteralService,app:&str,context:OwnAccountFolderContext,selected:centeral_sdk::live_folder_catalog::ReadSelection)->Response {
    check_read_inner(service,app,context,selected,false,|_|Ok(())).await
}
pub(super) async fn check_read_admitted(service:&CenteralService,app:&str,context:OwnAccountFolderContext,selected:centeral_sdk::live_folder_catalog::ReadSelection,admit:impl FnOnce(&ServiceState)->Result<(),String>)->Response {
    check_read_inner(service,app,context,selected,true,admit).await
}
async fn check_read_inner(service:&CenteralService,app:&str,context:OwnAccountFolderContext,selected:centeral_sdk::live_folder_catalog::ReadSelection,native:bool,admit:impl FnOnce(&ServiceState)->Result<(),String>)->Response {
    if service.local_package_owner.is_some() || service.native_execution_request.is_some(){return denied();}
    let state=service.state.lock().await;
    let Some((session,route))=authority(service,&state,app,&context) else{return denied();};
    if session_operation::native_read_session(&state,app,&session.id)!=native
        || !selected_read_current(&state,app,&context,&session,&selected)||admit(&state).is_err(){return denied();}
    let accounts=service.peer_accounts.read().unwrap_or_else(|e|e.into_inner());
    if !CenteralService::open_session_payload_allowed(&state,&session,&route,accounts.get(&route.peer),service.file_payload_received_hello.observed(&route.peer))
        || !service.network.as_ref().is_some_and(|network|network.connection_generation(&route.peer)==Some(route.generation)) {
        return denied();
    }
    Response::Applied
}
pub(super) async fn write(
    service: &CenteralService,
    app: &str,
    context: OwnAccountFolderContext,
    payload: Vec<u8>,
) -> Response {
    write_inner(service,app,context,payload,None,false,|_|Ok(())).await
}
pub(super) async fn write_read(service:&CenteralService,app:&str,context:OwnAccountFolderContext,selected:centeral_sdk::live_folder_catalog::ReadSelection,payload:Vec<u8>)->Response {
    write_read_inner(service,app,context,selected,payload,false,|_|Ok(())).await
}
pub(super) async fn write_read_admitted(service:&CenteralService,app:&str,context:OwnAccountFolderContext,selected:centeral_sdk::live_folder_catalog::ReadSelection,payload:Vec<u8>,admit:impl FnMut(&ServiceState)->Result<(),String>)->Response {
    write_read_inner(service,app,context,selected,payload,true,admit).await
}
async fn write_read_inner(service:&CenteralService,app:&str,context:OwnAccountFolderContext,selected:centeral_sdk::live_folder_catalog::ReadSelection,payload:Vec<u8>,native:bool,admit:impl FnMut(&ServiceState)->Result<(),String>)->Response{
    // Only a typed read request; cleanup uses the separately retained original
    // guarded wire Close/local Close, not a fresh or generic path.
    if service.local_package_owner.is_some() || service.native_execution_request.is_some(){return denied();}
    let mut decoder=RequestDecoder::default();
    if payload.is_empty() || payload.len()>MAX_REQUEST_BYTES
        || !decoder.push(&payload).is_ok_and(|messages|matches!(messages.as_slice(),[FolderMessage::Request{..}]))
        || decoder.finish().is_err() {
        return denied();
    }
    write_inner(service,app,context,payload,Some(selected),native,admit).await
}
/// Retiring original provider actor can only send its exact typed wire
/// Close. It cannot submit a read after ACL loss or FD retirement.
pub(super) async fn write_close_admitted(service:&CenteralService,app:&str,context:OwnAccountFolderContext,payload:Vec<u8>,admit:impl FnMut(&ServiceState)->Result<(),String>)->Response {
    if service.local_package_owner.is_some() || service.native_execution_request.is_some(){return denied();}
    let mut decoder=RequestDecoder::default();
    if payload.is_empty() || payload.len()>MAX_REQUEST_BYTES
        || !decoder.push(&payload).is_ok_and(|messages|matches!(messages.as_slice(),[FolderMessage::Close{..}]))
        || decoder.finish().is_err(){return denied();}
    write_inner(service,app,context,payload,None,true,admit).await
}
async fn write_inner(
    service: &CenteralService,
    app: &str,
    context: OwnAccountFolderContext,
    payload: Vec<u8>,
    selected: Option<centeral_sdk::live_folder_catalog::ReadSelection>,
    native:bool,
    mut admit: impl FnMut(&ServiceState)->Result<(),String>,
) -> Response {
    let (session, route) = {
        let state = service.state.lock().await;
        let Some((s, r)) = authority(service, &state, app, &context) else {
            return denied();
        };
        if session_operation::native_read_session(&state,app,&s.id)!=native
            || selected.as_ref().is_some_and(|selection| !selected_read_current(&state,app,&context,&s,selection)) || admit(&state).is_err() {
            return denied();
        }
        if !message_matches(&s, &payload) {
            return rejected(
                "folder_request_frame",
                "original typed folder request differs",
            );
        }
        (s, r)
    };
    let Ok((bytes, _permit)) = service
        .serialize_peer_value(
            &SessionPayloadFrameRef {
                frame: "session_payload",
                app_id: app,
                session_id: &session.id,
                payload: &payload,
                datagram: false,
            },
            "folder request exceeds peer frame bound",
        )
        .await
    else {
        return denied();
    };
    let Some(network) = service.network.as_ref() else {
        return denied();
    };
    let Ok(reservation) = network
        .reserve_shared(route.peer, Some(route.generation), bytes)
        .await
    else {
        return denied();
    };
    #[cfg(test)]
    {
        let hook = service
            .own_account_folder_before_commit
            .lock()
            .unwrap()
            .take();
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.release.notified().await;
        }
    }
    let pending = {
        let state = service.state.lock().await;
        // Exact registration, durable operation, session, route and generation
        // are rechecked under state before the actual queue commit. No refresh.
        let Some((current, actual)) = authority(service, &state, app, &context) else {
            return denied();
        };
        if current != session || !exact_route(&actual, &route)
            || session_operation::native_read_session(&state,app,&current.id)!=native
            || selected.as_ref().is_some_and(|selection| !selected_read_current(&state,app,&context,&current,selection))
            || admit(&state).is_err() {
            return denied();
        }
        let accounts = service
            .peer_accounts
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if !CenteralService::open_session_payload_allowed(
            &state,
            &session,
            &route,
            accounts.get(&route.peer),
            service.file_payload_received_hello.observed(&route.peer),
        ) {
            return denied();
        }
        let Ok(pending) =
            local_integration::with_session_write_grant(service, &state, &session.id, |rev| {
                if rev.is_some() {
                    return Err("typed folder package owner unavailable".into());
                }
                reservation.commit()
            })
        else {
            return denied();
        };
        pending
    };
    match pending.wait().await {
        Ok(()) => Response::Applied,
        Err(_) => rejected(
            "folder_request_uncertain",
            "original folder request delivery uncertain; no retry or fallback",
        ),
    }
}
/// Exact local outgoing session closure. The original typed wire Close may
/// have been sent before this request; a durable terminal local row is not
/// remote worker completion. Original ledger stays retained until actual
/// caller retirement; no replacement session or generic unguarded close.
pub(super) async fn close(
    service: &CenteralService,
    app: &str,
    context: OwnAccountFolderContext,
) -> Response {
    close_inner(service,app,context,false).await
}
pub(super) async fn close_native(service:&CenteralService,app:&str,context:OwnAccountFolderContext)->Response{
    close_inner(service,app,context,true).await
}
async fn close_inner(service:&CenteralService,app:&str,context:OwnAccountFolderContext,native:bool)->Response{
    // Serializes closure with actual original open-operation dispatch.
    let Some(_op) = service
        .session_operation_guard_for_session(&context.write.session_id, Some(app))
        .await
    else {
        return denied();
    };
    let (session, route) = {
        let state = service.state.lock().await;
        let Some(value) = authority(service, &state, app, &context) else {
            return denied();
        };
        if session_operation::native_read_session(&state,app,&value.0.id)!=native{return denied();}
        value
    };
    let frame = PeerFrame::SessionState {
        app_id: app.into(),
        session_id: session.id.clone(),
        status: SessionStatus::Closed,
    };
    let Ok((bytes, _permit)) = service
        .serialize_peer_value(&frame, "folder closure frame")
        .await
    else {
        return denied();
    };
    let Some(network) = service.network.as_ref() else {
        return denied();
    };
    let Ok(reservation) = network
        .reserve_shared(route.peer, Some(route.generation), bytes)
        .await
    else {
        return denied();
    };
    let pending = {
        let mut state = service.state.lock().await;
        let Some((current, actual)) = authority(service, &state, app, &context) else {
            return denied();
        };
        if current != session || !exact_route(&actual, &route)
            || session_operation::native_read_session(&state,app,&current.id)!=native {
            return denied();
        }
        let Some(rollback) = snapshot_existing_session_state(&state, app, &session.id) else {
            return denied();
        };
        let Ok((true, event)) =
            CenteralService::update_session(&mut state, app, &session.id, SessionStatus::Closed)
        else {
            return denied();
        };
        if let Err(error) = service.persist(&state) {
            restore_existing_session_state(&mut state, rollback);
            if let Some(event) = event {
                restore_app_event_push(&mut state, event);
            }
            return rejected("storage", &error);
        }
        if sync_service_state_directory(&service.base_path).is_err() {
            service.notify_app_event(app);
            return rejected(
                "folder_close_uncertain",
                "original local close committed; directory barrier unconfirmed, retain original operation",
            );
        }
        // Local close is durable, cannot roll it back after commit. The
        // registration/operation are still protected by state; peer generation
        // reserve commit can fail, in which case report original uncertainty.
        let accounts = service
            .peer_accounts
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if accounts.get(&route.peer) != Some(&route.account)
            || network.connection_generation(&route.peer) != Some(route.generation)
        {
            None
        } else {
            reservation.commit().ok()
        }
    };
    service.notify_app_event(app);
    if let Some(pending) = pending {
        if pending.wait().await.is_ok() {
            #[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
            if session.protocol == centeral_sdk::live_folder_upload::PROTOCOL {
                service
                    .android_upload_discovery
                    .finish_original(&session, &context.operation);
            }
            return Response::Applied;
        }
    }
    rejected(
        "folder_close_uncertain",
        "original local close committed; peer delivery unconfirmed, retain original operation",
    )
}

#[cfg(all(test, feature = "mesh-core", target_os = "linux"))]
mod tests {
    use std::time::Duration;
    use super::*;
    use crate::service::{
        folder_read::ApprovedExport, loopback_goodput::paired_fixture::OwnedMeshPair,
    };
    use centeral_sdk::{
        Client,
        live_folder_request::{FolderClose, FolderRequest, RequestOperation},
        protocol::SessionOperationId,
    };
    fn sdk<T>(result: centeral_sdk::Result<T>) -> Result<T, String> {
        result.map_err(|e| e.to_string())
    }
    fn require(value: bool, reason: &'static str) -> Result<(), String> {
        if value { Ok(()) } else { Err(reason.into()) }
    }
    async fn run(pair: &mut OwnedMeshPair, replace_transport: bool) -> Result<(), String> {
        pair.setup().await?;
        let host_side = pair.pair().side(0)?;
        let requester_side = pair.pair().side(1)?;
        let host_service = pair.service(0)?;
        let service = pair.service(1)?;
        let host = pair.pair().client(0, APP).await?;
        let requester = sdk(pair
            .pair()
            .client(1, APP)
            .await?
            .pin_provider_generation()
            .await)?;
        // Single durable account registration, wait exact synchronized binding.
        sdk(host
            .register_app("Owned typed folder requester", vec![wire::PROTOCOL.into()])
            .await)?;
        let registration =
            sdk(host.app_registration_binding().await)?.ok_or("registration absent")?;
        loop {
            if let Some(r) = sdk(requester.app_registration_binding().await)? {
                if r.account_public_key == registration.account_public_key
                    && r.app == registration.app
                    && r.registration_revision == registration.registration_revision
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let resource = sdk(host
            .register_resource(
                "owned-folder",
                "Owned native fixture",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await)?;
        let approved = ApprovedExport {
            id: "owned-folder-export".into(),
            revision: 1,
            account: host_side.account_id.clone(),
            device: host_side.device_id.clone(),
            app: APP.into(),
            resource: resource.key.clone(),
            public_key: resource.public_key.clone(),
            root_identity: "owned-no-filesystem-effect".into(),
        };
        host_service.approve_folder_export(approved.clone()).await?;
        loop {
            if sdk(requester
                .resource_access(&resource.key.resource_id, &resource.public_key)
                .await)
            .is_ok_and(|a| a.can_read)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let operation = SessionOperationId {
            namespace: "d".repeat(32),
            sequence: 1,
        };
        let metadata = BTreeMap::from([
            ("centeral.live_folder.export_id".into(), approved.id.clone()),
            (
                "centeral.live_folder.export_revision".into(),
                approved.revision.to_string(),
            ),
        ]);
        let session = sdk(requester
            .open_session_idempotent(
                operation.clone(),
                Target::device(host_side.device_id.clone()),
                wire::PROTOCOL,
                SessionTransport::ReliableStream,
                metadata,
            )
            .await)?;
        let requested = loop {
            let state = host_service.state.lock().await;
            if let Some(s) = state.sessions.iter().find(|s| s.id == session.id) {
                break s.clone();
            }
            drop(state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        host_service
            .accept_folder_session(&approved, &requested)
            .await?;
        loop {
            if sdk(requester.current_session(&session.id).await)?
                .is_some_and(|s| s.status == SessionStatus::Open)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let context = OwnAccountFolderContext {
            write: sdk(requester.session_write_context(&session.id).await)?,
            registration: sdk(requester.app_registration_binding().await)?
                .ok_or("original registration absent")?,
            operation,
        };
        require(
            context.write.expected_local_device == requester_side.device_id,
            "original device differs",
        )?;
        let request = |id| FolderMessage::Request {
            request: FolderRequest {
                version: 1,
                export_id: approved.id.clone(),
                export_revision: approved.revision,
                request_id: id,
                acknowledged_through: 0,
                operation: RequestOperation::Browse {
                    operation: wire::FolderReadOperation::List {
                        directory: wire::ROOT_HANDLE.into(),
                        cursor: None,
                    },
                },
            },
        };
        let first = sdk(request(1).encode())?;
        sdk(requester
            .write_own_account_folder_if_current(context.clone(), first.clone())
            .await)?;
        let mut cursor = 0;
        loop {
            let events = sdk(host
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await)?;
            let mut found = false;
            for e in events {
                cursor = cursor.max(e.sequence);
                if let Event::SessionData {
                    session_id,
                    payload,
                } = e.event
                {
                    if session_id == session.id {
                        require(payload == first, "original request bytes differ")?;
                        found = true;
                    }
                }
            }
            if found {
                break;
            }
        }
        // A real old context and real queue reserve reached before changing
        // exact registration OR actual authenticated peer transport generation.
        let hook = Arc::new(CommitHook {
            reached: Notify::new(),
            release: Notify::new(),
        });
        *service.own_account_folder_before_commit.lock().unwrap() = Some(hook.clone());
        let second = sdk(request(2).encode())?;
        let pending = requester.write_own_account_folder_if_current(context.clone(), second);
        tokio::pin!(pending);
        tokio::select! {_=hook.reached.notified()=>{},out=&mut pending=>return Err(format!("request did not reach actual reserved boundary: {}",out.is_ok()))};
        if replace_transport {
            pair.replace_keyboard_test_transport().await?;
        } else {
            sdk(host
                .register_app("Owned changed registration", vec![wire::PROTOCOL.into()])
                .await)?;
            loop {
                if sdk(requester.app_registration_binding().await)?.is_some_and(|r| {
                    r != context.registration && r.app.display_name == "Owned changed registration"
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            require(
                sdk(requester.session_write_context(&session.id).await)? == context.write,
                "route changed; no registration-only proof",
            )?;
        }
        hook.release.notify_one();
        require(
            pending.await.is_err(),
            "stale reserved folder write committed",
        )?;
        let close = sdk(FolderMessage::Close {
            close: FolderClose {
                version: 1,
                export_id: approved.id.clone(),
                export_revision: approved.revision,
                acknowledged_through: 0,
            },
        }
        .encode())?;
        require(
            requester
                .write_own_account_folder_if_current(context.clone(), close)
                .await
                .is_err(),
            "stale typed wire Close committed",
        )?;
        require(
            requester
                .close_own_account_folder_if_current(context.clone())
                .await
                .is_err(),
            "stale typed local close committed",
        )?;
        let mut wrong = context.clone();
        wrong.registration.account_public_key = "a".repeat(64);
        require(
            requester
                .write_own_account_folder_if_current(wrong, first.clone())
                .await
                .is_err(),
            "wrong account admitted",
        )?;
        let events = sdk(host.poll_events(cursor, 512).await)?;
        require(
            !events.iter().any(
                |e| matches!(&e.event,Event::SessionData{session_id,..} if session_id==&session.id),
            ),
            "stale data reached remote",
        )?;
        // Original test fixture cleanup, not a production guarded retry.
        sdk(requester.close_session(&session.id).await)?;
        sdk(requester
            .retire_session_operations_through(
                &context.operation.namespace,
                context.operation.sequence,
            )
            .await)?;
        Ok(())
    }
    async fn fixture(replace: bool) {
        let mut pair = OwnedMeshPair::new().expect("owned mesh");
        let result = tokio::time::timeout(Duration::from_secs(180), run(&mut pair, replace)).await;
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned fixture cleanup uncertain"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned guarded requester fixture failed: {result:?}"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "actual owned paired typed registration race, coordinator only"]
    async fn actual_same_route_registration_change_denies_reserved_folder_write_and_close() {
        fixture(false).await
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "actual owned paired generation replacement, coordinator only"]
    async fn actual_transport_replacement_denies_reserved_folder_write_and_close() {
        fixture(true).await
    }
}
