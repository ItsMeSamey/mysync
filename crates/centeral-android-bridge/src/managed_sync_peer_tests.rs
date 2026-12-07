use super::*;

fn query(id: u64) -> Query {
    let app = "owned.report.fixture";
    let set = "a".repeat(32);
    let resources: Vec<_> = ["hyperdrive", "key_value", "append_only_log"]
        .into_iter()
        .zip(["files", "manifest", "entries"])
        .enumerate()
        .map(|(i, (kind, suffix))| {
            json!({
                "key": {"app_id": app, "resource_id": format!("sync/{set}/{suffix}")},
                "display_name": suffix, "kind": kind, "public_key": format!("{i:064x}"),
                "metadata": {"centeralsync.set_id": set, "centeralsync.alpha": "true"}
            })
        })
        .collect();
    Query { binding: Binding { account: "b".repeat(64), account_generation: 7,
        provider_generation: "c".repeat(64), nonce: "d".repeat(32) },
        provider_instance: "e".repeat(32), query_id: id,
        expected: serde_json::from_value(json!({"app_id": app,
            "operation_id": {"namespace": "f".repeat(32), "sequence": 1},
            "intent": {"expected_account": "b".repeat(64), "expected_bundle": resources,
                "suggested_name": "Owned fixture", "descriptor": {"kind": "centeral_sync_v1",
                    "descriptor": {"set_id": set, "name": "Owned fixture"}}},
            "revision": 4, "status": "approved", "attachment_id": "1".repeat(32), "selected_mode": "send_receive"
        })).unwrap(), target: Target { account_public_key: "2".repeat(64), device_id: "3".repeat(64), generation: 9 } }
}
#[test]
fn peer_cancel_before_admission_and_uncertain_absence_never_replay() {
    let lane = Lane::default();
    let first = query(1);
    lane.bind(&first).unwrap();
    lane.cancel(1);
    assert_eq!(
        lane.run(first.clone(), false, |_| panic!(
            "cancelled request dispatched"
        ))
        .unwrap()["status"],
        "cancelled"
    );
    assert_eq!(
        lane.run(first.clone(), true, |_| panic!("reconciliation dispatched"))
            .unwrap()["status"],
        "cancelled"
    );
    let mut replaced = first;
    replaced.target.generation += 1;
    assert!(
        lane.run(replaced, true, |_| panic!("rebound target dispatched"))
            .is_err()
    );
    let second = query(2);
    assert_eq!(
        lane.run(second.clone(), true, |_| panic!("absent query replayed"))
            .unwrap()["status"],
        "not_admitted"
    );
    assert_eq!(
        lane.run(second, false, |_| panic!("late original dispatched"))
            .unwrap()["status"],
        "not_admitted"
    );
    let third = query(3);
    assert_eq!(
        lane.run(third.clone(), false, |_| envelope(&third, "unsupported"))
            .unwrap()["status"],
        "unsupported"
    );
}
#[test]
fn peer_shutdown_signals_but_waits_for_original_invocation_and_preserves_panic() {
    let lane = Arc::new(Lane::default());
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        // Scope-local sender drops before scoped joins if an assertion unwinds.
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let owned = lane.clone();
        let worker = scope.spawn(move || {
            let q = query(1);
            owned
                .run(q.clone(), false, |cancel| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    assert_eq!(*cancel.borrow(), u64::MAX);
                    envelope(&q, "cancelled")
                })
                .unwrap()
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        lane.close();
        assert!(matches!(
            lane.state.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        let (joined_tx, joined_rx) = std::sync::mpsc::channel();
        let closing = lane.clone();
        let joiner = scope.spawn(move || {
            let result = closing.join();
            joined_tx.send(result).unwrap();
        });
        assert!(joined_rx.try_recv().is_err());
        drop(release_tx);
        assert_eq!(worker.join().unwrap()["status"], "cancelled");
        assert!(
            joined_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_ok()
        );
        joiner.join().unwrap();
    });
    let poisoned = Lane::default();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = poisoned.run(query(1), false, |_| panic!("owned fixture panic"));
        }))
        .is_err()
    );
    poisoned.close();
    assert!(poisoned.join().is_err());
}
#[test]
fn optional_completion_uses_actual_cycle_bundle_and_invalid_metadata_is_absent() {
    let q = query(1);
    let value = json!({"checkpoint": "4".repeat(64), "logical_entries": 2,
        "uploaded": 1, "downloaded": 2, "deleted_local": 3, "deleted_remote": 4,
        "conflicts": 5, "preserved_local": 6});
    let report = completion_for(&q.expected, value.clone()).unwrap();
    assert_eq!(
        report.bundle,
        FolderRunBundle::from_resources(
            &q.expected.app_id,
            q.expected.intent.descriptor.set_id(),
            &q.expected.intent.expected_bundle
        )
        .unwrap()
    );
    assert_eq!(report.mode, q.expected.selected_mode.unwrap());
    assert_eq!(
        (
            report.logical_entries,
            report.uploaded,
            report.preserved_local
        ),
        (2, 1, 6)
    );
    let mut malformed = value.clone();
    malformed["uploaded"] = (-1).into();
    assert!(completion_for(&q.expected, malformed).is_none());
    let mut forged = value;
    forged["bundle"] = json!({"app_id": "another.app"});
    assert!(completion_for(&q.expected, forged).is_none());
    assert!(completion_for(&q.expected, Value::Null).is_none());
}
