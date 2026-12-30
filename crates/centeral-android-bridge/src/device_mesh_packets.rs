//! First-party typed packet copy boundary. No descriptors or generic SDK calls.
use super::{Binding, Owner, Result, parse};
use centeral::service::{
    DeviceMeshPacketLease, DeviceSubnetConnectionHandle, DeviceSubnetNativeLease,
    DeviceSubnetNativeRole, DeviceSubnetWriteOutcome,
};
use jni::{
    Env, EnvUnowned,
    errors::ThrowRuntimeExAndDefault,
    objects::{JByteArray, JClass, JString},
    sys::{jbyteArray, jstring},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, Weak};

#[path = "device_mesh_dns.rs"]
mod dns;

// Original owner survives a lost JNI result and remains reachable during retirement.
static ORIGINAL: Mutex<Option<Weak<Owner>>> = Mutex::new(None);
struct Closed {
    binding: Binding,
    unknown: u64,
}
static CLOSED: Mutex<Option<Closed>> = Mutex::new(None);
pub(super) fn provider_joined(owner: &Owner) -> Result<()> {
    let unknown = owner
        .packets
        .lock()
        .map_err(|_| "Packet registry poisoned")?
        .as_ref()
        .map(|saved| saved.lease.state().map(|state| state.unknown))
        .transpose()?
        .unwrap_or(0);
    *CLOSED
        .lock()
        .map_err(|_| "Packet closure receipt unavailable")? = Some(Closed {
        binding: owner.binding.clone(),
        unknown,
    });
    Ok(())
}
pub(super) fn closed_receipt(binding: &Binding) -> Result<Option<Value>> {
    binding.validate()?;
    Ok(CLOSED
        .lock()
        .map_err(|_| "Packet closure receipt unavailable")?
        .as_ref()
        .filter(|saved| saved.binding == *binding)
        .map(|saved| {
            json!({"binding":saved.binding,"closed":true,
            "writer_joined":true,"cleanup_complete":true,"unknown_delivery":saved.unknown,
            "admission_closed":true,"native_ready":false})
        }))
}
pub(super) fn retain(owner: &Arc<Owner>) -> Result<()> {
    let mut current = ORIGINAL
        .lock()
        .map_err(|_| "Original packet owner lookup poisoned")?;
    if let Some(previous) = current.as_ref().and_then(Weak::upgrade)
        && !Arc::ptr_eq(&previous, owner)
        && closed_receipt(&previous.binding)?.is_none()
    {
        return Err("Original packet owner has not been released".into());
    }
    *current = Some(Arc::downgrade(owner));
    Ok(())
}
fn lookup_owner(binding: &Binding) -> Result<Arc<Owner>> {
    let owner = ORIGINAL
        .lock()
        .map_err(|_| "Original packet owner lookup poisoned")?
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or("Original packet owner no longer exists")?;
    owner.check_binding(binding)?;
    Ok(owner)
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    #[default]
    Endpoint,
    Subnet,
}
#[derive(Clone)]
enum Lease {
    Endpoint(Arc<DeviceMeshPacketLease>),
    Subnet {
        lease: Arc<DeviceSubnetNativeLease>,
        connection: DeviceSubnetConnectionHandle,
    },
}
struct LeaseState {
    stopping: bool,
    joined: bool,
    pending: bool,
    written: u64,
    not_written: u64,
    unknown: u64,
}
impl Lease {
    fn kind(&self) -> Kind {
        match self {
            Self::Endpoint(_) => Kind::Endpoint,
            Self::Subnet { .. } => Kind::Subnet,
        }
    }
    fn state(&self) -> Result<LeaseState> {
        match self {
            Self::Endpoint(lease) => {
                let s = lease.status()?;
                Ok(LeaseState {
                    stopping: s.stopping,
                    joined: s.writer_joined,
                    pending: s.pending_write,
                    written: s.written,
                    not_written: s.not_written,
                    unknown: s.unknown_delivery,
                })
            }
            Self::Subnet { lease, .. } => {
                let s = lease.status()?;
                Ok(LeaseState {
                    stopping: s.stopping,
                    joined: s.writer_joined,
                    pending: s.pending_write,
                    written: s.written,
                    not_written: s.not_attempted,
                    unknown: s.unknown_delivery,
                })
            }
        }
    }
    fn request_stop(&self) {
        match self {
            Self::Endpoint(lease) => lease.request_stop(),
            Self::Subnet { lease, .. } => lease.request_stop(),
        }
    }
    async fn current(&self) -> Result<bool> {
        match self {
            Self::Endpoint(lease) => lease.validate_current().await,
            Self::Subnet { lease, .. } => lease.validate_current().await.map(|()| true),
        }
    }
    async fn send(&self, bytes: Vec<u8>) -> Result<bool> {
        match self {
            Self::Endpoint(lease) => lease.send(bytes).await,
            Self::Subnet { lease, .. } => lease.send(bytes).await.map(|()| true),
        }
    }
    async fn poll(&self) -> Result<Option<(u64, Vec<u8>)>> {
        match self {
            Self::Endpoint(lease) => lease
                .poll()
                .await
                .map(|write| write.map(|w| (w.id, w.bytes))),
            Self::Subnet { lease, .. } => lease
                .poll()
                .await
                .map(|write| write.map(|w| (w.id, w.bytes))),
        }
    }
    fn settle(&self, id: u64, written: bool) -> Result<()> {
        match self {
            Self::Endpoint(lease) => lease.settle_write(id, written),
            Self::Subnet { lease, .. } => lease.settle_write(
                id,
                if written {
                    DeviceSubnetWriteOutcome::Written
                } else {
                    DeviceSubnetWriteOutcome::NotAttempted
                },
            ),
        }
    }
    async fn writer_joined(&self) -> Result<u64> {
        match self {
            Self::Endpoint(lease) => lease
                .writer_joined()
                .await
                .map(|status| status.unknown_delivery),
            Self::Subnet { lease, connection } => {
                connection.platform_writer_joined().await?;
                Ok(lease.status()?.unknown_delivery)
            }
        }
    }
}
pub(super) struct Packets {
    token: String,
    lease: Lease,
    receipt: Value,
    dns: Option<dns::NativeDns>,
    dns_stopped: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    binding: Binding,
    lease: String,
    #[serde(default)]
    kind: Kind,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settlement {
    binding: Binding,
    lease: String,
    #[serde(default)]
    kind: Kind,
    id: u64,
    written: bool,
}
fn lookup(request: &Request) -> Result<(Arc<Owner>, Lease)> {
    let owner = lookup_owner(&request.binding)?;
    let lease = {
        let saved = owner
            .packets
            .lock()
            .map_err(|_| "Packet registry poisoned")?;
        let saved = saved.as_ref().ok_or("Original packet lease missing")?;
        if saved.token != request.lease || saved.lease.kind() != request.kind {
            return Err("Original packet lease identity or role changed".into());
        }
        saved.lease.clone()
    };
    Ok((owner, lease))
}
pub(super) fn ensure_available(owner: &Owner) -> Result<()> {
    if let Some(saved) = owner
        .packets
        .lock()
        .map_err(|_| "Packet registry poisoned")?
        .as_ref()
        && !saved.lease.state()?.joined
    {
        return Err("Original packet writer still owned; Stop and finish cleanup first".into());
    }
    Ok(())
}
fn publish(owner: &Owner, token: String, lease: Lease, receipt: Value) -> Result<Value> {
    let mut slot = owner
        .packets
        .lock()
        .map_err(|_| "Packet registry poisoned")?;
    // One serialized original command owns this slot. Retain even after Stop.
    if slot
        .as_ref()
        .is_some_and(|saved| !saved.lease.state().is_ok_and(|s| s.joined))
    {
        lease.request_stop();
        return Err("Original packet writer cannot be replaced".into());
    }
    *slot = Some(Packets {
        token,
        lease: lease.clone(),
        receipt: receipt.clone(),
        dns: None,
        dns_stopped: false,
    });
    if !owner.active() {
        lease.request_stop();
    }
    Ok(receipt)
}
pub(super) async fn open(owner: &Owner, devices: &[String]) -> Result<Value> {
    if !owner.active() {
        return Err("Mesh admission is closed".into());
    }
    ensure_available(owner)?;
    if owner
        .subnet
        .lock()
        .map_err(|_| "Original subnet registry poisoned")?
        .is_some()
    {
        return Err("Finish the original subnet owner before opening endpoint packets".into());
    }
    owner
        .cleanup_complete
        .store(false, std::sync::atomic::Ordering::Release);
    let lease = Arc::new(owner.controller.packet_lease(devices).await?);
    let token = hex::encode(rand::random::<[u8; 16]>());
    let plan = lease.plan();
    let receipt = json!({"kind":"endpoint","lease":token,"local_address":plan.local_address.to_string(),"mtu":plan.mtu,
        "peers":plan.peer_addresses.iter().map(|(device,address)|json!({"device":device,"address":address.to_string()})).collect::<Vec<_>>(),"native_ready":false});
    publish(owner, token, Lease::Endpoint(lease), receipt)
}
pub(super) async fn open_subnet(owner: &Owner, token: &str) -> Result<Value> {
    if !owner.active() {
        return Err("Consumer admission is closed".into());
    }
    ensure_available(owner)?;
    let connection = super::subnets::original(owner, token)?;
    owner
        .cleanup_complete
        .store(false, std::sync::atomic::Ordering::Release);
    let lease = Arc::new(connection.claim_platform_consumer().await?);
    let plan = lease.plan();
    if plan.role != DeviceSubnetNativeRole::Consumer
        || plan.local_address != plan.consumer_address
        || plan.account != owner.binding.account
        || !super::positive_long(plan.generation)
        || !super::positive_long(connection.operation().sequence)
        || !super::positive_long(plan.grant_revision)
        || !super::positive_long(plan.publication_revision)
        || !super::positive_long(plan.expires_at_ms)
    {
        lease.request_stop();
        return Err("Original platform Consumer plan differs or exceeds Android counters".into());
    }
    let id = hex::encode(rand::random::<[u8; 16]>());
    let receipt = json!({"kind":"subnet","lease":id,"connection":token,"operation":connection.operation(),
        "account":plan.account,"local_device":plan.local_device,"remote_device":plan.remote_device,
        "provider_instance":plan.provider_instance,"session":plan.session,"generation":plan.generation,
        "local_address":plan.local_address.to_string(),"consumer_address":plan.consumer_address.to_string(),
        "prefix":format!("{}/{}",plan.prefix.network(),plan.prefix.length()),"mtu":plan.mtu,"grant_revision":plan.grant_revision,
        "publication_revision":plan.publication_revision,"expires_at_ms":plan.expires_at_ms,"native_ready":false});
    publish(owner, id, Lease::Subnet { lease, connection }, receipt)
}
pub(super) fn summary(owner: &Owner) -> Result<Value> {
    let saved = owner
        .packets
        .lock()
        .map_err(|_| "Packet registry poisoned")?;
    let Some(saved) = saved.as_ref() else {
        return Ok(Value::Null);
    };
    let mut receipt = saved.receipt.clone();
    let state = saved.lease.state()?;
    receipt["stopping"] = json!(state.stopping);
    receipt["writer_joined"] = json!(state.joined);
    Ok(receipt)
}
fn state(raw: &str) -> Result<String> {
    let request: Request = parse(raw)?;
    let (owner, lease) = lookup(&request)?;
    let s = lease.state()?;
    let current = !s.stopping && owner.runtime.block_on(lease.current())?;
    Ok(json!({"current_binding":current,"stopping":s.stopping,"writer_joined":s.joined,"pending_write":s.pending,
        "written":s.written,"not_written":s.not_written,"unknown_delivery":s.unknown,"native_ready":false}).to_string())
}
fn name_request(raw: &str, length: usize) -> Result<Request> {
    if !(12..=centeral_sdk::device_names::MAX_MESSAGE).contains(&length) {
        return Err("Invalid bounded device-name question length".into());
    }
    let request: Request = parse(raw)?;
    request.binding.validate()?;
    if request.kind != Kind::Endpoint || !super::hex_id(&request.lease, 32) {
        return Err("An original Endpoint packet lease is required for device names".into());
    }
    Ok(request)
}
fn answer_name(raw: &str, question: &[u8]) -> Result<Vec<u8>> {
    let request = name_request(raw, question.len())?;
    let (owner, lease) = lookup(&request)?;
    let Lease::Endpoint(lease) = lease else {
        return Err("An original Endpoint packet lease is required for device names".into());
    };
    let epoch = owner.stop_epoch.load(std::sync::atomic::Ordering::Acquire);
    if !owner.active() {
        return Err("The original device-name owner is stopping".into());
    }
    // This borrows the original lease's read-only query future; it creates no
    // detached task. Stop/retirement cannot be replaced by a current runtime.
    let answer = owner.runtime.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            lease.answer_name(question),
        )
        .await
        .map_err(|_| "The original device-name query did not complete in time".to_string())?
    })?;
    let status = lease.status()?;
    if !owner.active()
        || owner.stop_epoch.load(std::sync::atomic::Ordering::Acquire) != epoch
        || status.stopping
        || status.writer_joined
    {
        return Err("The original device-name owner stopped during the query".into());
    }
    if !(12..=centeral_sdk::device_names::MAX_MESSAGE).contains(&answer.len()) {
        return Err("The original device-name response exceeded its bound".into());
    }
    // A fresh answer, not a TUN delivery grant. The Kotlin slot fences its write.
    Ok(answer)
}
fn settle(raw: &str) -> Result<String> {
    let request: Settlement = parse(raw)?;
    let (_, lease) = lookup(&Request {
        binding: request.binding,
        lease: request.lease,
        kind: request.kind,
    })?;
    lease.settle(request.id, request.written)?;
    Ok(json!({"id":request.id,"written":request.written}).to_string())
}
// Only the original Kotlin slot calls this after writer join and all OS-resource
// closure, including a lost PacketOpen result. Nothing is inferred from timeout.
fn cleanup(raw: &str) -> Result<String> {
    let binding: Binding = parse(raw)?;
    if let Some(closed) = closed_receipt(&binding)? {
        return Ok(closed.to_string());
    }
    let owner = lookup_owner(&binding)?;
    owner.request_stop()?;
    dns::stop_original(&owner)?;
    let unknown = owner.runtime.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let pending = owner
                .ledger
                .lock()
                .map_err(|_| "Mesh command ledger poisoned")?
                .pending
                .clone();
            if let Some(pending) = pending {
                owner.settle(&pending).await?;
            }
            let lease = owner
                .packets
                .lock()
                .map_err(|_| "Packet registry poisoned")?
                .as_ref()
                .map(|saved| saved.lease.clone());
            let unknown = if let Some(lease) = lease {
                lease.writer_joined().await?
            } else {
                0
            };
            // May own an activated preparation even if packet-open delivery failed.
            super::subnets::writer_joined(&owner).await?;
            owner.shutdown().await?;
            Ok::<_, String>(unknown)
        })
        .await
        .map_err(|_| "Original platform cleanup remains pending".to_string())?
    })?;
    Ok(json!({"writer_joined":true,"cleanup_complete":true,"unknown_delivery":unknown,"native_ready":false}).to_string())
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
                let result =
                    super::super::rust_string(env, &request).and_then(|raw| $operation(&raw));
                super::super::java_string(env, result)
            };
            super::super::jni_entry(&mut env, operation)
        }
    };
}
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeMeshPacketStatus,
    state
);
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeMeshPacketCleanup,
    cleanup
);
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeMeshPacketSettle,
    settle
);
entry!(
    Java_com_smallthingz_centeral_RustBridge_nativeMeshPacketDns,
    dns_exchange
);
fn dns_exchange(raw: &str) -> Result<String> {
    dns::exchange(raw)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeMeshPacketSend<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
    packet: JByteArray<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            let length = packet.len(env).map_err(|error| error.to_string())?;
            if !(20..=1280).contains(&length) {
                return Err("Invalid mesh JNI packet length".into());
            }
            let request: Request = parse(&super::super::rust_string(env, &request)?)?;
            let (owner, lease) = lookup(&request)?;
            let bytes = env
                .convert_byte_array(&packet)
                .map_err(|error| error.to_string())?;
            let queued = owner.runtime.block_on(lease.send(bytes))?;
            Ok(json!({"queued":queued,"delivery_confirmed":false}).to_string())
        })();
        super::super::java_string(env, result)
    };
    super::super::jni_entry(&mut env, operation)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeMeshPacketPoll<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
) -> jbyteArray {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| -> jni::errors::Result<jbyteArray> {
        let result = (|| {
            let request: Request = parse(&super::super::rust_string(env, &request)?)?;
            let (owner, lease) = lookup(&request)?;
            let write = owner.runtime.block_on(lease.poll())?;
            let mut bytes = Vec::new();
            if let Some(write) = write {
                bytes.extend_from_slice(&write.0.to_be_bytes());
                bytes.extend_from_slice(&write.1);
            }
            Ok::<_, String>(bytes)
        })();
        match result {
            Ok(bytes) => env.byte_array_from_slice(&bytes).map(JByteArray::into_raw),
            Err(error) => {
                let _ = super::super::java_string(env, Err(error));
                Ok(std::ptr::null_mut())
            }
        }
    };
    env.with_env(operation)
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeMeshPacketAnswerName<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request: JString<'a>,
    question: JByteArray<'a>,
) -> jbyteArray {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| -> jni::errors::Result<jbyteArray> {
        let result = (|| {
            let length = question.len(env).map_err(|error| error.to_string())?;
            let raw = super::super::rust_string(env, &request)?;
            // Bound the Java allocation before copying any query bytes.
            name_request(&raw, length)?;
            let bytes = env
                .convert_byte_array(&question)
                .map_err(|error| error.to_string())?;
            answer_name(&raw, &bytes)
        })();
        match result {
            Ok(bytes) => env.byte_array_from_slice(&bytes).map(JByteArray::into_raw),
            Err(error) => {
                let _ = super::super::java_string(env, Err(error));
                Ok(std::ptr::null_mut())
            }
        }
    };
    env.with_env(operation)
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[cfg(test)]
mod name_tests {
    use super::*;
    fn request() -> Value {
        json!({"binding":{"account":hex::encode([1;32]),"provider_generation":hex::encode([2;32]),
            "owner":hex::encode([3;16])},"lease":hex::encode([4;16]),"kind":"endpoint"})
    }
    #[test]
    fn name_boundary_rejects_subnet_and_unbound_control_before_owner_lookup() {
        let mut value = request();
        assert!(name_request(&value.to_string(), 12).is_ok());
        value["kind"] = json!("subnet");
        assert!(
            answer_name(&value.to_string(), &[0; 12])
                .unwrap_err()
                .contains("Endpoint")
        );
        value = request();
        value["lease"] = json!("not-an-original-token");
        assert!(name_request(&value.to_string(), 12).is_err());
        value = request();
        value["binding"]["provider_generation"] = json!("replacement");
        assert!(name_request(&value.to_string(), 12).is_err());
        value = request();
        value["resolver"] = json!("new-default-network");
        assert!(name_request(&value.to_string(), 12).is_err());
    }
    #[test]
    fn name_boundary_bounds_raw_messages_before_owner_lookup() {
        let raw = request().to_string();
        for size in [0, 11, centeral_sdk::device_names::MAX_MESSAGE + 1] {
            assert!(
                answer_name(&raw, &vec![0; size])
                    .unwrap_err()
                    .contains("length")
            );
        }
        assert!(name_request(&raw, 12).is_ok());
        assert!(name_request(&raw, centeral_sdk::device_names::MAX_MESSAGE).is_ok());
    }
}
