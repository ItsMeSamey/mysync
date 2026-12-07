//! Pure owner/reducer regressions; no Provider, filesystem or network is started.
use super::*;

fn runtime() -> Runtime {
    let mut state = State::default();
    state.set_context(Some(Context {
        account_id: "a".repeat(64),
        generation: 1,
        endpoint: centeral_sdk::Endpoint {
            port: 1,
            token: "unused-owned-test-token".into(),
        },
        config_dir: std::path::PathBuf::from("/unused/managed-busy-test"),
    }));
    Runtime::fixture_state(state)
}

fn busy_roots() -> KnownNativeRoots {
    KnownNativeRoots::Unavailable("Native folder work is still finishing".into())
}

fn refresh_completion(runtime: &mut Runtime) -> Completion {
    let ticket = runtime.state.admit(Action::Refresh).unwrap();
    Completion {
        peer: None,
        snapshot: Ok(Snapshot {
            local_reports: Vec::new(),
            account_id: ticket.context.account_id.clone(),
            attachments: Vec::new(),
            requests: Vec::new(),
            pending_approvals: Vec::new(),
        }),
        ticket,
        operation: Ok("Refreshed application folders".into()),
    }
}

#[test]
fn bootstrap_wait_is_not_a_persistent_inventory_error() {
    let mut runtime = runtime();
    let waiting = update(&mut runtime, Message::Tick, false, busy_roots());
    assert_eq!(waiting.units(), 0);
    assert!(state(&runtime).pending().is_none());
    assert!(!state(&runtime).loaded());
    assert!(state(&runtime).error().is_none());

    // The existing shell's after_native hook admits refresh once the native owner
    // closes. Deliver that ordinary result through the same production update path.
    let completed = refresh_completion(&mut runtime);
    let task = update(
        &mut runtime,
        Message::Finished(Box::new(completed)),
        true,
        KnownNativeRoots::Available(Vec::new()),
    );
    assert_eq!(task.units(), 0);
    assert!(state(&runtime).loaded());
    assert!(state(&runtime).attachments().is_empty());
    assert!(state(&runtime).error().is_none());
    assert!(is_quiescent(&runtime));
}

#[test]
fn owned_completion_is_consumed_while_native_work_finishes() {
    let mut runtime = runtime();
    let completed = refresh_completion(&mut runtime);
    let task = update(
        &mut runtime,
        Message::Finished(Box::new(completed)),
        false,
        busy_roots(),
    );
    assert_eq!(task.units(), 0);
    assert!(is_quiescent(&runtime));
    assert!(state(&runtime).loaded());
    assert!(state(&runtime).error().is_none());
}

#[test]
fn real_inventory_and_operation_failures_remain_visible() {
    let mut runtime = runtime();
    let completed = refresh_completion(&mut runtime);
    let task = update(
        &mut runtime,
        Message::Finished(Box::new(completed)),
        true,
        KnownNativeRoots::Unavailable("Owned inventory read failed".into()),
    );
    assert_eq!(task.units(), 0);
    assert!(is_quiescent(&runtime));
    assert_eq!(
        state(&runtime).error(),
        Some("Native folder ownership could not be read: Owned inventory read failed")
    );

    runtime
        .state
        .report_error("Owned prior operation failure".into());
    let task = update(&mut runtime, Message::Tick, false, busy_roots());
    assert_eq!(task.units(), 0);
    assert_eq!(
        state(&runtime).error(),
        Some("Owned prior operation failure")
    );
    let completed = refresh_completion(&mut runtime);
    let task = update(
        &mut runtime,
        Message::Finished(Box::new(completed)),
        false,
        busy_roots(),
    );
    assert_eq!(task.units(), 0);
    assert_eq!(
        state(&runtime).error(),
        Some("Owned prior operation failure")
    );
    assert!(is_quiescent(&runtime));
}

#[test]
fn peer_cancellation_signals_original_observer_without_joining_or_gating_data() {
    for trigger in 0..3 {
        let mut model =
            crate::app::features::managed_files_view::local_report_render_fixture("completed");
        let row = model.attachments()[0].clone();
        assert!(model.peer_control(&PeerAction::Toggle(Box::new(row.clone()))));
        let ticket = model
            .admit(Action::Peer(model.peer_inventory(&row).unwrap()))
            .unwrap();
        let mut runtime = Runtime::fixture_state(model);
        // This models only the retained channel/ticket. No query worker is fabricated.
        let (sender, receiver) = tokio::sync::watch::channel(false);
        runtime.peer_cancel = Some((ticket.clone(), sender));
        match trigger {
            0 => hide_peer(&mut runtime),
            1 => {
                assert_eq!(set_context(&mut runtime, None).units(), 0);
            }
            _ => {
                let task = update(
                    &mut runtime,
                    Message::Run(Box::new(Action::Stop(row.clone()))),
                    true,
                    KnownNativeRoots::Available(vec![]),
                );
                assert_eq!(task.units(), 1, "ordinary data dispatch remains reachable");
                assert!(
                    matches!(&state(&runtime).pending().unwrap().action, Action::Stop(current) if current == &row)
                );
            }
        }
        assert!(
            *receiver.borrow(),
            "original observer receives cancellation"
        );
        assert_eq!(state(&runtime).peer_pending(), Some(&ticket));
        assert!(
            !is_quiescent(&runtime),
            "sending cancellation is not observer completion"
        );
        let data_pending = state(&runtime).pending().cloned();
        let done = Completion {
            peer: Some(PeerResult::Cancelled),
            ticket: ticket.clone(),
            operation: Ok("Observation canceled".into()),
            snapshot: Err("No registry refresh for observation".into()),
        };
        let mut stale = done.clone();
        stale.ticket.serial += 1;
        assert_eq!(
            update(
                &mut runtime,
                Message::Finished(Box::new(stale)),
                false,
                busy_roots()
            )
            .units(),
            0
        );
        assert_eq!(state(&runtime).peer_pending(), Some(&ticket));
        assert!(runtime.peer_cancel.is_some());
        assert_eq!(
            update(
                &mut runtime,
                Message::Finished(Box::new(done)),
                false,
                busy_roots()
            )
            .units(),
            0
        );
        assert!(state(&runtime).peer_pending().is_none() && runtime.peer_cancel.is_none());
        assert_eq!(state(&runtime).pending(), data_pending.as_ref());
        assert!(shutdown_error(&runtime).is_none());
        if data_pending.is_some() {
            // Only an unexecuted ready dispatch-failure Task exists in this pure
            // fixture. A peer result must not invent its data completion.
            assert!(!data_is_quiescent(&runtime) && !is_quiescent(&runtime));
        } else {
            assert!(data_is_quiescent(&runtime) && is_quiescent(&runtime));
        }
    }
}
