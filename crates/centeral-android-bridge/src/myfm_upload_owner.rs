//! Original in-process Android upload owner capture. Not a JNI entry or a
//! generic provider request. The native typed upload registry is deliberately
//! separate from this platform context; no operation is admitted here.
#![deny(unsafe_code)]

use std::path::PathBuf;

fn unavailable() -> String {
    "Original Android upload owner unavailable".into()
}
fn hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Constructed from the existing MobileRuntime under its real lifecycle
/// lock. The directory path originates only in that retained runtime, never
/// as a JNI argument or Binder extra for upload. This object is not a token
/// that can be reconstructed from a draft/grant/peer DTO.
pub(super) struct OriginalMobileUploadOwner {
    account: String,
    generation: String,
    context: super::MobileRequest,
    provider: centeral::service::ServiceRuntime,
    files_dir: PathBuf,
}

impl OriginalMobileUploadOwner {
    pub(super) fn capture(account: &str, generation: &str) -> Result<Self, String> {
        if !hex64(account) || !hex64(generation) {
            return Err(unavailable());
        }
        let mut guard =
            super::runtime_slot::lock_for_request(super::mobile(), &super::MOBILE_LIFECYCLE)
                .map_err(|_| unavailable())?;
        let mobile = guard.as_mut().ok_or_else(unavailable)?;
        let context = mobile
            .request_context_for_account(account)?
            .ok_or_else(unavailable)?;
        if context.provider_generation != generation
            || *context.shutdown.borrow()
            || context.shutdown.has_changed().is_err()
        {
            return Err(unavailable());
        }
        let provider = mobile.provider.as_ref().ok_or_else(unavailable)?.clone();
        let files_dir = mobile.files_dir.clone();
        if !files_dir.is_absolute()
            || files_dir.file_name().and_then(|name| name.to_str()) != Some("files")
        {
            return Err(unavailable());
        }
        Ok(Self {
            account: account.into(),
            generation: generation.into(),
            context,
            provider,
            files_dir,
        })
    }

    /// The bridge uses this only for current admission, never to manufacture
    /// a successor from an old owner. The core typed service still checks its
    /// own native instance, account, route, grant & peer generation at effect.
    pub(super) fn require_live(&self) -> Result<(), String> {
        if *self.context.shutdown.borrow() || self.context.shutdown.has_changed().is_err() {
            return Err(unavailable());
        }
        let mut guard =
            super::runtime_slot::lock_for_request(super::mobile(), &super::MOBILE_LIFECYCLE)
                .map_err(|_| unavailable())?;
        let mobile = guard.as_mut().ok_or_else(unavailable)?;
        let actual = mobile
            .request_context_for_account(&self.account)?
            .ok_or_else(unavailable)?;
        if actual.provider_generation != self.generation
            || *actual.shutdown.borrow()
            || actual.shutdown.has_changed().is_err()
            || mobile.files_dir != self.files_dir
        {
            return Err(unavailable());
        }
        Ok(())
    }

    /// Used by the actual dedicated upload registry constructor after a live
    /// platform owner check; no path/token is returned to Kotlin or a caller.
    /// The typed service opens the original directory descriptor and validates
    /// it again around its private verification closure. No generic SDK IPC.
    pub(super) fn current_parts(
        &self,
    ) -> Result<
        (
            &centeral::service::ServiceRuntime,
            &tokio::runtime::Runtime,
            &std::path::Path,
        ),
        String,
    > {
        self.require_live()?;
        Ok((&self.provider, &self.context.runtime, &self.files_dir))
    }

    /// Actual private Android owner construction (not an exported JNI symbol).
    /// The Context must be the retained first-party FGS app context; query CE
    /// and unlocked state directly, never trust a supplied Boolean/path.
    #[cfg(target_os = "android")]
    pub(super) fn platform_review(
        &self,
        env: &mut jni::Env<'_>,
        context: &jni::objects::JObject<'_>,
        account_generation: u64,
        owner_attempt_serial: u64,
        fgs_nonce: &str,
        myfm_uid: u32,
        myfm_install_epoch: &str,
    ) -> Result<centeral::service::AndroidUploadPlatformReview, String> {
        use jni::{JValue, jni_sig, jni_str, objects::JString};
        self.require_live()?;
        let app = env
            .call_method(
                context,
                jni_str!("getApplicationContext"),
                jni_sig!("()Landroid/content/Context;"),
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|_| unavailable())?;
        if app.is_null() {
            return Err(unavailable());
        }
        for original in [context, &app] {
            if env
                .call_method(
                    original,
                    jni_str!("isDeviceProtectedStorage"),
                    jni_sig!("()Z"),
                    &[],
                )
                .and_then(|v| v.z())
                .map_err(|_| unavailable())?
            {
                return Err(unavailable());
            }
        }
        let package = env
            .call_method(
                &app,
                jni_str!("getPackageName"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|_| unavailable())?;
        let package = env
            .cast_local::<JString>(package)
            .map_err(|_| unavailable())?;
        if super::rust_string(env, &package).map_err(|_| unavailable())?
            != "com.smallthingz.centeral"
        {
            return Err(unavailable());
        }
        let user = env.new_string("user").map_err(|_| unavailable())?;
        let users = env
            .call_method(
                &app,
                jni_str!("getSystemService"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                &[JValue::Object(user.as_ref())],
            )
            .and_then(|v| v.l())
            .map_err(|_| unavailable())?;
        if users.is_null()
            || !env
                .call_method(&users, jni_str!("isUserUnlocked"), jni_sig!("()Z"), &[])
                .and_then(|v| v.z())
                .map_err(|_| unavailable())?
        {
            return Err(unavailable());
        }
        let file = env
            .call_method(
                &app,
                jni_str!("getFilesDir"),
                jni_sig!("()Ljava/io/File;"),
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|_| unavailable())?;
        if file.is_null() {
            return Err(unavailable());
        }
        let path = env
            .call_method(
                &file,
                jni_str!("getAbsolutePath"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|_| unavailable())?;
        let path = env.cast_local::<JString>(path).map_err(|_| unavailable())?;
        if std::path::Path::new(&super::rust_string(env, &path).map_err(|_| unavailable())?)
            != self.files_dir
        {
            return Err(unavailable());
        }
        let (provider, runtime, files) = self.current_parts()?;
        let review = runtime.block_on(provider.android_upload_platform_review(
            &self.account,
            &self.generation,
            account_generation,
            owner_attempt_serial,
            fgs_nonce,
            myfm_uid,
            myfm_install_epoch,
            files,
        ))?;
        if self.require_live().is_err() {
            review.close_admission();
            return Err(unavailable());
        }
        Ok(review)
    }

    // Original cleanup is exclusively the retained old typed native owner,
    // not current_parts() or a replacement provider. This capture intentionally
    // exports no raw old runtime/path cleanup entry.
}

/// Actual private native review actor owner. No public JNI methods until
/// durable draft/RootInstall publication and retirement are fully wired.
/// Retains original runtime and same shared core FGS admission gate.
#[cfg(target_os = "android")]
pub(super) struct OriginalMyFmReviewActor {
    runtime: OriginalMobileUploadOwner,
    platform: std::sync::Arc<centeral::service::AndroidUploadPlatformReview>,
    host: centeral::service::AndroidUploadHostActor,
}
#[cfg(target_os = "android")]
impl OriginalMyFmReviewActor {
    fn create(
        env: &mut jni::Env<'_>,
        context: &jni::objects::JObject<'_>,
        attempt: &OriginalFgsOwnerAttempt,
    ) -> Result<Self, String> {
        let runtime =
            OriginalMobileUploadOwner::capture(&attempt.account, &attempt.provider_generation)?;
        let platform = runtime.platform_review(
            env,
            context,
            attempt.account_generation,
            attempt.serial,
            &attempt.fgs_nonce,
            attempt.myfm_uid,
            &attempt.myfm_install_epoch,
        )?;
        let platform = std::sync::Arc::new(platform);
        let host =
            match runtime
                .context
                .runtime
                .block_on(centeral::service::AndroidUploadHostActor::bind(
                    platform.clone(),
                )) {
                Ok(host) => host,
                Err(_) => {
                    platform.close_admission();
                    return Err(unavailable());
                }
            };
        // Keep the exact actor even on a retirement race until its admitted
        // work is closed; do not replace it using the current mobile slot.
        let original = Self {
            runtime,
            platform,
            host,
        };
        if original.runtime.require_live().is_err() {
            original.request_stop();
        }
        Ok(original)
    }
    pub(super) fn host_actor(&self) -> &centeral::service::AndroidUploadHostActor {
        &self.host
    }
    pub(super) fn original_executor(&self) -> &tokio::runtime::Runtime {
        &self.runtime.context.runtime
    }
    pub(super) fn require_current(&self) -> Result<(), String> {
        self.runtime.require_live()
    }
    pub(super) fn stop_handle(&self) -> (u32, u64) {
        self.platform.stop_handle().parts()
    }
    pub(super) fn review_targets(&self) -> Result<Vec<u8>, String> {
        let (_, executor, _) = self.runtime.current_parts()?;
        let targets = executor.block_on(self.platform.review_targets())?;
        if self.runtime.require_live().is_err() {
            self.platform.close_admission();
            return Err(unavailable());
        }
        let bytes = serde_json::to_vec(&targets).map_err(|_| unavailable())?;
        if bytes.len() > 262144 {
            return Err(unavailable());
        }
        Ok(bytes)
    }
    // The dedicated ingress actor owns the opaque work token and original
    // native route. These methods accept only typed operations, never a
    // caller-selected peer/session or arbitrary SDK command.
    pub(super) fn prepare_review(
        &self,
        draft: &str,
        target_token: &str,
        profile: centeral_sdk::live_folder_upload::UploadProfile,
    ) -> Result<centeral_sdk::android_upload_only::ReviewRequest, String> {
        self.runtime.require_live()?;
        self.runtime
            .context
            .runtime
            .block_on(self.host.prepare_review(draft, target_token, profile))
    }
    pub(super) fn review_status(
        &self,
        draft: &str,
    ) -> Result<centeral_sdk::android_upload_only::ReviewRequest, String> {
        self.runtime
            .context
            .runtime
            .block_on(self.host.review_status(draft))
    }
    pub(super) fn finalize_review(
        &self,
        actual: centeral::service::AndroidUploadObservedGrant,
    ) -> Result<serde_json::Value, String> {
        self.runtime.require_live()?;
        self.runtime
            .context
            .runtime
            .block_on(self.host.finalize_review(actual))
    }
    pub(super) fn registration_status(
        &self,
        actual: centeral::service::AndroidUploadObservedGrant,
    ) -> Result<serde_json::Value, String> {
        self.runtime
            .context
            .runtime
            .block_on(self.host.registration_status(actual))
    }
    pub(super) fn poll_observation(
        &self,
    ) -> Result<Option<centeral::service::AndroidUploadObservationNotice>, String> {
        self.runtime.require_live()?;
        self.runtime
            .context
            .runtime
            .block_on(self.host.poll_observation())
    }
    pub(super) fn submit_observation(
        &self,
        ticket: &str,
        actual: Vec<centeral::service::AndroidUploadObservedGrant>,
    ) -> Result<centeral::service::AndroidUploadObservationOutcome, String> {
        self.runtime.require_live()?;
        self.runtime
            .context
            .runtime
            .block_on(self.host.submit_observation(ticket, actual))
    }
    pub(super) fn reject_observation(
        &self,
        ticket: &str,
    ) -> Result<centeral::service::AndroidUploadObservationOutcome, String> {
        self.runtime
            .context
            .runtime
            .block_on(self.host.reject_observation(ticket))
    }
    pub(super) fn observation_status(
        &self,
        ticket: &str,
    ) -> Result<Option<centeral::service::AndroidUploadObservationOutcome>, String> {
        self.host.observation_status(ticket)
    }
    pub(super) fn acknowledge_observation(
        &self,
        ticket: &str,
        outcome: centeral::service::AndroidUploadObservationOutcome,
    ) -> Result<(), String> {
        self.host.acknowledge_observation(ticket, outcome)
    }
    pub(super) fn withdraw_review(
        &self,
        draft: &str,
        grant: &str,
        root_identity: &str,
        approval: &centeral_sdk::android_upload_only::ReviewRequest,
    ) -> Result<serde_json::Value, String> {
        self.runtime
            .context
            .runtime
            .block_on(
                self.host
                    .withdraw_review(draft, grant, root_identity, approval),
            )
    }
    /// Original worker cleanup only, not a join/settlement receipt.
    pub(super) fn stop_host_admission(&self) -> Result<(), String> {
        self.request_stop();
        self.runtime
            .context
            .runtime
            .block_on(self.host.stop_admission())
    }
    pub(super) fn request_stop(&self) {
        // Exactly one atomic store on retained original native owner. No
        // runtime lookup, mutex wait or JNI callback from this method.
        self.platform.request_stop();
    }
    pub(super) fn close_admission(&self) {
        // Exact original native FGS gate; no replacement runtime lookup or
        // statement of actual external worker/RootInstall settlement.
        self.platform.close_admission();
    }
}
/// Private Rust FGS factory retains this actual original attempt *before*
/// creating the actor. Native serial allocated once, nonwrapping. A duplicate
/// observer gets the same retained actor, never a second core owner.
#[cfg(target_os = "android")]
pub(super) struct OriginalFgsOwnerAttempt {
    serial: u64,
    account: String,
    provider_generation: String,
    account_generation: u64,
    fgs_nonce: String,
    myfm_uid: u32,
    myfm_install_epoch: String,
    state: std::sync::Mutex<AttemptState>,
}
#[cfg(target_os = "android")]
enum AttemptState {
    Unentered,
    Creating,
    Installed(std::sync::Arc<OriginalMyFmReviewActor>),
    Failed,
}
#[cfg(target_os = "android")]
static NEXT_OWNER_ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
#[cfg(target_os = "android")]
impl OriginalFgsOwnerAttempt {
    // Actual first-party FGS factory retains the returned object before any
    // native effect; never allocate another for a retry or caller DTO.
    pub(super) fn new(
        account: &str,
        provider_generation: &str,
        account_generation: u64,
        fgs_nonce: &str,
        myfm_uid: u32,
        myfm_install_epoch: &str,
    ) -> Result<Self, String> {
        if ![account, provider_generation, fgs_nonce, myfm_install_epoch]
            .into_iter()
            .all(hex64)
            || account_generation == 0
            || myfm_uid == 0
        {
            return Err(unavailable());
        }
        use std::sync::atomic::Ordering;
        let serial = NEXT_OWNER_ATTEMPT
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_add(1))
            .map_err(|_| unavailable())?;
        Ok(Self {
            serial,
            account: account.into(),
            provider_generation: provider_generation.into(),
            account_generation,
            fgs_nonce: fgs_nonce.into(),
            myfm_uid,
            myfm_install_epoch: myfm_install_epoch.into(),
            state: std::sync::Mutex::new(AttemptState::Unentered),
        })
    }
    pub(super) fn serial(&self) -> u64 {
        self.serial
    }
    // Receipt loss does not authorize another constructor. The original
    // registry retains this exact attempt and its installed actor.
    pub(super) fn matches(
        &self,
        account: &str,
        generation: &str,
        account_generation: u64,
        fgs_nonce: &str,
        uid: u32,
        epoch: &str,
    ) -> bool {
        self.account == account
            && self.provider_generation == generation
            && self.account_generation == account_generation
            && self.fgs_nonce == fgs_nonce
            && self.myfm_uid == uid
            && self.myfm_install_epoch == epoch
    }
    // Cleanup of a factory slot which has provably never crossed constructor
    // admission. Creating/Failed/Installed are not absence evidence.
    pub(super) fn cancel_unentered(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if !matches!(*state, AttemptState::Unentered) {
            return Err(unavailable());
        }
        *state = AttemptState::Failed;
        Ok(())
    }
    pub(super) fn retained_actor(&self) -> Result<std::sync::Arc<OriginalMyFmReviewActor>, String> {
        let state = self.state.lock().map_err(|_| unavailable())?;
        match &*state {
            AttemptState::Installed(actor) => Ok(actor.clone()),
            _ => Err(unavailable()),
        }
    }
    pub(super) fn ensure_actor(
        &self,
        env: &mut jni::Env<'_>,
        context: &jni::objects::JObject<'_>,
    ) -> Result<std::sync::Arc<OriginalMyFmReviewActor>, String> {
        let existing = {
            let mut state = self.state.lock().map_err(|_| unavailable())?;
            match &*state {
                AttemptState::Installed(original) => Some(original.clone()),
                AttemptState::Unentered => {
                    *state = AttemptState::Creating;
                    None
                }
                AttemptState::Creating | AttemptState::Failed => return Err(unavailable()),
            }
        };
        if let Some(original) = existing {
            original.runtime.require_live()?;
            return Ok(original);
        }
        // Never hold actor registry lock across runtime/Context/CE work.
        let actual = OriginalMyFmReviewActor::create(env, context, self);
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => {
                if let Ok(original) = actual {
                    original.close_admission();
                }
                return Err(unavailable());
            }
        };
        match actual {
            Ok(original) => {
                let original = std::sync::Arc::new(original);
                *state = AttemptState::Installed(original.clone());
                Ok(original)
            }
            Err(error) => {
                *state = AttemptState::Failed;
                Err(error)
            }
        }
    }
}

/// Exact scalar stop helper for future private JNI export. Bounds+atomic CAS
/// only in the core; no OriginalFgsOwnerAttempt map/runtime lookup or JNI
/// callback. No JNI symbol is registered by this source.
#[cfg(target_os = "android")]
pub(super) fn request_stop_slot(slot: u32, generation: u64) -> bool {
    centeral::service::request_android_upload_stop(slot, generation)
}

#[cfg(test)]
mod tests {
    use super::*;

    // These deterministic constructor tests run only on the real Android
    // bridge target test graph: they never construct a fake native runtime.
    #[cfg(target_os = "android")]
    #[test]
    fn exact_a_b_a_capture_is_not_the_old_original() {
        let account_a = "a".repeat(64);
        let account_b = "b".repeat(64);
        let provider = "c".repeat(64);
        let nonce = "d".repeat(64);
        let epoch = "e".repeat(64);
        let first =
            OriginalFgsOwnerAttempt::new(&account_a, &provider, 1, &nonce, 12345, &epoch).unwrap();
        let second =
            OriginalFgsOwnerAttempt::new(&account_b, &provider, 2, &nonce, 12345, &epoch).unwrap();
        let third =
            OriginalFgsOwnerAttempt::new(&account_a, &provider, 3, &nonce, 12345, &epoch).unwrap();
        assert!(first.matches(&account_a, &provider, 1, &nonce, 12345, &epoch));
        assert!(!first.matches(&account_b, &provider, 2, &nonce, 12345, &epoch));
        assert!(!first.matches(&account_a, &provider, 3, &nonce, 12345, &epoch));
        assert!(!third.matches(&account_a, &provider, 3, &nonce, 12346, &epoch));
        assert!(!third.matches(&account_a, &provider, 3, &nonce, 12345, &"f".repeat(64)));
        assert!(!third.matches(&account_a, &"f".repeat(64), 3, &nonce, 12345, &epoch));
        assert!(first.serial() < second.serial() && second.serial() < third.serial());
        first.cancel_unentered().unwrap();
        assert!(first.cancel_unentered().is_err());
        assert!(first.retained_actor().is_err());
        assert!(third.retained_actor().is_err()); // no inherited actor or review
    }

    #[test]
    fn malformed_owner_cannot_enter_mobile_lifecycle() {
        assert!(OriginalMobileUploadOwner::capture("", "").is_err());
        assert!(OriginalMobileUploadOwner::capture(&"a".repeat(64), &"B".repeat(64)).is_err());
        assert!(OriginalMobileUploadOwner::capture(&"g".repeat(64), &"a".repeat(64)).is_err());
    }
}
