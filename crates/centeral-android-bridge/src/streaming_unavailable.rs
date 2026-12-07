//! Keep the private Java ABI available when the embedded viewer is not built.
#![deny(unsafe_code)]

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jbyteArray, jlong, jstring};
use jni::{Env, EnvUnowned};

const UNAVAILABLE: &str = "The embedded desktop viewer is unavailable in this build.";

// No handle can exist in this process. Start, owner-bound status, controller
// actions and stop use the existing JNI exception path for unavailable owners.
macro_rules! unavailable_operation {
    ($lifetime:lifetime, $name:ident, $($argument:ty),+) => {
        #[expect(unsafe_code, reason = "Required JNI symbol export; implementation uses safe JNI APIs")]
        #[unsafe(no_mangle)]
        pub extern "system" fn $name<$lifetime>(mut env: EnvUnowned<$lifetime>, _: JClass<$lifetime>, $(_: $argument),+) -> jstring {
            #[forbid(unsafe_code)]
            let operation = |env: &mut Env<$lifetime>| super::java_string(env, Err(UNAVAILABLE.into()));
            super::jni_entry(&mut env, operation)
        }
    };
}

unavailable_operation!(
    'a,
    Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopStart,
    JString<'a>,
    jlong,
    jlong,
    JString<'a>
);
unavailable_operation!(
    'a,
    Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopStatus,
    JString<'a>
);
unavailable_operation!(
    'a,
    Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopKeyframe,
    JString<'a>
);
unavailable_operation!(
    'a,
    Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopInput,
    JString<'a>,
    JString<'a>
);
unavailable_operation!(
    'a,
    Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopControl,
    JString<'a>,
    jboolean
);
unavailable_operation!(
    'a,
    Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopStop,
    JString<'a>
);

fn acknowledge_absent(handle: &str) -> Result<String, String> {
    // Acknowledgement is idempotent even when the receipt is already absent.
    // It does not certify that a previously unknown handle stopped or joined.
    if handle.len() != 64 || !handle.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Desktop session handle is invalid".into());
    }
    Ok(r#"{"acknowledged":true}"#.into())
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopAcknowledgeStop<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    handle: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result =
            super::rust_string(env, &handle).and_then(|handle| acknowledge_absent(&handle));
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_desktop_NativeDesktopBridge_nativeDesktopPollFrame<
    'a,
>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    _: JString<'a>,
) -> jbyteArray {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| -> jni::errors::Result<jbyteArray> {
        // A null with no exception means a valid session currently has no frame.
        let _ = super::java_string(env, Err(UNAVAILABLE.into()));
        Ok(std::ptr::null_mut())
    };
    env.with_env(operation)
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_acknowledgement_requires_a_well_formed_handle_and_never_claims_join() {
        let handle = "Ab".repeat(32);
        assert_eq!(
            acknowledge_absent(&handle).unwrap(),
            r#"{"acknowledged":true}"#
        );
        assert!(acknowledge_absent("missing").is_err());
        assert!(acknowledge_absent(&"gg".repeat(32)).is_err());
    }
}
