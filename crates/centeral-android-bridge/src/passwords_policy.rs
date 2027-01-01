//! Same-process JNI worker for one reviewed MyPass legacy socket dialogue.
//! No generic Request or credentials returned through Binder.
#![deny(unsafe_code)]
use centeral::service::{
    LocalPackageAuthorization, LocalPackagePrincipal, OwnDataRetirement, PasswordsTransport,
};
use jni::objects::{JByteArray, JClass, JObject, JString};
use jni::refs::{IntoAuto, Reference};
use jni::sys::{jboolean, jstring};
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};
use std::io::{Error, Read, Write};

// Bounded ordinary FD registry, independent of the reviewed writer/socket.
// A stale timer cannot cancel its successor, even with the same app/UID.
const MAX_ORDINARY:usize=8;
static ORDINARY: std::sync::Mutex<std::collections::BTreeMap<String,OwnDataRetirement>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
struct OrdinarySlot(String);
impl OrdinarySlot {
    fn register(token: String, owner: OwnDataRetirement) -> Result<Self, String> {
        if token.len() != 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("Resource exchange unavailable".into());
        }
        let mut slot = ORDINARY
            .lock()
            .map_err(|_| "Resource exchange unavailable")?;
        if slot.len()>=MAX_ORDINARY||slot.contains_key(&token) {
            return Err("Resource exchange busy".into());
        }
        slot.insert(token.clone(),owner);
        Ok(Self(token))
    }
}
impl Drop for OrdinarySlot {
    fn drop(&mut self) {
        if let Ok(mut slot) = ORDINARY.lock() {
            slot.remove(&self.0);
        }
    }
}

#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRetireOwnedResource<
    'local,
>(
    mut env: EnvUnowned<'local>,
    _: JClass<'local>,
    token: JString<'local>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'local>| {
        if let Ok(token) = super::rust_string(env, &token) {
            let owner = ORDINARY.lock().ok().and_then(|slot| {
                slot.get(&token).cloned()
            });
            if let Some(owner) = owner {
                owner.retire();
            }
        }
        super::java_string(env, Ok(String::new()))
    };
    super::jni_entry(&mut env, operation)
}

const IO_CHUNK: usize = 16 * 1024;
const MAX_POLICY: usize = 128 * 1024;
// Public certificate digest from actual retained signed MyPass Android3.
const SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
pub(super) fn check_principal(principal: &LocalPackagePrincipal) -> Result<(), String> {
    if principal.package_name != "app.itsmesamey.mypass"
        || principal.signer_sha256.len() != 1
        || !principal
            .signer_sha256
            .iter()
            .any(|digest| digest == SIGNER)
    {
        return Err("Passwords principal unavailable".into());
    }
    Ok(())
}
async fn bounded<T>(
    future: impl std::future::Future<Output = Result<T, String>>,
    seconds: u64,
) -> Result<T, String> {
    tokio::time::timeout(std::time::Duration::from_secs(seconds), future)
        .await
        .map_err(|_| "Passwords synchronization timed out".to_string())?
}
fn io_closed() -> Error {
    Error::other("Passwords dialogue closed")
}

// This worker stays on the original Java IO thread. Calls are synchronous
// and Java owns descriptor shutdown/deadline; bounded local references
// can't accumulate across the up-to-32 MiB exchange.
struct JavaSocket<'env, 'local> {
    env: &'env mut Env<'local>,
    socket: &'env JObject<'local>,
    // Present for the neutral typed route only; legacy reviewed owner is unchanged.
    mobile: Option<&'env super::MobileRequest>,
}
impl PasswordsTransport for JavaSocket<'_, '_> {
    fn check_live(&mut self) -> std::io::Result<()> {
        if self.mobile.is_some_and(|owner|!owner.resource_epoch_is_live()){return Err(io_closed());}
        let current = self
            .env
            .call_method(self.socket, jni_str!("checkLive"), jni_sig!("()Z"), &[])
            .and_then(|v| v.z())
            .map_err(|_| io_closed())?;
        if current && self.mobile.is_none_or(|owner|owner.resource_epoch_is_live()) { Ok(()) } else { Err(io_closed()) }
    }
    fn enter_reviewed_mode(&mut self)->std::io::Result<()>{
        self.check_live()?;
        let accepted=self.env.call_method(self.socket,jni_str!("enterReviewedMode"),jni_sig!("()Z"),&[])
            .and_then(|value|value.z()).map_err(|_|io_closed())?;
        if accepted{self.check_live()}else{Err(io_closed())}
    }
    fn write_local_resume_receipt(&mut self)->std::io::Result<bool>{
        self.check_live()?;
        let result=self.env.call_method(self.socket,jni_str!("writeLocalResumeReceipt"),jni_sig!("()Z"),&[])
            .and_then(|value|value.z()).map_err(|_|io_closed())?;
        self.check_live()?;
        Ok(result)
    }
}
impl Read for JavaSocket<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let count = buf.len().min(IO_CHUNK);
        let array = JByteArray::new(self.env, count)
            .map_err(|_| io_closed())?
            .auto();
        let read = self
            .env
            .call_method(
                self.socket,
                jni_str!("readChunk"),
                jni_sig!("([B)I"),
                &[JValue::Object(array.as_ref())],
            )
            .and_then(|v| v.i())
            .map_err(|_| io_closed())?;
        if read == -1 {
            return Ok(0);
        }
        let read = usize::try_from(read)
            .ok()
            .filter(|n| *n > 0 && *n <= count)
            .ok_or_else(io_closed)?;
        let bytes = self
            .env
            .convert_byte_array(&*array)
            .map_err(|_| io_closed())?;
        buf[..read].copy_from_slice(&bytes[..read]);
        Ok(read)
    }
}
impl Write for JavaSocket<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let count = buf.len().min(IO_CHUNK);
        let array = self
            .env
            .byte_array_from_slice(&buf[..count])
            .map_err(|_| io_closed())?
            .auto();
        self.env
            .call_method(
                self.socket,
                jni_str!("writeChunk"),
                jni_sig!("([B)V"),
                &[JValue::Object(array.as_ref())],
            )
            .map_err(|_| io_closed())?;
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.check_live()?;
        self.env
            .call_method(self.socket, jni_str!("flush"), jni_sig!("()V"), &[])
            .map_err(|_| io_closed())?;
        Ok(())
    }
}

#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativePasswordsDialogue<'local>(
    mut env: EnvUnowned<'local>,
    _: JClass<'local>,
    account: JString<'local>,
    generation: JString<'local>,
    raw: JString<'local>,
    socket: JObject<'local>,
    neutral: jboolean,
    ordinary_token: JString<'local>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'local>| {
        let result = (|| {
            let account = super::rust_string(env, &account)?;
            let generation = super::rust_string(env, &generation)?;
            let auth: LocalPackageAuthorization =
                super::package_policy::parse(&super::rust_string(env, &raw)?, MAX_POLICY)?;
            let (context, controller) = super::package_policy::owner(&account, &generation)?;
            if neutral && !context.resource_epoch_is_live(){return Err("Original mobile resource owner retired".into());}
            if !ordinary_token.is_null() {
                if !neutral || socket.is_null() || auth.policy.is_some() {
                    return Err("Resource exchange unavailable".into());
                }
                let token = super::rust_string(env, &ordinary_token)?;
                let exchange = context.runtime.block_on(bounded(
                    controller.open_own_data_exchange(account, auth.principal,generation.clone()),
                    5,
                ))?;
                let _slot = OrdinarySlot::register(token, exchange.retirement())?;
                let mut io = JavaSocket {
                    env: &mut *env,
                    socket: &socket,
                    mobile:Some(&context),
                };
                context
                    .runtime
                    .block_on(bounded(exchange.serve(&mut io), 62))?;
                return Ok(String::new());
            }
            check_principal(&auth.principal)?;
            if neutral {
                if socket.is_null(){return Err("Resource exchange unavailable".into());}
                let dialogue=context.runtime.block_on(bounded(controller.open_passwords_local_dialogue(account,auth,generation.clone()),5))?;
                let mut io=JavaSocket{env:&mut *env,socket:&socket,mobile:Some(&context)};
                context.runtime.block_on(bounded(dialogue.serve(&mut io),62))?;
                return Ok(String::new());
            }
            let exchange = context.runtime.block_on(bounded(
                controller.open_passwords_exchange(account.clone(), auth),
                5,
            ))?;
            if socket.is_null() {
                if neutral {
                    return Err("Resource exchange unavailable".into());
                }
                context.runtime.block_on(bounded(exchange.identity(), 5))?;
                return Ok(account);
            }
            let mut io = JavaSocket {
                env: &mut *env,
                socket: &socket,
                mobile:None,
            };
            context.runtime.block_on(bounded(exchange.serve(&mut io),62))?;
            Ok(String::new())
        })();
        // Never reveal account paths, auth, peer text or native storage errors.
        super::java_string(
            env,
            result.map_err(|_: String| "Passwords synchronization unavailable".into()),
        )
    };
    super::jni_entry(&mut env, operation)
}

// Trusted internal permission review only: no raw package resource query,
// no registration/write and no credential material.
#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativePasswordsReview<'local>(
    mut env: EnvUnowned<'local>,
    _: JClass<'local>,
    account: JString<'local>,
    generation: JString<'local>,
    identity: JString<'local>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'local>| {
        let result = (|| {
            let account = super::rust_string(env, &account)?;
            let generation = super::rust_string(env, &generation)?;
            let principal: LocalPackagePrincipal =
                super::package_policy::parse(&super::rust_string(env, &identity)?, 4096)?;
            check_principal(&principal)?;
            let (context, controller) = super::package_policy::owner(&account, &generation)?;
            let metadata = context
                .runtime
                .block_on(bounded(controller.passwords_review(account, principal), 5))?;
            Ok(metadata.to_string())
        })();
        super::java_string(
            env,
            result.map_err(|_: String| "Passwords review unavailable".into()),
        )
    };
    super::jni_entry(&mut env, operation)
}
