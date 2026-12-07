//! Map a font-free window before discovering the complete system font database.
use crate::ui;
use iced::widget::{Space, container, row};
use iced::{Border, Color, Element, Subscription, Task, Theme};
use std::borrow::Cow;
use std::thread::{self, JoinHandle};

const FONT: &[u8] = include_bytes!("../../centeral/assets/SpaceGrotesk.ttf");

pub struct State {
    app: ui::State,
    phase: Phase,
    deferred_boot: Option<Task<ui::Message>>,
    worker: Option<JoinHandle<()>>,
    loading_width: Option<f32>,
}

enum Phase {
    Loading,
    Ready,
    Failed(String),
    Closing,
}

#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "App is the steady-state payload; boxing it would allocate for every UI message."
)]
pub enum Message {
    App(ui::Message),
    FontsLoaded(Result<(), String>),
    Close(iced::window::Id),
    CloseButton,
    Resized(f32),
}

pub fn boot() -> (State, Task<Message>) {
    let (app, deferred_boot) = ui::boot();
    let (sender, receiver) = futures::channel::oneshot::channel();
    let worker = thread::Builder::new()
        .name("centeralsync-fonts".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(|| {
                // Preserve complete system discovery, then register the same
                // bundled font in the same process-global FontSystem.
                let mut fonts = iced::advanced::graphics::text::font_system()
                    .write()
                    .map_err(|_| "The font database lock was poisoned".to_owned())?;
                fonts.load_font(Cow::Borrowed(FONT));
                Ok(())
            })
            .unwrap_or_else(|_| Err("Font initialization panicked".into()));
            let _ = sender.send(result);
        });

    let (phase, worker, task) = match worker {
        Ok(worker) => (
            Phase::Loading,
            Some(worker),
            Task::perform(
                async move {
                    receiver
                        .await
                        .unwrap_or_else(|_| Err("The font loader stopped before completion".into()))
                },
                Message::FontsLoaded,
            ),
        ),
        Err(error) => (
            Phase::Failed(format!("Unable to start the font loader: {error}")),
            None,
            Task::none(),
        ),
    };
    let deferred_boot = matches!(phase, Phase::Loading).then_some(deferred_boot);

    (
        State {
            app,
            phase,
            deferred_boot,
            worker,
            loading_width: None,
        },
        task,
    )
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::App(ui::Message::SystemAppearance(appearance))
            if matches!(state.phase, Phase::Loading | Phase::Failed(_)) =>
        {
            // Appearance is read-only; provider events, periodic sync and boot
            // remain deferred while this follows the desktop theme.
            ui::update(&mut state.app, ui::Message::SystemAppearance(appearance)).map(Message::App)
        }
        Message::App(message) if matches!(state.phase, Phase::Ready) => {
            let task = ui::update(&mut state.app, message).map(Message::App);
            if let Some(window) = ui::take_completed_sharing_close(&mut state.app)
                .or_else(|| ui::take_completed_pending_close(&mut state.app))
                .or_else(|| ui::take_completed_direction_close(&mut state.app))
            {
                ui::retire_native_execution(&mut state.app);
                state.phase = Phase::Closing;
                return Task::batch([task, iced::window::close(window)]);
            }
            task
        }
        Message::FontsLoaded(result) if matches!(state.phase, Phase::Loading) => {
            // The result is sent after font work releases the write lock.
            // Never join this reader from the close path.
            let joined = state.worker.take().map_or(Ok(()), |worker| {
                worker
                    .join()
                    .map_err(|_| "The font loader stopped unexpectedly".to_owned())
            });
            match result.and(joined) {
                Ok(()) => {
                    // Update stored responsive width before the first Ready
                    // view; defer its focus action until fonts are available.
                    let resize = state.loading_width.take().map_or_else(Task::none, |width| {
                        ui::update(&mut state.app, ui::Message::Resized(width))
                    });
                    state.phase = Phase::Ready;
                    Task::batch([
                        resize,
                        state.deferred_boot.take().unwrap_or_else(Task::none),
                    ])
                    .map(Message::App)
                }
                Err(error) => {
                    state.phase = Phase::Failed(error);
                    state.deferred_boot = None;
                    Task::none()
                }
            }
        }
        Message::Resized(width) if matches!(state.phase, Phase::Ready) => {
            // A resize from the loading subscription may already be queued.
            ui::update(&mut state.app, ui::Message::Resized(width)).map(Message::App)
        }
        Message::Resized(width) if matches!(state.phase, Phase::Loading) => {
            state.loading_width = Some(width);
            Task::none()
        }
        Message::CloseButton if matches!(state.phase, Phase::Failed(_)) => {
            iced::window::latest().and_then(|window| Task::done(Message::Close(window)))
        }
        Message::Close(window) => {
            if matches!(state.phase, Phase::Ready)
                && (ui::defer_sharing_close(&mut state.app, window)
                    || ui::defer_pending_close(&mut state.app, window)
                    || ui::defer_direction_close(&mut state.app, window))
            {
                return Task::none();
            }
            ui::retire_native_execution(&mut state.app);
            state.phase = Phase::Closing;
            state.deferred_boot = None;
            // Preserve immediate close except for an admitted sharing mutation.
            // That operation settles through Ready before close. A pending std thread must not hold
            // executor teardown as a spawn_blocking task would.
            iced::window::close(window)
        }
        _ => Task::none(),
    }
}

pub fn title(state: &State) -> String {
    let name = centeralsync_core::APP_DISPLAY_NAME;
    match &state.phase {
        Phase::Loading => format!("{name} - Starting"),
        Phase::Ready => name.into(),
        Phase::Failed(error) => format!("{name} - {error}; close to exit"),
        Phase::Closing => format!("{name} - Closing"),
    }
}

pub fn theme(state: &State) -> Theme {
    ui::theme(&state.app)
}

pub fn view(state: &State) -> Element<'_, Message> {
    if matches!(state.phase, Phase::Ready) {
        return ui::view(&state.app).map(Message::App);
    }
    if matches!(state.phase, Phase::Failed(_)) {
        return failure_view(theme(state).palette().text);
    }

    // No text, icon fonts, editors or tooltips: their first layout would
    // wait for the font initializer. The native title carries the status.
    let color = theme(state).palette().text;
    let dot = |size| {
        container(Space::new())
            .width(size)
            .height(size)
            .style(move |_| container::Style {
                background: Some(color.into()),
                border: Border {
                    radius: 99.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
    };
    let mark = container(
        row![dot(12.8), Space::new().width(7.68), dot(18.56)].align_y(iced::Alignment::Center),
    )
    .center_x(64)
    .center_y(64)
    .style(move |_| container::Style {
        border: Border {
            radius: 17.28.into(),
            width: 1.0,
            color,
        },
        ..Default::default()
    });
    smallthingz_sync_choice_review::startup_surface::waiting(mark.into())
}

pub fn subscription(state: &State) -> Subscription<Message> {
    let close = iced::window::close_requests().map(Message::Close);
    if matches!(state.phase, Phase::Ready) {
        return Subscription::batch([close, ui::subscription(&state.app).map(Message::App)]);
    }
    Subscription::batch([
        close,
        iced::window::resize_events().map(|(_, size)| Message::Resized(size.width)),
        Subscription::run(ui::system_preference_stream).map(Message::App),
        iced::event::listen_with(|event, status, window| match event {
            iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                modifiers,
                ..
            }) if status == iced::event::Status::Ignored && modifiers.is_empty() => {
                Some(Message::Close(window))
            }
            _ => None,
        }),
    ])
}

fn failure_view(color: Color) -> Element<'static, Message> {
    ui::keyboard::navigation(
        None,
        smallthingz_sync_choice_review::startup_surface::failed(color, Message::CloseButton, |msg, child| {
            ui::keyboard::keyboard_control("sync-startup-close", Some(msg), child)
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use iced_runtime::{Action, task, window};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    fn pending() -> (State, Arc<AtomicUsize>) {
        let (app, real_boot) = ui::boot();
        drop(real_boot);
        let started = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&started);
        let deferred_boot = Task::perform(
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                ui::Message::Tick
            },
            |message| message,
        );
        (
            State {
                app,
                phase: Phase::Loading,
                deferred_boot: Some(deferred_boot),
                worker: None,
                loading_width: None,
            },
            started,
        )
    }

    #[derive(Default)]
    struct Collected {
        actions: Vec<Action<Message>>,
        widgets: usize,
    }

    impl Collected {
        fn is_empty(&self) -> bool {
            self.actions.is_empty() && self.widgets == 0
        }
    }

    async fn actions(task: Task<Message>) -> Collected {
        let Some(mut stream) = task::into_stream(task) else {
            return Collected::default();
        };
        // Task::perform yields before output. Drive the real task stream,
        // while inspecting all OS-facing actions instead of executing them.
        tokio::time::timeout(std::time::Duration::from_secs(1), async move {
            let mut collected = Collected::default();
            while let Some(action) = stream.next().await {
                if let Action::Widget(operation) = action {
                    collected.widgets += 1;
                    // The operation owns the task sender. Release this
                    // synthetic action now so collection cannot wait on itself.
                    drop(operation);
                } else {
                    collected.actions.push(action);
                }
            }
            collected
        })
        .await
        .expect("in-memory test actions must finish")
    }

    fn assert_close(collected: &Collected, expected: iced::window::Id) {
        assert_eq!(collected.widgets, 0);
        assert!(
            matches!(collected.actions.as_slice(), [Action::Window(window::Action::Close(id))] if *id == expected)
        );
    }

    #[tokio::test]
    async fn loading_close_leaves_pending_reader_and_never_starts_sync() {
        let (mut state, started) = pending();
        let (release, wait) = mpsc::channel::<()>();
        let (reader_started, reader_running) = mpsc::channel();
        let (reader_finished, reader_done) = mpsc::channel();
        state.worker = Some(thread::spawn(move || {
            let _ = reader_started.send(());
            let _ = wait.recv();
            let _ = reader_finished.send(());
        }));
        let deadline = std::time::Duration::from_secs(5);
        let reader_ready = reader_running.recv_timeout(deadline);
        if reader_ready.is_err() {
            drop(release);
            let joined = state.worker.take().unwrap().join();
            reader_ready.expect("synthetic reader must start within the test bound");
            joined.unwrap();
            return;
        }
        let window = iced::window::Id::unique();
        let (entered, entering) = mpsc::channel();
        let (returned, returning) = mpsc::channel();
        let close_worker = thread::spawn(move || {
            let _ = entered.send(());
            let task = update(&mut state, Message::Close(window));
            let reader_pending = state
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.is_finished());
            let _ = returned.send(());
            (state, task, reader_pending)
        });
        let entered = entering.recv_timeout(deadline);
        let returned = if entered.is_ok() {
            returning.recv_timeout(deadline)
        } else {
            Err(mpsc::RecvTimeoutError::Timeout)
        };
        // Always unblock and join before assertions. If update regresses into
        // a synchronous join, this deadline releases the reader and fails the
        // test normally instead of hanging the runner.
        let released = release.send(());
        let joined = close_worker.join();
        let reader_finished = reader_done.recv_timeout(deadline);
        let (mut state, close, reader_pending) = joined.expect("close test thread panicked");
        let reader_joined = state.worker.take().map(JoinHandle::join);
        entered.expect("close test thread must enter within the test bound");
        returned.expect("close must return while the reader is still pending");
        reader_finished.expect("synthetic reader must finish after release");
        released.unwrap();
        if let Some(joined) = reader_joined {
            joined.unwrap();
        }
        assert!(reader_pending);
        assert_close(&actions(close).await, window);
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );
        assert!(
            actions(update(&mut state, Message::App(ui::Message::Refresh)))
                .await
                .is_empty()
        );
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert!(state.deferred_boot.is_none());
        assert!(matches!(state.phase, Phase::Closing));
    }

    #[tokio::test]
    async fn loading_appearance_changes_without_starting_sync_work() {
        let (mut state, started) = pending();
        let accent = iced::Color::from_rgb8(32, 96, 160);
        for failed in [false, true] {
            if failed {
                assert!(
                    actions(update(
                        &mut state,
                        Message::FontsLoaded(Err("fixture".into()))
                    ))
                    .await
                    .is_empty()
                );
            }
            assert!(
                actions(update(
                    &mut state,
                    Message::App(ui::Message::SystemAppearance(ui::SystemAppearance {
                        dark: failed,
                        accent,
                    }))
                ))
                .await
                .is_empty()
            );
            let expected_theme = if failed { Theme::Dark } else { Theme::Light };
            assert_eq!(
                theme(&state).palette().background,
                expected_theme.palette().background
            );
            assert_eq!(theme(&state).palette().primary, accent);
            assert!(
                actions(update(&mut state, Message::App(ui::Message::Refresh)))
                    .await
                    .is_empty()
            );
            assert!(
                actions(update(&mut state, Message::App(ui::Message::Tick)))
                    .await
                    .is_empty()
            );
            assert_eq!(started.load(Ordering::SeqCst), 0);
            assert_eq!(state.deferred_boot.is_some(), !failed);
            assert!(state.app.busy);
            assert!(!state.app.auto_sync.pending);
        }
    }

    use iced::advanced::widget::Id;
    use iced::advanced::widget::operation::{Focusable, Operation};
    use iced::keyboard::{self as keys, key};
    use iced::Rectangle;

    #[derive(Default)]
    struct Controls(Vec<(Id, Rectangle, bool)>);
    impl Operation for Controls {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
            if let Some(id) = id {
                self.0.push((id.clone(), bounds, state.is_focused()));
            }
        }
    }

    fn key_events(named: key::Named) -> [iced::Event; 2] {
        let code = match named {
            key::Named::Tab => key::Code::Tab,
            key::Named::Enter => key::Code::Enter,
            key::Named::Space => key::Code::Space,
            _ => unreachable!("the failed view only exercises navigation and activation"),
        };
        [
            iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(named),
                modified_key: keys::Key::Named(named),
                physical_key: key::Physical::Code(code),
                location: keys::Location::Standard,
                modifiers: keys::Modifiers::empty(),
                text: None,
                repeat: false,
            }),
            iced::Event::Keyboard(keys::Event::KeyReleased {
                key: keys::Key::Named(named),
                modified_key: keys::Key::Named(named),
                physical_key: key::Physical::Code(code),
                location: keys::Location::Standard,
                modifiers: keys::Modifiers::empty(),
            }),
        ]
    }

    #[tokio::test]
    async fn failed_view_close_is_reachable_by_keyboard_and_pointer() {
        use iced::advanced::renderer::Headless;
        use iced::{Point, Renderer, Size, mouse};

        let mut renderer =
            <Renderer as Headless>::new(iced::Font::default(), 16.0.into(), Some("tiny-skia"))
                .await
                .expect("the existing CPU renderer supports failed-view widget tests");
        let size = Size::new(560.0, 480.0);
        for dark in [false, true] {
            let (mut state, started) = pending();
            state.app.system_dark = dark;
            assert!(
                actions(update(
                    &mut state,
                    Message::FontsLoaded(Err("failed view fixture".into()))
                ))
                .await
                .is_empty()
            );
            let actual_theme = theme(&state);
            for activation in [Some(key::Named::Enter), Some(key::Named::Space), None] {
                // Start each route without pre-seeding keyboard focus.
                let mut ui = iced_runtime::UserInterface::build(
                    view(&state),
                    size,
                    iced_runtime::user_interface::Cache::default(),
                    &mut renderer,
                );
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[iced::Event::Window(iced::window::Event::Focused)],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                ui.draw(
                    &mut renderer,
                    &actual_theme,
                    &iced::advanced::renderer::Style {
                        text_color: actual_theme.palette().text,
                    },
                    mouse::Cursor::Unavailable,
                );
                if let Some(activation) = activation {
                    // Same-batch delivery catches a delayed Tab focus operation.
                    let events: Vec<_> = key_events(key::Named::Tab)
                        .into_iter()
                        .chain(key_events(activation))
                        .collect();
                    let (_, statuses) = ui.update(
                        &events,
                        mouse::Cursor::Unavailable,
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    assert_eq!(statuses[0], iced::event::Status::Captured);
                    assert_eq!(statuses[2], iced::event::Status::Captured);
                } else {
                    let mut controls = Controls::default();
                    ui.operate(&renderer, &mut controls);
                    assert_eq!(controls.0.len(), 1);
                    let (id, bounds, _) = &controls.0[0];
                    assert_eq!(id, &Id::new("sync-startup-close"));
                    let cursor = mouse::Cursor::Available(Point::new(
                        bounds.x + bounds.width / 2.0,
                        bounds.y + bounds.height / 2.0,
                    ));
                    let _ = ui.update(
                        &[
                            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                        ],
                        cursor,
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                }
                assert!(matches!(messages.as_slice(), [Message::CloseButton]));
                let mut controls = Controls::default();
                ui.operate(&renderer, &mut controls);
                assert_eq!(controls.0.len(), 1);
                assert_eq!(controls.0[0].0, Id::new("sync-startup-close"));
                assert!(controls.0[0].2);
            }
            assert_eq!(started.load(Ordering::SeqCst), 0);
            assert!(state.deferred_boot.is_none());
        }
    }

    #[tokio::test]
    async fn retained_nonready_view_withdraws_failed_hit_and_paints_the_current_phase() {
        use iced::advanced::renderer::Headless;
        use iced::{Point, Renderer, Size, mouse};
        type Root<'a> = iced_runtime::UserInterface<'a, Message, Theme, Renderer>;

        fn deliver(
            root: &mut Root<'_>, renderer: &mut Renderer, events: &[iced::Event], cursor: mouse::Cursor,
        ) -> (Vec<Message>, Vec<iced::event::Status>) {
            let mut messages = Vec::new();
            let (_, statuses) = root.update(events, cursor, renderer, &mut iced::advanced::clipboard::Null, &mut messages);
            (messages, statuses)
        }

        // Integer points deep inside solid strokes/gaps, not anti-aliased corners.
        fn check_paint(root: &mut Root<'_>, renderer: &mut Renderer, theme: &Theme, failed: bool) {
            let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(iced::time::Instant::now()));
            assert!(deliver(root, renderer, &[redraw], mouse::Cursor::Unavailable).0.is_empty());
            root.draw(renderer, theme, &iced::advanced::renderer::Style { text_color: theme.palette().text },
                mouse::Cursor::Unavailable);
            let bytes = renderer.screenshot(Size::new(560, 480), 1.0, theme.palette().background);
            assert_eq!(bytes.len(), 560 * 480 * 4);
            let ink = theme.palette().text.into_rgba8();
            let bg = theme.palette().background.into_rgba8();
            assert!(theme.palette().text.relative_contrast(theme.palette().background) > 3.0);
            let check = |x: usize, y: usize, expected: [u8; 4]| {
                let i = (560 * y + x) * 4;
                assert!(bytes[i..i + 4].iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 3),
                    "({x},{y}): {:?} expected {expected:?}", &bytes[i..i + 4]);
            };
            if failed {
                check(280, 196, ink); check(280, 212, bg); check(280, 217, ink);
                check(257, 280, ink); check(280, 280, ink); check(280, 270, bg);
            } else {
                check(267, 240, ink); check(276, 240, bg); check(290, 240, ink);
                check(280, 280, bg);
            }
        }

        let mut renderer = <Renderer as Headless>::new(iced::Font::default(), 16.0.into(), Some("tiny-skia"))
            .await.expect("existing CPU renderer");
        let size = Size::new(560.0, 480.0);
        for dark in [false, true] {
            let (mut state, started) = pending();
            state.app.system_dark = dark;
            let actual_theme = theme(&state);
            let mut root = Root::build(view(&state), size, Default::default(), &mut renderer);
            let mut controls = Controls::default();
            root.operate(&renderer, &mut controls);
            assert!(controls.0.is_empty());
            assert!(deliver(&mut root, &mut renderer, &key_events(key::Named::Tab), mouse::Cursor::Unavailable).0.is_empty());
            check_paint(&mut root, &mut renderer, &actual_theme, false);
            let cache = root.into_cache();

            assert!(actions(update(&mut state, Message::FontsLoaded(Err("fixture".into())))).await.is_empty());
            assert!(title(&state).contains("fixture"));
            let mut root = Root::build(view(&state), size, cache, &mut renderer);
            check_paint(&mut root, &mut renderer, &actual_theme, true);
            root.operate(&renderer, &mut controls);
            let [(id, frame, focused)] = controls.0.as_slice() else { panic!("one failed close owner") };
            assert_eq!(id, &Id::new("sync-startup-close"));
            assert!(!*focused);
            assert_eq!((frame.width, frame.height), (56.0, 56.0));
            let left = mouse::Button::Left;
            let down = iced::Event::Mouse(mouse::Event::ButtonPressed(left));
            let up = iced::Event::Mouse(mouse::Event::ButtonReleased(left));
            let outside_hit = mouse::Cursor::Available(Point::new(frame.x + 2.0, frame.center_y()));
            assert!(deliver(&mut root, &mut renderer, &[down.clone(), up.clone()], outside_hit).0.is_empty());
            let mut padding_focus = Controls::default();
            root.operate(&renderer, &mut padding_focus);
            assert!(matches!(padding_focus.0.as_slice(), [(focused_id, _, true)] if focused_id == id));
            let inside_hit = mouse::Cursor::Available(Point::new(frame.x + 5.0, frame.center_y()));
            let (messages, statuses) = deliver(&mut root, &mut renderer, std::slice::from_ref(&down), inside_hit);
            assert!(messages.is_empty());
            assert_eq!(statuses.as_slice(), [iced::event::Status::Captured]);
            assert!(matches!(deliver(&mut root, &mut renderer, std::slice::from_ref(&up), inside_hit).0.as_slice(),
                [Message::CloseButton]));

            let (messages, statuses) = deliver(&mut root, &mut renderer, &[down], inside_hit);
            assert!(messages.is_empty());
            assert_eq!(statuses.as_slice(), [iced::event::Status::Captured]);
            let cache = root.into_cache();
            let window = iced::window::Id::unique();
            assert_close(&actions(update(&mut state, Message::Close(window))).await, window);
            assert!(matches!(state.phase, Phase::Closing));
            let mut root = Root::build(view(&state), size, cache, &mut renderer);
            assert!(deliver(&mut root, &mut renderer, &[up], inside_hit).0.is_empty());
            let mut closing = Controls::default();
            root.operate(&renderer, &mut closing);
            assert!(closing.0.is_empty());
            check_paint(&mut root, &mut renderer, &actual_theme, false);
            drop(root);
            assert!(actions(update(&mut state, Message::FontsLoaded(Ok(())))).await.is_empty());
            assert!(actions(update(&mut state, Message::CloseButton)).await.is_empty());
            assert!(state.deferred_boot.is_none());
            assert_eq!(started.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn loading_failure_discards_boot_and_late_success() {
        async fn complete<T>(future: impl std::future::Future<Output = T>) -> T {
            tokio::time::timeout(std::time::Duration::from_secs(1), future)
                .await
                .expect("synthetic close action must complete")
        }
        let (mut state, started) = pending();
        let error = "font reader fixture failed";
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Err(error.into()))))
                .await
                .is_empty()
        );
        assert!(title(&state).contains(error));
        assert!(state.deferred_boot.is_none());
        let mut close = task::into_stream(update(&mut state, Message::CloseButton))
            .expect("Close must resolve the normal application window");
        let Action::Window(window::Action::GetLatest(channel)) =
            complete(close.next()).await.expect("window lookup action")
        else {
            panic!("Close must not start application work");
        };
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );
        let window = iced::window::Id::unique();
        channel.send(Some(window)).unwrap();
        let Action::Output(message) = complete(close.next()).await.expect("window close message")
        else {
            panic!("Close must use the existing lifecycle message");
        };
        assert!(matches!(&message, Message::Close(id) if *id == window));
        assert!(complete(close.next()).await.is_none());
        assert_close(&actions(update(&mut state, message)).await, window);
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );
        assert!(
            actions(update(&mut state, Message::CloseButton))
                .await
                .is_empty()
        );
        assert_eq!(started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn loading_resize_precedes_ready_view_and_boot_runs_once() {
        let (mut state, started) = pending();
        for width in [960.0, 560.0] {
            assert!(
                actions(update(&mut state, Message::Resized(width)))
                    .await
                    .is_empty()
            );
        }
        assert_eq!(started.load(Ordering::SeqCst), 0);
        let ready = update(&mut state, Message::FontsLoaded(Ok(())));
        assert!(matches!(state.phase, Phase::Ready));
        assert_eq!(
            state.app.width, 560.0,
            "first Ready view must use the latest width"
        );
        assert!(state.loading_width.is_none());
        let ready = actions(ready).await;
        assert_eq!(
            ready
                .actions
                .iter()
                .filter(|action| matches!(action, Action::Output(Message::App(ui::Message::Tick))))
                .count(),
            1
        );
        assert_eq!(ready.widgets, 1, "preserve the normal resize focus action");
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );
        let queued_resize = update(&mut state, Message::Resized(849.0));
        assert_eq!(state.app.width, 849.0);
        drop(queued_resize);
        assert_eq!(title(&state), centeralsync_core::APP_DISPLAY_NAME);
    }

    #[tokio::test]
    async fn ready_close_keeps_syncs_immediate_window_close() {
        let (mut state, started) = pending();
        let window = iced::window::Id::unique();
        let queued_close = Message::Close(window); // delivered only after Ready
        let ready = actions(update(&mut state, Message::FontsLoaded(Ok(())))).await;
        assert!(matches!(
            ready.actions.as_slice(),
            [Action::Output(Message::App(ui::Message::Tick))]
        ));
        assert!(
            actions(update(&mut state, Message::CloseButton))
                .await
                .is_empty()
        );
        assert_close(&actions(update(&mut state, queued_close)).await, window);
        assert!(
            actions(update(&mut state, Message::App(ui::Message::Refresh)))
                .await
                .is_empty()
        );
        assert!(matches!(state.phase, Phase::Closing));
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    // Append inside the existing startup::tests module. Uses its actions()/pending() helpers.
    #[tokio::test]
    async fn admitted_sharing_close_forwards_exact_completion_before_window_close() {
        use ui::sharing::SharingMessage;
        let (mut state, boot_started) = pending();
        state.phase = Phase::Ready;
        state.app = ui::sharing::admitted_sharing_fixture_for_test();
        state.deferred_boot = None;
        state.app.auto_sync.pending = true;
        state.app.auto_sync.due = std::time::Instant::now();
        let window = iced::window::Id::unique();
        assert!(
            actions(update(&mut state, Message::Close(window)))
                .await
                .is_empty()
        );
        assert!(matches!(state.phase, Phase::Ready));
        assert!(state.app.busy);

        let wrong = actions(update(
            &mut state,
            Message::App(ui::Message::Sharing(SharingMessage::Applied(40, Ok(())))),
        ))
        .await;
        assert!(wrong.is_empty());
        assert!(matches!(state.phase, Phase::Ready));
        assert!(state.app.busy);

        let settled = actions(update(
            &mut state,
            Message::App(ui::Message::Sharing(SharingMessage::Applied(41, Ok(())))),
        ))
        .await;
        assert!(matches!(state.phase, Phase::Closing));
        // The real sharing reducer also emits a focus operation; it is inspected,
        // not sent to a compositor. There must be no Tick or other output action.
        assert_eq!(settled.widgets, 1);
        assert!(matches!(settled.actions.as_slice(),
        [Action::Window(window::Action::Close(id))] if *id == window));
        assert!(!state.app.busy && !state.app.syncing);
        assert!(state.app.auto_sync.pending);
        assert_eq!(boot_started.load(Ordering::SeqCst), 0);
        assert!(
            actions(update(
                &mut state,
                Message::App(ui::Message::Sharing(SharingMessage::Applied(41, Ok(())),))
            ))
            .await
            .is_empty()
        );
    }

    #[tokio::test]
    async fn admitted_sharing_failed_close_keeps_ready_error_and_allows_later_ordinary_close() {
        use ui::sharing::SharingMessage;
        let (mut state, boot_started) = pending();
        state.phase = Phase::Ready;
        state.app = ui::sharing::admitted_sharing_fixture_for_test();
        state.deferred_boot = None;
        let window = iced::window::Id::unique();
        assert!(
            actions(update(&mut state, Message::Close(window)))
                .await
                .is_empty()
        );
        let settled = actions(update(
            &mut state,
            Message::App(ui::Message::Sharing(SharingMessage::Applied(
                41,
                Err("reply lost after dispatch".into()),
            ))),
        ))
        .await;
        assert!(matches!(state.phase, Phase::Ready));
        assert!(
            settled.actions.is_empty(),
            "failure must not close the window"
        );
        assert_eq!(settled.widgets, 1);
        assert!(!state.app.busy);
        let error = ui::sharing::sharing_error_for_test(&state.app)
            .unwrap()
            .to_owned();
        assert!(error.contains("reply lost after dispatch") && error.contains("uncertain"));
        let duplicate = actions(update(
            &mut state,
            Message::App(ui::Message::Sharing(SharingMessage::Confirm(41))),
        ))
        .await;
        assert!(
            duplicate.is_empty(),
            "failed capability must not be dispatched again"
        );
        assert_eq!(
            ui::sharing::sharing_error_for_test(&state.app),
            Some(error.as_str())
        );
        assert_close(
            &actions(update(&mut state, Message::Close(window))).await,
            window,
        );
        assert!(matches!(state.phase, Phase::Closing));
        assert_eq!(boot_started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pending_setup_close_forwards_owned_result_and_preserves_failure() {
        for fails in [false, true] {
            let (mut state, boot_started) = pending();
            let (app, completion) = ui::pending::admitted_close_fixture(fails);
            state.app = app;
            state.phase = Phase::Ready;
            state.deferred_boot = None;
            let window = iced::window::Id::unique();
            assert!(
                actions(update(&mut state, Message::Close(window)))
                    .await
                    .is_empty()
            );
            assert!(matches!(state.phase, Phase::Ready));
            assert!(state.app.busy);
            assert!(
                actions(update(&mut state, Message::App(ui::Message::Tick)))
                    .await
                    .is_empty()
            );
            assert!(
                state.app.busy,
                "a periodic event cannot release the admitted setup"
            );
            let repeated = completion.clone();
            let settled = actions(update(&mut state, Message::App(completion))).await;
            assert!(!state.app.busy && !state.app.syncing);
            assert_eq!(settled.widgets, 1);
            if fails {
                assert!(matches!(state.phase, Phase::Ready));
                assert!(settled.actions.is_empty(), "failed setup must stay visible");
                assert!(!ui::defer_pending_close(&mut state.app, window));
                assert!(
                    actions(update(&mut state, Message::App(repeated)))
                        .await
                        .is_empty()
                );
                assert_close(
                    &actions(update(&mut state, Message::Close(window))).await,
                    window,
                );
            } else {
                assert!(matches!(state.phase, Phase::Closing));
                assert!(matches!(settled.actions.as_slice(),
                    [Action::Window(window::Action::Close(id))] if *id == window));
                assert!(
                    actions(update(&mut state, Message::App(repeated)))
                        .await
                        .is_empty()
                );
            }
            assert!(matches!(state.phase, Phase::Closing));
            assert_eq!(boot_started.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn direction_change_close_forwards_owned_result_and_preserves_failure() {
        for fails in [false, true] {
            let (mut state, boot_started) = pending();
            let (app, completion) = ui::direction::admitted_close_fixture(fails);
            state.app = app;
            state.phase = Phase::Ready;
            state.deferred_boot = None;
            let window = iced::window::Id::unique();
            assert!(
                actions(update(&mut state, Message::Close(window)))
                    .await
                    .is_empty()
            );
            assert!(matches!(state.phase, Phase::Ready));
            assert!(state.app.busy);
            assert!(
                actions(update(&mut state, Message::App(ui::Message::Tick)))
                    .await
                    .is_empty()
            );
            assert!(
                state.app.busy,
                "a periodic event cannot release the admitted direction save"
            );
            let repeated = completion.clone();
            let settled = actions(update(&mut state, Message::App(completion))).await;
            assert!(!state.app.busy && !state.app.syncing);
            assert_eq!(settled.widgets, 1);
            if fails {
                assert!(matches!(state.phase, Phase::Ready));
                assert!(
                    settled.actions.is_empty(),
                    "failed direction change must stay visible"
                );
                assert!(!ui::defer_direction_close(&mut state.app, window));
                assert!(
                    actions(update(&mut state, Message::App(repeated)))
                        .await
                        .is_empty()
                );
                assert_close(
                    &actions(update(&mut state, Message::Close(window))).await,
                    window,
                );
            } else {
                assert!(matches!(state.phase, Phase::Closing));
                assert!(matches!(settled.actions.as_slice(),
                    [Action::Window(window::Action::Close(id))] if *id == window));
                assert!(
                    actions(update(&mut state, Message::App(repeated)))
                        .await
                        .is_empty()
                );
            }
            assert!(matches!(state.phase, Phase::Closing));
            assert_eq!(boot_started.load(Ordering::SeqCst), 0);
        }
    }
}
