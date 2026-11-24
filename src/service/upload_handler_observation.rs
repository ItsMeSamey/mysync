//! Instance-owned, test-only observation of the actual requester Handler.
//! No SDK dependency hooks, global subscriber, scheduling changes or authority.
use super::{CenteralService, Event, Request, Response};
use centeral_sdk::live_folder_upload as upload;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::Write,
    sync::{Arc, Mutex},
    time::Instant,
};

const MAX_CALLS: usize = 4096;
const MAX_EVENT_METADATA: usize = 4096;
const MAX_EVENTS_PER_CALL: usize = 64;
const EXPECTED_BYTES: u64 = 16777217;

#[derive(Clone, PartialEq, Eq, Serialize)]
struct Chunk {
    session_sha256: String,
    operation: u64,
    request: u64,
    offset: u64,
    bytes: u64,
}
#[derive(Clone, Serialize)]
struct Input {
    kind: &'static str,
    session_sha256: Option<String>,
    chunk: Option<Chunk>,
    after_sequence: Option<u64>,
    limit: Option<u32>,
    timeout_ms: Option<u64>,
    unclassified_request_discriminant: Option<String>,
}
fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn ns(start: Instant, end: Instant) -> Option<u64> {
    u64::try_from(end.checked_duration_since(start)?.as_nanos()).ok()
}
impl Input {
    fn of(request: &Request) -> Self {
        let mut value = Self {
            kind: "other",
            session_sha256: None,
            chunk: None,
            after_sequence: None,
            limit: None,
            timeout_ms: None,
            unclassified_request_discriminant: None,
        };
        match request {
            Request::GetAppRegistrationBinding => value.kind = "binding",
            Request::GetSessionPeer { session_id } => {
                value.kind = "peer";
                value.session_sha256 = Some(hash(session_id.as_bytes()));
            }
            Request::SessionWrite {
                session_id,
                payload,
            } => {
                value.kind = "session_write_other";
                let session = hash(session_id.as_bytes());
                value.session_sha256 = Some(session.clone());
                // Read only the fixed binary header, never clone/hash the chunk body.
                if payload.len() > 33
                    && payload.len() <= upload::MAX_FRAME_BYTES
                    && payload.get(..4) == Some(b"CLU2")
                    && payload[8] == 1
                    && u32::from_be_bytes(payload[4..8].try_into().expect("bounded header"))
                        as usize
                        == payload.len() - 8
                {
                    let request =
                        u64::from_be_bytes(payload[9..17].try_into().expect("bounded header"));
                    let operation =
                        u64::from_be_bytes(payload[17..25].try_into().expect("bounded header"));
                    let offset =
                        u64::from_be_bytes(payload[25..33].try_into().expect("bounded header"));
                    let bytes = (payload.len() - 33) as u64;
                    if operation > 0 && request > operation && offset.checked_add(bytes).is_some() {
                        value.kind = "chunk";
                        value.chunk = Some(Chunk {
                            session_sha256: session,
                            operation,
                            request,
                            offset,
                            bytes,
                        });
                    }
                }
            }
            Request::WaitEvents {
                after_sequence,
                limit,
                timeout_ms,
            } => {
                value.kind = "wait";
                value.after_sequence = Some(*after_sequence);
                value.limit = Some(*limit);
                value.timeout_ms = Some(*timeout_ms);
            }
            _ => {}
        }
        if value.kind == "other" {
            // Enum discriminant only: never Debug-format the request or its data.
            value.unclassified_request_discriminant =
                Some(format!("{:?}", std::mem::discriminant(request)));
        }
        value
    }
}

struct HashWriter {
    digest: Sha256,
    bytes: usize,
}
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let size = self
            .bytes
            .checked_add(bytes.len())
            .ok_or_else(|| std::io::Error::other("metadata bound"))?;
        if size > upload::MAX_FRAME_BYTES {
            return Err(std::io::Error::other("metadata bound"));
        }
        self.digest.update(bytes);
        self.bytes = size;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn proof(value: &impl Serialize) -> Option<String> {
    let mut writer = HashWriter {
        digest: Sha256::new(),
        bytes: 0,
    };
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(hex::encode(writer.digest.finalize()))
}
#[derive(Clone, Serialize)]
struct Reply {
    id: u64,
    operation: u64,
    bytes: u64,
    phase: upload::Phase,
    intent_sha256: String,
    content_sha256: String,
}
#[derive(Clone, Serialize)]
struct EventMetadata {
    sequence: u64,
    kind: &'static str,
    session_sha256: Option<String>,
    frame_bytes: Option<usize>,
    reply: Option<Reply>,
    error: Option<&'static str>,
}
impl EventMetadata {
    fn of(event: &centeral_sdk::protocol::EventRecord) -> Self {
        let mut value = Self {
            sequence: event.sequence,
            kind: "other",
            session_sha256: None,
            frame_bytes: None,
            reply: None,
            error: None,
        };
        match &event.event {
            Event::SessionChanged(session) => {
                value.kind = "session_changed";
                value.session_sha256 = Some(hash(session.id.as_bytes()));
            }
            Event::SessionData {
                session_id,
                payload,
            } => {
                value.kind = "session_data";
                value.session_sha256 = Some(hash(session_id.as_bytes()));
                value.frame_bytes = Some(payload.len());
                // This diagnostic requires one exact complete CUP2 reply frame.
                // Fragmented/multiple/unrecognized frames are explicit ambiguity,
                // never guessed from time or retained as raw response bytes.
                let reply = (|| {
                    if payload.len() <= 8
                        || payload.len() > upload::MAX_FRAME_BYTES
                        || payload.get(..4) != Some(b"CUP2")
                        || u32::from_be_bytes(payload[4..8].try_into().ok()?) as usize
                            != payload.len() - 8
                    {
                        return None;
                    }
                    let decoded: upload::Response = serde_json::from_slice(&payload[8..]).ok()?;
                    let upload::Reply::State { receipt } = decoded.reply else {
                        return None;
                    };
                    receipt
                        .validate_for(&upload::UploadProfile::large_chunks())
                        .ok()?;
                    if decoded.id == 0 {
                        return None;
                    }
                    Some(Reply {
                        id: decoded.id,
                        operation: receipt.operation,
                        bytes: receipt.bytes,
                        phase: receipt.phase,
                        intent_sha256: proof(&receipt.intent)?,
                        content_sha256: receipt.sha256,
                    })
                })();
                if reply.is_none() {
                    value.error = Some("not_one_valid_state_frame");
                }
                value.reply = reply;
            }
            _ => {}
        }
        value
    }
}
#[derive(Clone, Serialize)]
struct Output {
    kind: &'static str,
    proof_sha256: Option<String>,
    session_sha256: Option<String>,
    error_code: Option<String>,
    event_count: usize,
    events: Vec<EventMetadata>,
    truncated: bool,
}
impl Output {
    fn of(response: &Response) -> Self {
        let mut value = Self {
            kind: "unexpected_response",
            proof_sha256: None,
            session_sha256: None,
            error_code: None,
            event_count: 0,
            events: Vec::new(),
            truncated: false,
        };
        match response {
            Response::AppRegistrationBinding(Some(binding)) => {
                value.kind = "binding";
                value.proof_sha256 = proof(binding);
            }
            Response::AppRegistrationBinding(None) => value.kind = "binding_absent",
            Response::SessionPeer(peer) => {
                value.kind = "peer";
                value.proof_sha256 = proof(peer);
                value.session_sha256 = Some(hash(peer.session_id.as_bytes()));
            }
            Response::Applied => value.kind = "applied",
            Response::Events(events) => {
                value.kind = "events";
                value.event_count = events.len();
                value.truncated = events.len() > MAX_EVENTS_PER_CALL;
                value.events = events
                    .iter()
                    .take(MAX_EVENTS_PER_CALL)
                    .map(EventMetadata::of)
                    .collect();
            }
            Response::Error { code, .. } => {
                value.kind = "error";
                value.error_code = Some(
                    if code.len() <= 64
                        && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        code.clone()
                    } else {
                        "redacted_error_code".into()
                    },
                );
            }
            _ => {}
        }
        value
    }
}
#[derive(Clone, Serialize)]
struct Call {
    ordinal: u64,
    finish_ordinal: Option<u64>,
    start_ns: Option<u64>,
    elapsed_ns: Option<u64>,
    overlap: bool,
    completion: &'static str,
    input: Input,
    output: Option<Output>,
}
struct State {
    app: String,
    origin: Instant,
    order: u64,
    rows: Vec<Call>,
    active: BTreeSet<usize>,
    metadata_events: usize,
    overflow: bool,
}
impl State {
    fn order(&mut self) -> Option<u64> {
        match self.order.checked_add(1) {
            Some(next) => {
                self.order = next;
                Some(next)
            }
            None => {
                self.overflow = true;
                None
            }
        }
    }
}
#[derive(Default)]
pub(super) struct Recorder(Mutex<Option<State>>);
pub(crate) struct Capture(Arc<Recorder>);
pub(super) struct Guard {
    capture: Option<(Arc<Recorder>, usize)>,
    started: Instant,
}
impl Recorder {
    fn arm(self: &Arc<Self>, app: &str) -> Result<Capture, String> {
        let mut state = self.0.lock().map_err(|_| "handler recorder poisoned")?;
        if state.is_some() {
            return Err("original handler recorder already armed".into());
        }
        *state = Some(State {
            app: app.into(),
            origin: Instant::now(),
            order: 0,
            rows: Vec::new(),
            active: BTreeSet::new(),
            metadata_events: 0,
            overflow: false,
        });
        Ok(Capture(self.clone()))
    }
    pub(super) fn enter(self: &Arc<Self>, app: &str, request: &Request) -> Guard {
        // Timestamp before classification or the recorder mutex. No guard is
        // held across the real Handler's await or any response processing.
        let started = Instant::now();
        let mut guard = Guard {
            capture: None,
            started,
        };
        let Ok(mut slot) = self.0.lock() else {
            return guard;
        };
        let Some(state) = slot.as_mut().filter(|state| state.app == app) else {
            return guard;
        };
        if state.rows.len() == MAX_CALLS {
            state.overflow = true;
            return guard;
        }
        let Some(ordinal) = state.order() else {
            return guard;
        };
        let input = Input::of(request);
        let overlap = !state.active.is_empty();
        for index in &state.active {
            state.rows[*index].overlap = true;
        }
        let index = state.rows.len();
        state.rows.push(Call {
            ordinal,
            finish_ordinal: None,
            start_ns: ns(state.origin, started),
            elapsed_ns: None,
            overlap,
            completion: "pending",
            input,
            output: None,
        });
        state.active.insert(index);
        guard.capture = Some((self.clone(), index));
        guard
    }
}
impl Guard {
    pub(super) fn finish(mut self, response: Response) -> Response {
        let ended = Instant::now();
        let output = self.capture.as_ref().map(|_| Output::of(&response));
        self.record(ended, output);
        response
    }
    fn record(&mut self, ended: Instant, mut output: Option<Output>) {
        let Some((recorder, index)) = self.capture.take() else {
            return;
        };
        let Ok(mut slot) = recorder.0.lock() else {
            return;
        };
        let Some(state) = slot.as_mut() else {
            return;
        };
        let finish = state.order();
        if let Some(value) = &mut output {
            if state
                .metadata_events
                .checked_add(value.events.len())
                .is_none_or(|size| size > MAX_EVENT_METADATA)
            {
                state.overflow = true;
                value.truncated = true;
                value.events.clear();
            } else {
                state.metadata_events += value.events.len();
            }
        }
        let row = &mut state.rows[index];
        row.finish_ordinal = finish;
        row.elapsed_ns = ns(self.started, ended);
        row.completion = if output.is_some() {
            "returned"
        } else if row.input.kind == "other" {
            "unclassified_completion_or_drop"
        } else {
            "drop_without_observed_result"
        };
        row.output = output;
        state.active.remove(&index);
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.record(Instant::now(), None);
    }
}
impl CenteralService {
    pub(crate) fn observe_upload_handlers(&self, app: &str) -> Result<Capture, String> {
        self.upload_handler_observation.arm(app)
    }
}

fn sum(values: impl IntoIterator<Item = u64>) -> Option<u64> {
    values.into_iter().try_fold(0u64, u64::checked_add)
}
fn completed(row: &Call, kind: &str) -> bool {
    row.completion == "returned"
        && !row.overlap
        && row.elapsed_ns.is_some()
        && row.start_ns.is_some()
        && row.finish_ordinal.is_some()
        && row
            .output
            .as_ref()
            .is_some_and(|output| output.kind == kind && !output.truncated)
}
impl Capture {
    pub(crate) fn report(
        &self,
        expected: Option<(&str, &upload::Receipt)>,
        sdk: Option<&Value>,
        integrity: bool,
    ) -> Value {
        let (rows, active, overflow) = {
            let Ok(slot) = self.0.0.lock() else {
                return json!({"valid":false,"recorder_lock_poisoned":true});
            };
            let Some(state) = slot.as_ref() else {
                return json!({"valid":false,"not_armed":true});
            };
            (state.rows.clone(), state.active.len(), state.overflow)
        };
        correlate(&rows, active, overflow, expected, sdk, integrity)
    }
}
fn correlate(
    rows: &[Call],
    active: usize,
    overflow: bool,
    expected: Option<(&str, &upload::Receipt)>,
    sdk: Option<&Value>,
    integrity: bool,
) -> Value {
    let expected = expected.filter(|(_, receipt)| {
        receipt.phase == upload::Phase::Committed
            && receipt.bytes == EXPECTED_BYTES
            && receipt
                .validate_for(&upload::UploadProfile::large_chunks())
                .is_ok()
    });
    let session = expected.map(|(session, _)| hash(session.as_bytes()));
    let expected_intent = expected.and_then(|(_, receipt)| proof(&receipt.intent));
    let sdk_rows = sdk
        .and_then(|value| value.get("rows"))
        .and_then(Value::as_array);
    let mut groups = Vec::new();
    let mut used = BTreeSet::new();
    let mut used_sdk_rows = BTreeSet::new();
    let mut totals = [Some(0u64); 8];
    let mut valid_groups = 0usize;
    let mut final_ack = false;
    for (index, call) in rows.iter().enumerate() {
        let Some(chunk) = &call.input.chunk else {
            continue;
        };
        let mut reasons = Vec::new();
        let mut members = Vec::new();
        let mut durations = None;
        let mut ack_verified = false;
        let mut final_ack_verified = false;
        let mut next = index + 1;
        while rows.get(next).is_some_and(|row| row.input.kind == "wait") {
            next += 1;
        }
        if index < 2 || next == index + 1 || next + 1 >= rows.len() {
            reasons.push("missing_before_wait_or_after_calls");
        } else {
            let before = &rows[index - 2];
            let peer_before = &rows[index - 1];
            let after = &rows[next];
            let peer_after = &rows[next + 1];
            members.extend(index - 2..=next + 1);
            if before.input.kind != "binding"
                || peer_before.input.kind != "peer"
                || after.input.kind != "binding"
                || peer_after.input.kind != "peer"
            {
                reasons.push("interleaved_or_unexpected_call");
            }
            if !completed(before, "binding")
                || !completed(peer_before, "peer")
                || !completed(call, "applied")
                || !completed(after, "binding")
                || !completed(peer_after, "peer")
                || rows[index + 1..next]
                    .iter()
                    .any(|row| !completed(row, "events"))
            {
                reasons.push("overlap_missing_error_or_unclassified_result");
            }
            if members.windows(2).any(|pair| {
                rows[pair[0]]
                    .finish_ordinal
                    .is_none_or(|end| end >= rows[pair[1]].ordinal)
            }) {
                reasons.push("nonadjacent_completion_order");
            }
            let binding_matches = before
                .output
                .as_ref()
                .and_then(|out| out.proof_sha256.as_ref())
                .zip(
                    after
                        .output
                        .as_ref()
                        .and_then(|out| out.proof_sha256.as_ref()),
                )
                .is_some_and(|(a, b)| a == b);
            let peer_matches = peer_before
                .output
                .as_ref()
                .zip(peer_after.output.as_ref())
                .is_some_and(|(a, b)| {
                    a.proof_sha256.is_some()
                        && a.proof_sha256 == b.proof_sha256
                        && a.session_sha256.as_ref() == Some(&chunk.session_sha256)
                        && b.session_sha256.as_ref() == Some(&chunk.session_sha256)
                });
            if !binding_matches
                || !peer_matches
                || peer_before.input.session_sha256.as_ref() != Some(&chunk.session_sha256)
                || peer_after.input.session_sha256.as_ref() != Some(&chunk.session_sha256)
            {
                reasons.push("binding_or_peer_proof_changed_or_missing");
            }
            let mut ack_count = 0usize;
            let mut cursor = rows[index + 1].input.after_sequence;
            for wait in &rows[index + 1..next] {
                if ack_count != 0 {
                    reasons.push("wait_after_matching_reply_is_ambiguous");
                }
                if wait.input.after_sequence != cursor
                    || wait.input.limit != Some(64)
                    || wait.input.timeout_ms != Some(1000)
                {
                    reasons.push("wait_cursor_or_arguments_unmatched");
                    break;
                }
                let Some(output) = &wait.output else {
                    continue;
                };
                for event in &output.events {
                    if cursor.is_none_or(|previous| event.sequence <= previous) {
                        reasons.push("event_sequence_not_increasing");
                    }
                    cursor = Some(event.sequence);
                    if event.kind == "session_changed"
                        && event.session_sha256.as_ref() == Some(&chunk.session_sha256)
                    {
                        reasons.push("original_session_event_in_chunk_wait");
                    }
                    if event.kind != "session_data" {
                        continue;
                    }
                    if event.session_sha256.as_ref() != Some(&chunk.session_sha256) {
                        reasons.push("unmatched_session_data");
                        continue;
                    }
                    let Some(reply) = &event.reply else {
                        reasons.push("ambiguous_or_invalid_reply_frame");
                        continue;
                    };
                    ack_count += 1;
                    let matches = reply.id == chunk.request
                        && reply.operation == chunk.operation
                        && chunk.offset.checked_add(chunk.bytes) == Some(reply.bytes)
                        && reply.phase == upload::Phase::Receiving
                        && Some(&reply.intent_sha256) == expected_intent.as_ref();
                    if !matches {
                        reasons.push("chunk_receipt_not_exact");
                    }
                    ack_verified |= matches;
                    if matches && reply.bytes == EXPECTED_BYTES {
                        final_ack_verified = expected
                            .is_some_and(|(_, receipt)| reply.content_sha256 == receipt.sha256);
                        if !final_ack_verified {
                            reasons.push("final_chunk_digest_not_verified");
                        }
                    }
                }
            }
            if ack_count != 1 || !ack_verified {
                reasons.push("missing_or_multiple_chunk_ack");
            }
            durations = before
                .elapsed_ns
                .zip(peer_before.elapsed_ns)
                .zip(call.elapsed_ns)
                .zip(
                    rows[index + 1..next]
                        .iter()
                        .try_fold(0u64, |total, row| total.checked_add(row.elapsed_ns?)),
                )
                .zip(after.elapsed_ns)
                .zip(peer_after.elapsed_ns)
                .map(|(((((a, b), c), d), e), f)| [a, b, c, d, e, f]);
        }
        let mut reused = false;
        for member in &members {
            if !used.insert(*member) {
                reused = true;
            }
        }
        if reused {
            reasons.push("call_reused_by_multiple_chunks");
        }
        let matches: Vec<_> = sdk_rows
            .into_iter()
            .flatten()
            .enumerate()
            .filter(|(_, row)| {
                row["session_sha256"].as_str() == Some(chunk.session_sha256.as_str())
                    && row["operation"].as_u64() == Some(chunk.operation)
                    && row["request"].as_u64() == Some(chunk.request)
                    && row["offset"].as_u64() == Some(chunk.offset)
                    && row["bytes"].as_u64() == Some(chunk.bytes)
            })
            .collect();
        let sdk_row_index = if matches.len() == 1 {
            Some(matches[0].0)
        } else {
            None
        };
        if sdk_row_index.is_some_and(|index| !used_sdk_rows.insert(index)) {
            reasons.push("sdk_row_reused_by_multiple_handler_groups");
        }
        let sdk_ns = if matches.len() == 1
            && matches[0].1["bound_to_verified_receipt"] == true
            && matches[0].1["sdk"]["ok"] == true
            && matches[0].1["sdk"]["finished"] == true
        {
            matches[0].1["sdk"]["elapsed_ns"].as_u64()
        } else {
            None
        };
        let handler_ns = durations.and_then(sum);
        let residual = sdk_ns
            .zip(handler_ns)
            .and_then(|(sdk, handler)| sdk.checked_sub(handler));
        if residual.is_none() {
            reasons.push("sdk_key_duration_missing_or_handler_sum_exceeds_sdk");
        }
        if session.as_ref() != Some(&chunk.session_sha256)
            || expected.is_none_or(|(_, receipt)| receipt.operation != chunk.operation)
        {
            reasons.push("not_bound_to_final_verified_operation");
        }
        reasons.sort_unstable();
        reasons.dedup();
        let valid = reasons.is_empty();
        if valid {
            valid_groups += 1;
            final_ack |= final_ack_verified;
            if let (Some(d), Some(sdk_ns), Some(residual)) = (durations, sdk_ns, residual) {
                for (total, value) in totals
                    .iter_mut()
                    .zip(d.into_iter().chain([sdk_ns, residual]))
                {
                    *total = total.and_then(|previous| previous.checked_add(value));
                }
            }
        }
        groups.push(json!({"chunk":chunk,"valid":valid,"reasons":reasons,
            "call_ordinals":members.iter().map(|i| rows[*i].ordinal).collect::<Vec<_>>(),
            "sdk_row_index":sdk_row_index,
            "handler_components_ns":durations,"handler_total_ns":handler_ns,"sdk_ns":sdk_ns,
            "sdk_outside_handler_ns":residual,"chunk_ack_verified":ack_verified,
            "final_chunk_ack_digest_verified":final_ack_verified}));
    }
    let aggregate_overflow = totals.iter().any(Option::is_none);
    let sdk_coverage_complete =
        sdk_rows.is_some_and(|rows| rows.len() == 257 && used_sdk_rows.len() == rows.len());
    let unmatched_sdk_rows: Vec<_> = sdk_rows
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(index, _)| !used_sdk_rows.contains(index))
        .map(|(index, _)| index)
        .collect();
    let valid = integrity
        && expected.is_some()
        && sdk.is_some_and(|value| value["valid"] == true)
        && valid_groups == 257
        && groups.len() == 257
        && sdk_coverage_complete
        && final_ack
        && active == 0
        && !overflow
        && !aggregate_overflow;
    json!({"valid":valid,"integrity_verified":integrity,"verified_commit_bound":expected.is_some(),
        "final_chunk_ack_digest_verified":final_ack,"matched_chunks":valid_groups,
        "handler_component_order":["binding_before","peer_before","session_write","wait_events_sum","binding_after","peer_after"],
        "matched_component_sums_ns":&totals[..6],"matched_sdk_ns":totals[6],"matched_sdk_outside_handler_ns":totals[7],
        "aggregate_overflow":aggregate_overflow,"recorder_overflow":overflow,"active_calls_at_snapshot":active,
        "sdk_coverage_complete":sdk_coverage_complete,"consumed_sdk_rows":used_sdk_rows.len(),
        "unmatched_sdk_row_indices":unmatched_sdk_rows,
        "maximum_calls":MAX_CALLS,"maximum_event_metadata":MAX_EVENT_METADATA,
        "raw_calls":rows,"groups":groups,"unassigned_call_ordinals":rows.iter().enumerate()
            .filter(|(index, _)| !used.contains(index)).map(|(_, row)| row.ordinal).collect::<Vec<_>>(),
        "unit":"nanoseconds; one requester process monotonic clock",
        "scope":"Instance-owned requester Service Handler only; desktop app ID is workflow scope, not hostile-app isolation. Raw calls outside groups are unassigned; overlap/interruption never inferred away.",
        "timing":"Start precedes safe input classification/recorder locking; end precedes output hashing/recorder locking. Handler excludes Client connect/serialization and Server framing. WaitEvents includes actual waiting, not RTT. SDK remainder includes framing, transport, scheduling and instrumentation; receiver process/Store durations overlap waiting and must not be added or subtracted again.",
        "limitations":"Complete single CUP2 State frame required for each ACK; fragmented/multiple/unrecognized frames invalidate attribution without retaining payload. Returned results are distinct from drop_without_observed_result; Other completion/drop is explicitly unclassified. No performance threshold or causality inference."})
}

// Called by the existing collector unit test. These are synthetic correlation
// inputs, not measured Handler durations, real peer authority or file integrity.
pub(crate) fn verify_correlation_cases() {
    use centeral_sdk::{
        app_unregister::AppRegistrationBinding,
        protocol::{AppRecord, EventRecord, SessionPeerRecord},
    };
    const APP: &str = "owned.handler-test";
    const SESSION: &str = "owned-handler-session";
    let recorder = Arc::new(Recorder::default());
    drop(recorder.enter(APP, &Request::Ping)); // Unarmed original instances collect nothing.
    let capture = recorder.arm(APP).unwrap();
    assert!(recorder.arm(APP).is_err());
    drop(recorder.enter("different.app", &Request::Ping));
    drop(recorder.enter(APP, &Request::Ping)); // Explicitly unassigned outside all groups.
    let binding = AppRegistrationBinding {
        account_public_key: "a".repeat(64),
        provider_instance: "b".repeat(32),
        app: AppRecord {
            id: APP.into(),
            display_name: "private-binding-name".into(),
            protocols: vec![upload::PROTOCOL.into()],
        },
        registration_revision: "original-revision".into(),
    };
    let peer = SessionPeerRecord {
        session_id: SESSION.into(),
        account_public_key: "c".repeat(64),
        device_id: "d".repeat(64),
        initiated_by_local: true,
    };
    let committed = upload::Receipt {
        operation: 7,
        intent: upload::Intent {
            parent: "root".into(),
            name: "private-source-name.bin".into(),
            size: EXPECTED_BYTES,
            sha256: "1".repeat(64),
        },
        bytes: EXPECTED_BYTES,
        sha256: "1".repeat(64),
        phase: upload::Phase::Committed,
    };
    let complete = |request: Request, response: Response| {
        let _ = recorder.enter(APP, &request).finish(response);
    };
    let mut sdk_rows = Vec::new();
    for index in 0..257u64 {
        let offset = index * 65503;
        let bytes = (EXPECTED_BYTES - offset).min(65503);
        let request_id = 8 + index;
        complete(
            Request::GetAppRegistrationBinding,
            Response::AppRegistrationBinding(Some(binding.clone())),
        );
        complete(
            Request::GetSessionPeer {
                session_id: SESSION.into(),
            },
            Response::SessionPeer(peer.clone()),
        );
        let frame = upload::Request {
            id: request_id,
            command: upload::Command::Chunk {
                operation: 7,
                offset,
                bytes: vec![173; bytes as usize],
            },
        }
        .encode_for(&upload::UploadProfile::large_chunks())
        .unwrap();
        complete(
            Request::SessionWrite {
                session_id: SESSION.into(),
                payload: frame,
            },
            Response::Applied,
        );
        if index == 0 {
            complete(
                Request::WaitEvents {
                    after_sequence: 0,
                    limit: 64,
                    timeout_ms: 1000,
                },
                Response::Events(Vec::new()),
            );
        }
        let receipt = upload::Receipt {
            bytes: offset + bytes,
            phase: upload::Phase::Receiving,
            ..committed.clone()
        };
        let reply = upload::Response {
            id: request_id,
            reply: upload::Reply::State { receipt },
        }
        .encode_for(&upload::UploadProfile::large_chunks())
        .unwrap();
        complete(
            Request::WaitEvents {
                after_sequence: index,
                limit: 64,
                timeout_ms: 1000,
            },
            Response::Events(vec![EventRecord {
                sequence: index + 1,
                created_at: 0,
                event: Event::SessionData {
                    session_id: SESSION.into(),
                    payload: reply,
                },
            }]),
        );
        complete(
            Request::GetAppRegistrationBinding,
            Response::AppRegistrationBinding(Some(binding.clone())),
        );
        complete(
            Request::GetSessionPeer {
                session_id: SESSION.into(),
            },
            Response::SessionPeer(peer.clone()),
        );
        sdk_rows.push(
            json!({"session_sha256":hash(SESSION.as_bytes()),"operation":7,"request":request_id,
            "offset":offset,"bytes":bytes,"bound_to_verified_receipt":true,
            "sdk":{"ok":true,"finished":true,"elapsed_ns":100}}),
        );
    }
    let sdk = json!({"valid":true,"rows":sdk_rows});
    let rows = {
        let mut slot = recorder.0.lock().unwrap();
        let state = slot.as_mut().unwrap();
        assert!(state.active.is_empty());
        for row in &mut state.rows {
            row.elapsed_ns = Some(10);
            row.start_ns = row.ordinal.checked_mul(10);
        }
        state.rows.clone()
    };
    let expected = Some((SESSION, &committed));
    let report = capture.report(expected, Some(&sdk), true);
    assert_eq!(report["valid"], true);
    assert_eq!(report["matched_chunks"], 257);
    assert_eq!(report["final_chunk_ack_digest_verified"], true);
    assert_eq!(
        report["unassigned_call_ordinals"].as_array().unwrap().len(),
        1
    );
    let text = serde_json::to_string(&report).unwrap();
    assert!(
        !text.contains("private-source-name")
            && !text.contains("private-binding-name")
            && !text.contains(SESSION)
    );
    let first = rows
        .iter()
        .position(|row| row.input.chunk.is_some())
        .unwrap();
    let first_ack = first + 2; // first Wait is empty; second carries the exact ACK.
    for variant in 0..8 {
        let mut changed = rows.clone();
        match variant {
            0 => changed[first - 1].overlap = true,
            1 => {
                changed[first - 1].input.kind = "other";
                changed[first - 1].completion = "unclassified_completion_or_drop";
            }
            2 => {
                changed[first].completion = "drop_without_observed_result";
                changed[first].output = None;
            }
            3 => {
                changed[first_ack].output.as_mut().unwrap().events[0]
                    .reply
                    .as_mut()
                    .unwrap()
                    .id += 1
            }
            4 => {
                changed[first_ack + 1].output.as_mut().unwrap().proof_sha256 = Some("e".repeat(64))
            }
            5 => changed[first + 1].elapsed_ns = None,
            6 => changed[first_ack].input.after_sequence = Some(999),
            _ => {
                let last_ack = changed
                    .iter_mut()
                    .rev()
                    .find(|row| row.input.kind == "wait")
                    .unwrap();
                last_ack.output.as_mut().unwrap().events[0]
                    .reply
                    .as_mut()
                    .unwrap()
                    .content_sha256 = "2".repeat(64);
            }
        }
        assert_eq!(
            correlate(&changed, 0, false, expected, Some(&sdk), true)["valid"],
            false,
            "synthetic edge {variant}"
        );
    }
    assert_eq!(
        correlate(&rows, 1, false, expected, Some(&sdk), true)["valid"],
        false
    );
    assert_eq!(
        correlate(&rows, 0, true, expected, Some(&sdk), true)["valid"],
        false
    );
    assert_eq!(
        correlate(&rows, 0, false, expected, Some(&sdk), false)["valid"],
        false
    );
    // Two disjoint completed Handler groups must not reuse one SDK row while
    // another expected row disappears, even with a valid final ACK/Commit.
    let chunks: Vec<_> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.input.chunk.is_some())
        .map(|(index, _)| index)
        .collect();
    let mut duplicate_key = rows.clone();
    duplicate_key[chunks[1]].input.chunk = rows[chunks[2]].input.chunk.clone();
    duplicate_key[chunks[1] + 1].output.as_mut().unwrap().events[0].reply =
        rows[chunks[2] + 1].output.as_ref().unwrap().events[0]
            .reply
            .clone();
    let duplicate = correlate(&duplicate_key, 0, false, expected, Some(&sdk), true);
    assert_eq!(duplicate["valid"], false);
    assert_eq!(duplicate["final_chunk_ack_digest_verified"], true);
    assert_eq!(duplicate["sdk_coverage_complete"], false);
    assert_eq!(duplicate["consumed_sdk_rows"], 256);
    assert_eq!(duplicate["unmatched_sdk_row_indices"], json!([1]));
    assert!(duplicate["groups"].as_array().unwrap().iter().any(|group| {
        group["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "sdk_row_reused_by_multiple_handler_groups")
    }));
    let mut wrong_sdk = sdk.clone();
    wrong_sdk["rows"][0]["request"] = json!(999);
    assert_eq!(
        correlate(&rows, 0, false, expected, Some(&wrong_sdk), true)["valid"],
        false
    );
    let mut large_rows = rows.clone();
    for row in &mut large_rows {
        row.elapsed_ns = Some(u64::MAX / 10);
    }
    let mut large_sdk = sdk.clone();
    for row in large_sdk["rows"].as_array_mut().unwrap() {
        row["sdk"]["elapsed_ns"] = json!(u64::MAX);
    }
    let overflow = correlate(&large_rows, 0, false, expected, Some(&large_sdk), true);
    assert_eq!(overflow["valid"], false);
    assert_eq!(overflow["aggregate_overflow"], true);
    assert_eq!(overflow["matched_chunks"], 257);
    assert!(overflow["matched_sdk_ns"].is_null());

    // Exercise real entry/Drop ownership without an async task or synthetic success flag.
    let other = Arc::new(Recorder::default());
    let other_capture = other.arm(APP).unwrap();
    let pending = other.enter(APP, &Request::GetAppRegistrationBinding);
    let overlap = other.enter(
        APP,
        &Request::GetSessionPeer {
            session_id: SESSION.into(),
        },
    );
    drop(pending);
    let _ = overlap.finish(Response::Error {
        code: "unit_error".into(),
        message: "private-error-message".into(),
    });
    let observed = other_capture.report(None, None, false);
    assert_eq!(
        observed["raw_calls"][0]["completion"],
        "drop_without_observed_result"
    );
    assert_eq!(observed["raw_calls"][1]["completion"], "returned");
    assert_eq!(observed["raw_calls"][0]["overlap"], true);
    assert!(
        !serde_json::to_string(&observed)
            .unwrap()
            .contains("private-error-message")
    );
    for _ in 0..MAX_CALLS {
        drop(other.enter(APP, &Request::Ping));
    }
    let bounded = other_capture.report(None, None, false);
    assert_eq!(bounded["raw_calls"].as_array().unwrap().len(), MAX_CALLS);
    assert_eq!(bounded["recorder_overflow"], true);
}
