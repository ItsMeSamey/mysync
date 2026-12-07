use super::*;

#[test]
fn generic_udp_cleanup_projection_omits_request_endpoint_and_error_payloads() {
    let marker = "PRIVATE_CLEANUP_SENTINEL";
    let source = TransportForwardOperationRecord {
        transport: TunnelTransport::Udp,
        operation: PersistentForwardOperationRecord {
            operation_id: SessionOperationId {
                namespace: "1".repeat(32),
                sequence: 1,
            },
            account_public_key: "a".repeat(64),
            provider_instance: "b".repeat(64),
            provider_current: true,
            request: Some(PersistentForwardOperationRequest {
                target: Target::Device {
                    device_id: marker.into(),
                },
                tunnel_id: marker.into(),
                local_port: 12345,
            }),
            phase: PersistentForwardOperationPhase::Closing,
            forward: Some(PersistentForwardRecord {
                id: "own-forward".into(),
                target: Target::Device {
                    device_id: marker.into(),
                },
                tunnel_id: marker.into(),
                host: marker.into(),
                port: 12345,
                state: PersistentForwardState::CleanupPending,
                active_connections: 0,
                accepted_connections: 1,
                pending_cleanup_connections: 1,
                untracked_cleanup_connections: 0,
                last_error: Some(marker.into()),
            }),
            close: None,
            error: Some(marker.into()),
        },
        udp_close: Some(UdpForwardCloseOutcome {
            forward_id: "own-forward".into(),
            local_listener_joined: true,
            local_workers_joined: true,
            local_session_closes_accepted: false,
            rejected_admissions: 1,
            remote_socket_join: UdpRemoteSocketJoin::NotObserved,
            pending_associations: vec![UdpForwardPendingAssociation {
                association_id: "own-association".into(),
                operation_id: SessionOperationId {
                    namespace: "2".repeat(32),
                    sequence: 1,
                },
                session_id: Some("own-session".into()),
            }],
            untracked_cleanup_associations: 0,
            last_error: Some(marker.into()),
        }),
    };
    let limited =
        LocalCleanupReceipt::from_response(Response::ForwardOperation(Some(source))).unwrap();
    let value = serde_json::to_value(&limited).unwrap();
    assert_eq!(value["kind"], "forward_operation");
    assert_eq!(value["receipt"]["transport"], "udp");
    assert_eq!(
        value["receipt"]["udp_close"]["remote_socket_join"],
        "not_observed"
    );
    assert_eq!(value["receipt"]["udp_close"]["rejected_admissions"], 1);
    assert!(!serde_json::to_string(&limited).unwrap().contains(marker));
    assert!(value["receipt"]["operation"].get("request").is_none());
    assert!(
        value["receipt"]["operation"]["forward"]
            .get("host")
            .is_none()
    );
    assert_eq!(value["receipt"]["operation"]["has_error"], true);
    assert_eq!(value["receipt"]["udp_close"]["has_error"], true);
    let decoded: LocalCleanupReceipt = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(decoded, limited);
    let mut extra = value;
    extra["receipt"]["udp_close"]["last_error"] = marker.into();
    assert!(serde_json::from_value::<LocalCleanupReceipt>(extra).is_err());
}
