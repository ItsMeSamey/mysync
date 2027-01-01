//! One trusted in-process FGS collector for ordinary accepted resource pulses.
//! No public Binder dispatch, stored values, or caller-chosen app namespace.
#![deny(unsafe_code)]
use centeral::service::{LocalPackageAuthorization, OwnResourceWake, PasswordsResourceWake};
use jni::objects::{JClass, JObject, JString};
use jni::refs::Reference;
use jni::sys::{jlong, jstring};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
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

/// Exact one process-local collector, not another peer channel. The Kotlin
/// owner emits a unique token only for the work it still owns; stale retire
/// messages and predecessors cannot interrupt a successor.
struct CollectorSlot(Mutex<Option<(i64, Arc<Notify>)>>);
struct CollectorLease<'a> {
    slot: &'a CollectorSlot,
    token: i64,
    notify: Arc<Notify>,
}
impl CollectorSlot {
    const fn new() -> Self { Self(Mutex::new(None)) }
    fn bind(&self, token: i64) -> Result<CollectorLease<'_>, &'static str> {
        let mut slot = self.0.lock().map_err(|_| "Wake collector unavailable")?;
        if token <= 0 || slot.is_some() { return Err("Wake collector busy"); }
        let notify = Arc::new(Notify::new());
        *slot = Some((token, notify.clone()));
        Ok(CollectorLease { slot: self, token, notify })
    }
    fn retire(&self, token: i64) {
        let notify = self.0.lock().ok().and_then(|slot| slot.as_ref()
            .filter(|(id,_)| *id == token).map(|(_,n)| n.clone()));
        if let Some(notify) = notify { notify.notify_one(); }
    }
}
impl Drop for CollectorLease<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.0.lock() {
            if slot.as_ref().is_some_and(|(id,n)| *id == self.token && Arc::ptr_eq(n,&self.notify)) {
                *slot = None;
            }
        }
    }
}
static COLLECTOR: CollectorSlot = CollectorSlot::new();
const SAFETY_RECHECK: std::time::Duration = std::time::Duration::from_secs(300);

#[expect(unsafe_code, reason="Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRetireResourceWake<'local>(
    mut env: EnvUnowned<'local>, _: JClass<'local>, token: jlong,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'local>| {
        COLLECTOR.retire(token);
        super::java_string(env, Ok(String::new()))
    };
    super::jni_entry(&mut env, operation)
}

#[expect(unsafe_code, reason="Required JNI export; safe JNI APIs")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeResourceWakeLoop<'local>(
    mut env: EnvUnowned<'local>, _: JClass<'local>, account: JString<'local>,
    generation: JString<'local>, raw: JString<'local>, callback: JObject<'local>, token: jlong,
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
            let collector = COLLECTOR.bind(token)?;
            let epoch = context.resource_epoch_live.as_ref().ok_or("Original mobile resource owner retired")?;
            let mut shutdown = context.shutdown.clone();
            // A local cancel issued before native registration is harmless:
            // check the exact Java owner after registration, before any wait.
            let live = env.call_method(&callback, jni_str!("checkLive"), jni_sig!("()Z"), &[])
                .and_then(|v| v.z()).map_err(|_| "Resource change listener closed")?;
            if !live { return Ok(String::new()); }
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
                // The original Provider and local desired collector both
                // have event-driven retirement. A slow safety recheck is
                // only for unavailable platform notifications, not a poll.
                let changed = context.runtime.block_on(async {
                    tokio::select! { biased;
                        _ = epoch.wait_retired() => Ok(None),
                        _ = shutdown.changed() => Ok(None),
                        _ = collector.notify.notified() => Ok(None),
                        result = listener.wait(SAFETY_RECHECK) => result.map(Some),
                    }
                })?;
                match changed {
                    None => return Ok(String::new()),
                    Some(false) => continue,
                    Some(true) => {}
                }
                if !context.resource_epoch_is_live(){return Ok(String::new());}
                let mut signalled = std::collections::BTreeSet::new();
                for (index, entry) in bound.iter().enumerate() {
                    let (changed, package) = match entry {
                        Bound::Ordinary(wake, principal) => (context.runtime.block_on(controller.take_own_resource_wake(wake, principal)), principal.package_name.as_str()),
                        Bound::Reviewed(wake) => (context.runtime.block_on(wake.take_current()), "app.itsmesamey.mypass"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn exact_collector_retirement_no_predecessor_or_duplicate_slot() {
        let slot=CollectorSlot::new();
        let first=slot.bind(1).unwrap();
        assert!(slot.bind(2).is_err());
        slot.retire(2);
        assert!(tokio::time::timeout(Duration::from_millis(1),first.notify.notified()).await.is_err());
        slot.retire(1); // before waiting: Notify retains one permit.
        assert!(tokio::time::timeout(Duration::from_secs(1),first.notify.notified()).await.is_ok());
        drop(first);
        let second=slot.bind(2).unwrap();
        slot.retire(1);
        assert!(tokio::time::timeout(Duration::from_millis(1),second.notify.notified()).await.is_err());
        slot.retire(2);
        assert!(tokio::time::timeout(Duration::from_secs(1),second.notify.notified()).await.is_ok());
        drop(second);
        assert!(slot.bind(0).is_err());
        assert!(slot.bind(3).is_ok());
    }
}
