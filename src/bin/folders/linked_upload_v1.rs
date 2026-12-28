// SPDX-License-Identifier: GPL-3.0-only
//! Linux local retained requester for explicit reviewed upload-only offers.
//! Separate from legacy centeral-folders routes. No filesystem paths, grants,
//! Provider credentials, registration mutation or generic session fallback.
use centeral_sdk::{
    Client, android_upload_only as wire,
    app_unregister::AppRegistrationBinding,
    live_folder_upload as upload,
    protocol::{
        DeviceRecord, Event, EventRecord, OwnAccountFolderContext, SessionOperationId,
        SessionRecord, SessionStatus, SessionTransport, Target,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    sync::Arc,
    time::Duration,
};

type R<T> = Result<T, &'static str>;
const VERSION: u16 = 1;
const HEADER_MAX: usize = 65536;
const RAW_MAX: usize = upload::LARGE_CHUNK_BYTES as usize;
const OPEN_DEADLINE: Duration = Duration::from_secs(30);
const WORK_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedIntent {
    operation: SessionOperationId,
    account: String,
    local_device: String,
    registration: AppRegistrationBinding,
    selection: String,
    offer: wire::Offer,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Incoming {
    Discover { version: u16, device_id: String },
    Prepare { selection: String },
    Open { operation: SessionOperationId },
    Next {},
    Request { request_id: u64, command: String },
    Close {},
    Status { intent: PreparedIntent },
}
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Outgoing<'a> {
    Offers {
        version: u16,
        device_id: &'a str,
        offers: &'a [wire::DiscoveredOffer],
    },
    Prepared {
        intent: &'a PreparedIntent,
    },
    Opened {
        binding: &'a str,
        parent: &'a str,
    },
    Unresolved {
        operation: &'a SessionOperationId,
        status: Option<SessionRecord>,
    },
    Next {
        request_id: u64,
    },
    Reply {
        request_id: u64,
        binding: &'a str,
        parent: &'a str,
        reply: &'a str,
    },
    Uncertain {
        request_id: u64,
        binding: &'a str,
        parent: &'a str,
        operation: Option<u64>,
    },
    Closed {
        binding: &'a str,
        parent: &'a str,
        local_closed: bool,
        recovery_required: bool,
    },
    Status {
        operation: &'a SessionOperationId,
        status: Option<SessionRecord>,
        provider_replaced: bool,
    },
    Error {
        code: &'static str,
    },
}
#[derive(Serialize)]
struct RequesterBinding<'a> {
    version: u16,
    operation: &'a SessionOperationId,
    offer: &'a wire::Offer,
    guard: &'a OwnAccountFolderContext,
}

/// Strict local metadata, binary chunks never JSON byte arrays. The actual SDK
/// Command validates intent/profile/operation again before guarded dispatch.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum CommandMetadata {
    Capabilities {},
    List {
        parent: String,
        cursor: Option<String>,
    },
    Begin {
        intent: upload::Intent,
    },
    Chunk {
        operation: u64,
        offset: u64,
        length: usize,
    },
    Commit {
        operation: u64,
    },
    Get {
        operation: u64,
    },
    Cancel {
        operation: u64,
    },
    Forget {
        receipt: upload::Receipt,
    },
}
fn command(metadata: &str, raw: Vec<u8>, profile: upload::UploadProfile) -> R<upload::Command> {
    let meta: CommandMetadata =
        serde_json::from_str(metadata).map_err(|_| "invalid_upload_command")?;
    let value = match meta {
        CommandMetadata::Chunk {
            operation,
            offset,
            length,
        } if length == raw.len() && length > 0 && length <= RAW_MAX => upload::Command::Chunk {
            operation,
            offset,
            bytes: raw,
        },
        CommandMetadata::Chunk { .. } => return Err("invalid_upload_chunk"),
        _ if !raw.is_empty() => return Err("unexpected_upload_bytes"),
        CommandMetadata::Capabilities {} => upload::Command::Capabilities,
        CommandMetadata::List { parent, cursor } => upload::Command::List { parent, cursor },
        CommandMetadata::Begin { intent } => upload::Command::Begin { intent },
        CommandMetadata::Commit { operation } => upload::Command::Commit { operation },
        CommandMetadata::Get { operation } => upload::Command::Get { operation },
        CommandMetadata::Cancel { operation } => upload::Command::Cancel { operation },
        CommandMetadata::Forget { receipt } => upload::Command::Forget { receipt },
    };
    value
        .validate_for(&profile)
        .map_err(|_| "invalid_upload_command")?;
    Ok(value)
}
fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn read_len(input: &mut impl Read, allow_eof: bool) -> R<Option<usize>> {
    let mut len = [0u8; 4];
    match input
        .read(&mut len[..1])
        .map_err(|_| "upload_input_failed")?
    {
        0 if allow_eof => return Ok(None),
        0 => return Err("upload_input_truncated"),
        _ => {}
    }
    input
        .read_exact(&mut len[1..])
        .map_err(|_| "upload_input_truncated")?;
    Ok(Some(u32::from_be_bytes(len) as usize))
}
fn read_frame(input: &mut impl Read) -> R<Option<(Incoming, Vec<u8>)>> {
    let Some(len) = read_len(input, true)? else {
        return Ok(None);
    };
    if !(1..=HEADER_MAX).contains(&len) {
        return Err("upload_header_size");
    }
    let mut header = vec![0; len];
    input
        .read_exact(&mut header)
        .map_err(|_| "upload_input_truncated")?;
    let event = serde_json::from_slice(&header).map_err(|_| "upload_header_shape")?;
    let raw_len = read_len(input, false)?.ok_or("upload_input_truncated")?;
    if raw_len > RAW_MAX {
        return Err("upload_raw_size");
    }
    let mut raw = vec![0; raw_len];
    input
        .read_exact(&mut raw)
        .map_err(|_| "upload_input_truncated")?;
    Ok(Some((event, raw)))
}
fn write_frame(output: &mut impl Write, event: Outgoing<'_>) -> R<()> {
    let header = serde_json::to_vec(&event).map_err(|_| "upload_output_shape")?;
    if header.len() > HEADER_MAX {
        return Err("upload_output_size");
    }
    output
        .write_all(&(header.len() as u32).to_be_bytes())
        .and_then(|_| output.write_all(&header))
        .and_then(|_| output.write_all(&0u32.to_be_bytes()))
        .and_then(|_| output.flush())
        .map_err(|_| "upload_output_failed")
}
fn next_control(input: &mut impl Read) -> R<Incoming> {
    let (event, raw) = read_frame(input)?.ok_or("upload_input_closed")?;
    if !raw.is_empty() {
        return Err("unexpected_upload_bytes");
    }
    Ok(event)
}
#[derive(Clone)]
struct LocalIdentity {
    account: String,
    device: DeviceRecord,
    registration: AppRegistrationBinding,
}
async fn local_identity(client: &Client) -> R<LocalIdentity> {
    let (account, _) = client
        .identity()
        .await
        .map_err(|_| "upload_identity_unavailable")?;
    if !hex64(&account) {
        return Err("upload_identity_unavailable");
    }
    let registration = client
        .app_registration_binding()
        .await
        .map_err(|_| "upload_registration_unavailable")?
        .ok_or("upload_registration_unavailable")?;
    registration
        .validate_for(wire::APP)
        .map_err(|_| "upload_registration_unavailable")?;
    if registration.account_public_key != account {
        return Err("upload_registration_unavailable");
    }
    let mut current = client
        .devices()
        .await
        .map_err(|_| "upload_devices_unavailable")?
        .into_iter()
        .filter(|d| d.current && !d.revoked);
    let device = current.next().ok_or("upload_local_device_unavailable")?;
    if current.next().is_some() || !hex64(&device.id) {
        return Err("upload_local_device_unavailable");
    }
    Ok(LocalIdentity {
        account,
        device,
        registration,
    })
}
fn original_intent(intent: &PreparedIntent, local: &LocalIdentity, status_only: bool) -> R<()> {
    intent
        .registration
        .validate_for(wire::APP)
        .map_err(|_| "upload_registration_changed")?;
    if !intent.operation.is_valid()
        || !hex64(&intent.selection)
        || intent.account != local.account
        || intent.local_device != local.device.id
        || intent.registration.account_public_key != intent.account
        || intent.registration.app != local.registration.app
        || intent.registration.registration_revision != local.registration.registration_revision
        || (!status_only && intent.registration != local.registration)
    {
        return Err("upload_original_context_changed");
    }
    intent
        .offer
        .validate_selected_requester(
            &intent.account,
            &intent.local_device,
            &intent.offer.scope.device,
        )
        .map_err(|_| "upload_original_offer_changed")?;
    Ok(())
}
fn row_matches(intent: &PreparedIntent, row: &SessionRecord) -> bool {
    row.owner_app == wire::APP
        && row.protocol == upload::PROTOCOL
        && row.transport == SessionTransport::ReliableStream
        && matches!(&row.target,Target::Device{device_id} if device_id==&intent.offer.scope.device)
        && row.metadata.get(wire::OUTGOING_MARKER).map(String::as_str)
            == Some(wire::OUTGOING_MARKER_VALUE)
        && row.metadata.get("centeral.live_folder.export_id") == Some(&intent.offer.scope.export)
        && row.metadata.get("centeral.live_folder.export_revision")
            == Some(&intent.offer.scope.revision.to_string())
        && upload::UploadProfile::from_metadata(&row.metadata).ok()
            == Some(intent.offer.scope.profile)
}
async fn read_status(client: &Client, intent: &PreparedIntent) -> R<Option<SessionRecord>> {
    let row = client
        .session_operation(intent.operation.clone())
        .await
        .map_err(|_| "upload_original_status_unavailable")?;
    if row.as_ref().is_some_and(|r| !row_matches(intent, r)) {
        return Err("upload_original_status_changed");
    }
    Ok(row)
}
async fn status_only(client: &Client, input: &mut impl Read, output: &mut impl Write) -> R<()> {
    let Incoming::Status { intent } = next_control(input)? else {
        return Err("upload_status_expected");
    };
    let local = local_identity(client).await?;
    original_intent(&intent, &local, true)?;
    let status = read_status(client, &intent).await?;
    // None is unobserved, never permission to resend the original Open.
    write_frame(
        output,
        Outgoing::Status {
            operation: &intent.operation,
            status,
            provider_replaced: intent.registration.provider_instance
                != local.registration.provider_instance,
        },
    )
}
async fn selected_device(client: &Client, local: &LocalIdentity, id: &str) -> R<()> {
    if !hex64(id) || id == local.device.id {
        return Err("upload_device_unavailable");
    }
    let devices = client
        .devices()
        .await
        .map_err(|_| "upload_devices_unavailable")?;
    if devices
        .iter()
        .filter(|d| d.id == id && !d.current && !d.revoked)
        .count()
        != 1
    {
        return Err("upload_device_unavailable");
    }
    Ok(())
}
async fn unresolved(client: &Client, intent: &PreparedIntent, output: &mut impl Write) -> R<()> {
    let status = read_status(client, intent).await.ok().flatten();
    write_frame(
        output,
        Outgoing::Unresolved {
            operation: &intent.operation,
            status,
        },
    )
}
async fn wait_open(
    client: &Client,
    intent: &PreparedIntent,
    requested: &SessionRecord,
    mut cursor: u64,
) -> R<EventRecord> {
    let wait = async {
        loop {
            for event in client
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await
                .map_err(|_| "upload_open_unobserved")?
            {
                cursor = cursor.max(event.sequence);
                if let Event::SessionChanged(row) = &event.event {
                    if row.id != requested.id {
                        continue;
                    }
                    if !row_matches(intent, row) || row.created_at != requested.created_at {
                        return Err("upload_original_session_changed");
                    }
                    match row.status {
                        SessionStatus::Open => return Ok(event),
                        SessionStatus::Closed | SessionStatus::Rejected => {
                            return Err("upload_original_session_terminal");
                        }
                        _ => {}
                    }
                }
            }
        }
    };
    tokio::time::timeout(OPEN_DEADLINE, wait)
        .await
        .map_err(|_| "upload_open_unobserved")?
}

enum RunEnd {
    Done,
    /// Exact Closed response was already delivered with local_closed=false.
    /// Exit nonzero without appending another unsolicited response.
    ReportedFailure(&'static str),
}
enum TransferEnd {
    Eof,
    CloseEntered { response: R<()>, local_closed: bool },
}
async fn retained(
    client: Arc<Client>,
    input: &mut impl Read,
    output: &mut impl Write,
) -> R<RunEnd> {
    let Incoming::Discover { version, device_id } = next_control(input)? else {
        return Err("upload_discover_expected");
    };
    if version != VERSION {
        return Err("upload_wire_version");
    }
    let local = local_identity(&client).await?;
    selected_device(&client, &local, &device_id).await?;
    let offers = client
        .list_android_upload_only_offers(&device_id)
        .await
        .map_err(|_| "upload_discovery_unavailable")?;
    for item in &offers {
        item.offer
            .validate_selected_requester(&local.account, &local.device.id, &device_id)
            .map_err(|_| "upload_discovery_offer_changed")?;
    }
    write_frame(
        output,
        Outgoing::Offers {
            version: VERSION,
            device_id: &device_id,
            offers: &offers,
        },
    )?;
    let Incoming::Prepare { selection } = next_control(input)? else {
        return Err("upload_prepare_expected");
    };
    let chosen = offers
        .into_iter()
        .find(|o| o.selection == selection)
        .ok_or("upload_selection_unavailable")?;
    let intent = PreparedIntent {
        operation: SessionOperationId {
            namespace: hex::encode(rand::random::<[u8; 16]>()),
            sequence: 1,
        },
        account: local.account.clone(),
        local_device: local.device.id.clone(),
        registration: local.registration.clone(),
        selection: chosen.selection,
        offer: chosen.offer,
    };
    original_intent(&intent, &local, false)?;
    // No native effect until the independent local caller has durably recorded
    // this original operation and sends exactly its single Open command.
    write_frame(output, Outgoing::Prepared { intent: &intent })?;
    let Incoming::Open { operation } = next_control(input)? else {
        return Err("upload_open_expected");
    };
    if operation != intent.operation {
        return Err("upload_original_operation_changed");
    }
    let current = local_identity(&client).await?;
    original_intent(&intent, &current, false)?;
    selected_device(&client, &current, &device_id).await?;
    let cursor = client
        .poll_events(0, 512)
        .await
        .map_err(|_| "upload_events_unavailable")?
        .last()
        .map_or(0, |e| e.sequence);
    // Exactly one original dispatch. No automatic retry, even on timeout.
    let requested = match client
        .open_android_upload_only_selected(&intent.selection, operation.clone())
        .await
    {
        Ok(row) if row.status == SessionStatus::Requested && row_matches(&intent, &row) => row,
        _ => {
            unresolved(&client, &intent, output).await?;
            return Ok(RunEnd::Done);
        }
    };
    let opened = match wait_open(&client, &intent, &requested, cursor).await {
        Ok(event) => event,
        Err(_) => {
            unresolved(&client, &intent, output).await?;
            return Ok(RunEnd::Done);
        }
    };
    let Event::SessionChanged(session) = &opened.event else {
        return Err("upload_open_unobserved");
    };
    let peer = match client.session_peer(&session.id).await {
        Ok(peer) => peer,
        Err(_) => {
            unresolved(&client, &intent, output).await?;
            return Ok(RunEnd::Done);
        }
    };
    let context = upload::Context {
        registration: intent.registration.clone(),
        session: session.clone(),
        peer,
        export_id: intent.offer.scope.export.clone(),
        export_revision: intent.offer.scope.revision,
    };
    let mut requester = match upload::UploadRequester::adopt_own_account_from_pinned_client(
        client.clone(),
        context,
        opened,
        &intent.offer,
        &intent.local_device,
        operation,
    )
    .await
    {
        Ok(requester) => requester,
        Err(_) => {
            unresolved(&client, &intent, output).await?;
            return Ok(RunEnd::Done);
        }
    };
    // All errors after actual guarded adoption belong to this exact owner,
    // including binding construction and the first local output frame.
    let result = async {
        let guard = requester
            .original_own_account_context()
            .ok_or("upload_original_guard_missing")?;
        let binding = serde_json::to_string(&RequesterBinding {
            version: VERSION,
            operation: &intent.operation,
            offer: &intent.offer,
            guard,
        })
        .map_err(|_| "upload_binding_unavailable")?;
        let parent = intent.offer.root_handle.as_str();
        write_frame(
            output,
            Outgoing::Opened {
                binding: &binding,
                parent,
            },
        )?;
        transfer(&mut requester, input, output, &binding, parent).await
    }
    .await;
    match result {
        Ok(TransferEnd::CloseEntered {
            response,
            local_closed,
        }) => {
            // Close already entered exactly once. Even an output failure
            // cannot reenter it, and an already-reported failure must not
            // append a second frame.
            response.map_err(|_| "upload_original_close_output_unresolved")?;
            if local_closed {
                Ok(RunEnd::Done)
            } else {
                Ok(RunEnd::ReportedFailure("upload_original_close_unresolved"))
            }
        }
        Ok(TransferEnd::Eof) => {
            requester
                .close()
                .await
                .map_err(|_| "upload_original_close_unresolved")?;
            Ok(RunEnd::Done)
        }
        Err(error) => {
            requester
                .close()
                .await
                .map_err(|_| "upload_original_close_unresolved")?;
            Err(error)
        }
    }
}
#[derive(Default)]
struct RequestLineage {
    highest_attempted: u64,
    unresolved_without_operation: bool,
}
impl RequestLineage {
    fn can_continue(&self) -> bool {
        !self.unresolved_without_operation
    }
    fn check(&self, id: u64, next: u64) -> R<()> {
        if !self.can_continue() || id <= self.highest_attempted || id != next {
            return Err("upload_request_id_changed");
        }
        Ok(())
    }
    fn enter(&mut self, id: u64) {
        self.highest_attempted = id;
    }
    fn uncertainty(&mut self, operation: Option<u64>) {
        self.unresolved_without_operation = operation.is_none();
    }
}
fn original_recovery_allowed(command: &upload::Command, uncertain: Option<u64>) -> bool {
    match uncertain {
        None => true,
        Some(original) => {
            matches!(command, upload::Command::Get { operation } | upload::Command::Cancel { operation } if *operation == original)
        }
    }
}
async fn transfer(
    requester: &mut upload::UploadRequester,
    input: &mut impl Read,
    output: &mut impl Write,
    binding: &str,
    parent: &str,
) -> R<TransferEnd> {
    let mut lineage = RequestLineage::default();
    loop {
        let Some((event, raw)) = read_frame(input)? else {
            return Ok(TransferEnd::Eof);
        };
        match event {
            Incoming::Next {} if raw.is_empty() && lineage.can_continue() => {
                let request_id = requester
                    .next_request_id()
                    .map_err(|_| "upload_request_id_exhausted")?;
                write_frame(output, Outgoing::Next { request_id })?;
            }
            Incoming::Request {
                request_id,
                command: metadata,
            } => {
                lineage.check(
                    request_id,
                    requester
                        .next_request_id()
                        .map_err(|_| "upload_request_id_exhausted")?,
                )?;
                let cmd = command(&metadata, raw, *requester.profile())?;
                if !original_recovery_allowed(&cmd, requester.uncertain_operation()) {
                    return Err("upload_original_effect_unresolved");
                }
                // The local pipe sequence is one-use even if SDK validation or
                // transport returns before advancing its counter.
                lineage.enter(request_id);
                match requester.request(cmd, WORK_DEADLINE).await {
                    Ok(response) if response.id == request_id => {
                        let reply = serde_json::to_string(&response.reply)
                            .map_err(|_| "upload_reply_shape")?;
                        write_frame(
                            output,
                            Outgoing::Reply {
                                request_id,
                                binding,
                                parent,
                                reply: &reply,
                            },
                        )?;
                    }
                    _ => {
                        let operation = requester.uncertain_operation();
                        // No exact operation means no safe recovery command.
                        // Only local Close/EOF may follow this uncertainty.
                        lineage.uncertainty(operation);
                        write_frame(
                            output,
                            Outgoing::Uncertain {
                                request_id,
                                binding,
                                parent,
                                operation,
                            },
                        )?;
                    }
                }
            }
            Incoming::Close {} if raw.is_empty() => {
                let uncertain =
                    !lineage.can_continue() || requester.uncertain_operation().is_some();
                let local_closed = requester.close().await.is_ok();
                // This is local session closure only, not a remote broker join receipt.
                // Even a failed pipe write after Close must not repeat it.
                let response = write_frame(
                    output,
                    Outgoing::Closed {
                        binding,
                        parent,
                        local_closed,
                        recovery_required: uncertain || !local_closed,
                    },
                );
                return Ok(TransferEnd::CloseEntered {
                    response,
                    local_closed,
                });
            }
            _ => return Err("upload_transfer_command_expected"),
        }
    }
}
pub(super) async fn run(status: bool) -> R<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let result = async {
        // No register_app: mutating replicated registration would invalidate
        // the selected host's exact approved owner. Require existing binding.
        let client = Arc::new(
            Client::connect(wire::APP)
                .await
                .map_err(|_| "upload_provider_unavailable")?
                .pin_provider_generation()
                .await
                .map_err(|_| "upload_provider_unavailable")?,
        );
        if status {
            status_only(&client, &mut input, &mut output)
                .await
                .map(|_| RunEnd::Done)
        } else {
            retained(client, &mut input, &mut output).await
        }
    }
    .await;
    match result {
        Ok(RunEnd::Done) => Ok(()),
        Ok(RunEnd::ReportedFailure(code)) => Err(code),
        Err(code) => {
            let _ = write_frame(&mut output, Outgoing::Error { code });
            Err(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(header: &[u8], raw: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        result.extend_from_slice(&(header.len() as u32).to_be_bytes());
        result.extend_from_slice(header);
        result.extend_from_slice(&(raw.len() as u32).to_be_bytes());
        result.extend_from_slice(raw);
        result
    }
    #[test]
    fn strict_framing_rejects_duplicate_unknown_trailing_and_oversize() {
        let input = frame(br#"{"kind":"next"}"#, &[]);
        assert!(
            matches!(read_frame(&mut input.as_slice()).unwrap(),Some((Incoming::Next {},raw)) if raw.is_empty())
        );
        for (case, header) in [
            (
                "unknown Next field",
                br#"{"kind":"next","extra":1}"#.as_slice(),
            ),
            (
                "unknown Close field",
                br#"{"kind":"close","extra":1}"#.as_slice(),
            ),
            (
                "duplicate request ID",
                br#"{"kind":"request","request_id":1,"request_id":2,"command":"{}"}"#.as_slice(),
            ),
            (
                "trailing JSON",
                br#"{"kind":"next"} {"kind":"close"}"#.as_slice(),
            ),
        ] {
            assert!(
                read_frame(&mut frame(header, &[]).as_slice()).is_err(),
                "{case}"
            );
        }
        assert!(read_frame(&mut ((HEADER_MAX + 1) as u32).to_be_bytes().as_slice()).is_err());
        let mut input = frame(br#"{"kind":"next"}"#, &[]);
        input.pop();
        assert!(read_frame(&mut input.as_slice()).is_err());
    }
    #[test]
    fn an_attempted_request_id_never_replays_even_if_sdk_counter_did_not_advance() {
        let mut lineage = RequestLineage::default();
        assert!(lineage.check(1, 1).is_ok());
        lineage.enter(1);
        assert!(lineage.check(1, 1).is_err());
        assert!(lineage.check(1, 2).is_err());
        lineage.uncertainty(Some(1));
        assert!(lineage.check(2, 2).is_ok());
        lineage.enter(2);
        lineage.uncertainty(None);
        assert!(!lineage.can_continue());
        assert!(lineage.check(3, 3).is_err());
    }

    #[test]
    fn known_uncertainty_allows_only_exact_original_get_cancel() {
        use upload::Command::*;
        assert!(original_recovery_allowed(&Get { operation: 7 }, Some(7)));
        assert!(original_recovery_allowed(&Cancel { operation: 7 }, Some(7)));
        for command in [
            Get { operation: 8 },
            Cancel { operation: 6 },
            Commit { operation: 7 },
            Chunk {
                operation: 7,
                offset: 0,
                bytes: vec![1],
            },
            Capabilities,
        ] {
            assert!(!original_recovery_allowed(&command, Some(7)));
        }
        assert!(original_recovery_allowed(&Capabilities, None));
    }

    fn owned_intent() -> (PreparedIntent, LocalIdentity) {
        use centeral_sdk::protocol::AppRecord;
        let registration = AppRegistrationBinding {
            account_public_key: "a".repeat(64),
            provider_instance: "1".repeat(32),
            app: AppRecord {
                id: wire::APP.into(),
                display_name: "Owned fixture".into(),
                protocols: vec![upload::PROTOCOL.into()],
            },
            registration_revision: "owned-revision".into(),
        };
        let local = LocalIdentity {
            account: "a".repeat(64),
            device: DeviceRecord {
                id: "b".repeat(64),
                name: "Owned fixture".into(),
                platform: "linux".into(),
                added_at: 1,
                last_seen_at: 2,
                current: true,
                revoked: false,
            },
            registration: registration.clone(),
        };
        let intent = PreparedIntent {
            operation: SessionOperationId {
                namespace: "4".repeat(32),
                sequence: 1,
            },
            account: local.account.clone(),
            local_device: local.device.id.clone(),
            registration,
            selection: "5".repeat(64),
            offer: wire::Offer {
                version: wire::DISCOVERY_VERSION,
                protocol: upload::PROTOCOL.into(),
                new_file_only: true,
                root_handle: centeral_sdk::live_folder::ROOT_HANDLE.into(),
                root_identity: "f".repeat(64),
                scope: wire::ReviewRequest {
                    account: "a".repeat(64),
                    device: "d".repeat(64),
                    peer_account: "a".repeat(64),
                    peer_device: "b".repeat(64),
                    app: wire::APP.into(),
                    resource: format!("account-only-v1:android-upload:{}", "9".repeat(64)),
                    public_key: "e".repeat(64),
                    export: "owned-root".into(),
                    revision: 1,
                    profile: upload::UploadProfile::streaming_with_chunk_bytes(32768).unwrap(),
                },
            },
        };
        (intent, local)
    }
    #[test]
    fn old_provider_is_status_only_never_original_open_and_scope_cannot_change() {
        let (intent, mut local) = owned_intent();
        assert!(original_intent(&intent, &local, false).is_ok());
        local.registration.provider_instance = "2".repeat(32);
        assert!(original_intent(&intent, &local, true).is_ok());
        assert!(original_intent(&intent, &local, false).is_err());
        local.registration.registration_revision = "changed-revision".into();
        assert!(original_intent(&intent, &local, true).is_err());
        let (_, mut local) = owned_intent();
        local.device.id = "c".repeat(64);
        assert!(original_intent(&intent, &local, true).is_err());
    }
    #[test]
    fn status_row_must_be_exact_typed_original_selected_peer_profile_revision() {
        let (intent, _) = owned_intent();
        let mut metadata = std::collections::BTreeMap::from([
            (
                wire::OUTGOING_MARKER.into(),
                wire::OUTGOING_MARKER_VALUE.into(),
            ),
            (
                "centeral.live_folder.export_id".into(),
                intent.offer.scope.export.clone(),
            ),
            (
                "centeral.live_folder.export_revision".into(),
                intent.offer.scope.revision.to_string(),
            ),
        ]);
        intent
            .offer
            .scope
            .profile
            .bind_metadata(&mut metadata)
            .unwrap();
        let mut row = SessionRecord {
            id: "owned-session".into(),
            owner_app: wire::APP.into(),
            target: Target::Device {
                device_id: intent.offer.scope.device.clone(),
            },
            protocol: upload::PROTOCOL.into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Closed,
            metadata,
            created_at: 1,
        };
        assert!(row_matches(&intent, &row));
        row.metadata
            .insert(wire::OUTGOING_MARKER.into(), "invalid".into());
        assert!(!row_matches(&intent, &row));
        row.metadata.insert(
            wire::OUTGOING_MARKER.into(),
            wire::OUTGOING_MARKER_VALUE.into(),
        );
        row.target = Target::Device {
            device_id: "c".repeat(64),
        };
        assert!(!row_matches(&intent, &row));
        row.target = Target::Device {
            device_id: intent.offer.scope.device.clone(),
        };
        row.metadata
            .insert("centeral.live_folder.export_revision".into(), "2".into());
        assert!(!row_matches(&intent, &row));
    }

    #[test]
    fn strict_raw_chunk_and_profile_bounds() {
        let profile = upload::UploadProfile::streaming_with_chunk_bytes(32768).unwrap();
        assert!(
            matches!(command(r#"{"kind":"chunk","operation":1,"offset":0,"length":3}"#,vec![1,2,3],profile),
            Ok(upload::Command::Chunk{operation:1,offset:0,bytes}) if bytes==[1,2,3])
        );
        for metadata in [
            r#"{"kind":"chunk","operation":1,"offset":0,"length":2}"#,
            r#"{"kind":"chunk","operation":1,"offset":0,"length":3,"bytes":[1,2,3]}"#,
            r#"{"kind":"chunk","operation":1,"operation":2,"offset":0,"length":3}"#,
            r#"{"kind":"capabilities"}"#,
        ] {
            assert!(command(metadata, vec![1, 2, 3], profile).is_err());
        }
        assert!(
            command(
                r#"{"kind":"chunk","operation":1,"offset":0,"length":32769}"#,
                vec![0; 32769],
                profile
            )
            .is_err()
        );
        assert!(command(r#"{"kind":"capabilities"}"#, Vec::new(), profile).is_ok());
        assert!(command(r#"{"kind":"capabilities","extra":1}"#, Vec::new(), profile).is_err());
    }
}
