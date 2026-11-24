use super::*;
use centeral_sdk::host_control::ControlCapability;
use centeral_sdk::terminal_stream::PROTOCOL;

fn endpoint() -> HostEndpoint {
    HostEndpoint {
        port: 12345,
        capability: ControlCapability::generate().unwrap(),
    }
}

fn legacy_service() -> ServiceConfig {
    serde_json::from_value(serde_json::json!({
        "id": "00000000000000000000000000000001",
        "name": "Existing shell",
        "host": "127.0.0.1",
        "port": 22,
        "group_ids": [],
        "enabled": true,
        "owner": null
    }))
    .unwrap()
}

fn legacy_host() -> HostRecord {
    serde_json::from_value(serde_json::json!({
        "service_id": "shell",
        "name": "Existing shell",
        "account_id": "account",
        "device_id": "device",
        "device_name": "Desktop",
        "tunnel_id": "shell",
        "active": true,
        "updated_at": 0,
        "group_ids": []
    }))
    .unwrap()
}

#[test]
fn legacy_records_remain_raw_without_adding_serialized_mode() {
    let service = legacy_service();
    let host = legacy_host();
    assert_eq!(service.terminal_protocol, None);
    assert_eq!(host.terminal_protocol, None);
    assert!(
        serde_json::to_value(service)
            .unwrap()
            .get("terminal_protocol")
            .is_none()
    );
    assert!(
        serde_json::to_value(host)
            .unwrap()
            .get("terminal_protocol")
            .is_none()
    );
}

#[test]
fn advertised_mode_requires_the_same_actual_local_host() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = SshEngine::open(root.path().into()).unwrap();
    let raw = legacy_service();
    let mut terminal = raw.clone();
    terminal.terminal_protocol = Some(PROTOCOL.into());
    assert!(engine.validate_service_host_mode(&raw).is_ok());
    assert!(engine.validate_service_host_mode(&terminal).is_err());
    engine.set_terminal_host(endpoint());
    assert!(engine.validate_service_host_mode(&terminal).is_ok());
    assert!(engine.validate_service_host_mode(&raw).is_err());
    engine.set_controlled_host(endpoint());
    assert!(engine.validate_service_host_mode(&raw).is_ok());
    assert!(engine.validate_service_host_mode(&terminal).is_err());
}

#[tokio::test]
async fn new_services_inherit_mode_but_edits_never_convert_saved_services() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = SshEngine::open(root.path().into()).unwrap();
    let raw = engine
        .add_service("Raw", "127.0.0.1", 22, vec![])
        .await
        .unwrap();
    engine.set_terminal_host(endpoint());
    let updated_raw = engine
        .add_or_update_service(&raw.id, "Raw renamed", "127.0.0.1", 2222, vec![])
        .await
        .unwrap();
    assert_eq!(updated_raw.terminal_protocol, None);
    let terminal = engine
        .add_service("Terminal", "127.0.0.1", 2223, vec![])
        .await
        .unwrap();
    assert_eq!(terminal.terminal_protocol.as_deref(), Some(PROTOCOL));
    engine.set_controlled_host(endpoint());
    let updated_terminal = engine
        .add_or_update_service(&terminal.id, "Terminal renamed", "127.0.0.1", 2224, vec![])
        .await
        .unwrap();
    assert_eq!(
        updated_terminal.terminal_protocol.as_deref(),
        Some(PROTOCOL)
    );
    let reopened = SshEngine::open(root.path().into()).unwrap();
    assert_eq!(reopened.services(), engine.services());
}

#[tokio::test]
async fn mode_mismatches_are_rejected_before_provider_connection() {
    let root = tempfile::tempdir().unwrap();
    let engine = SshEngine::open_with_endpoint(
        root.path().join("config"),
        root.path().join("missing-provider"),
    )
    .unwrap();
    let mut host = legacy_host();
    assert!(matches!(
        engine.connect_terminal(&host).await,
        Err(Error::Config(_))
    ));
    host.terminal_protocol = Some(PROTOCOL.into());
    assert!(matches!(engine.connect(&host).await, Err(Error::Config(_))));
    assert!(matches!(
        engine.connect_with_local_echo(&host, true).await,
        Err(Error::Config(_))
    ));
    host.terminal_protocol = Some("centeral.pty.future".into());
    assert!(matches!(
        engine.connect_terminal(&host).await,
        Err(Error::Config(_))
    ));
    assert!(matches!(engine.connect(&host).await, Err(Error::Config(_))));
}

#[test]
fn unknown_mode_is_retained_but_never_mislabeled_as_supported() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = SshEngine::open(root.path().into()).unwrap();
    engine.set_terminal_host(endpoint());
    let mut service = legacy_service();
    service.terminal_protocol = Some("centeral.pty.future".into());
    assert!(engine.validate_service_host_mode(&service).is_err());
    let encoded = serde_json::to_vec(&service).unwrap();
    let decoded: ServiceConfig = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(
        decoded.terminal_protocol.as_deref(),
        Some("centeral.pty.future")
    );
}
