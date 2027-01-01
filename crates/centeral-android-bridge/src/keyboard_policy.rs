//! Narrow trusted in-process Binder adapter; never accepts generic SDK Request
//! strings, caller-selected target, proof, tunnel, or unreviewed policy.
#![deny(unsafe_code)]
use centeral::service::{LocalPackageAuthorization, LocalPackagePrincipal};
use jni::objects::{JClass, JString};
use jni::sys::{jlong, jstring};
use jni::{Env, EnvUnowned};
use serde_json::json;

const PACKAGE: &str = "app.itsmesamey.mykb";
const SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
const MAX_PRINCIPAL: usize = 4096;
const MAX_KEYBOARD_POLICY: usize = 16 * 1024;

fn positive(value: jlong) -> Result<u64, String> {
    u64::try_from(value)
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| "Invalid keyboard owner".into())
}
fn principal(raw: &str) -> Result<LocalPackagePrincipal, String> {
    let p: LocalPackagePrincipal = super::package_policy::parse(raw, MAX_PRINCIPAL)?;
    if p.package_name != PACKAGE || p.signer_sha256.as_slice() != [SIGNER] {
        return Err("Invalid keyboard principal".into());
    }
    Ok(p)
}
fn select(account: &str, generation: &str, raw: &str, attempt: jlong) -> Result<String, String> {
    let attempt = positive(attempt)?;
    let auth: LocalPackageAuthorization = super::package_policy::parse(raw, MAX_KEYBOARD_POLICY)?;
    if auth.principal.package_name != PACKAGE || auth.principal.signer_sha256.as_slice() != [SIGNER] {
        return Err("Invalid keyboard principal".into());
    }
    let (context, controller) = super::package_policy::owner(account, generation)?;
    let receipt = context
        .runtime
        .block_on(controller.select_keyboard(account.into(), auth, attempt))?;
    Ok(json!({"lease":receipt.lease,"revision":receipt.revision,"offer_version":receipt.offer_version}).to_string())
}
fn retire(account: &str, generation: &str, raw: &str, lease: jlong) -> Result<String, String> {
    let p = principal(raw)?;
    let lease = positive(lease)?;
    let (_, controller) = super::package_policy::owner(account, generation)?;
    controller.retire_keyboard(account, &p, lease)?;
    Ok("{\"ok\":true}".into())
}
fn hint(
    account: &str,
    generation: &str,
    raw: &str,
    revision: jlong,
    lease: jlong,
    after: jlong,
) -> Result<String, String> {
    let p = principal(raw)?;
    let revision = positive(revision)?;
    let lease = positive(lease)?;
    let after = u64::try_from(after).map_err(|_| "Invalid keyboard hint cursor")?;
    let (context, controller) = super::package_policy::owner(account, generation)?;
    let receipt = context.runtime.block_on(controller.keyboard_offer_hint(
        account.into(),
        p,
        revision,
        lease,
        after,
    ))?;
    Ok(json!({"version":receipt.version,"available":receipt.available}).to_string())
}
fn wake(
    account: &str,
    generation: &str,
    raw: &str,
    revision: jlong,
    lease: jlong,
) -> Result<String, String> {
    let p = principal(raw)?;
    let revision = positive(revision)?;
    let lease = positive(lease)?;
    let (context, controller) = super::package_policy::owner(account, generation)?;
    context
        .runtime
        .block_on(controller.keyboard_wake(account.into(), p, revision, lease))?;
    Ok("{\"ok\":true}".into())
}
fn open(
    account: &str,
    generation: &str,
    raw: &str,
    revision: jlong,
    lease: jlong,
) -> Result<String, String> {
    let p = principal(raw)?;
    let revision = positive(revision)?;
    let lease = positive(lease)?;
    let (context, controller) = super::package_policy::owner(account, generation)?;
    let receipt =
        context
            .runtime
            .block_on(controller.keyboard_open(account.into(), p, revision, lease))?;
    // Private result only to trusted Binder adapter, never diagnostics/events.
    Ok(json!({"port":receipt.port,"proof":receipt.proof}).to_string())
}
// JNI exceptions are intentionally generic: never propagate caller payload,
// proof, internal account path or peer-controlled text into log/error message.
fn safe(result: Result<String, String>) -> Result<String, String> {
    result.map_err(|_| "Keyboard synchronization unavailable".into())
}

#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeKeyboardSelect<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    auth: JString<'a>,
    attempt: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let r = (|| {
            select(
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
                &super::rust_string(env, &auth)?,
                attempt,
            )
        })();
        super::java_string(env, safe(r))
    };
    super::jni_entry(&mut env, operation)
}
#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeKeyboardAbandon<'a>(
    mut env: EnvUnowned<'a>, _: JClass<'a>, account: JString<'a>,
    generation: JString<'a>, identity: JString<'a>, revision: jlong, attempt: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let r = (|| {
            let account = super::rust_string(env, &account)?;
            let generation = super::rust_string(env, &generation)?;
            let p = principal(&super::rust_string(env, &identity)?)?;
            let (_, controller) = super::package_policy::owner(&account, &generation)?;
            controller.abandon_keyboard_attempt(&account, &p, positive(revision)?, positive(attempt)?)?;
            Ok("{\"ok\":true}".into())
        })();
        super::java_string(env, safe(r))
    };
    super::jni_entry(&mut env, operation)
}
#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeKeyboardRetire<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    identity: JString<'a>,
    lease: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let r = (|| {
            retire(
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
                &super::rust_string(env, &identity)?,
                lease,
            )
        })();
        super::java_string(env, safe(r))
    };
    super::jni_entry(&mut env, operation)
}
#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeKeyboardOfferHint<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    identity: JString<'a>,
    revision: jlong,
    lease: jlong,
    after: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let r = (|| {
            hint(
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
                &super::rust_string(env, &identity)?,
                revision,
                lease,
                after,
            )
        })();
        super::java_string(env, safe(r))
    };
    super::jni_entry(&mut env, operation)
}
#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeKeyboardWake<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    identity: JString<'a>,
    revision: jlong,
    lease: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let r = (|| {
            wake(
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
                &super::rust_string(env, &identity)?,
                revision,
                lease,
            )
        })();
        super::java_string(env, safe(r))
    };
    super::jni_entry(&mut env, operation)
}
#[expect(unsafe_code, reason = "Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeKeyboardOpen<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    identity: JString<'a>,
    revision: jlong,
    lease: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let r = (|| {
            open(
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
                &super::rust_string(env, &identity)?,
                revision,
                lease,
            )
        })();
        super::java_string(env, safe(r))
    };
    super::jni_entry(&mut env, operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn narrow_principal_and_lease_reject_untrusted_shapes() {
        let good = json!({"package_name":PACKAGE,"uid":11069,"signer_sha256":[SIGNER]})
            .to_string();
        assert!(principal(&good).is_ok());
        assert!(principal(&good.replace(PACKAGE, "dev.mykb")).is_err());
        assert!(principal(&good.replace(SIGNER, &"d".repeat(64))).is_err());
        assert!(principal(&format!("{}x", good)).is_err());
        assert!(positive(0).is_err());
        assert!(positive(-1).is_err());
        assert_eq!(positive(1).unwrap(), 1);
    }
}
