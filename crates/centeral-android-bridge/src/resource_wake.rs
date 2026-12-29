//! One trusted in-process FGS collector for ordinary accepted resource pulses.
//! No public Binder dispatch, stored values, or caller-chosen app namespace.
#![deny(unsafe_code)]
use centeral::service::{LocalPackageAuthorization, OwnResourceWake, PasswordsResourceWake};
use jni::objects::{JClass, JObject, JString};
use jni::refs::Reference;
use jni::sys::jstring;
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subscription {
    authorization: LocalPackageAuthorization,
    resource_id: Option<String>,
}
enum Bound {
    Ordinary(OwnResourceWake, centeral::service::LocalPackagePrincipal),
    Reviewed(PasswordsResourceWake),
    Unavailable,
}

#[expect(unsafe_code, reason="Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeResourceWakeLoop<'local>(
    mut env: EnvUnowned<'local>, _: JClass<'local>, account: JString<'local>,
    generation: JString<'local>, raw: JString<'local>, callback: JObject<'local>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'local>| {
        let result = (|| {
            let account = super::rust_string(env, &account)?;
            let generation = super::rust_string(env, &generation)?;
            let subscriptions: Vec<Subscription> = super::package_policy::parse(
                &super::rust_string(env, &raw)?, 128 * 1024)?;
            if callback.is_null() || subscriptions.is_empty() || subscriptions.len() > 128 {
                return Err("Resource change subscription unavailable".into());
            }
            let (context, controller) = super::package_policy::owner(&account, &generation)?;
            if !context.resource_epoch_is_live(){return Err("Original mobile resource owner retired".into());}
            let mut listener = controller.open_resource_wake_listener()?;
            let mut bound = Vec::with_capacity(subscriptions.len());
            for subscription in subscriptions {
                let auth = subscription.authorization;
                let entry = if let Some(id) = subscription.resource_id {
                    if auth.policy.is_some() { return Err("Resource change subscription unavailable".into()); }
                    let principal = auth.principal;
                    match context.runtime.block_on(controller.subscribe_own_resource_wake(
                        account.clone(), principal.clone(), id)) {
                        Ok(wake) => Bound::Ordinary(wake, principal),
                        Err(_) => Bound::Unavailable,
                    }
                } else {
                    super::passwords_policy::check_principal(&auth.principal)?;
                    match context.runtime.block_on(controller.subscribe_passwords_resource_wake(
                        account.clone(), auth)) {
                        Ok(wake) => Bound::Reviewed(wake),
                        Err(_) => Bound::Unavailable,
                    }
                };
                bound.push(entry);
            }
            if bound.iter().all(|entry| matches!(entry, Bound::Unavailable)) {
                return Err("Resource change subscription unavailable".into());
            }
            loop {
                if !context.resource_epoch_is_live(){return Ok(String::new());}
                let live = env.call_method(&callback, jni_str!("checkLive"), jni_sig!("()Z"), &[])
                    .and_then(|v| v.z()).map_err(|_| "Resource change listener closed")?;
                if !live { return Ok(String::new()); }
                if !context.runtime.block_on(listener.wait(std::time::Duration::from_secs(1)))? { continue; }
                if !context.resource_epoch_is_live(){return Ok(String::new());}
                let mut signalled = std::collections::BTreeSet::new();
                for (index, entry) in bound.iter().enumerate() {
                    let (changed, package) = match entry {
                        Bound::Ordinary(wake, principal) => (context.runtime.block_on(controller.take_own_resource_wake(wake, principal)), principal.package_name.as_str()),
                        Bound::Reviewed(wake) => (context.runtime.block_on(wake.take_current()), "dev.mypass"),
                        Bound::Unavailable => continue,
                    };
                    if !context.resource_epoch_is_live(){return Ok(String::new());}
                    if changed == Ok(true) && signalled.insert(package) {
                        // No state/owner lock held during the platform callback.
                        env.call_method(&callback, jni_str!("resourceChanged"), jni_sig!("(I)V"),
                            &[JValue::Int(index as i32)]).map_err(|_| "Resource change listener closed")?;
                    }
                }
            }
        })();
        super::java_string(env, result.map_err(|_: String| "Resource change listener unavailable".into()))
    };
    super::jni_entry(&mut env, operation)
}
