//! First-party recovery after an actually joined original native Provider.
//! JSON is correlation only: closure authority is an opaque core-owned token.
#![deny(unsafe_code)]
#[cfg(unix)]
use centeral::service::JoinedAppUnregisterProvider;
use centeral::service::ServiceRuntime;
use centeral_sdk::app_unregister::AppRegistrationBinding;
use centeral_sdk::protocol::SessionOperationId;
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};
#[cfg(unix)]
use std::collections::BTreeMap;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};

const MAX_CONTROL_BYTES: usize = 64 * 1024;
// Never evict an unresolved old generation to admit a new proof. Capacity affects
// recovery-proof retention, not ordinary Provider shutdown or data deletion.
#[cfg(unix)]
const MAX_JOINED_PROVIDERS: usize = 1024;
#[cfg(unix)]
struct RetainedJoin {
    joined: JoinedAppUnregisterProvider,
    // Kept only as original native correlation, never supplied as authority.
    provider_generation: Option<String>,
}
#[cfg(unix)]
static JOINED: OnceLock<Mutex<BTreeMap<String, Arc<RetainedJoin>>>> = OnceLock::new();
#[cfg(unix)]
fn joined() -> &'static Mutex<BTreeMap<String, Arc<RetainedJoin>>> {
    JOINED.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The core method always waits for actual retirement, including capture failure.
/// A missing proof must not turn successful normal shutdown into an account hold.
pub(super) fn stop_and_retain(
    runtime: &Arc<tokio::runtime::Runtime>,
    provider: ServiceRuntime,
    original_account: Option<&str>,
    original_generation: Option<&str>,
) {
    #[cfg(unix)]
    {
        match runtime.block_on(provider.shutdown_for_app_unregister()) {
            Ok(proof) => {
                let identity = proof.identity();
                if original_account.is_some_and(|account| account != identity.account_public_key())
                {
                    eprintln!(
                        "Provider joined; original account correlation differs, recovery proof unavailable"
                    );
                    return;
                }
                let key = identity.provider_instance().to_string();
                let retirement = identity.retirement_id();
                let account = identity.account_public_key().to_string();
                let mut registry = match joined().lock() {
                    Ok(registry) => registry,
                    Err(_) => {
                        eprintln!("Provider joined; recovery proof registry unavailable");
                        return;
                    }
                };
                if let Some(previous) = registry.get(&key) {
                    let old = previous.joined.identity();
                    if old.retirement_id() != retirement || old.account_public_key() != account {
                        eprintln!(
                            "Provider joined; conflicting original recovery identity retained"
                        );
                    }
                    return;
                }
                if registry.len() >= MAX_JOINED_PROVIDERS {
                    eprintln!(
                        "Provider joined; recovery proof capacity reached, existing proofs retained"
                    );
                    return;
                }
                registry.insert(
                    key,
                    Arc::new(RetainedJoin {
                        joined: proof,
                        provider_generation: original_generation.map(str::to_string),
                    }),
                );
            }
            Err(_) => {
                // Core contract: this error follows wait_closed, never a failed
                // wait. Do not log paths, registrations, or request metadata.
                eprintln!("Provider joined; canonical-store recovery proof could not be captured");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (original_account, original_generation);
        runtime.block_on(provider.shutdown());
    }
}

fn parse<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, String> {
    if raw.len() > MAX_CONTROL_BYTES {
        return Err("Unregister recovery control exceeds limit".into());
    }
    serde_json::from_str(raw).map_err(|_| "Invalid typed unregister recovery control".into())
}
fn valid_account(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn cancel_after_join_on(
    holder: &std::sync::Mutex<Option<super::MobileRuntime>>,
    app: &str,
    operation: &str,
    expected: &str,
    account: &str,
    generation: &str,
) -> Result<String, String> {
    let operation: SessionOperationId = parse(operation)?;
    let expected: AppRegistrationBinding = parse(expected)?;
    expected
        .validate_for(app)
        .map_err(|_| "Unregister recovery registration binding is invalid".to_string())?;
    if !operation.is_valid()
        || !valid_account(account)
        || expected.account_public_key != account
        || !valid_account(generation)
    {
        return Err("Unregister recovery owner binding changed".into());
    }
    #[cfg(not(unix))]
    {
        Err("Normal joined-store recovery is not supported on this platform".into())
    }
    #[cfg(unix)]
    {
        let retained = {
            let registry = joined()
                .lock()
                .map_err(|_| "Joined Provider recovery registry unavailable")?;
            registry.get(&expected.provider_instance).cloned().ok_or("No retained normal-join proof for the original Provider; process loss is not closure proof")?
        };
        let old = retained.joined.identity();
        if old.account_public_key() != account
            || old.provider_instance() != expected.provider_instance
        {
            return Err("Original joined Provider does not match this operation".into());
        }
        if retained.provider_generation.as_deref() == Some(generation) {
            return Err("Recovery requires the distinct current native Provider owner".into());
        }
        // Capture the actual current runtime under the same native owner guard as
        // request_for_owner, then release MOBILE before awaiting the durable fence.
        let (context, current) = {
            let mut guard = holder.lock().map_err(|_| "Mobile Provider unavailable")?;
            let mobile = guard.as_mut().ok_or("Centeral has not been bootstrapped")?;
            let context = mobile
                .request_context_for_account(account)?
                .ok_or("Recovery account changed")?;
            if context.provider_generation != generation
                || *context.shutdown.borrow()
                || context.shutdown.has_changed().is_err()
            {
                return Err("Recovery Provider changed or stopped".into());
            }
            let current = mobile
                .provider
                .as_ref()
                .ok_or("Recovery Provider is not running")?
                .clone();
            (context, current)
        };
        // Core compares the held original directory identity to its actual new
        // store, and persists a typed closure basis. No caller boolean is used.
        let response = context
            .runtime
            .block_on(current.cancel_app_unregister_after_join(
                &retained.joined,
                app,
                operation,
                expected,
            ));
        super::response_json_with_generation(&response, Some(&context.provider_generation))
    }
}

#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeCancelAppUnregisterAfterJoin<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    app: JString<'a>,
    operation: JString<'a>,
    expected: JString<'a>,
    account: JString<'a>,
    generation: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let call = |env: &mut Env<'a>| {
        let result = (|| {
            cancel_after_join_on(
                super::mobile(),
                &super::rust_string(env, &app)?,
                &super::rust_string(env, &operation)?,
                &super::rust_string(env, &expected)?,
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
            )
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, call)
}

#[cfg(all(test, unix))]
#[path = "provider_continuity_tests.rs"]
mod tests;
