#![deny(unsafe_code)]

//! Android JNI facade over the same Centeral provider and IPC protocol used by desktop.

use centeral_core::AccountStore;
use centeral_sdk::protocol::{Request, Response};
use jni::errors::ThrowRuntimeExAndDefault;
#[cfg(target_os = "android")]
use jni::jni_sig;
use jni::objects::{JClass, JString};
use jni::strings::JNIString;
use jni::sys::jstring;
use jni::{Env, EnvUnowned, jni_str};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::watch;

const MAX_SECRET_SEED_FILE_BYTES: u64 = 256;
const MAX_ENDPOINT_FILE_BYTES: u64 = 4 * 1024;

struct MobileRuntime {
    files_dir: PathBuf,
    endpoint_path: PathBuf,
    runtime: Arc<tokio::runtime::Runtime>,
    provider: Option<centeral::service::ServiceRuntime>,
    swarm: Option<Arc<centeral::net::Swarm>>,
    request_shutdown: Option<watch::Sender<bool>>,
}

impl MobileRuntime {
    fn new(files_dir: PathBuf) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            endpoint_path: files_dir.join("centeral-ipc.json"),
            files_dir,
            runtime: Arc::new(runtime),
            provider: None,
            swarm: None,
            request_shutdown: None,
        })
    }

    fn account_store(&self) -> AccountStore {
        AccountStore::new(self.files_dir.join("account.json"))
    }

    fn device_seed_path(&self) -> PathBuf {
        self.files_dir.join("device-seed")
    }

    fn ensure_device_transport_identity(&self) -> Result<(), String> {
        let path = self.device_seed_path();
        match read_secret_seed(&path, "device transport seed") {
            Ok(_) => return Ok(()),
            Err(_) if !path.exists() => {}
            Err(error) => return Err(error),
        }

        let seed: [u8; 32] = rand::random();
        write_secret_seed(&path, seed)
    }

    fn transport_keypair(&self) -> Result<peeroxide::KeyPair, String> {
        Ok(peeroxide::KeyPair::from_seed(read_secret_seed(
            &self.device_seed_path(),
            "device transport seed",
        )?))
    }

    fn start_provider(&mut self, keypair: peeroxide::KeyPair) -> Result<(), String> {
        self.stop_provider();
        let public_key = hex::encode(keypair.public_key);
        let seed: [u8; 32] = keypair.secret_key[..32]
            .try_into()
            .map_err(|_| "account seed is invalid".to_string())?;
        let account_public_key = keypair.public_key;
        let transport_keypair = self.transport_keypair()?;
        let swarm = self.runtime.block_on(centeral::net::start_for_account(
            transport_keypair,
            account_public_key,
        ))?;
        if swarm.local_public_key() != account_public_key {
            self.runtime
                .block_on(swarm.connect_account(account_public_key))?;
        }
        let provider = self
            .runtime
            .block_on(centeral::service::start_with_pairing_identity_at(
                self.files_dir
                    .join("data")
                    .join("accounts")
                    .join(&public_key),
                Some(swarm.clone()),
                Some(public_key),
                Some(seed),
                &self.endpoint_path,
            ))?;
        self.swarm = Some(swarm);
        self.provider = Some(provider);
        self.request_shutdown = Some(watch::channel(false).0);
        Ok(())
    }

    fn stop_provider(&mut self) {
        if let Some(shutdown) = self.request_shutdown.take() {
            shutdown.send_replace(true);
        }
        self.provider = None;
        self.swarm = None;
    }

    fn request_context(&self) -> Result<MobileRequest, String> {
        let shutdown = self
            .request_shutdown
            .as_ref()
            .ok_or_else(|| "Centeral provider is not running".to_string())?;
        Ok(MobileRequest {
            runtime: self.runtime.clone(),
            endpoint: read_mobile_endpoint(&self.endpoint_path)?,
            shutdown: shutdown.subscribe(),
        })
    }

    fn identity_json(&self) -> Result<String, String> {
        let identity = self
            .account_store()
            .load()
            .map_err(|error| error.to_string())?;
        Ok(serde_json::json!({
            "authenticated": true,
            "public_id": identity.public_key_hex(),
        })
        .to_string())
    }

    fn snapshot_json(&self) -> Result<String, String> {
        let identity = self
            .account_store()
            .load()
            .map_err(|error| error.to_string())?;
        let seed: [u8; 32] = identity.keypair().secret_key[..32]
            .try_into()
            .map_err(|_| "account seed is invalid".to_string())?;
        let snapshot = centeral::service::load_ui_snapshot_with_seed(
            &self
                .files_dir
                .join("data")
                .join("accounts")
                .join(identity.public_key_hex()),
            &seed,
        );
        serde_json::to_string(&snapshot).map_err(|error| error.to_string())
    }
}

struct MobileRequest {
    runtime: Arc<tokio::runtime::Runtime>,
    endpoint: centeral_sdk::Endpoint,
    shutdown: watch::Receiver<bool>,
}

impl Drop for MobileRuntime {
    fn drop(&mut self) {
        self.stop_provider();
    }
}

impl MobileRequest {
    fn execute(mut self, app_id: String, request: Request) -> Result<Response, String> {
        // Keep the executor alive without retaining the provider. Logout cancels
        // this generation before endpoint reuse, including requests not yet polled.
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = async {
                    while !*self.shutdown.borrow_and_update() {
                        if self.shutdown.changed().await.is_err() {
                            break;
                        }
                    }
                } => Err("Centeral provider stopped while handling the request".to_string()),
                response = async {
                    centeral_sdk::Client::connect_to_endpoint(app_id, self.endpoint)
                        .await
                        .map_err(|error| error.to_string())?
                        .request(request)
                        .await
                        .map_err(|error| error.to_string())
                } => response,
            }
        })
    }
}

fn mobile_request(
    holder: &Mutex<Option<MobileRuntime>>,
    app_id: String,
    request: Request,
) -> Result<Response, String> {
    let context = {
        let guard = holder
            .lock()
            .map_err(|_| "mobile provider lock is unavailable".to_string())?;
        guard
            .as_ref()
            .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?
            .request_context()?
    };
    context.execute(app_id, request)
}

fn read_secret_seed(path: &Path, label: &str) -> Result<[u8; 32], String> {
    let file =
        std::fs::File::open(path).map_err(|error| format!("failed to read {label}: {error}"))?;
    if file
        .metadata()
        .map_err(|error| format!("failed to inspect {label}: {error}"))?
        .len()
        > MAX_SECRET_SEED_FILE_BYTES
    {
        return Err(format!("{label} file is too large"));
    }
    let mut value = String::new();
    file.take(MAX_SECRET_SEED_FILE_BYTES + 1)
        .read_to_string(&mut value)
        .map_err(|error| format!("failed to read {label}: {error}"))?;
    if value.len() as u64 > MAX_SECRET_SEED_FILE_BYTES {
        return Err(format!("{label} file is too large"));
    }
    decode_seed(&value, label)
}

fn read_mobile_endpoint(path: &Path) -> Result<centeral_sdk::Endpoint, String> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_ENDPOINT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_ENDPOINT_FILE_BYTES {
        return Err("invalid endpoint file".to_string());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid endpoint file".to_string())
}

fn decode_seed(value: &str, label: &str) -> Result<[u8; 32], String> {
    hex::decode(value.trim())
        .map_err(|error| format!("{label} is invalid: {error}"))?
        .try_into()
        .map_err(|_| format!("{label} must contain exactly 32 bytes"))
}

#[cfg(unix)]
fn missing_directory_chain(path: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.exists() {
        missing.push(current.to_path_buf());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        current = parent;
    }
    missing
}

#[cfg(unix)]
fn sync_created_directory_entries(missing: &[PathBuf]) -> Result<(), String> {
    for directory in missing.iter().rev() {
        let parent = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::File::open(parent)
            .and_then(|parent| parent.sync_all())
            .map_err(|error| format!("sync device-seed parent directory: {error}"))?;
    }
    Ok(())
}

fn write_secret_seed(path: &Path, seed: [u8; 32]) -> Result<(), String> {
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| "device seed path has no parent directory".to_string())?;
    #[cfg(unix)]
    let missing_directories = missing_directory_chain(parent);
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    sync_created_directory_entries(&missing_directories)?;
    let mut temporary_file = None;
    for _ in 0..16 {
        let temporary = path.with_extension(format!(
            "tmp-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary) {
            Ok(file) => {
                temporary_file = Some((temporary, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    let Some((temporary, mut file)) = temporary_file else {
        return Err("failed to create unique device-seed staging file".into());
    };
    let result = (|| -> Result<(), String> {
        file.write_all(hex::encode(seed).as_bytes())
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        std::fs::rename(&temporary, path).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            // The rename already committed the new seed. Do not report a false
            // transactional failure after the destination became authoritative.
            let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn restore_pairing_credentials(
    runtime: &MobileRuntime,
    previous_device_seed: Option<[u8; 32]>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    if let Err(error) = runtime.account_store().delete() {
        failures.push(format!("remove paired account credential: {error}"));
    }
    let device_seed_path = runtime.device_seed_path();
    let restore_seed = match previous_device_seed {
        Some(seed) => write_secret_seed(&device_seed_path, seed),
        None => match std::fs::remove_file(&device_seed_path) {
            Ok(()) => {
                #[cfg(unix)]
                if let Some(parent) = device_seed_path.parent() {
                    let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        },
    };
    if let Err(error) = restore_seed {
        failures.push(format!("restore previous device credential: {error}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

fn pairing_persist_error(
    runtime: &MobileRuntime,
    previous_device_seed: Option<[u8; 32]>,
    error: String,
) -> String {
    match restore_pairing_credentials(runtime, previous_device_seed) {
        Ok(()) => error,
        Err(rollback) => format!("{error}; pairing rollback also failed: {rollback}"),
    }
}

static MOBILE: OnceLock<Mutex<Option<MobileRuntime>>> = OnceLock::new();

fn mobile() -> &'static Mutex<Option<MobileRuntime>> {
    MOBILE.get_or_init(|| Mutex::new(None))
}

#[cfg(target_os = "android")]
fn install_notification_handler(env: &mut Env<'_>) -> Result<(), String> {
    use jni::{JValue, JValueOwned};

    let vm = Arc::new(env.get_java_vm().map_err(|error| error.to_string())?);
    let class = env
        .find_class(jni_str!("com/smallthingz/centeral/RustBridge"))
        .and_then(|class| env.new_global_ref(class))
        .map_err(|error| error.to_string())?;
    centeral::service::set_android_notification_handler(move |app_id, notification| {
        vm.attach_current_thread(|env| -> jni::errors::Result<bool> {
            let app_id = env.new_string(app_id)?;
            let title = env.new_string(&notification.title)?;
            let body = env.new_string(&notification.body)?;
            let class: &JClass = class.as_ref();
            let result = env.call_static_method(
                class,
                jni_str!("showNotification"),
                jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Z)Z"),
                &[
                    JValue::Object(app_id.as_ref()),
                    JValue::Object(title.as_ref()),
                    JValue::Object(body.as_ref()),
                    JValue::Bool(matches!(
                        notification.urgency,
                        centeral_sdk::protocol::NotificationUrgency::Critical
                    )),
                ],
            )?;
            Ok(matches!(result, JValueOwned::Bool(true)))
        })
        .unwrap_or(false)
    });
    Ok(())
}

fn java_string(env: &mut Env<'_>, value: Result<String, String>) -> jstring {
    match value {
        Ok(value) => env
            .new_string(value)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut()),
        Err(error) => {
            let message = JNIString::new(error);
            let _ = env.throw_new(jni_str!("java/lang/IllegalStateException"), &message);
            std::ptr::null_mut()
        }
    }
}

fn rust_string(env: &mut Env<'_>, value: &JString<'_>) -> Result<String, String> {
    value.try_to_string(env).map_err(|error| error.to_string())
}

fn jni_entry<'local>(
    env: &mut EnvUnowned<'local>,
    operation: impl FnOnce(&mut Env<'local>) -> jstring,
) -> jstring {
    env.with_env(|env| -> jni::errors::Result<jstring> { Ok(operation(env)) })
        .resolve::<ThrowRuntimeExAndDefault>()
}

fn response_json(response: &Response) -> Result<String, String> {
    let mut value = serde_json::to_value(response).map_err(|error| error.to_string())?;
    if let Response::DeviceInvite(invite) = response {
        let payload = invite
            .pairing_payload()
            .map_err(|error| error.to_string())?;
        value
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| "device invite response has no data object".to_string())?
            .insert("pairing_payload".into(), serde_json::Value::String(payload));
    }
    serde_json::to_string(&value).map_err(|error| error.to_string())
}

fn with_mobile<T>(
    operation: impl FnOnce(&mut MobileRuntime) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = mobile()
        .lock()
        .map_err(|_| "mobile provider lock is unavailable".to_string())?;
    let runtime = guard
        .as_mut()
        .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?;
    operation(runtime)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeBootstrap<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    files_dir: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        #[cfg(target_os = "android")]
        if let Err(error) = install_notification_handler(env) {
            return java_string(env, Err(error));
        }
        let result = rust_string(env, &files_dir).and_then(|path| {
            let mut guard = mobile()
                .lock()
                .map_err(|_| "mobile provider lock is unavailable".to_string())?;
            if let Some(runtime) = guard.as_mut() {
                return match runtime.account_store().load() {
                    Ok(identity) => {
                        if runtime.provider.is_none() {
                            runtime.ensure_device_transport_identity()?;
                            runtime.start_provider(identity.keypair())?;
                        }
                        runtime.identity_json()
                    }
                    Err(centeral_core::Error::AccountMissing(_)) => {
                        Ok(serde_json::json!({ "authenticated": false }).to_string())
                    }
                    Err(error) => Err(error.to_string()),
                };
            }
            let mut runtime = MobileRuntime::new(PathBuf::from(path))?;
            let response = match runtime.account_store().load() {
                Ok(identity) => {
                    runtime.ensure_device_transport_identity()?;
                    runtime.start_provider(identity.keypair())?;
                    runtime.identity_json()?
                }
                Err(centeral_core::Error::AccountMissing(_)) => {
                    serde_json::json!({ "authenticated": false }).to_string()
                }
                Err(error) => return Err(error.to_string()),
            };
            *guard = Some(runtime);
            Ok(response)
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeCreateAccount<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = with_mobile(|runtime| {
            let identity = runtime
                .account_store()
                .create()
                .map_err(|error| error.to_string())?;
            runtime.ensure_device_transport_identity()?;
            runtime.start_provider(identity.keypair())?;
            runtime.identity_json()
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRestoreAccount<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    seed_hex: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = rust_string(env, &seed_hex).and_then(|seed_hex| {
            let decoded = hex::decode(seed_hex).map_err(|error| error.to_string())?;
            let seed: [u8; 32] = decoded
                .try_into()
                .map_err(|_| "secret recovery key must contain exactly 32 bytes".to_string())?;
            with_mobile(|runtime| {
                let identity = runtime
                    .account_store()
                    .import_seed(seed)
                    .map_err(|error| error.to_string())?;
                // A recovery key restores the account, not the old machine's
                // transport identity. Give this installation its own device key.
                // Existing devices do not auto-enroll unknown transports from an
                // account signature alone; joining their linked-device mesh still
                // requires an explicit pairing flow.
                runtime.ensure_device_transport_identity()?;
                runtime.start_provider(identity.keypair())?;
                runtime.identity_json()
            })
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeJoinDeviceInvite<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    payload: JString<'caller>,
    device_name: JString<'caller>,
    platform: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = rust_string(env, &payload).and_then(|payload| {
            let device_name = rust_string(env, &device_name)?;
            let platform = rust_string(env, &platform)?;
            let (runtime, files_dir) = {
                let guard = mobile()
                    .lock()
                    .map_err(|_| "mobile provider lock is unavailable".to_string())?;
                let mobile = guard
                    .as_ref()
                    .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?;
                match mobile.account_store().load() {
                    Ok(_) => {
                        return Err(
                            "this installation is already authenticated; log out before pairing"
                                .to_string(),
                        );
                    }
                    Err(centeral_core::Error::AccountMissing(_)) => {}
                    Err(error) => return Err(error.to_string()),
                }
                (mobile.runtime.clone(), mobile.files_dir.clone())
            };
            let pairing = runtime.block_on(centeral::service::request_device_pairing(
                &payload,
                &device_name,
                &platform,
            ))?;
            let seed = pairing.account_seed();
            let temporary_seed = pairing.device_seed();
            let temporary_public_key = pairing.device_id();
            // The global mobile lock is deliberately not held while waiting for
            // remote approval. Re-check state before committing because another
            // foreground action may have created an account in the meantime.
            let commit = with_mobile(|mobile| {
                if mobile.files_dir != files_dir {
                    return Err("mobile runtime changed while pairing; retry pairing".to_string());
                }
                match mobile.account_store().load() {
                    Ok(_) => {
                        return Err(
                            "account state changed while pairing; retry after logging out"
                                .to_string(),
                        );
                    }
                    Err(centeral_core::Error::AccountMissing(_)) => {}
                    Err(error) => return Err(error.to_string()),
                }
                let device_seed_path = mobile.device_seed_path();
                let previous_device_seed = if device_seed_path.exists() {
                    Some(read_secret_seed(
                        &device_seed_path,
                        "device transport seed",
                    )?)
                } else {
                    None
                };
                let identity = mobile
                    .account_store()
                    .import_seed(seed)
                    .map_err(|error| error.to_string())?;
                if let Err(error) = write_secret_seed(&device_seed_path, temporary_seed) {
                    return Err(pairing_persist_error(mobile, previous_device_seed, error));
                }
                let public_key = identity.public_key_hex();
                if let Err(error) = centeral::service::import_paired_devices(
                    &mobile
                        .files_dir
                        .join("data")
                        .join("accounts")
                        .join(public_key),
                    &seed,
                    temporary_public_key,
                    device_name,
                    platform,
                    pairing.devices().to_vec(),
                ) {
                    return Err(pairing_persist_error(mobile, previous_device_seed, error));
                }
                // Account, transport identity, and linked-device registry are now
                // a durable enrollment. If provider startup fails, keep them so a
                // later bootstrap can retry instead of destroying the one-time
                // pairing result.
                mobile.start_provider(identity.keypair())?;
                mobile.identity_json()
            });
            if commit.is_ok() {
                // Finalize the single-use invite only after the account credential,
                // transport identity, registry import, and provider startup are durable.
                let _ = runtime.block_on(pairing.commit());
            }
            commit
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeSnapshot<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation =
        |env: &mut Env<'caller>| java_string(env, with_mobile(|runtime| runtime.snapshot_json()));
    jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRequest<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    app_id: JString<'caller>,
    request_json: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = rust_string(env, &app_id).and_then(|app_id| {
            let json = rust_string(env, &request_json)?;
            let request: Request =
                serde_json::from_str(&json).map_err(|error| error.to_string())?;
            response_json(&mobile_request(mobile(), app_id, request)?)
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeExportSecret<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = with_mobile(|runtime| {
            let keypair = runtime
                .account_store()
                .load()
                .map_err(|error| error.to_string())?
                .keypair();
            Ok(hex::encode(&keypair.secret_key[..32]))
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLogout<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = with_mobile(|runtime| {
            runtime.stop_provider();
            runtime
                .account_store()
                .delete()
                .map_err(|error| error.to_string())?;
            let _ = std::fs::remove_file(runtime.device_seed_path());
            Ok(serde_json::json!({ "authenticated": false }).to_string())
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

pub fn account_path(files_dir: &Path) -> PathBuf {
    files_dir.join("account.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const LOCAL_TEST_PUBLIC_KEY: [u8; 32] = [43; 32];

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "centeral-android-bridge-test-{}-{:032x}",
                std::process::id(),
                rand::random::<u128>()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn local_mobile(path: &Path) -> MobileRuntime {
        let mut mobile = MobileRuntime::new(path.to_path_buf()).unwrap();
        mobile.provider = Some(
            mobile
                .runtime
                .block_on(centeral::service::start_with_identity_at(
                    path.join("data"),
                    None,
                    Some(hex::encode(LOCAL_TEST_PUBLIC_KEY)),
                    &mobile.endpoint_path,
                ))
                .unwrap(),
        );
        mobile.request_shutdown = Some(watch::channel(false).0);
        mobile
    }

    #[test]
    fn event_wait_does_not_block_mobile_mutations() {
        let temp = TestDir::new();
        let holder = Arc::new(Mutex::new(Some(local_mobile(temp.path()))));
        let waiting_holder = holder.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (wait_tx, wait_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            wait_tx
                .send(mobile_request(
                    &waiting_holder,
                    "events.test".into(),
                    Request::WaitEvents {
                        after_sequence: 0,
                        limit: 10,
                        timeout_ms: 30_000,
                    },
                ))
                .unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            wait_rx.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        let mutation_holder = holder.clone();
        let (mutation_tx, mutation_rx) = std::sync::mpsc::channel();
        let mutation = std::thread::spawn(move || {
            mutation_tx
                .send(mobile_request(
                    &mutation_holder,
                    "events.test".into(),
                    Request::RegisterResource(centeral_sdk::protocol::ResourceRegistration {
                        id: "notes".into(),
                        display_name: "Notes".into(),
                        kind: centeral_sdk::protocol::ResourceKind::KeyValue,
                        metadata: Default::default(),
                    }),
                ))
                .unwrap();
        });
        let mutated = mutation_rx.recv_timeout(Duration::from_secs(2));
        let events = wait_rx.recv_timeout(Duration::from_secs(2));
        holder.lock().unwrap().as_mut().unwrap().stop_provider();
        mutation.join().unwrap();
        waiter.join().unwrap();
        assert!(matches!(mutated.unwrap().unwrap(), Response::Resource(_)));
        assert!(matches!(events.unwrap().unwrap(), Response::Events(events)
            if events.iter().any(|record| matches!(&record.event,
                centeral_sdk::protocol::Event::ResourceChanged(resource) if resource.key.resource_id == "notes"))));
    }

    #[test]
    fn runtime_teardown_cancels_pending_mobile_request() {
        let temp = TestDir::new();
        let mobile = local_mobile(temp.path());
        let runtime = Arc::downgrade(&mobile.runtime);
        let context = mobile.request_context().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            response_tx
                .send(context.execute(
                    "closing.test".into(),
                    Request::WaitEvents {
                        after_sequence: 0,
                        limit: 1,
                        timeout_ms: 30_000,
                    },
                ))
                .unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            response_rx.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(mobile);
        let response = response_rx.recv_timeout(Duration::from_secs(2));
        waiter.join().unwrap();
        assert!(response.unwrap().unwrap_err().contains("provider stopped"));
        assert!(runtime.upgrade().is_none());
    }

    #[test]
    fn stopped_generation_cannot_read_replaced_endpoint() {
        let temp = TestDir::new();
        let mut mobile = local_mobile(temp.path());
        let context = mobile.request_context().unwrap();
        mobile.stop_provider();
        std::fs::write(
            &mobile.endpoint_path,
            "replacement endpoint must not be read",
        )
        .unwrap();
        let error = context
            .execute("stale.test".into(), Request::Ping)
            .unwrap_err();
        assert!(
            error.contains("provider stopped"),
            "wrong generation error: {error}"
        );
    }

    #[test]
    fn admitted_request_keeps_credentials_when_endpoint_is_replaced() {
        let temp = TestDir::new();
        let mobile = local_mobile(temp.path());
        let context = mobile.request_context().unwrap();
        let replacement_endpoint = temp.path().join("replacement.json");
        let replacement = mobile
            .runtime
            .block_on(centeral::service::start_with_identity_at(
                temp.path().join("replacement-data"),
                None,
                Some(hex::encode([44; 32])),
                &replacement_endpoint,
            ))
            .unwrap();
        std::fs::copy(&replacement_endpoint, &mobile.endpoint_path).unwrap();
        let replacement_key = mobile.runtime.block_on(async {
            let client =
                centeral_sdk::Client::connect_to("replacement.test", &mobile.endpoint_path)
                    .await
                    .unwrap();
            client.identity().await.unwrap().0
        });
        assert_eq!(replacement_key, hex::encode([44; 32]));
        let response = context
            .execute("interleaving.test".into(), Request::GetIdentity)
            .unwrap();
        let Response::Identity { public_key, .. } = response else {
            panic!("expected admitted provider identity, got {response:?}");
        };
        assert_eq!(public_key, hex::encode(LOCAL_TEST_PUBLIC_KEY));
        assert_ne!(public_key, replacement_key);
        drop(replacement);
    }

    #[test]
    fn android_account_path_is_app_private() {
        assert_eq!(
            account_path(Path::new("/data/user/0/app/files")),
            Path::new("/data/user/0/app/files/account.json")
        );
    }

    #[test]
    fn device_invite_response_exposes_the_sdk_canonical_pairing_payload() {
        let invite = centeral_sdk::protocol::DeviceInvite {
            account_public_key: "aa".repeat(32),
            device_public_key: "bb".repeat(32),
            code: "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".into(),
            expires_at: 1234,
            endpoints: vec!["127.0.0.1:4242".into()],
        };
        let encoded = response_json(&Response::DeviceInvite(invite.clone())).unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        let payload = value["data"]["pairing_payload"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(payload).unwrap(),
            serde_json::from_str::<serde_json::Value>(&invite.pairing_payload().unwrap()).unwrap()
        );
    }

    #[test]
    fn oversized_device_seed_is_rejected() {
        let temp = TestDir::new();
        let path = temp.path().join("device-seed");
        std::fs::write(&path, vec![b'0'; MAX_SECRET_SEED_FILE_BYTES as usize + 1]).unwrap();
        assert_eq!(
            read_secret_seed(&path, "device transport seed").unwrap_err(),
            "device transport seed file is too large"
        );
    }

    #[test]
    fn pairing_credential_rollback_restores_previous_local_state() {
        let temp = TestDir::new();
        let runtime = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        let previous_seed = [7; 32];
        write_secret_seed(&runtime.device_seed_path(), previous_seed).unwrap();
        runtime.account_store().import_seed([9; 32]).unwrap();
        write_secret_seed(&runtime.device_seed_path(), [11; 32]).unwrap();

        restore_pairing_credentials(&runtime, Some(previous_seed)).unwrap();

        assert!(matches!(
            runtime.account_store().load(),
            Err(centeral_core::Error::AccountMissing(_))
        ));
        assert_eq!(
            read_secret_seed(&runtime.device_seed_path(), "device transport seed").unwrap(),
            previous_seed
        );
    }

    #[test]
    fn pairing_credential_rollback_removes_new_device_seed() {
        let temp = TestDir::new();
        let runtime = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        runtime.account_store().import_seed([9; 32]).unwrap();
        write_secret_seed(&runtime.device_seed_path(), [11; 32]).unwrap();

        restore_pairing_credentials(&runtime, None).unwrap();

        assert!(matches!(
            runtime.account_store().load(),
            Err(centeral_core::Error::AccountMissing(_))
        ));
        assert!(!runtime.device_seed_path().exists());
    }
}
