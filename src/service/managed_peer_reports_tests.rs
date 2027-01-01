//! Owned-state tests for the future peer-query module. Provider cases use only
//! temporary state; no endpoint, Swarm, device or transport is started.
use super::*;
use centeral_sdk::folder_run::FolderRunCompletion;
use centeral_sdk::managed_sync::ManagedSyncMode;
use centeral_sdk::protocol::{AccountRecord, DeviceRecord, GroupMember, GroupRole};
use futures::FutureExt;

const APP: &str = "org.example.browser";
const GENERATION: u64 = 7;
const PEER: [u8; 32] = [3; 32];
fn local_account() -> String {
    "a".repeat(64)
}
fn remote_account() -> String {
    "b".repeat(64)
}
fn nonce() -> String {
    "d".repeat(32)
}

fn fixture() -> (ServiceState, Bundle, FolderRunBundle) {
    let set_id = "c".repeat(32);
    let mut state = ServiceState {
        local_public_key: local_account(),
        ..Default::default()
    };
    state.apps.push(AppRecord {
        id: APP.into(),
        display_name: "Owned browser".into(),
        protocols: vec![],
    });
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
                app_id: APP.into(),
                resource_id: format!("sync/{set_id}/{role}"),
            },
            display_name: role.into(),
            kind,
            public_key: format!("{:064x}", index + 1),
            metadata: BTreeMap::from([("centeralsync.set_id".into(), set_id.clone())]),
        };
        state
            .resource_owners
            .insert(resource_entity_id(&resource.key), local_account());
        state.resources.push(resource);
    }
    state.people.push(AccountRecord {
        public_key: remote_account(),
        display_name: Some("Owned peer".into()),
        status: ConnectionStatus::Connected,
        connected_at: Some(1),
    });
    state.groups.push(GroupRecord {
        id: "e".repeat(64),
        name: "Owned readable scope".into(),
        created_at: 1,
        members: vec![GroupMember {
            public_key: remote_account(),
            role: GroupRole::Spectator,
        }],
        resources: state
            .resources
            .iter()
            .map(|resource| resource.key.clone())
            .collect(),
    });
    let bundle = FolderRunBundle::from_resources(APP, &set_id, &state.resources).unwrap();
    (state, Bundle::from(&bundle), bundle)
}
fn authority(state: &ServiceState, bundle: &Bundle, generation: u64) -> Authority {
    Authority::capture(state, PEER, generation, &remote_account(), bundle).unwrap()
}
fn runtime() -> Arc<Runtime> {
    let runtime = Arc::new(Runtime::default());
    runtime.hello(PEER, GENERATION, true);
    runtime
}
fn hello(supported: bool) -> PeerFrame {
    PeerFrame::AccountHello {
        stream_control_v1: false,
        tcp_stream_v2: false,
        tcp_payload_v1: false,
        tcp_window_v1: false,
        vpn_packet_v1: false,
        file_payload_v1: false,
            mysync_payload_v1: false,
        account_only_v1: false,
        owned_operations_v1: false,
        enrollment_control_v1:false,
        owned_record_v1:false,
        late_lan_prepare_v1: false,
        late_lan_activate_v1: false,
        late_lan_refresh_v1: false,
        managed_folder_run_v1: supported,
        completed_folder_view_v1: false,
        folder_action_report_v1: false,
        android_upload_discovery_v1: false,
        reviewed_read_wake_v1:false,
        resource_inventory_v1:true,
        logical_history_v1:true,
        live_receipt_v1:true,
        resource_compact_v1:false,
        account_public_key: remote_account(),
        device_id: hex::encode(PEER),
        device_name: "Owned peer".into(),
        platform: "test".into(),
        signature: "serialization-only-not-a-verified-signature".into(),
    }
}

#[test]
fn optional_hello_flag_omits_false_and_defaults_legacy_frames_to_unsupported() {
    let encoded = serde_json::to_value(hello(false)).unwrap();
    assert!(encoded.get("managed_folder_run_v1").is_none());
    assert!(encoded.get("enrollment_control_v1").is_none());
    assert!(encoded.get("owned_record_v1").is_none());
    assert!(encoded.get("completed_folder_view_v1").is_none());
    assert!(encoded.get("folder_action_report_v1").is_none());
    let decoded: PeerFrame = serde_json::from_value(encoded.clone()).unwrap();
    assert!(matches!(
        decoded,
        PeerFrame::AccountHello {
            managed_folder_run_v1: false,
            ..
        }
    ));
    let mut legacy = encoded;
    for field in [
        "stream_control_v1",
        "tcp_stream_v2",
        "tcp_payload_v1",
        "tcp_window_v1",
        "vpn_packet_v1",
    ] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    assert!(matches!(
        serde_json::from_value::<PeerFrame>(legacy).unwrap(),
        PeerFrame::AccountHello {
            managed_folder_run_v1: false,
            ..
        }
    ));
    let supported = serde_json::to_value(hello(true)).unwrap();
    assert_eq!(supported["managed_folder_run_v1"], true);
    assert!(matches!(
        serde_json::from_value::<PeerFrame>(supported).unwrap(),
        PeerFrame::AccountHello {
            managed_folder_run_v1: true,
            ..
        }
    ));
    // These are wire compatibility checks, not proof of AccountHello authentication.
}

#[test]
fn capability_is_exact_generation_and_false_or_successor_retires_old_queries() {
    let (state, bundle, _) = fixture();
    let runtime = Arc::new(Runtime::default());
    assert!(
        runtime
            .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
            .is_none()
    );
    runtime.hello(PEER, GENERATION, false);
    assert!(
        runtime
            .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
            .is_none()
    );
    runtime.hello(PEER, GENERATION, true);
    let old = runtime
        .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
        .unwrap();
    runtime.hello(PEER, GENERATION - 1, false);
    assert!(
        old.life.live(),
        "a delayed old hello cannot replace current capability"
    );
    runtime.hello(PEER, GENERATION + 1, true);
    assert!(!old.life.live());
    assert!(
        runtime
            .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
            .is_none()
    );
    assert!(
        runtime
            .admit_version(
                authority(&state, &bundle, GENERATION + 1),
                Kind::Incoming,
                Version::Checkpoint
            )
            .is_none()
    );
    runtime.hello_versions(PEER, GENERATION + 1, true, true, false);
    let checkpoint_owner = runtime
        .admit_version(
            authority(&state, &bundle, GENERATION + 1),
            Kind::Incoming,
            Version::Checkpoint,
        )
        .unwrap();
    runtime.hello_versions(PEER, GENERATION + 1, true, false, false);
    assert!(
        !checkpoint_owner.life.live(),
        "capability downgrade retires checkpoint nonce"
    );
    runtime.hello_versions(PEER, GENERATION + 1, true, true, true);
    let with_counts = runtime
        .admit_version(
            authority(&state, &bundle, GENERATION + 1),
            Kind::Incoming,
            Version::Actions,
        )
        .unwrap();
    runtime.hello_versions(PEER, GENERATION + 1, true, true, false);
    assert!(!with_counts.life.live());
    assert!(
        runtime
            .admit_version(
                authority(&state, &bundle, GENERATION + 1),
                Kind::Incoming,
                Version::Actions
            )
            .is_none()
    );

    let current = runtime
        .admit(authority(&state, &bundle, GENERATION + 1), Kind::Incoming)
        .unwrap();
    runtime.disconnect(PEER, GENERATION);
    assert!(
        current.life.live(),
        "old disconnect cannot retire the successor"
    );
    runtime.hello(PEER, GENERATION + 1, false);
    assert!(!current.life.live());
    assert!(
        runtime
            .admit(authority(&state, &bundle, GENERATION + 1), Kind::Incoming)
            .is_none()
    );
}

#[test]
fn authority_requires_all_three_exact_readable_resources_and_independent_valid_grants() {
    let (state, bundle, _) = fixture();
    let original = authority(&state, &bundle, GENERATION);
    for index in 0..3 {
        let mut denied = state.clone();
        denied.groups[0].resources.remove(index);
        assert!(
            Authority::capture(&denied, PEER, GENERATION, &remote_account(), &bundle).is_none()
        );
        let mut changed = state.clone();
        changed.resources[index].public_key = "f".repeat(64);
        assert!(!original.current(&changed));
        let mut deleting = state.clone();
        deleting
            .pending_resource_deletions
            .push(deleting.resources[index].key.clone());
        assert!(!original.current(&deleting));
    }
    let mut duplicate = state.clone();
    duplicate.groups[0].members.push(GroupMember {
        public_key: remote_account(),
        role: GroupRole::Member,
    });
    assert!(Authority::capture(&duplicate, PEER, GENERATION, &remote_account(), &bundle).is_none());
    let mut independent = state.groups[0].clone();
    independent.id = "f".repeat(64);
    duplicate.groups.push(independent);
    assert!(
        Authority::capture(&duplicate, PEER, GENERATION, &remote_account(), &bundle).is_some(),
        "invalid duplicate membership in one group does not erase an independent valid grant"
    );
    let mut separate = state.clone();
    separate.groups.clear();
    for (index, resource) in state.resources.iter().enumerate() {
        let mut group = state.groups[0].clone();
        group.id = format!("{:064x}", index + 10);
        group.resources = vec![resource.key.clone()];
        separate.groups.push(group);
    }
    assert!(Authority::capture(&separate, PEER, GENERATION, &remote_account(), &bundle).is_some());
    let mut unreadable_here = state.clone();
    unreadable_here.resource_owners.insert(
        resource_entity_id(&state.resources[0].key),
        remote_account(),
    );
    assert!(
        Authority::capture(
            &unreadable_here,
            PEER,
            GENERATION,
            &remote_account(),
            &bundle
        )
        .is_none(),
        "a remote grant is not a local-account read grant"
    );
    let mut duplicate_resource = state.clone();
    duplicate_resource
        .resources
        .push(state.resources[0].clone());
    assert!(bundle.resources(&duplicate_resource).is_none());
    let mut metadata = state.clone();
    metadata.resources[0].display_name.push_str(" changed");
    assert!(
        !original.current(&metadata),
        "captured full descriptors cannot silently change"
    );
    let mut disconnected = state.clone();
    disconnected.people[0].status = ConnectionStatus::Blocked;
    assert!(!original.current(&disconnected));
    let mut duplicate_person = state.clone();
    duplicate_person.people.push(state.people[0].clone());
    assert!(!original.current(&duplicate_person));
}

#[test]
fn same_account_requires_one_unrevoked_enrolled_device() {
    let (mut state, bundle, _) = fixture();
    assert!(Authority::capture(&state, PEER, GENERATION, &local_account(), &bundle).is_none());
    state.devices.push(DeviceRecord {
        id: hex::encode(PEER),
        name: "Owned device".into(),
        platform: "test".into(),
        added_at: 1,
        last_seen_at: 1,
        current: false,
        revoked: false,
    });
    assert!(Authority::capture(&state, PEER, GENERATION, &local_account(), &bundle).is_some());
    state.devices[0].revoked = true;
    assert!(Authority::capture(&state, PEER, GENERATION, &local_account(), &bundle).is_none());
    state.devices[0].revoked = false;
    state.devices.push(state.devices[0].clone());
    assert!(Authority::capture(&state, PEER, GENERATION, &local_account(), &bundle).is_none());
}

#[test]
fn reply_requires_exact_sent_nonce_peer_bundle_generation_and_is_single_delivery() {
    let (state, bundle, _) = fixture();
    let runtime = runtime();
    let (tx, mut rx) = oneshot::channel();
    let owner = runtime
        .admit(
            authority(&state, &bundle, GENERATION),
            Kind::Outgoing {
                nonce: nonce(),
                sent: false,
                version: Version::Run,
                reply: Some(tx),
            },
        )
        .unwrap();
    let reply = Reply {
        nonce: nonce(),
        bundle: bundle.clone(),
        status: WireStatus::Running {
            reported_age_ms: 1000,
        },
        completed_view: None,
        version: Version::Run,
        action_counts: None,
        unavailable_reason: None,
    };
    {
        let mut pending = runtime.0.lock().unwrap();
        assert!(
            !pending.accept_reply(&state, PEER, GENERATION, &remote_account(), reply.clone()),
            "unsent query has no reply authority"
        );
        let Kind::Outgoing { sent, .. } = &mut pending.entries.get_mut(&owner.id).unwrap().kind
        else {
            unreachable!()
        };
        *sent = true;
        let mut wrong_version = reply.clone();
        wrong_version.version = Version::Checkpoint;
        assert!(
            !pending.accept_reply(&state, PEER, GENERATION, &remote_account(), wrong_version),
            "a differently negotiated reply cannot consume this nonce"
        );
        assert!(!pending.accept_reply(
            &state,
            [4; 32],
            GENERATION,
            &remote_account(),
            reply.clone()
        ));
        assert!(!pending.accept_reply(
            &state,
            PEER,
            GENERATION + 1,
            &remote_account(),
            reply.clone()
        ));
        assert!(!pending.accept_reply(&state, PEER, GENERATION, &local_account(), reply.clone()));
        let mut wrong_bundle = reply.clone();
        wrong_bundle.bundle.public_keys[1] = "f".repeat(64);
        assert!(!pending.accept_reply(&state, PEER, GENERATION, &remote_account(), wrong_bundle));
        let mut wrong_nonce = reply.clone();
        wrong_nonce.nonce = "e".repeat(32);
        assert!(!pending.accept_reply(&state, PEER, GENERATION, &remote_account(), wrong_nonce));
        let mut invalid_age = reply.clone();
        invalid_age.status = WireStatus::Running {
            reported_age_ms: MAX_REPORTED_AGE_MS + 1,
        };
        assert!(!pending.accept_reply(&state, PEER, GENERATION, &remote_account(), invalid_age));
        assert!(pending.accept_reply(&state, PEER, GENERATION, &remote_account(), reply.clone()));
        assert!(!pending.accept_reply(&state, PEER, GENERATION, &remote_account(), reply.clone()));
    }
    assert_eq!(rx.try_recv().unwrap(), reply);
    drop(owner);
    assert!(runtime.0.lock().unwrap().entries.is_empty());
}

#[test]
fn revoke_restore_and_account_reset_retire_pending_tokens_without_reviving_them() {
    let (mut state, bundle, _) = fixture();
    let runtime = runtime();
    let captured = authority(&state, &bundle, GENERATION);
    let owner = runtime.admit(captured.clone(), Kind::Incoming).unwrap();
    let original = state.groups.clone();
    state.groups.clear();
    runtime.revalidate(&state);
    assert!(!owner.life.live());
    state.groups = original;
    assert!(captured.current(&state));
    runtime.revalidate(&state);
    assert!(
        !runtime.0.lock().unwrap().entries.contains_key(&owner.id),
        "restoring policy does not restore the retired pending token"
    );
    let current = runtime.admit(captured, Kind::Incoming).unwrap();
    state.local_public_key = "f".repeat(64);
    runtime.revalidate(&state);
    state.local_public_key = local_account();
    runtime.revalidate(&state);
    assert!(!current.life.live());
    assert!(runtime.0.lock().unwrap().entries.is_empty());
    // This tests the revalidation hook itself. Actual persist/reset call-site
    // wiring requires the parent integration qualification, not this pure test.
}

#[tokio::test]
async fn displayed_native_report_retires_on_peer_grant_change_at_the_same_generation() {
    let (mut state, bundle, binding_bundle) = fixture();
    let runtime = runtime();
    let captured = authority(&state, &bundle, GENERATION);
    let binding = NativeFolderBinding {
        account_public_key: local_account(),
        provider_instance: "fixture".into(),
        attachment_incarnation: "fixture".into(),
        bundle: binding_bundle,
        mode: ManagedSyncMode::ReceiveOnly,
    };
    let attachment = NativeFolderExecution::new(binding);
    let original = state.groups.clone();
    let observation = runtime
        .observe_native(captured.clone(), &attachment)
        .unwrap();
    let retired = observation.retirement();
    assert!(observation.is_live());
    state.groups.clear();
    runtime.revalidate(&state);
    assert!(
        !observation.is_live(),
        "hide the report even before consuming its notification"
    );
    assert_eq!(runtime.version(PEER, GENERATION), Some(Version::Run));
    assert!(
        tokio::time::timeout(Duration::from_secs(1), retired)
            .await
            .unwrap()
    );
    state.groups = original;
    runtime.revalidate(&state);
    assert!(captured.current(&state));
    assert!(
        !observation.is_live(),
        "regrant cannot restore an old observation"
    );
    let current = runtime
        .observe_native(captured.clone(), &attachment)
        .unwrap();
    let other_attachment = NativeFolderExecution::new(NativeFolderBinding {
        attachment_incarnation: "other-fixture".into(),
        ..attachment.binding().clone()
    });
    let other = runtime
        .observe_native(captured.clone(), &other_attachment)
        .unwrap();
    let closed = current.retirement();
    attachment.retire();
    runtime.retire_native_observations(&attachment);
    assert!(!current.is_live());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), closed)
            .await
            .unwrap()
    );
    assert!(
        other.is_live(),
        "retiring one exact attachment preserves another"
    );
    let replacement = NativeFolderExecution::new(attachment.binding().clone());
    let latest = runtime.observe_native(captured, &replacement).unwrap();
    let account_change = latest.retirement();
    state.local_public_key = "f".repeat(64);
    runtime.revalidate(&state);
    assert!(!latest.is_live());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), account_change)
            .await
            .unwrap()
    );
}

#[test]
fn drop_reset_close_and_cancellation_preserve_only_current_owned_queries() {
    let (state, bundle, _) = fixture();
    let runtime = runtime();
    let (tx, mut rx) = oneshot::channel();
    let first = runtime
        .admit(
            authority(&state, &bundle, GENERATION),
            Kind::Outgoing {
                nonce: nonce(),
                sent: true,
                version: Version::Run,
                reply: Some(tx),
            },
        )
        .unwrap();
    let life = first.life.clone();
    let second = runtime
        .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
        .unwrap();
    assert!(life.cancelled().now_or_never().is_none());
    drop(first);
    assert!(life.cancelled().now_or_never().is_some());
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    assert!(second.life.live());
    assert_eq!(runtime.0.lock().unwrap().entries.len(), 1);
    runtime.reset(false);
    assert!(!second.life.live());
    assert!(
        runtime
            .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
            .is_none()
    );
    runtime.hello(PEER, GENERATION, true);
    let after_reset = runtime
        .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
        .unwrap();
    assert_ne!(after_reset.id, second.id);
    runtime.reset(true);
    assert!(!after_reset.life.live());
    runtime.hello(PEER, GENERATION + 1, true);
    assert!(
        runtime
            .admit(authority(&state, &bundle, GENERATION + 1), Kind::Incoming)
            .is_none()
    );
    assert!(runtime.0.lock().unwrap().closed);
}

#[test]
fn peer_age_is_a_reported_snapshot_age_and_never_convergence_or_fresh_reply_time() {
    use folder_run_status::{Observation, Query};
    let (_, _, bundle) = fixture();
    let completion = FolderRunCompletion {
        bundle,
        mode: ManagedSyncMode::SendReceive,
        checkpoint: [8; 32],
        logical_entries: 123,
        uploaded: 4,
        downloaded: 3,
        deleted_local: 2,
        deleted_remote: 1,
        conflicts: 2,
        preserved_local: 2,
    };
    let query = Query::Current {
        run_id: 5,
        update_sequence: 1,
        observation: Observation::LocalCompleted(Box::new(completion)),
        receipt_age: Duration::from_secs(3600),
    };
    let status = WireStatus::from_query(&query);
    assert_eq!(
        serde_json::to_value(&status).unwrap(),
        serde_json::json!({
            "status":"completed", "reported_age_ms":3_600_000, "uploaded":4, "downloaded":3,
            "deleted_local":2, "deleted_remote":1, "conflicts":2, "preserved_local":2
        })
    );
    assert_eq!(
        status.into_peer_status(Duration::from_millis(17)),
        PeerManagedRunStatus::ReportedCompleted {
            age_at_peer_snapshot: Duration::from_secs(3600),
            query_elapsed: Duration::from_millis(17),
            uploaded: 4,
            downloaded: 3,
            deleted_local: 2,
            deleted_remote: 1,
            conflicts: 2,
            preserved_local: 2
        }
    );
    assert_eq!(
        WireStatus::Running {
            reported_age_ms: 60_000
        }
        .into_peer_status(Duration::from_millis(1)),
        PeerManagedRunStatus::ReportedRunning {
            age_at_peer_snapshot: Duration::from_secs(60),
            query_elapsed: Duration::from_millis(1)
        }
    );
    for unavailable in [Query::Unknown, Query::Unavailable, Query::Ambiguous] {
        assert_eq!(
            WireStatus::from_query(&unavailable),
            WireStatus::Unavailable
        );
    }
    for observation in [Observation::Failed, Observation::Cancelled] {
        assert_eq!(
            WireStatus::from_query(&Query::Current {
                run_id: 5,
                update_sequence: 1,
                observation,
                receipt_age: Duration::ZERO
            }),
            WireStatus::Unavailable
        );
    }
    let (_, wire_bundle, _) = fixture();
    let v2 = ReplyV2 {
        nonce: nonce(),
        bundle: wire_bundle,
        status: WireStatus::from_query(&query),
        completed_view: WireCompletedView::from_query(&query),
        unavailable_reason: None,
    };
    assert!(v2.valid());
    let encoded = serde_json::to_value(&v2).unwrap();
    assert_eq!(encoded["completed_view"]["schema"], 1);
    assert_eq!(encoded["completed_view"]["mode"], "send_receive");
    assert_eq!(encoded["completed_view"]["logical_entries"], 123);
    assert!(
        serde_json::from_value::<Reply>(encoded.clone()).is_err(),
        "V2 must never ride V1"
    );
    let mut missing = v2.clone();
    missing.completed_view = None;
    assert!(!missing.valid());
    let mut unknown_schema = v2.clone();
    unknown_schema.completed_view.as_mut().unwrap().schema = 2;
    assert!(!unknown_schema.valid());
    let mut running = v2.clone();
    running.status = WireStatus::Running { reported_age_ms: 0 };
    assert!(
        !running.valid(),
        "a current Running result cannot carry an older checkpoint"
    );
    running.completed_view = None;
    let legacy = serde_json::json!({
        "nonce": running.nonce, "bundle": running.bundle,
        "status": {"status": "running", "reported_age_ms": 0},
    });
    // The internal reply carries additional bookkeeping that neither legacy encoder exposes.
    assert_eq!(
        serde_json::to_value(running.clone().into_reply()).unwrap(),
        legacy
    );
    let mut checkpoint = legacy;
    checkpoint["completed_view"] = serde_json::Value::Null;
    checkpoint["unavailable_reason"] = serde_json::Value::Null;
    assert_eq!(serde_json::to_value(&running).unwrap(), checkpoint);
    let counts = FolderActionCounts {
        handled: 1,
        planned: 2,
    };
    let upgraded = ActionReply {
        report: running.clone(),
        action_counts: Some(counts),
    };
    let encoded_actions = serde_json::to_value(&upgraded).unwrap();
    assert!(serde_json::from_value::<Reply>(encoded_actions.clone()).is_err());
    assert!(serde_json::from_value::<ReplyV2>(encoded_actions.clone()).is_err());
    assert_eq!(
        serde_json::from_value::<ActionReply>(encoded_actions)
            .unwrap()
            .into_reply()
            .unwrap()
            .action_counts,
        Some(counts)
    );
    assert!(
        ActionReply {
            report: running,
            action_counts: Some(FolderActionCounts {
                handled: 3,
                planned: 2
            })
        }
        .into_reply()
        .is_none()
    );
    assert!(
        ActionReply {
            report: v2.clone(),
            action_counts: Some(counts)
        }
        .into_reply()
        .is_none()
    );
    let roundtrip: ReplyV2 = serde_json::from_value(encoded).unwrap();
    assert_eq!(roundtrip, v2);

    let old = Query::Current {
        run_id: 5,
        update_sequence: 0,
        observation: Observation::Running,
        receipt_age: Duration::from_millis(MAX_REPORTED_AGE_MS + 1),
    };
    assert_eq!(WireStatus::from_query(&old), WireStatus::Unavailable);
    assert_eq!(
        WireStatus::Running {
            reported_age_ms: MAX_REPORTED_AGE_MS + 1
        }
        .into_peer_status(Duration::ZERO),
        PeerManagedRunStatus::Unavailable
    );
}

#[tokio::test]
async fn held_provider_state_obeys_one_deadline_and_cancellation_creates_no_pending_owner() {
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    assert!(service.network.is_none());
    let held = service.state.lock().await;
    let before = serde_json::to_value(&*held).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
    let timed_out = tokio::time::timeout(
        Duration::from_secs(1),
        service.managed_report_state_before(deadline),
    )
    .await
    .expect("state admission must remain bounded");
    assert!(timed_out.is_none());
    drop(timed_out);
    assert!(tokio::time::Instant::now() >= deadline);
    assert!(
        service
            .managed_peer_reports
            .0
            .lock()
            .unwrap()
            .entries
            .is_empty()
    );
    // Cancel a still-waiting admission future too. No task, query nonce or
    // execution owner has been admitted just to wait for the state guard.
    {
        let waiting = service
            .managed_report_state_before(tokio::time::Instant::now() + Duration::from_secs(1));
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());
    }
    assert!(
        service
            .managed_peer_reports
            .0
            .lock()
            .unwrap()
            .entries
            .is_empty()
    );
    drop(held);
    // Tokio timeout_at can poll an immediately-ready inner lock first. The
    // actual helper must still reject this original expired absolute deadline.
    assert!(
        service
            .managed_report_state_before(deadline)
            .await
            .is_none(),
        "releasing the state lock cannot renew an expired request deadline"
    );
    let admitted = service
        .managed_report_state_before(tokio::time::Instant::now() + Duration::from_secs(1))
        .await
        .expect("a separately fresh admission can acquire the released lock");
    assert_eq!(serde_json::to_value(&*admitted).unwrap(), before);
    assert!(
        service
            .managed_peer_reports
            .0
            .lock()
            .unwrap()
            .entries
            .is_empty()
    );
    drop(admitted);
    assert!(service.state.try_lock().is_ok());
    // open() starts the storage actor even without a ServiceRuntime/endpoint.
    // Await its normal retirement before dropping the Provider/temp directory.
    service
        .backends
        .shutdown()
        .await
        .expect("fixture storage worker shutdown");
    drop(service);
}

#[tokio::test]
async fn coupled_mapping_removal_retires_same_generation_tokens_and_preserves_other_accounts() {
    let directory = tempfile::tempdir().unwrap();
    let service = CenteralService::open(directory.path().to_path_buf()).unwrap();
    assert!(service.network.is_none());
    let other_peer = [4; 32];
    let second_same_account_peer = [5; 32];
    let other_account = "e".repeat(64);
    let (mut state, bundle, _) = fixture();
    state.people.push(AccountRecord {
        public_key: other_account.clone(),
        display_name: None,
        status: ConnectionStatus::Connected,
        connected_at: Some(1),
    });
    state.groups[0].members.push(GroupMember {
        public_key: other_account.clone(),
        role: GroupRole::Spectator,
    });
    *service.state.lock().await = state;
    // Controlled authenticated-mapping fixture; this does not simulate or
    // qualify AccountHello signature verification or an actual connection.
    {
        let mut accounts = service.peer_accounts.write().unwrap();
        accounts.insert(PEER, remote_account());
        accounts.insert(second_same_account_peer, remote_account());
        accounts.insert(other_peer, other_account.clone());
        for peer in [PEER, second_same_account_peer, other_peer] {
            service.managed_peer_reports.hello(peer, GENERATION, true);
        }
    }
    let (original, second_same_account, unrelated) = {
        let state = service.state.lock().await;
        let original = service
            .managed_peer_reports
            .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
            .unwrap();
        let second = Authority::capture(
            &state,
            second_same_account_peer,
            GENERATION,
            &remote_account(),
            &bundle,
        )
        .unwrap();
        let second = service
            .managed_peer_reports
            .admit(second, Kind::Incoming)
            .unwrap();
        let other =
            Authority::capture(&state, other_peer, GENERATION, &other_account, &bundle).unwrap();
        let other = service
            .managed_peer_reports
            .admit(other, Kind::Incoming)
            .unwrap();
        (original, second, other)
    };
    service.forget_peer_account_mapping(PEER);
    assert!(!service.peer_accounts.read().unwrap().contains_key(&PEER));
    assert!(!original.life.live());
    assert_eq!(
        service.managed_peer_reports.negotiated(PEER, GENERATION),
        None
    );
    assert!(second_same_account.life.live() && unrelated.life.live());
    {
        let mut accounts = service.peer_accounts.write().unwrap();
        accounts.insert(PEER, remote_account());
        service.managed_peer_reports.hello(PEER, GENERATION, true);
    }
    let fresh = {
        let state = service.state.lock().await;
        service
            .managed_peer_reports
            .admit(authority(&state, &bundle, GENERATION), Kind::Incoming)
            .unwrap()
    };
    assert!(fresh.life.live());
    assert_ne!(fresh.id, original.id);
    assert!(
        !original.life.live(),
        "same mapping and generation must not revive an old pending token"
    );
    assert!(
        !service
            .managed_peer_reports
            .0
            .lock()
            .unwrap()
            .entries
            .contains_key(&original.id)
    );
    service.forget_account_transport_mappings(&remote_account());
    {
        let accounts = service.peer_accounts.read().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts.get(&other_peer), Some(&other_account));
        assert!(!accounts.contains_key(&PEER) && !accounts.contains_key(&second_same_account_peer));
    }
    assert!(!fresh.life.live() && !second_same_account.life.live());
    assert!(unrelated.life.live());
    assert_eq!(
        service.managed_peer_reports.negotiated(PEER, GENERATION),
        None
    );
    assert_eq!(
        service
            .managed_peer_reports
            .negotiated(second_same_account_peer, GENERATION),
        None
    );
    assert_eq!(
        service
            .managed_peer_reports
            .negotiated(other_peer, GENERATION),
        Some(true)
    );
    {
        let pending = service.managed_peer_reports.0.lock().unwrap();
        assert_eq!(pending.entries.len(), 1);
        assert!(pending.entries.contains_key(&unrelated.id));
    }
    drop(original);
    drop(fresh);
    drop(second_same_account);
    drop(unrelated);
    assert!(
        service
            .managed_peer_reports
            .0
            .lock()
            .unwrap()
            .entries
            .is_empty()
    );
    service
        .backends
        .shutdown()
        .await
        .expect("fixture storage worker shutdown");
    drop(service);
}

#[tokio::test]
async fn retained_native_session_joins_inventory_and_active_retirement_cannot_clear_unknown() {
    use centeral_sdk::folder_run::{NativeFolderBinding, NativeFolderExecution};
    use centeral_sdk::native_folder_session::{
        NativeFolderSessionCommand as Command, NativeFolderSessionContext,
    };
    let dir = tempfile::tempdir().unwrap();
    let service = CenteralService::open(dir.path().to_owned()).unwrap();
    let (mut state, _, bundle) = fixture();
    // Shared resources require an explicit writable local group role for SendReceive.
    state.groups[0].members.push(GroupMember {
        public_key: local_account(),
        role: GroupRole::Member,
    });
    assert!(state.resources.iter().all(|resource| {
        let access = super::super::resource_access::current_access(&state, resource);
        access.can_read && access.can_write
    }));
    *service.state.lock().await = state;
    let (account, provider) = service.native_folder_provider_identity().await.unwrap();
    let context = NativeFolderSessionContext {
        account_public_key: account.clone(),
        provider_instance: provider.clone(),
    };
    let binding = NativeFolderBinding {
        account_public_key: account,
        provider_instance: provider,
        attachment_incarnation: "original-native-attachment".into(),
        bundle: bundle.clone(),
        mode: ManagedSyncMode::SendReceive,
    };
    let mut session = service
        .open_native_execution_session(APP, context)
        .await
        .unwrap();
    let attached = session
        .dispatch(Command::Attach {
            binding: binding.clone(),
        })
        .await
        .response;
    assert!(
        matches!(attached, Response::Applied),
        "Attach response: {attached:?}"
    );
    assert!(matches!(
        session
            .dispatch(Command::Begin {
                attachment_incarnation: binding.attachment_incarnation.clone()
            })
            .await
            .response,
        Response::Applied
    ));
    {
        let state = service.state.lock().await;
        let resources: [ResourceRecord; 3] = state.resources.clone().try_into().unwrap();
        let sample = service
            .sample_managed_folder_report(&state, &bundle, &resources)
            .unwrap();
        assert!(matches!(
            sample.query(),
            folder_run_status::Query::Current {
                observation: folder_run_status::Observation::Running,
                ..
            }
        ));
    }
    let completion = FolderRunCompletion {
        bundle: bundle.clone(),
        mode: ManagedSyncMode::SendReceive,
        checkpoint: [4; 32],
        logical_entries: 7,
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
                completion: Some(completion)
            })
            .await
            .response,
        Response::Applied
    ));
    assert!(service.local_completed_view(&bundle).await.is_some());
    // Real additional in-process controller occupancy invalidates the same inventory.
    let other = NativeFolderExecution::new(NativeFolderBinding {
        attachment_incarnation: "another-controller".into(),
        ..binding.clone()
    });
    assert!(service.enroll_native_folder_execution(&other).await);
    assert!(service.local_completed_view(&bundle).await.is_none());
    other.retire();
    assert!(service.local_completed_view(&bundle).await.is_some());
    // Retained-session idle time itself does not discard a joined completion.
    assert!(matches!(
        session
            .dispatch(Command::Begin {
                attachment_incarnation: binding.attachment_incarnation.clone()
            })
            .await
            .response,
        Response::Applied
    ));
    session.retirement_handle().unwrap()();
    assert!(service.local_completed_view(&bundle).await.is_none());
    drop(session);
    let mut replacement = service
        .open_native_execution_session(
            APP,
            NativeFolderSessionContext {
                account_public_key: binding.account_public_key.clone(),
                provider_instance: binding.provider_instance.clone(),
            },
        )
        .await
        .unwrap();
    let replacement_binding = NativeFolderBinding {
        attachment_incarnation: "genuine-later-controller".into(),
        ..binding
    };
    assert!(
        matches!(
            replacement
                .dispatch(Command::Attach {
                    binding: replacement_binding.clone()
                })
                .await
                .response,
            Response::Applied
        ),
        "reporting uncertainty must not ban genuinely later ordinary work"
    );
    assert!(matches!(
        replacement
            .dispatch(Command::Begin {
                attachment_incarnation: replacement_binding.attachment_incarnation.clone()
            })
            .await
            .response,
        Response::Applied
    ));
    assert!(matches!(
        replacement
            .dispatch(Command::Complete {
                attachment_incarnation: replacement_binding.attachment_incarnation.clone(),
                completion: None
            })
            .await
            .response,
        Response::Applied
    ));
    let state = service.state.lock().await;
    let resources: [ResourceRecord; 3] = state.resources.clone().try_into().unwrap();
    let sample = service
        .sample_managed_folder_report(&state, &bundle, &resources)
        .unwrap();
    assert!(sample.inventory_unproven());
    assert!(matches!(
        sample.query(),
        folder_run_status::Query::Unavailable
    ));
    drop(state);
    service
        .managed_runtime
        .reports
        .lock()
        .unwrap()
        .reset_account();
    let state = service.state.lock().await;
    let sample = service
        .sample_managed_folder_report(&state, &bundle, &resources)
        .unwrap();
    assert!(
        sample.inventory_unproven(),
        "account ABA is not a new Provider generation"
    );
}
