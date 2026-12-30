//! Retained Android requester on one captured MobileRequest. No endpoint is serialized or
//! rediscovered. Each async command is retained before returning and its JoinHandle is reaped.
#![deny(unsafe_code)]
use centeral_sdk::app_unregister::AppRegistrationBinding;
use centeral_sdk::live_folder as wire;
use centeral_sdk::live_folder_catalog::ExportState;
use centeral_sdk::live_folder_upload as upload;
use centeral_sdk::protocol::{
    Event, EventRecord, ResourceKey, SessionOperationId, SessionStatus, SessionTransport, Target,
};
use centeral_sdk::{Client, Endpoint};
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jlong, jstring};
use jni::{Env, EnvUnowned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

const APP: &str = "centeral.shared-folders";
const MAX_OWNERS: usize = 64;
const MAX_CONTROL: usize = 65536;
type Result<T> = std::result::Result<T, String>;
fn fixed<T>(value: centeral_sdk::Result<T>) -> Result<T> {
    value.map_err(|_| "Original folder Provider request failed".into())
}
fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|x| x.is_ascii_digit() || (b'a'..=b'f').contains(&x))
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerBinding {
    account: String,
    account_generation: u64,
    device: String,
    app: String,
    provider_generation: String,
    nonce: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Resource {
    app_id: String,
    resource_id: String,
    public_key: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selected {
    peer_account: String,
    peer_device: String,
    resource: Resource,
    export_id: String,
    export_revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    namespace: String,
    sequence: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    capture_serial: u64,
    owner: OwnerBinding,
    target: Selected,
    operation: Operation,
}
impl Binding {
    fn validate(&self) -> Result<()> {
        let b = &self.owner;
        if self.capture_serial == 0
            || self.capture_serial > i64::MAX as u64
            || !hex(&b.account, 64)
            || !hex(&b.device, 64)
            || !hex(&b.provider_generation, 64)
            || !hex(&b.nonce, 32)
            || b.app != APP
            || b.account_generation > i64::MAX as u64
            || !hex(&self.operation.namespace, 32)
            || self.operation.sequence == 0
            || self.operation.sequence > i64::MAX as u64
        {
            return Err("Invalid original Android folder requester".into());
        }
        {
            let t = &self.target;
            if !hex(&t.peer_account, 64)
                || !hex(&t.peer_device, 64)
                || t.resource.app_id != APP
                || !hex(&t.resource.public_key, 64)
                || !centeral_sdk::protocol::validate_resource_id(&t.resource.resource_id)
                || t.export_revision == 0
                || t.export_revision > i64::MAX as u64
            {
                return Err("Invalid exact folder target".into());
            }
            wire::validate_id(&t.export_id).map_err(|_| "Invalid export identity")?;
        }
        Ok(())
    }
    fn operation(&self) -> SessionOperationId {
        SessionOperationId {
            namespace: self.operation.namespace.clone(),
            sequence: self.operation.sequence,
        }
    }
}
#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    SelectProfile,
    Open,
    Chunk {
        operation: u64,
        offset: u64,
        length: usize,
        sha256: String,
        timeout_ms: u64,
        expected_request_id: u64,
    },
    Inspect,
    Request {
        operation: upload::Command,
        timeout_ms: u64,
        expected_request_id: u64,
    },
    Settle,
}
impl Command {
    fn cleanup(&self) -> bool {
        matches!(
            self,
            Self::Inspect
                | Self::Settle
                | Self::Request {
                    operation: upload::Command::Get { .. }
                        | upload::Command::Cancel { .. }
                        | upload::Command::Forget { .. },
                    ..
                }
        )
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    binding: Binding,
    sequence: u64,
    action: Value,
}
struct Actor {
    endpoint: Endpoint,
    client: Arc<Client>,
    registration: Option<AppRegistrationBinding>,
    requester: Option<upload::UploadRequester>,
    profile: Option<upload::UploadProfile>,
    open_entered: bool,
    session_closed: bool,
    operation_retired: bool,
}
struct CloseControl {
    task: Option<JoinHandle<Result<()>>>,
    joined: bool,
    accepted: bool,
}
struct Running {
    action: Value,
    handle: JoinHandle<Result<Value>>,
}
struct Control {
    sequence: u64,
    running: Option<Running>,
    last: Option<(Value, Value)>,
}
struct Owner {
    binding: Binding,
    runtime: Arc<tokio::runtime::Runtime>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    stopped: AtomicBool,
    chunk_limit: AtomicU64,
    client: Arc<Client>,
    close_control: Mutex<CloseControl>,
    actor: AsyncMutex<Actor>,
    control: Mutex<Control>,
    settled: AtomicBool,
    released: AtomicBool,
}
static OWNERS: OnceLock<Mutex<BTreeMap<String, Arc<Owner>>>> = OnceLock::new();
// Process-monotonic admission fence. Live exact owners remain usable below it; only new
// capture is rejected. Cancelled, never-captured serials consume no retained registry slot.
static RETIRED_THROUGH: AtomicU64 = AtomicU64::new(0);
fn owners() -> &'static Mutex<BTreeMap<String, Arc<Owner>>> {
    OWNERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}
fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    if raw.len() > MAX_CONTROL {
        return Err("Folder requester control exceeds bound".into());
    }
    serde_json::from_str(raw).map_err(|_| "Invalid requester control shape".into())
}
fn lookup(binding: &Binding) -> Result<Arc<Owner>> {
    binding.validate()?;
    let registry = owners()
        .lock()
        .map_err(|_| "Requester registry unavailable")?;
    let owner = registry
        .get(&binding.owner.nonce)
        .ok_or("Original requester owner unavailable")?;
    if &owner.binding != binding {
        return Err("Original requester binding changed".into());
    }
    Ok(owner.clone())
}
fn capture(raw: &str) -> Result<String> {
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    capture_with(raw, |binding| {
        let mut guard = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        guard
            .as_mut()
            .ok_or("Provider has not been bootstrapped")?
            .request_context_for_account(&binding.owner.account)?
            .ok_or("Original requester account changed".into())
    })
}
fn capture_with(
    raw: &str,
    original_context: impl FnOnce(&Binding) -> Result<super::MobileRequest>,
) -> Result<String> {
    let binding: Binding = parse(raw)?;
    binding.validate()?;
    let mut registry = owners()
        .lock()
        .map_err(|_| "Requester registry unavailable")?;
    if let Some(old) = registry.get(&binding.owner.nonce) {
        if old.binding != binding || old.released.load(Ordering::Acquire) {
            return Err("Requester nonce rebound".into());
        }
        return Ok(json!({"binding":binding,"captured":true}).to_string());
    }
    if binding.capture_serial <= RETIRED_THROUGH.load(Ordering::Acquire)
        || registry
            .values()
            .any(|o| o.binding.capture_serial == binding.capture_serial)
    {
        return Err("Original upload capture serial is retired or reused".into());
    }
    if registry.len() >= MAX_OWNERS {
        return Err("Original upload cleanup owners retained at capacity".into());
    }
    let context = original_context(&binding)?;
    if context.provider_generation != binding.owner.provider_generation
        || *context.shutdown.borrow()
        || context.shutdown.has_changed().is_err()
    {
        return Err("Original requester Provider changed".into());
    }
    let client = Arc::new(fixed(Client::from_pinned_endpoint(
        APP,
        context.endpoint.clone(),
    ))?);
    let owner = Arc::new(Owner {
        binding: binding.clone(),
        runtime: context.runtime,
        shutdown: context.shutdown,
        stopped: AtomicBool::new(false),
        chunk_limit: AtomicU64::new(0),
        client: client.clone(),
        close_control: Mutex::new(CloseControl {
            task: None,
            joined: false,
            accepted: false,
        }),
        actor: AsyncMutex::new(Actor {
            endpoint: context.endpoint,
            client,
            registration: None,
            requester: None,
            profile: None,
            open_entered: false,
            session_closed: false,
            operation_retired: false,
        }),
        control: Mutex::new(Control {
            sequence: 0,
            running: None,
            last: None,
        }),
        settled: AtomicBool::new(false),
        released: AtomicBool::new(false),
    });
    registry.insert(binding.owner.nonce.clone(), owner);
    Ok(json!({"binding":binding,"captured":true}).to_string())
}
impl Owner {
    fn stop_admission(&self) -> Result<()> {
        self.stopped.store(true, Ordering::Release);
        Ok(())
    }
    fn active(&self) -> Result<()> {
        if self.stopped.load(Ordering::Acquire)
            || *self.shutdown.borrow()
            || self.shutdown.has_changed().is_err()
        {
            Err("Original upload admission closed".into())
        } else {
            Ok(())
        }
    }
}
fn close_joined(owner: &Owner) -> Result<bool> {
    let mut close = owner
        .close_control
        .lock()
        .map_err(|_| "Original upload close control unavailable")?;
    Ok(reap_close(&owner.runtime, &mut close))
}
fn reap_close(runtime: &tokio::runtime::Runtime, close: &mut CloseControl) -> bool {
    if let Some(task) = close.task.as_mut() {
        if !task.is_finished() {
            return false;
        }
        close.accepted = matches!(runtime.block_on(task), Ok(Ok(())));
        close.task = None;
        close.joined = true;
    }
    true
}
fn independent_close(raw: &str) -> Result<String> {
    let binding: Binding = parse(raw)?;
    let owner = lookup(&binding)?;
    independent_close_owner(&owner)
}
fn independent_close_owner(owner: &Arc<Owner>) -> Result<String> {
    let binding = &owner.binding;
    owner.stop_admission()?;
    {
        let mut close = owner
            .close_control
            .lock()
            .map_err(|_| "Original upload close control unavailable")?;
        if owner.released.load(Ordering::Acquire) || owner.settled.load(Ordering::Acquire) {
            return Ok(
                json!({"binding":binding,"close_task_joined":close.task.is_none(),
                "close_accepted":close.accepted,"remote_workers_joined":false})
                .to_string(),
            );
        }
        if close.task.is_none() && !close.joined {
            // SAME captured client; never queue this close behind the actor's request mutex.
            let client = owner.client.clone();
            let operation = owner.binding.operation();
            close.task = Some(owner.runtime.spawn(async move {
                if let Some(session) = fixed(client.session_operation(operation).await)? {
                    fixed(client.close_session(&session.id).await)?;
                }
                Ok(())
            }));
        }
    }
    let joined = close_joined(owner)?;
    let close = owner
        .close_control
        .lock()
        .map_err(|_| "Original upload close control unavailable")?;
    Ok(
        json!({"binding":binding,"close_task_joined":joined && close.joined,
        "close_accepted":close.joined && close.accepted,"remote_workers_joined":false})
        .to_string(),
    )
}
impl Actor {
    async fn registration_current(&self) -> Result<()> {
        if self.registration.is_none()
            || fixed(self.client.app_registration_binding().await)? != self.registration
        {
            return Err("Original upload registration changed".into());
        }
        Ok(())
    }
    async fn check(&self, owner: &Owner) -> Result<()> {
        owner.active()?;
        self.registration_current().await
    }
    async fn attach(&mut self, owner: &Owner) -> Result<()> {
        owner.active()?;
        if self.registration.is_none() {
            fixed(
                self.client
                    .register_app(
                        "Shared folders",
                        super::live_folder_requester::shared_protocols(),
                    )
                    .await,
            )?;
            let actual = fixed(self.client.app_registration_binding().await)?
                .ok_or("Original upload registration missing")?;
            actual
                .validate_for(APP)
                .map_err(|_| "Original upload registration invalid")?;
            if actual.account_public_key != owner.binding.owner.account {
                return Err("Original upload account changed".into());
            }
            let devices = fixed(self.client.devices().await)?;
            if devices
                .iter()
                .filter(|d| d.current && !d.revoked && d.id == owner.binding.owner.device)
                .count()
                != 1
            {
                return Err("Original upload device changed".into());
            }
            self.registration = Some(actual);
        }
        self.check(owner).await
    }
    async fn target_current(&self, owner: &Owner) -> Result<()> {
        self.check(owner).await?;
        let target = &owner.binding.target;
        let rows = fixed(self.client.folder_exports().await)?;
        if rows.len() > 256 {
            return Err("Original upload catalog exceeds bound".into());
        }
        let matching = rows
            .iter()
            .filter(|row| {
                row.resource.key
                    == (ResourceKey {
                        app_id: target.resource.app_id.clone(),
                        resource_id: target.resource.resource_id.clone(),
                    })
                    && row.resource.public_key == target.resource.public_key
                    && row.descriptor.export_id == target.export_id
                    && row.descriptor.export_revision == target.export_revision
                    && row.descriptor.host_account == target.peer_account
                    && row.descriptor.host_device == target.peer_device
                    && row.descriptor.state == ExportState::Active
            })
            .collect::<Vec<_>>();
        if matching.len() != 1 {
            return Err("Original upload export changed".into());
        }
        matching[0]
            .validate()
            .map_err(|_| "Original upload export invalid")?;
        let access = fixed(
            self.client
                .resource_access(&target.resource.resource_id, &target.resource.public_key)
                .await,
        )?;
        if access.key.app_id != target.resource.app_id
            || access.key.resource_id != target.resource.resource_id
            || access.public_key != target.resource.public_key
            || !access.can_write
        {
            return Err("Original resource additions permission unavailable".into());
        }
        Ok(())
    }
    async fn select_profile(&mut self, owner: &Owner) -> Result<Value> {
        if self.profile.is_some() || self.open_entered {
            return Err("Original upload profile already selected".into());
        }
        self.attach(owner).await?;
        self.target_current(owner).await?;
        let offers = fixed(self.client.folder_upload_offers_with_large_chunks().await)?;
        let profile = selected_profile(&owner.binding.target, &offers)?;
        self.check(owner).await?;
        self.profile = Some(profile);
        owner.chunk_limit.store(
            u64::from(profile.limits().max_chunk_bytes),
            Ordering::Release,
        );
        Ok(json!({"profile":profile,"limits":profile.limits()}))
    }
    fn context(&self, owner: &Owner) -> Result<Value> {
        let context = self
            .requester
            .as_ref()
            .ok_or("Original upload session unavailable")?
            .context();
        Ok(
            json!({"owner":owner.binding.owner,"target":owner.binding.target,"session":context.session.id,
                "profile":self.profile.ok_or("Original upload profile missing")?,
                "limits":self.profile.ok_or("Original upload profile missing")?.limits()}),
        )
    }
    fn cursor(&self) -> Result<Value> {
        let requester = self
            .requester
            .as_ref()
            .ok_or("Original upload requester unavailable")?;
        let next = requester
            .next_request_id()
            .ok()
            .filter(|n| *n <= i64::MAX as u64);
        Ok(json!({"next_request_id":next,"uncertain_operation":requester.uncertain_operation()}))
    }
    async fn await_open(&self, owner: &Owner, id: &str, mut cursor: u64) -> Result<EventRecord> {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < end {
            self.check(owner).await?;
            for event in fixed(
                self.client
                    .wait_events(cursor, 64, Duration::from_secs(1))
                    .await,
            )? {
                if event.sequence <= cursor {
                    return Err("Original upload event cursor changed".into());
                }
                cursor = event.sequence;
                if let Event::SessionChanged(row) = &event.event
                    && row.id == id
                {
                    if row.status == SessionStatus::Open {
                        return Ok(event);
                    }
                    if matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected) {
                        return Err("Original upload session refused".into());
                    }
                }
            }
        }
        Err("Original upload Open event not observed".into())
    }
    async fn perform(&mut self, owner: &Owner, command: Command) -> Result<Value> {
        match command {
            Command::SelectProfile => self.select_profile(owner).await,
            Command::Chunk { .. } => Err("Binary upload payload missing".into()),
            Command::Open => {
                if self.open_entered {
                    return Err("Original upload Open was already entered".into());
                }
                let profile = self
                    .profile
                    .ok_or("Select the original upload profile before Open")?;
                self.attach(owner).await?;
                self.target_current(owner).await?;
                self.open_entered = true;
                let target = &owner.binding.target;
                let peer = if target.peer_account == owner.binding.owner.account {
                    Target::device(target.peer_device.clone())
                } else {
                    Target::account_device(target.peer_account.clone(), target.peer_device.clone())
                };
                let mut metadata = BTreeMap::from([
                    (
                        "centeral.live_folder.export_id".into(),
                        target.export_id.clone(),
                    ),
                    (
                        "centeral.live_folder.export_revision".into(),
                        target.export_revision.to_string(),
                    ),
                ]);
                fixed(profile.bind_metadata(&mut metadata))?;
                let before = fixed(self.client.poll_events(0, 512).await)?
                    .last()
                    .map_or(0, |e| e.sequence);
                self.check(owner).await?;
                let session = fixed(
                    self.client
                        .open_session_idempotent(
                            owner.binding.operation(),
                            peer,
                            upload::PROTOCOL,
                            SessionTransport::ReliableStream,
                            metadata,
                        )
                        .await,
                )?;
                let opened = self.await_open(owner, &session.id, before).await?;
                let Event::SessionChanged(actual) = &opened.event else {
                    return Err("Original upload Open event missing".into());
                };
                let peer = fixed(self.client.session_peer(&actual.id).await)?;
                if peer.account_public_key != target.peer_account
                    || peer.device_id != target.peer_device
                    || !peer.initiated_by_local
                {
                    return Err("Original upload peer changed".into());
                }
                let context = upload::Context {
                    registration: self
                        .registration
                        .clone()
                        .ok_or("Original upload registration missing")?,
                    session: actual.clone(),
                    peer,
                    export_id: target.export_id.clone(),
                    export_revision: target.export_revision,
                };
                self.requester = Some(fixed(
                    upload::UploadRequester::adopt_for(
                        self.endpoint.clone(),
                        context,
                        opened,
                        profile,
                    )
                    .await,
                )?);
                self.check(owner).await?;
                Ok(json!({"context":self.context(owner)?,"cursor":self.cursor()?}))
            }
            Command::Inspect => Ok(json!({"context":self.context(owner)?,"cursor":self.cursor()?})),
            Command::Request {
                operation,
                timeout_ms,
                expected_request_id,
            } => {
                if timeout_ms == 0 || timeout_ms > 30_000 {
                    return Err("Invalid upload request deadline".into());
                }
                let cleanup = matches!(
                    &operation,
                    upload::Command::Get { .. }
                        | upload::Command::Cancel { .. }
                        | upload::Command::Forget { .. }
                );
                let admission = if cleanup {
                    self.registration_current().await
                } else {
                    self.target_current(owner)
                        .await
                        .and_then(|()| owner.active())
                };
                if admission.is_err()
                    || operation
                        .validate_for(&self.profile.ok_or("Original upload profile missing")?)
                        .is_err()
                {
                    return Ok(
                        json!({"context":self.context(owner)?,"request_id":expected_request_id,
                        "reply":null,"failure":"Original upload refused before SDK entry",
                        "cursor":self.cursor()?,"sdk_entered":false}),
                    );
                }
                let requester = self
                    .requester
                    .as_mut()
                    .ok_or("Original upload requester missing")?;
                let id = fixed(requester.next_request_id())?;
                if id > i64::MAX as u64 || id != expected_request_id {
                    return Err("Original upload request identity changed".into());
                }
                // SDK deadline owns the admitted call. Stop never drops this future or its requester.
                let outcome = requester
                    .request(operation, Duration::from_millis(timeout_ms))
                    .await;
                let (reply, failure) = match outcome {
                    Ok(response) => (
                        serde_json::to_value(response.reply).map_err(|_| "Invalid upload reply")?,
                        None,
                    ),
                    Err(_) => (
                        Value::Null,
                        Some("Original upload request failed; inspect original operation"),
                    ),
                };
                Ok(
                    json!({"context":self.context(owner)?,"request_id":id,"reply":reply,
                    "failure":failure,"cursor":self.cursor()?,"sdk_entered":true}),
                )
            }
            Command::Settle => {
                owner.stop_admission()?;
                if !self.operation_retired {
                    let operation = owner.binding.operation();
                    if let Some(session) =
                        fixed(self.client.session_operation(operation.clone()).await)?
                    {
                        if !matches!(
                            session.status,
                            SessionStatus::Closed | SessionStatus::Rejected
                        ) {
                            fixed(self.client.close_session(&session.id).await)?;
                        }
                        let current = fixed(self.client.session_operation(operation).await)?
                            .ok_or("Original upload operation disappeared")?;
                        if current.id != session.id
                            || !matches!(
                                current.status,
                                SessionStatus::Closed | SessionStatus::Rejected
                            )
                        {
                            return Err("Original upload session is not closed".into());
                        }
                    }
                    fixed(
                        self.client
                            .retire_session_operations_through(
                                &owner.binding.operation.namespace,
                                owner.binding.operation.sequence,
                            )
                            .await,
                    )?;
                    self.operation_retired = true;
                    self.session_closed = true;
                }
                owner.settled.store(true, Ordering::Release);
                Ok(
                    json!({"local_session_closed":self.session_closed,"operation_retired":self.operation_retired,"remote_workers_joined":false}),
                )
            }
        }
    }
}
fn running(owner: &Owner, sequence: u64) -> Value {
    json!({"binding":owner.binding,"sequence":sequence,"state":"running","task_joined":false})
}
fn poll_owner(owner: &Arc<Owner>, sequence: u64) -> Result<Value> {
    let mut control = owner
        .control
        .lock()
        .map_err(|_| "Original task control unavailable")?;
    if sequence != control.sequence {
        return Err("Original task sequence changed".into());
    }
    if let Some(task) = control.running.as_mut() {
        if !task.handle.is_finished() {
            return Ok(running(owner, sequence));
        }
        // Retain JoinHandle in its owner while awaiting. An interrupted Java caller cannot drop it.
        let result = owner.runtime.block_on(&mut task.handle);
        let action = task.action.clone();
        let receipt = match result {
            Ok(Ok(data)) => {
                json!({"binding":owner.binding,"sequence":sequence,"state":"complete","task_joined":true,"ok":true,"data":data})
            }
            Ok(Err(error)) => {
                json!({"binding":owner.binding,"sequence":sequence,"state":"complete","task_joined":true,"ok":false,"error":error})
            }
            Err(_) => {
                owner.stopped.store(true, Ordering::Release);
                json!({"binding":owner.binding,"sequence":sequence,"state":"complete","task_joined":true,"ok":false,"error":"Original requester task failed"})
            }
        };
        control.running = None;
        control.last = Some((action, receipt.clone()));
        return Ok(receipt);
    }
    control
        .last
        .as_ref()
        .map(|(_, v)| v.clone())
        .ok_or("Original task has not been admitted".into())
}
fn selected_profile(
    target: &Selected,
    offers: &[upload::FolderUploadOffer],
) -> Result<upload::UploadProfile> {
    if offers.len() > 256 {
        return Err("Upload offer catalog exceeds bound".into());
    }
    let mut selected = None;
    for offer in offers {
        fixed(offer.validate())?;
        if offer.resource.key.app_id == target.resource.app_id
            && offer.resource.key.resource_id == target.resource.resource_id
            && offer.resource.public_key == target.resource.public_key
            && offer.descriptor.host_account == target.peer_account
            && offer.descriptor.host_device == target.peer_device
            && offer.descriptor.export_id == target.export_id
            && offer.descriptor.export_revision == target.export_revision
            && offer.descriptor.state == ExportState::Active
            && selected.replace(offer.profile).is_some()
        {
            return Err("Ambiguous original upload offer".into());
        }
    }
    // Only a successful authenticated offer query plus target_current permits Legacy.
    Ok(selected.unwrap_or(upload::UploadProfile::LegacyV1))
}
fn binary_payload(
    action: &Value,
    length: usize,
    ceiling: u64,
    read: impl FnOnce() -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let command: Command =
        serde_json::from_value(action.clone()).map_err(|_| "Invalid binary upload control")?;
    let Command::Chunk {
        operation,
        offset,
        length: declared,
        sha256,
        timeout_ms,
        expected_request_id,
    } = command
    else {
        return Err("Binary upload command required".into());
    };
    if ceiling == 0
        || ceiling > u64::from(upload::LARGE_CHUNK_BYTES)
        || length == 0
        || length as u64 > ceiling
        || length != declared
        || !hex(&sha256, 64)
        || operation == 0
        || operation > i64::MAX as u64
        || expected_request_id == 0
        || expected_request_id > i64::MAX as u64
        || offset.checked_add(length as u64).is_none()
        || timeout_ms == 0
        || timeout_ms > 30_000
    {
        return Err("Binary upload chunk exceeds original bound".into());
    }
    let bytes = read()?;
    if bytes.len() != length || hex::encode(Sha256::digest(&bytes)) != sha256 {
        return Err("Binary upload bytes changed".into());
    }
    Ok(bytes)
}
fn invoke(raw: &str) -> Result<String> {
    let call: Invocation = parse(raw)?;
    let command: Command = serde_json::from_value(call.action.clone())
        .map_err(|_| "Invalid typed requester command")?;
    if matches!(command, Command::Chunk { .. }) {
        return Err("Binary upload payload required".into());
    }
    if let Command::Request {
        operation: upload::Command::Chunk { bytes, .. },
        ..
    } = &command
        && bytes.len() > wire::MAX_CHUNK_BYTES
    {
        return Err("Legacy JSON chunk exceeds bound".into());
    }
    invoke_retained(call, None)
}
fn invoke_retained(call: Invocation, payload: Option<Vec<u8>>) -> Result<String> {
    let owner = lookup(&call.binding)?;
    if call.sequence == 0 || call.sequence > i64::MAX as u64 {
        return Err("Invalid task sequence".into());
    }
    {
        let mut control = owner
            .control
            .lock()
            .map_err(|_| "Original task control unavailable")?;
        if call.sequence == control.sequence {
            let action = control
                .running
                .as_ref()
                .map(|x| &x.action)
                .or_else(|| control.last.as_ref().map(|x| &x.0))
                .ok_or("Original task receipt missing")?;
            if action != &call.action {
                return Err("Original task sequence rebound".into());
            }
        } else {
            if call.sequence != control.sequence + 1
                || control.running.is_some()
                || owner.settled.load(Ordering::Acquire)
            {
                return Err("Original task must join before another command".into());
            }
            let command: Command = serde_json::from_value(call.action.clone())
                .map_err(|_| "Invalid typed requester command")?;
            let command = match command {
                Command::Chunk {
                    operation,
                    offset,
                    length,
                    sha256,
                    timeout_ms,
                    expected_request_id,
                } => {
                    let bytes = payload.ok_or("Original binary payload missing")?;
                    if bytes.len() != length || hex::encode(Sha256::digest(&bytes)) != sha256 {
                        return Err("Original binary chunk changed".into());
                    }
                    Command::Request {
                        operation: upload::Command::Chunk {
                            operation,
                            offset,
                            bytes,
                        },
                        timeout_ms,
                        expected_request_id,
                    }
                }
                other => {
                    if payload.is_some() {
                        return Err("Unexpected binary payload".into());
                    }
                    other
                }
            };
            if !command.cleanup()
                && !matches!(&command, Command::Request { .. })
                && owner.active().is_err()
            {
                // Reconcile an exact command whose Java return was lost before task admission. Stop has
                // closed the owner; store a terminal refusal instead of dispatching the missing operation.
                let receipt = json!({"binding":owner.binding,"sequence":call.sequence,"state":"complete","task_joined":true,"ok":false,"error":"Original requester admission closed before task dispatch"});
                control.sequence = call.sequence;
                control.last = Some((call.action, receipt.clone()));
                return Ok(receipt.to_string());
            }
            if matches!(&command, Command::Settle) && !close_joined(&owner)? {
                return Err("Original independent close task remains owned".into());
            }
            let retained = owner.clone();
            let handle = owner.runtime.spawn(async move {
                let mut actor = retained.actor.lock().await;
                actor.perform(&retained, command).await
            });
            control.sequence = call.sequence;
            control.last = None;
            control.running = Some(Running {
                action: call.action,
                handle,
            });
        }
    }
    Ok(poll_owner(&owner, call.sequence)?.to_string())
}
fn poll(raw: &str, sequence: i64) -> Result<String> {
    if sequence <= 0 {
        return Err("Invalid original task sequence".into());
    }
    let binding: Binding = parse(raw)?;
    Ok(poll_owner(&lookup(&binding)?, sequence as u64)?.to_string())
}
fn stop(raw: &str) -> Result<String> {
    let binding: Binding = parse(raw)?;
    binding.validate()?;
    let registry = owners()
        .lock()
        .map_err(|_| "Requester registry unavailable")?;
    let captured = if let Some(owner) = registry.get(&binding.owner.nonce) {
        if owner.binding != binding {
            return Err("Original requester binding changed".into());
        }
        owner.stop_admission()?;
        true
    } else {
        if registry
            .values()
            .any(|o| o.binding.capture_serial == binding.capture_serial)
        {
            return Err("Original upload capture serial belongs to another binding".into());
        }
        RETIRED_THROUGH.fetch_max(binding.capture_serial, Ordering::AcqRel);
        false
    };
    Ok(json!({"binding":binding,"captured":captured,"admission_closed":true,"task_join_claimed":false}).to_string())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseCall {
    binding: Binding,
    acknowledged: bool,
}
fn release_owner(raw: &str) -> Result<String> {
    let call: ReleaseCall = parse(raw)?;
    call.binding.validate()?;
    let mut registry = owners()
        .lock()
        .map_err(|_| "Upload owner registry unavailable")?;
    let Some(owner) = registry.get(&call.binding.owner.nonce).cloned() else {
        if call.acknowledged
            && call.binding.capture_serial <= RETIRED_THROUGH.load(Ordering::Acquire)
        {
            // Caller already persisted the exact earlier release proof. Absence is only an ACK
            // of memory cleanup, never evidence that a session or receipt was settled.
            return Ok(
                json!({"binding":call.binding,"acknowledged":true,"memory_only":true}).to_string(),
            );
        }
        return Err("Original release proof unavailable".into());
    };
    if owner.binding != call.binding {
        return Err("Original upload release binding changed".into());
    }
    let control = owner
        .control
        .lock()
        .map_err(|_| "Original upload task control unavailable")?;
    let close = owner
        .close_control
        .lock()
        .map_err(|_| "Original upload close control unavailable")?;
    if !owner.settled.load(Ordering::Acquire) || control.running.is_some() || close.task.is_some() {
        return Err("Original upload tasks/session settlement remain owned".into());
    }
    if call.acknowledged {
        if !owner.released.load(Ordering::Acquire) {
            return Err("Original release proof not acknowledged".into());
        }
        registry.remove(&call.binding.owner.nonce);
        RETIRED_THROUGH.fetch_max(call.binding.capture_serial, Ordering::AcqRel);
        Ok(json!({"binding":call.binding,"acknowledged":true,"memory_only":true}).to_string())
    } else {
        owner.released.store(true, Ordering::Release);
        Ok(json!({"binding":call.binding,"released":true,"memory_only":false}).to_string())
    }
}
fn state(raw: &str) -> Result<String> {
    let binding: Binding = parse(raw)?;
    let owner = lookup(&binding)?;
    let control = owner
        .control
        .lock()
        .map_err(|_| "Original task control unavailable")?;
    Ok(json!({"binding":binding,"admission_open":owner.active().is_ok(),"task_pending":control.running.is_some(),"settled":owner.settled.load(Ordering::Acquire)}).to_string())
}
pub(super) fn prepare_provider_shutdown(runtime: &Arc<tokio::runtime::Runtime>) -> Result<()> {
    let selected = owners()
        .lock()
        .map_err(|_| "Requester registry unavailable")?
        .values()
        .filter(|o| Arc::ptr_eq(&o.runtime, runtime))
        .cloned()
        .collect::<Vec<_>>();
    for owner in &selected {
        owner.stop_admission()?;
    }
    for owner in selected {
        if owner
            .control
            .lock()
            .map_err(|_| "Original requester control unavailable")?
            .running
            .is_some()
            || !close_joined(&owner)?
            || !owner.settled.load(Ordering::Acquire)
        {
            return Err(
                "Original folder requester task/session operation cleanup remains owned".into(),
            );
        }
    }
    Ok(())
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadOpen<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &raw).and_then(|s| capture(&s));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadInvoke<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &raw).and_then(|s| invoke(&s));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadChunk<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
    payload: JByteArray<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let result = (|| {
            let length = payload.len(env).map_err(|e| e.to_string())?;
            if length > upload::LARGE_CHUNK_BYTES as usize {
                return Err("Binary upload exceeds JNI ceiling".into());
            }
            let call: Invocation = parse(&super::rust_string(env, &raw)?)?;
            let owner = lookup(&call.binding)?;
            let bytes = binary_payload(
                &call.action,
                length,
                owner.chunk_limit.load(Ordering::Acquire),
                || env.convert_byte_array(&payload).map_err(|e| e.to_string()),
            )?;
            invoke_retained(call, Some(bytes))
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, action)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadPoll<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
    sequence: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &raw).and_then(|s| poll(&s, sequence));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadStop<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &raw).and_then(|s| stop(&s));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadState<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &raw).and_then(|s| state(&s));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadClose<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &raw).and_then(|s| independent_close(&s));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; safe implementation")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderUploadRelease<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &raw).and_then(|s| release_owner(&s));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}

#[cfg(test)]
fn wait_test_task(owner: &Owner, close: bool, end: std::time::Instant) -> Result<()> {
    let remaining = end
        .checked_duration_since(std::time::Instant::now())
        .ok_or("Upload lifecycle test deadline")?;
    owner.runtime.block_on(async {
        tokio::time::timeout(remaining, async {
            loop {
                let finished = if close {
                    owner
                        .close_control
                        .lock()
                        .map_err(|_| "Close control poisoned")?
                        .task
                        .as_ref()
                        .is_none_or(JoinHandle::is_finished)
                } else {
                    owner
                        .control
                        .lock()
                        .map_err(|_| "Control poisoned")?
                        .running
                        .as_ref()
                        .is_none_or(|t| t.handle.is_finished())
                };
                if finished {
                    return Ok(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "Upload lifecycle test wait expired")?
    })
}
#[cfg(test)]
fn settle_test_owner(owner: &Arc<Owner>, end: std::time::Instant) -> Result<()> {
    owner.stop_admission()?;
    wait_test_task(owner, false, end)?;
    let sequence = owner
        .control
        .lock()
        .map_err(|_| "Control poisoned")?
        .sequence;
    if sequence > 0 {
        poll_owner(owner, sequence)?;
    }
    wait_test_task(owner, true, end)?;
    if !close_joined(owner)? {
        return Err("Original close is not joined".into());
    }
    if !owner.settled.load(Ordering::Acquire) {
        invoke(
            &json!({"binding":owner.binding,"sequence":sequence+1,"action":{"command":"settle"}})
                .to_string(),
        )?;
        wait_test_task(owner, false, end)?;
        let receipt = poll_owner(owner, sequence + 1)?;
        if receipt.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err("Original Settle failed".into());
        }
    }
    release_owner(&json!({"binding":owner.binding,"acknowledged":false}).to_string())?;
    release_owner(&json!({"binding":owner.binding,"acknowledged":true}).to_string())?;
    Ok(())
}
/// Existing local_mobile fixture supplies the actual Provider. No remote Open, payload or receipt
/// is fabricated: this specifically exercises real local operation retirement and retained jobs.
#[cfg(test)]
pub(super) fn exercise_retirement(mobile: &mut super::MobileRuntime) -> Result<()> {
    let end = std::time::Instant::now() + Duration::from_secs(60);
    let account = mobile
        .provider_account
        .clone()
        .ok_or("Fixture account missing")?;
    let context = mobile
        .request_context_for_account(&account)?
        .ok_or("Fixture context missing")?;
    let client = fixed(Client::from_pinned_endpoint(APP, context.endpoint.clone()))?;
    let device = context.runtime.block_on(async {
        fixed(
            client
                .register_app(
                    "Shared folders",
                    super::live_folder_requester::shared_protocols(),
                )
                .await,
        )?;
        fixed(client.devices().await)?
            .into_iter()
            .find(|d| d.current && !d.revoked)
            .ok_or("Fixture device missing".to_string())
    })?;
    let namespace = format!("{:032x}", rand::random::<u128>());
    for sequence in 1..=65 {
        let serial = RETIRED_THROUGH
            .load(Ordering::Acquire)
            .checked_add(1)
            .ok_or("Test serial overflow")?;
        let binding = Binding {
            capture_serial: serial,
            owner: OwnerBinding {
                account: account.clone(),
                account_generation: 1,
                device: device.id.clone(),
                app: APP.into(),
                provider_generation: context.provider_generation.clone(),
                nonce: format!("{:032x}", rand::random::<u128>()),
            },
            target: Selected {
                peer_account: account.clone(),
                peer_device: device.id.clone(),
                resource: Resource {
                    app_id: APP.into(),
                    resource_id: "shared-folder".into(),
                    public_key: "f".repeat(64),
                },
                export_id: "export".into(),
                export_revision: 1,
            },
            operation: Operation {
                namespace: namespace.clone(),
                sequence,
            },
        };
        let raw = serde_json::to_string(&binding).map_err(|_| "Test binding encoding")?;
        if release_owner(&json!({"binding":binding,"acknowledged":true}).to_string()).is_ok() {
            return Err("Absent future ACK fabricated a release".into());
        }
        capture_with(&raw, |_| {
            mobile
                .request_context_for_account(&account)?
                .ok_or("Fixture context changed".into())
        })?;
        let owner = lookup(&binding)?;
        if release_owner(&json!({"binding":binding,"acknowledged":false}).to_string()).is_ok() {
            return Err("Unsettled owner was released".into());
        }
        if sequence == 1 {
            let (release, held) = tokio::sync::oneshot::channel();
            let client = owner.client.clone();
            let operation = binding.operation();
            owner
                .close_control
                .lock()
                .map_err(|_| "Fixture close control")?
                .task = Some(owner.runtime.spawn(async move {
                held.await
                    .map_err(|_| "Original held close cancelled".to_string())?;
                if let Some(session) = fixed(client.session_operation(operation).await)? {
                    fixed(client.close_session(&session.id).await)?;
                }
                Ok(())
            }));
            let refused = invoke(
                &json!({"binding":binding,"sequence":1,"action":{"command":"settle"}}).to_string(),
            )
            .is_err();
            // Always release the real barrier before reporting the assertion, even on failure.
            release
                .send(())
                .map_err(|_| "Original close barrier receiver lost")?;
            if !refused {
                return Err("Settle bypassed an unjoined Close task".into());
            }
        } else {
            independent_close(&raw)?;
        }
        settle_test_owner(&owner, end)?;
        if lookup(&binding).is_ok() || poll(&raw, 1).is_ok() {
            return Err("Acknowledged original owner remains executable".into());
        }
        let late = capture_with(
            &raw,
            |_| Err("Late capture attempted current lookup".into()),
        );
        if !matches!(late, Err(ref error) if error == "Original upload capture serial is retired or reused")
        {
            return Err("Late original Capture was not fenced".into());
        }
        let again: Value = serde_json::from_str(&release_owner(
            &json!({"binding":binding,"acknowledged":true}).to_string(),
        )?)
        .map_err(|_| "Memory ACK invalid")?;
        if again.get("memory_only").and_then(Value::as_bool) != Some(true) {
            return Err("Repeat ACK claimed new closure".into());
        }
        // A stale Arc cannot create a new independent close after release.
        independent_close_owner(&owner)?;
        if owner
            .close_control
            .lock()
            .map_err(|_| "Fixture close control")?
            .task
            .is_some()
        {
            return Err("Released owner recreated Close task".into());
        }
    }
    // Stop-before-capture uses the same fence, without accumulating a second 64-slot history.
    for sequence in 66..=130 {
        let serial = RETIRED_THROUGH
            .load(Ordering::Acquire)
            .checked_add(1)
            .ok_or("Test serial overflow")?;
        let binding = Binding {
            capture_serial: serial,
            owner: OwnerBinding {
                account: account.clone(),
                account_generation: 1,
                device: device.id.clone(),
                app: APP.into(),
                provider_generation: context.provider_generation.clone(),
                nonce: format!("{:032x}", rand::random::<u128>()),
            },
            target: Selected {
                peer_account: account.clone(),
                peer_device: device.id.clone(),
                resource: Resource {
                    app_id: APP.into(),
                    resource_id: "shared-folder".into(),
                    public_key: "f".repeat(64),
                },
                export_id: "export".into(),
                export_revision: 1,
            },
            operation: Operation {
                namespace: namespace.clone(),
                sequence,
            },
        };
        let raw = serde_json::to_string(&binding).map_err(|_| "Fixture binding encoding")?;
        stop(&raw)?;
        let late = capture_with(&raw, |_| {
            Err("Stopped capture reached current lookup".into())
        });
        if !matches!(late, Err(ref error) if error == "Original upload capture serial is retired or reused")
        {
            return Err("Stop-before-capture fence failed".into());
        }
    }
    prepare_provider_shutdown(&mobile.runtime)
}
#[cfg(test)]
pub(super) fn cleanup_test_runtime(runtime: &Arc<tokio::runtime::Runtime>) -> Result<()> {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    let originals = owners()
        .lock()
        .map_err(|_| "Fixture registry poisoned")?
        .values()
        .filter(|o| Arc::ptr_eq(&o.runtime, runtime))
        .cloned()
        .collect::<Vec<_>>();
    let mut first = None;
    for owner in originals {
        if let Err(error) = settle_test_owner(&owner, end)
            && first.is_none()
        {
            first = Some(error);
        }
    }
    first.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn binary_chunk_bounds_are_checked_before_java_payload_copy() {
        let bytes = vec![255u8; upload::LARGE_CHUNK_BYTES as usize];
        let action = json!({"command":"chunk","operation":1,"offset":0,"length":bytes.len(),
            "sha256":hex::encode(Sha256::digest(&bytes)),"timeout_ms":1000,"expected_request_id":2});
        assert!(action.to_string().len() < 512);
        assert_eq!(
            binary_payload(
                &action,
                bytes.len(),
                u64::from(upload::LARGE_CHUNK_BYTES),
                || Ok(bytes.clone())
            )
            .unwrap(),
            bytes
        );
        for (length, ceiling) in [
            (bytes.len() + 1, 65503),
            (bytes.len(), 8192),
            (bytes.len(), 0),
        ] {
            assert!(
                binary_payload(&action, length, ceiling, || panic!(
                    "Rejected payload was copied"
                ))
                .is_err()
            );
        }
        let mut changed = action.clone();
        changed["length"] = json!(1);
        assert!(
            binary_payload(&changed, bytes.len(), 65503, || panic!(
                "Changed length was copied"
            ))
            .is_err()
        );
        assert!(binary_payload(&action, bytes.len(), 65503, || Ok(vec![0; bytes.len()])).is_err());
        assert!(binary_payload(&action, bytes.len(), 65503, || Ok(vec![255; 1])).is_err());
    }
    fn authenticated_offer_selection_matches_the_complete_target_and_rejects_ambiguity() {
        use centeral_sdk::live_folder_catalog::ExportDescriptor;
        use centeral_sdk::protocol::{ResourceKind, ResourceRecord};
        let target = Selected {
            peer_account: "a".repeat(64),
            peer_device: "b".repeat(64),
            resource: Resource {
                app_id: APP.into(),
                resource_id: "folder".into(),
                public_key: "c".repeat(64),
            },
            export_id: "original".into(),
            export_revision: 7,
        };
        let offer = upload::FolderUploadOffer {
            resource: ResourceRecord {
                key: ResourceKey {
                    app_id: APP.into(),
                    resource_id: "folder".into(),
                },
                display_name: "Folder".into(),
                kind: ResourceKind::BlobStore,
                public_key: "c".repeat(64),
                metadata: BTreeMap::new(),
            },
            descriptor: ExportDescriptor {
                version: 1,
                export_id: "original".into(),
                export_revision: 7,
                protocol: wire::PROTOCOL.into(),
                host_account: "a".repeat(64),
                host_device: "b".repeat(64),
                resource_public_key: "c".repeat(64),
                root: wire::ROOT_HANDLE.into(),
                state: ExportState::Active,
            },
            profile: upload::UploadProfile::large_chunks(),
        };
        assert_eq!(
            selected_profile(&target, std::slice::from_ref(&offer)).unwrap(),
            offer.profile
        );
        assert_eq!(
            selected_profile(&target, &[]).unwrap(),
            upload::UploadProfile::LegacyV1
        );
        assert!(selected_profile(&target, &[offer.clone(), offer.clone()]).is_err());
        for field in [
            "peer_account",
            "peer_device",
            "export_id",
            "export_revision",
            "app_id",
            "resource_id",
            "public_key",
        ] {
            let mut other = target.clone();
            match field {
                "peer_account" => other.peer_account = "d".repeat(64),
                "peer_device" => other.peer_device = "d".repeat(64),
                "export_id" => other.export_id = "other".into(),
                "export_revision" => other.export_revision += 1,
                "app_id" => other.resource.app_id = "other.app".into(),
                "resource_id" => other.resource.resource_id = "other".into(),
                _ => other.resource.public_key = "d".repeat(64),
            }
            assert_eq!(
                selected_profile(&other, std::slice::from_ref(&offer)).unwrap(),
                upload::UploadProfile::LegacyV1
            );
        }
        let mut stopped = offer.clone();
        stopped.descriptor.state = ExportState::Stopped;
        assert_eq!(
            selected_profile(&target, &[stopped]).unwrap(),
            upload::UploadProfile::LegacyV1
        );
        let mut malformed = offer;
        malformed.descriptor.resource_public_key = "d".repeat(64);
        assert!(selected_profile(&target, &[malformed]).is_err());
    }
    #[test]
    fn original_close_handle_remains_owned_until_real_completion() {
        binary_chunk_bounds_are_checked_before_java_payload_copy();
        authenticated_offer_selection_matches_the_complete_target_and_rejects_ambiguity();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let mut close = CloseControl {
            task: Some(runtime.spawn(async move {
                held.await
                    .map_err(|_| "Owned close barrier failed".to_string())?;
                Ok(())
            })),
            joined: false,
            accepted: false,
        };
        assert!(!reap_close(&runtime, &mut close));
        assert!(close.task.is_some());
        assert!(!close.joined && !close.accepted);
        release.send(()).unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !close.task.as_ref().unwrap().is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
        assert!(reap_close(&runtime, &mut close));
        assert!(close.task.is_none() && close.joined && close.accepted);
        // Local Close acceptance remains separate from Settle and remote operation receipts.
        assert!(reap_close(&runtime, &mut close));
    }
}
