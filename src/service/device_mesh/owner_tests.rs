//! Registry and counted-admission tests, not transport/handshake/TUN acceptance.
use super::*;
use crate::service::SessionRoute;
use centeral_sdk::protocol::{DeviceRecord, SessionRecord, Target};
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

fn state() -> ServiceState {
    let mut state = ServiceState {
        local_public_key: hex::encode([1; 32]),
        current_device_id: hex::encode([2; 32]),
        ..ServiceState::default()
    };
    for key in [[2; 32], [3; 32]] {
        state.devices.push(DeviceRecord {
            id: hex::encode(key),
            name: "Owned mesh fixture".into(),
            platform: "fixture".into(),
            added_at: 1,
            last_seen_at: 1,
            current: key == [2; 32],
            revoked: false,
        });
    }
    state.sessions.push(SessionRecord {
        id: "owned-mesh-session".into(),
        owner_app: "owned.mesh".into(),
        target: Target::account_device(hex::encode([1; 32]), hex::encode([3; 32])),
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Open,
        metadata: BTreeMap::new(),
        created_at: 1,
    });
    state.session_routes.insert(
        "owned-mesh-session".into(),
        vec![SessionRoute {
            controlled: None,
            account_public_key: hex::encode([1; 32]),
            device_id: Some(hex::encode([3; 32])),
            initiated_by_local: true,
            status: SessionStatus::Open,
        }],
    );
    state
}

#[test]
fn current_registry_changes_deny_the_same_previously_valid_session() {
    let original = state();
    assert!(
        registry_peer(
            &original,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_ok()
    );
    let mut revoked = original.clone();
    revoked.devices[1].revoked = true;
    assert!(
        registry_peer(
            &revoked,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut removed = original.clone();
    removed.devices.pop();
    assert!(
        registry_peer(
            &removed,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut other_account = original.clone();
    other_account.local_public_key = hex::encode([8; 32]);
    assert!(
        registry_peer(
            &other_account,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut closed = original.clone();
    closed.sessions[0].status = SessionStatus::Closed;
    assert!(
        registry_peer(
            &closed,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut wrong_target = original.clone();
    wrong_target.sessions[0].target =
        Target::account_device(hex::encode([1; 32]), hex::encode([4; 32]));
    assert!(
        registry_peer(
            &wrong_target,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut wrong_route = original;
    wrong_route
        .session_routes
        .get_mut("owned-mesh-session")
        .unwrap()[0]
        .account_public_key = hex::encode([8; 32]);
    assert!(
        registry_peer(
            &wrong_route,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
}

fn stored_owner(root: &std::path::Path) -> Owner {
    let stat = std::fs::metadata(root).unwrap();
    let mut store = Store::create(root, [1; 32], (stat.dev(), stat.ino())).unwrap();
    for key in [[2; 32], [3; 32]] {
        let next = store.book().unwrap().with_device(key).unwrap();
        store.commit(&next).unwrap();
    }
    let next = store.book().unwrap().with_enabled(true).unwrap();
    store.commit(&next).unwrap();
    Owner {
        account: [1; 32],
        local: [2; 32],
        provider: "owned-provider".into(),
        inner: Mutex::new(Inner {
            store,
            subnet_current: None,
            subnet_journal_devices: None,
            peers: BTreeMap::new(),
            seen_sessions: BTreeSet::new(),
            next_id: 1,
            stopped: false,
            debt: None,
        }),
    }
}

#[test]
fn registry_revocation_persists_tombstone_and_reopen_does_not_undo_it() {
    let root = tempfile::tempdir().unwrap();
    let owner = stored_owner(root.path());
    let before = owner.status().revision.unwrap();
    let mut current = state();
    current.devices[1].revoked = true;
    owner.state_changed(&current);
    assert_eq!(owner.status().revision, Some(before + 1));
    assert_eq!(owner.status().debt, None);
    drop(owner);
    let stat = std::fs::metadata(root.path()).unwrap();
    let store = Store::open(root.path(), [1; 32], (stat.dev(), stat.ino())).unwrap();
    assert!(store.book().unwrap().with_device([3; 32]).is_err());
    assert!(store.book().unwrap().address([2; 32]).is_ok());
}

#[test]
fn failed_revocation_checkpoint_closes_admission_and_retains_exact_recovery_debt() {
    let root = tempfile::tempdir().unwrap();
    let owner = stored_owner(root.path());
    owner.inner.lock().unwrap().store.fault = Some(super::super::store::Fault::AfterRename);
    let mut current = state();
    current.devices[1].revoked = true;
    owner.state_changed(&current);
    let status = owner.status();
    assert!(status.admission_closed);
    assert!(status.debt.is_some());
    assert!(owner.inner.lock().unwrap().store.book().is_err());
    drop(owner);
    let stat = std::fs::metadata(root.path()).unwrap();
    let store = Store::open(root.path(), [1; 32], (stat.dev(), stat.ino())).unwrap();
    assert!(store.book().unwrap().with_device([3; 32]).is_err());
}

#[tokio::test]
async fn counted_gate_closes_new_admission_and_cancelled_drain_retains_original_count() {
    let gate = Gate::new();
    gate.enter().unwrap();
    gate.enter().unwrap();
    gate.close();
    assert!(gate.enter().is_err());
    assert_eq!(gate.count(), 2);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), gate.drained())
            .await
            .is_err()
    );
    assert_eq!(gate.count(), 2);
    gate.leave();
    assert_eq!(gate.count(), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), gate.drained())
            .await
            .is_err()
    );
    gate.leave();
    tokio::time::timeout(Duration::from_secs(1), gate.drained())
        .await
        .unwrap();
    assert_eq!(gate.count(), 0);
    assert!(gate.enter().is_err());
}

#[test]
fn retired_owner_stays_closed_even_with_other_account_state_supplied_later() {
    let root = tempfile::tempdir().unwrap();
    let owner = stored_owner(root.path());
    let mut switched = state();
    switched.local_public_key = hex::encode([7; 32]);
    owner.state_changed(&switched);
    assert!(owner.status().admission_closed);
    owner.state_changed(&state());
    assert!(owner.status().admission_closed);
}

#[tokio::test]
async fn failed_mesh_retirement_still_attempts_existing_cleanup_and_reports_both_errors() {
    let root = tempfile::tempdir().unwrap();
    let owner = Arc::new(stored_owner(root.path()));
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = owner.inner.lock().unwrap();
        panic!("owned test mutex poison");
    }));
    let service = CenteralService::open(root.path().to_path_buf()).unwrap();
    service.mesh.inner.lock().unwrap().owner = Some(owner);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let next: crate::service::runtime_retirement::Cleanup = Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err("owned existing cleanup debt".to_owned()) })
    });
    let cleanup = super::super::retirement_barrier(service, Some(next));
    let error = cleanup().await.unwrap_err();
    assert!(error.contains("mesh owner lock poisoned"));
    assert!(error.contains("owned existing cleanup debt"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn losing_peer_handle_closes_admission_without_fabricating_counted_drain() {
    let root = tempfile::tempdir().unwrap();
    let owner = Arc::new(stored_owner(root.path()));
    let gate = Arc::new(Gate::new());
    gate.enter().unwrap();
    let handle = PeerHandle {
        owner,
        id: 1,
        gate: gate.clone(),
    };
    drop(handle);
    assert!(gate.enter().is_err());
    assert_eq!(gate.count(), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), gate.drained())
            .await
            .is_err()
    );
    gate.leave();
    tokio::time::timeout(Duration::from_secs(1), gate.drained())
        .await
        .unwrap();
}

#[test]
fn implicit_own_device_target_keeps_exact_account_device_and_direction_checks() {
    let mut current = state();
    current.sessions[0].target = Target::Device {
        device_id: hex::encode([3; 32]),
    };
    assert!(
        registry_peer(
            &current,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_ok()
    );
    let mut unrelated = current.clone();
    unrelated.sessions[0].target = Target::Device {
        device_id: hex::encode([9; 32]),
    };
    assert!(
        registry_peer(
            &unrelated,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut revoked = current.clone();
    revoked.devices[1].revoked = true;
    assert!(
        registry_peer(
            &revoked,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut self_target = current.clone();
    self_target.sessions[0].target = Target::Device {
        device_id: hex::encode([2; 32]),
    };
    assert!(
        registry_peer(
            &self_target,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut other_account = current.clone();
    other_account.sessions[0].target =
        Target::account_device(hex::encode([9; 32]), hex::encode([3; 32]));
    assert!(
        registry_peer(
            &other_account,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
    let mut broad = current.clone();
    broad.sessions[0].target = Target::Account {
        public_key: hex::encode([1; 32]),
    };
    assert!(registry_peer(&broad, [1; 32], "owned.mesh", "owned-mesh-session", [3; 32]).is_err());
    current
        .session_routes
        .get_mut("owned-mesh-session")
        .unwrap()[0]
        .account_public_key = hex::encode([9; 32]);
    assert!(
        registry_peer(
            &current,
            [1; 32],
            "owned.mesh",
            "owned-mesh-session",
            [3; 32]
        )
        .is_err()
    );
}

#[tokio::test]
async fn subnet_address_assignment_preserves_enabled_tombstones_and_uncertain_write_debt() {
    let root = tempfile::tempdir().unwrap();
    let mut owner = stored_owner(root.path());
    let service = CenteralService::open(root.path().to_path_buf()).unwrap();
    owner.provider = service.persistent_forward_instance.clone();
    let mut registry = state();
    let mut additional = registry.devices[1].clone();
    additional.id = hex::encode([4; 32]);
    registry.devices.push(additional);
    *service.state.lock().await = registry.clone();
    let before = owner.inner.lock().unwrap().store.book().unwrap().clone();
    let preview = owner
        .subnet_address_preview_locked(&service, &registry, &before, [4; 32])
        .unwrap();
    assert_eq!(preview.enabled(), before.enabled());
    assert_eq!(preview.address([2; 32]), before.address([2; 32]));
    assert_eq!(preview.address([3; 32]), before.address([3; 32]));
    assert_eq!(owner.inner.lock().unwrap().store.book().unwrap(), &before);
    owner.inner.lock().unwrap().store.fault = Some(super::super::store::Fault::AfterRename);
    assert!(
        owner
            .initialize_subnet_addresses_locked(&service, &registry, &before, [4; 32])
            .is_err()
    );
    assert!(owner.status().debt.is_some());
    assert!(
        owner
            .subnet_packet_snapshot_locked(&service, &registry)
            .is_err()
    );
    assert!(
        owner
            .initialize_subnet_addresses_locked(&service, &registry, &before, [4; 32])
            .is_err()
    );
    // Ordinary checkpoint recovery is explicit and keeps the exact stored address.
    owner.recover_checkpoint(&service).await.unwrap();
    let recovered = owner.inner.lock().unwrap().store.book().unwrap().clone();
    assert_eq!(recovered, preview);
    let revoked = recovered.with_revoked([4; 32]).unwrap();
    owner.inner.lock().unwrap().store.commit(&revoked).unwrap();
    assert!(
        owner
            .subnet_address_preview_locked(&service, &registry, &revoked, [4; 32])
            .is_err()
    );
    assert_eq!(owner.inner.lock().unwrap().store.book().unwrap(), &revoked);
}
