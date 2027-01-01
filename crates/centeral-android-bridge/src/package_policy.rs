//! JNI boundary for trusted Binder-resolved package principals, not caller extras.
#![deny(unsafe_code)]
use centeral::service::{
    LocalIntegrationController, LocalIntegrationPolicy, LocalPackageAuthorization,
};
use centeral_sdk::protocol::{
    ACCOUNT_ONLY_RESOURCE_ID_PREFIX, ACCOUNT_ONLY_RESOURCE_SCOPE_KEY,
    ACCOUNT_ONLY_RESOURCE_SCOPE_V1, Request, ResourceKind, Response,
};
use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};
use serde_json::json;
const MAX_POLICY_BYTES: usize = 2 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
pub(super) fn parse<T: serde::de::DeserializeOwned>(raw: &str, limit: usize) -> Result<T, String> {
    if raw.len() > limit {
        return Err("Package request exceeds boundary limit".into());
    }
    serde_json::from_str(raw).map_err(|_| "Invalid typed package request".into())
}
fn parse_request(raw: &str) -> Result<Request, String> {
    if raw.len() > MAX_REQUEST_BYTES {
        return Err("Package request exceeds boundary limit".into());
    }
    centeral_sdk::decode_request_json(raw).map_err(|_| "Invalid typed package request".into())
}
pub(super) fn owner(
    account: &str,
    generation: &str,
) -> Result<(super::MobileRequest, LocalIntegrationController), String> {
    if account.len() != 64
        || !account
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || generation.len() != 64
    {
        return Err("Invalid package Provider binding".into());
    }
    let mut guard = super::runtime_slot::lock_for_request(super::mobile(), &super::MOBILE_LIFECYCLE)
        .map_err(|_| "Mobile Provider unavailable")?;
    let mobile = guard.as_mut().ok_or("Centeral has not been bootstrapped")?;
    let context = mobile
        .request_context_for_account(account)?
        .ok_or("Package account changed")?;
    if context.provider_generation != generation
        || *context.shutdown.borrow()
        || context.shutdown.has_changed().is_err()
    {
        return Err("Original package Provider changed or stopped".into());
    }
    let controller = mobile
        .provider
        .as_ref()
        .ok_or("Provider is not running")?
        .local_integration_controller();
    Ok((context, controller))
}
fn apply(account: &str, generation: &str, raw: &str) -> Result<String, String> {
    let policy: LocalIntegrationPolicy = parse(raw, MAX_POLICY_BYTES)?;
    // Old revoked policies remain revocable, but no active legacy/broad
    // alias grant or unsupported local resume may enter this mobile path.
    if matches!(policy.package_name.as_str(), "app.itsmesamey.mypass" | "dev.mypass" | "org.smallthingz.mypass")
        && !policy.scopes.is_empty()
    {
        super::passwords_policy::check_principal(&policy.principal())?;
        if !LocalIntegrationController::valid_mobile_passwords_grant(&policy) {
            return Err("Passwords require the dedicated reviewed login scope".into());
        }
    }
    if policy.account_id != account {
        return Err("Package policy account mismatch".into());
    }
    let (context, controller) = owner(account, generation)?;
    match context.runtime.block_on(controller.apply(policy)) {
        Ok(revision)=>Ok(json!({"result":"local_integration_policy","data":{"revision":revision},"provider_generation":context.provider_generation}).to_string()),
        Err(response)=>super::response_json_with_generation(&response,None),
    }
}
fn request(
    raw: &str,
    account: &str,
    generation: &str,
    authorization: &str,
) -> Result<String, String> {
    let request = parse_request(raw)?;
    let authorization: LocalPackageAuthorization = parse(authorization, MAX_POLICY_BYTES)?;
    if matches!(authorization.principal.package_name.as_str(), "app.itsmesamey.mykb" | "dev.mykb" | "app.itsmesamey.mypass" | "dev.mypass" | "org.smallthingz.mypass") {
        return Err("Application requires its dedicated broker".into());
    }
    let (context, controller) = owner(account, generation)?;
    // The controller owns an actual request task; no select drops its future on
    // a policy change. Revocation/Provider retirement joins that original owner.
    let mut response =
        context
            .runtime
            .block_on(controller.request(account.into(), authorization, request));
    if response.get("result").and_then(serde_json::Value::as_str) != Some("error") {
        response
            .as_object_mut()
            .ok_or("Package response is not an object")?
            .insert(
                "provider_generation".into(),
                json!(context.provider_generation),
            );
    }
    Ok(response.to_string())
}
fn bootstrap(
    package: &str,
    raw: &str,
    account: Option<&str>,
    generation: Option<&str>,
) -> Result<String, String> {
    if matches!(package, "app.itsmesamey.mykb" | "dev.mykb" | "app.itsmesamey.mypass" | "dev.mypass" | "org.smallthingz.mypass") || package.is_empty() || package.len() > 255 || package.chars().any(char::is_control) {
        return Err("Invalid verified package".into());
    }
    let request = parse_request(raw)?;
    let account_private = match &request {
        Request::RegisterApp(registration) => !registration.display_name.trim().is_empty(),
        Request::RegisterResource(registration) => registration.id.starts_with(ACCOUNT_ONLY_RESOURCE_ID_PREFIX)
            && registration.kind == ResourceKind::KeyValue
            && registration.metadata.get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY).map(String::as_str)
                == Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1),
        Request::SealAppData { resource_id, .. }
        | Request::OpenAppData { resource_id, .. }
        | Request::KvGet { resource_id, .. }
        | Request::KvPut { resource_id, .. }
        | Request::KvDelete { resource_id, .. } => resource_id.starts_with(ACCOUNT_ONLY_RESOURCE_ID_PREFIX),
        _ => false,
    };
    if !matches!(request, Request::Ping | Request::GetIdentity | Request::ListDevices | Request::ListAppDataDevices)
        && !account_private
    {
        return Err("Package bootstrap permits only identity and current local device".into());
    }
    let current_device_only = matches!(request, Request::ListDevices);
    let mut response = match (account, generation) {
        (None, None) => {
            super::mobile_request_with_generation(super::mobile(), package.into(), request)?
        }
        (Some(account), None) => super::mobile_request_for_account_with_generation(
            super::mobile(),
            package.into(),
            request,
            account,
        )?,
        (Some(account), Some(generation)) => super::mobile_request_for_owner_with_generation(
            super::mobile(),
            package.into(),
            request,
            account,
            generation,
        )?,
        (None, Some(_)) => return Err("Provider generation requires its exact account".into()),
    };
    if current_device_only && let Response::Devices(devices) = &mut response.response {
        devices.retain(|device| device.current && !device.revoked);
    }
    response.json()
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeApplyPackagePolicy<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    policy: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            apply(
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
                &super::rust_string(env, &policy)?,
            )
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativeRequestForPackage<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    request_json: JString<'a>,
    account: JString<'a>,
    generation: JString<'a>,
    authorization: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            request(
                &super::rust_string(env, &request_json)?,
                &super::rust_string(env, &account)?,
                &super::rust_string(env, &generation)?,
                &super::rust_string(env, &authorization)?,
            )
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}
#[expect(
    unsafe_code,
    reason = "Required JNI export; implementation uses safe JNI APIs"
)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_smallthingz_centeral_RustBridge_nativePackageBootstrap<'a>(
    mut env: EnvUnowned<'a>,
    _: JClass<'a>,
    package: JString<'a>,
    request_json: JString<'a>,
    account: JString<'a>,
    generation: JString<'a>,
) -> jstring {
    #[forbid(unsafe_code)]
    let operation = |env: &mut Env<'a>| {
        let result = (|| {
            let account = if account.is_null() {
                None
            } else {
                Some(super::rust_string(env, &account)?)
            };
            let generation = if generation.is_null() {
                None
            } else {
                Some(super::rust_string(env, &generation)?)
            };
            bootstrap(
                &super::rust_string(env, &package)?,
                &super::rust_string(env, &request_json)?,
                account.as_deref(),
                generation.as_deref(),
            )
        })();
        super::java_string(env, result)
    };
    super::jni_entry(&mut env, operation)
}

#[cfg(test)]
mod request_boundary_tests {
    use super::*;

    #[test]
    fn typed_request_keeps_legacy_limit_and_error_projection() {
        for raw in [
            r#"{"operation":"ping"}"#,
            r#"{"operation":"register_app","display_name":"雪😀"}"#,
            r#"{"operation":"ping","operation":"ping"}"#,
            r#"{"operation":"register_app","display_name":"\uD800"}"#,
            r#"{"operation":"no_such_operation"}"#,
            r#"{"operation":"ping"} trailing"#,
        ] {
            assert_eq!(parse_request(raw), parse::<Request>(raw, MAX_REQUEST_BYTES));
        }
        let mut boundary = String::from(r#"{"operation":"ping"}"#);
        let remaining = MAX_REQUEST_BYTES - boundary.len();
        boundary.extend(std::iter::repeat_n(' ', remaining));
        assert_eq!(parse_request(&boundary), parse::<Request>(&boundary, MAX_REQUEST_BYTES));
        boundary.push(' ');
        assert_eq!(parse_request(&boundary), Err("Package request exceeds boundary limit".into()));
    }
}
