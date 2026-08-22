//! Android JNI facade over the same Centeral provider and IPC protocol used by desktop.

use centeral_core::AccountStore;
use centeral_sdk::protocol::{Request, Response};
use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

struct MobileRuntime {
    files_dir: PathBuf,
    endpoint_path: PathBuf,
    runtime: tokio::runtime::Runtime,
    provider: Option<centeral::service::ServiceRuntime>,
    swarm: Option<Arc<centeral::net::Swarm>>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
enum PairFrame {
    #[serde(rename = "device_pair_request")]
    Request {
        code: String,
        device_name: String,
        platform: String,
    },
    #[serde(rename = "device_pair_approved")]
    Approved {
        seed: Vec<u8>,
        devices: Vec<centeral_sdk::protocol::DeviceRecord>,
    },
    #[serde(rename = "device_pair_denied")]
    Denied { reason: String },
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
        if self.device_seed_path().is_file() {
            return Ok(());
        }
        let seed: [u8; 32] = rand::random();
        std::fs::write(self.device_seed_path(), hex::encode(seed))
            .map_err(|error| error.to_string())
    }

    fn transport_keypair(&self, account_seed: [u8; 32]) -> peeroxide::KeyPair {
        std::fs::read_to_string(self.device_seed_path())
            .ok()
            .and_then(|value| hex::decode(value.trim()).ok())
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .map(peeroxide::KeyPair::from_seed)
            .unwrap_or_else(|| peeroxide::KeyPair::from_seed(account_seed))
    }

    fn start_provider(&mut self, keypair: peeroxide::KeyPair) -> Result<(), String> {
        self.provider = None;
        self.swarm = None;
        let public_key = hex::encode(keypair.public_key);
        let seed: [u8; 32] = keypair.secret_key[..32]
            .try_into()
            .map_err(|_| "account seed is invalid".to_string())?;
        let account_public_key = keypair.public_key;
        let transport_keypair = self.transport_keypair(seed);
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
            // transport identity. Give this installation its own device key;
            // the signed account hello enrolls it in the linked-device list.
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
        let payload = payload.trim();
        let parsed = serde_json::from_str::<serde_json::Value>(payload).ok();
        let (account_key, device_key, code, endpoints) = if let Some(payload) = parsed {
            let invite_type = payload.get("type").and_then(|value| value.as_str());
            if invite_type.is_some() && invite_type != Some("centeral_device_invite") {
                return Err("this QR code is not a Centeral device invite".to_string());
            }
            let account_key: [u8; 32] = hex::decode(
                payload
                    .get("account_public_key")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| "invite is missing its account public key".to_string())?,
            )
            .map_err(|error| error.to_string())?
            .try_into()
            .map_err(|_| "invite account public key is invalid".to_string())?;
            let code = payload
                .get("code")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "invite is missing its code".to_string())?
                .to_string();
            let device_key = payload
                .get("device_public_key")
                .and_then(|value| value.as_str())
                .map(|value| {
                    hex::decode(value)
                        .map_err(|error| error.to_string())?
                        .try_into()
                        .map_err(|_| "invite device public key is invalid".to_string())
                })
                .transpose()?
                .unwrap_or(account_key);
            let endpoints = payload
                .get("endpoints")
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect();
            (Some(account_key), Some(device_key), code, endpoints)
        } else {
            let code = payload
                .strip_prefix("centeral://device/")
                .unwrap_or(payload)
                .trim()
                .to_ascii_uppercase();
            if !code.starts_with("CNT-") {
                return Err("enter a Centeral pairing code or scan its QR code".to_string());
            }
            (None, None, code, Vec::new())
        };
        let device_name = rust_string(&mut env, &device_name)?;
        let platform = rust_string(&mut env, &platform)?;
        with_mobile(|mobile| {
            let temporary_seed: [u8; 32] = rand::random();
            let temporary = peeroxide::KeyPair::from_seed(temporary_seed);
            let temporary_public_key = hex::encode(temporary.public_key);
            let swarm = mobile.runtime.block_on(centeral::net::start(temporary))?;
            let (seed, devices) = mobile.runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(10 * 60), async {
                    // Pair on the single-use invite rendezvous, not the account
                    // topic. Existing devices normally use device-specific
                    // transport keys, so their encrypted peer key is not the
                    // account public key carried in a QR payload.
                    if let Some(device_key) = device_key {
                        // Explicit endpoint hints are tied to the inviting
                        // device's transport identity, which is distinct from
                        // the account identity on every installation.
                        if endpoints.is_empty() {
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(4),
                                swarm.connect_peer(device_key),
                            )
                            .await;
                        } else {
                            // A broken or filtered LAN route must never
                            // prevent the pairing-code rendezvous fallback.
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(4),
                                swarm.connect_peer_at(device_key, &endpoints),
                            )
                            .await;
                        }
                    }
                    swarm.connect_pairing_code(&code).await?;
                    let mut pairing_peer = None;
                    loop {
                        match swarm.receive().await {
                            Some(centeral::net::NetworkEvent::Connected { peer }) => {
                                pairing_peer = Some(peer);
                                let request = PairFrame::Request {
                                    code: code.clone(),
                                    device_name: device_name.clone(),
                                    platform: platform.clone(),
                                };
                                let bytes = serde_json::to_vec(&request)
                                    .map_err(|error| error.to_string())?;
                                swarm.send(peer, bytes).await?;
                            }
                            Some(centeral::net::NetworkEvent::Frame { peer, bytes })
                                if pairing_peer == Some(peer) =>
                            {
                                if let Ok(PairFrame::Approved { seed, devices }) =
                                    serde_json::from_slice(&bytes)
                                {
                                    let seed: [u8; 32] = seed.try_into().map_err(|_| {
                                        "received account seed is invalid".to_string()
                                    })?;
                                    if let Some(expected) = account_key
                                        && peeroxide::KeyPair::from_seed(seed).public_key
                                            != expected
                                    {
                                        return Err(
                                            "paired device returned the wrong account identity"
                                                .to_string(),
                                        );
                                    }
                                    return Ok((seed, devices));
                                }
                                if let Ok(PairFrame::Denied { reason }) =
                                    serde_json::from_slice(&bytes)
                                {
                                    return Err(reason);
                                }
                            }
                            Some(_) => {}
                            None => return Err("pairing connection closed".to_string()),
                        }
                    }
                })
                .await
                .map_err(|_| "device approval timed out".to_string())?
            })?;
            let identity = mobile
                .account_store()
                .import_seed(seed)
                .map_err(|error| error.to_string())?;
            std::fs::write(mobile.device_seed_path(), hex::encode(temporary_seed))
                .map_err(|error| error.to_string())?;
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
                devices,
            )?;
            mobile.start_provider(identity.keypair())?;
            mobile.identity_json()
        })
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
}
