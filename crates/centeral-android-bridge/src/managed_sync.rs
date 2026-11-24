//! Private first-party bridge to ServiceRuntime's opaque managed-folder controller.
//! No IPC Request, arbitrary app impersonation, endpoint or credential is accepted.
#![deny(unsafe_code)]
use centeral::service::{
    ManagedSyncController, ManagedSyncCursor, ManagedSyncCycle, ManagedSyncCycleReceipt,
    ManagedSyncOperation, ManagedSyncRecovery, ManagedSyncReply,
};
use centeral_sdk::managed_sync::{ManagedSyncMode, ManagedSyncRequestRecord};
use centeral_sdk::protocol::Response;
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[path = "managed_sync_peer.rs"]
mod peer;

const MAX_OWNERS: usize = 64;
const MAX_CONTROL_BYTES: usize = 1024 * 1024;
const MAX_REPLY_BYTES: usize = 2 * 1024 * 1024;
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    account: String,
    account_generation: u64,
    provider_generation: String,
    nonce: String,
}
impl Binding {
    fn validate(&self) -> Result<(), String> {
        if !lower_hex(&self.account, 64)
            || !lower_hex(&self.provider_generation, 64)
            || !lower_hex(&self.nonce, 32)
            || self.account_generation > i64::MAX as u64
        {
            return Err("Invalid managed Android owner".into());
        }
        Ok(())
    }
}
fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}
fn error(response: Response) -> String {
    match response {
        Response::Error { code, message } => format!("{code}: {message}"),
        _ => "Unexpected managed controller response".into(),
    }
}
fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, String> {
    if raw.len() > MAX_CONTROL_BYTES {
        return Err("Managed control exceeds limit".into());
    }
    serde_json::from_str(raw).map_err(|_| "Invalid managed control shape".into())
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    app_id: String,
    namespace: String,
    sequence: u64,
}
#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    List {
        after: Option<Page>,
        limit: usize,
    },
    Approve {
        expected: ManagedSyncRequestRecord,
        attachment_id: String,
        mode: ManagedSyncMode,
    },
    Begin {
        expected: ManagedSyncRequestRecord,
    },
    Execute {
        cycle_nonce: String,
        operation: Operation,
    },
    Finish {
        cycle_nonce: String,
        cleanup_error: Option<String>,
        #[serde(default)]
        completion: Option<Value>,
    },
    Pause {
        expected: ManagedSyncRequestRecord,
    },
    Resume {
        expected: ManagedSyncRequestRecord,
        mode: ManagedSyncMode,
    },
    Stop {
        expected: ManagedSyncRequestRecord,
    },
    Decline {
        expected: ManagedSyncRequestRecord,
    },
    RecoveryReceipt {
        expected: ManagedSyncRequestRecord,
    },
    Recover {
        expected: ManagedSyncRequestRecord,
        receipt: ManagedSyncCycleReceipt,
    },
    ValidateRecovery {
        cycle_nonce: String,
    },
    CompletedCycle {
        receipt: ManagedSyncCycleReceipt,
    },
    AcknowledgeCycleCompletion {
        receipt: ManagedSyncCycleReceipt,
    },
    Release,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Bundle,
    FileGetRange {
        path: String,
        offset: u64,
        length: u32,
    },
    FilePut {
        path: String,
        bytes: Vec<u8>,
    },
    ManifestGetRange {
        offset: u64,
        length: u32,
        expected_hash: Option<String>,
    },
    EntriesRead {
        start: u64,
        limit: u32,
    },
    EntriesAppend {
        entry: Vec<u8>,
    },
}
impl Operation {
    fn checked(self) -> Result<ManagedSyncOperation, String> {
        Ok(match self {
            Self::Bundle => ManagedSyncOperation::Bundle,
            Self::FileGetRange {
                path,
                offset,
                length,
            } => {
                bounds(offset, length)?;
                ManagedSyncOperation::FileGetRange {
                    path,
                    offset,
                    length,
                }
            }
            Self::FilePut { path, bytes } => {
                if bytes.len() > 32768 {
                    return Err("Managed chunk exceeds limit".into());
                }
                ManagedSyncOperation::FilePut { path, bytes }
            }
            Self::ManifestGetRange {
                offset,
                length,
                expected_hash,
            } => {
                bounds(offset, length)?;
                ManagedSyncOperation::ManifestGetRange {
                    offset,
                    length,
                    expected_hash,
                }
            }
            Self::EntriesRead { start, limit } => {
                if start > i64::MAX as u64 || !(1..=64).contains(&limit) {
                    return Err("Invalid managed log range".into());
                }
                ManagedSyncOperation::EntriesRead { start, limit }
            }
            Self::EntriesAppend { entry } => {
                if entry.len() > 32768 {
                    return Err("Managed log entry exceeds limit".into());
                }
                ManagedSyncOperation::EntriesAppend { entry }
            }
        })
    }
}
fn bounds(offset: u64, length: u32) -> Result<(), String> {
    if offset > i64::MAX as u64 || !(1..=32768).contains(&length) {
        Err("Invalid managed value range".into())
    } else {
        Ok(())
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    binding: Binding,
    sequence: u64,
    action: Value,
}
enum PlatformOwner {
    Cycle(Box<ManagedSyncCycle>),
    Recovery {
        owner: Box<ManagedSyncRecovery>,
        receipt: Box<ManagedSyncCycleReceipt>,
    },
}
impl PlatformOwner {
    fn receipt(&self) -> &ManagedSyncCycleReceipt {
        match self {
            Self::Cycle(c) => c.receipt(),
            Self::Recovery { receipt, .. } => receipt,
        }
    }
}
struct State {
    controller: Option<ManagedSyncController>,
    sequence: u64,
    last: Option<(Value, Value)>,
    platform: Option<PlatformOwner>,
    release_admitted: Option<(u64, Value)>,
    released: bool,
}
struct Owner {
    binding: Binding,
    instance: String,
    runtime: Arc<tokio::runtime::Runtime>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    closed: AtomicBool,
    peer: peer::Lane,
    state: Mutex<State>,
}
static OWNERS: OnceLock<Mutex<BTreeMap<String, Arc<Owner>>>> = OnceLock::new();
fn owners() -> &'static Mutex<BTreeMap<String, Arc<Owner>>> {
    OWNERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}
fn lookup(binding: &Binding) -> Result<Arc<Owner>, String> {
    let registry = owners()
        .lock()
        .map_err(|_| "Managed owner registry unavailable")?;
    let owner = registry
        .get(&binding.nonce)
        .ok_or("Managed owner is not retained")?;
    if owner.binding != *binding {
        return Err("Managed owner binding changed".into());
    }
    Ok(owner.clone())
}
fn open(raw: &str) -> Result<String, String> {
    let binding: Binding = parse(raw)?;
    binding.validate()?;
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    let mut registry = owners()
        .lock()
        .map_err(|_| "Managed owner registry unavailable")?;
    if let Some(owner) = registry.get(&binding.nonce) {
        if owner.binding != binding {
            return Err("Managed owner nonce was rebound".into());
        }
        return Ok(json!({"binding":binding,"provider_instance":owner.instance,"closed":owner.closed.load(Ordering::Acquire)}).to_string());
    }
    if registry.len() >= MAX_OWNERS {
        return Err(
            "Managed owner receipt capacity reached; retained owners were not evicted".into(),
        );
    }
    let (context, controller) = {
        let mut guard = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        let mobile = guard.as_mut().ok_or("Centeral has not been bootstrapped")?;
        let context = mobile
            .request_context_for_account(&binding.account)?
            .ok_or("Managed account changed")?;
        if context.provider_generation != binding.provider_generation {
            return Err("Managed Provider changed".into());
        }
        let controller = mobile
            .provider
            .as_ref()
            .ok_or("Provider is not running")?
            .managed_sync_controller();
        (context, controller)
    };
    if *context.shutdown.borrow() || context.shutdown.has_changed().is_err() {
        return Err("Managed Provider is stopping".into());
    }
    let instance = controller
        .provider_instance()
        .map_err(|response| error(*response))?;
    let owner = Arc::new(Owner {
        binding: binding.clone(),
        instance: instance.clone(),
        runtime: context.runtime,
        shutdown: context.shutdown,
        closed: AtomicBool::new(false),
        peer: peer::Lane::default(),
        state: Mutex::new(State {
            controller: Some(controller),
            sequence: 0,
            last: None,
            platform: None,
            release_admitted: None,
            released: false,
        }),
    });
    registry.insert(binding.nonce.clone(), owner);
    Ok(json!({"binding":binding,"provider_instance":instance,"closed":false}).to_string())
}
fn check_record(owner: &Owner, record: &ManagedSyncRequestRecord) -> Result<(), String> {
    if record.intent.expected_account != owner.binding.account
        || record.revision > i64::MAX as u64
        || record.operation_id.sequence == 0
        || record.operation_id.sequence > i64::MAX as u64
    {
        return Err("Managed request does not match the exact Android owner".into());
    }
    record
        .intent
        .validate_for(&record.app_id)
        .map_err(|_| "Invalid managed request bundle".to_string())
}
fn no_platform(state: &State) -> Result<(), String> {
    if state.platform.is_some() {
        Err("Finish the actual platform worker before changing managed admission".into())
    } else {
        Ok(())
    }
}
async fn perform(owner: &Owner, state: &mut State, command: Command) -> Result<Value, String> {
    // Cleanup-only recovery, Finish and Release remain available after admission closes. Nothing starts
    // new work on a replacement Provider, even when it has the same account/path.
    if !matches!(
        &command,
        Command::Finish { .. }
            | Command::RecoveryReceipt { .. }
            | Command::Recover { .. }
            | Command::ValidateRecovery { .. }
            | Command::CompletedCycle { .. }
            | Command::AcknowledgeCycleCompletion { .. }
            | Command::Release
    ) && (owner.closed.load(Ordering::Acquire)
        || *owner.shutdown.borrow()
        || owner.shutdown.has_changed().is_err())
    {
        return Err("Original managed Provider admission is closed".into());
    }
    let controller = state
        .controller
        .as_ref()
        .ok_or("Managed controller was released")?
        .clone();
    match command {
        Command::List { after, limit } => {
            if !(1..=8).contains(&limit) {
                return Err("Managed page limit must be 1..8".into());
            }
            let after = after.map(|p| ManagedSyncCursor {
                app_id: p.app_id,
                namespace: p.namespace,
                sequence: p.sequence,
            });
            let records = controller
                .list_requests(after.as_ref(), limit)
                .await
                .map_err(|response| error(*response))?;
            for record in &records {
                check_record(owner, record)?;
            }
            Ok(json!({"records":records}))
        }
        Command::Approve {
            expected,
            attachment_id,
            mode,
        } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            let lease = controller
                .approve(&expected, attachment_id, mode)
                .await
                .map_err(|response| error(*response))?;
            Ok(json!({"record":lease.record()}))
        }
        Command::Begin { expected } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            let lease = controller
                .lease(&expected)
                .await
                .map_err(|response| error(*response))?;
            let cycle = lease
                .begin_cycle()
                .await
                .map_err(|response| error(*response))?;
            let reply = json!({"receipt":cycle.receipt(),"record":cycle.record()});
            state.platform = Some(PlatformOwner::Cycle(Box::new(cycle)));
            Ok(reply)
        }
        Command::Execute {
            cycle_nonce,
            operation,
        } => {
            let platform = state
                .platform
                .as_ref()
                .ok_or("No managed platform cycle is owned")?;
            if platform.receipt().nonce != cycle_nonce {
                return Err("Managed cycle changed".into());
            }
            let PlatformOwner::Cycle(cycle) = platform else {
                return Err("Recovery owns no data execution authority".into());
            };
            match cycle
                .execute(operation.checked()?)
                .await
                .map_err(|response| error(*response))?
            {
                ManagedSyncReply::Bundle(b) => Ok(
                    json!({"kind":"bundle","approval":b.approval,"provider_instance":b.provider_instance,"resources":b.resources,"access":b.access}),
                ),
                ManagedSyncReply::Value(v) => Ok(json!({"kind":"value","value":v})),
                ManagedSyncReply::ValueRange(v) => Ok(
                    json!({"kind":"value_range","value":v.value,"content_hash":v.content_hash,"total_size":v.total_size}),
                ),
                ManagedSyncReply::Blocks(v) => Ok(json!({"kind":"blocks","blocks":v})),
                ManagedSyncReply::Applied => Ok(json!({"kind":"applied"})),
            }
        }
        Command::Finish {
            cycle_nonce,
            cleanup_error,
            completion,
        } => {
            let platform = state
                .platform
                .as_ref()
                .ok_or("No managed platform cycle is owned")?;
            if platform.receipt().nonce != cycle_nonce {
                return Err("Managed cycle changed".into());
            }
            if cleanup_error.as_ref().is_some_and(|e| e.len() > 4096) {
                return Err("Cleanup diagnostic exceeds limit".into());
            }
            let platform = state
                .platform
                .take()
                .ok_or("Managed platform cycle changed")?;
            let cleanup = cleanup_error.map_or(Ok(()), Err);
            match platform {
                PlatformOwner::Cycle(c) => {
                    let observation =
                        completion.and_then(|value| completion_for(c.record(), value));
                    (*c).finish_with_observation(cleanup, observation).await
                }
                PlatformOwner::Recovery { owner, .. } => (*owner).finish(cleanup).await,
            }
            .map_err(|response| error(*response))?;
            Ok(json!({"finished":true}))
        }
        Command::Pause { expected } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            Ok(
                json!({"record":controller.pause(&expected).await.map_err(|response| error(*response))?}),
            )
        }
        Command::Resume { expected, mode } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            let lease = controller
                .resume(&expected, mode)
                .await
                .map_err(|response| error(*response))?;
            Ok(json!({"record":lease.record()}))
        }
        Command::Stop { expected } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            Ok(
                json!({"record":controller.stop(&expected).await.map_err(|response| error(*response))?}),
            )
        }
        Command::Decline { expected } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            Ok(
                json!({"record":controller.decline(&expected).await.map_err(|response| error(*response))?}),
            )
        }
        Command::RecoveryReceipt { expected } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            Ok(
                json!({"receipt":controller.recovery_receipt(&expected).await.map_err(|response| error(*response))?}),
            )
        }
        Command::Recover { expected, receipt } => {
            no_platform(state)?;
            check_record(owner, &expected)?;
            let recovery = controller
                .recover_cycle(&expected, &receipt)
                .await
                .map_err(|response| error(*response))?;
            let reply = json!({"receipt":receipt});
            state.platform = Some(PlatformOwner::Recovery {
                owner: Box::new(recovery),
                receipt: Box::new(receipt),
            });
            Ok(reply)
        }
        Command::ValidateRecovery { cycle_nonce } => {
            let platform = state
                .platform
                .as_ref()
                .ok_or("No managed recovery is owned")?;
            if platform.receipt().nonce != cycle_nonce {
                return Err("Managed recovery changed".into());
            }
            let PlatformOwner::Recovery {
                owner: recovery, ..
            } = platform
            else {
                return Err("No cleanup-only recovery owner".into());
            };
            let binding = recovery.validate().map_err(|response| error(*response))?;
            Ok(
                json!({"approval":binding.approval,"provider_instance":binding.provider_instance,"receipt":binding.receipt}),
            )
        }
        Command::CompletedCycle { receipt } => {
            no_platform(state)?;
            if receipt.account != owner.binding.account {
                return Err("Managed completion belongs to another account".into());
            }
            Ok(
                json!({"completion":controller.completed_cycle(&receipt).await.map_err(|response| error(*response))?}),
            )
        }
        Command::AcknowledgeCycleCompletion { receipt } => {
            no_platform(state)?;
            if receipt.account != owner.binding.account {
                return Err("Managed completion belongs to another account".into());
            }
            controller
                .acknowledge_cycle_completion(&receipt)
                .await
                .map_err(|response| error(*response))?;
            Ok(json!({"acknowledged":true}))
        }
        Command::Release => {
            no_platform(state)?;
            state.released = true;
            state.controller = None;
            owner.closed.store(true, Ordering::Release);
            Ok(json!({"released":true}))
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    checkpoint: String,
    logical_entries: u64,
    uploaded: u64,
    downloaded: u64,
    deleted_local: u64,
    deleted_remote: u64,
    conflicts: u64,
    preserved_local: u64,
}
fn completion_for(
    record: &ManagedSyncRequestRecord,
    value: Value,
) -> Option<centeral_sdk::folder_run::FolderRunCompletion> {
    let report: Completion = serde_json::from_value(value).ok()?;
    if !lower_hex(&report.checkpoint, 64)
        || [
            report.logical_entries,
            report.uploaded,
            report.downloaded,
            report.deleted_local,
            report.deleted_remote,
            report.conflicts,
            report.preserved_local,
        ]
        .iter()
        .any(|value| *value > i64::MAX as u64)
    {
        return None;
    }
    let mut checkpoint = [0; 32];
    for (index, byte) in checkpoint.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&report.checkpoint[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(centeral_sdk::folder_run::FolderRunCompletion {
        bundle: centeral_sdk::folder_run::FolderRunBundle::from_resources(
            &record.app_id,
            record.intent.descriptor.set_id(),
            &record.intent.expected_bundle,
        )?,
        mode: record.selected_mode?,
        checkpoint,
        logical_entries: report.logical_entries,
        uploaded: report.uploaded,
        downloaded: report.downloaded,
        deleted_local: report.deleted_local,
        deleted_remote: report.deleted_remote,
        conflicts: report.conflicts,
        preserved_local: report.preserved_local,
    })
}
fn invoke(raw: &str) -> Result<String, String> {
    let call: Invocation = parse(raw)?;
    call.binding.validate()?;
    if call.sequence == 0 || call.sequence > i64::MAX as u64 {
        return Err("Invalid managed command sequence".into());
    }
    let owner = lookup(&call.binding)?;
    let mut state = owner
        .state
        .lock()
        .map_err(|_| "Managed command ownership is unresolved".to_owned())?;
    if call.sequence == state.sequence {
        let (action, receipt) = state
            .last
            .as_ref()
            .ok_or("Managed command receipt missing")?;
        if action != &call.action {
            return Err("Managed command sequence was rebound".into());
        }
        return Ok(receipt.to_string());
    }
    if state.released || call.sequence != state.sequence + 1 {
        return Err("Reconcile the original managed command before admitting another".into());
    }
    if state
        .release_admitted
        .as_ref()
        .is_some_and(|original| original != &(call.sequence, call.action.clone()))
    {
        return Err("The original managed release remains owned".into());
    }
    let command = serde_json::from_value::<Command>(call.action.clone());
    if matches!(&command, Ok(Command::Release)) && state.platform.is_none() {
        // Reserve only a fully admitted original Release. Other commands cannot
        // enter while its real peer invocation joins outside the data lock.
        state.release_admitted = Some((call.sequence, call.action.clone()));
        drop(state);
        owner.peer.close();
        owner.peer.join()?;
        state = owner
            .state
            .lock()
            .map_err(|_| "Managed release ownership is unresolved")?;
        if call.sequence == state.sequence {
            let (action, receipt) = state
                .last
                .as_ref()
                .ok_or("Managed release receipt missing")?;
            if action != &call.action {
                return Err("Managed release sequence was rebound".into());
            }
            return Ok(receipt.to_string());
        }
        if state.release_admitted.as_ref() != Some(&(call.sequence, call.action.clone())) {
            return Err("Managed release ownership changed".into());
        }
    }
    let result = match command {
        Ok(command) => owner.runtime.block_on(perform(&owner, &mut state, command)),
        Err(_) => Err("Invalid typed managed action".into()),
    };
    let mut receipt = match result {
        Ok(data) => json!({"ok":true,"data":data}),
        Err(message) => json!({"ok":false,"error":message}),
    };
    receipt["binding"] =
        serde_json::to_value(&owner.binding).map_err(|_| "Managed owner serialization failed")?;
    receipt["sequence"] = call.sequence.into();
    receipt["provider_instance"] = owner.instance.clone().into();
    if receipt.to_string().len() > MAX_REPLY_BYTES {
        receipt = json!({"ok":false,"error":"Managed result exceeds JNI reply limit","binding":owner.binding,"sequence":call.sequence,"provider_instance":owner.instance});
    }
    state.sequence = call.sequence;
    state.last = Some((call.action, receipt.clone()));
    state.release_admitted = None;
    Ok(receipt.to_string())
}
/// Called before Provider replacement. Close admission first, wait for synchronous
/// JNI work, then require the real platform owner to acknowledge its local closure.
/// This never fabricates a successful finish or drops a live cycle to unblock logout.
pub(super) fn prepare_provider_shutdown(
    runtime: &Arc<tokio::runtime::Runtime>,
) -> Result<(), String> {
    let selected: Vec<_> = owners()
        .lock()
        .map_err(|_| "Managed owner registry unavailable")?
        .values()
        .filter(|o| Arc::ptr_eq(&o.runtime, runtime))
        .cloned()
        .collect();
    for owner in &selected {
        owner.closed.store(true, Ordering::Release);
        owner.peer.close();
    }
    for owner in selected {
        owner.peer.join()?;
        let state = owner
            .state
            .lock()
            .map_err(|_| "Managed command closure is unresolved")?;
        no_platform(&state)?;
    }
    Ok(())
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeManagedSyncOpen<'a>(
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
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeManagedSyncInvoke<'a>(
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
