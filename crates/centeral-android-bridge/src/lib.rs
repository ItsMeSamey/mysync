//! Android JNI facade over the same Centeral provider and IPC protocol used by desktop.

use centeral_core::AccountStore;
use centeral_sdk::protocol::{Request, Response};
use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const MAX_SECRET_SEED_FILE_BYTES: u64 = 256;

struct MobileRuntime {
    files_dir: PathBuf,
    endpoint_path: PathBuf,
    runtime: tokio::runtime::Runtime,
    provider: Option<centeral::service::ServiceRuntime>,
    swarm: Option<Arc<centeral::net::Swarm>>,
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
            runtime,
            provider: None,
            swarm: None,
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
            Err(_) if !path.exists() => {},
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
        self.provider = None;
        self.swarm = None;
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
        Ok(())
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

fn read_secret_seed(path: &Path, label: &str) -> Result<[u8; 32], String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("failed to read {label}: {error}"))?;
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

fn decode_seed(value: &str, label: &str) -> Result<[u8; 32], String> {
    hex::decode(value.trim())
        .map_err(|error| format!("{label} is invalid: {error}"))?
        .try_into()
        .map_err(|_| format!("{label} must contain exactly 32 bytes"))
}

fn write_secret_seed(path: &Path, seed: [u8; 32]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "device seed path has no parent directory".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = path.with_extension(format!("tmp-{:016x}", rand::random::<u64>()));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        if let Err(error) = file
            .write_all(hex::encode(seed).as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&temporary);
            return Err(error.to_string());
        }
    }
    #[cfg(not(unix))]
    if let Err(error) = std::fs::write(&temporary, hex::encode(seed)) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok(())
}

static MOBILE: OnceLock<Mutex<Option<MobileRuntime>>> = OnceLock::new();

fn mobile() -> &'static Mutex<Option<MobileRuntime>> {
    MOBILE.get_or_init(|| Mutex::new(None))
}

#[cfg(target_os = "android")]
fn install_notification_handler(env: &mut JNIEnv<'_>) -> Result<(), String> {
    use jni::objects::{JValue, JValueOwned};

    let vm = Arc::new(env.get_java_vm().map_err(|error| error.to_string())?);
    let class = env
        .find_class("com/smallthingz/centeral/RustBridge")
        .and_then(|class| env.new_global_ref(class))
        .map_err(|error| error.to_string())?;
    centeral::service::set_android_notification_handler(move |app_id, notification| {
        let Ok(mut env) = vm.attach_current_thread() else {
            return false;
        };
        let Ok(app_id) = env.new_string(app_id) else {
            return false;
        };
        let Ok(title) = env.new_string(&notification.title) else {
            return false;
        };
        let Ok(body) = env.new_string(&notification.body) else {
            return false;
        };
        let class = <&JClass>::from(class.as_obj());
        let result = env.call_static_method(
            class,
            "showNotification",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Z)Z",
            &[
                JValue::Object(app_id.as_ref()),
                JValue::Object(title.as_ref()),
                JValue::Object(body.as_ref()),
                JValue::Bool(matches!(
                    notification.urgency,
                    centeral_sdk::protocol::NotificationUrgency::Critical
                ) as u8),
            ],
        );
        matches!(result, Ok(JValueOwned::Bool(value)) if value != 0)
    });
    Ok(())
}

fn java_string(env: &mut JNIEnv<'_>, value: Result<String, String>) -> jstring {
    match value {
        Ok(value) => env
            .new_string(value)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut()),
        Err(error) => {
            let _ = env.throw_new("java/lang/IllegalStateException", error);
            std::ptr::null_mut()
        }
    }
}

fn rust_string(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Result<String, String> {
    env.get_string(value)
        .map(Into::into)
        .map_err(|error| error.to_string())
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

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeBootstrap(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    files_dir: JString<'_>,
) -> jstring {
    #[cfg(target_os = "android")]
    if let Err(error) = install_notification_handler(&mut env) {
        return java_string(&mut env, Err(error));
    }
    let result = rust_string(&mut env, &files_dir).and_then(|path| {
        let mut guard = mobile()
            .lock()
            .map_err(|_| "mobile provider lock is unavailable".to_string())?;
        if let Some(runtime) = guard.as_ref() {
            return match runtime.identity_json() {
                Ok(identity) => Ok(identity),
                Err(_) => Ok(serde_json::json!({ "authenticated": false }).to_string()),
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
    java_string(&mut env, result)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeCreateAccount(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
) -> jstring {
    let result = with_mobile(|runtime| {
        let identity = runtime
            .account_store()
            .create()
            .map_err(|error| error.to_string())?;
        runtime.ensure_device_transport_identity()?;
        runtime.start_provider(identity.keypair())?;
        runtime.identity_json()
    });
    java_string(&mut env, result)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRestoreAccount(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    seed_hex: JString<'_>,
) -> jstring {
    let result = rust_string(&mut env, &seed_hex).and_then(|seed_hex| {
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
    java_string(&mut env, result)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeJoinDeviceInvite(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    payload: JString<'_>,
    device_name: JString<'_>,
    platform: JString<'_>,
) -> jstring {
    let result = rust_string(&mut env, &payload).and_then(|payload| {
        let device_name = rust_string(&mut env, &device_name)?;
        let platform = rust_string(&mut env, &platform)?;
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
            (mobile.runtime.handle().clone(), mobile.files_dir.clone())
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
                        "account state changed while pairing; retry after logging out".to_string(),
                    );
                }
                Err(centeral_core::Error::AccountMissing(_)) => {}
                Err(error) => return Err(error.to_string()),
            }
            let identity = mobile
                .account_store()
                .import_seed(seed)
                .map_err(|error| error.to_string())?;
            write_secret_seed(&mobile.device_seed_path(), temporary_seed)?;
            let public_key = identity.public_key_hex();
            centeral::service::import_paired_devices(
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
            )?;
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
    java_string(&mut env, result)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeSnapshot(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
) -> jstring {
    java_string(&mut env, with_mobile(|runtime| runtime.snapshot_json()))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRequest(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    app_id: JString<'_>,
    request_json: JString<'_>,
) -> jstring {
    let result = rust_string(&mut env, &app_id).and_then(|app_id| {
        let json = rust_string(&mut env, &request_json)?;
        let request: Request = serde_json::from_str(&json).map_err(|error| error.to_string())?;
        with_mobile(|mobile| {
            let response: Response = mobile.runtime.block_on(async {
                centeral_sdk::Client::connect_to(app_id, &mobile.endpoint_path)
                    .await
                    .map_err(|error| error.to_string())?
                    .request(request)
                    .await
                    .map_err(|error| error.to_string())
            })?;
            serde_json::to_string(&response).map_err(|error| error.to_string())
        })
    });
    java_string(&mut env, result)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeExportSecret(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
) -> jstring {
    let result = with_mobile(|runtime| {
        let keypair = runtime
            .account_store()
            .load()
            .map_err(|error| error.to_string())?
            .keypair();
        Ok(hex::encode(&keypair.secret_key[..32]))
    });
    java_string(&mut env, result)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeLogout(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
) -> jstring {
    let result = with_mobile(|runtime| {
        runtime.provider = None;
        runtime.swarm = None;
        runtime
            .account_store()
            .delete()
            .map_err(|error| error.to_string())?;
        let _ = std::fs::remove_file(runtime.device_seed_path());
        Ok(serde_json::json!({ "authenticated": false }).to_string())
    });
    java_string(&mut env, result)
}

pub fn account_path(files_dir: &Path) -> PathBuf {
    files_dir.join("account.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_account_path_is_app_private() {
        assert_eq!(
            account_path(Path::new("/data/user/0/app/files")),
            Path::new("/data/user/0/app/files/account.json")
        );
    }

    #[test]
    fn oversized_device_seed_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("device-seed");
        std::fs::write(&path, vec![b'0'; MAX_SECRET_SEED_FILE_BYTES as usize + 1]).unwrap();
        assert_eq!(
            read_secret_seed(&path, "device transport seed").unwrap_err(),
            "device transport seed file is too large"
        );
    }
}
