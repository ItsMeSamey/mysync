//! Focused admission/ownership tests. No IPC listener or peer network is started.
#[path = "local_integration_sharing_tests.rs"]
mod sharing_tests;
use super::*;
use centeral_sdk::protocol::{AppRegistration, SessionOperationId, TunnelTransport};
use std::time::Duration;
const ACCOUNT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const DEVICE: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
fn principal() -> LocalPackagePrincipal {
    LocalPackagePrincipal {
        package_name: "owned.integration".into(),
        uid: 11069,
        signer_sha256: vec!["d".repeat(64)],
    }
}
fn policy(revision: u64) -> LocalIntegrationPolicy {
    let p = principal();
    LocalIntegrationPolicy {
        schema_version: 2,
        package_name: p.package_name,
        uid: p.uid,
        signer_sha256: p.signer_sha256,
        account_id: ACCOUNT.into(),
        revision,
        status: LocalPolicyStatus::Active,
        scopes: BTreeSet::from([LocalIntegrationScope::UseConnections]),
        resources: vec![],
        connection_rules: vec![LocalConnectionRule {
            target: Target::Account {
                public_key: PEER.into(),
            },
            protocols: vec!["chat".into()],
            tunnel_ids: vec!["ssh".into()],
            allow_incoming: false,
            allow_outgoing: true,
        }],
        publication_rules: vec![],
        sharing_approvals: vec![],
    }
}
fn session(id: &str, incoming: bool) -> (SessionRecord, SessionRoute) {
    (
        SessionRecord {
            id: id.into(),
            owner_app: principal().package_name,
            target: Target::Account {
                public_key: PEER.into(),
            },
            protocol: "chat".into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Open,
            metadata: BTreeMap::from([("private".into(), "SENTINEL_METADATA".into())]),
            created_at: 1,
        },
        SessionRoute {
            controlled: None,
            account_public_key: PEER.into(),
            device_id: Some(DEVICE.into()),
            initiated_by_local: !incoming,
            status: SessionStatus::Open,
        },
    )
}
fn state_session(incoming: bool) -> ServiceState {
    let mut state = ServiceState {
        local_public_key: ACCOUNT.into(),
        ..Default::default()
    };
    let (s, r) = session("session", incoming);
    state.sessions.push(s);
    state.session_routes.insert("session".into(), vec![r]);
    state
        .local_package_bindings
        .sessions
        .insert("session".into(), principal());
    state
}
async fn fixture() -> (tempfile::TempDir, CenteralService) {
    let tmp = tempfile::tempdir().unwrap();
    let service = CenteralService::open(tmp.path().to_path_buf()).unwrap();
    {
        let mut state = service.state.lock().await;
        state.local_public_key = ACCOUNT.into();
        service.persist(&state).unwrap();
    }
    (tmp, service)
}
async fn close(service: CenteralService) {
    service.local_integrations.shutdown().await.unwrap();
    service.controlled.stop();
    service.relay_tasks.close();
    service.pairing_invite_tasks.close();
    service.controlled.join().await;
    service.relay_tasks.shutdown().await;
    service.pairing_invite_tasks.shutdown().await;
    service.backends.shutdown().await.unwrap();
}
#[test]
fn v1_never_inherits_connections_and_opaque_resource_ids_keep_sdk_bounds() {
    let mut p = policy(1);
    p.schema_version = 1;
    assert!(p.validate().is_err());
    p.scopes.clear();
    p.connection_rules.clear();
    p.resources = vec![LocalResourceGrant {
        resource_id: "opaque / identifier\n".into(),
        expected_public_key: "e".repeat(64),
        read: true,
        write: false,
        share: false,
    }];
    assert!(p.validate().is_ok());
    // A valid local resource Read grant is not original-export policy authority.
    use centeral_sdk::live_folder_policy::*;
    let target = FolderPolicyTarget {
        provider_instance: "original-provider".into(),
        export_id: "original-export".into(),
        export_revision: 1,
    };
    let requested = FolderPolicy {
        version: 1,
        ceiling: FolderRights {
            read: true,
            write: true,
        },
        grants: vec![],
    };
    assert!(
        classify(
            &p,
            &Request::GetResourceAccess {
                resource_id: p.resources[0].resource_id.clone(),
                expected_public_key: p.resources[0].expected_public_key.clone()
            }
        )
        .is_ok()
    );
    for request in [
        Request::GetFolderPolicy(target.clone()),
        Request::PreviewFolderPolicy(FolderPolicyPreviewRequest {
            target: target.clone(),
            policy: requested.clone(),
        }),
        Request::UpdateFolderPolicy(FolderPolicyUpdate {
            scope: FolderPolicyScope {
                target,
                account: ACCOUNT.into(),
                device: DEVICE.into(),
                resource: ResourceKey {
                    app_id: p.package_name.clone(),
                    resource_id: p.resources[0].resource_id.clone(),
                },
                public_key: "e".repeat(64),
                root_binding: "f".repeat(64),
            },
            expected_revision: 0,
            audience_fingerprint: "a".repeat(64),
            policy: requested,
        }),
    ] {
        assert!(classify(&p, &request).is_err());
    }
    p.resources[0].resource_id = "x".repeat(1025);
    assert!(p.validate().is_err());
    let old = serde_json::json!({"schema_version":1,"package_name":"owned.integration","uid":11069,"signer_sha256":["d".repeat(64)],"account_id":ACCOUNT,"revision":1,"status":"active","scopes":[],"resources":[]});
    let parsed: LocalIntegrationPolicy = serde_json::from_value(old).unwrap();
    assert!(parsed.connection_rules.is_empty() && parsed.publication_rules.is_empty());
    assert!(parsed.validate().is_ok());
}

#[tokio::test]
async fn generic_udp_admission_claims_exact_package_namespace_and_rule() {
    let (_tmp, service) = fixture().await;
    let mut p = policy(1);
    let target = Target::AccountDevice {
        public_key: PEER.into(),
        device_id: DEVICE.into(),
    };
    p.connection_rules[0].target = target.clone();
    p.connection_rules[0].tunnel_ids = vec!["e".repeat(32)];
    let operation_id = SessionOperationId {
        namespace: "1".repeat(32),
        sequence: 1,
    };
    let request = Request::OpenPersistentForwardOperation {
        operation_id: operation_id.clone(),
        expected_account: ACCOUNT.into(),
        target,
        tunnel_id: "e".repeat(32),
        local_port: 0,
        transport: TunnelTransport::Udp,
    };
    assert!(
        connections::prepare(&service, &p, request.clone())
            .await
            .is_ok()
    );
    assert_eq!(
        service
            .state
            .lock()
            .await
            .local_package_bindings
            .persistent_operations[&principal().package_name][&operation_id.namespace],
        principal()
    );
    {
        let state = service.state.lock().await;
        assert!(owned_udp_operation_namespace(
            &state,
            &principal(),
            &operation_id.namespace
        ));
        assert!(!owned_udp_operation_namespace(
            &state,
            &principal(),
            &"9".repeat(32)
        ));
        let mut changed = principal();
        changed.uid += 1;
        assert!(!owned_udp_operation_namespace(
            &state,
            &changed,
            &operation_id.namespace
        ));
    }
    let mut wrong_principal = p.clone();
    wrong_principal.uid += 1;
    assert!(
        connections::prepare(&service, &wrong_principal, request.clone())
            .await
            .is_err()
    );
    let mut wrong_tunnel = request.clone();
    if let Request::OpenPersistentForwardOperation { tunnel_id, .. } = &mut wrong_tunnel {
        *tunnel_id = "f".repeat(32);
    }
    assert!(
        connections::prepare(&service, &p, wrong_tunnel)
            .await
            .is_err()
    );
    let mut wrong_account = request;
    if let Request::OpenPersistentForwardOperation {
        expected_account, ..
    } = &mut wrong_account
    {
        *expected_account = PEER.into();
    }
    assert!(
        connections::prepare(&service, &p, wrong_account)
            .await
            .is_err()
    );
    close(service).await;
}

#[tokio::test]
async fn pairing_device_admin_rechecks_original_package_at_each_durable_or_queue_admission() {
    use centeral_sdk::protocol::{DevicePairingReview, DevicePairingRequestRecord, DeviceRecord};
    let (_tmp, mut service) = fixture().await;
    {
        let mut state = service.state.lock().await;
        state.current_device_id = DEVICE.into();
        state.devices = vec![DeviceRecord {
            id: DEVICE.into(), name: "Synthetic current".into(), platform: "test".into(),
            added_at: 1, last_seen_at: 1, current: true, revoked: false,
        }];
        service.persist(&state).unwrap();
    }
    let mut p = policy(1);
    p.scopes = BTreeSet::from([LocalIntegrationScope::DeviceAdmin]);
    p.connection_rules.clear();
    let owner = Arc::new(Owner::new(p.clone()));
    let key = (ACCOUNT.to_owned(), p.package_name.clone());
    service.local_package_principal = Some(principal());
    service.local_package_owner = Some(owner.clone());
    service.local_integrations.packages.lock().unwrap().insert(key.clone(), Slot {
        applied: owner.clone(), pending: None,
    });

    let admitted = std::cell::Cell::new(0);
    let attempt = |service: &CenteralService, account: &str| {
        let _grant = device_admin_grant(service, account)?;
        // Actual queue commit owns this same slot guard, so concurrent
        // replacement/revoke cannot pass before its linearization.
        assert!(service.local_integrations.packages.try_lock().is_err());
        admitted.set(admitted.get() + 1);
        Ok::<(), String>(())
    };
    assert!(attempt(&service, ACCOUNT).is_ok());
    assert_eq!(admitted.get(), 1);
    let list = || Request::ListDevicePairingReviews {
        expected_account: ACCOUNT.into(), expected_device: DEVICE.into(),
    };
    assert!(matches!(service.handle(&p.package_name, list()).await,
        Response::DevicePairingReviews(_)));

    // Original owner still reports open while a pending control revision
    // is enough to block an asynchronously reserved subsequent queue action.
    service.local_integrations.packages.lock().unwrap().get_mut(&key).unwrap().pending = Some(p.clone());
    assert!(owner.open.load(Ordering::Acquire));
    assert!(attempt(&service, ACCOUNT).is_err());
    assert_eq!(admitted.get(), 1);
    let before = {
        let state = service.state.lock().await;
        (state.device_invites.len(), state.device_pairing_requests.len(), state.devices.len())
    };
    for request in [
        list(),
        Request::CreateDeviceInviteExact {
            expected_account: ACCOUNT.into(), expected_device: DEVICE.into(), expires_in_ms: 5000,
        },
        Request::RespondToDevicePairingExact { accept: true, review: DevicePairingReview {
            account_public_key: ACCOUNT.into(), current_device_id: DEVICE.into(),
            revision: "synthetic-retired-review".into(), request: DevicePairingRequestRecord {
                id: PEER.into(), device_name: "Synthetic peer".into(), platform: "test".into(),
                requested_at: 1, expires_at: u64::MAX,
            },
        }},
        Request::RespondToDevicePairing { request_id: PEER.into(), accept: true },
    ] {
        // Action preflight must fail on the actual Handler before lookup,
        // enrollment or network use; no peer network exists in this fixture.
        assert!(matches!(service.handle(&p.package_name, request).await,
            Response::Error { code, .. } if code == "permission"));
    }
    let after = {
        let state = service.state.lock().await;
        (state.device_invites.len(), state.device_pairing_requests.len(), state.devices.len())
    };
    assert_eq!(before, after);
    let replacement = Arc::new(Owner::new(p.clone()));
    {
        let mut slots = service.local_integrations.packages.lock().unwrap();
        let slot = slots.get_mut(&key).unwrap(); slot.pending = None; slot.applied = replacement;
    }
    // Even same policy/revision is not the original owner Arc.
    assert!(attempt(&service, ACCOUNT).is_err());
    service.local_integrations.packages.lock().unwrap().get_mut(&key).unwrap().applied = owner.clone();
    owner.open.store(false, Ordering::Release);
    assert!(attempt(&service, ACCOUNT).is_err());
    owner.open.store(true, Ordering::Release);
    assert!(attempt(&service, PEER).is_err());
    service.local_package_cleanup = true;
    assert!(attempt(&service, ACCOUNT).is_err());
    service.local_package_cleanup = false;
    service.local_package_principal.as_mut().unwrap().uid += 1;
    assert!(attempt(&service, ACCOUNT).is_err());
    service.local_package_principal = Some(principal());
    let unrelated = Arc::new(Owner::new(policy(2)));
    service.local_package_owner = Some(unrelated.clone());
    service.local_integrations.packages.lock().unwrap().get_mut(&key).unwrap().applied = unrelated;
    assert!(attempt(&service, ACCOUNT).is_err());
    assert_eq!(admitted.get(), 1);
    close(service).await;
}

#[tokio::test]
async fn retained_udp_child_admission_rechecks_live_package_owner() {
    let (_tmp, mut service) = fixture().await;
    let mut p = policy(1);
    p.connection_rules[0].target = Target::AccountDevice {
        public_key: PEER.into(),
        device_id: DEVICE.into(),
    };
    p.connection_rules[0].tunnel_ids = vec!["e".repeat(32)];
    let owner = Arc::new(Owner::new(p.clone()));
    service.local_package_principal = Some(principal());
    service.local_package_owner = Some(owner.clone());
    let request = Request::OpenSessionIdempotent {
        operation: SessionOperationId {
            namespace: "2".repeat(32),
            sequence: 1,
        },
        target: p.connection_rules[0].target.clone(),
        protocol: "centeral.tunnel.udp".into(),
        transport: SessionTransport::Datagram,
        metadata: BTreeMap::from([("tunnel_id".into(), "e".repeat(32))]),
    };
    assert!(
        prepare_owned_udp_session(&service, request.clone())
            .await
            .is_ok()
    );
    owner.open.store(false, Ordering::Release);
    assert!(!owned_udp_admission_open(&service));
    assert!(
        prepare_owned_udp_session(&service, request.clone())
            .await
            .is_err()
    );
    owner.open.store(true, Ordering::Release);
    service.local_package_cleanup = true;
    assert!(
        prepare_owned_udp_session(&service, request.clone())
            .await
            .is_err()
    );
    service.local_package_cleanup = false;
    service.local_package_principal.as_mut().unwrap().uid += 1;
    assert!(prepare_owned_udp_session(&service, request).await.is_err());
    close(service).await;
}
#[test]
fn udp_policy_settlement_accepts_only_exact_terminal_rejection() {
    let mut state = state_session(false);
    let principal = principal();
    state
        .local_package_bindings
        .sessions
        .insert("session".into(), principal.clone());
    let session = state
        .sessions
        .iter_mut()
        .find(|s| s.id == "session")
        .unwrap();
    session.protocol = "centeral.tunnel.udp".into();
    session.transport = SessionTransport::Datagram;
    session.status = SessionStatus::Rejected;
    assert!(connections::rejected_udp_session_owned(
        &state, &principal, ACCOUNT, "session"
    ));
    assert!(!connections::rejected_udp_session_owned(
        &state, &principal, PEER, "session"
    ));
    let mut wrong = principal.clone();
    wrong.uid += 1;
    assert!(!connections::rejected_udp_session_owned(
        &state, &wrong, ACCOUNT, "session"
    ));
    assert!(!connections::rejected_udp_session_owned(
        &state,
        &principal,
        ACCOUNT,
        "different-session"
    ));
    for changed in 0..4 {
        let mut value = state.clone();
        let session = value
            .sessions
            .iter_mut()
            .find(|s| s.id == "session")
            .unwrap();
        match changed {
            0 => session.status = SessionStatus::Requested,
            1 => session.transport = SessionTransport::ReliableStream,
            2 => session.protocol = "centeral.tunnel.tcp".into(),
            _ => session.owner_app = "another.app".into(),
        }
        assert!(!connections::rejected_udp_session_owned(
            &value, &principal, ACCOUNT, "session"
        ));
    }
}

#[test]
fn declaration_does_not_grant_hosting_and_same_target_rules_do_not_merge() {
    let mut p = policy(1);
    assert!(
        classify(
            &p,
            &Request::RegisterApp(AppRegistration {
                display_name: "Client".into(),
                protocols: vec!["chat".into()]
            })
        )
        .is_ok()
    );
    let state = state_session(true);
    assert!(!connections::session_allowed(&state, &p, "session"));
    p.scopes.insert(LocalIntegrationScope::PublishServices);
    p.connection_rules.push(LocalConnectionRule {
        target: Target::Account {
            public_key: PEER.into(),
        },
        protocols: vec!["incoming-only".into()],
        tunnel_ids: vec![],
        allow_incoming: true,
        allow_outgoing: false,
    });
    assert!(!connections::session_allowed(&state, &p, "session"));
    p.connection_rules[1].protocols = vec!["chat".into()];
    assert!(connections::session_allowed(&state, &p, "session"));
}
#[test]
fn replacement_principal_denied_new_session_cleanup_but_legacy_exact_owner_remains() {
    let mut state = state_session(false);
    let mut replacement = principal();
    replacement.uid += 1;
    replacement.signer_sha256 = vec!["f".repeat(64)];
    assert!(!connections::session_cleanup_allowed(
        &state,
        &replacement,
        "session"
    ));
    state.local_package_bindings.sessions.clear();
    assert!(connections::session_cleanup_allowed(
        &state,
        &replacement,
        "session"
    ));
    replacement.package_name = "another.application".into();
    assert!(!connections::session_cleanup_allowed(
        &state,
        &replacement,
        "session"
    ));
    assert!(!connections::session_cleanup_allowed(
        &state,
        &principal(),
        "unknown"
    ));
}
#[test]
fn cleanup_metadata_is_not_a_full_session_record_and_close_receipt_stays_parseable() {
    let (s, _) = session("session", false);
    let narrow = cleanup_response(Response::SessionOperation(Some(s)));
    assert_eq!(narrow["result"], "local_integration_cleanup");
    assert_eq!(narrow["data"]["receipt"]["id"], "session");
    assert!(!narrow.to_string().contains("SENTINEL_METADATA"));
    let parsed: Response = serde_json::from_value(narrow).unwrap();
    let receipt =
        centeral_sdk::local_integration::LocalCleanupReceipt::from_response(parsed).unwrap();
    let centeral_sdk::local_integration::LocalCleanupReceipt::SessionOperation(Some(receipt)) =
        receipt
    else {
        panic!("wrong limited receipt kind")
    };
    let request = Request::CloseSession {
        session_id: receipt.id,
    };
    assert!(matches!(request,Request::CloseSession{session_id} if session_id=="session"));
    let close = centeral_sdk::protocol::PersistentForwardCloseOutcome {
        forward_id: "forward".into(),
        local_closed: true,
        remote_confirmed: false,
        pending_connections: vec![],
        untracked_cleanup_connections: 1,
        last_error: Some("SENTINEL_ERROR".into()),
    };
    let wire = cleanup_response(Response::PersistentForwardClosed(close));
    assert!(!wire.to_string().contains("SENTINEL_ERROR"));
    let decoded: Response = serde_json::from_value(wire).unwrap();
    assert!(
        matches!(decoded,Response::PersistentForwardClosed(r) if r.local_closed&&!r.remote_confirmed&&r.untracked_cleanup_connections==1&&r.last_error.is_some())
    );
    assert!(matches!(
        serde_json::from_value::<Response>(cleanup_response(Response::Applied)).unwrap(),
        Response::Applied
    ));
}
#[tokio::test]
async fn close_observations_preserve_receipt_and_recheck_current_exact_authority() {
    use centeral_sdk::protocol::PersistentForwardOperationPhase;
    let (_tmp, service) = fixture().await;
    let p = policy(1);
    let runtime = service.local_integrations.clone();
    runtime.apply(&service, p.clone()).await.unwrap();
    let authorization = LocalPackageAuthorization {
        principal: principal(),
        policy: Some(p.clone()),
    };
    let owner = runtime.admission(ACCOUNT, &authorization).unwrap();
    let operation_id = SessionOperationId {
        namespace: "6".repeat(32),
        sequence: 1,
    };
    let registered = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        Request::RegisterApp(AppRegistration {
            display_name: "Close observation fixture".into(),
            protocols: vec![],
        }),
    )
    .await;
    service
        .state
        .lock()
        .await
        .people
        .push(centeral_sdk::protocol::AccountRecord {
            public_key: PEER.into(),
            display_name: None,
            status: ConnectionStatus::Connected,
            connected_at: Some(1),
        });
    // Actual ordinary zero-client listener and same owned cleanup task; no peer network.
    let opened = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        Request::OpenPersistentTcpForwardOperation {
            operation_id: operation_id.clone(),
            expected_account: ACCOUNT.into(),
            target: p.connection_rules[0].target.clone(),
            tunnel_id: "ssh".into(),
            local_port: 0,
        },
    )
    .await;
    let mut checks = vec![
        ("registered", !matches!(registered, Response::Error { .. })),
        (
            "ordinary open",
            matches!(opened, Response::PersistentForwardOperation(Some(ref record))
            if record.phase == PersistentForwardOperationPhase::Open),
        ),
    ];
    let request = Request::ClosePersistentTcpForwardOperation {
        operation_id: operation_id.clone(),
        expected_account: ACCOUNT.into(),
    };
    let returned = cleanup_request_observed(
        service.clone(),
        ACCOUNT.into(),
        principal(),
        request.clone(),
        runtime.observation_owner(ACCOUNT, &authorization),
    )
    .await;
    let response = returned.response;
    checks.push(("real Close has original local join", matches!(&response,
        Response::PersistentForwardOperation(Some(record)) if record.phase == PersistentForwardOperationPhase::Closed
            && record.close.as_ref().is_some_and(|close| close.local_closed && close.remote_confirmed
                && close.pending_connections.is_empty() && close.untracked_cleanup_connections == 0))));
    checks.push((
        "listener ownership released",
        service.tcp_v2.listeners.list(&p.package_name).is_empty(),
    ));
    checks.push((
        "same Entry snapshot carried",
        returned.observation.is_some(),
    ));
    if let Some(observed) = returned.observation {
        let projection = cleanup_response(response.clone());
        checks.push((
            "legacy redacted result retained",
            projection["result"] == "local_integration_cleanup"
                && projection["data"]["kind"] == "persistent_forward_operation"
                && projection["data"]["receipt"].get("request").is_none()
                && projection["data"]["receipt"].get("error").is_none(),
        ));
        let evidence = close_observation_json(&service, observed.clone());
        checks.push((
            "authorized completed empty listener",
            evidence.as_ref().is_some_and(|value| {
                value["status"] == "available"
                    && value["operation_id"] == serde_json::to_value(&operation_id).unwrap()
                    && value["data"]["account_public_key"] == ACCOUNT
                    && value["data"]["provider_instance"] == service.persistent_forward_instance
                    && value["data"]["active_connections"] == 0
                    && value["data"]["accepted_connections"] == 0
                    && value["data"]["children"] == serde_json::json!([])
            }),
        ));
        let mut with_sidecar = projection.clone();
        with_sidecar["persistent_tcp_observations"] = evidence.unwrap_or(serde_json::Value::Null);
        checks.push((
            "outer sidecar leaves typed cleanup unchanged",
            serde_json::from_value::<Response>(projection.clone()).unwrap()
                == serde_json::from_value::<Response>(with_sidecar).unwrap(),
        ));
        {
            let _held = runtime.packages.lock().unwrap();
            checks.push((
                "busy policy fails immediately",
                close_observation_json(&service, observed.clone()).is_none(),
            ));
        }
        {
            let _held = service.state.lock().await;
            checks.push((
                "busy state fails immediately",
                close_observation_json(&service, observed.clone()).is_none(),
            ));
        }
        let mut wrong_principal = p.clone();
        wrong_principal.uid += 1;
        let mut wrong_account = p.clone();
        wrong_account.account_id = PEER.into();
        let mut wrong_target = p.clone();
        wrong_target.connection_rules[0].target = Target::Account {
            public_key: DEVICE.into(),
        };
        let mut wrong_tunnel = p.clone();
        wrong_tunnel.connection_rules[0].tunnel_ids = vec!["other-tunnel".into()];
        let mut missing_scope = p.clone();
        missing_scope.scopes.clear();
        let mut incoming_only = p.clone();
        incoming_only.connection_rules[0].allow_outgoing = false;
        incoming_only.connection_rules[0].allow_incoming = true;
        {
            let state = service.state.lock().await;
            for (label, changed) in [
                ("changed principal rejected", wrong_principal),
                ("changed policy account rejected", wrong_account),
                ("different outgoing target rejected", wrong_target),
                ("different tunnel rejected", wrong_tunnel),
                ("missing UseConnections rejected", missing_scope),
                ("incoming-only rule rejected", incoming_only),
            ] {
                checks.push((
                    label,
                    !connections::observations_allowed(&state, &changed, &observed.forward),
                ));
            }
        }
        let mut wrong = observed.clone();
        wrong.operation_id.sequence += 1;
        checks.push((
            "different sequence rejected",
            close_observation_json(&service, wrong).is_none(),
        ));
        let mut wrong = observed.clone();
        wrong.data.provider_instance.push('x');
        checks.push((
            "different Provider rejected",
            close_observation_json(&service, wrong).is_none(),
        ));
        let mut wrong = observed.clone();
        wrong.data.account_public_key = PEER.into();
        checks.push((
            "different account rejected",
            close_observation_json(&service, wrong).is_none(),
        ));
        let mut wrong = observed.clone();
        wrong.owner = Arc::new(Owner::new(p.clone()));
        checks.push((
            "equal policy replacement Owner rejected",
            close_observation_json(&service, wrong).is_none(),
        ));
        // A same-principal alias must not substitute for the carried namespace/sequence.
        let alias = "7".repeat(32);
        {
            let mut state = service.state.lock().await;
            let rows = state
                .persistent_forward_operations
                .get_mut(&p.package_name)
                .unwrap();
            let exact = rows.remove(&operation_id.namespace).unwrap();
            rows.insert(alias.clone(), exact);
            let bindings = state
                .local_package_bindings
                .persistent_operations
                .get_mut(&p.package_name)
                .unwrap();
            let exact = bindings.remove(&operation_id.namespace).unwrap();
            bindings.insert(alias.clone(), exact);
        }
        checks.push((
            "same principal alternate namespace rejected",
            close_observation_json(&service, observed.clone()).is_none(),
        ));
        {
            let mut state = service.state.lock().await;
            let rows = state
                .persistent_forward_operations
                .get_mut(&p.package_name)
                .unwrap();
            let exact = rows.remove(&alias).unwrap();
            rows.insert(operation_id.namespace.clone(), exact);
            let bindings = state
                .local_package_bindings
                .persistent_operations
                .get_mut(&p.package_name)
                .unwrap();
            let exact = bindings.remove(&alias).unwrap();
            bindings.insert(operation_id.namespace.clone(), exact);
        }
        checks.push((
            "restored exact bound row accepted",
            close_observation_json(&service, observed.clone()).is_some(),
        ));
        let mut revoked = policy(2);
        revoked.status = LocalPolicyStatus::Revoked;
        revoked.scopes.clear();
        revoked.connection_rules.clear();
        runtime.apply(&service, revoked).await.unwrap();
        checks.push((
            "actual revoke after join suppresses publication",
            close_observation_json(&service, observed).is_none(),
        ));
        checks.push((
            "old authorization does not grant capture",
            runtime.observation_owner(ACCOUNT, &authorization).is_none(),
        ));
    }
    // Terminal replay keeps the exact ordinary receipt; released evidence is not rebuilt.
    let replay = cleanup_request_observed(
        service.clone(),
        ACCOUNT.into(),
        principal(),
        request,
        Some(owner),
    )
    .await;
    checks.push(("terminal receipt stable", replay.response == response));
    checks.push((
        "terminal replay evidence unavailable",
        replay.observation.is_none(),
    ));
    close(service).await;
    for (label, passed) in checks {
        assert!(passed, "{label}");
    }
}

#[tokio::test]
async fn higher_pending_revoke_wins_while_original_owned_request_drains() {
    let (tmp, service) = fixture().await;
    let runtime = service.local_integrations.clone();
    let initial = policy(1);
    runtime.apply(&service, initial.clone()).await.unwrap();
    let auth = LocalPackageAuthorization {
        principal: principal(),
        policy: Some(initial),
    };
    let old = runtime.admission(ACCOUNT, &auth).unwrap();
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    assert!(old.tasks.spawn(async move {
        let _ = wait.await;
    }));
    let mut second = policy(2);
    second.scopes.clear();
    second.connection_rules.clear();
    let mut third = second.clone();
    third.revision = 3;
    third.status = LocalPolicyStatus::Revoked;
    let r = runtime.clone();
    let s = service.clone();
    let two = tokio::spawn(async move { r.apply(&s, second).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if runtime
                .packages
                .lock()
                .unwrap()
                .values()
                .any(|slot| slot.pending.as_ref().is_some_and(|p| p.revision == 2))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(runtime.admission(ACCOUNT, &auth).is_err());
    let r = runtime.clone();
    let s = service.clone();
    let three = tokio::spawn(async move { r.apply(&s, third).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if runtime
                .packages
                .lock()
                .unwrap()
                .values()
                .any(|slot| slot.pending.as_ref().is_some_and(|p| p.revision == 3))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    let result_two = two.await.unwrap();
    let result_three = three.await.unwrap();
    let denied = runtime.admission(ACCOUNT, &auth).is_err();
    close(service).await;
    assert!(result_two.is_err());
    assert!(matches!(result_three, Ok(3)));
    assert!(denied);
    drop(tmp);
}
#[tokio::test]
async fn queued_storage_rechecks_public_key_and_original_account() {
    let p = policy(1);
    let owner = Arc::new(Owner::new(p));
    let resource = ResourceRecord {
        key: centeral_sdk::protocol::ResourceKey {
            app_id: principal().package_name,
            resource_id: "settings".into(),
        },
        display_name: "Settings".into(),
        kind: ResourceKind::KeyValue,
        public_key: "e".repeat(64),
        metadata: BTreeMap::new(),
    };
    let state = Arc::new(Mutex::new(ServiceState {
        local_public_key: ACCOUNT.into(),
        resources: vec![resource.clone()],
        ..Default::default()
    }));
    let admission = ResourceAdmission {
        state: state.clone(),
        owner: owner.clone(),
        account: ACCOUNT.into(),
        expected: vec![(resource, PathBuf::from("owned/settings"))],
        native: None,
    };
    let dispatch = Dispatch {
        path: PathBuf::from("owned/settings"),
        kind: crate::backend::admission::DispatchKind::Append,
    };
    drop(admission.admit(&dispatch).await.unwrap());
    state.lock().await.resources[0].public_key = "f".repeat(64);
    assert!(admission.admit(&dispatch).await.is_err());
    state.lock().await.resources[0].public_key = "e".repeat(64);
    state.lock().await.local_public_key = PEER.into();
    assert!(admission.admit(&dispatch).await.is_err());
    state.lock().await.local_public_key = ACCOUNT.into();
    owner.open.store(false, Ordering::Release);
    assert!(admission.admit(&dispatch).await.is_err());
}
#[tokio::test]
async fn actual_outbound_admission_persists_principal_and_denies_unreviewed_target() {
    let (tmp, service) = fixture().await;
    let p = policy(1);
    {
        let mut state = service.state.lock().await;
        state.people.push(centeral_sdk::protocol::AccountRecord {
            public_key: PEER.into(),
            display_name: None,
            status: ConnectionStatus::Connected,
            connected_at: Some(1),
        });
    }
    let owner = Arc::new(Owner::new(p.clone()));
    let request = Request::OpenSession {
        target: Target::Account {
            public_key: PEER.into(),
        },
        protocol: "chat".into(),
        transport: SessionTransport::ReliableStream,
        metadata: BTreeMap::new(),
    };
    let opened = dispatch(service.clone(), ACCOUNT.into(), owner.clone(), request).await;
    let id = match opened {
        Response::Session(s) => Some(s.id),
        _ => None,
    };
    let retained = if let Some(id) = &id {
        service
            .state
            .lock()
            .await
            .local_package_bindings
            .sessions
            .get(id)
            == Some(&principal())
    } else {
        false
    };
    let denied = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        Request::OpenSession {
            target: Target::Account {
                public_key: DEVICE.into(),
            },
            protocol: "chat".into(),
            transport: SessionTransport::ReliableStream,
            metadata: BTreeMap::new(),
        },
    )
    .await;
    let reserved = connections::prepare(
        &service,
        &p,
        Request::OpenSession {
            target: Target::Account {
                public_key: PEER.into(),
            },
            protocol: "centeral.tunnel.tcp".into(),
            transport: SessionTransport::ReliableStream,
            metadata: BTreeMap::from([("tunnel_id".into(), "unreviewed".into())]),
        },
    )
    .await;
    let mut cleaned = false;
    let mut revoked_data_denied = false;
    if let Some(id) = id {
        owner.open.store(false, Ordering::Release);
        revoked_data_denied = matches!(
            dispatch(
                service.clone(),
                ACCOUNT.into(),
                owner,
                Request::SessionWrite {
                    session_id: id.clone(),
                    payload: b"must not send".to_vec()
                }
            )
            .await,
            Response::Error { .. }
        );
        cleaned = matches!(
            cleanup_request(
                service.clone(),
                ACCOUNT.into(),
                principal(),
                Request::CloseSession { session_id: id }
            )
            .await,
            Response::Applied
        );
    }
    close(service).await;
    assert!(retained && cleaned && revoked_data_denied);
    assert!(matches!(denied, Response::Error { .. }));
    assert!(reserved.is_err());
    drop(tmp);
}
#[tokio::test]
async fn publication_requires_exact_endpoint_and_separate_scope() {
    let (tmp, service) = fixture().await;
    let mut p = policy(1);
    let reg = TunnelRegistration {
        control_capability: None,
        id: "publish".into(),
        display_name: "Owned".into(),
        transport: TunnelTransport::Tcp,
        host: "127.0.0.1".into(),
        port: 39001,
    };
    let denied = connections::prepare(&service, &p, Request::RegisterTunnel(reg.clone()))
        .await
        .is_err();
    p.scopes.insert(LocalIntegrationScope::PublishServices);
    p.publication_rules.push(LocalPublicationRule {
        tunnel_id: "publish".into(),
        transport: TunnelTransport::Tcp,
        host: "127.0.0.1".into(),
        port: 39002,
        allowed_targets: vec![Target::Account {
            public_key: PEER.into(),
        }],
    });
    let wrong = connections::prepare(&service, &p, Request::RegisterTunnel(reg.clone()))
        .await
        .is_err();
    p.publication_rules[0].port = 39001;
    let allowed = connections::prepare(&service, &p, Request::RegisterTunnel(reg))
        .await
        .is_ok();
    let other = connections::prepare(
        &service,
        &p,
        Request::SetTunnelAccess {
            tunnel_id: "publish".into(),
            target: Target::Account {
                public_key: DEVICE.into(),
            },
            allowed: true,
        },
    )
    .await
    .is_err();
    close(service).await;
    assert!(denied && wrong && allowed && other);
    drop(tmp);
}
#[test]
fn managed_namespace_principal_survives_retirement_and_legacy_is_cleanup_only() {
    let p = principal();
    let mut changed = p.clone();
    changed.signer_sha256 = vec!["e".repeat(64)];
    let ns = super::super::managed_sync::ManagedSyncNamespace {
        local_package_principal: Some(p.clone()),
        retired_through: 9,
        records: BTreeMap::new(),
    };
    let bytes = serde_json::to_vec(&ns).unwrap();
    let restored: super::super::managed_sync::ManagedSyncNamespace =
        serde_json::from_slice(&bytes).unwrap();
    assert!(restored.permits(Some(&p), false));
    assert!(!restored.permits(Some(&changed), true));
    let legacy: super::super::managed_sync::ManagedSyncNamespace =
        serde_json::from_value(serde_json::json!({"retired_through":9,"records":{}})).unwrap();
    assert!(!legacy.permits(Some(&p), false));
    assert!(legacy.permits(Some(&p), true));
    assert!(legacy.permits(None, false));
}
#[test]
fn hidden_event_page_does_not_starve_owned_data_and_principal_change_hides_payload() {
    let mut state = state_session(false);
    let p = policy(1);
    for _ in 0..3 {
        push_event(
            &mut state,
            &p.package_name,
            Event::ConnectionChanged(centeral_sdk::protocol::AccountRecord {
                public_key: DEVICE.into(),
                display_name: Some("PRIVATE_ACCOUNT_NAME".into()),
                status: ConnectionStatus::Connected,
                connected_at: Some(1),
            }),
        );
    }
    push_event(
        &mut state,
        &p.package_name,
        Event::SessionData {
            session_id: "session".into(),
            payload: vec![1, 2, 3],
        },
    );
    let result = events::select(&state, &p, 0, 1);
    assert_eq!(result.len(), 1);
    assert!(matches!(&result[0].event,Event::SessionData{payload,..} if payload==&vec![1,2,3]));
    assert!(result[0].sequence > 3);
    state
        .local_package_bindings
        .sessions
        .get_mut("session")
        .unwrap()
        .uid += 1;
    assert!(events::select(&state, &p, 0, 1).is_empty());
}
#[test]
fn exact_device_message_requires_original_receive_provenance_and_keeps_it_across_local_reload() {
    let mut state = ServiceState {
        local_public_key: ACCOUNT.into(),
        ..Default::default()
    };
    let mut p = policy(1);
    p.connection_rules[0].target = Target::AccountDevice {
        public_key: PEER.into(),
        device_id: DEVICE.into(),
    };
    push_event(
        &mut state,
        &p.package_name,
        Event::Message {
            from: PEER.into(),
            target: Target::Account {
                public_key: ACCOUNT.into(),
            },
            protocol: "chat".into(),
            payload: b"message".to_vec(),
        },
    );
    assert!(events::select(&state, &p, 0, 1).is_empty());
    let saved = state
        .events
        .get_mut(&p.package_name)
        .unwrap()
        .back_mut()
        .unwrap();
    saved.authenticated_message_device = Some(DEVICE.into());
    let wire = serde_json::to_vec(saved).unwrap();
    let restored: StoredEventRecord = serde_json::from_slice(&wire).unwrap();
    assert_eq!(
        restored.authenticated_message_device.as_deref(),
        Some(DEVICE)
    );
    assert!(
        !serde_json::to_string(&restored.to_event_record())
            .unwrap()
            .contains("authenticated_message_device")
    );
    assert_eq!(events::select(&state, &p, 0, 1).len(), 1);
    state
        .events
        .get_mut(&p.package_name)
        .unwrap()
        .back_mut()
        .unwrap()
        .authenticated_message_device = Some("e".repeat(64));
    assert!(events::select(&state, &p, 0, 1).is_empty());
}
#[test]
fn current_group_membership_controls_incoming_data_not_peer_supplied_target() {
    let mut state = state_session(true);
    let mut p = policy(1);
    p.scopes.insert(LocalIntegrationScope::PublishServices);
    p.connection_rules[0].target = Target::Group {
        group_id: "reviewed-group".into(),
    };
    p.connection_rules[0].allow_incoming = true;
    state.groups.push(GroupRecord {
        id: "reviewed-group".into(),
        name: "Owned".into(),
        members: vec![centeral_sdk::protocol::GroupMember {
            public_key: PEER.into(),
            role: GroupRole::Member,
        }],
        resources: vec![],
        created_at: 1,
    });
    assert!(connections::session_allowed(&state, &p, "session"));
    state.groups[0].members.clear();
    assert!(!connections::session_allowed(&state, &p, "session"));
    state.groups[0].members = vec![
        centeral_sdk::protocol::GroupMember {
            public_key: PEER.into(),
            role: GroupRole::Member
        };
        2
    ];
    assert!(!connections::session_allowed(&state, &p, "session"));
}
#[tokio::test]
async fn waiting_events_stop_after_revoke_without_replaying_or_exposing_hidden_rows() {
    let (tmp, service) = fixture().await;
    let owner = Arc::new(Owner::new(policy(1)));
    let child_service = service.clone();
    let child_owner = owner.clone();
    // Hold State to force close after all three actual waiters register
    // but before the queue check can acquire the original state.
    let state_guard=service.state.lock().await;
    let waiter =
        tokio::spawn(async move { events::poll(&child_service, &child_owner, 0, 1, 30_000).await });
    tokio::time::timeout(Duration::from_secs(2),owner.event_wait_registered.notified()).await.unwrap();
    owner.close();
    drop(state_guard);
    let response = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    close(service).await;
    assert!(matches!(response, Response::Error { .. }));
    drop(tmp);
}

#[tokio::test]
async fn actual_managed_dispatch_binds_principal_filters_queries_and_retains_retirement() {
    use centeral_sdk::managed_sync::{
        ManagedFolderDescriptor, ManagedSyncIntent, ManagedSyncOperationId, ManagedSyncStatus,
    };
    let (tmp, service) = fixture().await;
    let p = principal();
    let mut caller = service.clone();
    caller.local_package_principal = Some(p.clone());
    let app = caller
        .handle(
            &p.package_name,
            Request::RegisterApp(AppRegistration {
                display_name: "Owned fixture".into(),
                protocols: vec![],
            }),
        )
        .await;
    let set = "a1".repeat(16);
    let bundle = [
        ("files", ResourceKind::Hyperdrive),
        ("manifest", ResourceKind::KeyValue),
        ("entries", ResourceKind::AppendOnlyLog),
    ]
    .into_iter()
    .map(|(suffix, kind)| ResourceRecord {
        key: centeral_sdk::protocol::ResourceKey {
            app_id: p.package_name.clone(),
            resource_id: format!("sync/{set}/{suffix}"),
        },
        display_name: suffix.into(),
        kind,
        public_key: "e".repeat(64),
        metadata: BTreeMap::from([
            ("centeralsync.set_id".into(), set.clone()),
            ("centeralsync.alpha".into(), "true".into()),
        ]),
    })
    .collect::<Vec<_>>();
    service.state.lock().await.resources.extend(bundle.clone());
    let operation = ManagedSyncOperationId {
        namespace: "b2".repeat(16),
        sequence: 1,
    };
    let intent = ManagedSyncIntent {
        expected_account: ACCOUNT.into(),
        descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
            set_id: set,
            name: "Owned".into(),
        },
        expected_bundle: bundle,
        suggested_name: "Owned".into(),
    };
    let request = Request::RequestManagedFolderSync {
        operation_id: operation.clone(),
        intent,
    };
    let created = caller.handle(&p.package_name, request.clone()).await;
    let duplicate = caller.handle(&p.package_name, request.clone()).await;
    let mut replacement = caller.clone();
    replacement.local_package_principal.as_mut().unwrap().uid += 1;
    let wrong_duplicate = replacement.handle(&p.package_name, request).await;
    let wrong_get = replacement
        .handle(
            &p.package_name,
            Request::GetManagedFolderSync {
                operation_id: operation.clone(),
            },
        )
        .await;
    let wrong_list = replacement
        .handle(&p.package_name, Request::ListManagedFolderSync)
        .await;
    let wrong_cancel = replacement
        .handle(
            &p.package_name,
            Request::CancelManagedFolderSync {
                operation_id: operation.clone(),
                expected_revision: 1,
            },
        )
        .await;
    let original_list = caller
        .handle(&p.package_name, Request::ListManagedFolderSync)
        .await;
    let legacy_operation = ManagedSyncOperationId {
        namespace: "c3".repeat(16),
        sequence: 1,
    };
    {
        let mut state = service.state.lock().await;
        let mut legacy = state.managed_sync_requests[&p.package_name][&operation.namespace].clone();
        legacy.local_package_principal = None;
        legacy.records.get_mut(&1).unwrap().operation_id = legacy_operation.clone();
        state
            .managed_sync_requests
            .get_mut(&p.package_name)
            .unwrap()
            .insert(legacy_operation.namespace.clone(), legacy);
    }
    let mut active_policy = policy(1);
    active_policy
        .scopes
        .insert(LocalIntegrationScope::ManagedSyncRequests);
    let legacy_get = Request::GetManagedFolderSync {
        operation_id: legacy_operation.clone(),
    };
    let legacy_cancel = Request::CancelManagedFolderSync {
        operation_id: legacy_operation,
        expected_revision: 1,
    };
    let legacy_uses_cleanup = !connections::full_query(&service, &active_policy, &legacy_get).await
        && !connections::full_query(&service, &active_policy, &legacy_cancel).await;
    let legacy_read = cleanup_response(
        cleanup_request(service.clone(), ACCOUNT.into(), p.clone(), legacy_get).await,
    );
    let legacy_closed = cleanup_response(
        cleanup_request(service.clone(), ACCOUNT.into(), p.clone(), legacy_cancel).await,
    );
    caller.local_package_cleanup = true;
    let cancelled = caller
        .handle(
            &p.package_name,
            Request::CancelManagedFolderSync {
                operation_id: operation.clone(),
                expected_revision: 1,
            },
        )
        .await;
    let retired = caller
        .handle(
            &p.package_name,
            Request::RetireManagedFolderSyncThrough {
                namespace: operation.namespace.clone(),
                through: 1,
            },
        )
        .await;
    let retained = {
        let state = service.state.lock().await;
        let ns = &state.managed_sync_requests[&p.package_name][&operation.namespace];
        ns.retired_through == 1
            && ns.records.is_empty()
            && ns.local_package_principal.as_ref() == Some(&p)
    };
    close(service).await;
    assert!(matches!(app, Response::App(_)));
    assert!(matches!(created, Response::ManagedFolderSync(_)));
    assert_eq!(created, duplicate);
    assert!(matches!(wrong_duplicate, Response::Error { .. }));
    assert!(matches!(wrong_get, Response::Error { .. }));
    assert!(matches!(wrong_cancel, Response::Error { .. }));
    assert!(matches!(wrong_list,Response::ManagedFolderSyncs(r) if r.is_empty()));
    assert!(matches!(original_list,Response::ManagedFolderSyncs(r) if r.len()==1));
    assert!(
        matches!(cancelled,Response::ManagedFolderSync(r) if r.status==ManagedSyncStatus::Cancelled&&r.revision==2)
    );
    assert!(matches!(retired, Response::Applied));
    assert!(retained);
    assert!(legacy_uses_cleanup);
    assert_eq!(legacy_read["result"], "local_integration_cleanup");
    assert!(legacy_read["data"]["receipt"].get("intent").is_none());
    assert_eq!(legacy_closed["data"]["receipt"]["status"], "cancelled");
    drop(tmp);
}

#[tokio::test]
async fn filtered_target_discovery_never_requires_or_implies_administration() {
    let (tmp, service) = fixture().await;
    let current_id = service.state.lock().await.current_device_id.clone();
    {
        let mut state = service.state.lock().await;
        let current = state
            .devices
            .iter()
            .find(|r| r.id == current_id)
            .unwrap()
            .clone();
        state.people = [PEER, DEVICE]
            .into_iter()
            .map(|public_key| centeral_sdk::protocol::AccountRecord {
                public_key: public_key.into(),
                display_name: None,
                status: ConnectionStatus::Connected,
                connected_at: None,
            })
            .collect();
        state.groups = ["reviewed", "hidden"]
            .into_iter()
            .map(|id| GroupRecord {
                id: id.into(),
                name: id.into(),
                members: vec![],
                resources: vec![],
                created_at: 1,
            })
            .collect();
        state.devices = [DEVICE, PEER]
            .into_iter()
            .map(|id| centeral_sdk::protocol::DeviceRecord {
                id: id.into(),
                name: id.into(),
                platform: "fixture".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            })
            .collect();
        state.devices.push(current);
    }
    let mut results = Vec::new();
    for incoming in [false, true] {
        let mut p = policy(1);
        p.scopes = BTreeSet::from([if incoming {
            LocalIntegrationScope::PublishServices
        } else {
            LocalIntegrationScope::UseConnections
        }]);
        p.connection_rules = [
            Target::Account {
                public_key: PEER.into(),
            },
            Target::Group {
                group_id: "reviewed".into(),
            },
            Target::Device {
                device_id: DEVICE.into(),
            },
        ]
        .into_iter()
        .map(|target| LocalConnectionRule {
            target,
            protocols: vec!["chat".into()],
            tunnel_ids: vec![],
            allow_incoming: incoming,
            allow_outgoing: !incoming,
        })
        .collect();
        let owner = Arc::new(Owner::new(p));
        let people = dispatch(
            service.clone(),
            ACCOUNT.into(),
            owner.clone(),
            Request::ListPeople,
        )
        .await;
        let groups = dispatch(
            service.clone(),
            ACCOUNT.into(),
            owner.clone(),
            Request::ListGroups,
        )
        .await;
        let devices = dispatch(
            service.clone(),
            ACCOUNT.into(),
            owner.clone(),
            Request::ListDevices,
        )
        .await;
        let mutation = dispatch(
            service.clone(),
            ACCOUNT.into(),
            owner,
            Request::RenameDevice {
                device_id: DEVICE.into(),
                name: "must not change".into(),
            },
        )
        .await;
        results.push(
            matches!(people,Response::People(r) if r.len()==1&&r[0].public_key==PEER)
                && matches!(groups,Response::Groups(r) if r.len()==1&&r[0].id=="reviewed")
                && matches!(devices,Response::Devices(r) if r.len()==2
                    && r.iter().any(|d| d.id==DEVICE && !d.current)
                    && r.iter().any(|d| d.id==current_id && d.current && !d.revoked))
                && matches!(mutation, Response::Error { .. }),
        );
    }
    close(service).await;
    assert_eq!(results, vec![true, true]);
    drop(tmp);
}

#[tokio::test]
async fn failed_session_commit_restores_pruned_and_new_principal_bindings() {
    let (tmp, mut service) = fixture().await;
    service.local_package_principal = Some(principal());
    let (mut state, new_session) = {
        let mut state = state_session(false);
        state
            .local_package_bindings
            .sessions
            .insert("old-pruned-record".into(), principal());
        let (s, _) = session("new-admission", false);
        state.sessions.push(s.clone());
        (state, s)
    };
    let before = serde_json::to_value(&state).unwrap();
    let mut attempted = false;
    let result = connections::commit_session(&service, &mut state, &new_session, |candidate| {
        attempted = candidate
            .local_package_bindings
            .sessions
            .contains_key("new-admission")
            && !candidate
                .local_package_bindings
                .sessions
                .contains_key("old-pruned-record");
        Err("injected durable commit failure".into())
    });
    let after = serde_json::to_value(&state).unwrap();
    close(service).await;
    assert!(attempted && result.is_err());
    assert_eq!(before, after);
    drop(tmp);
}

#[tokio::test]
async fn shutdown_debt_does_not_skip_later_package_or_cleanup_joins() {
    let runtime = Arc::new(Runtime::new());
    let first = Arc::new(Owner::new(policy(1)));
    first
        .debt
        .lock()
        .unwrap()
        .push("injected incomplete request".into());
    let mut second_policy = policy(1);
    second_policy.package_name = "z.other.owned".into();
    let second = Arc::new(Owner::new(second_policy));
    {
        let mut slots = runtime.packages.lock().unwrap();
        for owner in [first, second.clone()] {
            slots.insert(
                (ACCOUNT.into(), owner.policy.package_name.clone()),
                Slot {
                    applied: owner,
                    pending: None,
                },
            );
        }
    }
    let (done, wait) = tokio::sync::oneshot::channel();
    assert!(second.tasks.spawn(async move {
        let _ = wait.await;
    }));
    let (clean, wait_clean) = tokio::sync::oneshot::channel();
    assert!(runtime.cleanup.spawn(async move {
        let _ = wait_clean.await;
    }));
    let r = runtime.clone();
    let mut task = tokio::spawn(async move { r.shutdown().await });
    let returned_early = tokio::time::timeout(Duration::from_millis(100), &mut task).await;
    let early = returned_early.is_ok();
    let _ = done.send(());
    let _ = clean.send(());
    let result = if let Ok(result) = returned_early {
        result
    } else {
        tokio::time::timeout(Duration::from_secs(2), &mut task)
            .await
            .unwrap()
    };
    // Even the original buggy branch is cleaned up before asserting failure.
    second.tasks.join().await;
    runtime.cleanup.join().await;
    assert!(!early);
    assert!(result.unwrap().is_err());
    assert!(second.tasks.is_finished() && runtime.cleanup.is_finished());
}

#[tokio::test]
async fn scoped_device_discovery_retains_local_identity_without_expanding_targets() {
    let (tmp, service) = fixture().await;
    let current_id = service.state.lock().await.current_device_id.clone();
    {
        let mut state = service.state.lock().await;
        for (id, revoked) in [
            (DEVICE.to_owned(), false),
            (PEER.to_owned(), false),
            ("e".repeat(64), true),
        ] {
            state.devices.push(centeral_sdk::protocol::DeviceRecord {
                id,
                name: "scoped fixture".into(),
                platform: "fixture".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked,
            });
        }
    }
    let runtime = service.local_integrations.clone();
    let mut p = policy(1); // Only a remote Account rule, as in the physical fixture.
    // A foreign account's device rule must not reveal a same-ID local-account row.
    p.connection_rules.push(LocalConnectionRule {
        target: Target::AccountDevice {
            public_key: PEER.into(),
            device_id: DEVICE.into(),
        },
        protocols: vec!["chat".into()],
        tunnel_ids: vec![],
        allow_incoming: false,
        allow_outgoing: true,
    });
    runtime.apply(&service, p.clone()).await.unwrap();
    let authorization = LocalPackageAuthorization {
        principal: principal(),
        policy: Some(p.clone()),
    };
    let owner = runtime.admission(ACCOUNT, &authorization).unwrap();
    let response = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        Request::ListDevices,
    )
    .await;
    let rows = match response {
        Response::Devices(rows) => rows,
        _ => Vec::new(),
    };
    let mutation = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        Request::RenameDevice {
            device_id: current_id.clone(),
            name: "must not change".into(),
        },
    )
    .await;
    let mut revoked = p;
    revoked.revision = 2;
    revoked.status = LocalPolicyStatus::Revoked;
    revoked.scopes.clear();
    revoked.connection_rules.clear();
    runtime.apply(&service, revoked.clone()).await.unwrap();
    let old_denied = runtime.admission(ACCOUNT, &authorization).is_err();
    let new_denied = runtime
        .admission(
            ACCOUNT,
            &LocalPackageAuthorization {
                principal: principal(),
                policy: Some(revoked),
            },
        )
        .is_err();
    let stale_response =
        dispatch(service.clone(), ACCOUNT.into(), owner, Request::ListDevices).await;
    close(service).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, current_id);
    assert!(rows[0].current && !rows[0].revoked);
    assert!(matches!(mutation, Response::Error { .. }));
    assert!(old_denied && new_denied);
    assert!(matches!(stale_response, Response::Error { .. }));
    drop(tmp);
}

#[test]
fn local_identity_projection_excludes_revoked_or_mismatched_current_rows() {
    let mut state = state_session(false);
    state.current_device_id = DEVICE.into();
    let row = |id: &str, current, revoked| centeral_sdk::protocol::DeviceRecord {
        id: id.into(),
        name: "fixture".into(),
        platform: "fixture".into(),
        added_at: 1,
        last_seen_at: 1,
        current,
        revoked,
    };
    for rows in [
        vec![row(DEVICE, true, true)],
        vec![row(DEVICE, false, false)],
        vec![row(PEER, true, false)],
    ] {
        let response = events::discovery(&state, &policy(1), Response::Devices(rows));
        assert!(matches!(response, Response::Devices(rows) if rows.is_empty()));
    }
}

#[tokio::test]
async fn native_session_uses_actual_package_grants_and_retirement_scope() {
    use centeral_sdk::folder_run::{FolderRunBundle, FolderRunCompletion, NativeFolderBinding};
    use centeral_sdk::managed_sync::ManagedSyncMode;
    use centeral_sdk::native_folder_session::{
        NativeFolderSessionCommand as Command, NativeFolderSessionContext,
    };
    let tmp = tempfile::tempdir().unwrap();
    let service = CenteralService::open(tmp.path().to_owned()).unwrap();
    let mut selected = policy(1);
    let set_id = "1".repeat(32);
    let mut records = Vec::new();
    for (index, (role, kind)) in [
        ("files", ResourceKind::Hyperdrive),
        ("manifest", ResourceKind::KeyValue),
        ("entries", ResourceKind::AppendOnlyLog),
    ]
    .into_iter()
    .enumerate()
    {
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: selected.package_name.clone(),
                resource_id: format!("sync/{set_id}/{role}"),
            },
            display_name: "owned native fixture".into(),
            kind,
            public_key: format!("{:064x}", index + 1),
            metadata: BTreeMap::from([("centeralsync.set_id".into(), set_id.clone())]),
        };
        selected.resources.push(LocalResourceGrant {
            resource_id: resource.key.resource_id.clone(),
            expected_public_key: resource.public_key.clone(),
            read: true,
            write: true,
            share: false,
        });
        records.push(resource);
    }
    {
        let mut state = service.state.lock().await;
        state.local_public_key = ACCOUNT.into();
        state.apps.push(AppRecord {
            id: selected.package_name.clone(),
            display_name: "owned native fixture".into(),
            protocols: vec![],
        });
        for resource in &records {
            state
                .resource_owners
                .insert(resource_entity_id(&resource.key), ACCOUNT.into());
        }
        state.resources.extend(records.clone());
    }
    service
        .local_integrations
        .apply(&service, selected.clone())
        .await
        .unwrap();
    let authorization = LocalPackageAuthorization {
        principal: principal(),
        policy: Some(selected.clone()),
    };
    let owner = service
        .local_integrations
        .admission(ACCOUNT, &authorization)
        .unwrap();
    let dispatcher = Arc::new(NativePackageDispatch {
        service: service.clone(),
        account: ACCOUNT.into(),
        owner,
    });
    let bundle =
        FolderRunBundle::from_resources(&selected.package_name, &set_id, &records).unwrap();
    let binding = NativeFolderBinding {
        account_public_key: ACCOUNT.into(),
        provider_instance: service.managed_runtime.instance.clone(),
        attachment_incarnation: "actual-package-controller".into(),
        bundle: bundle.clone(),
        mode: ManagedSyncMode::SendReceive,
    };
    let context = NativeFolderSessionContext {
        account_public_key: ACCOUNT.into(),
        provider_instance: service.managed_runtime.instance.clone(),
    };
    let mut session = service
        .open_native_execution_session_with_package(
            &selected.package_name,
            context,
            Some(dispatcher),
        )
        .await
        .unwrap();
    assert!(matches!(
        session
            .dispatch(Command::Attach {
                binding: binding.clone()
            })
            .await
            .response,
        Response::Applied
    ));
    assert!(matches!(
        session
            .dispatch(Command::Begin {
                attachment_incarnation: binding.attachment_incarnation.clone()
            })
            .await
            .response,
        Response::Applied
    ));
    let complete = FolderRunCompletion {
        bundle: bundle.clone(),
        mode: binding.mode,
        checkpoint: [3; 32],
        logical_entries: 0,
        uploaded: 0,
        downloaded: 0,
        deleted_local: 0,
        deleted_remote: 0,
        conflicts: 0,
        preserved_local: 0,
    };
    assert!(matches!(
        session
            .dispatch(Command::Complete {
                attachment_incarnation: binding.attachment_incarnation.clone(),
                completion: Some(complete)
            })
            .await
            .response,
        Response::Applied
    ));
    assert!(service.local_completed_view(&bundle).await.is_some());
    selected.revision = 2;
    selected.status = LocalPolicyStatus::Revoked;
    selected.scopes.clear();
    selected.resources.clear();
    selected.connection_rules.clear();
    selected.publication_rules.clear();
    selected.sharing_approvals.clear();
    service
        .local_integrations
        .apply(&service, selected)
        .await
        .unwrap();
    assert!(
        service.local_completed_view(&bundle).await.is_none(),
        "revoked package cannot retain authorized completion"
    );
    let denied = session
        .dispatch(Command::Begin {
            attachment_incarnation: binding.attachment_incarnation,
        })
        .await;
    assert!(denied.retired && matches!(denied.response, Response::Error { .. }));
    drop(session);
    close(service).await;
}

#[tokio::test]
async fn enrollment_control_grant_uses_original_package_role_and_exact_device(){
    use centeral_sdk::protocol::EnrollmentLocalRoleV1 as Role;
    let (_tmp,mut service)=fixture().await;
    let mut p=policy(1);
    p.scopes=BTreeSet::from([LocalIntegrationScope::UseConnections,LocalIntegrationScope::PublishServices]);
    p.connection_rules=vec![LocalConnectionRule{target:Target::Device{device_id:PEER.into()},
        protocols:vec![super::super::reserved_admission::control_v1::POLICY_PROTOCOL.into()],tunnel_ids:vec![],
        allow_incoming:true,allow_outgoing:true}];
    p.validate().unwrap();
    let owner=Arc::new(Owner::new(p.clone()));
    let key=(ACCOUNT.to_owned(),p.package_name.clone());
    service.local_package_principal=Some(principal());
    service.local_package_owner=Some(owner.clone());
    service.local_integrations.packages.lock().unwrap().insert(key.clone(),Slot{applied:owner.clone(),pending:None});
    let state=service.state.lock().await;
    for role in [Role::Initiator,Role::Responder]{
        let grant=enrollment_control_grant(&service,&state,&p.package_name,PEER,role).unwrap();
        assert_eq!(grant.revision(),Some(1));
        assert!(service.local_integrations.packages.try_lock().is_err());
        drop(grant);
        assert!(enrollment_control_grant(&service,&state,&p.package_name,DEVICE,role).is_err());
        assert!(enrollment_control_grant(&service,&state,"wrong.app",PEER,role).is_err());
        assert!(owned_record_grant(&service,&state,&p.package_name,PEER,role).is_err());
    }
    service.local_integrations.packages.lock().unwrap().get_mut(&key).unwrap().pending=Some(p.clone());
    assert!(enrollment_control_grant(&service,&state,&p.package_name,PEER,Role::Initiator).is_err());
    let replacement=Arc::new(Owner::new(p.clone()));
    {
        let mut slots=service.local_integrations.packages.lock().unwrap();
        let slot=slots.get_mut(&key).unwrap();slot.pending=None;slot.applied=replacement;
    }
    assert!(enrollment_control_grant(&service,&state,&p.package_name,PEER,Role::Responder).is_err());
    let mut only_outgoing=p.clone();only_outgoing.scopes.remove(&LocalIntegrationScope::PublishServices);
    only_outgoing.connection_rules[0].protocols.push(super::super::reserved_admission::control_v1::records::PROTOCOL.into());
    only_outgoing.validate().unwrap();
    let outgoing=Arc::new(Owner::new(only_outgoing));
    service.local_integrations.packages.lock().unwrap().get_mut(&key).unwrap().applied=outgoing.clone();
    drop(state);
    service.local_package_owner=Some(outgoing);
    let state=service.state.lock().await;
    assert!(enrollment_control_grant(&service,&state,&p.package_name,PEER,Role::Initiator).is_ok());
    assert!(enrollment_control_grant(&service,&state,&p.package_name,PEER,Role::Responder).is_err());
    assert!(owned_record_grant(&service,&state,&p.package_name,PEER,Role::Initiator).is_ok());
    assert!(owned_record_grant(&service,&state,&p.package_name,PEER,Role::Responder).is_err());
    assert!(owned_record_grant(&service,&state,&p.package_name,DEVICE,Role::Initiator).is_err());
    drop(state);
    service.local_package_cleanup=true;
    let state=service.state.lock().await;
    assert!(enrollment_control_grant(&service,&state,&p.package_name,PEER,Role::Initiator).is_err());
    assert!(owned_record_grant(&service,&state,&p.package_name,PEER,Role::Initiator).is_err());
    drop(state);
    close(service).await;
}


#[tokio::test]
async fn reviewed_idle_event_wait_has_one_armed_wait_no_snapshot_and_exact_owner_wake() {
    let(tmp,service)=fixture().await;
    let owner=Arc::new(Owner::new(policy(1)));
    let child_service=service.clone();let child_owner=owner.clone();
    let waiter=tokio::spawn(async move{events::poll(&child_service,&child_owner,0,1,30_000).await});
    tokio::time::timeout(Duration::from_secs(2),owner.event_wait_armed.notified()).await.unwrap();
    // Longer than the old 50ms loop. Exact original owner has no new
    // global/app event, so there must not be another armed wait.
    assert!(tokio::time::timeout(Duration::from_millis(160),owner.event_wait_armed.notified()).await.is_err());
    assert_eq!(owner.event_binding_snapshots.load(Ordering::Relaxed),0);
    owner.close();
    let result=tokio::time::timeout(Duration::from_secs(2),waiter).await.unwrap().unwrap();
    assert!(matches!(result,Response::Error{..}));
    let next=Arc::new(Owner::new(policy(2)));
    let result=events::poll(&service,&next,0,1,70).await;
    assert!(matches!(result,Response::Events(rows) if rows.is_empty()));
    assert_eq!(next.event_binding_snapshots.load(Ordering::Relaxed),0);
    close(service).await;drop(tmp);
}


#[tokio::test(flavor="current_thread")]
async fn reviewed_wait_retires_on_actual_account_aba_without_periodic_recheck() {
    let(tmp,service)=fixture().await;
    let owner=Arc::new(Owner::new(policy(1)));
    let child_service=service.clone();let child_owner=owner.clone();
    let waiter=tokio::spawn(async move{events::poll(&child_service,&child_owner,0,1,30_000).await});
    tokio::time::timeout(Duration::from_secs(2),owner.event_wait_armed.notified()).await.unwrap();
    // Same-thread unconstrained transitions: no cooperative reschedule
    // between the two real committed account mutations.
    tokio::task::unconstrained(async{
        service.set_local_public_key("f".repeat(64)).await.unwrap();
        service.set_local_public_key(ACCOUNT.into()).await.unwrap();
    }).await;
    assert_eq!(service.state.lock().await.local_public_key,ACCOUNT);
    assert!(owner.open.load(Ordering::Acquire)); // no broad policy closure
    let result=tokio::time::timeout(Duration::from_secs(2),waiter).await.unwrap().unwrap();
    assert!(matches!(result,Response::Error{..}));
    assert_eq!(owner.event_binding_snapshots.load(Ordering::Relaxed),0);
    close(service).await;drop(tmp);
}
