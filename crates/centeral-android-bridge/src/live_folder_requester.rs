//! Retained Android requester on one captured MobileRequest. No endpoint is serialized or
//! rediscovered. Each async command is retained before returning and its JoinHandle is reaped.
#![deny(unsafe_code)]
use centeral_sdk::app_unregister::AppRegistrationBinding;
use centeral_sdk::live_folder as wire;
use centeral_sdk::live_folder_catalog::ExportState;
use centeral_sdk::live_folder_request::{
    FolderRequester, RequestContext, RequestOperation, RequestStop,
};
use centeral_sdk::protocol::{
    Event, EventRecord, ExpectedResourceIdentity, GroupAccessSnapshot, ResourceKey, ResourceKind,
    ResourceRecord, SessionOperationId, SessionStatus, SessionTransport, Target,
};
use centeral_sdk::{Client, Endpoint};
use jni::objects::{JClass, JString};
use jni::sys::{jlong, jstring};
use jni::{Env, EnvUnowned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

const APP: &str = "centeral.shared-folders";
/// Stable registration for all new Android Shared-folders owners. Existing bindings never rebind.
pub(super) fn shared_protocols() -> Vec<String> {
    vec![
        wire::PROTOCOL.into(),
        centeral_sdk::live_folder_upload::PROTOCOL.into(),
    ]
}
const MAX_OWNERS: usize = 64;
const MAX_CONTROL: usize = 8192;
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
    owner: OwnerBinding,
    target: Option<Selected>,
    operation: Operation,
}
impl Binding {
    fn validate(&self) -> Result<()> {
        let b = &self.owner;
        if !hex(&b.account, 64)
            || !hex(&b.device, 64)
            || !hex(&b.provider_generation, 64)
            || !hex(&b.nonce, 32)
            || b.app != APP
            || b.account_generation > i64::MAX as u64
            || self.operation.namespace != b.nonce
            || self.operation.sequence != 1
        {
            return Err("Invalid original Android folder requester".into());
        }
        if let Some(t) = &self.target {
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
    Catalog,
    DraftResource {
        resource_id: String,
        label: String,
    },
    DraftGroups,
    DraftShare {
        group_id: String,
        revision: String,
    },
    Open,
    Request {
        operation: RequestOperation,
        timeout_ms: u64,
    },
    Acknowledge {
        request_id: u64,
    },
    Settle,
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
    client: Client,
    registration: Option<AppRegistrationBinding>,
    requester: Option<FolderRequester>,
    host_resource: Option<ResourceRecord>,
    host_resource_entered: bool,
    host_groups: BTreeMap<String, GroupAccessSnapshot>,
    host_share_entered: bool,
    open_entered: bool,
    session_closed: bool,
    operation_retired: bool,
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
    stop: Mutex<Option<RequestStop>>,
    actor: AsyncMutex<Actor>,
    control: Mutex<Control>,
    settled: AtomicBool,
}
static OWNERS: OnceLock<Mutex<BTreeMap<String, Arc<Owner>>>> = OnceLock::new();
// Always acquired after OWNERS. A Stop before capture must fence a delayed JNI capture too.
static STOPPED_UNCAPTURED: OnceLock<Mutex<BTreeMap<String, Binding>>> = OnceLock::new();
fn stopped_uncaptured() -> &'static Mutex<BTreeMap<String, Binding>> {
    STOPPED_UNCAPTURED.get_or_init(|| Mutex::new(BTreeMap::new()))
}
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
    let binding: Binding = parse(raw)?;
    binding.validate()?;
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    let mut registry = owners()
        .lock()
        .map_err(|_| "Requester registry unavailable")?;
    if let Some(old) = registry.get(&binding.owner.nonce) {
        if old.binding != binding {
            return Err("Requester nonce rebound".into());
        }
        return Ok(json!({"binding":binding,"captured":true}).to_string());
    }
    let stopped = stopped_uncaptured()
        .lock()
        .map_err(|_| "Requester stop receipts unavailable")?;
    if stopped.contains_key(&binding.owner.nonce) {
        return Err("Original requester was stopped before capture".into());
    }
    if registry.len() + stopped.len() >= MAX_OWNERS {
        return Err("Original requester receipts retained at capacity".into());
    }
    let context = {
        let mut guard = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        let mobile = guard.as_mut().ok_or("Provider has not been bootstrapped")?;
        mobile
            .request_context_for_account(&binding.owner.account)?
            .ok_or("Original requester account changed")?
    };
    if context.provider_generation != binding.owner.provider_generation
        || *context.shutdown.borrow()
        || context.shutdown.has_changed().is_err()
    {
        return Err("Original requester Provider changed".into());
    }
    let client = fixed(Client::from_pinned_endpoint(APP, context.endpoint.clone()))?;
    let owner = Arc::new(Owner {
        binding: binding.clone(),
        runtime: context.runtime,
        shutdown: context.shutdown,
        stopped: AtomicBool::new(false),
        stop: Mutex::new(None),
        actor: AsyncMutex::new(Actor {
            endpoint: context.endpoint,
            client,
            registration: None,
            requester: None,
            host_resource: None,
            host_resource_entered: false,
            host_groups: BTreeMap::new(),
            host_share_entered: false,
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
    });
    registry.insert(binding.owner.nonce.clone(), owner);
    Ok(json!({"binding":binding,"captured":true}).to_string())
}
fn identity(account: &str, generation: i64) -> Result<String> {
    if !hex(account, 64) || generation < 0 {
        return Err("Invalid original account capture".into());
    }
    let context = {
        let _lifecycle = super::MOBILE_LIFECYCLE
            .lock()
            .map_err(|_| "Mobile lifecycle unavailable")?;
        let mut guard = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        guard
            .as_mut()
            .ok_or("Provider has not been bootstrapped")?
            .request_context_for_account(account)?
            .ok_or("Original account changed")?
    };
    if *context.shutdown.borrow() || context.shutdown.has_changed().is_err() {
        return Err("Original Provider is stopping".into());
    }
    let client = fixed(Client::from_pinned_endpoint(APP, context.endpoint.clone()))?;
    // Read-only observation. The caller retains its command Job until this synchronous JNI call
    // returns; no app registration, session operation or filesystem effect occurs here.
    let devices = context.runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), client.devices())
            .await
            .map_err(|_| "Original device observation timed out".to_string())
            .and_then(fixed)
    })?;
    if *context.shutdown.borrow() || context.shutdown.has_changed().is_err() {
        return Err("Original Provider stopped during capture".into());
    }
    let current = devices
        .iter()
        .filter(|d| d.current && !d.revoked)
        .collect::<Vec<_>>();
    if current.len() != 1 || !hex(&current[0].id, 64) {
        return Err("Original current device is unavailable".into());
    }
    Ok(json!({"account":account,"account_generation":generation,"device":current[0].id,"provider_generation":context.provider_generation,"app":APP}).to_string())
}
impl Owner {
    fn stop_admission(&self) -> Result<()> {
        self.stopped.store(true, Ordering::Release);
        if let Some(stop) = self
            .stop
            .lock()
            .map_err(|_| "Original Stop alias unavailable")?
            .as_ref()
        {
            stop.stop_admission()
        }
        Ok(())
    }
    fn active(&self) -> Result<()> {
        if self.stopped.load(Ordering::Acquire)
            || *self.shutdown.borrow()
            || self.shutdown.has_changed().is_err()
        {
            Err("Original requester admission closed".into())
        } else {
            Ok(())
        }
    }
}
impl Actor {
    async fn attach(&mut self, owner: &Owner) -> Result<()> {
        owner.active()?;
        if self.registration.is_none() {
            fixed(
                self.client
                    .register_app("Shared folders", shared_protocols())
                    .await,
            )?;
            let actual = fixed(self.client.app_registration_binding().await)?
                .ok_or("Original app registration missing")?;
            actual
                .validate_for(APP)
                .map_err(|_| "Original app registration invalid")?;
            if actual.account_public_key != owner.binding.owner.account {
                return Err("Original registration account changed".into());
            }
            let devices = fixed(self.client.devices().await)?;
            if devices
                .iter()
                .filter(|d| d.current && !d.revoked && d.id == owner.binding.owner.device)
                .count()
                != 1
            {
                return Err("Original requester device changed".into());
            }
            self.registration = Some(actual);
        }
        self.check(owner).await
    }
    async fn check(&self, owner: &Owner) -> Result<()> {
        owner.active()?;
        if self.registration.is_none()
            || fixed(self.client.app_registration_binding().await)? != self.registration
        {
            return Err("Original requester registration changed".into());
        }
        Ok(())
    }
    async fn target_current(&self, owner: &Owner) -> Result<()> {
        self.check(owner).await?;
        let target = owner
            .binding
            .target
            .as_ref()
            .ok_or("No original export selected")?;
        let rows = fixed(self.client.folder_exports().await)?;
        if rows.len() > 256 {
            return Err("Folder catalog exceeds bounded admission".into());
        }
        let found = rows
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
        if found.len() != 1 {
            return Err("Original export advertisement changed".into());
        }
        found[0]
            .validate()
            .map_err(|_| "Invalid original export descriptor")?;
        let access = fixed(
            self.client
                .resource_access(&target.resource.resource_id, &target.resource.public_key)
                .await,
        )?;
        if access.key.app_id != target.resource.app_id
            || access.key.resource_id != target.resource.resource_id
            || access.public_key != target.resource.public_key
            || !access.can_read
        {
            return Err("Original export read access unavailable".into());
        }
        Ok(())
    }
    fn context(&self, owner: &Owner) -> Result<Value> {
        let original = self
            .requester
            .as_ref()
            .ok_or("Original authenticated requester unavailable")?
            .context();
        let target = owner
            .binding
            .target
            .as_ref()
            .ok_or("No original export selected")?;
        Ok(
            json!({"owner":owner.binding.owner,"peer_account":original.peer.account_public_key,"peer_device":original.peer.device_id,
   "resource":target.resource,"session":original.session.id,"export_id":original.export_id,"export_revision":original.export_revision}),
        )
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
                    return Err("Original event cursor did not advance".into());
                }
                cursor = event.sequence;
                if let Event::SessionChanged(session) = &event.event
                    && session.id == id
                {
                    if session.status == SessionStatus::Open {
                        return Ok(event);
                    }
                    if matches!(
                        session.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    ) {
                        return Err("Original session refused or closed".into());
                    }
                }
            }
        }
        Err("Original session Open event not observed in bound".into())
    }
    async fn perform(&mut self, owner: &Owner, command: Command) -> Result<Value> {
        match command {
            Command::Catalog => {
                if owner.binding.target.is_some() || self.open_entered {
                    return Err("Catalog owner is separate from a selected session".into());
                }
                self.attach(owner).await?;
                let rows = fixed(self.client.folder_exports().await)?;
                if rows.len() > 256 {
                    return Err("Folder catalog exceeds bound".into());
                }
                for row in &rows {
                    row.validate().map_err(|_| "Invalid catalog row")?;
                }
                Ok(
                    json!({"owner":owner.binding.owner,"registration":self.registration,"entries":rows}),
                )
            }
            Command::DraftResource { resource_id, label } => {
                if owner.binding.target.is_some()
                    || self.open_entered
                    || self.host_resource_entered
                    || resource_id != format!("shared-folder-{}", owner.binding.owner.nonce)
                    || label.trim().is_empty()
                    || label.len() > 255
                    || label.chars().any(char::is_control)
                {
                    return Err("Invalid or already entered original folder resource draft".into());
                }
                self.attach(owner).await?;
                if fixed(self.client.list_resources().await)?
                    .iter()
                    .any(|r| r.key.app_id == APP && r.key.resource_id == resource_id)
                {
                    return Err(
                        "Original folder draft resource already exists; no overwrite".into(),
                    );
                }
                self.check(owner).await?;
                // The caller's exact command was durably recorded before dispatch. A lost result
                // retains this original task; neither registration nor ACL is blindly retried.
                self.host_resource_entered = true;
                let row = fixed(
                    self.client
                        .register_resource(
                            resource_id.clone(),
                            label.clone(),
                            ResourceKind::BlobStore,
                            BTreeMap::new(),
                        )
                        .await,
                )?;
                if row.key.app_id != APP
                    || row.key.resource_id != resource_id
                    || row.display_name != label
                    || row.kind != ResourceKind::BlobStore
                    || !row.metadata.is_empty()
                    || !hex(&row.public_key, 64)
                {
                    return Err("Registered original folder resource changed".into());
                }
                self.host_resource = Some(row.clone());
                self.check(owner).await?;
                Ok(json!({"owner":owner.binding.owner,"resource":row}))
            }
            Command::DraftGroups => {
                if owner.binding.target.is_some()
                    || self.open_entered
                    || self.host_resource.is_none()
                    || self.host_share_entered
                {
                    return Err("Original folder draft is not reviewable".into());
                }
                self.check(owner).await?;
                let groups = fixed(self.client.groups().await)?;
                if groups.len() > 128 {
                    return Err("Folder recipient review exceeds bound".into());
                }
                let mut reviewed = BTreeMap::new();
                for group in groups {
                    if !group.members.iter().any(|member| {
                        member.public_key == owner.binding.owner.account && member.role.can_admin()
                    }) {
                        continue;
                    }
                    let actual = fixed(self.client.group_access_snapshot(&group.id).await)?;
                    if actual.group.id != group.id
                        || actual.group.members.len() > 256
                        || !actual.group.members.iter().any(|member| {
                            member.public_key == owner.binding.owner.account
                                && member.role.can_admin()
                        })
                    {
                        return Err("Folder recipient group changed during review".into());
                    }
                    reviewed.insert(group.id, actual);
                }
                self.check(owner).await?;
                self.host_groups = reviewed;
                Ok(
                    json!({"owner":owner.binding.owner,"groups":self.host_groups.values().collect::<Vec<_>>()}),
                )
            }
            Command::DraftShare { group_id, revision } => {
                if owner.binding.target.is_some() || self.open_entered || self.host_share_entered {
                    return Err("Original folder recipients already entered".into());
                }
                let group = self
                    .host_groups
                    .get(&group_id)
                    .ok_or("No exact reviewed recipient group")?;
                if group.revision != revision {
                    return Err("Reviewed recipient group revision changed".into());
                }
                let resource = self
                    .host_resource
                    .clone()
                    .ok_or("Original folder resource missing")?;
                self.check(owner).await?;
                self.host_share_entered = true;
                fixed(
                    self.client
                        .share_resources_if_current(
                            &group_id,
                            &revision,
                            &[ExpectedResourceIdentity {
                                resource_id: resource.key.resource_id.clone(),
                                expected_public_key: resource.public_key.clone(),
                            }],
                        )
                        .await,
                )?;
                self.check(owner).await?;
                Ok(
                    json!({"owner":owner.binding.owner,"resource":resource,"group_id":group_id,"reviewed_revision":revision,"shared":true}),
                )
            }
            Command::Open => {
                if self.open_entered || self.requester.is_some() {
                    return Err("Original session open is not replayable".into());
                }
                self.open_entered = true;
                self.attach(owner).await?;
                self.target_current(owner).await?;
                let target = owner
                    .binding
                    .target
                    .as_ref()
                    .ok_or("No original export selected")?;
                let peer = if target.peer_account == owner.binding.owner.account {
                    Target::device(target.peer_device.clone())
                } else {
                    Target::account_device(target.peer_account.clone(), target.peer_device.clone())
                };
                let metadata = BTreeMap::from([
                    (
                        "centeral.live_folder.export_id".into(),
                        target.export_id.clone(),
                    ),
                    (
                        "centeral.live_folder.export_revision".into(),
                        target.export_revision.to_string(),
                    ),
                ]);
                let before = fixed(self.client.poll_events(0, 512).await)?
                    .last()
                    .map_or(0, |e| e.sequence);
                self.check(owner).await?;
                let session = fixed(
                    self.client
                        .open_session_idempotent(
                            owner.binding.operation(),
                            peer,
                            wire::PROTOCOL,
                            SessionTransport::ReliableStream,
                            metadata,
                        )
                        .await,
                )?;
                let opened = self.await_open(owner, &session.id, before).await?;
                let Event::SessionChanged(actual) = &opened.event else {
                    return Err("Original Open event missing".into());
                };
                let peer = fixed(self.client.session_peer(&actual.id).await)?;
                if peer.account_public_key != target.peer_account
                    || peer.device_id != target.peer_device
                    || !peer.initiated_by_local
                {
                    return Err("Original authenticated peer changed".into());
                }
                let context = RequestContext {
                    registration: self
                        .registration
                        .clone()
                        .ok_or("Original registration unavailable")?,
                    session: actual.clone(),
                    peer,
                    export_id: target.export_id.clone(),
                    export_revision: target.export_revision,
                };
                let requester =
                    fixed(FolderRequester::adopt(self.endpoint.clone(), context, opened).await)?;
                *owner
                    .stop
                    .lock()
                    .map_err(|_| "Original Stop alias unavailable")? =
                    Some(requester.stop_handle());
                self.requester = Some(requester);
                self.check(owner).await?;
                Ok(json!({"context":self.context(owner)?}))
            }
            Command::Request {
                operation,
                timeout_ms,
            } => {
                if timeout_ms == 0 || timeout_ms > 30_000 {
                    return Err("Invalid bounded requester deadline".into());
                }
                self.target_current(owner).await?;
                let (id, results) = fixed(
                    self.requester
                        .as_mut()
                        .ok_or("No original requester")?
                        .request(operation, Duration::from_millis(timeout_ms))
                        .await,
                )?;
                self.check(owner).await?;
                Ok(json!({"context":self.context(owner)?,"request_id":id,"results":results}))
            }
            Command::Acknowledge { request_id } => {
                self.check(owner).await?;
                fixed(
                    self.requester
                        .as_mut()
                        .ok_or("No original requester")?
                        .acknowledge(request_id),
                )?;
                Ok(json!({"context":self.context(owner)?,"acknowledged_request":request_id}))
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
                            .ok_or("Original session operation disappeared")?;
                        if current.id != session.id
                            || !matches!(
                                current.status,
                                SessionStatus::Closed | SessionStatus::Rejected
                            )
                        {
                            return Err("Original local session has not settled".into());
                        }
                    }
                    // All prior admitted tasks are joined before this command can start. Retirement fences a
                    // delayed original Open even when its earlier result was unknown/None; no replacement opens.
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
fn invoke(raw: &str) -> Result<String> {
    let call: Invocation = parse(raw)?;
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
            if !matches!(&command, Command::Settle) && owner.active().is_err() {
                // Reconcile an exact command whose Java return was lost before task admission. Stop has
                // closed the owner; store a terminal refusal instead of dispatching the missing operation.
                let receipt = json!({"binding":owner.binding,"sequence":call.sequence,"state":"complete","task_joined":true,"ok":false,"error":"Original requester admission closed before task dispatch"});
                control.sequence = call.sequence;
                control.last = Some((call.action, receipt.clone()));
                return Ok(receipt.to_string());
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
        let mut stopped = stopped_uncaptured()
            .lock()
            .map_err(|_| "Requester stop receipts unavailable")?;
        if let Some(original) = stopped.get(&binding.owner.nonce) {
            if original != &binding {
                return Err("Original stopped requester binding changed".into());
            }
        } else {
            if registry.len() + stopped.len() >= MAX_OWNERS {
                return Err("Original requester receipts retained at capacity".into());
            }
            stopped.insert(binding.owner.nonce.clone(), binding.clone());
        }
        false
    };
    Ok(json!({"binding":binding,"captured":captured,"admission_closed":true,"task_join_claimed":false}).to_string())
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
            || !owner.settled.load(Ordering::Acquire)
        {
            return Err(
                "Original folder requester task/session operation cleanup remains owned".into(),
            );
        }
    }
    Ok(())
}
#[expect(unsafe_code, reason = "Required JNI export; safe implementation")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderRequesterOpen<
    'a,
>(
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
#[expect(unsafe_code, reason = "Required JNI export; safe implementation")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderRequesterInvoke<
    'a,
>(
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
#[expect(unsafe_code, reason = "Required JNI export; safe implementation")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderRequesterPoll<
    'a,
>(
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
#[expect(unsafe_code, reason = "Required JNI export; safe implementation")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderRequesterStop<
    'a,
>(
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
#[expect(unsafe_code, reason = "Required JNI export; safe implementation")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderRequesterState<
    'a,
>(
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
#[expect(unsafe_code, reason = "Required JNI export; safe implementation")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLiveFolderRequesterIdentity<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    generation: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let action = |env: &mut Env<'a>| {
        let r = super::rust_string(env, &account).and_then(|s| identity(&s, generation));
        super::java_string(env, r)
    };
    super::jni_entry(&mut env, action)
}
