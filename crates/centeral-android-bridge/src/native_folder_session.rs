//! Retained first-party/Binder native folder execution. The ordinary Binder gate
//! supplies actual package authorization; no socket credential or caller policy is accepted.
#![deny(unsafe_code)]
use centeral::service::LocalPackageAuthorization;
use centeral_sdk::native_folder_session::{
    NativeFolderSessionCommand, NativeFolderSessionContext, NativeFolderSessionHandler,
};
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    Reserve,
    Open {
        reservation: String,
    },
    Command {
        reservation: String,
        command: Box<NativeFolderSessionCommand>,
    },
    Close {
        reservation: String,
    },
}
struct Owner {
    account: String,
    generation: String,
    reservation: String,
    authorization: Option<Value>,
    runtime: Arc<tokio::runtime::Runtime>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    closed: AtomicBool,
    retire: Arc<dyn Fn() + Send + Sync>,
    handler: Mutex<Option<Box<dyn NativeFolderSessionHandler>>>,
}
struct Reservation {
    nonce: String,
    account: String,
    generation: String,
    authorization: Option<Value>,
    closed: AtomicBool,
}
enum Entry {
    Opening(Arc<Reservation>),
    Live(Arc<Owner>),
}
static OWNERS: OnceLock<Mutex<BTreeMap<String, Entry>>> = OnceLock::new();
fn owners() -> &'static Mutex<BTreeMap<String, Entry>> {
    OWNERS.get_or_init(|| Mutex::new(BTreeMap::new()))
}
fn hex(v: &str, n: usize) -> bool {
    v.len() == n
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn retire(owner: &Owner) {
    owner.closed.store(true, Ordering::Release);
    (owner.retire)();
}
fn reservation_for(
    id: &str,
    nonce: &str,
    account: &str,
    generation: &str,
    authorization: &Option<Value>,
) -> Result<Arc<Reservation>, String> {
    let registry = owners()
        .lock()
        .map_err(|_| "Native session registry unavailable")?;
    match registry.get(id) {
        Some(Entry::Opening(value))
            if value.nonce == nonce
                && value.account == account
                && value.generation == generation
                && &value.authorization == authorization
                && !value.closed.load(Ordering::Acquire) =>
        {
            Ok(value.clone())
        }
        _ => Err("Original native session reservation absent or changed".into()),
    }
}
fn install_owner(id: &str, opening: &Arc<Reservation>, owner: &Arc<Owner>) -> Result<(), String> {
    let mut registry = owners()
        .lock()
        .map_err(|_| "Native session registry unavailable")?;
    let reserved =
        matches!(registry.get(id),Some(Entry::Opening(value)) if Arc::ptr_eq(value,opening));
    if opening.closed.load(Ordering::Acquire) || !reserved {
        retire(owner);
        return Err("Native controller ended during admission".into());
    }
    registry.insert(id.into(), Entry::Live(owner.clone()));
    Ok(())
}
fn abort(id: &str, nonce: &str) -> Result<String, String> {
    if !hex(id, 32) || !hex(nonce, 32) {
        return Err("Invalid folder retirement identity".into());
    }
    let owner = {
        // A poisoned dispatch registry must not block its independent retirement fence.
        let mut registry = owners()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let same = match registry.get(id) {
            Some(Entry::Opening(value)) => value.nonce == nonce,
            Some(Entry::Live(owner)) => owner.reservation == nonce,
            None => true,
        };
        if !same {
            return Err("Original folder retirement incarnation changed".into());
        }
        match registry.remove(id) {
            Some(Entry::Opening(reservation)) => {
                reservation.closed.store(true, Ordering::Release);
                None
            }
            Some(Entry::Live(owner)) => Some(owner),
            None => None,
        }
    };
    if let Some(owner) = owner {
        retire(&owner);
    }
    // Retirement is admission-only. No filesystem/task/worker join is asserted.
    Ok(json!({"admission_retired":true}).to_string())
}
fn invoke(
    id: &str,
    account: &str,
    generation: &str,
    authorization: Option<&str>,
    raw: &str,
) -> Result<String, String> {
    if !hex(id, 32) || !hex(account, 64) || !hex(generation, 64) || raw.len() > 2 * 1024 * 1024 {
        return Err("Invalid native folder session envelope".into());
    }
    let call: Call =
        serde_json::from_str(raw).map_err(|_| "Invalid native folder session command")?;
    let auth_value: Option<Value> = authorization
        .map(|s| {
            if s.len() > 2 * 1024 * 1024 {
                return Err("Native package authorization exceeds bound");
            }
            serde_json::from_str(s).map_err(|_| "Invalid native package authorization")
        })
        .transpose()
        .map_err(str::to_owned)?;
    if matches!(call, Call::Reserve) {
        let _lifecycle = super::MOBILE_LIFECYCLE
            .lock()
            .map_err(|_| "Mobile lifecycle unavailable")?;
        // Reserve before linking Binder death. This creates no controller/attachment.
        // The exact same principal/account/Provider must consume this reservation.
        {
            let mut guard = super::mobile()
                .lock()
                .map_err(|_| "Mobile Provider unavailable")?;
            let mobile = guard.as_mut().ok_or("Provider not bootstrapped")?;
            let context = mobile
                .request_context_for_account(account)?
                .ok_or("Native folder account changed")?;
            if context.provider_generation != generation
                || *context.shutdown.borrow()
                || context.shutdown.has_changed().is_err()
            {
                return Err("Native folder Provider changed".into());
            }
        }
        let mut registry = owners()
            .lock()
            .map_err(|_| "Native session registry unavailable")?;
        if registry.contains_key(id) {
            return Err("Native session identity already retained".into());
        }
        if registry.len() >= 16 {
            return Ok(json!({"reporting_unavailable":"native_folder_capacity"}).to_string());
        }
        let nonce = hex::encode(rand::random::<[u8; 16]>());
        registry.insert(
            id.into(),
            Entry::Opening(Arc::new(Reservation {
                nonce: nonce.clone(),
                account: account.into(),
                generation: generation.into(),
                authorization: auth_value,
                closed: AtomicBool::new(false),
            })),
        );
        return Ok(json!({"reserved":true,"reservation":nonce}).to_string());
    }
    if let Call::Open { reservation: nonce } = &call {
        let _lifecycle = super::MOBILE_LIFECYCLE
            .lock()
            .map_err(|_| "Mobile lifecycle unavailable")?;
        let opening = reservation_for(id, nonce, account, generation, &auth_value)?;
        let (context, managed, package) = {
            let mut guard = super::mobile()
                .lock()
                .map_err(|_| "Mobile Provider unavailable")?;
            let mobile = guard.as_mut().ok_or("Provider not bootstrapped")?;
            let context = mobile
                .request_context_for_account(account)?
                .ok_or("Native folder account changed")?;
            if context.provider_generation != generation {
                return Err("Native folder Provider changed".into());
            }
            let provider = mobile.provider.as_ref().ok_or("Provider stopped")?;
            (
                context,
                provider.managed_sync_controller(),
                provider.local_integration_controller(),
            )
        };
        if *context.shutdown.borrow() || context.shutdown.has_changed().is_err() {
            return Err("Provider stopping".into());
        }
        let (actual, instance) = context
            .runtime
            .block_on(managed.native_folder_provider_identity())
            .ok_or("Native folder Provider unavailable")?;
        if actual != account {
            return Err("Native folder account changed".into());
        }
        let session_context = NativeFolderSessionContext {
            account_public_key: account.into(),
            provider_instance: instance.clone(),
        };
        let handler = context
            .runtime
            .block_on(async {
                if let Some(value) = auth_value.clone() {
                    let auth: LocalPackageAuthorization =
                        serde_json::from_value(value).map_err(|_| {
                            centeral_sdk::Error::Protocol(
                                "Invalid verified package authorization".into(),
                            )
                        })?;
                    package
                        .open_native_folder_session(account.into(), auth, session_context)
                        .await
                } else {
                    managed
                        .open_native_folder_session(
                            super::BUILTIN_SYNC_APP_ID.into(),
                            session_context,
                        )
                        .await
                }
            })
            .map_err(|_| "Native folder session admission rejected")?;
        let fence = handler
            .retirement_handle()
            .ok_or("Native execution admission fence unavailable")?;
        let owner = Arc::new(Owner {
            account: account.into(),
            generation: generation.into(),
            reservation: opening.nonce.clone(),
            authorization: auth_value,
            runtime: context.runtime,
            shutdown: context.shutdown,
            closed: AtomicBool::new(false),
            retire: fence,
            handler: Mutex::new(Some(handler)),
        });
        install_owner(id, &opening, &owner)?;
        return Ok(json!({"account":account,"provider_instance":instance}).to_string());
    }
    let owner = {
        let registry = owners()
            .lock()
            .map_err(|_| "Native session registry unavailable")?;
        match registry.get(id) {
            Some(Entry::Live(owner)) => owner.clone(),
            _ => return Err("Original native session not retained".into()),
        }
    };
    if owner.account != account
        || owner.generation != generation
        || owner.authorization != auth_value
    {
        return Err("Original native session principal changed".into());
    }
    let nonce = match &call {
        Call::Command { reservation, .. } | Call::Close { reservation } => reservation,
        _ => return Err("Invalid retained operation".into()),
    };
    if owner.reservation != *nonce {
        return Err("Original folder reservation changed".into());
    }
    if matches!(call, Call::Close { .. }) {
        return abort(id, nonce);
    }
    if owner.closed.load(Ordering::Acquire)
        || *owner.shutdown.borrow()
        || owner.shutdown.has_changed().is_err()
    {
        retire(&owner);
        return Err("Original native session closed".into());
    }
    let Call::Command { command, .. } = call else {
        return Err("Invalid retained operation".into());
    };
    let mut slot = owner
        .handler
        .lock()
        .map_err(|_| "Native session dispatch ownership unavailable")?;
    if owner.closed.load(Ordering::Acquire) {
        return Err("Original native session closed".into());
    }
    let handler = slot.as_mut().ok_or("Original native session retired")?;
    // Do not select-drop the scoped data future: its original package admission
    // owns and joins real work. Death/retirement uses the independent fence above.
    let targets = matches!(command.as_ref(), NativeFolderSessionCommand::Targets { .. });
    let mut reply = owner.runtime.block_on(handler.dispatch(*command));
    if owner.closed.load(Ordering::Acquire)
        || *owner.shutdown.borrow()
        || owner.shutdown.has_changed().is_err()
    {
        reply.retired = true;
    }
    // Advertise only after scoped Targets returned an eligible connection.
    // Its existing Android decoder accepts extra metadata on the inner reply.
    if targets
        && !reply.retired
        && matches!(&reply.response, centeral_sdk::protocol::Response::NativeFolderTargets(rows) if !rows.is_empty())
        && handler.enable_action_checks()
    {
        let mut wire =
            serde_json::to_value(&reply).map_err(|_| "Native session reply unavailable")?;
        wire["response"]["native_folder_action_checks_v1"] = Value::Bool(true);
        return serde_json::to_string(&wire).map_err(|_| "Native session reply unavailable".into());
    }
    if reply.retired {
        abort(id, &owner.reservation)?;
        slot.take();
    }
    serde_json::to_string(&reply).map_err(|_| "Native session reply unavailable".into())
}
/// Provider replacement closes report/data admission; Kotlin still owns its real local cleanup.
pub(super) fn prepare_provider_shutdown(
    runtime: &Arc<tokio::runtime::Runtime>,
) -> Result<(), String> {
    let selected: Vec<_> = owners()
        .lock()
        .map_err(|_| "Native session registry unavailable")?
        .iter()
        .filter_map(|(id, entry)| match entry {
            Entry::Live(owner) if Arc::ptr_eq(&owner.runtime, runtime) => {
                Some((id.clone(), owner.reservation.clone()))
            }
            Entry::Opening(value) => Some((id.clone(), value.nonce.clone())),
            _ => None,
        })
        .collect();
    for (id, nonce) in selected {
        abort(&id, &nonce)?;
    }
    Ok(())
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeFolderSession<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    id: JString<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    authorization: JString<'a>,
    request: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            let id = super::rust_string(env, &id)?;
            let account = super::rust_string(env, &account)?;
            let generation = super::rust_string(env, &generation)?;
            let request = super::rust_string(env, &request)?;
            let authorization = if authorization.is_null() {
                None
            } else {
                Some(super::rust_string(env, &authorization)?)
            };
            invoke(
                &id,
                &account,
                &generation,
                authorization.as_deref(),
                &request,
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
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeFolderSessionRetire<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    id: JString<'a>,
    nonce: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            let id = super::rust_string(env, &id)?;
            let nonce = super::rust_string(env, &nonce)?;
            abort(&id, &nonce)
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn kotlin_begin_command_keeps_the_strict_native_envelope() {
        let wire = json!({
            "action": "command",
            "reservation": "1".repeat(32),
            "command": {"operation": "begin", "attachment_incarnation": "2".repeat(32)},
        });
        let Call::Command {
            reservation,
            command,
        } = serde_json::from_str(&wire.to_string()).unwrap()
        else {
            panic!("expected native folder command");
        };
        assert_eq!(reservation, "1".repeat(32));
        assert_eq!(
            *command,
            NativeFolderSessionCommand::Begin {
                attachment_incarnation: "2".repeat(32),
            },
        );
        let mut invalid = wire.clone();
        invalid["command"]["extra"] = json!(true);
        assert!(serde_json::from_str::<Call>(&invalid.to_string()).is_err());
        let mut invalid = wire;
        invalid["extra"] = json!(true);
        assert!(serde_json::from_str::<Call>(&invalid.to_string()).is_err());
    }
    fn reservation(nonce: &str) -> Arc<Reservation> {
        Arc::new(Reservation {
            nonce: nonce.into(),
            account: "a".repeat(64),
            generation: "b".repeat(64),
            authorization: None,
            closed: AtomicBool::new(false),
        })
    }
    fn owner(value: &Reservation, fenced: Arc<AtomicBool>) -> Arc<Owner> {
        let (_, shutdown) = tokio::sync::watch::channel(false);
        Arc::new(Owner {
            account: value.account.clone(),
            generation: value.generation.clone(),
            reservation: value.nonce.clone(),
            authorization: None,
            runtime: Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap(),
            ),
            shutdown,
            closed: AtomicBool::new(false),
            retire: Arc::new(move || {
                fenced.store(true, Ordering::Release);
            }),
            handler: Mutex::new(None),
        })
    }
    #[test]
    fn death_before_open_and_same_string_replacement_do_not_admit_or_retire_a_successor() {
        let _serial = TEST_LOCK.lock().unwrap();
        let id = "1".repeat(32);
        let first = reservation(&"2".repeat(32));
        owners()
            .lock()
            .unwrap()
            .insert(id.clone(), Entry::Opening(first.clone()));
        let in_flight =
            reservation_for(&id, &first.nonce, &first.account, &first.generation, &None).unwrap();
        abort(&id, &first.nonce).unwrap();
        assert!(first.closed.load(Ordering::Acquire));
        let second = reservation(&"3".repeat(32));
        owners()
            .lock()
            .unwrap()
            .insert(id.clone(), Entry::Opening(second.clone()));
        assert!(
            reservation_for(&id, &first.nonce, &first.account, &first.generation, &None).is_err()
        );
        assert!(abort(&id, &first.nonce).is_err());
        let fenced = Arc::new(AtomicBool::new(false));
        let late = owner(&first, fenced.clone());
        assert!(install_owner(&id, &in_flight, &late).is_err());
        assert!(fenced.load(Ordering::Acquire));
        assert!(Arc::ptr_eq(
            &reservation_for(
                &id,
                &second.nonce,
                &second.account,
                &second.generation,
                &None
            )
            .unwrap(),
            &second
        ));
        abort(&id, &second.nonce).unwrap();
    }
    #[test]
    fn retirement_reclaims_idle_runtime_but_original_dispatch_arc_survives_until_it_returns() {
        let _serial = TEST_LOCK.lock().unwrap();
        let id = "4".repeat(32);
        let value = reservation(&"5".repeat(32));
        owners()
            .lock()
            .unwrap()
            .insert(id.clone(), Entry::Opening(value.clone()));
        let fenced = Arc::new(AtomicBool::new(false));
        let retained = owner(&value, fenced.clone());
        let weak = Arc::downgrade(&retained);
        let runtime = Arc::downgrade(&retained.runtime);
        install_owner(&id, &value, &retained).unwrap();
        let original_dispatch = retained.clone();
        drop(retained);
        abort(&id, &value.nonce).unwrap();
        assert!(fenced.load(Ordering::Acquire));
        assert!(weak.upgrade().is_some());
        assert!(!owners().lock().unwrap().contains_key(&id));
        drop(original_dispatch);
        assert!(weak.upgrade().is_none());
        assert!(runtime.upgrade().is_none());
        // Repeated completed lifetimes do not accumulate retained handlers/tombstones.
        for _ in 0..256 {
            owners()
                .lock()
                .unwrap()
                .insert(id.clone(), Entry::Opening(reservation(&"6".repeat(32))));
            abort(&id, &"6".repeat(32)).unwrap();
            assert!(!owners().lock().unwrap().contains_key(&id));
        }
    }
}
