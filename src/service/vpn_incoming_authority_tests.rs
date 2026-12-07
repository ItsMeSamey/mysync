//! Pure retained-record predicates only; no fabricated live Provider/route proof.
use super::*;
use centeral_sdk::vpn::ExitNodeGrant;
use std::net::Ipv4Addr;

fn fixture() -> (Record, IncomingVpnPacketBinding) {
    let peer = SessionPeerRecord {
        session_id: "session".into(),
        account_public_key: "22".repeat(32),
        device_id: "33".repeat(32),
        initiated_by_local: false,
    };
    let approval = IncomingVpnPacketApproval {
        account_public_key: "11".repeat(32),
        session_id: "session".into(),
        peer: peer.clone(),
        grant: ExitNodeGrant {
            grant_id: "original-grant".into(),
            account_public_key: peer.account_public_key.clone(),
            device_id: peer.device_id.clone(),
            expires_at_unix_seconds: now().unwrap() + 300,
            destination_policy: ExitDestinationPolicy::InternetOnly,
            dns_service: None,
        },
        network: ExitNetwork {
            mtu: 1280,
            ipv4: Ipv4Addr::new(10, 4, 0, 2),
            ipv6: None,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        },
    };
    let admission = IncomingVpnPacketAdmission {
        admission_id: "44".repeat(16),
        approval,
    };
    let binding = IncomingVpnPacketBinding {
        version: 1,
        admission: admission.clone(),
        handshake_nonce: "55".repeat(16),
        access: ExitDestinationPolicy::InternetOnly,
        after_sequence: 7,
    };
    let mut negotiation = HostNegotiation::new(
        admission.approval.network.clone(),
        admission.approval.grant.destination_policy,
    )
    .unwrap();
    let hello = Control::Hello {
        nonce: binding.handshake_nonce.clone(),
        access: binding.access,
    };
    let configured = negotiation.handle(hello.clone()).unwrap();
    let established = negotiation
        .handle(Control::Ready {
            nonce: binding.handshake_nonce.clone(),
        })
        .unwrap();
    (
        Record {
            lane_lifetime: Default::default(),
            scope: Scope {
                app: "owned.app".into(),
                account: "11".repeat(32),
                session: "session".into(),
                peer,
                generation: 9,
                target: Target::Device {
                    device_id: "77".repeat(32),
                },
                system_dns_metadata: None,
            },
            hello: Some(hello),
            admission: Some(admission),
            negotiation: Some(negotiation),
            configured: Some(configured),
            established: Some(established),
            configured_observed: true,
            established_observed: true,
            revoked: Arc::new(AtomicBool::new(false)),
            deadline: Instant::now() + Duration::from_secs(300),
            retained_system_dns_review: None,
            connection: None,
        },
        binding,
    )
}
#[test]
fn lost_closed_response_retains_the_original_reader_until_it_exits() {
    let (mut record, binding) = fixture();
    assert!(matches_established(&record, &record.scope, &binding));
    let retained = record.lane_lifetime.clone();
    assert_eq!(
        retained.after_withdrawal().unwrap(),
        IncomingLaneRetirement::NeverAdmitted
    );
    let server_stream = Arc::new(());
    retained.observe(Arc::downgrade(&server_stream)).unwrap();
    record.invalidate();
    assert!(!matches_established(&record, &record.scope, &binding));
    drop(record);
    assert_eq!(
        retained.after_withdrawal().unwrap(),
        IncomingLaneRetirement::Waiting
    );
    drop(server_stream);
    assert_eq!(
        retained.after_withdrawal().unwrap(),
        IncomingLaneRetirement::HandlerExited
    );
}
#[test]
fn identical_registration_returns_original_admission_and_changed_fields_never_replace_it() {
    let (record, binding) = fixture();
    assert_eq!(
        original_admission(&record, &record.scope, &binding.admission.approval).unwrap(),
        Some(binding.admission.clone())
    );
    let original = &binding.admission.approval;
    for index in 0..8 {
        let mut changed = original.clone();
        match index {
            0 => changed.account_public_key = "66".repeat(32),
            1 => changed.session_id.push('x'),
            2 => changed.peer.device_id = "77".repeat(32),
            3 => changed.grant.grant_id.push('x'),
            4 => changed.grant.expires_at_unix_seconds += 1,
            5 => {
                changed.grant.destination_policy = ExitDestinationPolicy::InternetAndPrivateNetworks
            }
            6 => changed.network.mtu += 1,
            _ => changed.network.dns = vec![Ipv4Addr::new(8, 8, 8, 8).into()],
        }
        assert!(original_admission(&record, &record.scope, &changed).is_err());
    }
    assert_eq!(record.admission, Some(binding.admission));
}
#[test]
fn incoming_binding_requires_original_route_generation_and_both_observed_controls() {
    let (mut record, binding) = fixture();
    assert!(matches_established(&record, &record.scope, &binding));
    let mut changed = record.scope.clone();
    changed.generation += 1;
    assert!(!matches_established(&record, &changed, &binding));
    record.configured_observed = false;
    assert!(!matches_established(&record, &record.scope, &binding));
    record.configured_observed = true;
    record.established_observed = false;
    assert!(!matches_established(&record, &record.scope, &binding));
}
#[test]
fn old_admission_nonce_peer_or_configuration_cannot_bind_another_lane() {
    let (record, binding) = fixture();
    for index in 0..5 {
        let mut changed = binding.clone();
        match index {
            0 => changed.admission.admission_id = "66".repeat(16),
            1 => changed.handshake_nonce = "77".repeat(16),
            2 => changed.admission.approval.peer.account_public_key = "88".repeat(32),
            3 => changed.admission.approval.network.mtu += 1,
            _ => changed.access = ExitDestinationPolicy::InternetAndPrivateNetworks,
        }
        assert!(!matches_established(&record, &record.scope, &changed));
    }
}
#[test]
fn expired_or_revoked_admission_never_revives_on_identical_retry() {
    let (mut record, binding) = fixture();
    record.deadline = Instant::now();
    assert!(original_admission(&record, &record.scope, &binding.admission.approval).is_err());
    assert!(!matches_established(&record, &record.scope, &binding));
    record.deadline = Instant::now() + Duration::from_secs(300);
    record.invalidate();
    assert!(original_admission(&record, &record.scope, &binding.admission.approval).is_err());
    assert!(!matches_established(&record, &record.scope, &binding));
}
#[test]
fn identical_peer_nonce_and_access_cannot_upgrade_original_hello() {
    let (mut record, binding) = fixture();
    let old = record.hello.clone();
    assert!(
        record
            .observe_hello(Control::HelloSystemDns {
                nonce: binding.handshake_nonce.clone(),
                access: binding.access
            })
            .is_err()
    );
    assert!(dead(&record));
    assert_eq!(record.hello, old);
    assert!(!matches_established(&record, &record.scope, &binding));
}
#[test]
fn bare_hello_evidence_carries_no_grant_and_a_changed_nonce_invalidates_it() {
    let (mut record, binding) = fixture();
    record.admission = None;
    record.negotiation = None;
    record.configured = None;
    record.established = None;
    record.configured_observed = false;
    record.established_observed = false;
    let hello = record.hello.clone().unwrap();
    record.observe_hello(hello.clone()).unwrap();
    assert!(record.admission.is_none() && record.configured.is_none());
    assert!(!matches_established(&record, &record.scope, &binding));
    assert!(
        record
            .observe_hello(Control::Hello {
                nonce: "99".repeat(16),
                access: binding.access
            })
            .is_err()
    );
    assert!(dead(&record));
    assert_eq!(record.hello, Some(hello));
}
#[test]
fn duplicate_hello_reuses_the_existing_configuration_and_established_identity() {
    let (mut record, binding) = fixture();
    let configured = record.configured.clone();
    let established = record.established.clone();
    record.observe_hello(record.hello.clone().unwrap()).unwrap();
    assert_eq!(record.configured, configured);
    assert_eq!(record.established, established);
    assert!(matches_established(&record, &record.scope, &binding));
}

#[test]
fn original_binding_cannot_follow_changed_owner_account_app_or_session() {
    let (record, binding) = fixture();
    for changed in [
        Scope {
            app: "another.app".into(),
            ..record.scope.clone()
        },
        Scope {
            account: "aa".repeat(32),
            ..record.scope.clone()
        },
        Scope {
            session: "another-session".into(),
            ..record.scope.clone()
        },
    ] {
        assert!(original_admission(&record, &changed, &binding.admission.approval).is_err());
        assert!(!matches_established(&record, &changed, &binding));
    }
}

#[test]
fn failed_terminal_commit_keeps_reviewed_session_revoked_until_durable_close() {
    let (mut record, binding) = fixture();
    let original = record.revoked.clone();
    assert!(record.retain_terminal(false));
    // The caller may restore its pre-write Open state. It must not restore authority.
    assert!(original.load(Ordering::Acquire));
    assert!(!matches_established(&record, &record.scope, &binding));
    assert!(original_admission(&record, &record.scope, &binding.admission.approval).is_err());
    assert!(!record.retain_terminal(true));
    assert!(original.load(Ordering::Acquire));
}

fn system_dns_hello(started: Instant) -> (Record, IncomingVpnPacketApproval) {
    let (mut record, binding) = fixture();
    let mut approval = binding.admission.approval;
    let endpoint = Ipv4Addr::new(100, 90, 0, 53);
    let service = centeral_sdk::vpn::DnsServiceCapability::android_system_proxy(endpoint);
    approval.network.dns = vec![endpoint.into()];
    approval.network.dns_service = Some(service.clone());
    approval.grant.dns_service = Some(service);
    record.scope.system_dns_metadata = Some([Some(endpoint.to_string()), Some("17".into())]);
    record.deadline = started + HELLO_LIFETIME;
    record.hello = None;
    record.admission = None;
    record.negotiation = None;
    record.configured = None;
    record.established = None;
    record.configured_observed = false;
    record.established_observed = false;
    record
        .observe_hello(Control::HelloSystemDns {
            nonce: binding.handshake_nonce,
            access: binding.access,
        })
        .unwrap();
    (record, approval)
}

#[test]
fn exact_local_review_allows_approval_after_20_seconds_without_granting_or_renewing() {
    let started = Instant::now();
    let at = |seconds| started + Duration::from_secs(seconds);
    let (mut unreviewed, unreviewed_approval) = system_dns_hello(started);
    let unreviewed_scope = unreviewed.scope.clone();
    let unreviewed_marker = unreviewed.revoked.clone();
    assert!(
        unreviewed
            .retain_system_dns_review(
                &unreviewed_scope,
                &unreviewed_approval,
                &unreviewed_marker,
                at(25)
            )
            .is_err()
    );
    assert!(!unreviewed.allows_reviewed_admission(
        &unreviewed_scope,
        &unreviewed_approval,
        &unreviewed_marker,
        at(25)
    ));
    assert_eq!(unreviewed.deadline, at(20));

    let (mut record, approval) = system_dns_hello(started);
    let scope = record.scope.clone();
    let marker = record.revoked.clone();
    assert!(record.matches_review(&scope, &approval, at(17)));
    assert!(!record.allows_reviewed_admission(&scope, &approval, &marker, at(17)));
    record
        .retain_system_dns_review(&scope, &approval, &marker, at(17))
        .unwrap();
    assert!(record.admission.is_none() && record.configured.is_none());
    assert_eq!(record.deadline, at(120));
    assert!(record.allows_reviewed_admission(&scope, &approval, &marker, at(25)));
    let mut later_review = approval.clone();
    later_review.grant.grant_id.push_str("-replacement");
    assert!(
        record
            .retain_system_dns_review(&scope, &later_review, &marker, at(28))
            .is_err()
    );
    assert!(!record.allows_reviewed_admission(&scope, &later_review, &marker, at(28)));
    let mut changed_review = approval.clone();
    changed_review.network.mtu += 1;
    assert!(!record.allows_reviewed_admission(&scope, &changed_review, &marker, at(28)));

    record.observe_hello(record.hello.clone().unwrap()).unwrap();
    assert!(record.matches_review(&scope, &approval, at(119)));
    record
        .retain_system_dns_review(&scope, &approval, &marker, at(119))
        .unwrap();
    assert_eq!(record.deadline, at(120));
    assert!(!record.allows_reviewed_admission(&scope, &approval, &marker, at(120)));
    assert!(
        record
            .retain_system_dns_review(&scope, &approval, &marker, at(120))
            .is_err()
    );
}

#[test]
fn stale_marker_revoked_transport_and_changed_original_scope_cannot_retain() {
    let started = Instant::now();
    let (mut record, approval) = system_dns_hello(started);
    let scope = record.scope.clone();
    let marker = record.revoked.clone();
    let (replacement, _) = system_dns_hello(started);
    assert!(
        record
            .retain_system_dns_review(&scope, &approval, &replacement.revoked, started)
            .is_err()
    );
    for changed in [
        Scope {
            account: "aa".repeat(32),
            ..scope.clone()
        },
        Scope {
            generation: scope.generation + 1,
            ..scope.clone()
        },
        Scope {
            target: Target::Device {
                device_id: "88".repeat(32),
            },
            ..scope.clone()
        },
        Scope {
            system_dns_metadata: Some([Some("100.90.0.53".into()), Some("18".into())]),
            ..scope.clone()
        },
        Scope {
            system_dns_metadata: Some([Some("100.90.0.54".into()), Some("17".into())]),
            ..scope.clone()
        },
    ] {
        assert!(
            record
                .retain_system_dns_review(&changed, &approval, &marker, started)
                .is_err()
        );
    }
    assert!(record.retain_open(false, started));
    assert!(marker.load(Ordering::Acquire));
    assert!(
        record
            .retain_system_dns_review(&scope, &approval, &marker, started)
            .is_err()
    );
    assert_eq!(record.deadline, started + HELLO_LIFETIME);
}

#[test]
fn expired_system_dns_hello_keeps_its_bounded_slot_until_durable_close() {
    let started = Instant::now();
    let expired = started + HELLO_LIFETIME;
    let mut ledger = BTreeMap::new();
    for index in 0..MAX_HOST_RECORDS {
        let (record, _) = system_dns_hello(started);
        ledger.insert(index.to_string(), record);
    }
    assert!(host_records_full(&ledger));
    ledger.retain(|_, record| record.retain_open(true, expired));
    assert!(host_records_full(&ledger));
    assert!(
        ledger
            .values()
            .all(|record| record.revoked.load(Ordering::Acquire))
    );
    ledger.retain(|id, record| id != "0" || record.retain_terminal(false));
    assert!(host_records_full(&ledger));
    ledger.retain(|id, record| id != "0" || record.retain_terminal(true));
    assert!(!host_records_full(&ledger));

    let (mut legacy, _) = system_dns_hello(started);
    legacy.scope.system_dns_metadata = None;
    assert!(!legacy.retain_open(true, expired));
}

// The Android exit persistence hooks are platform-gated. This test uses the existing
// owned loopback Provider and seeds only the expired evidence under test.
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
#[tokio::test]
async fn ordinary_close_reclaims_expired_system_dns_after_rollback() {
    use super::super::{
        Request, Response, SessionRecord, SessionRoute, android_exit_host::APP, load_state,
        start_with_identity_at,
    };
    use centeral_sdk::Handler;

    let directory = tempfile::tempdir().unwrap();
    let endpoint = directory.path().join("endpoint");
    let account = [0x11; 32];
    let mut config = peeroxide::SwarmConfig::default();
    config.key_pair = Some(peeroxide::KeyPair::from_seed([0x18; 32]));
    config.dht.dht.bootstrap.clear();
    config.dht.dht.nodes.clear();
    config.dht.dht.host = "127.0.0.1".into();
    config.dht.dht.port = 0;
    config.dht.dht.filter_node = None;
    config.dht.dht.ephemeral = Some(false);
    config.dht.dht.firewalled = false;
    config.dht.network_watch_interval = None;
    config.local_connection = false;
    let (mut swarm, _) = crate::net::start_owned_loopback_for_test(config, account)
        .await
        .unwrap();
    let runtime = match start_with_identity_at(
        directory.path().join("provider"),
        Some(swarm.clone()),
        Some(hex::encode(account)),
        &endpoint,
    )
    .await
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let destroy = swarm.request_orderly_shutdown_for_test().await;
            let joined = Arc::get_mut(&mut swarm)
                .unwrap()
                .shutdown_owned_orderly_for_test()
                .await;
            panic!("Provider startup failed: {error}; destroy {destroy:?}; join {joined:?}");
        }
    };
    let original = runtime.clone();
    let exercise = tokio::spawn(async move {
        let service = original.tasks.managed_service.as_ref().unwrap();
        let authority = service.android_exit_incoming.as_ref().unwrap();
        let started = Instant::now() - Duration::from_secs(25);
        let (mut record, _) = system_dns_hello(started);
        record.scope.app = APP.into();
        let id = record.scope.session.clone();
        let marker = record.revoked.clone();
        {
            let mut state = service.state.lock().await;
            record.scope.target = Target::account_device(hex::encode(account), state.current_device_id.clone());
            state.sessions.push(SessionRecord {
                id: id.clone(), owner_app: APP.into(), target: record.scope.target.clone(),
                protocol: PROTOCOL.into(), transport: SessionTransport::Datagram, status: SessionStatus::Open,
                metadata: BTreeMap::from([
                    ("vpn_dns_mode".into(), "android_system_proxy".into()),
                    ("vpn_dns_endpoint".into(), "100.90.0.53".into()),
                    ("vpn_dns_revision".into(), "17".into()),
                ]), created_at: 0,
            });
            state.session_routes.insert(id.clone(), vec![SessionRoute {
                controlled: None, account_public_key: record.scope.peer.account_public_key.clone(),
                device_id: Some(record.scope.peer.device_id.clone()), initiated_by_local: false,
                status: SessionStatus::Open,
            }]);
            service.persist(&state).unwrap();
        }
        {
            let mut ledger = authority.incoming.lock().unwrap();
            assert!(ledger.insert(id.clone(), record).is_none());
            for index in 1..MAX_HOST_RECORDS {
                let (mut other, _) = system_dns_hello(started);
                let name = format!("seeded-expired-{index}");
                other.scope.app = APP.into();
                other.scope.session = name.clone();
                other.scope.peer.session_id = name.clone();
                ledger.insert(name, other);
            }
            assert!(host_records_full(&ledger));
        }
        let mut failing = service.clone();
        let owned = tempfile::tempdir().unwrap();
        let blocker = owned.path().join("regular-file");
        std::fs::write(&blocker, b"owned storage error").unwrap();
        failing.base_path = blocker;
        let close = || Request::CloseSession { session_id: id.clone() };
        assert!(matches!(failing.handle(APP, close()).await, Response::Error { code, .. } if code == "storage"));
        let status = |state: &ServiceState| (
            state.sessions.iter().find(|session| session.id == id).unwrap().status,
            state.session_routes[&id][0].status,
        );
        assert_eq!(status(&*service.state.lock().await), (SessionStatus::Open, SessionStatus::Open));
        assert_eq!(status(&load_state(&service.base_path, service.state_key.as_ref()).unwrap()), (SessionStatus::Open, SessionStatus::Open));
        {
            let ledger = authority.incoming.lock().unwrap();
            let original = ledger.get(&id).unwrap();
            assert!(host_records_full(&ledger));
            assert!(Arc::ptr_eq(&original.revoked, &marker) && marker.load(Ordering::Acquire));
            assert!(original.admission.is_none() && original.retained_system_dns_review.is_none());
        }
        assert!(matches!(service.handle(APP, close()).await, Response::Applied));
        assert_eq!(status(&load_state(&service.base_path, service.state_key.as_ref()).unwrap()), (SessionStatus::Closed, SessionStatus::Closed));
        let ledger = authority.incoming.lock().unwrap();
        assert!(!ledger.contains_key(&id));
        assert_eq!(ledger.len(), MAX_HOST_RECORDS - 1);
        assert!(!host_records_full(&ledger));
    }).await;
    let destroy = swarm.request_orderly_shutdown_for_test().await;
    runtime.shutdown().await;
    let joined = Arc::get_mut(&mut swarm)
        .expect("original Swarm still retained")
        .shutdown_owned_orderly_for_test()
        .await;
    assert!(destroy.is_ok() && joined.is_ok() && !endpoint.exists());
    exercise.unwrap();
}
