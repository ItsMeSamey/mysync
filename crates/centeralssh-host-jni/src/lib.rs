#![deny(unsafe_code)]
//! Android's runtime-only owner for the shared shell host.
//! Handles and endpoint capabilities are never written to preferences or disk.

use centeral_sdk::host_control::ControlCapability;
use centeralssh_host::{Host, HostConfig};
use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JString};
use jni::strings::JNIString;
use jni::sys::jstring;
use jni::{Env, EnvUnowned, jni_str};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex};

const MAX_HOSTS: usize = 16;
const MAX_RETIRED_HANDLES: usize = 64;
static RUNTIME: LazyLock<Result<tokio::runtime::Runtime, String>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
});
#[derive(Default)]
struct Registry {
    active: HashMap<String, Arc<NativeOwner>>,
    retired: VecDeque<String>,
}
static HOSTS: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));

struct NativeOwner {
    state: Mutex<OwnerState>,
    settled: Condvar,
    completion: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
}
struct OwnerState {
    host: Option<Host>,
    stopping: bool,
    outcome: Option<Result<(), String>>,
}

fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    RUNTIME.as_ref().map_err(Clone::clone)
}

fn start_host(path: String) -> Result<(String, String), String> {
    let directory = PathBuf::from(path)
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !directory.is_dir() {
        return Err("shell working directory is unavailable".into());
    }
    let runtime = runtime()?;
    let mut hosts = HOSTS
        .lock()
        .map_err(|_| "shell host registry is unavailable")?;
    if hosts.active.len() >= MAX_HOSTS {
        return Err("too many active or unresolved shell hosts".into());
    }
    let handle = loop {
        let candidate = ControlCapability::generate()
            .map_err(|error| error.to_string())?
            .to_hex();
        if !hosts.active.contains_key(&candidate) && !hosts.retired.contains(&candidate) {
            break candidate;
        }
    };
    let host = runtime
        .block_on(Host::start(HostConfig::system_shell(Some(directory))))
        .map_err(|error| error.to_string())?;
    let endpoint = host.endpoint();
    let completion = host.completion();
    let response = serde_json::json!({"handle": handle, "endpoint": endpoint}).to_string();
    hosts.active.insert(
        handle.clone(),
        Arc::new(NativeOwner {
            state: Mutex::new(OwnerState {
                host: Some(host),
                stopping: false,
                outcome: None,
            }),
            settled: Condvar::new(),
            completion,
        }),
    );
    Ok((handle, response))
}

fn owner_for(handle: &str) -> Result<Option<Arc<NativeOwner>>, String> {
    let hosts = HOSTS
        .lock()
        .map_err(|_| "shell host registry is unavailable")?;
    if let Some(owner) = hosts.active.get(handle) {
        return Ok(Some(Arc::clone(owner)));
    }
    if hosts.retired.iter().any(|retired| retired == handle) {
        return Ok(None);
    }
    Err("unknown shell host handle".into())
}

fn retire_success(handle: &str, owner: &Arc<NativeOwner>) -> Result<(), String> {
    let mut hosts = HOSTS
        .lock()
        .map_err(|_| "shell host registry is unavailable")?;
    if hosts
        .active
        .get(handle)
        .is_some_and(|current| Arc::ptr_eq(current, owner))
    {
        hosts.active.remove(handle);
        // A watcher may finish native wait before it acquires the Kotlin monitor
        // to cache success. This bounded exact-success history closes that handoff
        // race; arbitrary or evicted unknown handles still cannot claim cleanup.
        hosts.retired.push_back(handle.to_owned());
        while hosts.retired.len() > MAX_RETIRED_HANDLES {
            hosts.retired.pop_front();
        }
    }
    Ok(())
}

fn stop_host(handle: &str) -> Result<(), String> {
    let Some(owner) = owner_for(handle)? else {
        return Ok(());
    };
    stop_owner(handle, owner)
}

fn wait_host(handle: &str) -> Result<(), String> {
    let Some(owner) = owner_for(handle)? else {
        return Ok(());
    };
    let mut completion = owner.completion.clone();
    runtime()?.block_on(async {
        loop {
            if completion.borrow().is_some() {
                break;
            }
            // A dropped sender also wakes a watcher if the task panicked; joining
            // below, not this notification, determines the actual result.
            if completion.changed().await.is_err() {
                break;
            }
        }
    });
    stop_owner(handle, owner)
}

fn stop_owner(handle: &str, owner: Arc<NativeOwner>) -> Result<(), String> {
    let mut state = owner
        .state
        .lock()
        .map_err(|_| "shell host state is unavailable")?;
    loop {
        if let Some(outcome) = &state.outcome {
            let outcome = outcome.clone();
            drop(state);
            if outcome.is_ok() {
                retire_success(handle, &owner)?;
            }
            return outcome;
        }
        if !state.stopping {
            break;
        }
        state = owner
            .settled
            .wait(state)
            .map_err(|_| "shell host state is unavailable")?;
    }
    let host = state.host.take().ok_or("shell host has no cleanup owner")?;
    state.stopping = true;
    drop(state);
    // This synchronous JNI operation owns the one non-cancelled cleanup wait.
    let outcome = runtime().and_then(|runtime| {
        runtime
            .block_on(host.shutdown())
            .map_err(|error| error.to_string())
    });
    let mut state = owner
        .state
        .lock()
        .map_err(|_| "shell host state is unavailable")?;
    state.outcome = Some(outcome.clone());
    owner.settled.notify_all();
    drop(state);
    if outcome.is_ok() {
        retire_success(handle, &owner)?;
    }
    // Failed cleanup remains recorded and consumes its slot; a later call must not
    // convert uncertainty into a successful acknowledgement.
    outcome
}

fn throw_error(env: &mut Env<'_>, error: String) {
    let _ = env.throw_new(
        jni_str!("java/lang/IllegalStateException"),
        JNIString::new(error),
    );
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeralssh_NativeShellHost_start<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    directory: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = directory
            .try_to_string(env)
            .map_err(|error| error.to_string())
            .and_then(start_host);
        match result {
            Ok((handle, response)) => match env.new_string(response) {
                Ok(value) => value.into_raw(),
                Err(error) => {
                    // A failed Java result allocation must not orphan a started host.
                    let cleanup = stop_host(&handle);
                    let message = match cleanup {
                        Ok(()) => error.to_string(),
                        Err(cleanup) => format!("{error}; shell cleanup failed: {cleanup}"),
                    };
                    throw_error(env, message);
                    std::ptr::null_mut()
                }
            },
            Err(error) => {
                throw_error(env, error);
                std::ptr::null_mut()
            }
        }
    };
    env.with_env(|env| -> jni::errors::Result<jstring> { Ok(operation(env)) })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeralssh_NativeShellHost_stop<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    handle: JString<'caller>,
) {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = handle
            .try_to_string(env)
            .map_err(|error| error.to_string())
            .and_then(|handle| stop_host(&handle));
        if let Err(error) = result {
            throw_error(env, error);
        }
    };
    env.with_env(|env| -> jni::errors::Result<()> {
        operation(env);
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeralssh_NativeShellHost_wait<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    handle: JString<'caller>,
) {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = handle
            .try_to_string(env)
            .map_err(|error| error.to_string())
            .and_then(|handle| wait_host(&handle));
        if let Err(error) = result {
            throw_error(env, error);
        }
    };
    env.with_env(|env| -> jni::errors::Result<()> {
        operation(env);
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}
