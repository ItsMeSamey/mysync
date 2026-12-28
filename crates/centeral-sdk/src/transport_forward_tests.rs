use super::*;
use crate::protocol::{
    PersistentForwardCloseOutcome, PersistentForwardOperationPhase as Phase,
    PersistentForwardOperationRecord, TransportForwardOperationRecord, UdpForwardCloseOutcome,
    UdpRemoteSocketJoin,
};

fn id() -> SessionOperationId {
    SessionOperationId {
        namespace: "1".repeat(32),
        sequence: 1,
    }
}
fn record() -> PersistentForwardOperationRecord {
    PersistentForwardOperationRecord {
        operation_id: id(),
        account_public_key: "a".repeat(64),
        provider_instance: "b".repeat(64),
        provider_current: true,
        request: None,
        phase: Phase::Cancelled,
        forward: None,
        close: None,
        error: None,
    }
}
fn udp_closed() -> TransportForwardOperationRecord {
    let mut operation = record();
    operation.phase = Phase::Closed;
    operation.request = Some(crate::protocol::PersistentForwardOperationRequest {
        target: Target::AccountDevice {
            public_key: "c".repeat(64),
            device_id: "d".repeat(64),
        },
        tunnel_id: "e".repeat(32),
        local_port: 0,
    });
    operation.forward = Some(crate::protocol::PersistentForwardRecord {
        id: "owned-forward".into(),
        target: operation.request.as_ref().unwrap().target.clone(),
        tunnel_id: "e".repeat(32),
        host: "127.0.0.1".into(),
        port: 32100,
        state: crate::protocol::PersistentForwardState::Closed,
        active_connections: 0,
        accepted_connections: 1,
        pending_cleanup_connections: 0,
        untracked_cleanup_connections: 0,
        last_error: None,
    });
    TransportForwardOperationRecord {
        transport: TunnelTransport::Udp,
        operation,
        udp_close: Some(UdpForwardCloseOutcome {
            forward_id: "owned-forward".into(),
            local_listener_joined: true,
            local_workers_joined: true,
            local_session_closes_accepted: true,
            rejected_admissions: 0,
            remote_socket_join: UdpRemoteSocketJoin::NotObserved,
            pending_associations: vec![],
            untracked_cleanup_associations: 0,
            last_error: None,
        }),
    }
}

#[test]
fn legacy_tcp_receipt_shape_has_no_transport_or_udp_fields() {
    let value = serde_json::to_value(Response::PersistentForwardOperation(Some(record()))).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "result": "persistent_forward_operation", "data": {
                "operation_id": {"namespace": "1".repeat(32), "sequence": 1},
                "account_public_key": "a".repeat(64), "provider_instance": "b".repeat(64),
                "provider_current": true, "request": null, "phase": "cancelled", "forward": null,
                "close": null, "error": null
            }
        })
    );
    let decoded: Response = serde_json::from_value(value).unwrap();
    assert!(
        matches!(decoded, Response::PersistentForwardOperation(Some(value)) if value == record())
    );
}

#[test]
fn udp_closed_receipt_requires_local_evidence_and_never_tcp_remote_proof() {
    let valid = udp_closed();
    validate_transport_operation_record(&valid, &id(), &"a".repeat(64), TunnelTransport::Udp)
        .unwrap();
    let encoded = serde_json::to_value(Response::ForwardOperation(Some(valid.clone()))).unwrap();
    assert_eq!(encoded["result"], "forward_operation");
    assert_eq!(
        encoded["data"]["udp_close"]["remote_socket_join"],
        "not_observed"
    );
    assert!(encoded["data"]["close"].is_null());
    for missing in 0..4 {
        let mut value = valid.clone();
        let close = value.udp_close.as_mut().unwrap();
        close.rejected_admissions = 7;
        match missing {
            0 => close.local_listener_joined = false,
            1 => close.local_workers_joined = false,
            2 => close.local_session_closes_accepted = false,
            _ => close.untracked_cleanup_associations = 1,
        }
        assert!(
            validate_transport_operation_record(
                &value,
                &id(),
                &"a".repeat(64),
                TunnelTransport::Udp
            )
            .is_err()
        );
    }
    let mut value = valid;
    value.operation.close = Some(PersistentForwardCloseOutcome {
        forward_id: "owned-forward".into(),
        local_closed: true,
        remote_confirmed: true,
        pending_connections: vec![],
        untracked_cleanup_connections: 0,
        last_error: None,
    });
    assert!(
        validate_transport_operation_record(&value, &id(), &"a".repeat(64), TunnelTransport::Udp)
            .is_err()
    );
}

#[test]
fn transport_receipt_cannot_change_identity_or_smuggle_account_fanout() {
    let valid = udp_closed();
    assert!(
        validate_transport_operation_record(&valid, &id(), &"a".repeat(64), TunnelTransport::Tcp)
            .is_err()
    );
    assert!(
        validate_transport_operation_record(&valid, &id(), &"c".repeat(64), TunnelTransport::Udp)
            .is_err()
    );
    let mut other = id();
    other.sequence += 1;
    assert!(
        validate_transport_operation_record(&valid, &other, &"a".repeat(64), TunnelTransport::Udp)
            .is_err()
    );
    let mut invalid = valid;
    invalid.operation.request.as_mut().unwrap().target = Target::Account {
        public_key: "c".repeat(64),
    };
    assert!(
        validate_transport_operation_record(&invalid, &id(), &"a".repeat(64), TunnelTransport::Udp)
            .is_err()
    );
    for changed in 0..6 {
        let mut value = udp_closed();
        let forward = value.operation.forward.as_mut().unwrap();
        match changed {
            0 => {
                forward.target = Target::Device {
                    device_id: "f".repeat(64),
                }
            }
            1 => forward.tunnel_id = "f".repeat(32),
            2 => forward.host = "0.0.0.0".into(),
            3 => forward.port = 0,
            4 => value.operation.request.as_mut().unwrap().local_port = 32101,
            _ => value.operation.request = None,
        }
        assert!(
            validate_transport_operation_record(
                &value,
                &id(),
                &"a".repeat(64),
                TunnelTransport::Udp
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn generic_raw_and_typed_calls_require_original_provider_before_io() {
    let client = Client {
        test_transport: Default::default(),
        app_id: "owned.udp.test".into(),
        endpoint_path: "udp-must-not-discover-endpoint".into(),
        compact_session_write: false,
        guarded_compact_session_write: false,
        pinned_endpoint: None,
    };
    let target = Target::Device {
        device_id: "d".repeat(64),
    };
    let requests = [
        Request::OpenPersistentForwardOperation {
            operation_id: id(),
            expected_account: "a".repeat(64),
            target: target.clone(),
            tunnel_id: "e".repeat(32),
            local_port: 0,
            transport: TunnelTransport::Udp,
        },
        Request::GetPersistentForwardOperation {
            operation_id: id(),
            expected_account: "a".repeat(64),
            transport: TunnelTransport::Udp,
        },
        Request::ClosePersistentForwardOperation {
            operation_id: id(),
            expected_account: "a".repeat(64),
            transport: TunnelTransport::Udp,
        },
        Request::RetirePersistentForwardOperationsThrough {
            namespace: "1".repeat(32),
            through: 1,
            expected_account: "a".repeat(64),
        },
    ];
    for request in requests {
        assert!(
            matches!(client.request(request).await, Err(Error::Protocol(message)) if message.contains("pin_provider_generation"))
        );
    }
    assert!(
        matches!(client.open_persistent_forward_operation(id(), &"a".repeat(64), target, &"e".repeat(32), 0, TunnelTransport::Udp).await,
        Err(Error::Protocol(message)) if message.contains("pin_provider_generation"))
    );
    assert!(
        matches!(client.get_persistent_forward_operation(id(), &"a".repeat(64), TunnelTransport::Udp).await,
        Err(Error::Protocol(message)) if message.contains("pin_provider_generation"))
    );
    assert!(
        matches!(client.close_persistent_forward_operation(id(), &"a".repeat(64), TunnelTransport::Udp).await,
        Err(Error::Protocol(message)) if message.contains("pin_provider_generation"))
    );
    assert!(
        matches!(client.retire_persistent_forward_operations_through(&"1".repeat(32), 1, &"a".repeat(64)).await,
        Err(Error::Protocol(message)) if message.contains("pin_provider_generation"))
    );
}
