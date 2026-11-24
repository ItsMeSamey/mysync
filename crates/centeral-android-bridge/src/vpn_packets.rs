//! Private first-party VPN JNI owner. Binary batches cross JNI and Provider IPC.
#![deny(unsafe_code)]
#[cfg(test)]
#[path = "vpn_packets_ownership_tests.rs"]
mod ownership_tests;
use centeral_sdk::vpn::PacketDirection;
use centeral_sdk::vpn_packet_lane::{
    MAX_DATAGRAM_BYTES, MAX_PACKETS, VpnPacketBinding, VpnPacketLane,
};
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jbyteArray, jint, jstring};
use jni::{Env, EnvUnowned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

const MAX_ATTACH_BYTES: usize = 8192;
const MAX_JNI_BYTES: usize = 8 + MAX_PACKETS * (2 + MAX_DATAGRAM_BYTES);
const QUEUED_BATCHES: usize = 4;
const QUEUED_PACKETS: usize = MAX_PACKETS * QUEUED_BATCHES;
const STOP_WAIT: Duration = Duration::from_secs(5);
#[cfg(feature = "qa-app-id")]
pub(super) const APP_ID: &str = "com.smallthingz.centeral.network.qa";
#[cfg(not(feature = "qa-app-id"))]
pub(super) const APP_ID: &str = "com.smallthingz.centeral.network";

#[derive(Clone, PartialEq, Eq)]
struct Owner {
    account_generation: u64,
    provider_generation: String,
    binding: VpnPacketBinding,
}
impl Owner {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_ATTACH_BYTES {
            return Err("VPN attach control exceeds limit".into());
        }
        let value: Value = serde_json::from_str(raw).map_err(|_| "Invalid VPN attach control")?;
        if value.as_object().map(|o| o.len()) != Some(3) {
            return Err("Unexpected VPN attach fields".into());
        }
        let account_generation = value
            .get("account_generation")
            .and_then(Value::as_u64)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or("Invalid VPN account generation")?;
        let provider_generation = value
            .get("provider_generation")
            .and_then(Value::as_str)
            .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("Invalid VPN Provider generation")?
            .to_owned();
        let binding: VpnPacketBinding =
            serde_json::from_value(value.get("binding").ok_or("Missing VPN binding")?.clone())
                .map_err(|_| "Invalid VPN packet binding")?;
        binding.validate().map_err(|e| e.to_string())?;
        if binding.operation.sequence > i64::MAX as u64 || binding.after_sequence > i64::MAX as u64
        {
            return Err("VPN sequence exceeds Android signed range".into());
        }
        Ok(Self {
            account_generation,
            provider_generation,
            binding,
        })
    }
    fn json(&self) -> Value {
        json!({"account_public_key":self.binding.account_public_key,
        "account_generation":self.account_generation,"provider_generation":self.provider_generation,
        "session_id":self.binding.session_id,"operation_namespace":self.binding.operation.namespace,
        "operation_sequence":self.binding.operation.sequence})
    }
}
#[derive(Default)]
struct State {
    outgoing: VecDeque<Vec<Vec<u8>>>,
    incoming: VecDeque<Vec<u8>>,
    stopping: bool,
    queues_closed: bool,
    provider_lane_closed: bool,
    joined: bool,
    failure: Option<String>,
}
struct Entry {
    owner: Owner,
    runtime: Arc<tokio::runtime::Runtime>,
    state: Mutex<State>,
    changed: Condvar,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}
// One namespace slot is reserved BEFORE opening a lane. The monotonic barrier
// prevents a delayed attach after a lost response from reviving a retired operation.
struct Retirement {
    through: u64,
    last: Option<(Owner, Value)>,
}
static RETIREMENTS: OnceLock<Mutex<BTreeMap<String, Retirement>>> = OnceLock::new();
fn retirements() -> &'static Mutex<BTreeMap<String, Retirement>> {
    RETIREMENTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}
fn scope(owner: &Owner) -> String {
    format!(
        "{}:{}:{}:{}",
        owner.binding.account_public_key,
        owner.provider_generation,
        owner.account_generation,
        owner.binding.operation.namespace
    )
}
fn reserve(owner: &Owner, retiring: bool) -> Result<(), String> {
    let mut scopes = retirements()
        .lock()
        .map_err(|_| "VPN operation retirement store unavailable")?;
    let key = scope(owner);
    if !scopes.contains_key(&key) && scopes.len() >= 64 {
        return Err(
            "VPN operation namespace capacity reached; existing owners remain retained".into(),
        );
    }
    let marker = scopes.entry(key).or_insert(Retirement {
        through: 0,
        last: None,
    });
    if retiring {
        marker.through = marker.through.max(owner.binding.operation.sequence);
    } else if owner.binding.operation.sequence <= marker.through {
        return Err("VPN packet operation is retired and cannot attach again".into());
    }
    Ok(())
}
fn retain_retirement(owner: &Owner, value: &Value) -> Result<(), String> {
    let mut scopes = retirements()
        .lock()
        .map_err(|_| "VPN operation retirement store unavailable")?;
    let marker = scopes
        .get_mut(&scope(owner))
        .ok_or("VPN retirement reservation disappeared")?;
    if owner.binding.operation.sequence == marker.through {
        marker.last = Some((owner.clone(), value.clone()));
    }
    Ok(())
}
static ENTRIES: OnceLock<Mutex<BTreeMap<String, Arc<Entry>>>> = OnceLock::new();
fn entries() -> &'static Mutex<BTreeMap<String, Arc<Entry>>> {
    ENTRIES.get_or_init(|| Mutex::new(BTreeMap::new()))
}
fn entry(handle: &str) -> Result<Arc<Entry>, String> {
    entries()
        .lock()
        .map_err(|_| "VPN owner registry unavailable")?
        .get(handle)
        .cloned()
        .ok_or_else(|| "VPN packet owner is not retained".into())
}

impl Entry {
    fn status(&self) -> Result<Value, String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "VPN packet state unavailable")?;
        Ok(
            json!({"owner":self.owner.json(),"ready":!state.stopping&&!state.queues_closed,
            "stopping":state.stopping,"joined":state.joined,"queues_closed":state.queues_closed,
            "provider_lane_closed":state.provider_lane_closed,"failure":state.failure}),
        )
    }
    fn stop(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.stopping = true;
        }
        self.changed.notify_all();
    }
    fn fail(&self, message: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.stopping = true;
            if state.failure.is_none() {
                state.failure = Some(message.into());
            }
        }
        self.changed.notify_all();
    }
    fn send(&self, packets: Vec<Vec<u8>>) -> Result<bool, String> {
        if packets.len() > MAX_PACKETS {
            return Err("VPN batch exceeds packet limit".into());
        }
        let mut accepted = Vec::with_capacity(packets.len());
        for packet in packets {
            let result = self
                .owner
                .binding
                .validate_datagram(&packet, PacketDirection::FromClient);
            // The lane maps both packet corruption and permission denial to a protocol error.
            // Inspect the typed SDK error only for an intact, opt-in IPv6 envelope.
            if result.is_err()
                && self.owner.binding.network.ipv6.is_some()
                && packet.starts_with(b"CVPN\x01\x00")
                && packet.len() >= 48
                && usize::from(u16::from_be_bytes([packet[6], packet[7]])) == packet.len() - 8
                && packet[8] >> 4 == 6
                && matches!(
                    self.owner.binding.network.validate_packet_policy(
                        &packet[8..],
                        PacketDirection::FromClient,
                        self.owner.binding.access,
                    ),
                    Err(centeral_sdk::vpn::VpnError::Permission)
                )
            {
                continue;
            }
            result.map_err(|e| e.to_string())?;
            accepted.push(packet);
        }
        let packets = accepted;
        let mut state = self
            .state
            .lock()
            .map_err(|_| "VPN packet state unavailable")?;
        if state.stopping || state.queues_closed {
            return Err("VPN packet admission is closed".into());
        }
        if packets.is_empty() {
            return Ok(true);
        }
        if state.outgoing.len() >= QUEUED_BATCHES {
            return Ok(false);
        }
        state.outgoing.push_back(packets);
        Ok(true)
    }
    fn poll(&self, maximum: usize, timeout: Duration) -> Result<Vec<Vec<u8>>, String> {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .map_err(|_| "VPN packet state unavailable")?;
        while state.incoming.is_empty() && !state.stopping && !state.queues_closed {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, remaining)
                .map_err(|_| "VPN receive queue unavailable")?
                .0;
        }
        if let Some(failure) = &state.failure {
            return Err(failure.clone());
        }
        let count = maximum.min(state.incoming.len());
        Ok(state.incoming.drain(..count).collect())
    }
    async fn join(&self, wait: Duration) -> Result<Value, String> {
        self.stop();
        let joining = async {
            let mut task = self.task.lock().await;
            if let Some(owned) = task.as_mut() {
                let result = owned.await;
                *task = None;
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "VPN packet state unavailable")?;
                state.joined = true;
                if result.is_err() {
                    state.queues_closed = true;
                    state.outgoing.clear();
                    state.incoming.clear();
                    if state.failure.is_none() {
                        state.failure =
                            Some("VPN packet worker failed before normal completion".into());
                    }
                }
            }
            Ok::<(), String>(())
        };
        // Timeout drops only this waiter. The same JoinHandle remains retained in task.
        if let Ok(result) = tokio::time::timeout(wait, joining).await {
            result?
        }
        self.status()
    }
}

async fn run(entry: Arc<Entry>, mut lane: VpnPacketLane, shutdown: watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() || shutdown.has_changed().is_err() {
            entry.fail("The original VPN Provider stopped");
            break;
        }
        let batch = {
            let Ok(mut state) = entry.state.lock() else {
                break;
            };
            if state.stopping {
                break;
            }
            state.outgoing.pop_front().unwrap_or_default()
        };
        let wait = if batch.is_empty() { 20 } else { 0 };
        // Exchange owns its framed I/O to completion (bounded by SDK timeout). No periodic
        // select cancels a partially read/written frame, and no failed batch is replayed.
        match lane.exchange(batch, wait).await {
            Ok(packets) => {
                let Ok(mut state) = entry.state.lock() else {
                    break;
                };
                if state.stopping {
                    break;
                }
                if state.incoming.len() + packets.len() > QUEUED_PACKETS {
                    state.failure =
                        Some("VPN receive queue is full; transport stopped without replay".into());
                    state.stopping = true;
                    break;
                }
                state.incoming.extend(packets);
                drop(state);
                entry.changed.notify_all();
            }
            Err(error) => {
                entry.fail(&error.to_string());
                break;
            }
        }
    }
    let closed = lane.close().await;
    // Drop the original socket before publishing local queue closure. Session retirement
    // remains owned by the Android service and uses the original operation/session IDs.
    drop(lane);
    if let Ok(mut state) = entry.state.lock() {
        state.stopping = true;
        state.queues_closed = true;
        state.outgoing.clear();
        state.incoming.clear();
        state.provider_lane_closed = closed.is_ok();
        if let Err(error) = closed
            && state.failure.is_none()
        {
            state.failure = Some(error.to_string());
        }
    }
    entry.changed.notify_all();
}

fn attach(raw: &str) -> Result<String, String> {
    let owner = Owner::parse(raw)?;
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    let mut registry = entries()
        .lock()
        .map_err(|_| "VPN owner registry unavailable")?;
    // A lost JNI attach response can recover ONLY the identical immutable owner. No
    // replacement socket is created while an earlier owner or close receipt is retained.
    if let Some((handle, existing)) = registry.iter().next() {
        if existing.owner != owner {
            return Err("Previous VPN packet owner must finish and be released".into());
        }
        reserve(&owner, false)?;
        let mut status = existing.status()?;
        status["handle"] = handle.clone().into();
        return Ok(status.to_string());
    }
    let context = {
        let mut guard = super::mobile()
            .lock()
            .map_err(|_| "Mobile Provider unavailable")?;
        let mobile = guard.as_mut().ok_or("Centeral has not been bootstrapped")?;
        let context = mobile
            .request_context_for_account(&owner.binding.account_public_key)?
            .ok_or("VPN account changed")?;
        if context.provider_generation != owner.provider_generation {
            return Err("VPN Provider generation changed".into());
        }
        context
    };
    if *context.shutdown.borrow() {
        return Err("VPN Provider is stopping".into());
    }
    reserve(&owner, false)?;
    let runtime = context.runtime.clone();
    let lane = runtime
        .block_on(VpnPacketLane::connect(
            context.endpoint,
            APP_ID.into(),
            owner.binding.clone(),
        ))
        .map_err(|e| e.to_string())?;
    if *context.shutdown.borrow() || context.shutdown.has_changed().is_err() {
        drop(lane);
        return Err("VPN Provider stopped during attach".into());
    }
    let handle = hex::encode(rand::random::<[u8; 16]>());
    let owned = Arc::new(Entry {
        owner,
        runtime: runtime.clone(),
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
        task: tokio::sync::Mutex::new(None),
    });
    let task = runtime.spawn(run(owned.clone(), lane, context.shutdown));
    *owned.task.blocking_lock() = Some(task);
    registry.insert(handle.clone(), owned.clone());
    let mut status = owned.status()?;
    status["handle"] = handle.into();
    Ok(status.to_string())
}

pub(super) fn request_stop_all() {
    if let Ok(registry) = entries().lock() {
        for entry in registry.values() {
            entry.stop();
        }
    }
}
pub(super) fn stop_all() -> Result<(), String> {
    let all: Vec<_> = entries()
        .lock()
        .map_err(|_| "VPN owner registry unavailable")?
        .values()
        .cloned()
        .collect();
    for entry in &all {
        entry.stop();
    }
    for entry in all {
        let status = entry.runtime.block_on(entry.join(STOP_WAIT))?;
        if status["joined"] != true || status["queues_closed"] != true {
            return Err("VPN packet worker cleanup is pending".into());
        }
    }
    Ok(())
}
fn retire(raw: &str, wait: Duration) -> Result<String, String> {
    let owner = Owner::parse(raw)?;
    // This waits for any earlier synchronous attach dispatch to leave the same lock.
    // A terminal barrier is committed before waiting for the exact task's join.
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    let owned = {
        let registry = entries()
            .lock()
            .map_err(|_| "VPN owner registry unavailable")?;
        if let Some((handle, entry)) = registry.iter().next() {
            if entry.owner != owner {
                return Err("Another immutable VPN packet owner is retained".into());
            }
            Some((handle.clone(), entry.clone()))
        } else {
            None
        }
    };
    reserve(&owner, true)?;
    let status = if let Some((handle, entry)) = owned {
        let mut value = entry.runtime.block_on(entry.join(wait))?;
        value["handle"] = handle.into();
        value
    } else {
        let scopes = retirements()
            .lock()
            .map_err(|_| "VPN retirement store unavailable")?;
        let previous = scopes
            .get(&scope(&owner))
            .and_then(|m| m.last.as_ref())
            .filter(|(old, _)| old == &owner)
            .map(|(_, v)| v.clone());
        previous.unwrap_or_else(|| {
            json!({"owner":owner.json(),"handle":Value::Null,"ready":false,"stopping":true,
            "joined":true,"queues_closed":true,"provider_lane_closed":false,"failure":Value::Null,
            "no_retained_worker":true,"retired_through":owner.binding.operation.sequence})
        })
    };
    retain_retirement(&owner, &status)?;
    Ok(status.to_string())
}
fn release(raw: &str) -> Result<String, String> {
    let owner = Owner::parse(raw)?;
    let _lifecycle = super::MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "Mobile lifecycle unavailable")?;
    let mut registry = entries()
        .lock()
        .map_err(|_| "VPN owner registry unavailable")?;
    let retired = {
        let scopes = retirements()
            .lock()
            .map_err(|_| "VPN retirement store unavailable")?;
        let marker = scopes
            .get(&scope(&owner))
            .ok_or("VPN operation has no retirement barrier")?;
        if marker.through < owner.binding.operation.sequence {
            return Err("VPN operation is not retired".into());
        }
        marker
            .last
            .as_ref()
            .filter(|(old, _)| old == &owner)
            .map(|(_, v)| v.clone())
    };
    let (handle, mut status) = if let Some((handle, entry)) = registry.iter().next() {
        if entry.owner != owner {
            return Err("Another immutable VPN packet owner is retained".into());
        }
        (Some(handle.clone()), entry.status()?)
    } else {
        (
            None,
            retired.ok_or("Original VPN closure receipt is not retained")?,
        )
    };
    if status["joined"] != true || status["queues_closed"] != true {
        return Err("VPN packet worker cleanup is pending".into());
    }
    status["released"] = true.into();
    if let Some(handle) = handle {
        status["handle"] = handle.clone().into();
        registry.remove(&handle);
    }
    retain_retirement(&owner, &status)?;
    Ok(status.to_string())
}

fn decode_batch(bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if bytes.len() < 8 || bytes.len() > MAX_JNI_BYTES || &bytes[..6] != b"CVJB\x01\x00" {
        return Err("Invalid JNI VPN batch".into());
    }
    let count = usize::from(u16::from_be_bytes([bytes[6], bytes[7]]));
    if count > MAX_PACKETS {
        return Err("JNI VPN batch exceeds packet limit".into());
    }
    let mut cursor = 8;
    let mut packets = Vec::with_capacity(count);
    for _ in 0..count {
        let length = bytes
            .get(cursor..cursor + 2)
            .ok_or("Truncated JNI VPN batch")?;
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        cursor += 2;
        if length == 0 || length > MAX_DATAGRAM_BYTES {
            return Err("JNI VPN packet exceeds length limit".into());
        }
        packets.push(
            bytes
                .get(cursor..cursor + length)
                .ok_or("Truncated JNI VPN packet")?
                .to_vec(),
        );
        cursor += length;
    }
    if cursor != bytes.len() {
        return Err("Trailing JNI VPN batch data".into());
    }
    Ok(packets)
}
fn encode_batch(packets: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    if packets.len() > MAX_PACKETS
        || packets
            .iter()
            .any(|p| p.is_empty() || p.len() > MAX_DATAGRAM_BYTES)
    {
        return Err("Invalid outgoing JNI VPN batch".into());
    }
    let mut bytes = b"CVJB\x01\x00".to_vec();
    bytes.extend_from_slice(&(packets.len() as u16).to_be_bytes());
    for packet in packets {
        bytes.extend_from_slice(&(packet.len() as u16).to_be_bytes());
        bytes.extend_from_slice(packet);
    }
    Ok(bytes)
}

#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnPacketAttach<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &request).and_then(|request| attach(&request));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnPacketSend<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
    batch: JByteArray<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            let length = batch.len(env).map_err(|e| e.to_string())?;
            if !(8..=MAX_JNI_BYTES).contains(&length) {
                return Err("JNI VPN batch length exceeds limit".into());
            }
            let handle = super::rust_string(env, &handle)?;
            let owned = entry(&handle)?;
            let bytes = env.convert_byte_array(&batch).map_err(|e| e.to_string())?;
            let queued = owned.send(decode_batch(&bytes)?)?;
            Ok(json!({"owner":owned.owner.json(),"queued":queued}).to_string())
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnPacketPoll<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
    maximum: jint,
    timeout_ms: jint,
) -> jbyteArray {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| -> jni::errors::Result<jbyteArray> {
        let result = (|| {
            if !(1..=16).contains(&maximum) || !(0..=100).contains(&timeout_ms) {
                return Err("Invalid JNI VPN poll bounds".into());
            }
            let handle = super::rust_string(env, &handle)?;
            let owned = entry(&handle)?;
            let packets = owned.poll(maximum as usize, Duration::from_millis(timeout_ms as u64))?;
            Ok((owned, encode_batch(&packets)?))
        })();
        match result {
            Ok((owned, bytes)) => match env.byte_array_from_slice(&bytes) {
                Ok(array) => Ok(JByteArray::into_raw(array)),
                Err(error) => {
                    owned.fail("JNI VPN receive delivery failed");
                    Err(error)
                }
            },
            Err(error) => {
                let _ = super::java_string(env, Err(error));
                Ok(std::ptr::null_mut())
            }
        }
    };
    env.with_env(operation)
        .resolve::<ThrowRuntimeExAndDefault>()
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnPacketStatus<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle)
            .and_then(|h| entry(&h)?.status().map(|v| v.to_string()));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnPacketRetire<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
    timeout_ms: jint,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            if !(0..=5000).contains(&timeout_ms) {
                return Err("Invalid VPN close wait".into());
            }
            retire(
                &super::rust_string(env, &request)?,
                Duration::from_millis(timeout_ms as u64),
            )
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnPacketRelease<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = super::rust_string(env, &handle).and_then(|h| release(&h));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary_jni_roundtrip_preserves_zero_high_bytes_and_boundaries() {
        let packets = vec![vec![0, 255, 128], vec![7; 9008]];
        let encoded = encode_batch(&packets).unwrap();
        assert_eq!(decode_batch(&encoded).unwrap(), packets);
        assert!(!encoded.starts_with(b"["));
    }
    #[test]
    fn binary_jni_rejects_truncation_trailing_bytes_and_excess_counts() {
        let mut frame = encode_batch(&[vec![1, 2, 3]]).unwrap();
        frame.pop();
        assert!(decode_batch(&frame).is_err());
        let mut frame = encode_batch(&[]).unwrap();
        frame.push(1);
        assert!(decode_batch(&frame).is_err());
        frame = encode_batch(&[]).unwrap();
        frame[7] = 17;
        assert!(decode_batch(&frame).is_err());
    }
    #[test]
    fn binary_jni_rejects_oversized_packet_before_copy() {
        let mut frame = b"CVJB\x01\x00\x00\x01".to_vec();
        frame.extend_from_slice(&9009u16.to_be_bytes());
        assert!(decode_batch(&frame).is_err());
        assert!(encode_batch(&vec![vec![1]; 17]).is_err());
    }
}
