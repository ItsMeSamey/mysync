//! Owned normal restart integration. No DHT, phone, or foreign profile is used.
use super::*;
use centeral_sdk::protocol::{AppRegistration, Request, Response};
use std::path::Path;
use std::sync::Mutex;
use tokio::sync::watch;
const APP: &str = "owned.continuity.fixture";
const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn start(path: &Path) -> Result<super::super::MobileRuntime, String> {
    let mut mobile = super::super::MobileRuntime::new(path.to_path_buf())?;
    mobile.provider = Some(
        mobile
            .runtime
            .block_on(centeral::service::start_with_identity_at(
                path.join("data"),
                None,
                Some(ACCOUNT.into()),
                &mobile.endpoint_path,
            ))?,
    );
    mobile.provider_account = Some(ACCOUNT.into());
    mobile.request_shutdown = Some(watch::channel(false).0);
    Ok(mobile)
}
fn request(
    holder: &Mutex<Option<super::super::MobileRuntime>>,
    request: Request,
) -> Result<super::super::MobileResponse, String> {
    super::super::mobile_request_for_account_with_generation(holder, APP.into(), request, ACCOUNT)
}
#[test]
fn actual_native_normal_join_fences_exact_operation_and_never_infers_missing_proof() {
    let path = std::env::temp_dir().join(format!(
        "centeral-native-continuity-{}-{:032x}",
        std::process::id(),
        rand::random::<u128>()
    ));
    std::fs::create_dir(&path).unwrap();
    let holder = Mutex::new(None);
    let mut original_instance = None;
    let mut current_instance = None;
    let result = (|| -> Result<(), String> {
        *holder.lock().map_err(|_| "fixture holder poisoned")? = Some(start(&path)?);
        if !matches!(
            request(
                &holder,
                Request::RegisterApp(AppRegistration {
                    display_name: "Owned continuity".into(),
                    protocols: vec![]
                })
            )?
            .response,
            Response::App(_)
        ) {
            return Err("fixture registration failed".into());
        }
        let captured = request(&holder, Request::GetAppRegistrationBinding)?;
        let old_generation = captured
            .provider_generation
            .ok_or("original generation missing")?;
        let Response::AppRegistrationBinding(Some(expected)) = captured.response else {
            return Err("fixture binding missing".into());
        };
        original_instance = Some(expected.provider_instance.clone());
        let operation = SessionOperationId {
            namespace: format!("{:032x}", rand::random::<u128>()),
            sequence: 1,
        };
        let operation_json = serde_json::to_string(&operation).map_err(|e| e.to_string())?;
        let expected_json = serde_json::to_string(&expected).map_err(|e| e.to_string())?;
        if cancel_after_join_on(
            &holder,
            APP,
            &operation_json,
            &expected_json,
            ACCOUNT,
            &old_generation,
        )
        .is_ok()
        {
            return Err("live old Provider unexpectedly supplied join proof".into());
        }
        {
            let mut slot = holder.lock().map_err(|_| "fixture holder poisoned")?;
            let mobile = slot.as_mut().ok_or("original fixture missing")?;
            mobile.stop_provider()?;
            if mobile.endpoint_path.exists() {
                return Err("original endpoint remained after join".into());
            }
        }
        // This is a real new service load after the original native join boundary.
        *holder.lock().map_err(|_| "fixture holder poisoned")? = Some(start(&path)?);
        let current = request(&holder, Request::GetAppRegistrationBinding)?;
        let generation = current
            .provider_generation
            .ok_or("current generation missing")?;
        let Response::AppRegistrationBinding(Some(binding)) = current.response else {
            return Err("registration did not survive restart".into());
        };
        current_instance = Some(binding.provider_instance.clone());
        if binding.provider_instance == expected.provider_instance {
            return Err("fixture did not replace Provider".into());
        }
        if cancel_after_join_on(
            &holder,
            APP,
            &operation_json,
            &expected_json,
            ACCOUNT,
            &old_generation,
        )
        .is_ok()
        {
            return Err("stale native owner was accepted".into());
        }
        let raw = cancel_after_join_on(
            &holder,
            APP,
            &operation_json,
            &expected_json,
            ACCOUNT,
            &generation,
        )?;
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let parsed: Response = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let Response::AppUnregisterOperation(Some(record)) = parsed else {
            return Err("trusted fence did not return typed operation".into());
        };
        if record.operation_id != operation
            || record.expected != expected
            || record.decision_provider_instance != binding.provider_instance
            || value["data"]["closure_basis"]["kind"] != "joined_original_provider"
            || value["data"]["closure_basis"]["provider_instance"] != expected.provider_instance
            || value["data"]["outcome"]["kind"] != "cancelled"
        {
            return Err("fence receipt binding/provenance mismatch".into());
        }
        let read = request(
            &holder,
            Request::GetAppUnregisterOperation {
                operation_id: operation,
                expected_account: ACCOUNT.into(),
            },
        )?;
        if read.response != Response::AppUnregisterOperation(Some(record)) {
            return Err("durable fence did not round-trip".into());
        }
        let after = request(&holder, Request::GetAppRegistrationBinding)?;
        if !matches!(after.response,Response::AppRegistrationBinding(Some(ref current)) if current==&binding)
        {
            return Err("cancellation mutated registration".into());
        }
        Ok(())
    })();
    let cleanup = (|| -> Result<(), String> {
        if let Some(mut mobile) = holder.lock().map_err(|_| "fixture holder poisoned")?.take() {
            mobile.stop_provider()?;
            if mobile.endpoint_path.exists() {
                return Err("fixture endpoint still present".into());
            }
        }
        Ok(())
    })();
    if cleanup.is_err() {
        panic!(
            "native continuity fixture cleanup unresolved; state retained at {}",
            path.display()
        );
    }
    // Only these test-owned completed generations have no remaining consumer.
    let mut registry = joined().lock().unwrap();
    for id in [original_instance, current_instance].into_iter().flatten() {
        registry.remove(&id);
    }
    drop(registry);
    if let Err(error) = result {
        panic!(
            "native continuity fixture failed: {error}; state retained at {}",
            path.display()
        );
    }
    std::fs::remove_dir_all(path).unwrap();
}
