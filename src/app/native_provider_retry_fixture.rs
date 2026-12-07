//! Opt-in native error fixture. Included by desktop tests and its explicit QA example.
//! The backend is already shut down; only its app completion is delayed.
use super::*;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const OPT_IN: &str = "--native-provider-retry-fixture";
const DEADLINE: Duration = Duration::from_secs(180);
const JOIN_BOUND: Duration = Duration::from_secs(5);

#[derive(Default, serde::Serialize)]
struct Evidence {
    prepared: bool,
    stop_id: u64,
    ordinary_close_received: bool,
    release_after_close: bool,
    runtime_stop_received: bool,
    final_close_started: bool,
    deadline_fired: bool,
    failure_exit_requested: bool,
    unexpected_action: bool,
    event_loop_returned: bool,
    post_shutdown_joined: bool,
    endpoint_absent: bool,
    account_absent: bool,
    retry_messages: usize,
    snapshot_completions: usize,
    failure: bool,
    events: Vec<(&'static str, u128)>,
}

impl Evidence {
    fn lifecycle_passed(&self) -> bool {
        self.prepared
            && self.ordinary_close_received
            && self.release_after_close
            && self.runtime_stop_received
            && self.final_close_started
            && self.event_loop_returned
            && self.post_shutdown_joined
            && self.endpoint_absent
            && self.account_absent
            && !self.failure
            && !self.failure_exit_requested
            && !self.deadline_fired
            && !self.unexpected_action
    }
}

struct Fixture {
    app: State,
    held: Option<Task<Message>>,
    stop_id: u64,
    window: Option<iced::window::Id>,
    started: Instant,
    deadline: Instant,
    failure_exit_at: Option<Instant>,
    evidence: Arc<Mutex<Evidence>>,
}

#[derive(Debug, Clone)]
enum Event {
    App(Box<Message>),
    Opened(iced::window::Id),
    Tick,
    CloseWindow(Option<iced::window::Id>),
}

fn app_event(message: Message) -> Event {
    Event::App(Box::new(message))
}

fn receipt(fixture: &Fixture) -> std::sync::MutexGuard<'_, Evidence> {
    fixture
        .evidence
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn absent(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

fn fixture_account() -> String {
    account::public_key_hex(&peeroxide::KeyPair::from_seed([0x47; 32]))
}

fn record(fixture: &Fixture, event: &'static str) {
    let mut evidence = receipt(fixture);
    evidence
        .events
        .push((event, fixture.started.elapsed().as_millis()));
}

fn runtime_stop_id(message: &Message) -> Option<u64> {
    match message {
        Message::RuntimeStopped(id) => Some(*id),
        #[cfg(unix)]
        Message::RuntimeStoppedWithRemovalProof { id, .. } => Some(*id),
        _ => None,
    }
}

fn allowed(message: &Message) -> bool {
    if runtime_stop_id(message).is_some() {
        return true;
    }
    #[cfg(feature = "legacy-client-regressions")]
    if matches!(message, Message::WorkspaceFocused(_)) {
        return true;
    }
    matches!(
        message,
        Message::RetryRuntime
            | Message::Poll
            | Message::PeerPoll
            | Message::SnapshotLoaded { .. }
            | Message::WindowCloseRequested(_)
            | Message::Resized(_)
            | Message::MoveFocus(_)
            | Message::PageConfirmation(_)
            | Message::ScrollDashboardStatus(_)
            | Message::DashboardStatusContentResized(_)
            | Message::DashboardStatusViewportResized(_)
            | Message::DashboardStatusScrolled(_)
            | Message::SystemAppearance(_)
            | Message::AnimationTick
            | Message::NavigationHovered(_)
            | Message::Escape
            | Message::CapturedEscape
    )
}

fn force_close(fixture: &mut Fixture) -> Task<Event> {
    // A failed fixture must not hang on a marker whose rejected Task was never
    // dispatched. This failure-only exit never qualifies ordinary closure.
    fixture
        .failure_exit_at
        .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
    if fixture.app.closing_window.is_some() {
        return Task::none();
    }
    if let Some(window) = fixture.window {
        forward(fixture, Message::WindowCloseRequested(window))
    } else {
        iced::window::latest().map(Event::CloseWindow)
    }
}

fn forward(fixture: &mut Fixture, message: Message) -> Task<Event> {
    let close = matches!(message, Message::WindowCloseRequested(_));
    let retry = matches!(message, Message::RetryRuntime);
    if retry {
        let mut evidence = receipt(fixture);
        evidence.retry_messages += 1;
    }
    if let Some(id) = runtime_stop_id(&message) {
        let valid =
            id == fixture.stop_id && fixture.held.is_none() && fixture.app.closing_window.is_some();
        if !valid {
            receipt(fixture).failure = true;
            record(fixture, "unexpected-runtime-completion");
            return force_close(fixture);
        }
        receipt(fixture).runtime_stop_received = true;
        record(fixture, "actual-runtime-stopped");
    }
    if matches!(message, Message::SnapshotLoaded { .. }) {
        receipt(fixture).snapshot_completions += 1;
    }
    let task = update_with_status_scroll(&mut fixture.app, message);
    let replacement = fixture.app.service_startup.is_some()
        || fixture.app.swarm_startup.is_some()
        || fixture.app.account_operation.is_some();
    if replacement || (retry && task.units() != 0) {
        receipt(fixture).failure = true;
        record(fixture, "unexpected-work");
        // Never execute unadmitted account/network work from a failed fixture.
        drop(task);
        if close {
            receipt(fixture).failure_exit_requested = true;
            record(fixture, "failure-only-exit-unpolled-owner");
            return iced::exit();
        }
        return force_close(fixture);
    }
    if close && fixture.held.is_some() {
        let guarded = fixture.app.closing_window.is_some()
            && fixture.app.runtime_stops.contains(&fixture.stop_id)
            && !fixture.app.final_close_started;
        if !guarded {
            receipt(fixture).failure = true;
            record(fixture, "close-barrier-missing");
            return task.map(app_event);
        }
        record(fixture, "production-close-latched-before-release");
        receipt(fixture).release_after_close = true;
        let held = fixture.held.take().expect("checked owned cleanup task");
        record(fixture, "release-owned-cleanup-task");
        return Task::batch([task, held]).map(app_event);
    }
    if fixture.app.final_close_started {
        let settled = fixture.app.runtime_stops.is_empty()
            && fixture.app.snapshot_request.is_none()
            && fixture.held.is_none();
        let mut evidence = receipt(fixture);
        evidence.final_close_started = settled;
        evidence.failure |= !settled;
    }
    task.map(app_event)
}

fn update_fixture(fixture: &mut Fixture, event: Event) -> Task<Event> {
    match event {
        Event::Opened(window) => {
            if fixture.window.is_some_and(|existing| existing != window) {
                receipt(fixture).failure = true;
                return force_close(fixture);
            }
            fixture.window = Some(window);
            record(fixture, "native-window-opened");
            Task::none()
        }
        Event::Tick => {
            if fixture
                .failure_exit_at
                .is_some_and(|until| Instant::now() >= until)
            {
                receipt(fixture).failure_exit_requested = true;
                receipt(fixture).failure = true;
                record(fixture, "failure-only-event-loop-exit");
                return iced::exit();
            }
            let first_deadline =
                Instant::now() >= fixture.deadline && !receipt(fixture).deadline_fired;
            if first_deadline {
                {
                    let mut evidence = receipt(fixture);
                    evidence.deadline_fired = true;
                    evidence.failure = true;
                }
                record(fixture, "deadline-failure");
                force_close(fixture)
            } else {
                Task::none()
            }
        }
        Event::CloseWindow(Some(window)) => {
            if fixture.window.is_some_and(|existing| existing != window) {
                receipt(fixture).failure = true;
                record(fixture, "conflicting-window-query");
                return force_close(fixture);
            }
            fixture.window = Some(window);
            forward(fixture, Message::WindowCloseRequested(window))
        }
        Event::CloseWindow(None) => {
            receipt(fixture).failure = true;
            record(fixture, "no-window-for-failure-close");
            iced::exit()
        }
        Event::App(message) => {
            let message = *message;
            if !allowed(&message) {
                {
                    let mut evidence = receipt(fixture);
                    evidence.unexpected_action = true;
                    evidence.failure = true;
                }
                record(fixture, "rejected-unadmitted-action");
                return force_close(fixture);
            }
            if let Message::WindowCloseRequested(window) = &message {
                if fixture.window.is_some_and(|existing| existing != *window) {
                    receipt(fixture).failure = true;
                    record(fixture, "conflicting-close-window");
                    return force_close(fixture);
                }
                fixture.window = Some(*window);
                let mut evidence = receipt(fixture);
                evidence.ordinary_close_received =
                    !evidence.deadline_fired && !evidence.unexpected_action;
            }
            forward(fixture, message)
        }
    }
}

fn view_fixture(fixture: &Fixture) -> Element<'_, Event> {
    view(&fixture.app).map(app_event)
}

fn subscription_fixture(fixture: &Fixture) -> Subscription<Event> {
    Subscription::batch([
        subscription(&fixture.app).map(app_event),
        iced::window::open_events().map(Event::Opened),
        iced::time::every(Duration::from_secs(1)).map(|_| Event::Tick),
    ])
}

async fn prepare(
    root: &Path,
    runtime: service::ServiceRuntime,
    evidence: Arc<Mutex<Evidence>>,
) -> Result<Fixture, String> {
    tokio::time::timeout(JOIN_BOUND, runtime.clone().shutdown())
        .await
        .map_err(|_| "fixture initial shutdown did not join within five seconds")?;
    if !runtime.is_ipc_finished() || !absent(&root.join("endpoint.json")) {
        return Err("fixture initial shutdown did not settle IPC and endpoint".into());
    }
    let mut state = empty_fixture_state::empty_state();
    state.screen = Screen::Dashboard;
    state.public_key = fixture_account();
    state.data_root = root.join("data");
    state.base_path = root.join("provider");
    state.service_runtime = Some(runtime);
    state.snapshot.local_public_key = state.public_key.clone();
    state.snapshot_loaded = true;
    // Do not inherit the unit fixture's synthetic snapshot/Join owners.
    let held = update(&mut state, Message::RetryRuntime);
    if held.units() != 1
        || state.runtime_stops.len() != 1
        || state.service_runtime.is_some()
        || state.ipc_port.is_some()
        || state.service_startup.is_some()
        || state.swarm_startup.is_some()
        || state.snapshot_request.is_some()
        || state.feature_binding.is_some()
    {
        return Err("fixture did not retain exactly one app shutdown completion".into());
    }
    let stop_id = *state.runtime_stops.first().expect("checked one owner");
    let started = Instant::now();
    let fixture = Fixture {
        app: state,
        held: Some(held),
        stop_id,
        window: None,
        started,
        deadline: started + DEADLINE,
        failure_exit_at: None,
        evidence,
    };
    {
        let mut receipt = receipt(&fixture);
        receipt.prepared = true;
        receipt.stop_id = stop_id;
    }
    record(&fixture, "real-runtime-stopped-app-completion-held");
    Ok(fixture)
}

fn validate_isolation(root: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if !root.is_absolute()
        || root
            .canonicalize()
            .map_err(|_| "fixture root unavailable")?
            != root
        || !root
            .symlink_metadata()
            .map_err(|_| "fixture root unavailable")?
            .is_dir()
        || root
            .metadata()
            .map_err(|_| "fixture root unavailable")?
            .permissions()
            .mode()
            & 0o777
            != 0o700
    {
        return Err("fixture root must be a fresh absolute private directory".into());
    }
    let entries = std::fs::read_dir(root)
        .map_err(|_| "fixture root cannot be read")?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "fixture root cannot be read")?;
    if entries.len() != 3
        || entries.iter().any(|name| {
            !["config", "data", "cache"]
                .iter()
                .any(|expected| name.to_str() == Some(*expected))
        })
    {
        return Err("fixture root must contain only empty config/data/cache directories".into());
    }
    for (variable, name) in [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        let expected = root.join(name);
        if std::env::var_os(variable).map(PathBuf::from).as_ref() != Some(&expected)
            || expected
                .canonicalize()
                .map_err(|_| "fixture XDG directory missing")?
                != expected
            || !expected
                .symlink_metadata()
                .map_err(|_| "fixture XDG directory missing")?
                .is_dir()
            || std::fs::read_dir(&expected)
                .map_err(|_| "fixture XDG directory unreadable")?
                .next()
                .is_some()
        {
            return Err(
                "fixture XDG directories must be fresh, empty and explicitly isolated".into(),
            );
        }
    }
    let dirs = directories::BaseDirs::new().ok_or("desktop data directories unavailable")?;
    if dirs.config_dir() != root.join("config")
        || dirs.data_dir() != root.join("data")
        || dirs.cache_dir() != root.join("cache")
    {
        return Err("resolved desktop directories escaped the fixture".into());
    }
    Ok(())
}

fn opt_in(arguments: &[String]) -> Result<bool, String> {
    if !arguments.iter().any(|argument| argument == OPT_IN) {
        return Ok(false);
    }
    if arguments.len() != 1 || arguments[0] != OPT_IN {
        return Err("the native fixture accepts only its exact opt-in argument".into());
    }
    Ok(true)
}

pub(crate) fn run_if_requested() -> Result<(), String> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if !opt_in(&arguments)? {
        println!("Provider Retry native fixture not run: explicit opt-in required.");
        return Ok(());
    }
    let root = std::env::var_os("CENTERAL_NATIVE_PROVIDER_RETRY_ROOT")
        .map(PathBuf::from)
        .ok_or("missing fresh fixture root")?;
    validate_isolation(&root)?;
    let mut receipt_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("result.json"))
        .map_err(|_| "fixture receipt already exists or cannot be created")?;
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| "fixture executor could not start")?;
    let retained = executor.block_on(service::start_with_identity_at(
        root.join("provider"),
        None,
        Some(fixture_account()),
        root.join("endpoint.json"),
    ))?;
    let evidence = Arc::new(Mutex::new(Evidence::default()));
    // Regardless of event-loop/setup error, the retained real runtime is joined below.
    let outcome =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), String> {
            let fixture = executor.block_on(prepare(&root, retained.clone(), evidence.clone()))?;
            let state = Mutex::new(Some(fixture));
            iced::advanced::graphics::text::font_system()
                .write()
                .map_err(|_| "fixture font database lock failed")?
                .load_font(std::borrow::Cow::Borrowed(include_bytes!(
                    "../../assets/SpaceGrotesk.ttf"
                )));
            let production = crate::application();
            let settings = iced::Program::settings(&production);
            let window =
                iced::Program::window(&production).ok_or("production window settings missing")?;
            if window.exit_on_close_request || window.min_size != Some(Size::new(520.0, 480.0)) {
                return Err("production window close/minimum settings changed".into());
            }
            iced::application(
                move || {
                    (
                        state
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .take()
                            .expect("native fixture boots once"),
                        Task::none(),
                    )
                },
                update_fixture,
                view_fixture,
            )
            .settings(settings)
            .window(window)
            .title("Centeral")
            .theme(|fixture: &Fixture| theme(&fixture.app))
            .subscription(subscription_fixture)
            .run()
            .map_err(|_| "native event loop failed")?;
            evidence
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .event_loop_returned = true;
            Ok(())
        }));
    let joined =
        executor.block_on(async { tokio::time::timeout(JOIN_BOUND, retained.shutdown()).await });
    let mut receipt = evidence.lock().unwrap_or_else(|error| error.into_inner());
    receipt.post_shutdown_joined = joined.is_ok();
    receipt.endpoint_absent = absent(&root.join("endpoint.json"));
    receipt.account_absent = absent(&root.join("config/centeral/account.json"));
    receipt.failure |= !matches!(&outcome, Ok(Ok(()))) || !joined.is_ok();
    let record = serde_json::json!({
        "scope": "Native test fixture: already-stopped runtime, delayed app completion; not backend-drain or normal-flow acceptance",
        "deadline_seconds": DEADLINE.as_secs(), "evidence": &*receipt, "lifecycle_passed": receipt.lifecycle_passed(),
        "native_input_qualified": false,
        "input_scope": "Disabled Retry input qualification requires the separately retained native operator actions/captures; no application message is proof of a disabled pointer action.",
    });
    serde_json::to_writer_pretty(&mut receipt_file, &record)
        .map_err(|_| "cannot write native fixture receipt")?;
    receipt_file
        .write_all(b"\n")
        .map_err(|_| "cannot finish native fixture receipt")?;
    receipt_file
        .sync_all()
        .map_err(|_| "cannot sync native fixture receipt")?;
    if receipt.lifecycle_passed() {
        Ok(())
    } else {
        Err("native Provider Retry fixture did not qualify; retained result.json".into())
    }
}

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn native_retry_fixture_requires_exact_explicit_opt_in() {
        // Exercise the actual default entry guard without reading fixture/XDG state
        // or starting a window. Libtest rejects unknown flags before running cases.
        assert!(!std::env::args().any(|arg| arg == OPT_IN));
        assert!(run_if_requested().is_ok());
        assert!(!opt_in(&[]).unwrap());
        assert!(!opt_in(&["--test-threads=1".into()]).unwrap());
        assert!(opt_in(&[OPT_IN.into()]).unwrap());
        assert!(opt_in(&[OPT_IN.into(), "--nocapture".into()]).is_err());
        assert!(opt_in(&[OPT_IN.into(), OPT_IN.into()]).is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_retry_fixture_releases_real_completion_only_after_close() {
        let root = tempfile::tempdir().unwrap();
        let runtime = service::start_with_identity_at(
            root.path().join("provider"),
            None,
            Some(fixture_account()),
            root.path().join("endpoint.json"),
        )
        .await
        .unwrap();
        for case in 0..5 {
            let shared = Arc::new(Mutex::new(Evidence::default()));
            let mut fixture = prepare(root.path(), runtime.clone(), shared.clone())
                .await
                .unwrap();
            assert_eq!(fixture.app.public_key, fixture_account());
            assert!(runtime.is_ipc_finished());
            assert!(fixture.app.snapshot_request.is_none());
            let window = iced::window::Id::unique();
            drop(update_fixture(&mut fixture, Event::Opened(window)));
            assert_eq!(
                update_fixture(&mut fixture, app_event(Message::RetryRuntime)).units(),
                0
            );
            assert!(fixture.held.is_some());
            assert_eq!(fixture.app.runtime_stops.len(), 1);
            assert!(!fixture.app.final_close_started);
            let task = match case {
                0 => update_fixture(
                    &mut fixture,
                    app_event(Message::WindowCloseRequested(window)),
                ),
                1 => {
                    fixture.deadline = Instant::now() - Duration::from_secs(1);
                    update_fixture(&mut fixture, Event::Tick)
                }
                2 => update_fixture(&mut fixture, app_event(Message::Logout)),
                3 => update_fixture(
                    &mut fixture,
                    app_event(Message::WindowCloseRequested(iced::window::Id::unique())),
                ),
                4 => {
                    // No startup future is executed: a rejected owner's marker
                    // cannot trap failed-fixture closure indefinitely.
                    fixture.app.service_startup = Some(ServiceStartup {
                        id: 999,
                        peer_enabled: false,
                    });
                    fixture.deadline = Instant::now() - Duration::from_secs(1);
                    update_fixture(&mut fixture, Event::Tick)
                }
                _ => unreachable!(),
            };
            assert_eq!(
                fixture.window,
                Some(window),
                "observed native identity cannot be replaced"
            );
            assert!(
                !fixture.app.logging_out,
                "rejected Logout cannot execute credential removal"
            );
            let mut actions = iced_runtime::task::into_stream(task).unwrap();
            let mut actual_stop = None;
            let mut exited = false;
            while let Some(action) = tokio::time::timeout(JOIN_BOUND, actions.next())
                .await
                .unwrap()
            {
                match action {
                    iced_runtime::Action::Output(Event::App(message)) => {
                        let id = runtime_stop_id(&message)
                            .expect("only the retained runtime completion is expected");
                        #[cfg(unix)]
                        assert!(matches!(
                            &*message,
                            Message::RuntimeStoppedWithRemovalProof { result: Ok(_), .. }
                        ));
                        // Dispatch the original joined proof; reconstructing the
                        // older ID-only event would discard actual closure evidence.
                        assert!(actual_stop.replace((id, *message)).is_none());
                    }
                    iced_runtime::Action::Widget(_) => {}
                    iced_runtime::Action::Exit => exited = true,
                    _ => panic!("unexpected fixture effect before real shutdown completion"),
                }
            }
            if case == 4 {
                assert!(exited && actual_stop.is_none());
                {
                    let evidence = receipt(&fixture);
                    assert!(evidence.failure_exit_requested && evidence.failure);
                }
                assert!(!receipt(&fixture).lifecycle_passed());
                continue;
            }
            assert!(!exited);
            let (actual_stop, completion) =
                actual_stop.expect("the retained production Task must finish");
            assert_eq!(actual_stop, fixture.stop_id);
            assert!(fixture.held.is_none());
            assert_eq!(fixture.app.closing_window, Some(window));
            assert!(receipt(&fixture).release_after_close);
            assert!(!fixture.app.final_close_started);
            let close = update_fixture(&mut fixture, app_event(completion));
            let mut close_actions = iced_runtime::task::into_stream(close).unwrap();
            let mut closed = Vec::new();
            while let Some(action) = tokio::time::timeout(JOIN_BOUND, close_actions.next())
                .await
                .unwrap()
            {
                match action {
                    iced_runtime::Action::Window(iced_runtime::window::Action::Close(id)) => {
                        closed.push(id)
                    }
                    iced_runtime::Action::Widget(_) => {}
                    _ => panic!("normal close must not execute a replacement or credential action"),
                }
            }
            assert_eq!(closed, [window]);
            assert!(fixture.app.runtime_stops.is_empty() && fixture.app.service_startup.is_none());
            {
                let evidence = receipt(&fixture);
                assert!(evidence.runtime_stop_received && evidence.final_close_started);
            }
            assert_eq!(receipt(&fixture).ordinary_close_received, case == 0);
            assert_eq!(receipt(&fixture).failure, case != 0);
            // Event-loop/native input evidence has not occurred in this unit test.
            assert!(!receipt(&fixture).lifecycle_passed());
        }
        tokio::time::timeout(JOIN_BOUND, runtime.shutdown())
            .await
            .unwrap();
        assert!(absent(&root.path().join("endpoint.json")));
    }
}
