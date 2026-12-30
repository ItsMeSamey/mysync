//! Independent read-only observation lane. Its original synchronous JNI call
//! owns the future; cancellation never uses the data-command mutex.
use super::*;
use centeral::service::{PeerManagedRunStatus, PeerManagedRunTarget, PeerManagedRunUnavailable};
use centeral_sdk::folder_run::{CompletedFolderView, FolderRunBundle};
use std::sync::TryLockError;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(10);
const MAX_PAGES: usize = 64;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    account_public_key: String,
    device_id: String,
    generation: u64,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    binding: Binding,
    provider_instance: String,
    query_id: u64,
    expected: ManagedSyncRequestRecord,
    target: Target,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    query: Query,
    operation: String,
}
struct Terminal {
    query: Query,
    value: Value,
    finished: Instant,
}
#[derive(Default)]
struct LaneState {
    sequence: u64,
    terminal: Option<Terminal>,
}
pub(super) struct Lane {
    state: Mutex<LaneState>,
    cancelled: tokio::sync::watch::Sender<u64>,
    identity: Mutex<Option<Query>>,
    completed: AtomicU64,
    closed: AtomicBool,
}
impl Default for Lane {
    fn default() -> Self {
        Self {
            state: Mutex::new(LaneState::default()),
            cancelled: tokio::sync::watch::channel(0).0,
            identity: Mutex::new(None),
            completed: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }
}
impl Lane {
    fn bind(&self, query: &Query) -> Result<(), String> {
        let mut identity = self
            .identity
            .lock()
            .map_err(|_| "Device report identity is unresolved")?;
        if let Some(previous) = identity.as_ref() {
            if previous == query {
                return Ok(());
            }
            if previous.query_id != self.completed.load(Ordering::Acquire) {
                return Err("The original device report remains owned".into());
            }
        }
        if query.query_id
            != self
                .completed
                .load(Ordering::Acquire)
                .checked_add(1)
                .ok_or("Device report sequence exhausted")?
        {
            return Err("Device report identity was rebound".into());
        }
        *identity = Some(query.clone());
        Ok(())
    }
    fn cancel(&self, id: u64) {
        self.cancelled.send_if_modified(|value| {
            if id > *value {
                *value = id;
                true
            } else {
                false
            }
        });
    }
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.cancel(u64::MAX);
    }
    pub(super) fn join(&self) -> Result<(), String> {
        // This lock is held by the original invocation until its future returns.
        // Unwinding releases it poisoned: shutdown then remains unresolved.
        drop(
            self.state
                .lock()
                .map_err(|_| "Device report owner is unresolved")?,
        );
        Ok(())
    }
    fn reply(terminal: &Terminal) -> Value {
        let mut value = terminal.value.clone();
        let age = value["receipt_age_ms"]
            .as_u64()
            .unwrap_or(0)
            .saturating_add(
                u64::try_from(terminal.finished.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
        value["receipt_age_ms"] = age.into();
        value
    }
    fn run(
        &self,
        query: Query,
        reconcile: bool,
        work: impl FnOnce(tokio::sync::watch::Receiver<u64>) -> Value,
    ) -> Result<Value, String> {
        self.bind(&query)?;
        // Reconciliation cannot dispatch an absent original request later.
        if reconcile {
            self.cancel(query.query_id);
        }
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Ok(envelope(&query, "pending")),
            Err(TryLockError::Poisoned(_)) => {
                return Err("Device report owner is unresolved".into());
            }
        };
        if query.query_id == state.sequence {
            let terminal = state
                .terminal
                .as_ref()
                .ok_or("Device report receipt missing")?;
            if terminal.query != query {
                return Err("Device report identity was rebound".into());
            }
            return Ok(Self::reply(terminal));
        }
        if query.query_id
            != state
                .sequence
                .checked_add(1)
                .ok_or("Device report sequence exhausted")?
        {
            return Err("Reconcile the original device report first".into());
        }
        let cancel = self.cancelled.subscribe();
        let value = if reconcile {
            envelope(&query, "not_admitted")
        } else if self.closed.load(Ordering::Acquire) || *cancel.borrow() >= query.query_id {
            envelope(&query, "cancelled")
        } else {
            work(cancel)
        };
        state.sequence = query.query_id;
        self.completed.store(query.query_id, Ordering::Release);
        state.terminal = Some(Terminal {
            query,
            value: value.clone(),
            finished: Instant::now(),
        });
        Ok(value)
    }
}
fn envelope(query: &Query, status: &str) -> Value {
    json!({"query": query, "status": status, "receipt_age_ms": 0})
}
async fn exact_record(
    controller: &ManagedSyncController,
    query: &Query,
) -> Result<FolderRunBundle, ()> {
    check_record_identity(query)?;
    let mut after = None;
    let mut found = 0;
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..MAX_PAGES {
        let rows = controller
            .list_requests(after.as_ref(), 64)
            .await
            .map_err(|_| ())?;
        for row in &rows {
            if row.intent.expected_account != query.binding.account
                || !seen.insert((row.app_id.clone(), row.operation_id.clone()))
            {
                return Err(());
            }
            if row == &query.expected {
                found += 1;
            }
        }
        if rows.len() < 64 {
            if found != 1 {
                return Err(());
            }
            return FolderRunBundle::from_resources(
                &query.expected.app_id,
                query.expected.intent.descriptor.set_id(),
                &query.expected.intent.expected_bundle,
            )
            .ok_or(());
        }
        let last = rows.last().ok_or(())?;
        after = Some(ManagedSyncCursor {
            app_id: last.app_id.clone(),
            namespace: last.operation_id.namespace.clone(),
            sequence: last.operation_id.sequence,
        });
    }
    Err(())
}
fn check_record_identity(query: &Query) -> Result<(), ()> {
    if query.expected.intent.expected_account != query.binding.account
        || query.expected.status != centeral_sdk::managed_sync::ManagedSyncStatus::Approved
        || query.expected.attachment_id.is_none()
        || query.expected.selected_mode.is_none()
    {
        return Err(());
    }
    query
        .expected
        .intent
        .validate_for(&query.expected.app_id)
        .map_err(|_| ())
}
fn owner_current(owner: &Owner, query: &Query, controller: &ManagedSyncController) -> bool {
    !owner.closed.load(Ordering::Acquire)
        && !owner.peer.closed.load(Ordering::Acquire)
        && !*owner.shutdown.borrow()
        && owner.shutdown.has_changed().is_ok()
        && owner.binding == query.binding
        && owner.instance == query.provider_instance
        && controller.provider_instance().ok().as_ref() == Some(&query.provider_instance)
}
async fn observe(
    owner: &Owner,
    query: &Query,
    controller: &ManagedSyncController,
) -> Result<Value, ()> {
    if !owner_current(owner, query, controller) {
        return Err(());
    }
    let bundle = exact_record(controller, query).await?;
    let result = controller
        .peer_completed_run_report(
            PeerManagedRunTarget {
                account_public_key: query.target.account_public_key.clone(),
                device_id: query.target.device_id.clone(),
                generation: query.target.generation,
            },
            bundle.clone(),
        )
        .await;
    if exact_record(controller, query).await? != bundle || !owner_current(owner, query, controller)
    {
        return Err(());
    }
    let mut value = envelope(query, "unavailable");
    match result {
        Err(PeerManagedRunUnavailable::Unsupported) => value["status"] = "unsupported".into(),
        Err(PeerManagedRunUnavailable::Unavailable) => {}
        Ok(report) => {
            if report.account_public_key != query.target.account_public_key
                || report.device_id != query.target.device_id
                || report.generation != query.target.generation
                || report.bundle != bundle
            {
                return Err(());
            }
            value["receipt_age_ms"] = millis(report.received.elapsed())?.into();
            let remote_view = report.completed_view.clone();
            // Unified managed/native inventory: an untracked or simultaneous owner
            // withholds the comparison instead of resurrecting a managed-only result.
            let local = controller.local_completed_view(&bundle).await;
            if exact_record(controller, query).await? != bundle
                || !owner_current(owner, query, controller)
            {
                return Err(());
            }
            if let Some(local) = local.filter(|local| local.view.bundle == bundle) {
                value["local_completed_view"] = completed_view_json(&local.view)?;
                value["local_age_ms"] = millis(local.age)?.into();
            }
            match report.status {
                PeerManagedRunStatus::Unavailable => {}
                PeerManagedRunStatus::ReportedRunning {
                    age_at_peer_snapshot,
                    query_elapsed,
                } => {
                    value["status"] = "reported_running".into();
                    value["age_at_peer_snapshot_ms"] = millis(age_at_peer_snapshot)?.into();
                    value["query_elapsed_ms"] = millis(query_elapsed)?.into();
                }
                PeerManagedRunStatus::ReportedCompleted {
                    age_at_peer_snapshot,
                    query_elapsed,
                    uploaded,
                    downloaded,
                    deleted_local,
                    deleted_remote,
                    conflicts,
                    preserved_local,
                } => {
                    if [
                        uploaded,
                        downloaded,
                        deleted_local,
                        deleted_remote,
                        conflicts,
                        preserved_local,
                    ]
                    .iter()
                    .any(|v| *v > i64::MAX as u64)
                    {
                        return Err(());
                    }
                    value["status"] = "reported_completed".into();
                    if let Some(view) = remote_view
                        .as_ref()
                        .filter(|view| view.bundle == bundle && view.schema == 1)
                    {
                        value["completed_view"] = completed_view_json(view)?;
                    }
                    value["age_at_peer_snapshot_ms"] = millis(age_at_peer_snapshot)?.into();
                    value["query_elapsed_ms"] = millis(query_elapsed)?.into();
                    value["counts"] = json!({"uploaded": uploaded, "downloaded": downloaded,
                        "deleted_local": deleted_local, "deleted_remote": deleted_remote,
                        "conflicts": conflicts, "preserved_local": preserved_local});
                }
            }
        }
    }
    Ok(value)
}
fn completed_view_json(view: &CompletedFolderView) -> Result<Value, ()> {
    if view.schema != 1 || view.logical_entries > i64::MAX as u64 {
        return Err(());
    }
    Ok(
        json!({"schema": view.schema, "app_id": view.bundle.app_id(), "set_id": view.bundle.set_id(),
        "public_keys": view.bundle.public_keys(), "mode": view.mode,
        "checkpoint": view.checkpoint.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "logical_entries": view.logical_entries}),
    )
}
fn millis(duration: Duration) -> Result<u64, ()> {
    u64::try_from(duration.as_millis())
        .ok()
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or(())
}
fn invoke(raw: &str) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let call: Call = parse(raw)?;
    let query = call.query;
    query.binding.validate()?;
    if query.query_id == 0
        || query.query_id >= i64::MAX as u64
        || !lower_hex(&query.provider_instance, 32)
        || !lower_hex(&query.target.account_public_key, 64)
        || !lower_hex(&query.target.device_id, 64)
        || query.target.generation > i64::MAX as u64
    {
        return Err("Invalid device report binding".into());
    }
    // Do not wait behind Provider creation or a data command merely to observe.
    let owner = {
        let registry = owners()
            .try_lock()
            .map_err(|_| "Managed owner registry is busy")?;
        registry
            .get(&query.binding.nonce)
            .filter(|owner| {
                owner.binding == query.binding && owner.instance == query.provider_instance
            })
            .cloned()
            .ok_or("Device report owner changed")?
    };
    if call.operation == "cancel" {
        owner.peer.bind(&query)?;
        owner.peer.cancel(query.query_id);
        return Ok(envelope(&query, "pending").to_string());
    }
    if call.operation != "observe" && call.operation != "reconcile" {
        return Err("Invalid device report action".into());
    }
    let value = owner.peer.run(query.clone(), call.operation == "reconcile", |mut cancel| {
        let controller = match owner.state.try_lock() {
            Ok(state) if !state.released => state.controller.clone(),
            _ => None,
        };
        let Some(controller) = controller else { return envelope(&query, "unavailable"); };
        if tokio::time::Instant::now() >= deadline { return envelope(&query, "unavailable"); }
        let mut shutdown = owner.shutdown.clone();
        let value = owner.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = async { loop {
                    if *cancel.borrow() >= query.query_id { break; }
                    if cancel.changed().await.is_err() { break; }
                } } => envelope(&query, "cancelled"),
                _ = async { loop {
                    if *shutdown.borrow() { break; }
                    if shutdown.changed().await.is_err() { break; }
                } } => envelope(&query, "cancelled"),
                result = tokio::time::timeout_at(deadline, observe(&owner, &query, &controller)) =>
                    result.ok().and_then(Result::ok).unwrap_or_else(|| envelope(&query, "unavailable")),
            }
        });
        if owner.closed.load(Ordering::Acquire) || *cancel.borrow() >= query.query_id {
            envelope(&query, "cancelled")
        } else if tokio::time::Instant::now() >= deadline { envelope(&query, "unavailable") }
        else { value }
    })?;
    let reply = value.to_string();
    if reply.len() > MAX_REPLY_BYTES {
        return Err("Device report exceeds reply limit".into());
    }
    Ok(reply)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeManagedSyncPeer<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::super::rust_string(env, &request).and_then(|raw| invoke(&raw));
        super::super::java_string(env, result)
    };
    super::super::jni_entry(&mut env, operation)
}

#[cfg(test)]
#[path = "managed_sync_peer_tests.rs"]
mod tests;
