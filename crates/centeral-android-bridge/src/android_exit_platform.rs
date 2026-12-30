//! JNI typed egress. Java receives only the socket destination and transport payload.
use super::{
    android_exit_flows::{ConnectedDatagram, OriginalNetwork},
    android_exit_ipv4::ExitFlowKey,
    android_exit_system_dns::{PlatformDns, SystemDnsPoll},
    android_exit_worker::{ExitOwner, ExitWorker},
};
use centeral_sdk::device_dns::subnet_tcp::{FlowAuthority, FlowStream};
use jni::{
    Env, EnvUnowned, JValue, JavaVM, jni_sig, jni_str,
    objects::{Global, JClass, JObject, JString},
    sys::jstring,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Platform(Arc<Original>);
struct Original {
    vm: JavaVM,
    callback: Global<JObject<'static>>,
    connects: Mutex<(i64, BTreeMap<ExitFlowKey, i64>)>,
}

fn failed() -> io::Error {
    io::Error::other("Original exit platform callback failed")
}

impl Platform {
    fn new(env: &mut Env<'_>, callback: &JObject<'_>) -> Result<Self, String> {
        let vm = env
            .get_java_vm()
            .map_err(|_| "Original exit VM unavailable")?;
        let callback = env
            .new_global_ref(callback)
            .map_err(|_| "Original exit platform unavailable")?;
        Ok(Self(Arc::new(Original {
            vm,
            callback,
            connects: Mutex::new((0, BTreeMap::new())),
        })))
    }
    fn call<R>(
        &self,
        f: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> jni::errors::Result<R>,
    ) -> io::Result<R> {
        self.0
            .vm
            .attach_current_thread(|env| {
                let result = f(env, self.0.callback.as_obj());
                if result.is_err() && env.exception_check() {
                    env.exception_clear();
                }
                result
            })
            .map_err(|_| failed())
    }
    fn allocate(&self) -> io::Result<i64> {
        let mut connects = self.0.connects.lock().map_err(|_| failed())?;
        connects.0 = connects.0.checked_add(1).ok_or_else(failed)?;
        Ok(connects.0)
    }
    fn begin(&self, id: i64, dst: SocketAddrV4, udp: bool) -> io::Result<()> {
        let success = self.call(|env, object| {
            let address = env.byte_array_from_slice(&dst.ip().octets())?;
            let method = if udp {
                jni_str!("beginUdp")
            } else {
                jni_str!("beginTcp")
            };
            env.call_method(
                object,
                method,
                jni_sig!("(J[BI)Z"),
                &[
                    JValue::Long(id),
                    JValue::Object(address.as_ref()),
                    JValue::Int(dst.port().into()),
                ],
            )?
            .z()
        })?;
        if success { Ok(()) } else { Err(failed()) }
    }
    fn close(&self, id: i64, udp: bool) {
        // The platform still tracks unresolved socket close and joins from shutdownOriginal.
        let _ = self.call(|env, object| {
            let method = if udp {
                jni_str!("closeUdp")
            } else {
                jni_str!("closeTcp")
            };
            env.call_method(object, method, jni_sig!("(J)V"), &[JValue::Long(id)])?
                .v()
        });
    }
    fn move_data(&self, id: i64, udp: bool, data: Result<&[u8], &mut [u8]>) -> io::Result<i32> {
        self.call(|env, object| {
            let reading = data.is_err();
            let method = match (udp, reading) {
                (false, false) => jni_str!("writeTcp"),
                (false, true) => jni_str!("readTcp"),
                (true, false) => jni_str!("sendUdp"),
                (true, true) => jni_str!("readUdp"),
            };
            let array = match &data {
                Ok(input) => env.byte_array_from_slice(input)?,
                Err(output) => env.new_byte_array(output.len())?,
            };
            let count = env
                .call_method(
                    object,
                    method,
                    jni_sig!("(J[B)I"),
                    &[JValue::Long(id), JValue::Object(array.as_ref())],
                )?
                .i()?;
            if let Err(output) = data
                && count > 0
                && (count as usize) <= output.len()
            {
                output[..count as usize]
                    .copy_from_slice(&env.convert_byte_array(&array)?[..count as usize]);
            }
            Ok(count)
        })
    }
}
impl FlowAuthority for Platform {
    fn current<R>(&self, action: impl FnOnce() -> io::Result<R>) -> io::Result<R> {
        let live = self.call(|env, object| {
            env.call_method(object, jni_str!("isCurrent"), jni_sig!("()Z"), &[])?
                .z()
        })?;
        if live {
            action()
        } else {
            Err(io::ErrorKind::NotConnected.into())
        }
    }
}
impl OriginalNetwork for Platform {
    type Tcp = Tcp;
    type Udp = Udp;
    fn tcp(&self, flow: ExitFlowKey) -> io::Result<Option<Tcp>> {
        let existing = self
            .0
            .connects
            .lock()
            .map_err(|_| failed())?
            .1
            .get(&flow)
            .copied();
        let id = if let Some(id) = existing {
            id
        } else {
            let id = self.allocate()?;
            self.0
                .connects
                .lock()
                .map_err(|_| failed())?
                .1
                .insert(flow, id);
            self.begin(id, flow.destination, false)?;
            id
        };
        let status = self.call(|env, object| {
            env.call_method(
                object,
                jni_str!("probeTcp"),
                jni_sig!("(J)I"),
                &[JValue::Long(id)],
            )?
            .i()
        })?;
        match status {
            0 => Ok(None),
            1 => {
                self.0
                    .connects
                    .lock()
                    .map_err(|_| failed())?
                    .1
                    .remove(&flow);
                Ok(Some(Tcp(self.clone(), id)))
            }
            _ => Err(failed()),
        }
    }
    fn udp(&self, dst: SocketAddrV4) -> io::Result<Udp> {
        let id = self.allocate()?;
        let owner = Udp(self.clone(), id);
        self.begin(id, dst, true)?;
        Ok(owner)
    }
    fn cancel_connect(&self, flow: ExitFlowKey) {
        if let Ok(mut connects) = self.0.connects.lock()
            && let Some(id) = connects.1.remove(&flow)
        {
            self.close(id, false);
        }
    }
}
impl PlatformDns for Platform {
    fn begin_system_dns(&self, token: u64, query: &[u8]) -> io::Result<bool> {
        if !(12..=4096).contains(&query.len()) {
            return Err(failed());
        }
        let id = i64::try_from(token).map_err(|_| failed())?;
        if id <= 0 {
            return Err(failed());
        }
        self.call(|env, object| {
            let bytes = env.byte_array_from_slice(query)?;
            env.call_method(
                object,
                jni_str!("beginSystemDns"),
                jni_sig!("(J[B)Z"),
                &[JValue::Long(id), JValue::Object(bytes.as_ref())],
            )?
            .z()
        })
    }

    fn poll_system_dns(&self, token: u64, answer: &mut [u8]) -> io::Result<SystemDnsPoll> {
        if answer.len() != 8192 {
            return Err(failed());
        }
        let id = i64::try_from(token).map_err(|_| failed())?;
        let count = self.call(|env, object| {
            let bytes = env.new_byte_array(answer.len())?;
            let count = env
                .call_method(
                    object,
                    jni_str!("pollSystemDns"),
                    jni_sig!("(J[B)I"),
                    &[JValue::Long(id), JValue::Object(bytes.as_ref())],
                )?
                .i()?;
            if let Ok(length) = usize::try_from(count)
                && length > 0
                && length <= answer.len()
            {
                answer[..length].copy_from_slice(&env.convert_byte_array(&bytes)?[..length]);
            }
            Ok(count)
        })?;
        match count {
            0 => Ok(SystemDnsPoll::Pending),
            -1 => Ok(SystemDnsPoll::Unavailable),
            positive if positive > 0 && positive as usize <= answer.len() => {
                Ok(SystemDnsPoll::Answer(positive as usize))
            }
            _ => Err(failed()),
        }
    }

    fn cancel_system_dns(&self, token: u64) {
        if let Ok(id) = i64::try_from(token) {
            // The original Kotlin shutdown retains any cancellation debt.
            let _ = self.call(|env, object| {
                env.call_method(
                    object,
                    jni_str!("cancelSystemDns"),
                    jni_sig!("(J)V"),
                    &[JValue::Long(id)],
                )?
                .v()
            });
        }
    }
}

impl ExitOwner for Platform {
    fn matches_dns(&self, dns: &[IpAddr]) -> io::Result<()> {
        let dns = dns
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let matches = self.call(|env, object| {
            let array = env.new_string(&dns)?;
            env.call_method(
                object,
                jni_str!("matchesDns"),
                jni_sig!("(Ljava/lang/String;)Z"),
                &[JValue::Object(array.as_ref())],
            )?
            .z()
        })?;
        if matches { Ok(()) } else { Err(failed()) }
    }
    fn bind_protected_ipv4(&self, protected: &BTreeSet<Ipv4Addr>) -> io::Result<()> {
        let text = protected
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let bound = self.call(|env, object| {
            let value = env.new_string(&text)?;
            env.call_method(
                object,
                jni_str!("bindProtectedIpv4"),
                jni_sig!("(Ljava/lang/String;)Z"),
                &[JValue::Object(value.as_ref())],
            )?
            .z()
        })?;
        if bound { Ok(()) } else { Err(failed()) }
    }

    fn shutdown_original(&self) -> io::Result<()> {
        let joined = self.call(|env, object| {
            env.call_method(object, jni_str!("shutdownOriginal"), jni_sig!("()Z"), &[])?
                .z()
        })?;
        if joined { Ok(()) } else { Err(failed()) }
    }
}

struct Tcp(Platform, i64);
impl Read for Tcp {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let capacity = output.len();
        match self.0.move_data(self.1, false, Err(output))? {
            -1 => Ok(0),
            0 => Err(io::ErrorKind::WouldBlock.into()),
            n if n > 0 && n as usize <= capacity => Ok(n as usize),
            _ => Err(failed()),
        }
    }
}
impl Write for Tcp {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.0.move_data(self.1, false, Ok(bytes))? {
            0 => Err(io::ErrorKind::WouldBlock.into()),
            n if n > 0 && n as usize <= bytes.len() => Ok(n as usize),
            _ => Err(failed()),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl FlowStream for Tcp {
    fn finish_output(&mut self) -> io::Result<()> {
        let done = self.0.call(|env, object| {
            env.call_method(
                object,
                jni_str!("finishTcp"),
                jni_sig!("(J)Z"),
                &[JValue::Long(self.1)],
            )?
            .z()
        })?;
        if done { Ok(()) } else { Err(failed()) }
    }
}
impl Drop for Tcp {
    fn drop(&mut self) {
        self.0.close(self.1, false);
    }
}
struct Udp(Platform, i64);
impl ConnectedDatagram for Udp {
    fn receive(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let capacity = output.len();
        match self.0.move_data(self.1, true, Err(output))? {
            -1 => Err(io::ErrorKind::WouldBlock.into()),
            n if n >= 0 && n as usize <= capacity => Ok(n as usize),
            _ => Err(failed()),
        }
    }
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self.0.move_data(self.1, true, Ok(bytes))? {
            -1 => Err(io::ErrorKind::WouldBlock.into()),
            n if n >= 0 && n as usize == bytes.len() => Ok(()),
            _ => Err(failed()),
        }
    }
}
impl Drop for Udp {
    fn drop(&mut self) {
        self.0.close(self.1, true);
    }
}

struct Retained {
    owner: String,
    platform: Platform,
    worker: Option<ExitWorker<Platform>>,
}
static RETAINED: Mutex<Option<Retained>> = Mutex::new(None);

fn start(platform: Platform, owner: String) -> Result<String, String> {
    {
        let mut retained = RETAINED
            .lock()
            .map_err(|_| "Exit worker custody unavailable")?;
        if retained.is_some() {
            return Err("Original exit worker is still owned".into());
        }
        *retained = Some(Retained {
            owner: owner.clone(),
            platform: platform.clone(),
            worker: None,
        });
    }
    let mut worker = ExitWorker::new(platform);
    let result = worker.run(&owner);
    let finished = worker.finish();
    let mut retained = RETAINED
        .lock()
        .map_err(|_| "Exit worker custody unavailable")?;
    match finished {
        Ok(()) => *retained = None,
        Err(error) => {
            retained
                .as_mut()
                .ok_or("Original exit worker custody lost")?
                .worker = Some(worker);
            return Err(error);
        }
    }
    result.map(|()| "finished".into())
}

fn finish(env: &Env<'_>, callback: &JObject<'_>, owner: &str) -> Result<String, String> {
    let mut retained = RETAINED
        .lock()
        .map_err(|_| "Exit worker custody unavailable")?;
    let Some(original) = retained.as_mut() else {
        return Ok("finished".into());
    };
    if original.owner != owner
        || !env
            .is_same_object(original.platform.0.callback.as_obj(), callback)
            .map_err(|_| "Exit platform ownership unavailable")?
    {
        return Err("Original exit owner changed".into());
    }
    let worker = original
        .worker
        .as_mut()
        .ok_or("Original exit worker is still active")?;
    worker.finish()?;
    *retained = None;
    Ok("finished".into())
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnHostRun<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
    platform: JObject<'a>,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = super::rust_string(env, &raw)
            .and_then(|owner| start(Platform::new(env, &platform)?, owner));
        super::java_string(env, result)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnHostFinish<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
    platform: JObject<'a>,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = super::rust_string(env, &raw).and_then(|owner| finish(env, &platform, &owner));
        super::java_string(env, result)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required JNI export; implementation uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeVpnHostFence<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    raw: JString<'a>,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = super::rust_string(env, &raw)
            .and_then(|owner| super::vpn_host::fence_operation(&owner))
            .map(|()| "fenced".into());
        super::java_string(env, result)
    })
}
