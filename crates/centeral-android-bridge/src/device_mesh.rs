//! First-party retained mesh enrollment and exact platform packet capability.
//! Platform descriptors stay in the original Android VPN owner; no exit authority.
#![deny(unsafe_code)]
use centeral::service::{
    DeviceMeshController, DeviceMeshPhase, DeviceMeshReview, DeviceMeshSetReview,
    DeviceMeshSnapshot,
};
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

#[path = "device_mesh_packets.rs"]
mod packets;
#[path = "device_subnet.rs"]
mod subnets;

type Result<T> = std::result::Result<T, String>;
const CONTROL_LIMIT: usize = 64 * 1024;
const REPLY_LIMIT: usize = 128 * 1024;
// Leave room for the owner/sequence envelope when Open includes the last receipt.
const RECEIPT_LIMIT: usize = REPLY_LIMIT / 2;
const PEER_LIMIT: usize = 512;
const WAIT: Duration = Duration::from_secs(15);

fn hex_id(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}
fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T> {
    if raw.len() > CONTROL_LIMIT {
        return Err("Mesh control exceeds limit".into());
    }
    serde_json::from_str(raw).map_err(|_| "Invalid typed mesh control".into())
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    account: String,
    provider_generation: String,
    owner: String,
}
impl Binding {
    fn validate(&self) -> Result<()> {
        if !hex_id(&self.account, 64)
            || !hex_id(&self.provider_generation, 64)
            || !hex_id(&self.owner, 32)
        {
            return Err("Invalid mesh owner binding".into());
        }
        Ok(())
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    account: String,
    provider_generation: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Review {
        device: String,
    },
    Confirm {
        review: String,
        device: String,
        stops_devices: Vec<String>,
    },
    CancelReview {
        review: String,
    },
    Snapshot {
        device: String,
    },
    ReviewSet {
        devices: Vec<String>,
    },
    ConfirmSet {
        review: String,
        devices: Vec<String>,
        stops_devices: Vec<String>,
    },
    Snapshots {
        devices: Vec<String>,
    },
    PacketOpen {
        devices: Vec<String>,
    },
    StopAll,
    SubnetStatus {
        device: String,
    },
    SubnetReviewSetup {
        device: String,
    },
    SubnetConfirmSetup {
        review: String,
    },
    SubnetReviewAddresses {
        device: String,
    },
    SubnetConfirmAddresses {
        review: String,
    },
    SubnetReviewPrefix {
        device: String,
        prefix: centeral_sdk::subnet::Ipv4Prefix,
    },
    SubnetConfirmPrefix {
        review: String,
    },
    SubnetSelect {
        device: String,
        grant_revision: u64,
        checkpoint_revision: u64,
    },
    SubnetReviewConnect {
        device: String,
        grant_revision: u64,
    },
    SubnetConfirmConnect {
        review: String,
    },
    SubnetPacketOpen {
        connection: String,
    },
    SubnetStop {
        connection: String,
    },
}
impl Command {
    fn validate(&self) -> Result<()> {
        let valid = match self {
            Self::Review { device } | Self::Snapshot { device } => hex_id(device, 64),
            Self::Confirm {
                review,
                device,
                stops_devices,
            } => {
                hex_id(review, 32)
                    && hex_id(device, 64)
                    && stops_devices.len() <= PEER_LIMIT
                    && stops_devices.iter().all(|v| hex_id(v, 64))
                    && stops_devices.windows(2).all(|v| v[0] < v[1])
            }
            Self::ReviewSet { devices } | Self::Snapshots { devices } => valid_device_set(devices),
            Self::ConfirmSet {
                review,
                devices,
                stops_devices,
            } => {
                hex_id(review, 32)
                    && valid_device_set(devices)
                    && stops_devices.len() <= PEER_LIMIT
                    && stops_devices.iter().all(|v| hex_id(v, 64))
                    && stops_devices.windows(2).all(|v| v[0] < v[1])
            }
            Self::CancelReview { review } => hex_id(review, 32),
            Self::PacketOpen { devices } => {
                !devices.is_empty()
                    && devices.len() <= 32
                    && devices.iter().all(|v| hex_id(v, 64))
                    && devices.windows(2).all(|v| v[0] < v[1])
            }
            Self::StopAll => true,
            Self::SubnetStatus { device }
            | Self::SubnetReviewSetup { device }
            | Self::SubnetReviewAddresses { device } => hex_id(device, 64),
            Self::SubnetReviewPrefix { device, prefix } => {
                hex_id(device, 64) && prefix.validate_subnet(&[]).is_ok()
            }
            Self::SubnetReviewConnect {
                device,
                grant_revision,
            } => hex_id(device, 64) && positive_long(*grant_revision),
            Self::SubnetSelect {
                device,
                grant_revision,
                checkpoint_revision,
            } => {
                hex_id(device, 64)
                    && positive_long(*grant_revision)
                    && positive_long(*checkpoint_revision)
            }
            Self::SubnetConfirmSetup { review }
            | Self::SubnetConfirmAddresses { review }
            | Self::SubnetConfirmPrefix { review }
            | Self::SubnetConfirmConnect { review } => hex_id(review, 32),
            Self::SubnetPacketOpen { connection } | Self::SubnetStop { connection } => {
                hex_id(connection, 32)
            }
        };
        if valid {
            Ok(())
        } else {
            Err("Invalid mesh command identity or disclosure".into())
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    binding: Binding,
    sequence: u64,
    action: Command,
}
fn positive_long(value: u64) -> bool {
    value > 0 && value <= i64::MAX as u64
}
fn valid_device_set(devices: &[String]) -> bool {
    !devices.is_empty()
        && devices.len() <= 32
        && devices.iter().all(|device| hex_id(device, 64))
        && devices.windows(2).all(|pair| pair[0] < pair[1])
}
enum ReviewCapability {
    Device(DeviceMeshReview),
    Set(DeviceMeshSetReview),
    Subnet(subnets::Review),
}
struct Review {
    token: String,
    capability: ReviewCapability,
}
#[derive(Default)]
struct Ledger {
    sequence: u64,
    last: Option<(Command, Value)>,
    pending: Option<Arc<Pending>>,
}
struct Job {
    handle: Option<JoinHandle<Result<Value>>>,
    result: Option<Result<Value>>,
}
struct Pending {
    sequence: u64,
    action: Command,
    job: AsyncMutex<Job>,
}
impl Pending {
    // The registry retains this handle. Dropping a borrowed timeout/caller wait
    // releases only the lock; it neither aborts nor detaches the original task.
    async fn wait(&self) -> Result<Value> {
        let mut job = self.job.lock().await;
        if let Some(result) = &job.result {
            return result.clone();
        }
        let handle = job
            .handle
            .as_mut()
            .ok_or("Original mesh command handle missing")?;
        let result = match handle.await {
            Ok(result) => result,
            Err(_) => {
                Err("Original mesh command failed; reconcile saved operation and cleanup".into())
            }
        };
        job.handle.take();
        job.result = Some(result.clone());
        result
    }
}
struct Owner {
    binding: Binding,
    controller: DeviceMeshController,
    runtime: tokio::runtime::Handle,
    shutdown: tokio::sync::watch::Receiver<bool>,
    closing: AtomicBool,
    stop_epoch: AtomicU64,
    settled_stop_epoch: AtomicU64,
    cleanup_complete: AtomicBool,
    ledger: Mutex<Ledger>,
    review: AsyncMutex<Option<Review>>,
    packets: Mutex<Option<packets::Packets>>,
    subnet: Mutex<Option<subnets::Connection>>,
}
impl Owner {
    fn active(&self) -> bool {
        !self.closing.load(Ordering::Acquire)
            && self.stop_epoch.load(Ordering::Acquire)
                == self.settled_stop_epoch.load(Ordering::Acquire)
            && !*self.shutdown.borrow()
            && self.shutdown.has_changed().is_ok()
    }
    fn request_stop(&self) -> Result<()> {
        self.request_stop_epoch().map(|_| ())
    }
    fn request_stop_epoch(&self) -> Result<u64> {
        let mut current = self.stop_epoch.load(Ordering::Acquire);
        let epoch = loop {
            let Some(next) = current.checked_add(1) else {
                self.closing.store(true, Ordering::Release);
                let _ = self.controller.request_stop();
                return Err("Mesh stop generation exhausted; original cleanup retained".into());
            };
            match self.stop_epoch.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break next,
                Err(actual) => current = actual,
            }
        };
        self.controller.request_stop()?;
        Ok(epoch)
    }
    fn summary(&self) -> Result<Value> {
        let ledger = self
            .ledger
            .lock()
            .map_err(|_| "Mesh command receipt lock unavailable")?;
        let value = json!({"binding":self.binding,"role":"mesh_control","native_ready":false,
            "sequence":ledger.sequence,"pending_sequence":ledger.pending.as_ref().map(|p|p.sequence),
            "last_receipt":ledger.last.as_ref().map(|(_,v)|v),"admission_closed":!self.active(),"packet_lease":packets::summary(self)?});
        if value.to_string().len() > REPLY_LIMIT {
            return Err("Mesh summary exceeds reply limit; original owner retained".into());
        }
        Ok(value)
    }
    fn check_binding(&self, binding: &Binding) -> Result<()> {
        binding.validate()?;
        if self.binding != *binding {
            return Err("Original mesh owner changed".into());
        }
        Ok(())
    }
    fn begin(
        self: &Arc<Self>,
        sequence: u64,
        action: Command,
        lifecycle: bool,
    ) -> Result<Dispatch> {
        action.validate()?;
        if sequence == 0 || sequence > i64::MAX as u64 {
            return Err("Invalid mesh command sequence".into());
        }
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| "Mesh command receipt lock unavailable")?;
        if sequence == ledger.sequence {
            let (previous, receipt) = ledger
                .last
                .as_ref()
                .ok_or("Original mesh receipt missing")?;
            if previous != &action {
                return Err("Mesh command sequence was rebound".into());
            }
            return Ok(Dispatch::Done(receipt.clone()));
        }
        if let Some(pending) = &ledger.pending {
            if pending.sequence != sequence || pending.action != action {
                return Err("Reconcile the original mesh command before another action".into());
            }
            return Ok(Dispatch::Pending(pending.clone()));
        }
        if sequence
            != ledger
                .sequence
                .checked_add(1)
                .ok_or("Mesh sequence exhausted")?
        {
            return Err("Mesh command sequence is stale or skipped".into());
        }
        if self.closing.load(Ordering::Acquire) && !(lifecycle && action == Command::StopAll) {
            return Err(
                "Original Provider is stopping; only original receipt reconciliation remains"
                    .into(),
            );
        }
        if !matches!(
            action,
            Command::Snapshot { .. }
                | Command::Snapshots { .. }
                | Command::SubnetStatus { .. }
                | Command::SubnetStop { .. }
                | Command::CancelReview { .. }
                | Command::StopAll
        ) && !self.active()
        {
            return Err("Mesh admission is closed; finish original cleanup".into());
        }
        let owner = self.clone();
        let command = action.clone();
        let (start, ready) = oneshot::channel();
        let handle = self.runtime.spawn(async move {
            ready
                .await
                .map_err(|_| "Mesh command was not published".to_string())?;
            owner.perform(command).await
        });
        let pending = Arc::new(Pending {
            sequence,
            action,
            job: AsyncMutex::new(Job {
                handle: Some(handle),
                result: None,
            }),
        });
        ledger.pending = Some(pending.clone());
        // Publication precedes the first operation poll, including durable writes.
        let _ = start.send(());
        Ok(Dispatch::Pending(pending))
    }
    async fn settle(&self, pending: &Arc<Pending>) -> Result<Value> {
        let result = pending.wait().await;
        let receipt = completed_receipt(&self.binding, pending.sequence, result)?;
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| "Mesh receipt lock unavailable after command")?;
        if ledger.sequence == pending.sequence {
            return ledger
                .last
                .as_ref()
                .map(|(_, v)| v.clone())
                .ok_or("Mesh settled receipt missing".into());
        }
        if !ledger
            .pending
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(p, pending))
        {
            return Err("Original mesh command ownership changed".into());
        }
        ledger.sequence = pending.sequence;
        ledger.last = Some((pending.action.clone(), receipt.clone()));
        ledger.pending = None;
        Ok(receipt)
    }
    fn wait_dispatch(&self, dispatch: Dispatch) -> Result<Value> {
        match dispatch {
            Dispatch::Done(value)=>Ok(value),
            Dispatch::Pending(pending)=>self.runtime.block_on(async {
                match tokio::time::timeout(WAIT,self.settle(&pending)).await {
                    Ok(value)=>value,
                    Err(_)=>Ok(json!({"binding":self.binding,"sequence":pending.sequence,"pending":true,"native_ready":false})),
                }
            }),
        }
    }
    fn reconcile(&self) -> Result<Value> {
        let pending = self
            .ledger
            .lock()
            .map_err(|_| "Mesh command receipt lock unavailable")?
            .pending
            .clone();
        match pending {
            Some(p) => self.wait_dispatch(Dispatch::Pending(p)),
            None => self.summary(),
        }
    }
    async fn perform(&self, action: Command) -> Result<Value> {
        match action {
            Command::Review { device } => {
                if !self.active() {
                    return Err("Mesh admission closed before review".into());
                }
                let mut slot = self.review.lock().await;
                if slot.is_some() {
                    return Err("Cancel or confirm the original mesh review first".into());
                }
                let capability = self.controller.review_device(&device).await?;
                if capability.stops_devices().len() > PEER_LIMIT {
                    return Err(
                        "Affected mesh peer list exceeds display limit; stop all first".into(),
                    );
                }
                if !self.active() {
                    return Err("Mesh admission closed during review".into());
                }
                let token = hex::encode(rand::random::<[u8; 16]>());
                let value = json!({"review":token,"device":capability.device(),"stops_devices":capability.stops_devices(),"requires_confirmation":true,"native_ready":false});
                *slot = Some(Review {
                    token,
                    capability: ReviewCapability::Device(capability),
                });
                Ok(value)
            }
            Command::Confirm {
                review,
                device,
                stops_devices,
            } => {
                if !self.active() {
                    return Err("Mesh admission closed before confirmation".into());
                }
                let capability = {
                    let mut slot = self.review.lock().await;
                    let saved = slot
                        .as_ref()
                        .ok_or("Original mesh review is absent or consumed")?;
                    let ReviewCapability::Device(capability) = &saved.capability else {
                        return Err("Original review is for a device set".into());
                    };
                    if saved.token != review
                        || capability.device() != device
                        || capability.stops_devices() != stops_devices.as_slice()
                    {
                        return Err("Mesh confirmation differs from exact reviewed device and affected peers".into());
                    }
                    slot.take()
                        .ok_or("Original mesh review disappeared")?
                        .capability
                };
                let ReviewCapability::Device(capability) = capability else {
                    return Err("Original scalar review changed".into());
                };
                self.cleanup_complete.store(false, Ordering::Release);
                self.controller
                    .enable_reviewed(capability)
                    .await
                    .map(snapshot)
            }
            Command::ReviewSet { devices } => {
                if !self.active() {
                    return Err("Mesh admission closed before review".into());
                }
                let mut slot = self.review.lock().await;
                if slot.is_some() {
                    return Err("Cancel or confirm the original mesh review first".into());
                }
                let capability = self.controller.review_devices(&devices).await?;
                if capability.stops_devices().len() > PEER_LIMIT {
                    return Err(
                        "Affected mesh peer list exceeds display limit; stop all first".into(),
                    );
                }
                if !self.active() {
                    return Err("Mesh admission closed during set review".into());
                }
                let token = hex::encode(rand::random::<[u8; 16]>());
                let value = json!({"review":token,"devices":capability.devices(),"stops_devices":capability.stops_devices(),"requires_confirmation":true,"native_ready":false});
                *slot = Some(Review {
                    token,
                    capability: ReviewCapability::Set(capability),
                });
                Ok(value)
            }
            Command::ConfirmSet {
                review,
                devices,
                stops_devices,
            } => {
                if !self.active() {
                    return Err("Mesh admission closed before confirmation".into());
                }
                let capability = {
                    let mut slot = self.review.lock().await;
                    let saved = slot
                        .as_ref()
                        .ok_or("Original mesh set review is absent or consumed")?;
                    let ReviewCapability::Set(capability) = &saved.capability else {
                        return Err("Original review is for one device".into());
                    };
                    if saved.token != review
                        || capability.devices() != devices.as_slice()
                        || capability.stops_devices() != stops_devices.as_slice()
                    {
                        return Err(
                            "Mesh confirmation differs from exact reviewed set and affected peers"
                                .into(),
                        );
                    }
                    slot.take()
                        .ok_or("Original mesh set review disappeared")?
                        .capability
                };
                let ReviewCapability::Set(capability) = capability else {
                    return Err("Original set review changed".into());
                };
                self.cleanup_complete.store(false, Ordering::Release);
                let values = self.controller.enable_devices_reviewed(capability).await?;
                Ok(set_snapshot(values))
            }
            Command::Snapshots { devices } => {
                let values = self.controller.snapshots(&devices).await?;
                // These observations are not an atomic native-readiness receipt.
                // PacketOpen independently captures and validates the complete set.
                Ok(set_snapshot(values))
            }
            Command::CancelReview { review } => {
                let mut slot = self.review.lock().await;
                if !slot.as_ref().is_some_and(|saved| saved.token == review) {
                    return Err("Original mesh review changed".into());
                }
                slot.take();
                Ok(json!({"review_cancelled":true}))
            }
            Command::Snapshot { device } => self.controller.snapshot(&device).await.map(snapshot),
            Command::PacketOpen { devices } => packets::open(self, &devices).await,
            Command::StopAll => {
                let stop_epoch = self.request_stop_epoch()?;
                self.review.lock().await.take();
                subnets::prepare_stop(self).await?;
                self.controller.stop().await?;
                self.subnet
                    .lock()
                    .map_err(|_| "Original subnet registry poisoned")?
                    .take();
                self.cleanup_complete.store(true, Ordering::Release);
                self.settled_stop_epoch.store(stop_epoch, Ordering::Release);
                Ok(json!({"all_device_connections_stopped":true,"native_ready":false}))
            }
            action => subnets::perform(self, action).await,
        }
    }
    async fn shutdown(self: &Arc<Self>) -> Result<()> {
        let pending = self
            .ledger
            .lock()
            .map_err(|_| "Mesh command receipt lock unavailable")?
            .pending
            .clone();
        if let Some(pending) = pending {
            self.settle(&pending).await?;
        }
        if self.cleanup_complete.load(Ordering::Acquire) {
            return Ok(());
        }
        let sequence = self
            .ledger
            .lock()
            .map_err(|_| "Mesh command receipt lock unavailable")?
            .sequence
            .checked_add(1)
            .ok_or("Mesh sequence exhausted")?;
        let dispatch = self.begin(sequence, Command::StopAll, true)?;
        let receipt = match dispatch {
            Dispatch::Done(v) => v,
            Dispatch::Pending(p) => self.settle(&p).await?,
        };
        if receipt.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err("Original mesh cleanup remains unresolved; retry Provider cleanup".into())
        }
    }
}
enum Dispatch {
    Done(Value),
    Pending(Arc<Pending>),
}
// The same existing reply bound applies to scalar and set commands. Oversize
// is a terminal presentation failure, never a successful truncated peer set;
// it does not retire any controller, session, lease or outstanding write.
fn completed_receipt(binding: &Binding, sequence: u64, result: Result<Value>) -> Result<Value> {
    let mut receipt = match result {
        Ok(value) => json!({"ok":true,"value":value}),
        Err(error) => json!({"ok":false,"error":error}),
    };
    receipt["binding"] =
        serde_json::to_value(binding).map_err(|_| "Mesh binding serialization failed")?;
    receipt["sequence"] = sequence.into();
    receipt["native_ready"] = false.into();
    if receipt.to_string().len() > RECEIPT_LIMIT {
        receipt = json!({"ok":false,"error":"Mesh reply exceeds limit; query original state", "binding":binding,"sequence":sequence,"native_ready":false});
    }
    Ok(receipt)
}
fn set_snapshot(values: Vec<DeviceMeshSnapshot>) -> Value {
    // Each row is independently observed. Avoid repeating up to32 active IDs in
    // each of32 rows; the union is observation data, not one live readiness proof.
    let active: std::collections::BTreeSet<_> = values
        .iter()
        .flat_map(|value| value.active_devices.iter().cloned())
        .collect();
    set_snapshot_rows(values.into_iter().map(snapshot).collect(), active)
}
// Authority-free outgoing projection; tests can exercise the reply-size boundary
// without constructing the core's non-exhaustive public snapshot type.
fn set_snapshot_rows(mut rows: Vec<Value>, active: std::collections::BTreeSet<String>) -> Value {
    for row in &mut rows {
        if let Some(fields) = row.as_object_mut() {
            fields.remove("active_devices");
        }
    }
    json!({"devices":rows,"observed_active_devices":active,"observations_atomic":false,"native_ready":false})
}
fn snapshot(value: DeviceMeshSnapshot) -> Value {
    let phase = match value.phase {
        DeviceMeshPhase::Idle => "idle",
        DeviceMeshPhase::SavedOperation => "saved_operation",
        DeviceMeshPhase::WaitingSession => "waiting_session",
        DeviceMeshPhase::Negotiating => "negotiating",
        DeviceMeshPhase::NegotiatedNoNative => "negotiated_no_native",
        DeviceMeshPhase::Stopping => "stopping",
        DeviceMeshPhase::CleanupPending => "cleanup_pending",
        DeviceMeshPhase::Closed => "closed",
        _ => "platform_state_unavailable",
    };
    json!({"device":value.device,"phase":phase,"local_address":value.local_address,"peer_address":value.peer_address,
        "error":value.error,"active_devices":value.active_devices,"unknown_deliveries":value.unknown_deliveries,"native_ready":false})
}
#[derive(Default)]
pub(super) struct Registry {
    owner: Mutex<Option<Arc<Owner>>>,
}
impl Registry {
    fn open(
        &self,
        binding: Open,
        context: super::MobileRequest,
        controller: DeviceMeshController,
    ) -> Result<Value> {
        if context.provider_generation != binding.provider_generation {
            return Err("Actual captured Provider generation differs".into());
        }
        let mut slot = self.owner.lock().map_err(|_| "Mesh registry unavailable")?;
        if let Some(owner) = slot.as_ref() {
            if owner.binding.account != binding.account
                || owner.binding.provider_generation != binding.provider_generation
            {
                return Err("Original mesh Provider must finish cleanup before replacement".into());
            }
            return owner.summary();
        }
        if *context.shutdown.borrow() || context.shutdown.has_changed().is_err() {
            return Err("Provider is stopping".into());
        }
        let owner = Arc::new(Owner {
            binding: Binding {
                account: binding.account,
                provider_generation: binding.provider_generation,
                owner: hex::encode(rand::random::<[u8; 16]>()),
            },
            controller,
            runtime: context.runtime.handle().clone(),
            shutdown: context.shutdown,
            closing: AtomicBool::new(false),
            stop_epoch: AtomicU64::new(0),
            settled_stop_epoch: AtomicU64::new(0),
            cleanup_complete: AtomicBool::new(false),
            ledger: Mutex::new(Ledger::default()),
            review: AsyncMutex::new(None),
            packets: Mutex::new(None),
            subnet: Mutex::new(None),
        });
        let value = owner.summary()?;
        packets::retain(&owner)?;
        *slot = Some(owner);
        Ok(value)
    }
    fn lookup(&self, binding: &Binding) -> Result<Arc<Owner>> {
        let owner = self
            .owner
            .lock()
            .map_err(|_| "Mesh registry unavailable")?
            .clone()
            .ok_or("Mesh owner is not retained")?;
        owner.check_binding(binding)?;
        Ok(owner)
    }
    pub(super) fn request_stop(&self) {
        if let Some(owner) = self
            .owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            owner.closing.store(true, Ordering::Release);
            let _ = owner.request_stop();
        }
    }
    pub(super) fn prepare_provider_shutdown(&self) -> Result<()> {
        let owner = self
            .owner
            .lock()
            .map_err(|_| "Mesh registry unavailable")?
            .clone();
        let Some(owner) = owner else {
            return Ok(());
        };
        owner.closing.store(true, Ordering::Release);
        let admission = owner.request_stop();
        let result = owner.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(60), owner.shutdown())
                .await
                .map_err(|_| "Mesh cleanup is still running; original owner retained".to_string())?
        });
        match (admission, result) {
            (Ok(()), Ok(())) => Ok(()),
            (a, b) => Err(format!(
                "Mesh admission: {}; cleanup: {}",
                a.err().unwrap_or_else(|| "closed".into()),
                b.err().unwrap_or_else(|| "settled".into())
            )),
        }
    }
    pub(super) fn provider_joined(&self) -> Result<()> {
        let mut slot = self
            .owner
            .lock()
            .map_err(|_| "Mesh registry unavailable after Provider join")?;
        if let Some(owner) = slot.as_ref() {
            if !owner.closing.load(Ordering::Acquire)
                || !owner.cleanup_complete.load(Ordering::Acquire)
                || owner
                    .ledger
                    .lock()
                    .map_err(|_| "Mesh receipt lock unavailable")?
                    .pending
                    .is_some()
            {
                return Err("Mesh owner was not settled before Provider join".into());
            }
            packets::provider_joined(owner)?;
        }
        slot.take();
        Ok(())
    }
}
fn open(raw: &str) -> Result<String> {
    let binding: Open = parse(raw)?;
    if !hex_id(&binding.account, 64) || !hex_id(&binding.provider_generation, 64) {
        return Err("Invalid expected mesh Provider".into());
    }
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    let mut mobile = super::mobile()
        .lock()
        .map_err(|_| "Mobile Provider unavailable")?;
    let mobile = mobile.as_mut().ok_or("Centeral is not bootstrapped")?;
    let context = mobile
        .request_context_for_account(&binding.account)?
        .ok_or("Mesh account changed")?;
    if context.provider_generation != binding.provider_generation {
        return Err("Mesh Provider changed".into());
    }
    let controller = mobile
        .provider
        .as_ref()
        .ok_or("Provider is not running")?
        .device_mesh_controller();
    mobile
        .mesh
        .open(binding, context, controller)
        .map(|v| v.to_string())
}
fn registry() -> Result<Arc<Registry>> {
    super::mobile()
        .lock()
        .map_err(|_| "Mobile Provider unavailable")?
        .as_ref()
        .map(|m| m.mesh.clone())
        .ok_or("Original MobileRuntime is temporarily unavailable or stopped".into())
}
fn invoke(raw: &str) -> Result<String> {
    let invocation: Invocation = parse(raw)?;
    let owner = registry()?.lookup(&invocation.binding)?;
    let dispatch = owner.begin(invocation.sequence, invocation.action, false)?;
    owner.wait_dispatch(dispatch).map(|v| v.to_string())
}
fn reconcile(raw: &str) -> Result<String> {
    let binding: Binding = parse(raw)?;
    if let Some(closed) = packets::closed_receipt(&binding)? {
        return Ok(closed.to_string());
    }
    registry()?
        .lookup(&binding)?
        .reconcile()
        .map(|v| v.to_string())
}
fn request_stop(raw: &str) -> Result<String> {
    let binding: Binding = parse(raw)?;
    if let Some(closed) = packets::closed_receipt(&binding)? {
        return Ok(closed.to_string());
    }
    let owner = registry()?.lookup(&binding)?;
    owner.request_stop()?;
    Ok(json!({"binding":binding,"admission_closed":true,"cleanup_complete":false,"native_ready":false}).to_string())
}

macro_rules! entry {
    ($name:ident,$operation:ident) => {
        #[cfg_attr(
            not(feature = "android-release-pruned-jni"),
            expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
        )]
        #[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
        pub extern "system" fn $name<'a>(
            mut env: EnvUnowned<'a>,
            _: JClass<'a>,
            request: JString<'a>,
        ) -> jstring {
            #[forbid(unsafe_code)]
            let operation = |env: &mut Env<'a>| {
                let result = super::rust_string(env, &request).and_then(|v| $operation(&v));
                super::java_string(env, result)
            };
            super::jni_entry(&mut env, operation)
        }
    };
}
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeDeviceMeshOpen,
    open
);
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeDeviceMeshInvoke,
    invoke
);
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeDeviceMeshReconcile,
    reconcile
);
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeDeviceMeshRequestStop,
    request_stop
);

#[cfg(test)]
#[path = "device_mesh_tests.rs"]
mod tests;
