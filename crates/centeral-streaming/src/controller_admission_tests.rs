use super::*;

fn controller_fixture(
    hosting: bool,
    admitted: bool,
) -> (
    Arc<WorkspaceController>,
    mpsc::Receiver<Command>,
    watch::Receiver<u64>,
) {
    let shared = Arc::new(Shared {
        snapshot: Mutex::new(WorkspaceSnapshot {
            peers: Vec::new(),
            incoming: Vec::new(),
            capture_sources: Vec::new(),
            capabilities: Capabilities::default(),
            session: Some(SessionSnapshot {
                id: "session".into(),
                generation: 7,
                remote_account: "b".repeat(64),
                peer_name: "Test desktop".into(),
                hosting,
                route: SelectedRoute::Direct,
                status: "live".into(),
                source_name: None,
                width: 1280,
                height: 720,
                fps: 30,
                control_permitted: true,
                control_granted: true,
                control_active: true,
                control_ready: true,
                committed_text: false,
                key_repeat: true,
            }),
            phase: "live".into(),
            error: None,
            release_report: None,
            metrics: crate::backend::MediaMetrics::default(),
            route_report: None,
        }),
        frames: Mutex::new(FrameQueue::default()),
        input_admitted: AtomicBool::new(admitted),
        admitted_pause_epoch: AtomicU64::new(0),
        control_requested: AtomicBool::new(admitted),
        session_epoch: AtomicU64::new(7),
        closing: AtomicBool::new(false),
    });
    let (commands, commands_rx) = mpsc::channel(COMMAND_CAPACITY);
    let (pause, pause_rx) = watch::channel(0);
    (
        Arc::new(WorkspaceController {
            shared,
            commands,
            pause,
            pause_epoch: AtomicU64::new(0),
        }),
        commands_rx,
        pause_rx,
    )
}

fn raw_active(controller: &WorkspaceController) -> bool {
    controller
        .shared
        .snapshot
        .lock()
        .unwrap()
        .session
        .as_ref()
        .unwrap()
        .control_active
}

fn visible_active(controller: &WorkspaceController) -> bool {
    controller.snapshot().session.unwrap().control_active
}

#[test]
fn viewer_pause_is_visible_before_actor_updates_and_resume_waits_for_admission() {
    let (controller, mut commands, pause) = controller_fixture(false, true);
    assert!(visible_active(&controller));

    controller.pause_control().unwrap();
    assert_eq!(*pause.borrow(), 1);
    assert!(raw_active(&controller), "the actor has not run");
    assert!(!visible_active(&controller));

    // The actor may have computed admission before pause and publish it later.
    // Local pause intent still prevents the public status from reopening.
    controller
        .shared
        .input_admitted
        .store(true, Ordering::Release);
    assert!(!controller.shared.control_requested.load(Ordering::Acquire));
    assert!(!visible_active(&controller));
    // A Resume already in progress can also publish its old requested state.
    // Neither old publication acknowledges the new pause epoch.
    controller
        .shared
        .control_requested
        .store(true, Ordering::Release);
    assert!(!visible_active(&controller));
    controller
        .shared
        .input_admitted
        .store(false, Ordering::Release);
    controller
        .shared
        .control_requested
        .store(false, Ordering::Release);

    controller.resume_control().unwrap();
    assert!(matches!(
        commands.try_recv().unwrap(),
        Command::Resume {
            epoch: 1,
            session_epoch: 7
        }
    ));
    assert!(!visible_active(&controller), "queued Resume is not an ACK");

    // Supply the actor's post-ACK admission state. This tests the public snapshot,
    // not transport acknowledgement processing or remote input consumption.
    controller
        .shared
        .admitted_pause_epoch
        .store(1, Ordering::Release);
    controller
        .shared
        .control_requested
        .store(true, Ordering::Release);
    controller
        .shared
        .input_admitted
        .store(true, Ordering::Release);
    assert!(visible_active(&controller));
}

#[test]
fn host_control_status_does_not_depend_on_local_viewer_input_admission() {
    let (controller, _commands, _pause) = controller_fixture(true, false);
    assert!(!controller.shared.input_admitted.load(Ordering::Acquire));
    assert!(raw_active(&controller));
    assert!(visible_active(&controller));
}

#[tokio::test]
async fn workspace_shutdown_immediately_hides_stale_viewer_control_status() {
    let (controller, _commands, _pause) = controller_fixture(false, true);
    let (shutdown, _shutdown_rx) = watch::channel(0);
    let (_result_tx, results) = watch::channel(ShutdownAttempt {
        attempt: 1,
        report: Some(ShutdownReport {
            joined: true,
            ..Default::default()
        }),
    });
    let mut owner = WorkspaceOwner {
        controller: controller.clone(),
        shutdown,
        shutdown_attempt: 0,
        results,
        worker: None,
        closed_report: None,
        last_report: None,
        worker_failure: None,
    };
    assert!(visible_active(&controller));

    assert!(owner.shutdown().await.unwrap().joined);
    assert!(controller.shared.closing.load(Ordering::Acquire));
    assert!(!controller.shared.input_admitted.load(Ordering::Acquire));
    assert!(raw_active(&controller), "no actor rewrote the snapshot");
    assert!(!visible_active(&controller));
    // Closing must also win over an admission computation published late.
    assert!(controller.shared.control_requested.load(Ordering::Acquire));
    controller
        .shared
        .input_admitted
        .store(true, Ordering::Release);
    assert!(!visible_active(&controller));
    assert!(controller.resume_control().is_err());
}
