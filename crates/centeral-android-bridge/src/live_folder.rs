//! First-party Android owner of one original Provider's folder controller.
//! No generic Request, endpoint fallback, arbitrary ticket replacement or URI is accepted.
#![deny(unsafe_code)]
use centeral::service::{
    FolderExportIdentity, FolderPolicyRootProof, FolderReadController, FolderReadLease,
    FolderRetirementOutcome, FolderRootReview,
};
use centeral_sdk::live_folder::{FolderReadOperation, FolderReadResult, FolderReadTicket};
use centeral_sdk::live_folder_policy::{FolderPolicy, FolderPolicyUpdate};
use centeral_sdk::live_folder_request::{FolderMessage, RequestDecoder};
use centeral_sdk::protocol::{Event, ResourceKey, SessionRecord, SessionStatus};
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

const MAX_OWNERS: usize = 64;
const MAX_CONTROL: usize = 128 * 1024;
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    account: String,
    account_generation: u64,
    device: String,
    app: String,
    provider_generation: String,
    nonce: String,
}
fn hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}
impl Binding {
    fn validate(&self) -> Result<(), String> {
        if !hex(&self.account, 64)
            || !hex(&self.device, 64)
            || !hex(&self.provider_generation, 64)
            || !hex(&self.nonce, 32)
            || self.account_generation > i64::MAX as u64
            || !centeral_sdk::protocol::validate_app_id(&self.app)
        {
            return Err("Invalid original folder owner".into());
        }
        Ok(())
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    id: String,
    revision: u64,
    account: String,
    device: String,
    app: String,
    resource: ResourceKey,
    public_key: String,
    root_identity: String,
}
impl Identity {
    fn native(&self, binding: &Binding) -> Result<FolderExportIdentity, String> {
        if self.account != binding.account
            || self.device != binding.device
            || self.app != binding.app
            || self.resource.app_id != self.app
            || self.revision == 0
            || self.revision > i64::MAX as u64
            || !hex(&self.id, 32)
            || !hex(&self.root_identity, 32)
        {
            return Err("Reviewed folder reservation changed".into());
        }
        Ok(FolderExportIdentity {
            id: self.id.clone(),
            revision: self.revision,
            account: self.account.clone(),
            device: self.device.clone(),
            app: self.app.clone(),
            resource: self.resource.clone(),
            public_key: self.public_key.clone(),
            root_identity: self.root_identity.clone(),
        })
    }
    fn matches(&self, other: &FolderExportIdentity) -> bool {
        self.id == other.id
            && self.revision == other.revision
            && self.account == other.account
            && self.device == other.device
            && self.app == other.app
            && self.resource == other.resource
            && self.public_key == other.public_key
            && self.root_identity == other.root_identity
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SafPolicyRoot {
    authority: String,
    tree_document_id: String,
    root_document_id: String,
}
#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Prepare {
        identity: Identity,
        policy_root: Option<SafPolicyRoot>,
    },
    ReviewPolicy {
        policy: FolderPolicy,
    },
    ClearPolicyPreview,
    GetPolicy,
    PreviewPolicy {
        policy: FolderPolicy,
    },
    ApplyPolicy {
        update: FolderPolicyUpdate,
    },
    Approve,
    Publish,
    RecoverApproval,
    WaitHostEvents {
        after_sequence: u64,
        limit: u32,
        timeout_ms: u64,
    },
    AcceptSession {
        requested: SessionRecord,
    },
    RejectSession {
        requested: SessionRecord,
    },
    CloseSession {
        session: String,
    },
    Begin {
        session: String,
        request_id: u64,
        operation: FolderReadOperation,
    },
    AdmitIo {
        ticket: String,
    },
    WatchIo {
        ticket: String,
    },
    InspectIo {
        ticket: String,
    },
    FinishIo {
        ticket: String,
    },
    Output {
        ticket: String,
        sequence: u64,
        result: FolderReadResult,
    },
    Get {
        ticket: String,
    },
    Close {
        ticket: String,
    },
    JoinOutput {
        ticket: String,
    },
    Stop,
    StopUnapproved {
        identity: Identity,
    },
    StopAndJoin,
    Retire {
        session: String,
        through: u64,
    },
    Release,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    binding: Binding,
    sequence: u64,
    action: Value,
}
struct State {
    controller: Option<FolderReadController>,
    review: Option<FolderRootReview>,
    lease: Option<Arc<FolderReadLease>>,
    identity: Option<Identity>,
    tickets: BTreeMap<String, FolderReadTicket>,
    io: BTreeSet<String>,
    host_cursor: u64,
    requested: BTreeMap<String, SessionRecord>,
    decoders: BTreeMap<String, RequestDecoder>,
    pending_requests: BTreeMap<(String, u64), FolderReadOperation>,
    sequence: u64,
    last: Option<(Value, Value)>,
    approval_entered: bool,
    provider_closed: bool,
    released: bool,
}
struct Owner {
    binding: Binding,
    instance: String,
    runtime: Arc<tokio::runtime::Runtime>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    closed: AtomicBool,
    host_stop: Mutex<Option<Arc<FolderReadLease>>>,
    state: Mutex<State>,
}
static OWNERS: OnceLock<Mutex<BTreeMap<String, Arc<Owner>>>> = OnceLock::new();
fn owners() -> &'static Mutex<BTreeMap<String, Arc<Owner>>> {
    OWNERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}
fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, String> {
    if raw.len() > MAX_CONTROL {
        return Err("Folder control exceeds bound".into());
    }
    serde_json::from_str(raw).map_err(|_| "Invalid folder control shape".into())
}
fn open(raw: &str) -> Result<String, String> {
    let binding: Binding = parse(raw)?;
    binding.validate()?;
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    let mut registry = owners()
        .lock()
        .map_err(|_| "Folder owner registry unavailable")?;
    if let Some(owner) = registry.get(&binding.nonce) {
        if owner.binding != binding {
            return Err("Folder owner nonce was rebound".into());
        }
        return Ok(json!({"binding":binding,"provider_instance":owner.instance,"closed":owner.closed.load(Ordering::Acquire)}).to_string());
    }
    if registry.len() >= MAX_OWNERS {
        return Err("Folder owner receipt capacity reached; originals retained".into());
    }
    let (context, controller) = {
        let mut guard = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        let mobile = guard.as_mut().ok_or("Centeral has not been bootstrapped")?;
        let context = mobile
            .request_context_for_account(&binding.account)?
            .ok_or("Folder account changed")?;
        if context.provider_generation != binding.provider_generation {
            return Err("Folder Provider changed".into());
        }
        let controller = mobile
            .provider
            .as_ref()
            .ok_or("Provider is not running")?
            .folder_read_controller()?;
        (context, controller)
    };
    if *context.shutdown.borrow() || context.shutdown.has_changed().is_err() {
        return Err("Folder Provider is stopping".into());
    }
    let instance = controller.provider_instance().to_owned();
    let owner = Arc::new(Owner {
        binding: binding.clone(),
        instance: instance.clone(),
        runtime: context.runtime,
        shutdown: context.shutdown,
        closed: AtomicBool::new(false),
        host_stop: Mutex::new(None),
        state: Mutex::new(State {
            controller: Some(controller),
            review: None,
            lease: None,
            identity: None,
            host_cursor: 0,
            requested: BTreeMap::new(),
            decoders: BTreeMap::new(),
            pending_requests: BTreeMap::new(),
            tickets: BTreeMap::new(),
            io: BTreeSet::new(),
            sequence: 0,
            last: None,
            approval_entered: false,
            provider_closed: false,
            released: false,
        }),
    });
    registry.insert(binding.nonce.clone(), owner);
    Ok(json!({"binding":binding,"provider_instance":instance,"closed":false}).to_string())
}
fn original_ticket(state: &State, ticket: &str) -> Result<(), String> {
    if !state.tickets.contains_key(ticket) {
        return Err("Ticket was not created by the original folder owner".into());
    }
    Ok(())
}
fn same_ticket(before: &FolderReadTicket, after: &FolderReadTicket) -> bool {
    before.id == after.id
        && before.export_id == after.export_id
        && before.export_revision == after.export_revision
        && before.session_id == after.session_id
        && before.request_id == after.request_id
        && before.operation == after.operation
}
async fn host_events(
    owner: &Owner,
    state: &mut State,
    after: u64,
    limit: u32,
    timeout: u64,
) -> Result<Value, String> {
    if after != state.host_cursor || limit == 0 || limit > 32 || timeout == 0 || timeout > 1000 {
        return Err("Invalid original host event bound/cursor".into());
    }
    if owner.closed.load(Ordering::Acquire) {
        return Ok(json!({"after_sequence":after,"events":[],"stopped":true}));
    }
    let lease = state
        .lease
        .clone()
        .ok_or("Original approved host lease unavailable")?;
    let batch = match lease.wait_host_events(after, limit, timeout).await {
        Ok(value) => value,
        Err(_) if owner.closed.load(Ordering::Acquire) => {
            return Ok(json!({"after_sequence":after,"events":[],"stopped":true}));
        }
        Err(error) => return Err(error),
    };
    if batch.after_sequence < after || batch.events.len() > limit as usize {
        return Err("Original event cursor/bound changed".into());
    }
    let identity = state
        .identity
        .as_ref()
        .ok_or("Original export identity unavailable")?
        .clone();
    let mut out = Vec::<Value>::new();
    let mut previous = after;
    for event in batch.events {
        if event.sequence <= previous || event.sequence > batch.after_sequence {
            return Err("Original event order changed".into());
        }
        previous = event.sequence;
        match event.event {
            Event::SessionRequested(session) => {
                if state.decoders.contains_key(&session.id) {
                    continue;
                }
                if state.requested.len() >= 32 {
                    return Err("Original requested-session bound reached".into());
                }
                if let Some(old) = state.requested.get(&session.id)
                    && old != &session
                {
                    return Err("Original requested session changed".into());
                }
                state.requested.insert(session.id.clone(), session.clone());
                out.push(json!({"kind":"requested","record":session}));
            }
            Event::SessionData {
                session_id,
                payload,
            } if state.decoders.contains_key(&session_id) => {
                let decoded = state
                    .decoders
                    .get_mut(&session_id)
                    .ok_or("Original decoder unavailable")?
                    .push(&payload);
                match decoded {
                    Err(_) => {
                        state.decoders.remove(&session_id);
                        out.push(json!({"kind":"unsupported","session":session_id}));
                    }
                    Ok(messages) => {
                        for message in messages {
                            let (export, revision, through) = match &message {
                                FolderMessage::Request { request } => (
                                    request.export_id.as_str(),
                                    request.export_revision,
                                    request.acknowledged_through,
                                ),
                                FolderMessage::Close { close } => (
                                    close.export_id.as_str(),
                                    close.export_revision,
                                    close.acknowledged_through,
                                ),
                            };
                            if export != identity.id
                                || revision != identity.revision
                                || through > i64::MAX as u64
                            {
                                state.decoders.remove(&session_id);
                                out.push(json!({"kind":"unsupported","session":session_id}));
                                break;
                            }
                            if through > 0 {
                                out.push(json!({"kind":"acknowledged","session":session_id,"through":through}));
                            }
                            match message {
                                FolderMessage::Request { request } => {
                                    let operation = request
                                        .operation
                                        .provider_operation()
                                        .map_err(|_| "Invalid original host operation")?;
                                    if matches!(
                                        &operation,
                                        FolderReadOperation::List {
                                            cursor: Some(_),
                                            ..
                                        }
                                    ) {
                                        out.push(
                                            json!({"kind":"unsupported","session":session_id}),
                                        );
                                        state.decoders.remove(&session_id);
                                        break;
                                    }
                                    let key = (session_id.clone(), request.request_id);
                                    if request.request_id > i64::MAX as u64
                                        || state.pending_requests.len() >= 64
                                        || state.pending_requests.contains_key(&key)
                                    {
                                        return Err(
                                            "Original decoded request admission bound/replay"
                                                .into(),
                                        );
                                    }
                                    state.pending_requests.insert(key, operation.clone());
                                    out.push(json!({"kind":"request","session":session_id,"request_id":request.request_id,"operation":operation}));
                                }
                                FolderMessage::Close { .. } => {
                                    state.decoders.remove(&session_id);
                                    out.push(json!({"kind":"closed","session":session_id}));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Event::SessionChanged(session)
                if matches!(
                    session.status,
                    SessionStatus::Closed | SessionStatus::Rejected
                ) =>
            {
                if let Some(mut decoder) = state.decoders.remove(&session.id) {
                    let kind = if decoder.finish().is_ok() {
                        "closed"
                    } else {
                        "unsupported"
                    };
                    out.push(json!({"kind":kind,"session":session.id}));
                }
            }
            _ => {}
        }
        // A coalesced payload can expand to several messages. Exceeding the bounded decoded
        // batch refuses this original pump; retained claims/tickets must settle, never truncate.
        if out.len() > 128 {
            return Err("Original decoded host event bound exceeded".into());
        }
    }
    state.host_cursor = batch.after_sequence;
    Ok(json!({"after_sequence":batch.after_sequence,"events":out,"stopped":false}))
}
async fn perform(owner: &Owner, state: &mut State, command: Command) -> Result<Value, String> {
    let cleanup = matches!(
        &command,
        Command::FinishIo { .. }
            | Command::InspectIo { .. }
            | Command::Get { .. }
            | Command::Close { .. }
            | Command::JoinOutput { .. }
            | Command::Stop
            | Command::StopUnapproved { .. }
            | Command::StopAndJoin
            | Command::Retire { .. }
            | Command::Release
            | Command::RecoverApproval
            | Command::WaitHostEvents { .. }
            | Command::RejectSession { .. }
            | Command::CloseSession { .. }
    );
    if !cleanup
        && (owner.closed.load(Ordering::Acquire)
            || *owner.shutdown.borrow()
            || owner.shutdown.has_changed().is_err())
    {
        return Err("Original folder admission is closed".into());
    }
    match command {
        Command::WaitHostEvents {
            after_sequence,
            limit,
            timeout_ms,
        } => host_events(owner, state, after_sequence, limit, timeout_ms).await,
        Command::AcceptSession { requested } => {
            if state.requested.get(&requested.id) != Some(&requested)
                || state.decoders.contains_key(&requested.id)
                || state.decoders.len() >= 32
            {
                return Err("Original requested session is unavailable or consumed".into());
            }
            state
                .lease
                .as_ref()
                .ok_or("Original host lease unavailable")?
                .accept_session(&requested)
                .await?;
            state.requested.remove(&requested.id);
            state
                .decoders
                .insert(requested.id.clone(), RequestDecoder::default());
            Ok(json!({"session":requested.id,"accepted":true}))
        }
        Command::RejectSession { requested } => {
            if state.requested.get(&requested.id) != Some(&requested) {
                return Err("Original requested session unavailable".into());
            }
            state
                .lease
                .as_ref()
                .ok_or("Original host lease unavailable")?
                .reject_session(&requested)
                .await?;
            state.requested.remove(&requested.id);
            Ok(json!({"session":requested.id,"rejected":true}))
        }
        Command::CloseSession { session } => {
            // The original lease validates its own claimed session. A failed/uncertain Accept may
            // already have committed Open, so cleanup must not require a local decoder first.
            state
                .lease
                .as_ref()
                .ok_or("Original host lease unavailable")?
                .close_session(&session)
                .await?;
            state.decoders.remove(&session);
            state.requested.remove(&session);
            state.pending_requests.retain(|(id, _), _| id != &session);
            Ok(json!({"session":session,"closed":true}))
        }
        Command::Prepare {
            identity,
            policy_root,
        } => {
            if state.identity.is_some() || state.review.is_some() || state.lease.is_some() {
                return Err("A folder review is already retained".into());
            }
            let controller = state
                .controller
                .as_ref()
                .ok_or("Original folder controller unavailable")?;
            // Keep the exact local reservation before the asynchronous review. Even a failed
            // prepare has an original identity for explicit no-approval cleanup.
            let original = identity.native(&owner.binding)?;
            state.identity = Some(identity.clone());
            let review = match policy_root {
                Some(root) => {
                    controller
                        .prepare_with_policy_root(
                            original,
                            FolderPolicyRootProof::saf_document_tree(
                                &root.authority,
                                &root.tree_document_id,
                                &root.root_document_id,
                            )?,
                        )
                        .await?
                }
                None => controller.prepare(original).await?,
            };
            if !identity.matches(review.identity()) || review.provider_instance() != owner.instance
            {
                return Err("Original folder review changed".into());
            }
            state.identity = Some(identity.clone());
            let audience = serde_json::to_value(review.audience())
                .map_err(|_| "Original audience encoding failed")?;
            state.review = Some(review);
            Ok(json!({"identity":identity,"reviewed":true,"audience":audience}))
        }
        Command::ReviewPolicy { policy } => {
            let review = state
                .review
                .as_mut()
                .ok_or("Original folder review unavailable")?;
            let preview = review.preview_policy(policy).await?;
            Ok(
                json!({"identity":state.identity.as_ref().ok_or("Original folder identity unavailable")?,
                "preview":preview,"audience":review.audience()}),
            )
        }
        Command::ClearPolicyPreview => {
            let review = state
                .review
                .as_mut()
                .ok_or("Original folder review unavailable")?;
            let audience = review.clear_policy_preview().await?;
            Ok(
                json!({"identity":state.identity.as_ref().ok_or("Original folder identity unavailable")?,"audience":audience}),
            )
        }
        Command::GetPolicy => {
            let policy = state
                .lease
                .as_ref()
                .ok_or("Original folder lease unavailable")?
                .policy()
                .await?;
            Ok(
                json!({"identity":state.identity.as_ref().ok_or("Original folder identity unavailable")?,"policy":policy}),
            )
        }
        Command::PreviewPolicy { policy } => {
            let preview = state
                .lease
                .as_ref()
                .ok_or("Original folder lease unavailable")?
                .preview_policy(policy)
                .await?;
            Ok(
                json!({"identity":state.identity.as_ref().ok_or("Original folder identity unavailable")?,"preview":preview}),
            )
        }
        Command::ApplyPolicy { update } => {
            let policy = state
                .lease
                .as_ref()
                .ok_or("Original folder lease unavailable")?
                .update_policy(update)
                .await?;
            Ok(
                json!({"identity":state.identity.as_ref().ok_or("Original folder identity unavailable")?,"policy":policy}),
            )
        }
        Command::Approve => {
            let review = state
                .review
                .take()
                .ok_or("Original single-use folder review is unavailable")?;
            let controller = state
                .controller
                .as_ref()
                .ok_or("Original folder controller unavailable")?;
            state.approval_entered = true;
            let lease = controller.approve(review).await?;
            let identity = state
                .identity
                .as_ref()
                .ok_or("Original folder identity unavailable")?;
            if !identity.matches(lease.identity()) || lease.provider_instance() != owner.instance {
                return Err("Original folder lease changed".into());
            }
            let lease = Arc::new(lease);
            if owner.closed.load(Ordering::Acquire) {
                lease.request_stop();
            }
            *owner
                .host_stop
                .lock()
                .map_err(|_| "Original host Stop alias unavailable")? = Some(lease.clone());
            state.lease = Some(lease);
            Ok(json!({"identity":identity,"approved":true}))
        }
        Command::Publish => {
            if owner.closed.load(Ordering::Acquire) {
                return Err("Original folder admission stopped".into());
            }
            let lease = state
                .lease
                .as_ref()
                .ok_or("Original approved lease unavailable")?;
            lease.publish().await?;
            let identity = state
                .identity
                .as_ref()
                .ok_or("Original export identity unavailable")?;
            Ok(
                json!({"identity":identity,"published":true,"remote_notification_acknowledged":false}),
            )
        }
        Command::RecoverApproval => {
            owner.closed.store(true, Ordering::Release);
            if !state.approval_entered || !state.io.is_empty() {
                return Err("Only an uncertain original approval can be recovered".into());
            }
            let identity = state
                .identity
                .as_ref()
                .ok_or("Original reservation identity unavailable")?;
            if let Some(lease) = &state.lease {
                lease.stop().await?;
                return Ok(json!({"identity":identity,"cleanup_only":true}));
            }
            let controller = state
                .controller
                .as_ref()
                .ok_or("Original folder controller unavailable")?;
            // Exact existing approval only: missing/replaced state is an error, never closure.
            // The recovered lease is always stopped and cannot admit platform work.
            let lease = controller.recover(identity.native(&owner.binding)?).await?;
            if !identity.matches(lease.identity()) || lease.provider_instance() != owner.instance {
                return Err("Recovered original folder lease changed".into());
            }
            let lease = Arc::new(lease);
            lease.request_stop();
            *owner
                .host_stop
                .lock()
                .map_err(|_| "Original host Stop alias unavailable")? = Some(lease.clone());
            state.lease = Some(lease);
            Ok(json!({"identity":identity,"cleanup_only":true}))
        }
        Command::Begin {
            session,
            request_id,
            operation,
        } => {
            if state.tickets.len() >= 64 || !state.io.is_empty() {
                return Err("Previous folder work must settle before admission".into());
            }
            if !matches!(
                &operation,
                FolderReadOperation::List { cursor: None, .. }
                    | FolderReadOperation::Stat { .. }
                    | FolderReadOperation::ReadRange { .. }
                    | FolderReadOperation::OpenCopy { .. }
                    | FolderReadOperation::ReadCopy { .. }
                    | FolderReadOperation::FinishCopy { .. }
                    | FolderReadOperation::CloseCopy { .. }
            ) {
                return Err("This SAF adapter does not implement that operation".into());
            }
            let key = (session.clone(), request_id);
            if state.pending_requests.get(&key) != Some(&operation) {
                return Err("No exact decoded original request is pending".into());
            }
            state.pending_requests.remove(&key); // consumed before the actual Begin, even on lost/refused reply
            let ticket = state
                .lease
                .as_ref()
                .ok_or("Folder is not approved")?
                .begin(session, request_id, operation)
                .await?;
            if state.tickets.contains_key(&ticket.id) {
                return Err("Existing folder request cannot be replayed as new I/O".into());
            }
            state.tickets.insert(ticket.id.clone(), ticket.clone());
            Ok(json!({"ticket":ticket}))
        }
        Command::AdmitIo { ticket } => {
            original_ticket(state, &ticket)?;
            if !state.io.is_empty() {
                return Err("Previous platform I/O must actually join".into());
            }
            let (record, watch) = state
                .lease
                .as_ref()
                .ok_or("Original folder lease unavailable")?
                .admit_io(&ticket)
                .await?;
            if *watch.borrow()
                || state
                    .tickets
                    .get(&ticket)
                    .is_none_or(|original| !same_ticket(original, &record))
            {
                return Err("Original folder I/O admission changed".into());
            }
            state.io.insert(ticket);
            Ok(json!({"ticket":record,"io_admitted":true}))
        }
        Command::WatchIo { ticket } => {
            original_ticket(state, &ticket)?;
            if !state.io.contains(&ticket) {
                return Err("Original platform I/O is not retained".into());
            }
            let (record, watch) = state
                .lease
                .as_ref()
                .ok_or("Original folder lease unavailable")?
                .watch(&ticket)
                .await?;
            if *watch.borrow()
                || state
                    .tickets
                    .get(&ticket)
                    .is_none_or(|original| !same_ticket(original, &record))
            {
                return Err("Original folder I/O policy changed".into());
            }
            Ok(json!({"ticket":record,"io_current":true}))
        }
        Command::FinishIo { ticket } => {
            original_ticket(state, &ticket)?;
            // Only the trusted Kotlin owner calls after its actual worker/canceller/handles joined.
            if !state.io.remove(&ticket) {
                return Err("Original platform I/O acknowledgement is unavailable".into());
            }
            Ok(json!({"ticket_id":ticket,"platform_acknowledged":true}))
        }
        Command::InspectIo { ticket } => {
            original_ticket(state, &ticket)?;
            Ok(json!({"ticket_id":ticket,"platform_io_retained":state.io.contains(&ticket)}))
        }
        Command::Output {
            ticket,
            sequence,
            result,
        } => {
            original_ticket(state, &ticket)?;
            if !state.io.is_empty() {
                return Err("Actual platform I/O join is required before output".into());
            }
            let record = state
                .lease
                .as_ref()
                .ok_or("Original folder lease unavailable")?
                .output(ticket, sequence, result)
                .await?;
            Ok(json!({"ticket":record}))
        }
        Command::Get { ticket } => {
            original_ticket(state, &ticket)?;
            Ok(
                json!({"ticket":state.lease.as_ref().ok_or("Original lease unavailable")?.get(&ticket).await?}),
            )
        }
        Command::Close { ticket } => {
            original_ticket(state, &ticket)?;
            Ok(
                json!({"ticket":state.lease.as_ref().ok_or("Original lease unavailable")?.close(&ticket).await?}),
            )
        }
        Command::JoinOutput { ticket } => {
            original_ticket(state, &ticket)?;
            state
                .lease
                .as_ref()
                .ok_or("Original lease unavailable")?
                .join_output(&ticket)
                .await?;
            Ok(json!({"ticket_id":ticket,"output_joined":true}))
        }
        Command::Stop => {
            owner.closed.store(true, Ordering::Release);
            if let Some(lease) = &state.lease {
                lease.stop().await?;
            }
            Ok(json!({"admission_closed":true,"platform_io_pending":state.io.len()}))
        }
        Command::StopAndJoin => {
            owner.closed.store(true, Ordering::Release);
            if !state.io.is_empty() {
                return Err("Original Kotlin I/O has not acknowledged actual join".into());
            }
            let identity = state
                .identity
                .as_ref()
                .ok_or("No original reservation identity")?;
            if !state.approval_entered {
                state.review = None;
                state.provider_closed = true;
                return Ok(
                    json!({"identity":identity,"provider_instance":owner.instance,
                    "provider_outputs_sessions_joined":true,"kotlin_io_acknowledged":true,"approval_entered":false}),
                );
            }
            let lease = state.lease.as_ref().ok_or(
                "No original approved lease; explicit pending approval reconciliation required",
            )?;
            let closure = lease.stop_and_join().await?;
            if !identity.matches(closure.identity())
                || closure.provider_instance() != owner.instance
            {
                return Err("Original Provider closure changed".into());
            }
            state.provider_closed = true;
            Ok(
                json!({"identity":identity,"provider_instance":owner.instance,"provider_outputs_sessions_joined":true,"kotlin_io_acknowledged":true,"approval_entered":true}),
            )
        }
        Command::StopUnapproved { identity } => {
            owner.closed.store(true, Ordering::Release);
            let original = identity.native(&owner.binding)?;
            if state.approval_entered
                || state.lease.is_some()
                || !state.io.is_empty()
                || !state.tickets.is_empty()
            {
                return Err(
                    "An entered approval requires its actual original Provider closure".into(),
                );
            }
            if state
                .identity
                .as_ref()
                .is_some_and(|prior| !prior.matches(&original))
            {
                return Err("Unapproved reservation identity changed".into());
            }
            state.identity = Some(identity.clone());
            state.review = None;
            state.provider_closed = true;
            Ok(
                json!({"identity":identity,"provider_instance":owner.instance,
                "provider_outputs_sessions_joined":true,"kotlin_io_acknowledged":true,"approval_entered":false}),
            )
        }
        Command::Retire { session, through } => {
            if !state.io.is_empty() {
                return Err("Platform I/O remains owned".into());
            }
            match state
                .lease
                .as_ref()
                .ok_or("Original lease unavailable")?
                .retire(&session, through)
                .await?
            {
                FolderRetirementOutcome::Acknowledged(record) => {
                    state.tickets.retain(|_, ticket| {
                        ticket.session_id != session || ticket.request_id > through
                    });
                    Ok(json!({"outcome":"acknowledged","record":record}))
                }
                FolderRetirementOutcome::EpochRetired {
                    export_id,
                    export_revision,
                } => Ok(
                    json!({"outcome":"epoch_retired","export_id":export_id,"export_revision":export_revision}),
                ),
            }
        }
        Command::Release => {
            if !state.io.is_empty() || state.approval_entered && !state.provider_closed {
                return Err("Original folder cleanup has not joined".into());
            }
            owner.closed.store(true, Ordering::Release);
            state.review = None;
            state.controller = None;
            state.lease = None;
            state.released = true;
            *owner
                .host_stop
                .lock()
                .map_err(|_| "Original host Stop alias unavailable")? = None;
            Ok(json!({"released":true,"provider_outputs_sessions_joined":state.provider_closed}))
        }
    }
}
fn invoke(raw: &str) -> Result<String, String> {
    let call: Invocation = parse(raw)?;
    call.binding.validate()?;
    if call.sequence == 0 || call.sequence > i64::MAX as u64 {
        return Err("Invalid folder command sequence".into());
    }
    let owner = {
        let registry = owners()
            .lock()
            .map_err(|_| "Folder owner registry unavailable")?;
        let owner = registry
            .get(&call.binding.nonce)
            .ok_or("Original folder owner not retained")?;
        if owner.binding != call.binding {
            return Err("Folder owner changed".into());
        }
        owner.clone()
    };
    let mut state = owner
        .state
        .lock()
        .map_err(|_| "Original folder command ownership unresolved")?;
    if call.sequence == state.sequence {
        let (action, receipt) = state
            .last
            .as_ref()
            .ok_or("Original folder receipt unavailable")?;
        if action != &call.action {
            return Err("Folder command sequence rebound".into());
        }
        return Ok(receipt.to_string());
    }
    if state.released || call.sequence != state.sequence + 1 {
        return Err("Reconcile original folder command before another".into());
    }
    let result = match serde_json::from_value::<Command>(call.action.clone()) {
        Ok(command) => owner.runtime.block_on(perform(&owner, &mut state, command)),
        Err(_) => Err("Invalid typed folder command".into()),
    };
    let receipt = match result {
        Ok(data) => json!({"ok":true,"data":data}),
        Err(error) => json!({"ok":false,"error":error}),
    };
    let mut receipt = receipt;
    receipt["binding"] =
        serde_json::to_value(&owner.binding).map_err(|_| "Folder binding encoding failed")?;
    receipt["sequence"] = call.sequence.into();
    receipt["provider_instance"] = owner.instance.clone().into();
    state.sequence = call.sequence;
    state.last = Some((call.action, receipt.clone()));
    Ok(receipt.to_string())
}
pub(super) fn prepare_provider_shutdown(
    runtime: &Arc<tokio::runtime::Runtime>,
) -> Result<(), String> {
    let selected: Vec<_> = owners()
        .lock()
        .map_err(|_| "Folder owner registry unavailable")?
        .values()
        .filter(|o| Arc::ptr_eq(&o.runtime, runtime))
        .cloned()
        .collect();
    for owner in &selected {
        owner.closed.store(true, Ordering::Release);
        if let Some(lease) = owner
            .host_stop
            .lock()
            .map_err(|_| "Original host Stop alias unavailable")?
            .as_ref()
        {
            lease.request_stop();
        }
    }
    for owner in selected {
        let state = owner
            .state
            .lock()
            .map_err(|_| "Original folder cleanup unresolved")?;
        if !state.io.is_empty() || state.approval_entered && !state.provider_closed {
            return Err("Original SAF owner must finish actual I/O and Provider settlement before retirement".into());
        }
    }
    Ok(())
}
fn host_stop(raw: &str) -> Result<String, String> {
    let binding: Binding = parse(raw)?;
    binding.validate()?;
    let owner = {
        let registry = owners()
            .lock()
            .map_err(|_| "Folder owner registry unavailable")?;
        let owner = registry
            .get(&binding.nonce)
            .ok_or("Original host owner unavailable")?;
        if owner.binding != binding {
            return Err("Original host owner binding changed".into());
        }
        owner.clone()
    };
    owner.closed.store(true, Ordering::Release);
    if let Some(lease) = owner
        .host_stop
        .lock()
        .map_err(|_| "Original host Stop alias unavailable")?
        .as_ref()
    {
        lease.request_stop();
    }
    Ok(json!({"binding":binding,"provider_instance":owner.instance,"admission_closed":true,"join_claimed":false}).to_string())
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderHostStop<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let value = super::rust_string(env, &request).and_then(|value| host_stop(&value));
        super::java_string(env, value)
    };
    super::jni_entry(&mut env, action)
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderOpen<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &request).and_then(|v| open(&v));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderInvoke<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &request).and_then(|v| invoke(&v));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
