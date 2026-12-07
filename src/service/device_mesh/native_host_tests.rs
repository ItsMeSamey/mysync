//! Owned task/comparison regressions. No helper, TUN, kernel route or live authority is fabricated.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn binding(peer: u8) -> owner::NativeBinding {
    owner::NativeBinding {
        account: [1; 32],
        local_device: [2; 32],
        peer_device: [peer; 32],
        provider_instance: hex::encode([3; 16]),
        session: format!("owned-native-test-{peer}"),
        generation: 7,
        policy_revision: 8,
        agreement: super::super::negotiation::Agreement {
            account: [1; 32],
            initiator: [2; 32],
            responder: [peer; 32],
            initiator_address: "100.64.1.2".parse().unwrap(),
            responder_address: Ipv4Addr::new(100, 64, 1, peer),
            initiator_nonce: [4; 32],
            responder_nonce: [peer; 32],
            mtu: 1280,
        },
        underlays: vec!["192.0.2.1".parse().unwrap()],
    }
}

#[test]
fn peer_configuration_reuses_host_and_rejects_identity_address_or_mtu_changes() {
    let first = binding(5);
    let host = host_config(&first).unwrap();
    let one = peer_config(&host, &first, 1).unwrap();
    let two = peer_config(&host, &binding(6), 2).unwrap();
    assert_eq!(one.host_lease, host.lease);
    assert_eq!(two.host_lease, host.lease);
    assert_eq!(one.local, two.local);
    assert_eq!(one.provider_instance, two.provider_instance);
    assert_ne!(one.peer_device, two.peer_device);
    assert_ne!(one.agreement_digest, two.agreement_digest);
    assert_eq!(one.grant_sequence, 1);
    assert_eq!(two.grant_sequence, 2);
    let original = (
        host.account,
        host.local_device,
        host.provider_instance,
        host.local,
        host.mtu,
        host.lease,
    );
    let mut changed = first.clone();
    changed.account = [9; 32];
    assert!(peer_config(&host, &changed, 3).is_err());
    changed = first.clone();
    changed.local_device = [9; 32];
    assert!(peer_config(&host, &changed, 3).is_err());
    changed = first.clone();
    changed.provider_instance = hex::encode([9; 16]);
    assert!(peer_config(&host, &changed, 3).is_err());
    changed = first.clone();
    changed.agreement.initiator_address = "100.64.2.1".parse().unwrap();
    assert!(peer_config(&host, &changed, 3).is_err());
    changed = first;
    changed.agreement.mtu = 1200;
    assert!(peer_config(&host, &changed, 3).is_err());
    assert_eq!(
        (
            host.account,
            host.local_device,
            host.provider_instance,
            host.local,
            host.mtu,
            host.lease
        ),
        original
    );
}

#[test]
fn current_underlay_overlap_and_generation_change_cannot_reuse_saved_native_binding() {
    let saved = binding(5);
    let host = host_config(&saved).unwrap();
    let peers = vec![addresses(&saved).1, addresses(&binding(6)).1];
    assert!(same_peer(&saved, &saved));
    assert!(underlays_safe(&host, &peers, &saved.underlays));
    for overlap in [host.local, peers[0], peers[1]] {
        assert!(!underlays_safe(&host, &peers, &[overlap.into()]));
    }
    assert!(!underlays_safe(&host, &peers, &[]));
    let mut changed = saved.clone();
    changed.generation += 1;
    assert!(!same_peer(&changed, &saved));
    changed = saved.clone();
    changed.policy_revision += 1;
    assert!(!same_peer(&changed, &saved));
    changed = saved.clone();
    changed.session.push('2');
    assert!(!same_peer(&changed, &saved));
    changed = saved.clone();
    changed.agreement.responder_nonce[0] ^= 1;
    assert!(!same_peer(&changed, &saved));
    // This is comparison logic only. It does not mint a Native Review or a route guard.
}

struct Count(Arc<AtomicUsize>);
impl Drop for Count {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
#[tokio::test]
async fn cancelled_native_join_wait_keeps_original_task_until_actual_completion() {
    let (stop, _) = watch::channel(false);
    let (retry, _) = watch::channel(0);
    let (commands, _receiver) = mpsc::channel(1);
    let native = Arc::new(NativeHost {
        device_names: false,
        name_account: [1; 32],
        name_local: [2; 32],
        admission: StopSignal::default(),
        stop,
        retry,
        commands,
        controls: Mutex::new(BTreeMap::new()),
        owned: AsyncMutex::new(Owned::default()),
        job: AsyncMutex::new(Job::default()),
        status: Mutex::new(Status {
            phase: Phase::ConsentAndSetup,
            installed_peers: BTreeMap::new(),
            write_acks: 0,
            write_failures: 0,
            unknown_deliveries: 0,
            error: Some("preserved operation failure".into()),
            child_exit: None,
            names_configured: false,
        }),
    });
    let (release, wait) = tokio::sync::oneshot::channel();
    let count = Arc::new(AtomicUsize::new(1));
    let original_count = Count(count.clone());
    let worker = native.clone();
    native.job.lock().await.handle = Some(tokio::spawn(async move {
        let _original_count = original_count;
        let _ = wait.await;
        worker.mark_closed();
    }));
    let exercise = async {
        let mut joining = Box::pin(native.stop_and_join());
        if tokio::time::timeout(Duration::from_millis(2), &mut joining)
            .await
            .is_ok()
        {
            return Err("blocked original task was incorrectly reported closed".to_owned());
        }
        drop(joining);
        if count.load(Ordering::SeqCst) != 1 {
            return Err("cancelled wait dropped original task work".into());
        }
        let job = native.job.lock().await;
        if job.joined || job.handle.is_none() {
            return Err("cancelled wait lost its original handle".into());
        }
        Ok(())
    }
    .await;
    // Cleanup precedes all assertions. This test owns only this in-memory task.
    let _ = release.send(());
    let cleanup = tokio::time::timeout(Duration::from_secs(2), native.stop_and_join()).await;
    if !matches!(cleanup, Ok(Ok(()))) {
        std::mem::forget(native); // Retain the exact unresolved handle; never turn timeout into closure.
        panic!("owned native join test cleanup remained unresolved");
    }
    exercise.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(native.job.lock().await.joined);
    assert!(native.job.lock().await.handle.is_none());
    assert_eq!(native.status().phase, Phase::Closed);
    assert_eq!(
        native.status().error.as_deref(),
        Some("preserved operation failure")
    );
    assert_eq!(native.status().write_acks, 0);
    assert!(
        native.status().child_exit.is_none(),
        "No helper was launched by this task test"
    );
}

/// Exercise the real admission method with an actual captured peer review. This
/// test owner has a bounded queue but no worker, helper, descriptor or native readiness.
pub(in crate::service::device_mesh) fn check_name_mode_admission(
    review: Review,
    host_mode: bool,
    expected: bool,
) -> Result<()> {
    let (stop, _stopped) = watch::channel(false);
    let (retry, _retried) = watch::channel(0);
    let (commands, mut receiver) = mpsc::channel(1);
    let native = NativeHost {
        device_names: host_mode,
        name_account: review.binding.account,
        name_local: review.binding.local_device,
        admission: StopSignal::default(),
        stop,
        retry,
        commands,
        controls: Mutex::new(BTreeMap::new()),
        owned: AsyncMutex::new(Owned::default()),
        job: AsyncMutex::new(Job::default()),
        status: Mutex::new(Status {
            phase: Phase::ConsentAndSetup,
            installed_peers: BTreeMap::new(),
            write_acks: 0,
            write_failures: 0,
            unknown_deliveries: 0,
            error: None,
            child_exit: None,
            names_configured: false,
        }),
    };
    let result = native.add_reviewed(review);
    let queued = receiver.try_recv().ok();
    let controls = native
        .controls
        .lock()
        .map_err(|_| "test controls poisoned")?
        .len();
    if result.is_ok() != expected
        || queued.is_some() != expected
        || controls != usize::from(expected)
    {
        return Err(format!(
            "exact DNS review admission differed: result={result:?}, queued={}, controls={controls}",
            queued.is_some()
        ));
    }
    if !expected
        && result.as_ref().err().map(String::as_str)
            != Some("Disconnect the original native host before changing device names")
    {
        return Err(format!(
            "DNS mismatch did not fail at exact-mode admission: {result:?}"
        ));
    }
    if native.resolved_name(native.name_local).is_some() {
        return Err("requested host mode became name readiness without a helper receipt".into());
    }
    if let Some(mut queued) = queued {
        let peer = queued.binding.peer_device;
        let original = addresses(&queued.binding).1;
        assert_eq!(
            native.installed_peer_address(peer),
            None,
            "review alone is not an installed address"
        );
        {
            let mut status = native.status.lock().unwrap();
            status.phase = Phase::Active;
            status.installed_peers.insert(peer, original);
        }
        assert_eq!(native.installed_peer_address(peer), Some(original));
        assert_eq!(native.installed_peer_address(native.name_local), None);
        assert_eq!(
            native.installed_routes().get(&hex::encode(peer)),
            Some(&(original, None))
        );
        native.remove_peer_control(peer)?;
        assert!(native.installed_routes().is_empty());
        // A queued replacement with the same device ID must never inherit the old receipt.
        let replacement = Ipv4Addr::new(100, 64, 0, 99);
        if peer == queued.binding.agreement.initiator {
            queued.binding.agreement.initiator_address = replacement;
        } else {
            queued.binding.agreement.responder_address = replacement;
        }
        assert_ne!(original, replacement);
        native.add_reviewed(queued)?;
        assert_eq!(native.installed_peer_address(peer), None);
        assert!(receiver.try_recv().is_ok());
        native.admission.close();
        native
            .status
            .lock()
            .unwrap()
            .installed_peers
            .insert(peer, replacement);
        assert_eq!(
            native.installed_peer_address(peer),
            None,
            "closed admission invalidates copied addresses"
        );
    }
    Ok(())
}
