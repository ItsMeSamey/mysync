// SPDX-License-Identifier: MIT
//! Direct reviewed live-folder requester. Distinct from broad MyFM device
//! host protocol, no CLI, no generic path, no unreviewed write capability.
//! Uses the existing selected READ catalogue, local durable operation ledger
//! and standard peer FolderRequest/FolderResultFrame/FolderClose codec.
use super::{super::*, FolderTransport, OP_LIMIT, Owner, R, live};
use centeral_sdk::{
    app_unregister::AppRegistrationBinding,
    live_folder as folder,
    live_folder_catalog::ReadSelection,
    live_folder_request::{FolderClose, FolderMessage, FolderRequest, RequestOperation},
    protocol::{OwnAccountFolderContext, SessionOperationId},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Instant;
#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
#[path = "reviewed_actual_tests.rs"]
mod actual_tests;
const APP: &str = "centeral.shared-folders";
const HEADER_MAX: usize = 65536;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Incoming {
    Catalog {
        version: u16,
        #[serde(default)]
        reasons: bool,
    },
    WakeDevice {
        device_id: String,
        request_id: String,
    },
    Open {
        selection: ReadSelection,
        operation: SessionOperationId,
    },
    Request {
        request_id: u64,
        operation: RequestOperation,
    },
    Ack {
        request_id: u64,
    },
    Close {},
}
#[derive(Clone, Serialize)]
struct BrowseRoot {
    device_id: String,
    device_name: String,
    display_name: String,
    selection: ReadSelection,
    read: bool,
    new_file_upload_hint: bool,
}
fn read_len(input: &mut impl Read, eof: bool) -> R<Option<usize>> {
    let mut prefix = [0u8; 4];
    match input.read(&mut prefix[..1]).map_err(|_| "browse_input")? {
        0 if eof => return Ok(None),
        0 => return Err("browse_truncated".into()),
        _ => {}
    }
    input
        .read_exact(&mut prefix[1..])
        .map_err(|_| "browse_truncated")?;
    Ok(Some(u32::from_be_bytes(prefix) as usize))
}
fn receive(input: &mut impl FolderTransport) -> R<Option<Incoming>> {
    input
        .set_frame_deadline(None)
        .map_err(|_| "browse_original_deadline_changed")?;
    let Some(len) = read_len(input, true)? else {
        return Ok(None);
    };
    if !(1..=HEADER_MAX).contains(&len) {
        return Err("browse_header_bound".into());
    }
    let mut bytes = vec![0; len];
    input
        .read_exact(&mut bytes)
        .map_err(|_| "browse_truncated")?;
    if read_len(input, false)? != Some(0) {
        return Err("browse_unexpected_raw".into());
    }
    live(input)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "browse_header_shape".into())
}
fn send(output: &mut impl FolderTransport, body: Value, raw: &[u8]) -> R<()> {
    live(output)?;
    let bytes = serde_json::to_vec(&body).map_err(|_| "browse_output_shape")?;
    if !(1..=HEADER_MAX).contains(&bytes.len()) || raw.len() > folder::MAX_READ_BYTES as usize {
        return Err("browse_output_bound".into());
    }
    output
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|_| output.write_all(&bytes))
        .and_then(|_| output.write_all(&(raw.len() as u32).to_be_bytes()))
        .and_then(|_| output.write_all(raw))
        .and_then(|_| output.flush())
        .map_err(|_| "browse_output_failed".into())
}
struct ReviewedOwner {
    original: Owner,
    registration: AppRegistrationBinding,
    generation: String,
}
impl ReviewedOwner {
    fn owner_current(owner: &Owner, state: &ServiceState) -> R<()> {
        owner.verify()?;
        if state.local_public_key != owner.account
            || state.current_device_id != owner.local
            || state.devices.len() > MAX_ACCOUNT_DEVICES
            || !state
                .devices
                .iter()
                .filter(|d| d.current && !d.revoked)
                .map(|d| d.id.as_str())
                .eq([owner.local.as_str()])
        {
            return Err("browse_owner_changed".into());
        }
        let mut ids = BTreeSet::new();
        if state
            .devices
            .iter()
            .any(|d| decode_public_key(&d.id).is_err() || !ids.insert(d.id.as_str()))
        {
            return Err("browse_device_identity_changed".into());
        }
        Ok(())
    }
    async fn capture(
        service: &CenteralService,
        owner: Owner,
        io: &mut impl FolderTransport,
    ) -> R<Self> {
        let gate = service.controlled.registration_gate.lock().await;
        let mut state = service.state.lock().await;
        Self::owner_current(&owner, &state)?;
        live(io)?;
        if service.controlled.is_stopping() {
            return Err("browse_provider_stopping".into());
        }
        let mut rows = state.apps.iter().enumerate().filter(|(_, r)| r.id == APP);
        let before = rows.next().map(|(i, r)| (i, r.clone()));
        if rows.next().is_some() {
            return Err("browse_registration_duplicate".into());
        }
        let changed = before
            .as_ref()
            .is_none_or(|(_, r)| !r.protocols.iter().any(|p| p == folder::PROTOCOL));
        if changed {
            let mask = AccountStateSyncChangeMask {
                apps: true,
                ..Default::default()
            };
            let mut revisions = AccountRevisionRollback::snapshot(&state, mask);
            if let Some((index, _)) = &before {
                if state.apps[*index].protocols.len() >= MAX_APP_PROTOCOLS {
                    return Err("browse_registration_capacity".into());
                }
                state.apps[*index].protocols.push(folder::PROTOCOL.into());
            } else {
                if state.apps.len() >= MAX_ACCOUNT_APPS {
                    return Err("browse_registration_capacity".into());
                }
                state.apps.push(AppRecord {
                    id: APP.into(),
                    display_name: "Shared folders".into(),
                    protocols: vec![
                        folder::PROTOCOL.into(),
                        centeral_sdk::live_folder_upload::PROTOCOL.into(),
                    ],
                });
            }
            let result = prepare_account_state_revision_scoped(&mut state, &mut revisions, mask)
                .and_then(|_| live(io))
                .and_then(|_| service.persist(&state));
            if let Err(error) = result {
                if let Some((index, record)) = before {
                    state.apps[index] = record;
                } else {
                    state.apps.pop();
                }
                revisions.restore(&mut state);
                return Err(error);
            }
        }
        let registration = service
            .app_registration_binding(&state, APP)
            .map_err(|_| "browse_registration")?
            .ok_or("browse_registration")?;
        let generation = state
            .session_write_generation
            .as_ref()
            .and_then(|g| g.current_for(&service.provider_write_generation))
            .ok_or("browse_provider_generation")?
            .to_owned();
        service.tcp_v2.allow_app(APP);
        service.persistent_udp.allow_app(APP);
        drop(state);
        drop(gate);
        if changed {
            service.broadcast_current_account_state().await;
        }
        Ok(Self {
            original: owner,
            registration,
            generation,
        })
    }
    fn verify(&self, service: &CenteralService, state: &ServiceState) -> R<()> {
        Self::owner_current(&self.original, state)?;
        if service.controlled.is_stopping()
            || state
                .session_write_generation
                .as_ref()
                .and_then(|g| g.current_for(&service.provider_write_generation))
                != Some(self.generation.as_str())
            || service
                .app_registration_binding(state, APP)
                .ok()
                .flatten()
                .as_ref()
                != Some(&self.registration)
            || !CenteralService::app_accepts_protocol(state, APP, folder::PROTOCOL)
        {
            return Err("browse_original_registration_changed".into());
        }
        Ok(())
    }
    async fn catalog(
        &self,
        service: &CenteralService,
        io: &mut impl FolderTransport,
    ) -> R<(Vec<BrowseRoot>, Vec<Value>)> {
        let Response::FolderExports(catalog) = service.folder_export_catalog(APP).await else {
            return Err("browse_catalog_unavailable".into());
        };
        let uploads = match service.folder_upload_offer_catalog(APP, None, None).await {
            Response::FolderUploadOffers(rows) => rows,
            _ => Vec::new(),
        };
        let state = service.state.lock().await;
        self.verify(service, &state)?;
        live(io)?;
        let online = state
            .devices
            .iter()
            .filter(|d| !d.current && !d.revoked)
            .filter(|d| {
                decode_public_key(&d.id)
                    .ok()
                    .is_some_and(|peer| service.own_device_route(&state, peer).is_some())
            })
            .map(|d| d.id.as_str())
            .collect::<BTreeSet<_>>();
        let mut roots: Vec<BrowseRoot> = Vec::new();
        for row in catalog {
            let selection =
                ReadSelection::from_entry(&row).map_err(|_| "browse_catalog_identity")?;
            let d = &selection.descriptor;
            if d.host_account != self.original.account
                || selection.resource.app_id != APP
                || !online.contains(d.host_device.as_str())
                || !folder_read_advertisement::reviewed_read_current(&state, &selection)
            {
                continue;
            }
            let device = state
                .devices
                .iter()
                .find(|r| r.id == d.host_device && !r.current && !r.revoked)
                .ok_or("browse_catalog_device_changed")?;
            if roots.iter().any(|root| root.selection == selection) {
                return Err("browse_duplicate_export".into());
            }
            let new_file_upload_hint = uploads.iter().any(|offer| {
                offer.descriptor == row.descriptor
                    && offer.resource.key == row.resource.key
                    && offer.resource.public_key == row.resource.public_key
            });
            roots.push(BrowseRoot {
                device_id: device.id.clone(),
                device_name: device.name.clone(),
                display_name: row.resource.display_name.clone(),
                selection,
                read: true,
                new_file_upload_hint,
            });
        }
        let peers = state
            .devices
            .iter()
            .filter(|d| online.contains(d.id.as_str()))
            .map(|d| {
                json!({"device_id":d.id,"device_name":d.name,
                "has_reviewed_roots":roots.iter().any(|r|r.device_id==d.id)})
            })
            .collect();
        Ok((roots, peers))
    }
}
struct OriginalRead {
    session: SessionRecord,
    original: OwnAccountFolderContext,
    selected: ReadSelection,
    cursor: u64,
    next: u64,
    completed: u64,
    acknowledged: u64,
}
impl OriginalRead {
    async fn check(
        &self,
        service: &CenteralService,
        owner: &ReviewedOwner,
        io: &mut impl FolderTransport,
    ) -> R<()> {
        match own_account_folder_request::check_read_admitted(
            service,
            APP,
            self.original.clone(),
            self.selected.clone(),
            |state| {
                owner.verify(service, state)?;
                live(io)
            },
        )
        .await
        {
            Response::Applied => Ok(()),
            _ => Err("browse_original_read_changed".into()),
        }
    }
    async fn request(
        &mut self,
        service: &CenteralService,
        owner: &ReviewedOwner,
        io: &mut impl FolderTransport,
        id: u64,
        operation: RequestOperation,
        deadline: Instant,
    ) -> R<Vec<folder::FolderReadResult>> {
        if self.completed != self.acknowledged || id != self.next || id == u64::MAX {
            return Err("browse_request_changed".into());
        }
        self.check(service, owner, io).await?;
        let admitted = operation
            .provider_operation()
            .map_err(|_| "browse_request_operation")?;
        let payload = FolderRequest {
            version: 1,
            export_id: self.selected.descriptor.export_id.clone(),
            export_revision: self.selected.descriptor.export_revision,
            request_id: id,
            acknowledged_through: self.acknowledged,
            operation,
        }
        .encode()
        .map_err(|_| "browse_request_frame")?;
        self.next += 1;
        // No new request can enter after a failed/uncertain one; caller
        // permanently leaves the retained dialogue and retires this session.
        let result = tokio::time::timeout_at(deadline.into(), async {
            if !matches!(
                own_account_folder_request::write_read_admitted(
                    service,
                    APP,
                    self.original.clone(),
                    self.selected.clone(),
                    payload,
                    |state| {
                        owner.verify(service, state)?;
                        live(io)
                    }
                )
                .await,
                Response::Applied
            ) {
                return Err::<Vec<folder::FolderReadResult>, String>(
                    "browse_original_request_uncertain".into(),
                );
            }
            let app = service.app_event_notifier(APP);
            let mut decoder = folder::FolderFrameDecoder::default();
            let mut progress = 0;
            let mut sequence = 1;
            let mut output = Vec::new();
            let mut complete = false;
            loop {
                let global = service.event_notify.notified();
                let notify = app.notified();
                tokio::pin!(global, notify);
                global.as_mut().enable();
                notify.as_mut().enable();
                self.check(service, owner, io).await?;
                let events = {
                    let state = service.state.lock().await;
                    owner.verify(service, &state)?;
                    state
                        .events
                        .get(APP)
                        .into_iter()
                        .flatten()
                        .filter(|r| r.sequence > self.cursor)
                        .take(64)
                        .map(|r| (r.sequence, r.event.clone()))
                        .collect::<Vec<_>>()
                };
                for (seq, event) in &events {
                    self.cursor = *seq;
                    match event.as_ref() {
                        Event::SessionChanged(row)
                            if row.id == self.session.id && *row != self.session =>
                        {
                            return Err("browse_original_session_changed".into());
                        }
                        Event::SessionData {
                            session_id,
                            payload,
                        } if *session_id == self.session.id => {
                            for frame in decoder.push(payload).map_err(|_| "browse_peer_frame")? {
                                if complete
                                    || output.len() >= folder::MAX_OUTPUTS
                                    || frame.request_id != id
                                    || frame.sequence != sequence
                                {
                                    return Err("browse_response_correlation".into());
                                }
                                frame.validate().map_err(|_| "browse_response_frame")?;
                                let (next, done) = frame
                                    .result
                                    .validate_for(&admitted, progress)
                                    .map_err(|_| "browse_response_receipt")?;
                                progress = next;
                                sequence += 1;
                                complete = done;
                                output.push(frame.result);
                            }
                        }
                        _ => {}
                    }
                }
                if complete {
                    decoder.finish().map_err(|_| "browse_response_trailing")?;
                    self.check(service, owner, io).await?;
                    return Ok(output);
                }
                if !events.is_empty() {
                    continue;
                }
                let retire = io
                    .retirement_signal()
                    .map_err(|_| "browse_retirement_monitor")?;
                tokio::select! {
                    _=global=>{},_=notify=>{},
                    _=retire=>return Err("browse_original_application_retired".into()),
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err("browse_original_request_timeout".into()))?;
        self.completed = id;
        Ok(result)
    }
    async fn acknowledge(
        &mut self,
        service: &CenteralService,
        owner: &ReviewedOwner,
        io: &mut impl FolderTransport,
        id: u64,
    ) -> R<()> {
        self.check(service, owner, io).await?;
        if id != self.completed || id <= self.acknowledged {
            return Err("browse_ack_changed".into());
        }
        self.acknowledged = id;
        Ok(())
    }
    async fn cleanup(&self, service: &CenteralService, owner: &ReviewedOwner) -> bool {
        let frame = FolderMessage::Close {
            close: FolderClose {
                version: 1,
                export_id: self.selected.descriptor.export_id.clone(),
                export_revision: self.selected.descriptor.export_revision,
                acknowledged_through: self.acknowledged,
            },
        };
        // Terminal cleanup only, even after app/READ ACL retirement; cannot
        // create a new data request. Local close is not remote worker join.
        if let Ok(payload) = frame.encode() {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                own_account_folder_request::write_close_admitted(
                    service,
                    APP,
                    self.original.clone(),
                    payload,
                    |state| owner.verify(service, state),
                ),
            )
            .await;
        }
        if matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                own_account_folder_request::close_native(service, APP, self.original.clone())
            )
            .await,
            Ok(Response::Applied)
        ) {
            return true;
        }
        service
            .retire_native_read_local(
                &self.session,
                &self.original.operation,
                &owner.registration,
                &owner.original.local,
                &owner.generation,
            )
            .await
            .is_ok()
    }
}
async fn open(
    service: &CenteralService,
    owner: &ReviewedOwner,
    io: &mut impl FolderTransport,
    selected: ReadSelection,
    operation: SessionOperationId,
    deadline: Instant,
) -> R<OriginalRead> {
    let (requested, route, mut cursor) = service
        .open_native_read_selected(
            operation.clone(),
            &selected,
            &owner.registration,
            &owner.original.local,
            &owner.generation,
            deadline,
            |state| {
                owner.verify(service, state)?;
                live(io)
            },
        )
        .await?;
    let result=tokio::time::timeout_at(deadline.into(),async{
        loop{
            let global=service.event_notify.notified();
            tokio::pin!(global);global.as_mut().enable();
            live(io)?;
            let events={
                let state=service.state.lock().await;
                owner.verify(service,&state)?;
                if !folder_read_advertisement::reviewed_read_current(&state,&selected)||
                    !service.network.as_ref().is_some_and(|network|network.connection_generation(&route.peer)==Some(route.generation)){
                    return Err("browse_original_selection_changed".into());
                }
                state.events.get(APP).into_iter().flatten().filter(|r|r.sequence>cursor).take(64)
                    .map(|r|(r.sequence,r.event.clone())).collect::<Vec<_>>()
            };
            for (seq,event) in &events{
                cursor=*seq;
                if let Event::SessionChanged(row)=event.as_ref(){
                    if row.id!=requested.id{continue;}
                    if !CenteralService::same_session_identity(row,&requested){return Err("browse_original_session_changed".into());}
                    match row.status{
                        SessionStatus::Requested=>{},
                        SessionStatus::Open=>{
                            let ctx={
                                let state=service.state.lock().await;owner.verify(service,&state)?;
                                service.current_session_write_context(&state,APP,&row.id)
                                    .filter(|w|w.expected_account==owner.original.account&&w.expected_local_device==owner.original.local
                                        &&w.expected_peer_device==selected.descriptor.host_device&&w.expected_protocol==folder::PROTOCOL
                                        &&w.expected_initiated_by_local&&w.peer_transport_generation==route.generation
                                        &&w.provider_generation==owner.generation&&w.local_policy_revision.is_none())
                                    .ok_or("browse_original_session_guard")?
                            };
                            let read=OriginalRead{session:row.clone(),original:OwnAccountFolderContext{write:ctx,registration:owner.registration.clone(),
                                operation:operation.clone()},selected:selected.clone(),cursor,next:1,completed:0,acknowledged:0};
                            read.check(service,owner,io).await?;
                            return Ok(read);
                        }
                        _=>return Err("browse_original_session_terminal".into()),
                    }
                }
            }
            if !events.is_empty(){continue;}
            let retire=io.retirement_signal().map_err(|_|"browse_retirement_monitor")?;
            tokio::select!{_=global=>{},_=retire=>return Err("browse_original_application_retired".into())}
        }
    }).await.unwrap_or_else(|_|Err("browse_open_unobserved".into()));
    if result.is_err() {
        let _ = service
            .retire_native_read_local(
                &requested,
                &operation,
                &owner.registration,
                &owner.original.local,
                &owner.generation,
            )
            .await;
    }
    result
}
fn result_frame(results: Vec<folder::FolderReadResult>) -> R<(Vec<Value>, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut metadata = Vec::new();
    for result in results {
        match result {
            folder::FolderReadResult::Chunk { offset, bytes, eof } => {
                let at = raw.len();
                let len = bytes.len();
                if at
                    .checked_add(len)
                    .is_none_or(|n| n > folder::MAX_READ_BYTES as usize)
                {
                    return Err("browse_chunk_bound".into());
                }
                // Avoid a second copy for the usual single read chunk.
                if raw.is_empty() {
                    raw = bytes;
                } else {
                    raw.extend_from_slice(&bytes);
                }
                metadata.push(
                    json!({"kind":"chunk","offset":offset,"length":len,"raw_offset":at,"eof":eof}),
                );
            }
            other => metadata.push(serde_json::to_value(other).map_err(|_| "browse_result_shape")?),
        }
    }
    Ok((metadata, raw))
}
async fn work(
    service: &CenteralService,
    owner: &ReviewedOwner,
    io: &mut impl FolderTransport,
    read: &mut OriginalRead,
) -> R<bool> {
    loop {
        match receive(io)? {
            Some(Incoming::Request {
                request_id,
                operation,
            }) => {
                let deadline = Instant::now() + OP_LIMIT;
                io.set_frame_deadline(Some(deadline))
                    .map_err(|_| "browse_original_deadline_changed")?;
                let parts = read
                    .request(service, owner, io, request_id, operation, deadline)
                    .await?;
                let (metadata, raw) = result_frame(parts)?;
                read.check(service, owner, io).await?;
                send(
                    io,
                    json!({"kind":"reply","request_id":request_id,"results":metadata}),
                    &raw,
                )?;
            }
            Some(Incoming::Ack { request_id }) => {
                read.acknowledge(service, owner, io, request_id).await?;
                send(
                    io,
                    json!({"kind":"acknowledged","request_id":request_id}),
                    &[],
                )?;
            }
            Some(Incoming::Close {}) => return Ok(true),
            None => return Ok(false),
            _ => return Err("browse_control_changed".into()),
        }
    }
}
pub(super) async fn serve(
    service: CenteralService,
    io: &mut impl FolderTransport,
    owner: Owner,
) -> R<()> {
    io.begin_retained()
        .map_err(|_| "browse_original_retained_owner")?;
    let (version, reasons) = match receive(io)? {
        Some(Incoming::Catalog {
            version: 1,
            reasons: false,
        }) => (1, false),
        Some(Incoming::Catalog {
            version: 2,
            reasons,
        }) if cfg!(feature="reviewed-read-wake") => (2, reasons),
        _ => return Err("browse_version_or_initial_control_unavailable".into()),
    };
    let owner = ReviewedOwner::capture(&service, owner, io).await?;
    let (selected, operation) = 'catalog: loop {
        let (roots, mut peers) = owner.catalog(&service, io).await?;
        if version == 2 {
            for peer in &mut peers {
                // Advertised approved roots do not prove a currently live
                // host lease. Only an exact selected Wake receipt can do so.
                peer["readiness"] = json!("unknown");
            }
        }
        send(
            io,
            json!({"kind":"catalog_begin","version":version,"account":owner.original.account,
            "local_device":owner.original.local}),
            &[],
        )?;
        for page in peers.chunks(16) {
            send(io, json!({"kind":"catalog_connections","peers":page}), &[])?;
        }
        for page in roots.chunks(16) {
            send(io, json!({"kind":"catalog_page","roots":page}), &[])?;
        }
        send(io, json!({"kind":"catalog_end"}), &[])?;
        loop {
            match receive(io)? {
                Some(Incoming::WakeDevice {
                    device_id,
                    request_id,
                }) if version == 2 => {
                    use centeral_sdk::read_wake::{Outcome, Reason, Request, State};
                    let request = Request {
                        device_id,
                        request_id,
                    };
                    if !request.valid() {
                        return Err("browse_wake_shape".into());
                    }
                    let selected = {
                        let state = service.state.lock().await;
                        owner.verify(&service, &state)?;
                        live(io)?;
                        state
                            .devices
                            .iter()
                            .filter(|d| !d.revoked && !d.current && d.id == request.device_id)
                            .count()
                            == 1
                    };
                    let outcome = if selected {
                        let receipt = service
                            .read_wake
                            .query_admitted(&service, request.clone(), |state| {
                                owner.verify(&service, state)?;
                                live(io)
                            })
                            .await;
                        if !receipt.matches(&request) {
                            return Err("browse_wake_receipt_changed".into());
                        }
                        receipt.outcome
                    } else {
                        Outcome::new(State::Unavailable, Reason::RouteUnavailable)
                    };
                    let mut reply = json!({"kind":"wake_result","device_id":request.device_id,
                    "request_id":request.request_id,"state":outcome.state});
                    if reasons {
                        reply["reason"] = json!(outcome.reason);
                    }
                    send(io, reply, &[])?;
                    // Only an explicit fresh catalog refresh may expose a
                    // root; readiness alone never creates a reviewed selection.
                }
                Some(Incoming::Catalog {
                    version: requested,
                    reasons: next_reasons,
                }) if requested == version && next_reasons == reasons => {
                    continue 'catalog;
                }
                Some(Incoming::Open {
                    selection,
                    operation,
                }) => {
                    if !operation.is_valid() || !roots.iter().any(|r| r.selection == selection) {
                        return Err("browse_selection_changed".into());
                    }
                    break 'catalog (selection, operation);
                }
                None | Some(Incoming::Close {}) => return Ok(()),
                _ => return Err("browse_control_changed".into()),
            }
        }
    };
    let deadline = Instant::now() + OP_LIMIT;
    io.set_frame_deadline(Some(deadline))
        .map_err(|_| "browse_original_deadline_changed")?;
    let mut read = open(&service, &owner, io, selected, operation, deadline).await?;
    let work = async {
        send(
            io,
            json!({"kind":"opened","selection":read.selected,"operation":read.original.operation,
            "session":read.session.id,"guard":read.original}),
            &[],
        )?;
        work(&service, &owner, io, &mut read).await
    }
    .await;
    let closed = read.cleanup(&service, &owner).await;
    match work {
        Ok(true) => {
            io.set_frame_deadline(Some(Instant::now() + OP_LIMIT))
                .map_err(|_| "browse_original_deadline_changed")?;
            send(
                io,
                json!({"kind":"closed","local_closed":closed,"remote_settlement":"unobserved"}),
                &[],
            )?;
            if closed {
                Ok(())
            } else {
                Err("browse_close_uncertain".into())
            }
        }
        Ok(false) if closed => Ok(()),
        Ok(false) => Err("browse_close_uncertain".into()),
        Err(error) => Err(error),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_chunk_becomes_actual_raw_not_second_copy() {
        let bytes = vec![1, 2, 3, 0, 255];
        let pointer = bytes.as_ptr();
        let (meta, raw) = result_frame(vec![folder::FolderReadResult::Chunk {
            offset: 2,
            bytes,
            eof: true,
        }])
        .unwrap();
        assert_eq!(raw.as_ptr(), pointer);
        assert_eq!(raw, [1, 2, 3, 0, 255]);
        assert_eq!(
            meta[0],
            json!({"kind":"chunk","offset":2,"length":5,"raw_offset":0,"eof":true})
        );
    }
}
