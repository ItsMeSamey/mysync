//! Typed Android writes reuse the ordinary generation-bound SessionWrite path.
use centeral_sdk::protocol::Request;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};

// This additive entry is sized for one existing file-transfer frame. Larger
// generic SessionWrite requests retain the unchanged JSON entry point.
pub(super) const MAX_BYTES: usize = centeral_sdk::file_transfer::MAX_FRAME_BYTES;

#[derive(Default)]
pub(super) struct FilesClients {
    normal: tokio::sync::OnceCell<centeral_sdk::Client>,
    qa: tokio::sync::OnceCell<centeral_sdk::Client>,
}

impl FilesClients {
    pub(super) fn for_request(
        &self,
        app: &str,
        request: &Request,
    ) -> Option<&tokio::sync::OnceCell<centeral_sdk::Client>> {
        let cell = match app {
            "com.smallthingz.centeral.files" => &self.normal,
            "com.smallthingz.centeral.files.qa" => &self.qa,
            _ => return None,
        };
        let Request::SessionWrite {
            session_id,
            payload,
        } = request
        else {
            return None;
        };
        centeral_sdk::compact_session_write_eligible(app, session_id, payload.len()).then_some(cell)
    }
}

pub(super) fn bounded_request(
    session_id: String,
    length: usize,
    read: impl FnOnce() -> Result<Vec<u8>, String>,
) -> Result<Request, String> {
    if length > MAX_BYTES {
        return Err("Session write exceeds the typed JNI frame limit".into());
    }
    let payload = read()?;
    if payload.len() != length {
        return Err("Session write byte count changed during JNI conversion".into());
    }
    Ok(Request::SessionWrite {
        session_id,
        payload,
    })
}

#[expect(
    unsafe_code,
    reason = "Required JNI symbol export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeSessionWriteForOwner<
    'caller,
>(
    mut env: EnvUnowned<'caller>,
    _: JClass<'caller>,
    app_id: JString<'caller>,
    session_id: JString<'caller>,
    payload: JByteArray<'caller>,
    expected_account: JString<'caller>,
    expected_provider_generation: JString<'caller>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'caller>| {
        let result = (|| {
            // Check before allocating a Rust copy. Java byte values are opaque
            // octets; convert_byte_array preserves their complete bit patterns.
            let length = payload.len(env).map_err(|error| error.to_string())?;
            if length > MAX_BYTES {
                return Err("Session write exceeds the typed JNI frame limit".into());
            }
            let app_id = super::rust_string(env, &app_id)?;
            let session_id = super::rust_string(env, &session_id)?;
            let account = super::rust_string(env, &expected_account)?;
            let generation = super::rust_string(env, &expected_provider_generation)?;
            let request = bounded_request(session_id, length, || {
                env.convert_byte_array(&payload)
                    .map_err(|error| error.to_string())
            })?;
            // Preserve exact account/provider capture, shutdown fence, pinned
            // SDK endpoint and ordinary service authorization. No direct dispatch
            // or retry is introduced; a failed write may already be delivered.
            super::mobile_request_for_owner_with_encoding(
                super::mobile(),
                app_id,
                request,
                &account,
                &generation,
                super::WireEncoding::TypedFilesWrite,
            )?
            .json()
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
