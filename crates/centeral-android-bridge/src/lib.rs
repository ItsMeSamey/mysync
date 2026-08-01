//! Android JNI facade over the same Centeral provider and IPC protocol used by desktop.

use centeral_core::AccountStore;
use centeral_sdk::protocol::{Request, Response};
use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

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

    fn start_provider(&mut self, keypair: peeroxide::KeyPair) -> Result<(), String> {
        self.provider = None;
        self.swarm = None;
        let public_key = hex::encode(keypair.public_key);
        let swarm = self.runtime.block_on(centeral::net::start(keypair))?;
        let provider = self
            .runtime
            .block_on(centeral::service::start_with_identity_at(
                self.files_dir.join("data"),
                Some(swarm.clone()),
                Some(public_key),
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
}

static MOBILE: OnceLock<Mutex<Option<MobileRuntime>>> = OnceLock::new();

fn mobile() -> &'static Mutex<Option<MobileRuntime>> {
    MOBILE.get_or_init(|| Mutex::new(None))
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
    let result = rust_string(&mut env, &files_dir).and_then(|path| {
        let mut runtime = MobileRuntime::new(PathBuf::from(path))?;
        let response = match runtime.account_store().load() {
            Ok(identity) => {
                runtime.start_provider(identity.keypair())?;
                runtime.identity_json()?
            }
            Err(centeral_core::Error::AccountMissing(_)) => {
                serde_json::json!({ "authenticated": false }).to_string()
            }
            Err(error) => return Err(error.to_string()),
        };
        *mobile()
            .lock()
            .map_err(|_| "mobile provider lock is unavailable".to_string())? = Some(runtime);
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
            runtime.start_provider(identity.keypair())?;
            runtime.identity_json()
        })
    });
    java_string(&mut env, result)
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
