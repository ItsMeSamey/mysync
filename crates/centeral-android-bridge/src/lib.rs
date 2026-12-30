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
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}};
use tokio::sync::watch;

#[cfg(all(target_os = "android", feature = "android-exit-host"))]
mod android_exit_flows;
#[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
mod android_exit_ipv4;
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
mod android_exit_platform;
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
mod android_exit_system_dns;
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
mod android_exit_worker;
#[cfg(target_os = "android")]
mod android_lan;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod device_mesh;
mod live_folder;
mod live_folder_requester;
mod live_folder_upload_requester;
#[cfg(target_os = "android")]
mod myfm_upload_owner;
#[cfg(target_os = "android")]
mod myfm_upload_jni;
mod managed_sync;
mod native_folder_session;
mod package_policy;
mod resource_epoch;
#[cfg(any(target_os="linux",target_os="android"))]
mod typed_resource_fd;
#[cfg(feature="android-native-specialized")]
mod mobile_specialized;
mod keyboard_policy;
mod passwords_policy;
mod resource_wake;
mod provider_continuity;
mod runtime_slot;
mod session_write;
#[cfg(feature = "legacy-client-regressions")]
mod streaming;
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
mod vpn_host;
mod vpn_packets;

const MAX_SECRET_SEED_FILE_BYTES: u64 = 256;
const MAX_ENDPOINT_FILE_BYTES: u64 = 4 * 1024;

#[cfg(feature = "qa-app-id")]
const BUILTIN_SYNC_APP_ID: &str = "com.smallthingz.centeralsync.qa";
#[cfg(not(feature = "qa-app-id"))]
const BUILTIN_SYNC_APP_ID: &str = "com.smallthingz.centeralsync";

struct MobileRuntime {
    files_dir: PathBuf,
    account_path: PathBuf,
    data_dir: PathBuf,
    endpoint_path: PathBuf,
    legacy_layout: bool,
    legacy_overlap: bool,
    startup_reservation: Option<centeral_sdk::EndpointReservation>,
    runtime: Arc<tokio::runtime::Runtime>,
    #[cfg(feature = "legacy-client-regressions")]
    desktop: Arc<streaming::DesktopRegistry>,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    mesh: Arc<device_mesh::Registry>,
    provider: Option<centeral::service::ServiceRuntime>,
    provider_account: Option<String>,
    swarm: Option<Arc<centeral::net::Swarm>>,
    request_shutdown: Option<watch::Sender<bool>>,
    resource_epoch_live: Option<Arc<resource_epoch::ResourceEpochLease>>,
    // One private endpoint association; only the independent random ID leaves Rust.
    provider_generation: Option<(
        centeral_sdk::Endpoint,
        String,
        Arc<session_write::FilesClients>,
    )>,
}

impl MobileRuntime {
    fn new(files_dir: PathBuf) -> Result<Self, String> {
        let current_account = files_dir.join("account.json");
        let legacy_root = files_dir.join("config").join("centeral");
        let legacy_account = legacy_root.join("account.json");
        let legacy = match std::fs::symlink_metadata(&current_account) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err("account location is not a regular file".into());
                }
                false
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&legacy_account) {
                    Ok(metadata) if metadata.file_type().is_file() => true,
                    Ok(_) => return Err("legacy account location is not a regular file".into()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // The CLI's approved journal may precede its account file.
                        match std::fs::symlink_metadata(legacy_account.with_extension("pairing-pending.json")) {
                            Ok(metadata) if metadata.is_file() => true,
                            Ok(_) => return Err("legacy enrollment is not a regular file".into()),
                            Err(error) if error.kind()==std::io::ErrorKind::NotFound => false,
                            Err(_) => return Err("legacy enrollment location unavailable".into()),
                        }
                    }
                    Err(error) => return Err(format!("inspect legacy account location: {error}")),
                }
            }
            Err(error) => return Err(format!("inspect account location: {error}")),
        };
        let regular_present = |path: &Path| -> Result<bool, String> {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_file() => Ok(true),
                Ok(_) => Err("account layout contains a non-file identity or journal".into()),
                Err(error) if error.kind()==std::io::ErrorKind::NotFound => Ok(false),
                Err(_) => Err("account layout unavailable".into()),
            }
        };
        let pending_current=regular_present(&current_account.with_extension("pairing-pending.json"))?;
        let pending_legacy=regular_present(&legacy_account.with_extension("pairing-pending.json"))?;
        let legacy_overlap=!legacy && regular_present(&legacy_account)?;
        if (legacy && pending_current) || (!legacy && pending_legacy) {
            return Err("another account layout has pending enrollment; original retained".into());
        }
        let account_path = if legacy {
            legacy_account
        } else {
            current_account
        };
        let data_dir = if legacy {
            files_dir.join("data").join("centeral")
        } else {
            files_dir.join("data")
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            endpoint_path: files_dir.join("centeral-ipc.json"),
            legacy_layout: legacy,
            legacy_overlap,
            startup_reservation: None,
            files_dir,
            account_path,
            data_dir,
            #[cfg(feature = "legacy-client-regressions")]
            desktop: Arc::new(streaming::DesktopRegistry::new()),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            mesh: Arc::new(device_mesh::Registry::default()),
            runtime: Arc::new(runtime),
            provider: None,
            provider_account: None,
            swarm: None,
            request_shutdown: None,
            resource_epoch_live: None,
            provider_generation: None,
        })
    }

    fn account_store(&self) -> AccountStore {
        AccountStore::new(self.account_path.clone())
    }

    fn device_seed_path(&self) -> PathBuf {
        self.files_dir.join("device-seed")
    }

    fn reserve_legacy_startup(&mut self) -> Result<(), String> {
        if (self.legacy_layout || self.legacy_overlap) && self.provider.is_none() && self.startup_reservation.is_none() {
            let legacy = self.files_dir.join("run/centeral/endpoint.json");
            let current = self.endpoint_path.clone();
            self.startup_reservation = Some(self.runtime.block_on(async {
                centeral_sdk::EndpointReservation::reserve(current).await?
                    .retain_legacy_endpoint(legacy).await
            }).map_err(|error| error.to_string())?);
        }
        Ok(())
    }

    fn prepare_existing_transport(&self, identity: &centeral_core::Identity) -> Result<(), String> {
        if !self.legacy_layout && !self.legacy_overlap { return self.ensure_device_transport_identity(); }
        if self.startup_reservation.is_none() {
            return Err("legacy migration requires both original endpoint locks".into());
        }
        let key = identity.keypair();
        let account_seed: [u8;32] = key.secret_key[..32].try_into().map_err(|_| "invalid account identity")?;
        let account = hex::encode(key.public_key);
        if self.legacy_overlap {
            let old = AccountStore::new(self.files_dir.join("config/centeral/account.json")).load()
                .map_err(|_| "overlapping original account cannot be verified")?;
            if old.public_key_hex() != account { return Err("account layouts conflict; originals retained".into()); }
        }
        let base = self.data_dir.join("accounts").join(&account);
        let current = self.device_seed_path();
        let legacy = self.files_dir.join("data/centeral/accounts").join(&account).join("device-seed");
        let read = |path: &Path| -> Result<Option<[u8;32]>, String> {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_file() => read_secret_seed(path, "device transport seed").map(Some),
                Ok(_) => Err("device transport seed is not a regular file".into()),
                Err(error) if error.kind()==std::io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err("device transport seed unavailable".into()),
            }
        };
        let original = centeral::service::authenticated_mobile_migration_device(&base, &account_seed)?;
        let matches = |seed: &[u8;32]| hex::encode(peeroxide::KeyPair::from_seed(*seed).public_key)==original;
        if let Some(seed)=read(&current)? {
            // A proved current original is authoritative. Do not consult or
            // repair any obsolete historical seed after that proof.
            if !matches(&seed) {return Err("original device transport identity conflicts; retained unchanged".into());}
            return std::fs::File::open(&self.files_dir).and_then(|dir| dir.sync_all())
                .map_err(|_| "original device seed durability unresolved".into());
        }
        // Copy only an established historical original into an absent current
        // location. Never invent a new transport or replace a second seed.
        if self.legacy_layout {
            if let Some(seed)=read(&legacy)? {
                if matches(&seed) {return write_new_migration_seed(&current,seed);}
            }
        }
        Err("original device transport identity is missing or conflicts; retained unchanged".into())
    }

    fn begin_enrollment_mutation(&mut self) -> Result<centeral::account::EnrollmentGuard, String> {
        self.reserve_legacy_startup()?;
        let store = self.account_store();
        let guard = centeral::account::lock_enrollment(&store)?;
        let pending = store.path().with_extension("pairing-pending.json");
        let pending_exists = match std::fs::symlink_metadata(&pending) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("inspect pending enrollment: {error}")),
        };
        if pending_exists {
            // Joining provider shutdown may wait on owned async tasks. Do not
            // hold the filesystem guard across it; replay re-reads the journal
            // under the newly acquired guard before making any local mutation.
            drop(guard);
            self.stop_provider()?;
            self.reserve_legacy_startup()?;
            centeral::account::lock_enrollment(&store)
        } else {
            Ok(guard)
        }
    }

    fn recover_pending_enrollment_locked(
        &mut self,
        guard: &centeral::account::EnrollmentGuard,
    ) -> Result<Option<centeral_core::Identity>, String> {
        let store = self.account_store();
        centeral::account::recover_android_layout_enrollment_locked(
            guard, &store, &self.data_dir, &self.files_dir, self.legacy_layout,
        )
    }

    fn save_approved_enrollment_locked(
        &self,
        guard: &centeral::account::EnrollmentGuard,
        enrollment: centeral::account::ApprovedEnrollment,
    ) -> Result<centeral_core::Identity, String> {
        centeral::account::save_approved_enrollment_locked(
            guard,
            &self.account_store(),
            &self.data_dir,
            Some(&self.files_dir),
            enrollment,
        )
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
        self.stop_provider()?;
        self.reserve_legacy_startup()?;
        let reservation = self.startup_reservation.take();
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
        let base = self.data_dir.join("accounts").join(&public_key);
        let provider = match reservation {
            Some(reservation) => self.runtime.block_on(centeral::service::start_with_pairing_identity_reserved(
                base, Some(swarm.clone()), Some(public_key.clone()), Some(seed), reservation))?,
            None => self.runtime.block_on(centeral::service::start_with_pairing_identity_at(
                base, Some(swarm.clone()), Some(public_key.clone()), Some(seed), &self.endpoint_path))?,
        };
        self.swarm = Some(swarm);
        self.provider = Some(provider);
        self.provider_account = Some(public_key);
        self.request_shutdown = Some(watch::channel(false).0);
        self.resource_epoch_live = Some(Arc::new(resource_epoch::ResourceEpochLease::new()));
        Ok(())
    }

    fn retire_resource_epoch(&self) {
        if let Some(live)=self.resource_epoch_live.as_ref(){live.retire();}
    }

    fn stop_provider(&mut self) -> Result<(), String> {
        // First stop intent closes typed admission even when cleanup has debt.
        self.retire_resource_epoch();
        // Close mesh admission before any wait. Attempt the existing independent
        // cleanup owners even if mesh has debt, while retaining their Provider.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.mesh.request_stop();
        #[cfg(all(target_os = "android", feature = "android-exit-host"))]
        vpn_host::request_stop_all();
        let mut cleanup_errors = Vec::new();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Err(error) = self.mesh.prepare_provider_shutdown() {
            cleanup_errors.push(format!("device mesh: {error}"));
        }
        if let Err(error) = native_folder_session::prepare_provider_shutdown(&self.runtime) {
            cleanup_errors.push(format!("native folders: {error}"));
        }
        if let Err(error) = managed_sync::prepare_provider_shutdown(&self.runtime) {
            cleanup_errors.push(format!("managed folders: {error}"));
        }
        if let Err(error) = live_folder::prepare_provider_shutdown(&self.runtime) {
            cleanup_errors.push(format!("shared folders: {error}"));
        }
        if let Err(error) = live_folder_requester::prepare_provider_shutdown(&self.runtime) {
            cleanup_errors.push(format!("shared folder requester: {error}"));
        }
        if let Err(error) = live_folder_upload_requester::prepare_provider_shutdown(&self.runtime) {
            cleanup_errors.push(format!("shared folder upload: {error}"));
        }
        // JNI lifecycle callers hold no MOBILE lock here.
        #[cfg(feature = "legacy-client-regressions")]
        if let Err(error) = self.desktop.stop_all(&self.runtime) {
            cleanup_errors.push(format!("desktop sessions: {error}"));
        }
        #[cfg(all(target_os = "android", feature = "android-exit-host"))]
        if let Err(error) = vpn_host::stop_all() {
            cleanup_errors.push(format!("Internet exit host: {error}"));
        }
        if let Err(error) = vpn_packets::stop_all() {
            cleanup_errors.push(format!("Internet packets: {error}"));
        }
        if !cleanup_errors.is_empty() {
            return Err(cleanup_errors.join("; "));
        }
        self.resource_epoch_live.take();
        let original_account = self.provider_account.take();
        let original_generation = self
            .provider_generation
            .take()
            .map(|(_, generation, _)| generation);
        if let Some(shutdown) = self.request_shutdown.take() {
            shutdown.send_replace(true);
        }
        // Explicit lifecycle calls run on synchronous JNI/test callers, like
        // start_provider's other block_on calls. Join cleanup before reusing
        // the endpoint/account; a dropped runtime only requests cancellation.
        if let Some(provider) = self.provider.take() {
            provider_continuity::stop_and_retain(
                &self.runtime,
                provider,
                original_account.as_deref(),
                original_generation.as_deref(),
            );
        }
        self.swarm = None;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.mesh.provider_joined()?;
        Ok(())
    }

    fn request_context(&mut self) -> Result<MobileRequest, String> {
        let shutdown = self
            .request_shutdown
            .as_ref()
            .ok_or_else(|| "Centeral provider is not running".to_string())?
            .subscribe();
        let endpoint = match read_mobile_endpoint(&self.endpoint_path){
            Ok(endpoint)=>endpoint,
            Err(error)=>{self.retire_resource_epoch();return Err(error);}
        };
        if self.provider_generation.as_ref().is_some_and(|(previous,_,_)| previous.port!=endpoint.port||previous.token!=endpoint.token){self.retire_resource_epoch();}
        let (provider_generation, files_clients) = match &self.provider_generation {
            Some((previous, generation, clients))
                if previous.port == endpoint.port && previous.token == endpoint.token =>
            {
                (generation.clone(), clients.clone())
            }
            _ => {
                let generation = hex::encode(rand::random::<[u8; 32]>());
                let clients = Arc::new(session_write::FilesClients::default());
                self.provider_generation =
                    Some((endpoint.clone(), generation.clone(), clients.clone()));
                (generation, clients)
            }
        };
        Ok(MobileRequest {
            runtime: self.runtime.clone(),
            endpoint,
            provider_generation,
            files_clients,
            shutdown,
            resource_epoch_live:self.resource_epoch_live.clone(),
        })
    }

    // Called under the same MOBILE lock as endpoint/generation capture. None
    // means the intended public account is no longer the active provider.
    fn request_context_for_account(
        &mut self,
        expected_account: &str,
    ) -> Result<Option<MobileRequest>, String> {
        if !self
            .provider_account
            .as_deref()
            .is_some_and(|account| account.eq_ignore_ascii_case(expected_account))
        {
            return Ok(None);
        }
        self.request_context().map(Some)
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
                .data_dir
                .join("accounts")
                .join(identity.public_key_hex()),
            &seed,
        )?;
        serde_json::to_string(&snapshot).map_err(|error| error.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WireEncoding {
    Ordinary,
    CompactFilesWait,
    TypedFilesWrite,
}

struct MobileRequest {
    runtime: Arc<tokio::runtime::Runtime>,
    endpoint: centeral_sdk::Endpoint,
    provider_generation: String,
    files_clients: Arc<session_write::FilesClients>,
    shutdown: watch::Receiver<bool>,
    resource_epoch_live: Option<Arc<resource_epoch::ResourceEpochLease>>,
}

struct MobileResponse {
    response: Response,
    provider_generation: Option<String>,
}

impl MobileResponse {
    fn json(&self) -> Result<String, String> {
        response_json_with_generation(&self.response, self.provider_generation.as_deref())
    }
}

impl Drop for MobileRuntime {
    fn drop(&mut self) {
        self.retire_resource_epoch();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        self.mesh.request_stop();
        #[cfg(feature = "legacy-client-regressions")]
        self.desktop.request_stop_all();
        #[cfg(all(target_os = "android", feature = "android-exit-host"))]
        vpn_host::request_stop_all();
        vpn_packets::request_stop_all();
        // Drop can run from an entered executor. Keep it a nonblocking
        // cancellation fallback; explicit stop_provider owns the join barrier.
        if let Some(shutdown) = self.request_shutdown.take() {
            shutdown.send_replace(true);
        }
        self.provider = None;
        self.swarm = None;
    }
}

impl MobileRequest {
    fn resource_epoch_is_live(&self)->bool{
        self.resource_epoch_live.as_ref().is_some_and(|live|live.is_live()) && !*self.shutdown.borrow() && self.shutdown.has_changed().is_ok()
    }
    fn execute_with_generation(
        self,
        app_id: String,
        request: Request,
    ) -> Result<MobileResponse, String> {
        self.execute_with_encoding(app_id, request, WireEncoding::Ordinary)
    }

    fn execute_with_encoding(
        self,
        app_id: String,
        request: Request,
        encoding: WireEncoding,
    ) -> Result<MobileResponse, String> {
        // The marker travels with the exact credentials captured before dispatch.
        // Never relabel a completed response using a later MOBILE/global endpoint.
        let generation = self.provider_generation.clone();
        let response = self.execute_wire(app_id, request, encoding)?;
        let provider_generation =
            (!matches!(&response, Response::Error { .. })).then_some(generation);
        Ok(MobileResponse {
            response,
            provider_generation,
        })
    }

    #[cfg(test)]
    fn execute(self, app_id: String, request: Request) -> Result<Response, String> {
        self.execute_wire(app_id, request, WireEncoding::Ordinary)
    }

    fn execute_wire(
        mut self,
        app_id: String,
        request: Request,
        encoding: WireEncoding,
    ) -> Result<Response, String> {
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
                    let result = async {
                        if encoding == WireEncoding::TypedFilesWrite
                            && let Some(cell) = self.files_clients.for_request(&app_id, &request)
                        {
                            let client = cell.get_or_try_init(|| {
                                centeral_sdk::Client::connect_to_endpoint(app_id, self.endpoint)
                            }).await?;
                            return client.request(request).await;
                        }
                        let client = centeral_sdk::Client::from_pinned_endpoint(app_id, self.endpoint)?;
                        match request {
                            Request::WaitEvents { after_sequence, limit, timeout_ms } if encoding == WireEncoding::CompactFilesWait => {
                                client.wait_events_compact(after_sequence, limit, std::time::Duration::from_millis(timeout_ms))
                                    .await.map(Response::Events)
                            }
                            request => client.request(request).await,
                        }
                    }.await;
                    match result {
                        Ok(response) => Ok(response),
                        // Android clients consume the same structured rejection codes
                        // as desktop callers, including idempotent cleanup's not_found.
                        Err(centeral_sdk::Error::Rejected { code, message }) => {
                            Ok(Response::Error { code, message })
                        }
                        Err(error) => Err(error.to_string()),
                    }
                } => response,
            }
        })
    }
}

#[cfg(test)]
fn mobile_request(
    holder: &Mutex<Option<MobileRuntime>>,
    app_id: String,
    request: Request,
) -> Result<Response, String> {
    mobile_request_with_generation(holder, app_id, request).map(|response| response.response)
}

#[cfg(test)]
fn mobile_request_for_account(
    holder: &Mutex<Option<MobileRuntime>>,
    app_id: String,
    request: Request,
    expected_account: &str,
) -> Result<Response, String> {
    mobile_request_for_account_with_generation(holder, app_id, request, expected_account)
        .map(|response| response.response)
}

fn mobile_request_with_generation(
    holder: &Mutex<Option<MobileRuntime>>,
    app_id: String,
    request: Request,
) -> Result<MobileResponse, String> {
    let context = {
        let mut guard = runtime_slot::lock_for_request(holder, &MOBILE_LIFECYCLE)
            .map_err(str::to_owned)?;
        guard
            .as_mut()
            .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?
            .request_context()?
    };
    context.execute_with_generation(app_id, request)
}

fn mobile_request_for_account_with_generation(
    holder: &Mutex<Option<MobileRuntime>>,
    app_id: String,
    request: Request,
    expected_account: &str,
) -> Result<MobileResponse, String> {
    if expected_account.len() != 64
        || !expected_account
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(MobileResponse {
            response: Response::Error {
                code: "invalid_expected_account".into(),
                message: "The expected Provider account must be a 64-character public account ID."
                    .into(),
            },
            provider_generation: None,
        });
    }
    let context = {
        let mut guard = runtime_slot::lock_for_request(holder, &MOBILE_LIFECYCLE)
            .map_err(str::to_owned)?;
        let runtime = guard
            .as_mut()
            .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?;
        runtime.request_context_for_account(expected_account)?
    };
    match context {
        Some(context) => context.execute_with_generation(app_id, request),
        None => Ok(MobileResponse {
            response: Response::Error {
                code: "account_changed".into(),
                message:
                    "The Provider account changed. Reopen this action under the intended account."
                        .into(),
            },
            provider_generation: None,
        }),
    }
}

fn mobile_sync_request_for_owner(
    holder: &Mutex<Option<MobileRuntime>>,
    request: Request,
    expected_account: &str,
    expected_provider_generation: &str,
) -> Result<MobileResponse, String> {
    mobile_request_for_owner_with_generation(
        holder,
        BUILTIN_SYNC_APP_ID.into(),
        request,
        expected_account,
        expected_provider_generation,
    )
}

fn mobile_request_for_owner_with_generation(
    holder: &Mutex<Option<MobileRuntime>>,
    app_id: String,
    request: Request,
    expected_account: &str,
    expected_provider_generation: &str,
) -> Result<MobileResponse, String> {
    mobile_request_for_owner_with_encoding(
        holder,
        app_id,
        request,
        expected_account,
        expected_provider_generation,
        WireEncoding::Ordinary,
    )
}

fn mobile_request_for_owner_with_encoding(
    holder: &Mutex<Option<MobileRuntime>>,
    app_id: String,
    request: Request,
    expected_account: &str,
    expected_provider_generation: &str,
    encoding: WireEncoding,
) -> Result<MobileResponse, String> {
    if expected_account.len() != 64
        || !expected_account
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(MobileResponse {
            response: Response::Error {
                code: "invalid_expected_account".into(),
                message: "The expected Provider account must be a 64-character public account ID."
                    .into(),
            },
            provider_generation: None,
        });
    }
    let context = {
        let mut guard = runtime_slot::lock_for_request(holder, &MOBILE_LIFECYCLE)
            .map_err(str::to_owned)?;
        let runtime = guard
            .as_mut()
            .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?;
        let Some(context) = runtime.request_context_for_account(expected_account)? else {
            return Ok(MobileResponse {
                response: Response::Error {
                    code: "account_changed".into(),
                    message:
                        "The Provider account changed. Reopen this action under the intended account."
                            .into(),
                },
                provider_generation: None,
            });
        };
        // An operation keeps the owner captured at its start. Reject
        // replacement here, before dispatch, rather than after a mutation.
        if context.provider_generation != expected_provider_generation {
            return Ok(MobileResponse {
                response: Response::Error {
                    code: "provider_changed".into(),
                    message: "The Provider restarted. Start this operation again.".into(),
                },
                provider_generation: None,
            });
        }
        context
    };
    context.execute_with_encoding(app_id, request, encoding)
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
    write_secret_seed_mode(path, seed, false)
}

fn write_new_migration_seed(path: &Path, seed: [u8;32]) -> Result<(), String> {
    write_secret_seed_mode(path, seed, true)
}

fn write_secret_seed_mode(path: &Path, seed: [u8; 32], no_replace: bool) -> Result<(), String> {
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
        if no_replace {
            std::fs::hard_link(&temporary, path).map_err(|_| "original device seed publication conflicts")?;
            std::fs::remove_file(&temporary).map_err(|_| "original device seed temporary cleanup unresolved")?;
            std::fs::File::open(parent).and_then(|dir| dir.sync_all()).map_err(|_| "original device seed durability unresolved")?;
            return Ok(());
        }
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

#[cfg(test)]
fn response_json(response: &Response) -> Result<String, String> {
    response_json_with_generation(response, None)
}

fn response_json_with_generation(
    response: &Response,
    provider_generation: Option<&str>,
) -> Result<String, String> {
    owned_response_json(response, provider_generation, false)
}

fn owned_response_json(
    response: &Response,
    provider_generation: Option<&str>,
    compact_files_wait: bool,
) -> Result<String, String> {
    if matches!(
        response,
        Response::Value(_) | Response::ValueRange(_) | Response::Blocks(_)
    ) {
        // Compact encoding only changes event replies. These byte replies keep
        // the derived wire shape and append generation in the same order as the
        // legacy DOM (Main enables serde_json/preserve_order via Hyperdrive).
        #[derive(serde::Serialize)]
        struct ByteResponse<'a> {
            #[serde(flatten)]
            response: &'a Response,
            #[serde(skip_serializing_if = "Option::is_none")]
            provider_generation: Option<&'a str>,
        }
        return serde_json::to_string(&ByteResponse {
            response,
            provider_generation,
        })
        .map_err(|error| error.to_string());
    }
    let mut value = if compact_files_wait {
        serde_json::to_value(centeral_sdk::compact_event_reply(response))
    } else {
        serde_json::to_value(response)
    }
    .map_err(|error| error.to_string())?;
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
    if !matches!(response, Response::Error { .. })
        && let Some(generation) = provider_generation
    {
        value
            .as_object_mut()
            .ok_or_else(|| "Provider response has no object".to_string())?
            .insert(
                "provider_generation".into(),
                serde_json::Value::String(generation.into()),
            );
    }
    serde_json::to_string(&value).map_err(|error| error.to_string())
}

fn with_validated_pairing_invite<T>(
    payload: String,
    operation: impl FnOnce(String) -> Result<T, String>,
) -> Result<T, String> {
    centeral::service::validate_pairing_invite(&payload)?;
    operation(payload)
}

// Only account mutations and initial desktop-session admission take this gate.
// Waiting for remote approval never holds it.
static MOBILE_LIFECYCLE: Mutex<()> = Mutex::new(());

struct MobileLease<'a> {
    holder: &'a Mutex<Option<MobileRuntime>>,
    #[cfg(feature = "legacy-client-regressions")]
    leased_registry: &'a Mutex<Option<Arc<streaming::DesktopRegistry>>>,
    runtime: Option<MobileRuntime>,
}

impl<'a> MobileLease<'a> {
    fn take(holder: &'a Mutex<Option<MobileRuntime>>) -> Result<Self, String> {
        #[cfg(feature = "legacy-client-regressions")]
        {
            Self::take_with_registry(holder, streaming::leased_registry())
        }
        #[cfg(not(feature = "legacy-client-regressions"))]
        {
            let runtime = holder
                .lock()
                .map_err(|_| "mobile provider lock is unavailable".to_string())?
                .take();
            Ok(Self { holder, runtime })
        }
    }

    #[cfg(feature = "legacy-client-regressions")]
    fn take_with_registry(
        holder: &'a Mutex<Option<MobileRuntime>>,
        leased_registry: &'a Mutex<Option<Arc<streaming::DesktopRegistry>>>,
    ) -> Result<Self, String> {
        let mut holder_guard = holder
            .lock()
            .map_err(|_| "mobile provider lock is unavailable".to_string())?;
        let mut leased_guard = leased_registry
            .lock()
            .map_err(|_| "desktop lifecycle lock is unavailable".to_string())?;
        let runtime = holder_guard.take();
        *leased_guard = runtime.as_ref().map(|runtime| runtime.desktop.clone());
        Ok(Self {
            holder,
            leased_registry,
            runtime,
        })
    }
}

impl Drop for MobileLease<'_> {
    fn drop(&mut self) {
        // Restore on both ordinary errors and unwind. The lifecycle gate keeps
        // another bootstrap from installing a replacement while this lease lives.
        let mut holder = self
            .holder
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        debug_assert!(holder.is_none());
        *holder = self.runtime.take();
        #[cfg(feature = "legacy-client-regressions")]
        {
            *self
                .leased_registry
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = None;
        }
    }
}

fn with_mobile_lifecycle<T>(
    operation: impl FnOnce(&mut MobileRuntime) -> Result<T, String>,
) -> Result<T, String> {
    let _lifecycle = MOBILE_LIFECYCLE
        .lock()
        .map_err(|_| "mobile lifecycle lock is unavailable".to_string())?;
    let mut lease = MobileLease::take(mobile())?;
    let runtime = lease
        .runtime
        .as_mut()
        .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?;
    operation(runtime)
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
            let _lifecycle = MOBILE_LIFECYCLE
                .lock()
                .map_err(|_| "mobile lifecycle lock is unavailable".to_string())?;
            let mut lease = MobileLease::take(mobile())?;
            if let Some(runtime) = lease.runtime.as_mut() {
                let enrollment_guard = runtime.begin_enrollment_mutation()?;
                runtime.recover_pending_enrollment_locked(&enrollment_guard)?;
                return match runtime.account_store().load() {
                    Ok(identity) => {
                        if runtime.provider.is_none() {
                            runtime.prepare_existing_transport(&identity)?;
                            drop(enrollment_guard);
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
            let enrollment_guard = runtime.begin_enrollment_mutation()?;
            runtime.recover_pending_enrollment_locked(&enrollment_guard)?;
            let response = match runtime.account_store().load() {
                Ok(identity) => {
                    runtime.prepare_existing_transport(&identity)?;
                    drop(enrollment_guard);
                    runtime.start_provider(identity.keypair())?;
                    runtime.identity_json()?
                }
                Err(centeral_core::Error::AccountMissing(_)) => {
                    serde_json::json!({ "authenticated": false }).to_string()
                }
                Err(error) => return Err(error.to_string()),
            };
            lease.runtime = Some(runtime);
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
        let result = with_mobile_lifecycle(|runtime| {
            let enrollment_guard = runtime.begin_enrollment_mutation()?;
            runtime.recover_pending_enrollment_locked(&enrollment_guard)?;
            let identity = runtime
                .account_store()
                .create()
                .map_err(|error| error.to_string())?;
            runtime.ensure_device_transport_identity()?;
            drop(enrollment_guard);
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
            with_mobile_lifecycle(|runtime| {
                let enrollment_guard = runtime.begin_enrollment_mutation()?;
                runtime.recover_pending_enrollment_locked(&enrollment_guard)?;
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
                drop(enrollment_guard);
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
            with_validated_pairing_invite(payload, |payload| {
                let device_name = rust_string(env, &device_name)?;
                let platform = rust_string(env, &platform)?;
                let (runtime, files_dir) = {
                    let _lifecycle = MOBILE_LIFECYCLE
                        .lock()
                        .map_err(|_| "mobile lifecycle lock is unavailable".to_string())?;
                    let mut lease = MobileLease::take(mobile())?;
                    let mobile = lease
                        .runtime
                        .as_mut()
                        .ok_or_else(|| "Centeral has not been bootstrapped".to_string())?;
                    let enrollment_guard = mobile.begin_enrollment_mutation()?;
                    if let Some(identity) =
                        mobile.recover_pending_enrollment_locked(&enrollment_guard)?
                    {
                        mobile.prepare_existing_transport(&identity)?;
                        drop(enrollment_guard);
                        mobile.start_provider(identity.keypair())?;
                        return mobile.identity_json();
                    }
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
                // The global mobile lock is deliberately not held while waiting for
                // remote approval. Re-check state before committing because another
                // foreground action may have created an account in the meantime.
                let commit = with_mobile_lifecycle(|mobile| {
                    if mobile.files_dir != files_dir {
                        return Err(
                            "mobile runtime changed while pairing; retry pairing".to_string()
                        );
                    }
                    let enrollment_guard = mobile.begin_enrollment_mutation()?;
                    mobile.recover_pending_enrollment_locked(&enrollment_guard)?;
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
                    let identity = mobile.save_approved_enrollment_locked(
                        &enrollment_guard,
                        centeral::account::ApprovedEnrollment {
                            account_seed: seed,
                            device_seed: temporary_seed,
                            expected_previous_device_seed: previous_device_seed,
                            device_name,
                            platform,
                            devices: pairing.devices().to_vec(),
                        },
                    )?;
                    // Account, transport identity, and linked-device registry are now
                    // a durable enrollment. If provider startup fails, keep them so a
                    // later bootstrap can retry instead of destroying the one-time
                    // pairing result.
                    drop(enrollment_guard);
                    mobile.start_provider(identity.keypair())?;
                    mobile.identity_json()
                });
                if commit.is_ok() {
                    // Finalize the single-use invite only after the account credential,
                    // transport identity, registry import, and provider startup are durable.
                    let _ = runtime.block_on(pairing.commit());
                }
                commit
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
                centeral_sdk::decode_request_json(&json).map_err(|error| error.to_string())?;
            mobile_request_with_generation(mobile(), app_id, request)?.json()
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
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRequestForAccount<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    app_id: JString<'caller>,
    request_json: JString<'caller>,
    expected_account: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = rust_string(env, &app_id).and_then(|app_id| {
            let json = rust_string(env, &request_json)?;
            let expected_account = rust_string(env, &expected_account)?;
            let request: Request =
                centeral_sdk::decode_request_json(&json).map_err(|error| error.to_string())?;
            mobile_request_for_account_with_generation(
                mobile(),
                app_id,
                request,
                &expected_account,
            )?
            .json()
        });
        java_string(env, result)
    };
    jni_entry(&mut env, operation)
}

fn files_wait_compact_requested(app: &str, request: &Request, json: &str) -> Result<bool, String> {
    if !matches!(
        app,
        "com.smallthingz.centeral.files" | "com.smallthingz.centeral.files.qa"
    ) || !matches!(
        request,
        Request::WaitEvents {
            limit: 32,
            timeout_ms: 250,
            ..
        }
    ) {
        return Ok(false);
    }
    #[derive(serde::Deserialize)]
    struct OptIn {
        #[serde(default)]
        files_compact_events_v1: bool,
    }
    serde_json::from_str::<OptIn>(json)
        .map(|value| value.files_compact_events_v1)
        .map_err(|error| error.to_string())
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRequestForOwner<'caller>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    app_id: JString<'caller>,
    request_json: JString<'caller>,
    expected_account: JString<'caller>,
    expected_provider_generation: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = rust_string(env, &app_id).and_then(|app_id| {
            let json = rust_string(env, &request_json)?;
            let expected_account = rust_string(env, &expected_account)?;
            let expected_provider_generation = rust_string(env, &expected_provider_generation)?;
            let request: Request =
                centeral_sdk::decode_request_json(&json).map_err(|error| error.to_string())?;
            let compact_files_wait = files_wait_compact_requested(&app_id, &request, &json)?;
            let result = mobile_request_for_owner_with_encoding(
                mobile(),
                app_id,
                request,
                &expected_account,
                &expected_provider_generation,
                if compact_files_wait {
                    WireEncoding::CompactFilesWait
                } else {
                    WireEncoding::Ordinary
                },
            )?;
            owned_response_json(
                &result.response,
                result.provider_generation.as_deref(),
                compact_files_wait,
            )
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
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeSyncRequestForOwner<
    'caller,
>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    request_json: JString<'caller>,
    expected_account: JString<'caller>,
    expected_provider_generation: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = rust_string(env, &request_json).and_then(|json| {
            let expected_account = rust_string(env, &expected_account)?;
            let expected_provider_generation = rust_string(env, &expected_provider_generation)?;
            let request: Request =
                centeral_sdk::decode_request_json(&json).map_err(|error| error.to_string())?;
            mobile_sync_request_for_owner(
                mobile(),
                request,
                &expected_account,
                &expected_provider_generation,
            )?
            .json()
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
        let result = with_mobile_lifecycle(|runtime| {
            runtime.stop_provider()?;
            let enrollment_guard = runtime.begin_enrollment_mutation()?;
            runtime.recover_pending_enrollment_locked(&enrollment_guard)?;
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

    mod byte_response_codec {
        use super::*;
        use centeral_sdk::protocol::ValueRange;
        use sha2::{Digest, Sha256};
        use std::time::{Duration, Instant};

        // Freeze the existing byte-only DOM codec as an independent wire oracle.
        fn legacy_json(response: &Response, generation: Option<&str>, compact: bool) -> String {
            assert!(matches!(
                response,
                Response::Value(_) | Response::ValueRange(_) | Response::Blocks(_)
            ));
            let mut value = if compact {
                serde_json::to_value(centeral_sdk::compact_event_reply(response))
            } else {
                serde_json::to_value(response)
            }
            .unwrap();
            if let Some(generation) = generation {
                value.as_object_mut().unwrap().insert(
                    "provider_generation".into(),
                    serde_json::Value::String(generation.into()),
                );
            }
            serde_json::to_string(&value).unwrap()
        }

        fn assert_wire(response: &Response) {
            for generation in [None, Some(""), Some("quoted\"\\\n\t café/雪")] {
                for compact in [false, true] {
                    let expected = legacy_json(response, generation, compact);
                    let actual = owned_response_json(response, generation, compact).unwrap();
                    assert_eq!(actual, expected);
                    let parsed: serde_json::Value = serde_json::from_str(&actual).unwrap();
                    assert_eq!(
                        parsed,
                        serde_json::from_str::<serde_json::Value>(&expected).unwrap()
                    );
                    assert_eq!(
                        parsed
                            .get("provider_generation")
                            .and_then(serde_json::Value::as_str),
                        generation
                    );
                    assert_eq!(
                        actual,
                        owned_response_json(response, generation, !compact).unwrap()
                    );
                }
            }
        }

        #[test]
        fn wire_contract_preserves_bytes_null_empty_metadata_and_compact_flag() {
            assert_wire(&Response::Value(None));
            assert_wire(&Response::Value(Some(vec![])));
            assert_wire(&Response::Blocks(vec![]));
            assert_wire(&Response::Blocks(vec![vec![], vec![]]));
            for byte in 0..=255u8 {
                assert_wire(&Response::Value(Some(vec![byte])));
            }
            let all_bytes: Vec<u8> = (0..=255).collect();
            assert_wire(&Response::Value(Some(all_bytes.clone())));
            assert_wire(&Response::Blocks(vec![
                all_bytes.clone(),
                vec![],
                vec![255, 0],
            ]));
            for value in [None, Some(vec![]), Some(all_bytes)] {
                for content_hash in [None, Some(String::new()), Some("hash\"\\\n雪".into())] {
                    for total_size in [0, 9_007_199_254_740_993, u64::MAX] {
                        assert_wire(&Response::ValueRange(ValueRange {
                            value: value.clone(),
                            content_hash: content_hash.clone(),
                            total_size,
                        }));
                    }
                }
            }
        }

        // Independent SHA-256 fixtures for the current insertion-ordered JSON,
        // including the envelope. Workloads never construct a reference Value DOM:
        // doing so would contaminate the candidate's process memory high-water mark.
        fn workload_fixture(
            kind: &str,
            generation: bool,
        ) -> (Response, usize, usize, &'static str) {
            let size = if kind == "blocks" {
                16 * 1024
            } else {
                32 * 1024
            };
            let bytes = (0..=255u8).cycle().take(size).collect();
            let (response, wire_bytes, digest) = match (kind, generation) {
                ("value", false) => (
                    Response::Value(Some(bytes)),
                    117019,
                    "291aea9c82fe935dcaf69564fac37baaef58a308e683cbb284520ff397d5da00",
                ),
                ("value", true) => (
                    Response::Value(Some(bytes)),
                    117058,
                    "0002bb06264ed5198f4e5af58ddd50173e6a177c57c353548744e97c3c7b7fdc",
                ),
                ("value_range", false) => (
                    Response::ValueRange(ValueRange {
                        value: Some(bytes),
                        content_hash: Some("fixture-hash".into()),
                        total_size: 67_108_881,
                    }),
                    117087,
                    "4e08e61ce9707459642047a6e5b739e3c5c957b62f800fe1f748af8564e14f7b",
                ),
                ("value_range", true) => (
                    Response::ValueRange(ValueRange {
                        value: Some(bytes),
                        content_hash: Some("fixture-hash".into()),
                        total_size: 67_108_881,
                    }),
                    117126,
                    "cb212db67f6845b367c137010d74e6ae4814954d62af19786eedeb7f09b4357c",
                ),
                ("blocks", false) => (
                    Response::Blocks(vec![bytes]),
                    58526,
                    "c942cc386ec0756c3bf8438426516f614a994656c55f6d09e0e70d470ca7a74d",
                ),
                ("blocks", true) => (
                    Response::Blocks(vec![bytes]),
                    58565,
                    "6a713545032dfe73ab76b1b17b699b185fc2e33f66b3f1df78dc1b8f4090bec0",
                ),
                _ => panic!("unknown byte codec workload"),
            };
            (response, size, wire_bytes, digest)
        }

        #[test]
        fn workload_fixtures_match_legacy_wire_and_payload() {
            for kind in ["value", "value_range", "blocks"] {
                for generation in [false, true] {
                    let (response, size, wire_bytes, digest) = workload_fixture(kind, generation);
                    let generation = generation.then_some("codec-workload");
                    for compact in [false, true] {
                        let expected = legacy_json(&response, generation, compact);
                        assert_eq!(expected.len(), wire_bytes);
                        assert_eq!(hex::encode(Sha256::digest(expected.as_bytes())), digest);
                        let actual = owned_response_json(&response, generation, compact).unwrap();
                        assert_eq!(actual, expected);
                        let parsed: serde_json::Value = serde_json::from_str(&actual).unwrap();
                        let data = match kind {
                            "value" => &parsed["data"],
                            "value_range" => &parsed["data"]["value"],
                            "blocks" => &parsed["data"][0],
                            _ => unreachable!(),
                        };
                        let bytes = data.as_array().unwrap();
                        assert_eq!(bytes.len(), size);
                        for (index, byte) in bytes.iter().enumerate() {
                            assert_eq!(byte.as_u64(), Some((index % 256) as u64));
                        }
                    }
                }
            }
        }

        fn memory_kib() -> (Option<u64>, Option<u64>) {
            let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let field = |name| {
                status.lines().find_map(|line| {
                    line.strip_prefix(name)?
                        .split_whitespace()
                        .next()?
                        .parse()
                        .ok()
                })
            };
            (field("VmRSS:"), field("VmHWM:"))
        }

        fn workload(kind: &str) {
            assert!(!cfg!(debug_assertions), "run this workload with --release");
            for generation in [false, true] {
                let (response, size, wire_bytes, digest) = workload_fixture(kind, generation);
                let expected_digest = hex::decode(digest).unwrap();
                let generation = generation.then_some("codec-workload");
                let iterations = 64 * 1024 * 1024 / size;
                for trial in 1..=3 {
                    let before = memory_kib();
                    let wall_start = Instant::now();
                    let mut serialization = Duration::ZERO;
                    for _ in 0..iterations {
                        let start = Instant::now();
                        let wire =
                            owned_response_json(std::hint::black_box(&response), generation, false)
                                .unwrap();
                        serialization += start.elapsed();
                        assert_eq!(wire.len(), wire_bytes);
                        assert_eq!(Sha256::digest(wire.as_bytes())[..], expected_digest[..]);
                    }
                    let wall = wall_start.elapsed();
                    let after = memory_kib();
                    println!(
                        "byte_codec kind={kind} generation={} trial={trial} payload_mib=64 replies={iterations} wire_bytes={wire_bytes} serialize_seconds={:.6} serialize_mib_s={:.3} wall_seconds={:.6} rss_before_kib={:?} rss_after_kib={:?} hwm_before_kib={:?} hwm_after_kib={:?} sha256={digest}",
                        generation.is_some(),
                        serialization.as_secs_f64(),
                        64.0 / serialization.as_secs_f64(),
                        wall.as_secs_f64(),
                        before.0,
                        after.0,
                        before.1,
                        after.1,
                    );
                }
            }
        }

        #[test]
        #[ignore = "64 MiB per trial; run alone in a fresh release test process with --nocapture"]
        fn workload_value_32_kib() {
            workload("value");
        }

        #[test]
        #[ignore = "64 MiB per trial; run alone in a fresh release test process with --nocapture"]
        fn workload_value_range_32_kib() {
            workload("value_range");
        }

        #[test]
        #[ignore = "64 MiB per trial; run alone in a fresh release test process with --nocapture"]
        fn workload_blocks_16_kib() {
            workload("blocks");
        }
    }

    #[test]
    fn files_compact_wait_opt_in_is_scoped_to_the_exact_files_read() {
        let wait = Request::WaitEvents {
            after_sequence: 17,
            limit: 32,
            timeout_ms: 250,
        };
        let legacy = serde_json::to_string(&wait).unwrap();
        let compact = r#"{"operation":"wait_events","after_sequence":17,"limit":32,"timeout_ms":250,"files_compact_events_v1":true}"#;
        assert_eq!(serde_json::from_str::<Request>(compact).unwrap(), wait);
        assert!(
            !files_wait_compact_requested("com.smallthingz.centeral.files", &wait, &legacy)
                .unwrap()
        );
        assert!(
            files_wait_compact_requested("com.smallthingz.centeral.files.qa", &wait, compact)
                .unwrap()
        );
        assert!(!files_wait_compact_requested("other.app", &wait, compact).unwrap());
        assert!(
            !files_wait_compact_requested(
                "com.smallthingz.centeral.files",
                &Request::Ping,
                compact
            )
            .unwrap()
        );
        let different_window = Request::WaitEvents {
            after_sequence: 17,
            limit: 1,
            timeout_ms: 250,
        };
        assert!(
            !files_wait_compact_requested(
                "com.smallthingz.centeral.files",
                &different_window,
                compact
            )
            .unwrap()
        );
        assert!(
            files_wait_compact_requested(
                "com.smallthingz.centeral.files",
                &wait,
                &compact.replace(":true", ":1")
            )
            .is_err()
        );
    }

    #[test]
    fn files_reply_keeps_generation_and_legacy_errors_and_sparse_batches() {
        use centeral_sdk::protocol::{Event, EventRecord};
        let events = Response::Events(vec![EventRecord {
            sequence: 18,
            created_at: 19,
            event: Event::SessionData {
                session_id: "bound-session".into(),
                payload: vec![255; 128],
            },
        }]);
        let read = |response: &Response, compact| -> serde_json::Value {
            serde_json::from_str(&owned_response_json(response, Some("captured"), compact).unwrap())
                .unwrap()
        };
        let old = read(&events, false);
        let new = read(&events, true);
        assert_eq!(old["result"], "events");
        assert_eq!(new["result"], "events_compact_v1");
        assert_eq!(new["provider_generation"], "captured");
        assert_eq!(new["data"][0]["sequence"], 18);
        assert_eq!(
            new["data"][0]["item"]["session_data"]["session_id"],
            "bound-session"
        );
        assert_eq!(read(&Response::Events(vec![]), true)["result"], "events");
        let error = Response::Error {
            code: "provider_changed".into(),
            message: "test".into(),
        };
        assert_eq!(read(&error, true), read(&error, false));
        assert!(read(&error, true).get("provider_generation").is_none());
    }

    include!("session_write_tests.rs");
    include!("pinned_mobile_request_tests.rs");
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

    #[test]
    fn mobile_runtime_reuses_legacy_android_account_storage() {
        let temp = TestDir::new();
        let legacy = temp.path().join("config").join("centeral");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("account.json"), b"legacy").unwrap();
        let mobile = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        assert_eq!(mobile.account_path, legacy.join("account.json"));
        assert_eq!(mobile.data_dir, temp.path().join("data").join("centeral"));
    }

    #[test]
    fn mobile_runtime_prefers_current_android_account_storage() {
        let temp = TestDir::new();
        let legacy = temp.path().join("config").join("centeral");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("account.json"), b"legacy").unwrap();
        std::fs::write(temp.path().join("account.json"), b"current").unwrap();
        let mobile = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        assert_eq!(mobile.account_path, temp.path().join("account.json"));
        assert_eq!(mobile.data_dir, temp.path().join("data"));
    }

    // Actual encrypted registry produced by the real provider and enrollment
    // import; keys are synthetic and never sourced from a device.
    fn legacy_migration_fixture(path: &Path, established_seed: [u8;32]) -> (MobileRuntime, centeral_core::Identity, PathBuf) {
        let account_seed=[17;32];
        let account_path=path.join("config/centeral/account.json");
        std::fs::create_dir_all(account_path.parent().unwrap()).unwrap();
        let identity=AccountStore::new(account_path).import_seed(account_seed).unwrap();
        let account=identity.public_key_hex();
        let base=path.join("data/centeral/accounts").join(&account);
        let mut mobile=MobileRuntime::new(path.to_path_buf()).unwrap();
        let rt=mobile.runtime.clone();
        let service=rt.block_on(centeral::service::start_with_pairing_identity_at(
            base.clone(), None, Some(account), Some(account_seed), path.join("fixture/endpoint.json"))).unwrap();
        rt.block_on(service.shutdown());
        let device=hex::encode(peeroxide::KeyPair::from_seed(established_seed).public_key);
        centeral::service::import_paired_devices(&base,&account_seed,device,"synthetic".into(),"android".into(),vec![]).unwrap();
        mobile.reserve_legacy_startup().unwrap();
        (mobile,identity,base)
    }

    #[test]
    fn legacy_device_migration_preserves_exact_seed_and_registry() {
        let temp=TestDir::new();
        let seed=[21;32];
        let (mobile,identity,base)=legacy_migration_fixture(temp.path(),seed);
        centeral::account::store_device_identity(&base,seed).unwrap();
        let registry=base.join("service/registry.json");
        let before=std::fs::read(&registry).unwrap();
        let guard=centeral::account::lock_enrollment(&mobile.account_store()).unwrap();
        mobile.prepare_existing_transport(&identity).unwrap();
        assert_eq!(read_secret_seed(&mobile.device_seed_path(),"fixture").unwrap(),seed);
        assert_eq!(centeral::account::load_device_identity(&base).unwrap().public_key,mobile.transport_keypair().unwrap().public_key);
        assert_eq!(std::fs::read(&registry).unwrap(),before);
        mobile.prepare_existing_transport(&identity).unwrap();
        drop(guard);
        assert_eq!(std::fs::read(registry).unwrap(),before);
    }

    #[test]
    fn active_full_device_is_not_replaced_by_retained_old_seed() {
        let temp=TestDir::new();
        let seed=[22;32];
        let (mobile,identity,base)=legacy_migration_fixture(temp.path(),seed);
        centeral::account::store_device_identity(&base,[21;32]).unwrap();
        write_secret_seed(&mobile.device_seed_path(),seed).unwrap();
        let guard=centeral::account::lock_enrollment(&mobile.account_store()).unwrap();
        mobile.prepare_existing_transport(&identity).unwrap();
        assert_eq!(read_secret_seed(&mobile.device_seed_path(),"fixture").unwrap(),seed);
        assert_eq!(centeral::account::load_device_identity(&base).unwrap().public_key,peeroxide::KeyPair::from_seed([21;32]).public_key);
        drop(guard);
    }

    #[test]
    fn authenticated_current_device_ignores_obsolete_malformed_legacy_seed() {
        let temp=TestDir::new();
        let seed=[22;32];
        let (mobile,identity,base)=legacy_migration_fixture(temp.path(),seed);
        std::fs::write(base.join("device-seed"),b"obsolete malformed fixture").unwrap();
        write_secret_seed(&mobile.device_seed_path(),seed).unwrap();
        let guard=centeral::account::lock_enrollment(&mobile.account_store()).unwrap();
        mobile.prepare_existing_transport(&identity).unwrap();
        assert_eq!(mobile.transport_keypair().unwrap().public_key,peeroxide::KeyPair::from_seed(seed).public_key);
        assert_eq!(std::fs::read(base.join("device-seed")).unwrap(),b"obsolete malformed fixture");
        drop(guard);
    }

    #[test]
    fn mobile_real_pending_enrollment_recovers_legacy_and_current_without_provider_replay() {
        for legacy in [true,false] {
            let temp=TestDir::new();
            let files=temp.path();
            let store=AccountStore::new(if legacy {files.join("config/centeral/account.json")} else {files.join("account.json")});
            let data=if legacy {files.join("data/centeral")} else {files.join("data")};
            let account_seed=[31;32];let seed=[47;32];
            let account=hex::encode(peeroxide::KeyPair::from_seed(account_seed).public_key);
            let device=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
            let peer=hex::encode(peeroxide::KeyPair::from_seed([61;32]).public_key);
            let base=data.join("accounts").join(&account);
            // Cause an actual storage failure after the original approved
            // journal/account/device publish, not a fabricated journal DTO.
            let registry=base.join("service/registry.json");
            std::fs::create_dir_all(&registry).unwrap();
            let approved=centeral::account::ApprovedEnrollment{account_seed,device_seed:seed,
                expected_previous_device_seed:None,device_name:"fixture".into(),platform:"android".into(),
                devices:vec![centeral_sdk::protocol::DeviceRecord{id:peer.clone(),name:"synthetic peer".into(),platform:"fixture".into(),added_at:11,last_seen_at:19,current:false,revoked:false}]};
            assert!(centeral::account::save_approved_enrollment(&store,&data,if legacy {None}else{Some(files)},approved).is_err());
            let journal=store.path().with_extension("pairing-pending.json");
            assert!(journal.is_file());
            assert!(store.exists());
            std::fs::remove_dir(&registry).unwrap();
            let mut mobile=MobileRuntime::new(files.to_path_buf()).unwrap();
            let guard=mobile.begin_enrollment_mutation().unwrap();
            let identity=mobile.recover_pending_enrollment_locked(&guard).unwrap().unwrap();
            assert_eq!(identity.public_key_hex(),account);
            assert_eq!(centeral::service::authenticated_mobile_migration_device(&base,&account_seed).unwrap(),device);
            let before=std::fs::read(&registry).unwrap();
            mobile.prepare_existing_transport(&identity).unwrap();
            assert_eq!(mobile.transport_keypair().unwrap().public_key,peeroxide::KeyPair::from_seed(seed).public_key);
            assert!(!journal.exists());
            assert!(mobile.recover_pending_enrollment_locked(&guard).unwrap().is_none());
            assert_eq!(std::fs::read(&registry).unwrap(),before);
            let snapshot=centeral::service::load_ui_snapshot_with_seed(&base,&account_seed).unwrap();
            assert!(snapshot.devices.iter().any(|row|row.id==peer&&!row.current&&!row.revoked));
        }
    }

    #[test]
    fn legacy_device_conflict_or_missing_never_mints_or_overwrites() {
        let temp=TestDir::new();
        let (mobile,identity,base)=legacy_migration_fixture(temp.path(),[21;32]);
        let guard=centeral::account::lock_enrollment(&mobile.account_store()).unwrap();
        assert!(mobile.prepare_existing_transport(&identity).is_err());
        assert!(!mobile.device_seed_path().exists());
        centeral::account::store_device_identity(&base,[21;32]).unwrap();
        write_secret_seed(&mobile.device_seed_path(),[23;32]).unwrap();
        assert!(mobile.prepare_existing_transport(&identity).is_err());
        assert_eq!(read_secret_seed(&mobile.device_seed_path(),"fixture").unwrap(),[23;32]);
        drop(guard);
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
        mobile.provider_account = Some(hex::encode(LOCAL_TEST_PUBLIC_KEY));
        mobile.request_shutdown = Some(watch::channel(false).0);
        mobile
    }

    #[test]
    fn upload_owners_retire_original_operations_beyond_capacity_without_reopening() {
        let temp = TestDir::new();
        let mut mobile = local_mobile(temp.path());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            live_folder_upload_requester::exercise_retirement(&mut mobile)
        }));
        let cleanup = live_folder_upload_requester::cleanup_test_runtime(&mobile.runtime);
        let provider = mobile.stop_provider();
        match result {
            Ok(result) => result.unwrap(),
            Err(panic) => std::panic::resume_unwind(panic),
        }
        cleanup.unwrap();
        provider.unwrap();
    }

    struct SyncOwnerFixture {
        temp: TestDir,
        holder: Mutex<Option<MobileRuntime>>,
        account: String,
    }

    impl SyncOwnerFixture {
        fn new() -> Self {
            let temp = TestDir::new();
            let holder = Mutex::new(Some(local_mobile(temp.path())));
            Self {
                temp,
                holder,
                account: hex::encode(LOCAL_TEST_PUBLIC_KEY),
            }
        }

        fn generation(&self) -> String {
            let identity = mobile_request_for_account_with_generation(
                &self.holder,
                BUILTIN_SYNC_APP_ID.into(),
                Request::GetIdentity,
                &self.account,
            )
            .unwrap();
            assert!(
                matches!(&identity.response, Response::Identity { public_key, .. } if public_key == &self.account)
            );
            identity.provider_generation.unwrap()
        }

        fn request(&self, request: Request, generation: &str) -> MobileResponse {
            mobile_sync_request_for_owner(&self.holder, request, &self.account, generation).unwrap()
        }

        fn register_app(&self, generation: &str) {
            let registered = self.request(
                Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                    display_name: "Owned Sync test".into(),
                    protocols: Vec::new(),
                }),
                generation,
            );
            assert!(
                matches!(registered.response, Response::App(record) if record.id == BUILTIN_SYNC_APP_ID)
            );
        }

        fn resources(&self) -> Vec<String> {
            self.resources_for_app(BUILTIN_SYNC_APP_ID)
        }

        fn resources_for_app(&self, app_id: &str) -> Vec<String> {
            let response = mobile_request_for_account_with_generation(
                &self.holder,
                app_id.into(),
                Request::ListResources,
                &self.account,
            )
            .unwrap();
            let Response::Resources(resources) = response.response else {
                panic!("expected resource list");
            };
            let mut ids = resources
                .into_iter()
                .map(|record| {
                    assert_eq!(record.key.app_id, app_id);
                    record.key.resource_id
                })
                .collect::<Vec<_>>();
            ids.sort();
            ids
        }

        fn restart_same_account(&self) {
            let mut guard = self.holder.lock().unwrap();
            let mobile = guard.as_mut().unwrap();
            mobile.stop_provider().unwrap();
            assert!(mobile.provider_account.is_none());
            assert!(!mobile.endpoint_path.exists());
            mobile.provider = Some(
                mobile
                    .runtime
                    .block_on(centeral::service::start_with_identity_at(
                        self.temp.path().join("data"),
                        None,
                        Some(self.account.clone()),
                        &mobile.endpoint_path,
                    ))
                    .unwrap(),
            );
            mobile.provider_account = Some(self.account.clone());
            mobile.request_shutdown = Some(watch::channel(false).0);
        }

        fn shutdown(&self) {
            if let Some(mut mobile) = self.holder.lock().unwrap().take() {
                mobile.stop_provider().unwrap();
                assert!(!mobile.endpoint_path.exists());
            }
        }
    }

    impl Drop for SyncOwnerFixture {
        fn drop(&mut self) {
            // Join the isolated provider even when a test assertion unwinds.
            if let Some(mut mobile) = self
                .holder
                .get_mut()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                let _ = mobile.stop_provider();
            }
        }
    }

    fn sync_test_resource(id: &str) -> Request {
        Request::RegisterResource(centeral_sdk::protocol::ResourceRegistration {
            id: id.into(),
            display_name: "Owned Sync resource".into(),
            kind: centeral_sdk::protocol::ResourceKind::KeyValue,
            metadata: Default::default(),
        })
    }

    fn assert_sync_owner_rejection(response: MobileResponse, expected_code: &str) {
        assert!(
            matches!(&response.response, Response::Error { code, .. } if code == expected_code)
        );
        assert!(response.provider_generation.is_none());
        let json: serde_json::Value = serde_json::from_str(&response.json().unwrap()).unwrap();
        assert!(json.get("provider_generation").is_none());
    }

    #[test]
    fn sync_owned_request_checks_account_and_generation_before_mutation() {
        let fixture = SyncOwnerFixture::new();
        let generation = fixture.generation();
        fixture.register_app(&generation);
        let created = mobile_sync_request_for_owner(
            &fixture.holder,
            sync_test_resource("preserved"),
            &fixture.account.to_ascii_uppercase(),
            &generation,
        )
        .unwrap();
        assert!(
            matches!(created.response, Response::Resource(record) if record.key.app_id == BUILTIN_SYNC_APP_ID && record.key.resource_id == "preserved")
        );
        let other_account = hex::encode([44; 32]);
        let other_generation = if generation == "00".repeat(32) {
            "11".repeat(32)
        } else {
            "00".repeat(32)
        };
        for (account, owner, code) in [
            ("", generation.as_str(), "invalid_expected_account"),
            (
                "not-an-account",
                generation.as_str(),
                "invalid_expected_account",
            ),
            (
                other_account.as_str(),
                generation.as_str(),
                "account_changed",
            ),
            (fixture.account.as_str(), "", "provider_changed"),
            (
                fixture.account.as_str(),
                "not-a-generation",
                "provider_changed",
            ),
            (
                fixture.account.as_str(),
                other_generation.as_str(),
                "provider_changed",
            ),
        ] {
            let rejected = mobile_sync_request_for_owner(
                &fixture.holder,
                sync_test_resource("must-not-be-created"),
                account,
                owner,
            )
            .unwrap();
            assert_sync_owner_rejection(rejected, code);
            assert_eq!(fixture.resources(), vec!["preserved".to_owned()]);
        }
        fixture.shutdown();
    }

    #[test]
    fn sync_owned_request_rejects_same_account_provider_restart_before_mutation() {
        let fixture = SyncOwnerFixture::new();
        let old_generation = fixture.generation();
        fixture.register_app(&old_generation);
        let created = fixture.request(sync_test_resource("preserved"), &old_generation);
        assert!(matches!(created.response, Response::Resource(_)));
        // This is the local provider stop/start boundary used by account turnover;
        // Android account-store logout and Kotlin owner admission are separate tests.
        fixture.restart_same_account();
        let current_generation = fixture.generation();
        assert_ne!(old_generation, current_generation);
        assert_sync_owner_rejection(
            fixture.request(sync_test_resource("stale-after-restart"), &old_generation),
            "provider_changed",
        );
        assert_eq!(fixture.resources(), vec!["preserved".to_owned()]);
        let accepted = fixture.request(sync_test_resource("current"), &current_generation);
        assert!(matches!(accepted.response, Response::Resource(_)));
        assert_eq!(
            fixture.resources(),
            vec!["current".to_owned(), "preserved".to_owned()]
        );
        fixture.shutdown();
    }

    #[test]
    fn sync_owned_request_rejects_same_account_runtime_replacement_before_mutation() {
        let fixture = SyncOwnerFixture::new();
        let old_generation = fixture.generation();
        fixture.register_app(&old_generation);
        let created = fixture.request(sync_test_resource("preserved"), &old_generation);
        assert!(matches!(created.response, Response::Resource(_)));
        let mut original = fixture.holder.lock().unwrap().take().unwrap();
        original.stop_provider().unwrap();
        assert!(!original.endpoint_path.exists());
        *fixture.holder.lock().unwrap() = Some(local_mobile(fixture.temp.path()));
        drop(original);
        let current_generation = fixture.generation();
        assert_ne!(old_generation, current_generation);
        assert_sync_owner_rejection(
            fixture.request(
                sync_test_resource("stale-after-replacement"),
                &old_generation,
            ),
            "provider_changed",
        );
        assert_eq!(fixture.resources(), vec!["preserved".to_owned()]);
        let accepted = fixture.request(sync_test_resource("current"), &current_generation);
        assert!(matches!(accepted.response, Response::Resource(_)));
        assert_eq!(
            fixture.resources(),
            vec!["current".to_owned(), "preserved".to_owned()]
        );
        fixture.shutdown();
    }

    #[test]
    fn sync_admitted_context_keeps_shutdown_fence_after_same_account_restart() {
        let fixture = SyncOwnerFixture::new();
        let old_generation = fixture.generation();
        fixture.register_app(&old_generation);
        let captured = fixture
            .holder
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .request_context_for_account(&fixture.account)
            .unwrap()
            .unwrap();
        assert_eq!(captured.provider_generation, old_generation);
        fixture.restart_same_account();
        let rejected = captured.execute_with_generation(
            BUILTIN_SYNC_APP_ID.into(),
            sync_test_resource("captured-before-restart"),
        );
        assert!(matches!(rejected, Err(message) if message.contains("provider stopped")));
        assert!(fixture.resources().is_empty());
        let current_generation = fixture.generation();
        let accepted = fixture.request(sync_test_resource("current"), &current_generation);
        assert!(matches!(accepted.response, Response::Resource(_)));
        assert_eq!(fixture.resources(), vec!["current".to_owned()]);
        fixture.shutdown();
    }

    #[test]
    fn owner_aware_mobile_request_preserves_caller_namespace_and_rejects_invalid_generation() {
        let fixture = SyncOwnerFixture::new();
        let caller_app = "standalone.owner.fixture";
        let generation = fixture.generation();
        let registered = mobile_request_for_owner_with_generation(
            &fixture.holder,
            caller_app.into(),
            Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                display_name: "Standalone owner fixture".into(),
                protocols: Vec::new(),
            }),
            &fixture.account,
            &generation,
        )
        .unwrap();
        assert!(matches!(registered.response, Response::App(record) if record.id == caller_app));
        let created = mobile_request_for_owner_with_generation(
            &fixture.holder,
            caller_app.into(),
            sync_test_resource("preserved"),
            &fixture.account,
            &generation,
        )
        .unwrap();
        assert!(
            matches!(created.response, Response::Resource(record) if record.key.app_id == caller_app && record.key.resource_id == "preserved")
        );
        let foreign = if generation == "00".repeat(32) {
            "11".repeat(32)
        } else {
            "00".repeat(32)
        };
        for invalid in ["", " ", "not-a-generation", foreign.as_str()] {
            let rejected = mobile_request_for_owner_with_generation(
                &fixture.holder,
                caller_app.into(),
                sync_test_resource("must-not-be-created"),
                &fixture.account,
                invalid,
            )
            .unwrap();
            assert_sync_owner_rejection(rejected, "provider_changed");
            assert_eq!(
                fixture.resources_for_app(caller_app),
                vec!["preserved".to_owned()]
            );
            assert!(fixture.resources().is_empty());
        }
        fixture.shutdown();
    }

    #[test]
    fn owner_aware_mobile_request_remains_opt_in_for_legacy_account_clients() {
        let fixture = SyncOwnerFixture::new();
        let caller_app = "legacy.owner.fixture";
        let old_generation = fixture.generation();
        let registered = mobile_request_for_account_with_generation(
            &fixture.holder,
            caller_app.into(),
            Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                display_name: "Legacy owner fixture".into(),
                protocols: Vec::new(),
            }),
            &fixture.account,
        )
        .unwrap();
        assert!(matches!(registered.response, Response::App(record) if record.id == caller_app));
        let created = mobile_request_for_account_with_generation(
            &fixture.holder,
            caller_app.into(),
            sync_test_resource("preserved"),
            &fixture.account,
        )
        .unwrap();
        assert!(matches!(created.response, Response::Resource(_)));
        fixture.restart_same_account();
        let rejected = mobile_request_for_owner_with_generation(
            &fixture.holder,
            caller_app.into(),
            sync_test_resource("stale-owner-must-not-fall-back"),
            &fixture.account,
            &old_generation,
        )
        .unwrap();
        assert_sync_owner_rejection(rejected, "provider_changed");
        assert_eq!(
            fixture.resources_for_app(caller_app),
            vec!["preserved".to_owned()]
        );
        // The old account-only entry point is deliberately unchanged. Its
        // successful current request does not rescue or replay the rejected one.
        let legacy = mobile_request_for_account_with_generation(
            &fixture.holder,
            caller_app.into(),
            sync_test_resource("legacy-current"),
            &fixture.account,
        )
        .unwrap();
        assert!(matches!(legacy.response, Response::Resource(_)));
        let current_generation = legacy.provider_generation.unwrap();
        assert_ne!(current_generation, old_generation);
        let current = mobile_request_for_owner_with_generation(
            &fixture.holder,
            caller_app.into(),
            sync_test_resource("owner-current"),
            &fixture.account,
            &current_generation,
        )
        .unwrap();
        assert!(
            matches!(current.response, Response::Resource(record) if record.key.app_id == caller_app)
        );
        assert_eq!(
            fixture.resources_for_app(caller_app),
            vec![
                "legacy-current".to_owned(),
                "owner-current".to_owned(),
                "preserved".to_owned(),
            ]
        );
        assert!(fixture.resources().is_empty());
        fixture.shutdown();
    }

    #[test]
    fn mobile_join_rejects_invalid_invites_before_mutation() {
        for (payload, expected) in [
            ("qa", "enter a Centeral pairing code or invite JSON"),
            ("  ", "pairing code or invite is required"),
            (
                "centeral://device/qa",
                "enter a Centeral pairing code or invite JSON",
            ),
            (
                r#"{"type":"other","code":"CNT-AAAA-BBBB-CCCC-DDDD-EEEE"}"#,
                "this is not a Centeral device invite",
            ),
            (
                r#"{"type":"centeral_device_invite"}"#,
                "invite is missing its code",
            ),
            (
                r#"{"code":"CNT-AAAA-BBBB-CCCC-DDDD-EEEE","expires_at":0}"#,
                "device invite has expired",
            ),
        ] {
            let mut mutation_entered = false;
            let result = with_validated_pairing_invite(payload.to_owned(), |_| {
                mutation_entered = true;
                Ok(())
            });
            assert_eq!(result.unwrap_err(), expected);
            assert!(
                !mutation_entered,
                "invalid invite entered enrollment: {payload}"
            );
        }
    }

    #[test]
    fn mobile_join_preserves_valid_payload_and_continuation_result() {
        for payload in [
            "CNT-AAAA-BBBB-CCCC-DDDD-EEEE",
            "  CNT-AAAA-BBBB-CCCC-DDDD-EEEE  ",
            "centeral://device/CNT-AAAA-BBBB-CCCC-DDDD-EEEE",
            r#"{"type":"centeral_device_invite","code":"CNT-AAAA-BBBB-CCCC-DDDD-EEEE"}"#,
        ] {
            let mut calls = 0;
            let result = with_validated_pairing_invite(payload.to_owned(), |received| {
                calls += 1;
                assert_eq!(received, payload);
                Ok("recovered approved enrollment")
            });
            assert_eq!(result.unwrap(), "recovered approved enrollment");
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn mobile_join_preserves_valid_continuation_failure() {
        let mut calls = 0;
        let result =
            with_validated_pairing_invite("CNT-AAAA-BBBB-CCCC-DDDD-EEEE".to_owned(), |_| {
                calls += 1;
                Err::<(), String>("pending enrollment could not be recovered".to_owned())
            });
        assert_eq!(
            result.unwrap_err(),
            "pending enrollment could not be recovered"
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn account_bound_mobile_requests_validate_owner_before_mutation() {
        let temp = TestDir::new();
        let holder = Mutex::new(Some(local_mobile(temp.path())));
        let account = hex::encode(LOCAL_TEST_PUBLIC_KEY);
        let other_account = hex::encode([44; 32]);
        let app = "scoped.account";
        let registration = || {
            Request::RegisterResource(centeral_sdk::protocol::ResourceRegistration {
                id: "owned-notes".into(),
                display_name: "Owned notes".into(),
                kind: centeral_sdk::protocol::ResourceKind::KeyValue,
                metadata: Default::default(),
            })
        };
        for invalid in ["", "not-an-account"] {
            let rejected =
                mobile_request_for_account(&holder, app.into(), registration(), invalid).unwrap();
            assert!(
                matches!(rejected, Response::Error { ref code, .. } if code == "invalid_expected_account")
            );
        }
        let rejected =
            mobile_request_for_account(&holder, app.into(), registration(), &other_account)
                .unwrap();
        let rejection_json: serde_json::Value =
            serde_json::from_str(&response_json(&rejected).unwrap()).unwrap();
        assert_eq!(rejection_json["result"], "error");
        assert_eq!(rejection_json["data"]["code"], "account_changed");
        assert!(
            matches!(mobile_request(&holder, app.into(), Request::ListResources).unwrap(), Response::Resources(resources) if resources.is_empty())
        );
        // Legacy callers remain unscoped; the new method must never silently fall back here.
        assert_eq!(
            mobile_request(&holder, app.into(), Request::Ping).unwrap(),
            Response::Pong
        );
        let registered = mobile_request_for_account(
            &holder,
            app.into(),
            Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                display_name: "Scoped account test".into(),
                protocols: Vec::new(),
            }),
            &account,
        )
        .unwrap();
        assert!(matches!(registered, Response::App(record) if record.id == app));
        let created = mobile_request_for_account(
            &holder,
            app.into(),
            registration(),
            &account.to_ascii_uppercase(),
        )
        .unwrap();
        assert!(
            matches!(created, Response::Resource(record) if record.key.app_id == app && record.key.resource_id == "owned-notes")
        );
        let listed =
            mobile_request_for_account(&holder, app.into(), Request::ListResources, &account)
                .unwrap();
        holder
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .stop_provider()
            .unwrap();
        assert!(
            matches!(listed, Response::Resources(resources) if resources.len() == 1 && resources[0].key.resource_id == "owned-notes")
        );
    }

    #[test]
    fn account_bound_mobile_context_rejects_turnover_before_dispatch() {
        let temp = TestDir::new();
        let holder = Mutex::new(Some(local_mobile(temp.path())));
        let account_a = hex::encode(LOCAL_TEST_PUBLIC_KEY);
        let account_b = hex::encode([44; 32]);
        let app = "turnover.account";
        let registration = |id: &str| {
            Request::RegisterResource(centeral_sdk::protocol::ResourceRegistration {
                id: id.into(),
                display_name: "Turnover notes".into(),
                kind: centeral_sdk::protocol::ResourceKind::KeyValue,
                metadata: Default::default(),
            })
        };
        // Pause exactly after A's admission/context capture, without starting its request.
        let stale_context = {
            let mut guard = holder.lock().unwrap();
            let mobile = guard.as_mut().unwrap();
            let context = mobile
                .request_context_for_account(&account_a)
                .unwrap()
                .unwrap();
            mobile.stop_provider().unwrap();
            assert!(mobile.provider_account.is_none());
            assert!(!mobile.endpoint_path.exists());
            // Start a private local B provider at the same endpoint path. No global
            // account profile, pairing, device seed, or network swarm is involved.
            let replacement = mobile
                .runtime
                .block_on(centeral::service::start_with_identity_at(
                    temp.path().join("account-b-data"),
                    None,
                    Some(account_b.clone()),
                    &mobile.endpoint_path,
                ))
                .unwrap();
            mobile.provider = Some(replacement);
            mobile.provider_account = Some(account_b.clone());
            mobile.request_shutdown = Some(watch::channel(false).0);
            context
        };
        let identity = mobile_request(&holder, app.into(), Request::GetIdentity).unwrap();
        assert!(
            matches!(identity, Response::Identity { public_key, .. } if public_key == account_b)
        );
        let rejected = mobile_request_for_account(
            &holder,
            app.into(),
            registration("new-request-for-a"),
            &account_a,
        )
        .unwrap();
        assert!(matches!(rejected, Response::Error { ref code, .. } if code == "account_changed"));
        // Captured A credentials/generation cannot be retargeted to the replacement B endpoint.
        let stale = stale_context.execute(app.into(), registration("captured-under-a"));
        assert!(stale.unwrap_err().contains("provider stopped"));
        let before =
            mobile_request_for_account(&holder, app.into(), Request::ListResources, &account_b)
                .unwrap();
        assert!(matches!(before, Response::Resources(resources) if resources.is_empty()));
        let created = mobile_request_for_account(
            &holder,
            app.into(),
            registration("accepted-under-b"),
            &account_b,
        )
        .unwrap();
        let after =
            mobile_request_for_account(&holder, app.into(), Request::ListResources, &account_b)
                .unwrap();
        holder
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .stop_provider()
            .unwrap();
        assert!(
            matches!(created, Response::Resource(record) if record.key.resource_id == "accepted-under-b")
        );
        assert!(
            matches!(after, Response::Resources(resources) if resources.len() == 1 && resources[0].key.resource_id == "accepted-under-b")
        );
    }

    #[test]
    fn mobile_forward_rejections_keep_codes_and_owner_isolation() {
        let temp = TestDir::new();
        let holder = Mutex::new(Some(local_mobile(temp.path())));
        let owner = "forward.owner";
        let devices = mobile_request(&holder, owner.into(), Request::ListDevices).unwrap();
        let Response::Devices(devices) = devices else {
            panic!("expected local devices");
        };
        let current = devices.into_iter().find(|device| device.current).unwrap();
        let forward = mobile_request(
            &holder,
            owner.into(),
            Request::OpenLocalTcpForward {
                target: centeral_sdk::protocol::Target::device(current.id),
                tunnel_id: "dev-shell".into(),
                require_stream_control: false,
            },
        )
        .unwrap();
        let Response::LocalForward(forward) = forward else {
            panic!("expected local forward");
        };
        let denied = mobile_request(
            &holder,
            "forward.other".into(),
            Request::CloseLocalForward {
                forward_id: forward.id.clone(),
            },
        )
        .unwrap();
        let denied_json: serde_json::Value =
            serde_json::from_str(&response_json(&denied).unwrap()).unwrap();
        assert_eq!(denied_json["result"], "error");
        assert_eq!(denied_json["data"]["code"], "permission_denied");
        assert_eq!(
            mobile_request(
                &holder,
                owner.into(),
                Request::CloseLocalForward {
                    forward_id: forward.id.clone(),
                },
            )
            .unwrap(),
            Response::Applied
        );
        let already_closed = mobile_request(
            &holder,
            owner.into(),
            Request::CloseLocalForward {
                forward_id: forward.id,
            },
        )
        .unwrap();
        let closed_json: serde_json::Value =
            serde_json::from_str(&response_json(&already_closed).unwrap()).unwrap();
        assert_eq!(closed_json["result"], "error");
        assert_eq!(closed_json["data"]["code"], "not_found");
        assert_eq!(
            closed_json["data"]["message"],
            "local forward does not exist"
        );
    }

    #[test]
    fn event_wait_does_not_block_mobile_mutations() {
        use centeral_sdk::protocol::{Event, EventRecord, ResourceKey, ResourceRecord};
        use std::sync::mpsc::{self, TryRecvError};
        use std::time::Instant;

        struct GatedEvents {
            entered: mpsc::Sender<()>,
            release: watch::Receiver<bool>,
            resource: Mutex<Option<ResourceRecord>>,
        }

        impl centeral_sdk::Handler for GatedEvents {
            async fn handle(&self, app_id: &str, request: Request) -> Response {
                match request {
                    Request::WaitEvents { .. } => {
                        let mut release = self.release.clone();
                        let _ = self.entered.send(());
                        while !*release.borrow_and_update() {
                            if release.changed().await.is_err() {
                                break;
                            }
                        }
                        let resource = self.resource.lock().unwrap().clone();
                        Response::Events(
                            resource
                                .into_iter()
                                .map(|resource| EventRecord {
                                    sequence: 1,
                                    created_at: 0,
                                    event: Event::ResourceChanged(resource),
                                })
                                .collect(),
                        )
                    }
                    Request::RegisterResource(registration) => {
                        let resource = ResourceRecord {
                            key: ResourceKey {
                                app_id: app_id.into(),
                                resource_id: registration.id,
                            },
                            display_name: registration.display_name,
                            kind: registration.kind,
                            public_key: hex::encode(LOCAL_TEST_PUBLIC_KEY),
                            metadata: registration.metadata,
                        };
                        *self.resource.lock().unwrap() = Some(resource.clone());
                        Response::Resource(resource)
                    }
                    Request::Ping => Response::Pong,
                    _ => Response::Error {
                        code: "unexpected_test_request".into(),
                        message: "request is outside this bridge lock test".into(),
                    },
                }
            }
        }

        fn join_before(thread: std::thread::JoinHandle<()>, deadline: Instant) -> bool {
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            thread.is_finished() && thread.join().is_ok()
        }

        let temp = TestDir::new();
        let mut mobile = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        let runtime = mobile.runtime.clone();
        let (shutdown, _) = watch::channel(false);
        mobile.request_shutdown = Some(shutdown.clone());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release, released) = watch::channel(false);
        let server = runtime
            .block_on(centeral_sdk::Server::bind(
                &mobile.endpoint_path,
                GatedEvents {
                    entered: entered_tx,
                    release: released,
                    resource: Mutex::new(None),
                },
            ))
            .unwrap();
        let endpoint_path = mobile.endpoint_path.clone();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut server = runtime.spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let holder = Arc::new(Mutex::new(Some(mobile)));
        let waiting_holder = holder.clone();
        let (wait_tx, wait_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let response = mobile_request(
                &waiting_holder,
                "events.test".into(),
                Request::WaitEvents {
                    after_sequence: 0,
                    limit: 10,
                    timeout_ms: 30_000,
                },
            );
            let _ = wait_tx.send(response);
        });
        // Server-side entry proves the real authenticated mobile_request is in
        // flight. The event response stays gated throughout the mutation.
        let entered = entered_rx.recv_timeout(Duration::from_secs(2));
        let (mutation_tx, mutation_rx) = mpsc::channel();
        let mutation = entered.as_ref().ok().map(|_| {
            let mutation_holder = holder.clone();
            std::thread::spawn(move || {
                let response = mobile_request(
                    &mutation_holder,
                    "events.test".into(),
                    Request::RegisterResource(centeral_sdk::protocol::ResourceRegistration {
                        id: "notes".into(),
                        display_name: "Notes".into(),
                        kind: centeral_sdk::protocol::ResourceKind::KeyValue,
                        metadata: Default::default(),
                    }),
                );
                let _ = mutation_tx.send(response);
            })
        });
        let mutated = mutation_rx.recv_timeout(Duration::from_secs(2));
        let waiting = wait_rx.try_recv();
        let waiter_blocked = matches!(&waiting, Err(TryRecvError::Empty));
        release.send_replace(true);
        let events = match waiting {
            Err(TryRecvError::Empty) => wait_rx.recv_timeout(Duration::from_secs(2)),
            Ok(response) => Ok(response),
            Err(TryRecvError::Disconnected) => Err(mpsc::RecvTimeoutError::Disconnected),
        };
        // A regression may retain MOBILE while waiting. Release/cancel through
        // independently owned senders before any join; never lock MOBILE here.
        shutdown.send_replace(true);
        let _ = stop.send(());
        let server_result = runtime.block_on(async {
            match tokio::time::timeout(Duration::from_secs(2), &mut server).await {
                Ok(result) => Some(result),
                Err(_) => {
                    server.abort();
                    tokio::time::timeout(Duration::from_secs(2), &mut server)
                        .await
                        .ok()
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let waiter_joined = join_before(waiter, deadline);
        let mutation_joined = mutation.map(|thread| join_before(thread, deadline));

        // Check only after releasing every gate and observing owned cleanup.
        assert!(waiter_joined, "event request thread did not join");
        assert_eq!(mutation_joined, Some(true), "mutation thread did not join");
        assert!(
            matches!(server_result, Some(Ok(Ok(())))),
            "IPC server did not shut down cleanly: {server_result:?}"
        );
        assert!(!endpoint_path.exists(), "IPC server retained its endpoint");
        assert!(
            entered.is_ok(),
            "authenticated event handler did not start: {entered:?}"
        );
        assert!(waiter_blocked, "event request escaped its closed gate");
        assert!(
            matches!(&mutated, Ok(Ok(Response::Resource(resource)))
            if resource.key.app_id == "events.test" && resource.key.resource_id == "notes"),
            "mutation did not finish while the event request remained blocked: {mutated:?}"
        );
        assert!(
            matches!(&events, Ok(Ok(Response::Events(events)))
            if events.iter().any(|record| matches!(&record.event,
                Event::ResourceChanged(resource) if resource.key.resource_id == "notes"))),
            "released event request did not return the fixture mutation: {events:?}"
        );
    }

    #[test]
    fn runtime_teardown_cancels_pending_mobile_request() {
        let temp = TestDir::new();
        let mut mobile = local_mobile(temp.path());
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
    fn explicit_stop_joins_provider_before_rebinding_with_old_clone_alive() {
        let temp = TestDir::new();
        let mut mobile = local_mobile(temp.path());
        let old_provider = mobile.provider.as_ref().unwrap().clone();
        let stale_request = mobile.request_context().unwrap();
        mobile.stop_provider().unwrap();
        assert!(mobile.provider.is_none());
        assert!(
            !mobile.endpoint_path.exists(),
            "explicit stop did not remove old endpoint"
        );
        assert!(
            stale_request
                .execute("stale.stop".into(), Request::Ping)
                .unwrap_err()
                .contains("provider stopped")
        );

        let replacement = mobile
            .runtime
            .block_on(centeral::service::start_with_identity_at(
                temp.path().join("replacement-data"),
                None,
                Some(hex::encode([44; 32])),
                &mobile.endpoint_path,
            ))
            .unwrap();
        drop(old_provider);
        let actual = mobile.runtime.block_on(async {
            let client =
                centeral_sdk::Client::connect_to("replacement.stop", &mobile.endpoint_path)
                    .await
                    .unwrap();
            client.identity().await.unwrap().0
        });
        assert_eq!(actual, hex::encode([44; 32]));
        mobile.runtime.block_on(replacement.shutdown());
        assert!(!mobile.endpoint_path.exists());
    }

    #[test]
    fn mobile_drop_from_entered_executor_uses_nonblocking_fallback() {
        let temp = TestDir::new();
        let mobile = local_mobile(temp.path());
        let runtime = mobile.runtime.clone();
        let endpoint = mobile.endpoint_path.clone();
        runtime.block_on(async move {
            drop(mobile);
            tokio::time::timeout(Duration::from_secs(2), async {
                while endpoint.exists() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("drop fallback did not stop the provider");
        });
    }

    #[test]
    fn stopped_generation_cannot_read_replaced_endpoint() {
        let temp = TestDir::new();
        let mut mobile = local_mobile(temp.path());
        let context = mobile.request_context().unwrap();
        mobile.stop_provider().unwrap();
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
        let mut mobile = local_mobile(temp.path());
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
    fn mobile_generation_changes_on_same_account_restart_without_exposing_credentials() {
        let temp = TestDir::new();
        let holder = Mutex::new(Some(local_mobile(temp.path())));
        let account = hex::encode(LOCAL_TEST_PUBLIC_KEY);
        let first =
            mobile_request_with_generation(&holder, "generation.test".into(), Request::GetIdentity)
                .unwrap();
        let first_json = first.json().unwrap();
        let first_value: serde_json::Value = serde_json::from_str(&first_json).unwrap();
        let generation = first_value["provider_generation"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(generation.len(), 64);
        assert!(
            generation
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        let token = {
            let guard = holder.lock().unwrap();
            read_mobile_endpoint(&guard.as_ref().unwrap().endpoint_path)
                .unwrap()
                .token
        };
        assert!(generation != token);
        assert!(!first_json.contains(&token));
        let same = mobile_request_for_account_with_generation(
            &holder,
            "generation.test".into(),
            Request::ListDevices,
            &account,
        )
        .unwrap();
        assert_eq!(
            same.provider_generation.as_deref(),
            Some(generation.as_str())
        );
        let stale = {
            let mut guard = holder.lock().unwrap();
            let mobile = guard.as_mut().unwrap();
            mobile.resource_epoch_live=Some(Arc::new(resource_epoch::ResourceEpochLease::new()));
            let stale = mobile.request_context().unwrap();
            assert!(stale.resource_epoch_is_live());
            mobile.stop_provider().unwrap();
            assert!(!stale.resource_epoch_is_live());
            mobile.provider = Some(
                mobile
                    .runtime
                    .block_on(centeral::service::start_with_identity_at(
                        temp.path().join("data"),
                        None,
                        Some(account.clone()),
                        &mobile.endpoint_path,
                    ))
                    .unwrap(),
            );
            mobile.provider_account = Some(account.clone());
            mobile.request_shutdown = Some(watch::channel(false).0);
            mobile.resource_epoch_live=Some(Arc::new(resource_epoch::ResourceEpochLease::new()));
            assert!(mobile.request_context().unwrap().resource_epoch_is_live());
            assert!(!stale.resource_epoch_is_live());
            stale
        };
        assert!(
            stale
                .execute_with_generation("generation.test".into(), Request::Ping)
                .is_err()
        );
        let replacement =
            mobile_request_with_generation(&holder, "generation.test".into(), Request::GetIdentity)
                .unwrap();
        assert!(
            matches!(&replacement.response, Response::Identity { public_key, .. } if public_key == &account)
        );
        assert_ne!(replacement.provider_generation, first.provider_generation);
        let repeated = mobile_request_for_account_with_generation(
            &holder,
            "generation.test".into(),
            Request::ListDevices,
            &account,
        )
        .unwrap();
        assert_eq!(
            repeated.provider_generation,
            replacement.provider_generation
        );
        for expected in ["invalid".to_owned(), hex::encode([44; 32])] {
            let rejected = mobile_request_for_account_with_generation(
                &holder,
                "generation.test".into(),
                Request::Ping,
                &expected,
            )
            .unwrap();
            assert!(matches!(&rejected.response, Response::Error { .. }));
            assert!(rejected.provider_generation.is_none());
            let value: serde_json::Value = serde_json::from_str(&rejected.json().unwrap()).unwrap();
            assert!(value.get("provider_generation").is_none());
        }
        let rejected = mobile_request_with_generation(
            &holder,
            "generation.test".into(),
            Request::CloseLocalForward {
                forward_id: "missing-generation-forward".into(),
            },
        )
        .unwrap();
        assert!(matches!(&rejected.response, Response::Error { .. }));
        assert!(rejected.provider_generation.is_none());
        assert!(!rejected.json().unwrap().contains("provider_generation"));
        holder
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .stop_provider()
            .unwrap();
    }

    #[test]
    fn mobile_generation_response_stays_bound_to_its_captured_authenticated_endpoint() {
        let temp = TestDir::new();
        let mut mobile = local_mobile(temp.path());
        mobile.resource_epoch_live=Some(Arc::new(resource_epoch::ResourceEpochLease::new()));
        let captured = mobile.request_context().unwrap();
        assert!(captured.resource_epoch_is_live());
        let original_generation = captured.provider_generation.clone();
        let replacement_path = temp.path().join("replacement-generation.json");
        let replacement = mobile
            .runtime
            .block_on(centeral::service::start_with_identity_at(
                temp.path().join("replacement-generation-data"),
                None,
                Some(hex::encode([44; 32])),
                &replacement_path,
            ))
            .unwrap();
        std::fs::copy(&replacement_path, &mobile.endpoint_path).unwrap();
        // Update the current cache to B before the already-admitted A request finishes.
        let replacement_context=mobile.request_context().unwrap();
        assert!(!captured.resource_epoch_is_live());
        assert!(!replacement_context.resource_epoch_is_live());
        assert!(!mobile.request_context().unwrap().resource_epoch_is_live());
        // Existing generic admitted request behavior is intentionally unchanged;
        // neither old nor replacement may mint a new typed lease.
        let current = replacement_context
            .execute_with_generation("generation.test".into(), Request::GetIdentity)
            .unwrap();
        assert!(
            matches!(&current.response, Response::Identity { public_key, .. } if public_key == &hex::encode([44; 32]))
        );
        let admitted = captured
            .execute_with_generation("generation.test".into(), Request::GetIdentity)
            .unwrap();
        assert!(
            matches!(&admitted.response, Response::Identity { public_key, .. } if public_key == &hex::encode(LOCAL_TEST_PUBLIC_KEY))
        );
        assert_eq!(
            admitted.provider_generation.as_deref(),
            Some(original_generation.as_str())
        );
        assert_ne!(admitted.provider_generation, current.provider_generation);
        let value: serde_json::Value = serde_json::from_str(&admitted.json().unwrap()).unwrap();
        assert_eq!(value["provider_generation"], original_generation);
        mobile.runtime.block_on(replacement.shutdown());
        mobile.stop_provider().unwrap();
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
    fn approved_enrollment_uses_android_identity_and_registry_locations() {
        let temp = TestDir::new();
        let mut runtime = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        let previous_seed = [7; 32];
        write_secret_seed(&runtime.device_seed_path(), previous_seed).unwrap();
        let enrollment_guard =
            centeral::account::lock_enrollment(&runtime.account_store()).unwrap();
        let account_seed = [9; 32];
        let device_seed = [11; 32];
        let remote = centeral_sdk::protocol::DeviceRecord {
            id: hex::encode(peeroxide::KeyPair::from_seed([13; 32]).public_key),
            name: "Approved peer".into(),
            platform: "linux".into(),
            added_at: 10,
            last_seen_at: 20,
            current: false,
            revoked: false,
        };
        let identity = runtime
            .save_approved_enrollment_locked(
                &enrollment_guard,
                centeral::account::ApprovedEnrollment {
                    account_seed,
                    device_seed,
                    expected_previous_device_seed: Some(previous_seed),
                    device_name: "Android enrollment".into(),
                    platform: "android".into(),
                    devices: vec![remote.clone()],
                },
            )
            .unwrap();
        assert_eq!(
            identity.public_key(),
            peeroxide::KeyPair::from_seed(account_seed).public_key
        );
        assert_eq!(
            runtime.account_store().load().unwrap().public_key(),
            identity.public_key()
        );
        assert_eq!(
            read_secret_seed(&runtime.device_seed_path(), "device transport seed").unwrap(),
            device_seed
        );
        let snapshot = centeral::service::load_ui_snapshot_with_seed(
            &temp
                .path()
                .join("data")
                .join("accounts")
                .join(identity.public_key_hex()),
            &account_seed,
        )
        .unwrap();
        assert!(snapshot.devices.contains(&remote));
        let current = snapshot
            .devices
            .iter()
            .find(|device| device.current)
            .unwrap();
        assert_eq!(
            current.id,
            hex::encode(peeroxide::KeyPair::from_seed(device_seed).public_key)
        );
        assert_eq!(current.name, "Android enrollment");
        assert_eq!(current.platform, "android");
        assert!(
            !runtime
                .account_store()
                .path()
                .with_extension("pairing-pending.json")
                .exists()
        );
        assert!(
            runtime
                .recover_pending_enrollment_locked(&enrollment_guard)
                .unwrap()
                .is_none()
        );

        let reopened = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        assert_eq!(
            reopened.identity_json().unwrap(),
            runtime.identity_json().unwrap()
        );
        assert_eq!(
            reopened.snapshot_json().unwrap(),
            runtime.snapshot_json().unwrap()
        );
    }

    #[test]
    fn approved_enrollment_preserves_an_unexpected_android_device_seed() {
        let temp = TestDir::new();
        let runtime = MobileRuntime::new(temp.path().to_path_buf()).unwrap();
        write_secret_seed(&runtime.device_seed_path(), [8; 32]).unwrap();
        let before = std::fs::read(runtime.device_seed_path()).unwrap();
        let enrollment_guard =
            centeral::account::lock_enrollment(&runtime.account_store()).unwrap();

        assert!(
            runtime
                .save_approved_enrollment_locked(
                    &enrollment_guard,
                    centeral::account::ApprovedEnrollment {
                        account_seed: [9; 32],
                        device_seed: [11; 32],
                        expected_previous_device_seed: Some([7; 32]),
                        device_name: "Android enrollment".into(),
                        platform: "android".into(),
                        devices: Vec::new(),
                    }
                )
                .is_err()
        );
        assert_eq!(std::fs::read(runtime.device_seed_path()).unwrap(), before);
        assert!(matches!(
            runtime.account_store().load(),
            Err(centeral_core::Error::AccountMissing(_))
        ));
        assert!(
            !runtime
                .account_store()
                .path()
                .with_extension("pairing-pending.json")
                .exists()
        );
    }
}
