//! Dedicated Android-only private JNI entry subset. The factory allocates a
//! nonreused native original serial before any native host effect; actual
//! ensure uses that exact serial once. No generic request, Java native ptr,
//! supplied path, target, peer, or replacement-owner fallback.
#![deny(unsafe_code)]

use super::myfm_upload_owner::{OriginalFgsOwnerAttempt, OriginalMobileUploadOwner};
use jni::{
    Env, EnvUnowned,
    objects::{JObject, JString},
    sys::{jboolean, jint, jlong, jstring},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
};

const MAX_CONCURRENT_ORIGINALS: usize = 64;
type Registry = BTreeMap<u64, Arc<OriginalFgsOwnerAttempt>>;
fn registry() -> &'static Mutex<Registry> {
    static ORIGINALS: OnceLock<Mutex<Registry>> = OnceLock::new();
    ORIGINALS.get_or_init(|| Mutex::new(BTreeMap::new()))
}
fn denied() -> String {
    "Original Android upload factory unavailable".into()
}
fn handle(value: jlong) -> Result<u64, String> {
    u64::try_from(value)
        .ok()
        .filter(|v| *v != 0)
        .ok_or_else(denied)
}
fn original(value: jlong) -> Result<Arc<OriginalFgsOwnerAttempt>, String> {
    registry()
        .lock()
        .map_err(|_| denied())?
        .get(&handle(value)?)
        .cloned()
        .ok_or_else(denied)
}
fn fixed(env: &mut Env<'_>, value: &JString<'_>) -> Result<String, String> {
    if value.is_null()
        || env
            .call_method(value, jni::jni_str!("length"), jni::jni_sig!("()I"), &[])
            .and_then(|v| v.i())
            .map_err(|_| denied())?
            != 64
    {
        return Err(denied());
    }
    let value = super::rust_string(env, value).map_err(|_| denied())?;
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(denied());
    }
    Ok(value)
}

/// UI-safe scalar exact generation CAS only. No registry, JNI call, runtime,
/// lock or filesystem. Old generations never stop a successor.
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI symbol; body is safe Rust")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeStopHandle_nativeRequestStop<
    'a,
>(
    _: EnvUnowned<'a>,
    _: JObject<'a>,
    slot: jint,
    generation: jlong,
) -> jboolean {
    match (u32::try_from(slot), u64::try_from(generation)) {
        (Ok(slot), Ok(generation)) => {
            super::myfm_upload_owner::request_stop_slot(slot, generation) as jboolean
        }
        _ => false,
    }
}

// Allocation has no native host publication effect. Any uncertain receipt is
// recovered by read-only status for the original immutable tuple; never repeat
// allocation or use a new nonce for a lost receipt.
fn allocation(
    env: &mut Env<'_>,
    account: &JString<'_>,
    generation: &JString<'_>,
    account_generation: jlong,
    nonce: &JString<'_>,
    uid: jint,
    epoch: &JString<'_>,
    create: bool,
) -> Result<String, String> {
    let (account, generation, nonce, epoch) = (
        fixed(env, account)?,
        fixed(env, generation)?,
        fixed(env, nonce)?,
        fixed(env, epoch)?,
    );
    let account_generation = u64::try_from(account_generation)
        .ok()
        .filter(|v| *v != 0)
        .ok_or_else(denied)?;
    let uid = u32::try_from(uid)
        .ok()
        .filter(|v| *v != 0)
        .ok_or_else(denied)?;
    if create {
        // Only actual current MobileRuntime account+generation may allocate.
        // No path or provider selection from Java.
        OriginalMobileUploadOwner::capture(&account, &generation)?;
    }
    let mut all = registry().lock().map_err(|_| denied())?;
    let matched = all.values().find(|a| {
        a.matches(
            &account,
            &generation,
            account_generation,
            &nonce,
            uid,
            &epoch,
        )
    });
    if !create {
        return Ok(matched.map(|a| a.serial().to_string()).unwrap_or_default());
    }
    // FGS ownerNonce is stable across actual account/provider transitions.
    // Exact original tuple uniqueness, not a lifetime nonce tombstone.
    if matched.is_some() || all.len() >= MAX_CONCURRENT_ORIGINALS {
        return Err(denied());
    }
    let attempt = Arc::new(OriginalFgsOwnerAttempt::new(
        &account,
        &generation,
        account_generation,
        &nonce,
        uid,
        &epoch,
    )?);
    let serial = attempt.serial();
    if serial > jlong::MAX as u64 || all.contains_key(&serial) {
        return Err(denied());
    }
    all.insert(serial, attempt);
    Ok(serial.to_string())
}

macro_rules! factory_entry {
    ($name:ident,$create:expr) => {
        #[cfg_attr(
            not(feature = "android-release-pruned-jni"),
            expect(unsafe_code, reason = "Required dedicated JNI symbol; body uses safe JNI APIs")
        )]
        #[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
        pub extern "system" fn $name<'a>(
            mut env: EnvUnowned<'a>,
            _: JObject<'a>,
            account: JString<'a>,
            generation: JString<'a>,
            account_generation: jlong,
            nonce: JString<'a>,
            uid: jint,
            epoch: JString<'a>,
        ) -> jstring {
            super::jni_entry(&mut env, |env| {
                let result = allocation(
                    env,
                    &account,
                    &generation,
                    account_generation,
                    &nonce,
                    uid,
                    &epoch,
                    $create,
                );
                super::java_string(env, result)
            })
        }
    };
}
factory_entry!(
    Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeAllocate,
    true
);
factory_entry!(
    Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeAllocationStatus,
    false
);

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI symbol; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeEnsure<'a>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    context: JObject<'a>,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = original(serial).and_then(|attempt| {
            let actor = attempt.ensure_actor(env, &context)?;
            installed_receipt(serial, &actor)
        });
        super::java_string(env, result)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI symbol; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeReviewTargets<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = original(serial)
            .and_then(|attempt| attempt.retained_actor())
            .and_then(|actor| actor.review_targets())
            .and_then(|bytes| String::from_utf8(bytes).map_err(|_| denied()));
        super::java_string(env, result)
    })
}

fn installed_receipt(
    serial: jlong,
    actor: &super::myfm_upload_owner::OriginalMyFmReviewActor,
) -> Result<String, String> {
    let (slot, generation) = actor.stop_handle();
    let identity = actor
        .original_executor()
        .block_on(actor.host_actor().original_join_status())?;
    if identity.owner_attempt_serial != positive(serial)?
        || identity.service_instance.len() != 32
        || !identity
            .service_instance
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(denied());
    }
    Ok(format!(
        "{serial}:{slot}:{generation}:{}",
        identity.service_instance
    ))
}
// Status only: does not bind an unentered original if the first result was
// lost before mutation. A retired actor receipt remains original cleanup data.
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI symbol; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeEnsureStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = original(serial)
            .and_then(|attempt| attempt.retained_actor())
            .and_then(|actor| installed_receipt(serial, &actor));
        super::java_string(env, result)
    })
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI symbol; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeCancelUnentered<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = original(serial).and_then(|attempt| {
            attempt.cancel_unentered()?;
            let mut all = registry().lock().map_err(|_| denied())?;
            let key = handle(serial)?;
            if all
                .get(&key)
                .is_none_or(|current| !Arc::ptr_eq(current, &attempt))
            {
                return Err(denied());
            }
            all.remove(&key);
            Ok("never_entered".into())
        });
        super::java_string(env, result)
    })
}
// Not a joined receipt: keep every original in the registry until actual
// native endpoint/worker and durable retirement reconciliation proves release.
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI symbol; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeStopAdmission<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = original(serial)
            .and_then(|attempt| attempt.retained_actor())
            .and_then(|actor| actor.stop_host_admission())
            .map(|_| "admission_stopped".to_owned());
        super::java_string(env, result)
    })
}

// The native actor reference is retrieved only by its exact nonreused factory
// handle. Helpers below share error and decoding policy, never a dispatch
// operation name or generic SDK invocation.
use centeral::service::{
    AndroidUploadNativeEvent, AndroidUploadObservationOutcome, AndroidUploadObservedGrant,
    AndroidUploadOwnerJoinReceipt, AndroidUploadSessionEvent, SessionSettlementReceipt,
};
use centeral_sdk::{android_upload_only::ReviewRequest, live_folder_upload::UploadProfile};
use jni::{objects::JByteArray, sys::jbyteArray};
use serde::Deserialize;
use sha2::{Digest, Sha256};

fn entry<'a>(
    env: &mut EnvUnowned<'a>,
    serial: jlong,
    call: impl FnOnce(
        &mut Env<'a>,
        &super::myfm_upload_owner::OriginalMyFmReviewActor,
    ) -> Result<String, String>,
) -> jstring {
    super::jni_entry(env, |env| {
        let result = original(serial)
            .and_then(|a| a.retained_actor())
            .and_then(|actor| call(env, &actor))
            .map_err(|_| denied());
        super::java_string(env, result)
    })
}
fn bounded_text(env: &mut Env<'_>, value: &JString<'_>, max: usize) -> Result<String, String> {
    if value.is_null() {
        return Err(denied());
    }
    let count = env
        .call_method(value, jni::jni_str!("length"), jni::jni_sig!("()I"), &[])
        .and_then(|v| v.i())
        .map_err(|_| denied())?;
    if count < 0 || count as usize > max {
        return Err(denied());
    }
    let text = super::rust_string(env, value).map_err(|_| denied())?;
    if text.len() > max {
        return Err(denied());
    }
    Ok(text)
}
fn bytes(
    env: &mut Env<'_>,
    value: &JByteArray<'_>,
    min: usize,
    max: usize,
) -> Result<Vec<u8>, String> {
    let n = env.get_array_length(value).map_err(|_| denied())? as usize;
    if n < min || n > max {
        return Err(denied());
    }
    let raw = env.convert_byte_array(value).map_err(|_| denied())?;
    if raw.len() != n {
        return Err(denied());
    }
    Ok(raw)
}
fn positive(v: jlong) -> Result<u64, String> {
    handle(v)
}
fn raw_hex(value: &str) -> Result<[u8; 32], String> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(denied());
    }
    hex::decode(value)
        .ok()
        .and_then(|x| x.try_into().ok())
        .ok_or_else(denied)
}
fn proof(
    env: &mut Env<'_>,
    revision: jlong,
    digest: &JString<'_>,
) -> Result<(u64, [u8; 32]), String> {
    Ok((positive(revision)?, raw_hex(&fixed(env, digest)?)?))
}
fn parse<T: serde::de::DeserializeOwned>(
    env: &mut Env<'_>,
    raw: &JString<'_>,
    max: usize,
) -> Result<T, String> {
    serde_json::from_str(&bounded_text(env, raw, max)?).map_err(|_| denied())
}
fn wire_result<T: serde::Serialize>(value: T) -> Result<String, String> {
    let raw = serde_json::to_string(&value).map_err(|_| denied())?;
    if raw.len() > 262144 {
        return Err(denied());
    }
    Ok(raw)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedGrant {
    draft: String,
    grant: String,
    approval: ReviewRequest,
    root_identity: String,
    package: String,
    signer: String,
    uid: u32,
    install_epoch: String,
}
impl ObservedGrant {
    fn into_actual(self) -> Result<AndroidUploadObservedGrant, String> {
        for value in [
            &self.draft,
            &self.grant,
            &self.root_identity,
            &self.signer,
            &self.install_epoch,
        ] {
            raw_hex(value)?;
        }
        self.approval.validate().map_err(|_| denied())?;
        if self.package != "app.itsmesamey.myfm"
            || self.signer != "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
            || self.uid == 0
            || self.draft == self.grant
            || self.draft == self.root_identity
            || self.grant == self.root_identity
        {
            return Err(denied());
        }
        Ok(AndroidUploadObservedGrant {
            draft: self.draft,
            grant: self.grant,
            approval: self.approval,
            root_identity: self.root_identity,
            package: self.package,
            signer: self.signer,
            uid: self.uid,
            install_epoch: self.install_epoch,
        })
    }
}
fn observed(env: &mut Env<'_>, raw: &JString<'_>) -> Result<AndroidUploadObservedGrant, String> {
    parse::<ObservedGrant>(env, raw, 16384)?.into_actual()
}
fn observed_after(env: &mut Env<'_>, raw: &JString<'_>) -> Option<AndroidUploadObservedGrant> {
    // Invalid/stale post-effect observations may never authorize output, but
    // cannot prevent retaining the original actual joined lease/reply.
    observed(env, raw).ok()
}
fn approval(env: &mut Env<'_>, raw: &JString<'_>) -> Result<ReviewRequest, String> {
    let value = parse::<ReviewRequest>(env, raw, 8192)?;
    value.validate().map_err(|_| denied())?;
    Ok(value)
}
fn outcome(
    env: &mut Env<'_>,
    raw: &JString<'_>,
) -> Result<AndroidUploadObservationOutcome, String> {
    match bounded_text(env, raw, 16)?.as_str() {
        "committed" => Ok(AndroidUploadObservationOutcome::Committed),
        "rejected" => Ok(AndroidUploadObservationOutcome::Rejected),
        "unresolved" => Ok(AndroidUploadObservationOutcome::Unresolved),
        _ => Err(denied()),
    }
}
fn done() -> Result<String, String> {
    Ok("ok".into())
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativePrepareReview<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    draft: JString<'a>,
    target: JString<'a>,
    profile: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.require_current()?;
        let draft = fixed(env, &draft)?;
        let target = fixed(env, &target)?;
        let profile = parse::<UploadProfile>(env, &profile, 1024)?;
        wire_result(actor.prepare_review(&draft, &target, profile)?)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeReviewStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    draft: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        wire_result(actor.review_status(&fixed(env, &draft)?)?)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeFinalizeReview<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    actual: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.require_current()?;
        wire_result(actor.finalize_review(observed(env, &actual)?)?)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeRegistrationStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    actual: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        wire_result(actor.registration_status(observed(env, &actual)?)?)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeSubmitObservation<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    ticket: JString<'a>,
    actual: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.require_current()?;
        let raw = parse::<Vec<ObservedGrant>>(env, &actual, 262144)?;
        if raw.len() > 16 {
            return Err(denied());
        }
        let actual = raw
            .into_iter()
            .map(ObservedGrant::into_actual)
            .collect::<Result<Vec<_>, _>>()?;
        wire_result(actor.submit_observation(&fixed(env, &ticket)?, actual)?)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeRejectObservation<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    ticket: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        wire_result(actor.reject_observation(&fixed(env, &ticket)?)?)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeObservationStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    ticket: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        wire_result(actor.observation_status(&fixed(env, &ticket)?)?)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeAcknowledgeObservation<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    ticket: JString<'a>,
    status: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.acknowledge_observation(&fixed(env, &ticket)?, outcome(env, &status)?)?;
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeWithdrawReview<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    draft: JString<'a>,
    grant: JString<'a>,
    root: JString<'a>,
    approved: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let (draft, grant, root) = (fixed(env, &draft)?, fixed(env, &grant)?, fixed(env, &root)?);
        let approval = approval(env, &approved)?;
        wire_result(
            actor.original_executor().block_on(
                actor
                    .host_actor()
                    .withdraw_review(&draft, &grant, &root, &approval),
            )?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeWithdrawalStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    draft: JString<'a>,
    grant: JString<'a>,
    root: JString<'a>,
    approved: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let (draft, grant, root) = (fixed(env, &draft)?, fixed(env, &grant)?, fixed(env, &root)?);
        let approval = approval(env, &approved)?;
        wire_result(
            actor.original_executor().block_on(
                actor
                    .host_actor()
                    .withdrawal_status(&draft, &grant, &root, &approval),
            )?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeRetirePendingReview<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    draft: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let draft = fixed(env, &draft)?;
        actor
            .original_executor()
            .block_on(actor.host_actor().retire_pending_review(&draft))?;
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeAdmitOpen<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    actual: JString<'a>,
    revision: jlong,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.require_current()?;
        let attempt = fixed(env, &attempt)?;
        let actual = observed(env, &actual)?;
        let (revision, digest) = proof(env, revision, &digest)?;
        actor.original_executor().block_on(
            actor
                .host_actor()
                .admit_open(&attempt, actual, revision, digest),
        )?;
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeObserveJoinedOpen<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    lease: JString<'a>,
    after: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.host_actor().observe_joined_open(
            &fixed(env, &attempt)?,
            fixed(env, &lease)?,
            observed_after(env, &after),
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativePublishJoinedOpen<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    revision: jlong,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let attempt = fixed(env, &attempt)?;
        let (revision, digest) = proof(env, revision, &digest)?;
        wire_result(
            actor.original_executor().block_on(
                actor
                    .host_actor()
                    .publish_joined_open(&attempt, revision, digest),
            )?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeAdmitWork<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    request: jlong,
    sequence: jlong,
    actual: JString<'a>,
    revision: jlong,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.require_current()?;
        let attempt = fixed(env, &attempt)?;
        let actual = observed(env, &actual)?;
        let (revision, digest) = proof(env, revision, &digest)?;
        actor
            .original_executor()
            .block_on(actor.host_actor().admit_work(
                &attempt,
                positive(request)?,
                positive(sequence)?,
                actual,
                revision,
                digest,
            ))?;
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeObserveJoinedWork<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    request: jlong,
    sequence: jlong,
    raw: JByteArray<'a>,
    after: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let raw = bytes(env, &raw, 1, 65536)?;
        actor.host_actor().observe_joined_work(
            &fixed(env, &attempt)?,
            positive(request)?,
            positive(sequence)?,
            &raw,
            observed_after(env, &after),
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativePublishJoinedWork<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    request: jlong,
    sequence: jlong,
    revision: jlong,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let attempt = fixed(env, &attempt)?;
        let (revision, digest) = proof(env, revision, &digest)?;
        wire_result(
            actor
                .original_executor()
                .block_on(actor.host_actor().publish_joined_work(
                    &attempt,
                    positive(request)?,
                    positive(sequence)?,
                    revision,
                    digest,
                ))?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeRetireSession<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        actor.host_actor().retire_session(&fixed(env, &attempt)?)?;
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeRetireSetup<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let attempt = fixed(env, &attempt)?;
        wire_result(
            actor
                .original_executor()
                .block_on(actor.host_actor().retire_setup(&attempt))?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeObserveRetirement<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    raw: JByteArray<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let raw = bytes(env, &raw, 1, 8192)?;
        actor
            .host_actor()
            .observe_retirement(&fixed(env, &attempt)?, &raw)
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeMayAcknowledgeRetirement<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    revision: jlong,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let attempt = fixed(env, &attempt)?;
        let (revision, digest) = proof(env, revision, &digest)?;
        wire_result(
            actor.original_executor().block_on(
                actor
                    .host_actor()
                    .may_acknowledge_retirement(&attempt, revision, digest),
            )?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeMayAcknowledgeOpenNotAdmitted<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    revision: jlong,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let attempt = fixed(env, &attempt)?;
        let (revision, digest) = proof(env, revision, &digest)?;
        wire_result(
            actor.original_executor().block_on(
                actor
                    .host_actor()
                    .may_acknowledge_open_not_admitted(&attempt, revision, digest),
            )?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeConfirmRetirementAck<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let (attempt, digest) = (fixed(env, &attempt)?, fixed(env, &digest)?);
        actor
            .original_executor()
            .block_on(actor.host_actor().confirm_retirement_ack(&attempt, &digest))?;
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeConfirmOpenNotAdmittedAck<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    digest: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let (attempt, digest) = (fixed(env, &attempt)?, fixed(env, &digest)?);
        actor.original_executor().block_on(
            actor
                .host_actor()
                .confirm_open_not_admitted_ack(&attempt, &digest),
        )?;
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeObserveOpenNotAdmitted<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
    grant: JString<'a>,
    binding: JByteArray<'a>,
    payload: JByteArray<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let (attempt, grant) = (fixed(env, &attempt)?, fixed(env, &grant)?);
        let binding = bytes(env, &binding, 1, 8192)?;
        let payload = bytes(env, &payload, 96, 96)?;
        let mut exact = Vec::with_capacity(96);
        exact.extend_from_slice(&raw_hex(&grant)?);
        exact.extend_from_slice(&raw_hex(&attempt)?);
        exact.extend_from_slice(&Sha256::digest(&binding));
        if exact != payload {
            return Err(denied());
        }
        let actual = actor
            .host_actor()
            .observe_open_not_admitted(&attempt, &grant, &binding)?;
        if actual != exact {
            return Err(denied());
        }
        done()
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeJoinOriginalOwner<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        wire_result(
            actor
                .original_executor()
                .block_on(actor.host_actor().join_original_owner())?,
        )
    })
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeOriginalJoinStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        wire_result(
            actor
                .original_executor()
                .block_on(actor.host_actor().original_join_status())?,
        )
    })
}

// Explicit binary native session poll: no decimal array or hex payload
// amplification. Tag1 Open, tag2 Work, tag3 Retire; empty means no event.
// The exact original attempt and bounded typed command are retained in core.
fn encode_session(event: Option<AndroidUploadSessionEvent>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    match event {
        None => {}
        Some(AndroidUploadSessionEvent::Open(value)) => {
            if value.binding.is_empty() || value.binding.len() > 8192 {
                return Err(denied());
            }
            out.push(1);
            out.extend_from_slice(&raw_hex(&value.attempt)?);
            out.extend_from_slice(&raw_hex(&value.grant)?);
            out.extend_from_slice(&(value.binding.len() as u32).to_be_bytes());
            out.extend_from_slice(&value.binding);
        }
        Some(AndroidUploadSessionEvent::Work(value)) => {
            let chunk = value.chunk.as_deref().unwrap_or_default();
            if value.request_id == 0
                || value.sequence == 0
                || value.request_id > jlong::MAX as u64
                || value.sequence > jlong::MAX as u64
                || value.metadata.is_empty()
                || value.metadata.len() > 8192
                || chunk.len() > 65503
                || value.chunk.as_ref().is_some_and(|v| v.is_empty())
            {
                return Err(denied());
            }
            out.push(2);
            out.extend_from_slice(&raw_hex(&value.attempt)?);
            out.extend_from_slice(&value.request_id.to_be_bytes());
            out.extend_from_slice(&value.sequence.to_be_bytes());
            out.extend_from_slice(&raw_hex(&value.fingerprint)?);
            out.extend_from_slice(&(value.metadata.len() as u32).to_be_bytes());
            out.extend_from_slice(&(chunk.len() as u32).to_be_bytes());
            out.extend_from_slice(&value.metadata);
            out.extend_from_slice(chunk);
        }
        Some(AndroidUploadSessionEvent::Retire { attempt }) => {
            out.push(3);
            out.extend_from_slice(&raw_hex(&attempt)?);
        }
        Some(AndroidUploadSessionEvent::RetireSetup { attempt }) => {
            out.push(4);
            out.extend_from_slice(&raw_hex(&attempt)?);
        }
    }
    Ok(out)
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeNext<'a>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    deadline_millis: jlong,
) -> jbyteArray {
    env.with_env(|env| -> jni::errors::Result<jbyteArray> {
        let result = original(serial)
            .and_then(|a| a.retained_actor())
            .and_then(|actor| {
                actor.require_current()?;
                let deadline = positive(deadline_millis)?;
                if deadline > 1000 {
                    return Err(denied());
                }
                match actor
                    .original_executor()
                    .block_on(actor.host_actor().next(deadline))?
                {
                    None => Ok(Vec::new()),
                    Some(AndroidUploadNativeEvent::Session(event)) => encode_session(Some(event)),
                    Some(AndroidUploadNativeEvent::Observation(event)) => {
                        let json = wire_result(event)?;
                        let mut bytes = Vec::with_capacity(1 + json.len());
                        bytes.push(5);
                        bytes.extend_from_slice(json.as_bytes());
                        Ok(bytes)
                    }
                }
            });
        match result {
            Ok(raw) => env.byte_array_from_slice(&raw).map(JByteArray::into_raw),
            Err(_) => {
                super::java_string(env, Err(denied()));
                Ok(std::ptr::null_mut())
            }
        }
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeSessionSettlementStatus<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    attempt: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let attempt = fixed(env, &attempt)?;
        wire_result(
            actor
                .original_executor()
                .block_on(actor.host_actor().session_settlement_status(&attempt))?,
        )
    })
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeAcknowledgeSessionSettlement<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    receipt: JString<'a>,
) -> jstring {
    entry(&mut env, serial, |env, actor| {
        let exact = parse::<SessionSettlementReceipt>(env, &receipt, 8192)?;
        actor
            .original_executor()
            .block_on(actor.host_actor().acknowledge_session_settlement(&exact))?;
        done()
    })
}

// Only discard the native registry slot after the exact original actual
// join receipt has all four separate facts true. No durable journal removal.
#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct JoinWire {
    owner_attempt_serial: u64,
    service_instance: String,
    android_generation: String,
    account_generation: u64,
    fgs_nonce: String,
    admission_stopped: bool,
    native_workers_joined: bool,
    all_acks_settled: bool,
    endpoint_detached: bool,
}
impl From<AndroidUploadOwnerJoinReceipt> for JoinWire {
    fn from(v: AndroidUploadOwnerJoinReceipt) -> Self {
        Self {
            owner_attempt_serial: v.owner_attempt_serial,
            service_instance: v.service_instance,
            android_generation: v.android_generation,
            account_generation: v.account_generation,
            fgs_nonce: v.fgs_nonce,
            admission_stopped: v.admission_stopped,
            native_workers_joined: v.native_workers_joined,
            all_acks_settled: v.all_acks_settled,
            endpoint_detached: v.endpoint_detached,
        }
    }
}
#[cfg_attr(
    not(feature = "android-release-pruned-jni"),
    expect(unsafe_code, reason = "Required dedicated JNI export; body uses safe JNI APIs")
)]
#[cfg_attr(not(feature = "android-release-pruned-jni"), unsafe(no_mangle))]
pub extern "system" fn Java_com_smallthingz_centeral_MyFmUploadNativeActorEntry_nativeReleaseJoinedOwner<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JObject<'a>,
    serial: jlong,
    receipt: JString<'a>,
) -> jstring {
    super::jni_entry(&mut env, |env| {
        let result = (|| {
            let requested = parse::<JoinWire>(env, &receipt, 8192)?;
            let key = handle(serial)?;
            if requested.owner_attempt_serial != key
                || !requested.admission_stopped
                || !requested.native_workers_joined
                || !requested.all_acks_settled
                || !requested.endpoint_detached
            {
                return Err(denied());
            }
            // An absent mapping is just local registry absence, never
            // external ACK or native joined evidence. Kotlin must already
            // retain verified exact original actual join receipt before call.
            let attempt = {
                let all = registry().lock().map_err(|_| denied())?;
                match all.get(&key) {
                    Some(a) => a.clone(),
                    None => return Ok("absent".to_owned()),
                }
            };
            let actor = attempt.retained_actor()?;
            let actual = JoinWire::from(
                actor
                    .original_executor()
                    .block_on(actor.host_actor().original_join_status())?,
            );
            if actual != requested {
                return Err(denied());
            }
            let mut all = registry().lock().map_err(|_| denied())?;
            if all
                .get(&key)
                .is_none_or(|current| !Arc::ptr_eq(current, &attempt))
            {
                return Err(denied());
            }
            all.remove(&key);
            Ok("released".to_owned())
        })();
        super::java_string(env, result)
    })
}
