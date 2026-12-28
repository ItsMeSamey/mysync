//! Private retained Android upload-only platform owner and one-use target review.
//! No SDK IPC, grant constructor, generic resource permission or read export.
use super::android_upload_stop_slots::{AndroidUploadStopHandle, StopSlot};
use super::{
    CenteralService, RetirementStatus, ServiceRuntime, ServiceState, decode_public_key,
    folder_upload_android_root::OriginalMobileJournalRoot,
};
use centeral_sdk::live_folder_upload::UploadProfile;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_TARGETS: usize = 256;
const TARGET_LIFETIME: Duration = Duration::from_secs(120);
type Result<T> = std::result::Result<T, String>;
fn refused() -> String {
    "Original Android upload review unavailable".into()
}
fn hex64(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Trusted in-process Android bridge supplies actual original FGS and package
/// observation, never a Binder caller DTO. Core derives native service instance
/// and local device from its own retained provider/state.
#[derive(PartialEq, Eq)]
pub(super) struct ActualPlatformOwner {
    pub(super) native_instance: String,
    pub(super) android_generation: String,
    pub(super) account_generation: u64,
    pub(super) fgs_nonce: String,
    pub(super) local_account: String,
    pub(super) local_device: String,
    pub(super) myfm_uid: u32,
    pub(super) myfm_install_epoch: String,
}

/// One owned review target. No Clone/serialization or raw DTO constructor;
/// only consumption of native issued token on exact original owner can obtain.
pub(super) struct ConsumedTarget {
    pub(super) peer: [u8; 32],
    pub(super) peer_generation: u64,
    pub(super) peer_added_at: u64,
    pub(super) pairing_epoch: String,
    pub(super) draft: String,
    pub(super) profile: UploadProfile,
    pub(super) owner: std::sync::Arc<ActualPlatformOwner>,
    runtime: std::sync::Weak<crate::service::runtime_retirement::Retirement>,
    admission: std::sync::Arc<OwnerAdmission>,
    roster_digest: [u8; 32],
}
impl ConsumedTarget {
    /// State/registry callers hold this exact original FGS gate through a
    /// durable native publication or accepted peer commit. No state lock
    /// acquisition here and never an external Binder call under the guard.
    pub(super) fn admission_gate(&self) -> std::sync::Arc<Mutex<()>> {
        // Private native callers lock this exact Arc before moving the owner
        // receipt, then recheck receipt.current under actual ServiceState.
        self.admission.gate.clone()
    }
    pub(super) fn admission_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        let guard = self.admission.gate.lock().map_err(|_| refused())?;
        if self.admission.slot.is_stopped()
            || self.admission.retired.load(Ordering::Acquire)
            || self
                .runtime
                .upgrade()
                .is_none_or(|runtime| runtime.status() != RetirementStatus::Active)
        {
            return Err(refused());
        }
        Ok(guard)
    }
    pub(super) fn owner_current(&self, service: &CenteralService, state: &ServiceState) -> bool {
        !self.admission.slot.is_stopped()
            && !self.admission.retired.load(Ordering::Acquire)
            && self
                .runtime
                .upgrade()
                .is_some_and(|runtime| runtime.status() == RetirementStatus::Active)
            && self.owner.native_instance == service.persistent_forward_instance
            && self.owner.local_account == state.local_public_key
            && self.owner.local_device == state.current_device_id
    }
    pub(super) fn selected_peer_current(&self, state: &ServiceState) -> bool {
        self.pairing_epoch == state.pairing_owner_generation
            && state.devices.iter().any(|d| {
                d.id == hex::encode(self.peer)
                    && !d.current
                    && !d.revoked
                    && d.added_at == self.peer_added_at
            })
    }
    pub(super) fn current(&self, service: &CenteralService, state: &ServiceState) -> bool {
        self.owner_current(service, state)
            && self.selected_peer_current(state)
            && digest_roster(state).is_ok_and(|actual| actual == self.roster_digest)
            && service.own_device_route(state, self.peer).is_some_and(|r| {
                r.account == self.owner.local_account && r.generation == self.peer_generation
            })
    }
}
struct Target {
    peer: [u8; 32],
    generation: u64,
    peer_added_at: u64,
    pairing_epoch: String,
    roster_digest: [u8; 32],
    expires: Instant,
}
#[derive(Serialize)]
pub struct AndroidUploadReviewTarget {
    account: String,
    device: String,
    label: String,
    review_token: String,
}
/// Per actual native provider, no duplicate platform owner or implicit
/// replacement. Retired markers stay bounded until actual terminal owner debt
/// settlement; an old FGS nonce/epoch can never reopen.
struct OwnerAdmission {
    slot: StopSlot,
    retired: AtomicBool,
    gate: std::sync::Arc<Mutex<()>>,
}
impl OwnerAdmission {
    fn close_with(&self, clear_owned_targets: impl FnOnce()) {
        self.slot.request_stop();
        let gate = self
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.retired.store(true, Ordering::Release);
        clear_owned_targets();
        drop(gate);
        self.slot.release_after_close();
    }
}

/// Per provider one actual current FGS attempt, monotonic nonwrapping serial.
/// The private Android native factory allocates this serial once per retained
/// original attempt and returns the same receipt on duplicate observation;
/// the core never accepts a second constructor for an old/same serial.
#[derive(Default)]
pub(super) struct PlatformOwnerRegistry {
    last_serial: u64,
    current: Option<([u8; 32], std::sync::Arc<OwnerAdmission>)>,
}
impl PlatformOwnerRegistry {
    fn reserve(
        &mut self,
        owner: &ActualPlatformOwner,
        serial: u64,
    ) -> Result<std::sync::Arc<OwnerAdmission>> {
        let raw = serde_json::to_vec(&(
            &owner.native_instance,
            &owner.android_generation,
            owner.account_generation,
            &owner.fgs_nonce,
            &owner.local_account,
            &owner.local_device,
            owner.myfm_uid,
            &owner.myfm_install_epoch,
        ))
        .map_err(|_| refused())?;
        let key = Sha256::digest(raw).into();
        if serial == 0
            || serial <= self.last_serial
            || self.current.as_ref().is_some_and(|(previous, admission)| {
                previous == &key || !admission.retired.load(Ordering::Acquire)
            })
        {
            return Err(refused());
        }
        let slot = StopSlot::allocate().ok_or_else(refused)?;
        let admission = std::sync::Arc::new(OwnerAdmission {
            slot,
            retired: AtomicBool::new(false),
            gate: std::sync::Arc::new(Mutex::new(())),
        });
        self.last_serial = serial;
        self.current = Some((key, admission.clone()));
        Ok(admission)
    }
}

pub struct AndroidUploadPlatformReview {
    owner_attempt_serial: u64,
    runtime: ServiceRuntime,
    service: CenteralService,
    owner: std::sync::Arc<ActualPlatformOwner>,
    original_root: OriginalMobileJournalRoot,
    targets: Mutex<BTreeMap<String, Target>>,
    retired: std::sync::Arc<OwnerAdmission>,
}

fn digest_roster(state: &ServiceState) -> Result<[u8; 32]> {
    // Last-seen and heartbeat timestamps are not review authority. Exact
    // linked identities, reviewed names/platform and revocation/selection are.
    if state.devices.len() > MAX_TARGETS + 1 {
        return Err(refused());
    }
    let mut identities = state
        .devices
        .iter()
        .map(|d| {
            (
                &d.id,
                &d.name,
                &d.platform,
                d.added_at,
                d.current,
                d.revoked,
            )
        })
        .collect::<Vec<_>>();
    identities.sort_unstable();
    let raw = serde_json::to_vec(&identities).map_err(|_| refused())?;
    Ok(Sha256::digest(raw).into())
}

impl ServiceRuntime {
    /// Only private first-party native Android bridge should call this, after
    /// actual unlocked CE Context and signed unique MyFM package observation.
    /// files_dir comes from its retained MobileRuntime, not a JNI argument.
    /// This establishes platform review ownership only, never a grant.
    pub async fn android_upload_platform_review(
        &self,
        account: &str,
        android_generation: &str,
        account_generation: u64,
        owner_attempt_serial: u64,
        fgs_nonce: &str,
        myfm_uid: u32,
        myfm_install_epoch: &str,
        files_dir: &Path,
    ) -> Result<AndroidUploadPlatformReview> {
        if self.retirement.status() != RetirementStatus::Active
            || ![account, android_generation, fgs_nonce, myfm_install_epoch]
                .into_iter()
                .all(hex64)
            || account_generation == 0
            || owner_attempt_serial == 0
            || myfm_uid == 0
        {
            return Err(refused());
        }
        // Original descriptor captured before any review output. No external
        // path choices or DE fallback in the trusted Android factory.
        let original_root = OriginalMobileJournalRoot::from_retained_mobile_files(files_dir)
            .map_err(|_| refused())?;
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or_else(refused)?
            .clone();
        let owner = {
            let state = service.state.lock().await;
            if state.local_public_key != account
                || !hex64(&state.current_device_id)
                || self.retirement.status() != RetirementStatus::Active
            {
                return Err(refused());
            }
            std::sync::Arc::new(ActualPlatformOwner {
                native_instance: service.persistent_forward_instance.clone(),
                android_generation: android_generation.into(),
                account_generation,
                fgs_nonce: fgs_nonce.into(),
                local_account: account.into(),
                local_device: state.current_device_id.clone(),
                myfm_uid,
                myfm_install_epoch: myfm_install_epoch.into(),
            })
        };
        let admission = service
            .android_upload_platform_owners
            .lock()
            .map_err(|_| refused())?
            .reserve(&owner, owner_attempt_serial)?;
        let original = AndroidUploadPlatformReview {
            owner_attempt_serial,
            runtime: self.clone(),
            service,
            owner,
            original_root,
            targets: Mutex::new(BTreeMap::new()),
            retired: admission,
        };
        if let Err(error) = original.require_live().await {
            original.close_admission();
            return Err(error);
        }
        Ok(original)
    }
}
impl AndroidUploadPlatformReview {
    /// Private service-module actor wiring only. Do not retain a service
    /// clone in the service's own shared ingress registry (cycle); the
    /// external original host actor may retain its exact runtime/owner.
    pub(super) fn original_service(&self) -> &CenteralService {
        &self.service
    }
    pub(super) fn original_attempt_serial(&self) -> u64 {
        self.owner_attempt_serial
    }
    pub(super) fn original_owner(&self) -> std::sync::Arc<ActualPlatformOwner> {
        self.owner.clone()
    }
    pub(super) fn original_root(&self) -> &OriginalMobileJournalRoot {
        &self.original_root
    }

    pub(super) fn state_current(&self, state: &ServiceState) -> bool {
        !self.retired.slot.is_stopped()
            && !self.retired.retired.load(Ordering::Acquire)
            && self.runtime.retirement.status() == RetirementStatus::Active
            && self.owner.native_instance == self.service.persistent_forward_instance
            && self.owner.local_account == state.local_public_key
            && self.owner.local_device == state.current_device_id
    }

    pub(super) async fn require_live(&self) -> Result<()> {
        self.original_root
            .verify_frame(|_| Ok(()))
            .map_err(|_| refused())?;
        if !self.state_current(&*self.service.state.lock().await) {
            return Err(refused());
        }
        Ok(())
    }

    /// Actual current same-account authenticated routes only. No untrusted
    /// device discovery, raw account sharing or unavailable peer guessed.
    pub async fn review_targets(&self) -> Result<Vec<AndroidUploadReviewTarget>> {
        self.require_live().await?;
        let state = self.service.state.lock().await;
        let _admission = self.retired.gate.lock().map_err(|_| refused())?;
        if !self.state_current(&state) {
            return Err(refused());
        }
        let roster_digest = digest_roster(&state)?;
        let now = Instant::now();
        let mut pending = self.targets.lock().map_err(|_| refused())?;
        // Every newly displayed review supersedes old unconsumed targets on
        // this exact owner. A stale Activity cannot consume a fresh token.
        pending.clear();
        let mut result = Vec::new();
        for device in state.devices.iter().filter(|d| !d.current && !d.revoked) {
            let Ok(peer) = decode_public_key(&device.id) else {
                continue;
            };
            let Some(route) = self.service.own_device_route(&state, peer) else {
                continue;
            };
            if route.account != self.owner.local_account {
                continue;
            }
            if result.len() >= MAX_TARGETS {
                return Err(refused());
            }
            let token = hex::encode(rand::random::<[u8; 32]>());
            if pending.contains_key(&token) {
                return Err(refused());
            }
            pending.insert(
                token.clone(),
                Target {
                    peer,
                    generation: route.generation,
                    peer_added_at: device.added_at,
                    pairing_epoch: state.pairing_owner_generation.clone(),
                    roster_digest,
                    expires: now + TARGET_LIFETIME,
                },
            );
            let label = if !device.name.is_empty()
                && device.name.len() <= 255
                && !device.name.chars().any(char::is_control)
            {
                device.name.clone()
            } else {
                "Linked device".into()
            };
            result.push(AndroidUploadReviewTarget {
                account: self.owner.local_account.clone(),
                device: device.id.clone(),
                label,
                review_token: token,
            });
        }
        if !self.state_current(&state) {
            pending.clear();
            return Err(refused());
        }
        Ok(result)
    }

    /// Core-internal single consumption. Actual owner/route/roster exact current
    /// under state lock, native durable draft reservation must follow before
    /// any externally visible review. No public bridge can obtain this proof.
    pub(super) async fn consume_target(
        &self,
        draft: &str,
        token: &str,
        profile: UploadProfile,
    ) -> Result<ConsumedTarget> {
        if !hex64(draft) || !hex64(token) || draft == token {
            return Err(refused());
        }
        self.require_live().await?;
        let state = self.service.state.lock().await;
        let _admission = self.retired.gate.lock().map_err(|_| refused())?;
        let target = {
            let mut targets = self.targets.lock().map_err(|_| refused())?;
            let target = targets.remove(token).ok_or_else(refused)?;
            // This original displayed selection is one-shot. No repeated peer
            // selection, fallback or different profile on unknown result.
            targets.clear();
            target
        };
        if !self.state_current(&state)
            || Instant::now() >= target.expires
            || target.roster_digest != digest_roster(&state)?
            || target.pairing_epoch != state.pairing_owner_generation
            || !super::valid_pairing_generation(&target.pairing_epoch)
            || !matches!(profile, UploadProfile::StreamV2 { .. })
            || profile.validate().is_err()
            || self
                .service
                .own_device_route(&state, target.peer)
                .is_none_or(|route| {
                    route.account != self.owner.local_account
                        || route.generation != target.generation
                })
        {
            return Err(refused());
        }
        Ok(ConsumedTarget {
            peer: target.peer,
            peer_generation: target.generation,
            peer_added_at: target.peer_added_at,
            pairing_epoch: target.pairing_epoch,
            draft: draft.into(),
            profile,
            owner: self.owner.clone(),
            runtime: std::sync::Arc::downgrade(&self.runtime.retirement),
            admission: self.retired.clone(),
            roster_digest: target.roster_digest,
        })
    }

    /// Single actual private preparation: consume the native one-use target,
    /// then durable original draft+new metadata resource. The caller must
    /// retain this native receipt as original owner, not pass a DTO to publish.
    pub(super) async fn prepare_receipt(
        &self,
        draft: &str,
        token: &str,
        profile: UploadProfile,
    ) -> Result<super::android_upload_drafts::NativeDraftReceipt> {
        let selected = self.consume_target(draft, token, profile).await?;
        self.service.reserve_android_upload_draft(selected).await
    }

    #[cfg(test)]
    pub(super) fn test_admission_held(&self) -> bool {
        matches!(
            self.retired.gate.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// Exact retained-owner, nonblocking native stop request. No state lock,
    /// gate wait, filesystem operation, Binder or callback here. Worker close
    /// must still join the original gate before declaring retirement.
    pub fn stop_handle(&self) -> AndroidUploadStopHandle {
        self.retired.slot.handle()
    }
    pub fn request_stop(&self) {
        self.retired.slot.request_stop();
    }
    pub fn close_admission(&self) {
        self.retired.close_with(|| {
            if let Ok(mut targets) = self.targets.lock() {
                targets.clear();
            }
        });
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
mod paired_tests {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use crate::service::*;
    use centeral_sdk::protocol::{ResourceKind, ResourceRegistration};
    use std::{future::Future, os::unix::fs::PermissionsExt};
    const APP: &str = "centeral.shared-folders";

    fn require(ok: bool, msg: &str) -> Result<()> {
        if ok { Ok(()) } else { Err(msg.into()) }
    }
    fn fail(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    struct BlockedRegistry {
        path: std::path::PathBuf,
        backup: std::path::PathBuf,
    }
    impl BlockedRegistry {
        fn new(path: std::path::PathBuf) -> Result<Self> {
            let backup = path.with_extension("owned-draft-backup");
            if backup.exists() {
                return Err(refused());
            }
            std::fs::rename(&path, &backup).map_err(fail)?;
            if let Err(e) = std::fs::create_dir(&path) {
                let _ = std::fs::rename(&backup, &path);
                return Err(fail(e));
            }
            Ok(Self { path, backup })
        }
        fn restore(self) -> Result<()> {
            std::fs::remove_dir(&self.path).map_err(fail)?;
            std::fs::rename(&self.backup, &self.path).map_err(fail)
        }
    }
    impl Drop for BlockedRegistry {
        fn drop(&mut self) {
            if self.backup.exists() {
                let _ = std::fs::remove_dir(&self.path);
                let _ = std::fs::rename(&self.backup, &self.path);
            }
        }
    }
    async fn exercise(pair: &mut OwnedMeshPair) -> Result<()> {
        pair.setup_runtime_pair().await?;
        let runtime = pair.android_upload_test_runtime(0)?;
        let service = pair.service(0)?;
        let local = pair.pair().side(0)?;
        let remote = pair.pair().side(1)?;
        let host = pair.pair().client(0, APP).await?;
        let visitor = pair.pair().client(1, APP).await?;
        host.register_app(
            "Owned upload draft",
            vec![
                centeral_sdk::live_folder_upload::PROTOCOL.into(),
                centeral_sdk::live_folder::PROTOCOL.into(),
            ],
        )
        .await
        .map_err(fail)?;
        let registration = {
            let s = service.state.lock().await;
            service
                .app_registration_binding(&s, APP)
                .map_err(|_| refused())?
                .ok_or_else(refused)?
        };
        loop {
            let state = service.state.lock().await;
            require(
                service
                    .app_registration_binding(&state, APP)
                    .ok()
                    .flatten()
                    .as_ref()
                    == Some(&registration),
                "Original app registration changed",
            )?;
            drop(state);
            if let Some(actual) = visitor.app_registration_binding().await.map_err(fail)? {
                if actual.account_public_key == registration.account_public_key
                    && actual.app == registration.app
                    && actual.registration_revision == registration.registration_revision
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let root = tempfile::tempdir().map_err(fail)?;
        let files = root.path().join("files");
        std::fs::create_dir(&files).map_err(fail)?;
        std::fs::set_permissions(&files, std::fs::Permissions::from_mode(0o700)).map_err(fail)?;
        let owner = runtime
            .android_upload_platform_review(
                &local.account_id,
                &"a".repeat(64),
                1,
                1,
                &"b".repeat(64),
                12345,
                &"c".repeat(64),
                &files,
            )
            .await?;
        require(
            runtime
                .android_upload_platform_review(
                    &local.account_id,
                    &"a".repeat(64),
                    1,
                    1,
                    &"b".repeat(64),
                    12345,
                    &"c".repeat(64),
                    &files,
                )
                .await
                .is_err(),
            "Duplicate original native platform owner accepted",
        )?;
        let target = owner.review_targets().await?;
        require(
            target.len() == 1
                && target[0].device == remote.device_id
                && target[0].account == local.account_id,
            "Actual selected same-account target missing",
        )?;
        let first = target[0].review_token.clone();
        let newer = owner.review_targets().await?;
        require(
            owner
                .consume_target(&"1".repeat(64), &first, UploadProfile::streaming())
                .await
                .is_err(),
            "Old displayed roster target remained usable",
        )?;
        let token = newer[0].review_token.clone();
        // Actual monotonic expiry branch; no 120s fixture sleep or guard weakening.
        owner
            .targets
            .lock()
            .map_err(|_| refused())?
            .get_mut(&token)
            .ok_or_else(refused)?
            .expires = Instant::now();
        require(
            owner
                .consume_target(&"1".repeat(64), &token, UploadProfile::streaming())
                .await
                .is_err(),
            "Expired original target accepted",
        )?;
        let replaced_token = owner.review_targets().await?.remove(0).review_token;
        // Actual encrypted transport generation replacement, not a forged row.
        pair.replace_keyboard_test_transport().await?;
        require(
            owner
                .consume_target(&"1".repeat(64), &replaced_token, UploadProfile::streaming())
                .await
                .is_err(),
            "Original reviewed transport generation survived replacement",
        )?;
        let token = owner.review_targets().await?.remove(0).review_token;
        let draft = "1".repeat(64);
        let reserved = format!("account-only-v1:android-upload:{draft}");
        let generic = service
            .handle(
                APP,
                Request::RegisterResource(ResourceRegistration {
                    id: reserved.clone(),
                    display_name: "Owned forbidden".into(),
                    kind: ResourceKind::KeyValue,
                    metadata: BTreeMap::from([(
                        ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                        ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
                    )]),
                }),
            )
            .await;
        require(
            matches!(generic, Response::Error { .. }),
            "Generic create entered reserved metadata",
        )?;
        let receipt = owner
            .prepare_receipt(&draft, &token, UploadProfile::streaming())
            .await?;
        require(
            receipt.record.draft == draft
                && receipt.record.resource.resource_id == reserved
                && receipt.record.peer_device == remote.device_id
                && receipt.record.public_key.is_some(),
            "Actual original native draft receipt mismatched",
        )?;
        require(
            owner
                .prepare_receipt(&draft, &token, UploadProfile::streaming())
                .await
                .is_err(),
            "Original target/draft replay accepted",
        )?;
        let generic = service
            .handle(
                APP,
                Request::KvPut {
                    resource_id: reserved.clone(),
                    key: "owned".into(),
                    value: vec![1],
                },
            )
            .await;
        require(
            matches!(generic, Response::Error { .. }),
            "Generic data entered metadata",
        )?;
        let ordinary = host
            .register_resource(
                "account-only-v1:unrelated",
                "Owned ordinary",
                ResourceKind::KeyValue,
                BTreeMap::from([(
                    ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                    ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
                )]),
            )
            .await
            .map_err(fail)?;
        require(
            ordinary.key.resource_id == "account-only-v1:unrelated",
            "Unrelated resource changed",
        )?;
        let ordinary_bytes = vec![17, 23, 41, 0, 255];
        host.kv_put(&ordinary.key.resource_id, "owned", ordinary_bytes.clone())
            .await
            .map_err(fail)?;
        require(
            host.kv_get(&ordinary.key.resource_id, "owned")
                .await
                .map_err(fail)?
                == Some(ordinary_bytes.clone()),
            "Unrelated local account-only data no longer works",
        )?;
        loop {
            if visitor
                .kv_get(&ordinary.key.resource_id, "owned")
                .await
                .ok()
                .flatten()
                == Some(ordinary_bytes.clone())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        {
            let state = service.state.lock().await;
            require(
                receipt.current(&service, &state),
                "Exact actual resource and draft receipt stale",
            )?;
            require(
                required_registry_format(&state) == RegistryFormat::AndroidUploadV4,
                "Drafts-only did not require V4",
            )?;
            let saved = load_state(&service.base_path, service.state_key.as_ref())?;
            require(
                saved.android_upload_reservations.draft(&draft) == Some(&receipt.record)
                    && !saved
                        .resources
                        .iter()
                        .any(|r| r.key == receipt.record.resource)
                    && !saved
                        .resource_owners
                        .contains_key(&resource_entity_id(&receipt.record.resource)),
                "Actual persisted resource and draft receipt not joined",
            )?;
            let projected = CenteralService::encode_account_state_frame(&state)?;
            require(
                !projected
                    .windows(reserved.len())
                    .any(|v| v == reserved.as_bytes()),
                "Host-local draft metadata leaked into account projection",
            )?;
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            #[allow(dead_code)]
            struct OldV4 {
                roots: Vec<serde_json::Value>,
                sessions: Vec<serde_json::Value>,
            }
            let bytes = serde_json::to_vec(&state.android_upload_reservations).map_err(fail)?;
            require(
                serde_json::from_slice::<OldV4>(&bytes).is_err(),
                "Old reader accepted new draft scope",
            )?;
            let mut cold = saved;
            require(
                android_upload_reservations::recover_cold(&mut cold)?,
                "Cold original draft did not retire",
            )?;
            require(
                cold.android_upload_reservations
                    .draft(&draft)
                    .is_some_and(|d| d.phase == android_upload_drafts::DraftPhase::ColdRetired),
                "Cold draft authority resurrected",
            )?;
        }
        require(
            !host
                .list_resources()
                .await
                .map_err(fail)?
                .iter()
                .any(|r| r.key.resource_id == reserved),
            "Private metadata exposed generic resource catalog",
        )?;
        let access = service
            .handle(
                APP,
                Request::GetResourceAccess {
                    resource_id: reserved.clone(),
                    expected_public_key: receipt.record.public_key.clone().ok_or_else(refused)?,
                },
            )
            .await;
        require(
            matches!(access, Response::Error { .. }),
            "Private metadata exposed generic resource access",
        )?;
        // Actual encrypted raw requests must never enter generic host
        // acceptance or event queue for the unactivated upload-only draft.
        let mut cursor = 0;
        for protocol in [
            centeral_sdk::live_folder_upload::PROTOCOL,
            centeral_sdk::live_folder::PROTOCOL,
        ] {
            let mut metadata = BTreeMap::from([
                (
                    "centeral.live_folder.export_id".into(),
                    receipt.record.export.clone(),
                ),
                (
                    "centeral.live_folder.export_revision".into(),
                    receipt.record.revision.to_string(),
                ),
            ]);
            if protocol == centeral_sdk::live_folder_upload::PROTOCOL {
                UploadProfile::streaming()
                    .bind_metadata(&mut metadata)
                    .map_err(fail)?;
            }
            let request = visitor
                .open_session(
                    centeral_sdk::protocol::Target::Device {
                        device_id: local.device_id.clone(),
                    },
                    protocol,
                    SessionTransport::ReliableStream,
                    metadata,
                )
                .await
                .map_err(fail)?;
            loop {
                let mut denied = false;
                for event in visitor
                    .wait_events(cursor, 128, Duration::from_millis(250))
                    .await
                    .map_err(fail)?
                {
                    cursor = cursor.max(event.sequence);
                    if let Event::SessionChanged(row) = &event.event {
                        if row.id == request.id {
                            require(
                                row.status != SessionStatus::Open,
                                "Draft exposed generic Open",
                            )?;
                            denied |= row.status == SessionStatus::Rejected;
                        }
                    }
                }
                if denied {
                    break;
                }
            }
            require(
                host.current_session(&request.id)
                    .await
                    .map_err(fail)?
                    .is_none(),
                "Draft exposed generic getter",
            )?;
            let state = service.state.lock().await;
            require(
                !state.sessions.iter().any(|r| r.id == request.id),
                "Draft exposed host session",
            )?;
            require(!state.events.get(APP).is_some_and(|events|events.iter().any(|record|
                matches!(&*record.event,Event::SessionRequested(r)|Event::SessionChanged(r) if r.id==request.id))),
                "Draft exposed generic requested event")?;
        }
        // Actual cold service reopen of exact owned encrypted registry copy,
        // not only a manually mutated memory snapshot. No user account/path.
        let cold_root = tempfile::tempdir().map_err(fail)?;
        std::fs::create_dir(cold_root.path().join("service")).map_err(fail)?;
        std::fs::copy(state_path(&service.base_path), state_path(cold_root.path()))
            .map_err(fail)?;
        let cold =
            CenteralService::open_with_state_key(cold_root.path().to_owned(), service.state_key)?;
        {
            let state = cold.state.lock().await;
            require(
                state
                    .android_upload_reservations
                    .draft(&draft)
                    .is_some_and(|d| {
                        d.phase == android_upload_drafts::DraftPhase::ColdRetired
                            && d.public_key == receipt.record.public_key
                    }),
                "Actual cold reopen did not retain retired private metadata debt",
            )?;
            require(
                !state
                    .resources
                    .iter()
                    .any(|r| r.key == receipt.record.resource),
                "Actual cold reopen exposed private metadata",
            )?;
        }
        drop(cold);
        // Actual persistence failure: retain exact pending in memory, no
        // backend create or exposed resource. Restore owned original file.
        let token = owner.review_targets().await?.remove(0).review_token;
        let failed = "2".repeat(64);
        let block = BlockedRegistry::new(state_path(&service.base_path))?;
        let failed_result = owner
            .prepare_receipt(&failed, &token, UploadProfile::streaming())
            .await;
        block.restore()?;
        require(
            failed_result.is_err(),
            "Blocked persistence still prepared draft",
        )?;
        {
            let state = service.state.lock().await;
            require(
                state
                    .android_upload_reservations
                    .draft(&failed)
                    .is_some_and(|d| {
                        d.phase == android_upload_drafts::DraftPhase::Pending
                            && d.public_key.is_none()
                    }),
                "Ambiguous pending draft discarded",
            )?;
            require(
                !state.resources.iter().any(|r| {
                    r.key.resource_id == format!("account-only-v1:android-upload:{failed}")
                }),
                "Uncertain draft exposed resource",
            )?;
            service.persist(&state)?;
        }
        let retry = owner.review_targets().await?.remove(0).review_token;
        require(
            owner
                .prepare_receipt(&failed, &retry, UploadProfile::streaming())
                .await
                .is_err(),
            "Uncertain original draft recreated",
        )?;
        let latest = owner.review_targets().await?.remove(0).review_token;
        // Actual signed local SDK revoke, no synthetic state mutation.
        host.revoke_device(&remote.device_id).await.map_err(fail)?;
        require(
            owner
                .prepare_receipt(&"3".repeat(64), &latest, UploadProfile::streaming())
                .await
                .is_err(),
            "Revoked selected device still admitted",
        )?;
        {
            let state = service.state.lock().await;
            require(
                !receipt.owner_resource_current(&service, &state),
                "Revoked selected device retained root owner",
            )?;
        }
        owner.close_admission();
        require(
            runtime
                .android_upload_platform_review(
                    &local.account_id,
                    &"a".repeat(64),
                    1,
                    1,
                    &"b".repeat(64),
                    12345,
                    &"c".repeat(64),
                    &files,
                )
                .await
                .is_err(),
            "Retired original native platform owner re-opened",
        )?;
        require(
            owner
                .prepare_receipt(&"3".repeat(64), &latest, UploadProfile::streaming())
                .await
                .is_err(),
            "Retired original FGS owner admitted target",
        )?;
        {
            let state = service.state.lock().await;
            require(
                !receipt.owner_resource_current(&service, &state),
                "Retired original resource remained active",
            )?;
        }
        // Actual runtime owner construction + same original gate close over
        // more than the old lifetime64 registration ceiling. No grant or
        // peer route required; every new owner is a distinct actual attempt.
        for serial in 2..=70u64 {
            let fresh = runtime
                .android_upload_platform_review(
                    &local.account_id,
                    &"a".repeat(64),
                    serial,
                    serial,
                    &format!("{serial:064x}"),
                    12345,
                    &"c".repeat(64),
                    &files,
                )
                .await?;
            require(
                fresh.stop_handle() != owner.stop_handle(),
                "Original stop slot generation reused",
            )?;
            fresh.close_admission();
        }
        Ok(())
    }
    #[tokio::test]
    #[ignore = "owned encrypted runtime pair and actual durable draft resource; no Android activation"]
    async fn actual_selected_target_and_durable_metadata_draft() {
        let mut pair = OwnedMeshPair::new().expect("owned fixture");
        let outcome = {
            let f = exercise(&mut pair);
            tokio::pin!(f);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.as_mut().poll(cx)))
                {
                    Ok(value) => value,
                    Err(_) => std::task::Poll::Ready(Err("Owned draft fixture panicked".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(150), guarded).await
        };
        let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))),
            "owned draft cleanup failed: {:?}",
            pair.owned_remaining()
        );
        assert!(
            matches!(outcome, Ok(Ok(()))),
            "owned draft fixture failed: {outcome:?}"
        );
    }
}

#[cfg(test)]
mod owner_registry_tests {
    use super::*;
    fn observation(serial: u64) -> ActualPlatformOwner {
        ActualPlatformOwner {
            native_instance: "a".repeat(32),
            android_generation: "b".repeat(64),
            account_generation: serial,
            fgs_nonce: format!("{serial:064x}"),
            local_account: "c".repeat(64),
            local_device: "d".repeat(64),
            myfm_uid: 12345,
            myfm_install_epoch: "e".repeat(64),
        }
    }
    #[test]
    fn concurrent_duplicate_attempt_only_one_retained_and_no_lifetime_64_ceiling() {
        let registry = Mutex::new(PlatformOwnerRegistry::default());
        let exact = observation(1);
        let winners = std::thread::scope(|scope| {
            let a = scope.spawn(|| registry.lock().unwrap().reserve(&exact, 1).ok());
            let b = scope.spawn(|| registry.lock().unwrap().reserve(&exact, 1).ok());
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(winners.iter().flatten().count(), 1);
        let first = winners.into_iter().flatten().next().unwrap();
        let old = first.slot.handle();
        // Fast stop request alone is not actual gate close or replacement.
        first.slot.request_stop();
        assert!(
            registry
                .lock()
                .unwrap()
                .reserve(&observation(2), 2)
                .is_err()
        );
        first.close_with(|| {});
        for serial in 2..=130u64 {
            let actual = observation(serial);
            let mut lock = registry.lock().unwrap();
            let next = lock.reserve(&actual, serial).unwrap();
            assert!(lock.reserve(&actual, serial).is_err());
            assert!(lock.reserve(&exact, 1).is_err());
            drop(lock);
            let (slot, generation) = old.parts();
            assert!(
                !super::super::android_upload_stop_slots::request_android_upload_stop(
                    slot, generation
                )
            );
            assert!(!next.slot.is_stopped());
            next.close_with(|| {});
        }
    }
}
