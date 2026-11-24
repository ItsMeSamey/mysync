//! Keep the desktop responsive while the complete system font database loads.
use crate::ui;
use iced::{Element, Subscription, Task, Theme};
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

#[derive(Debug)]
enum Phase {
    Loading,
    Ready,
    Failed(String),
    Closing,
}

#[derive(Clone, Debug)]
pub enum Message {
    App(ui::Message),
    FontsLoaded(Result<(), String>),
    CloseRequested,
    Close(iced::window::Id),
    Resized(f32),
}

pub fn boot() -> (State, Task<Message>) {
    let (app, deferred_boot) = ui::boot();
    let (sender, receiver) = futures::channel::oneshot::channel();
    let worker = thread::Builder::new()
        .name("centeralssh-fonts".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(|| {
                // Retain the complete process-global initializer and the same
                // bundled font registration order as compositor.load_font.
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

    (
        State {
            app,
            phase,
            deferred_boot: Some(deferred_boot),
            worker,
            loading_width: None,
        },
        task,
    )
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::App(message) if matches!(state.phase, Phase::Ready) => {
            ui::update_with_feedback(&mut state.app, message).map(Message::App)
        }
        Message::App(message @ ui::Message::Appearance(..))
            if matches!(state.phase, Phase::Loading | Phase::Failed(_)) =>
        {
            ui::update_with_feedback(&mut state.app, message).map(Message::App)
        }
        Message::FontsLoaded(result) if matches!(state.phase, Phase::Loading) => {
            // All font work and its lock finish before this result is sent.
            // Only join here; closing must not wait for an unfinished scan.
            let joined = state.worker.take().map_or(Ok(()), |worker| {
                worker
                    .join()
                    .map_err(|_| "The font loader stopped unexpectedly".to_owned())
            });
            match result.and(joined) {
                Ok(()) => {
                    // Apply the latest width synchronously before the first
                    // ready view, preserving the normal focus-reveal action.
                    let resized = state.loading_width.take().map_or_else(Task::none, |width| {
                        ui::update_with_feedback(&mut state.app, ui::Message::Resized(width))
                    });
                    state.phase = Phase::Ready;
                    Task::batch([
                        resized,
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
        Message::CloseRequested if matches!(state.phase, Phase::Failed(_)) => {
            iced::window::latest().and_then(|window| Task::done(Message::Close(window)))
        }
        Message::Close(window) if matches!(state.phase, Phase::Ready) => {
            // A loading-origin close can arrive after font completion. Let
            // Loaded release busy work and the normal SSH shutdown handshake
            // decide when its window may close.
            ui::update_with_feedback(&mut state.app, ui::Message::WindowCloseRequested(window))
                .map(Message::App)
        }
        Message::Close(window) => {
            state.phase = Phase::Closing;
            state.deferred_boot = None;
            // No service work has run. The reader owns no subprocess or durable
            // state; normal process exit ends it without joining the scan.
            iced::window::close(window)
        }
        Message::Resized(width) if matches!(state.phase, Phase::Ready) => {
            ui::update_with_feedback(&mut state.app, ui::Message::Resized(width)).map(Message::App)
        }
        Message::Resized(width) if matches!(state.phase, Phase::Loading) => {
            state.loading_width = Some(width);
            Task::none()
        }
        _ => Task::none(),
    }
}

pub fn title(state: &State) -> String {
    let name = centeralssh_core::APP_DISPLAY_NAME;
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
        return failed_view(state);
    }

    // Text, font icons, editors and tooltips would block on the initializer.
    // Keep this static mark at full text contrast and require no motion setting.
    iced::widget::container(ui::logo_mark(theme(state).palette().text, 64.0).map(Message::App))
        .center_x(iced::Fill)
        .center_y(iced::Fill)
        .into()
}

fn failed_view(state: &State) -> Element<'_, Message> {
    use iced::widget::{Column, Space, button, column, container, row};

    let color = theme(state).palette().text;
    let error = container(
        column![solid(color, 6.0, 22.0), solid(color, 6.0, 6.0)]
            .spacing(6)
            .align_x(iced::Alignment::Center),
    )
    .center_x(64)
    .center_y(64)
    .style(move |_| container::Style {
        border: iced::Border {
            color,
            width: 3.0,
            radius: 12.0.into(),
        },
        ..Default::default()
    });

    // Draw the X with fixed rectangles; even an icon glyph could wait on a
    // failed font initializer. The eleven rows make continuous diagonals.
    let mut close_mark = Column::new();
    for index in 0_u8..11 {
        let inset = f32::from(index.min(10 - index)) * 2.0;
        let span = 24.0 - inset * 2.0;
        let strokes = if span <= 8.0 {
            solid(color, span, 2.0)
        } else {
            row![solid(color, 4.0, 2.0), solid(color, 4.0, 2.0)]
                .spacing(span - 8.0)
                .into()
        };
        close_mark = close_mark.push(row![
            Space::new().width(inset),
            strokes,
            Space::new().width(inset)
        ]);
    }
    let close = ui::keyboard::keyboard_control(
        "ssh-startup-failure-close",
        Some(Message::CloseRequested),
        container(
            button(
                container(close_mark)
                    .center_x(iced::Fill)
                    .center_y(iced::Fill),
            )
            .on_press(Message::CloseRequested)
            .width(48)
            .height(48)
            .padding(0)
            .style(|theme: &Theme, status| button::Style {
                background: Some(theme.palette().background.into()),
                text_color: theme.palette().text,
                border: iced::Border {
                    color: theme.palette().text,
                    width: if matches!(status, button::Status::Hovered | button::Status::Pressed) {
                        3.0
                    } else {
                        2.0
                    },
                    radius: 8.0.into(),
                },
                ..Default::default()
            }),
        )
        .padding(4),
    );
    ui::keyboard::navigation(
        None,
        container(
            column![error, close]
                .spacing(16)
                .align_x(iced::Alignment::Center),
        )
        .center_x(iced::Fill)
        .center_y(iced::Fill),
    )
}

fn solid(color: iced::Color, width: f32, height: f32) -> Element<'static, Message> {
    iced::widget::container(iced::widget::Space::new())
        .width(width)
        .height(height)
        .style(move |_| iced::widget::container::Style {
            background: Some(color.into()),
            ..Default::default()
        })
        .into()
}

pub fn subscription(state: &State) -> Subscription<Message> {
    if matches!(state.phase, Phase::Ready) {
        return ui::subscription(&state.app).map(Message::App);
    }

    // Theme delivery is independent of fonts and service restoration. Keep the
    // normal appearance stream alive while all other app work stays deferred.
    let appearance = if matches!(state.phase, Phase::Loading | Phase::Failed(_)) {
        Subscription::run(ui::appearance_stream).map(Message::App)
    } else {
        Subscription::none()
    };
    Subscription::batch([
        appearance,
        iced::window::close_requests().map(Message::Close),
        iced::window::resize_events().map(|(_, size)| Message::Resized(size.width)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use iced_runtime::{Action as RuntimeAction, task, window};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn pending() -> (State, Arc<AtomicUsize>) {
        let (app, real_boot) = ui::boot();
        drop(real_boot);
        let started = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&started);
        let deferred_boot = Task::perform(
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                ui::Message::Loaded(Err("read-only load fixture unavailable".into()))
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

    enum Observed {
        Widget,
        Output(Message),
        Close(iced::window::Id),
    }

    async fn actions(task: Task<Message>) -> Vec<Observed> {
        let Some(mut stream) = task::into_stream(task) else {
            return Vec::new();
        };
        tokio::time::timeout(std::time::Duration::from_secs(1), async move {
            let mut observed = Vec::new();
            while let Some(action) = stream.next().await {
                observed.push(match action {
                    RuntimeAction::Widget(operation) => {
                        // Widget operations can own the stream's completion
                        // sender. Release it before polling the next action;
                        // storing the real operation would deadlock collection.
                        drop(operation);
                        Observed::Widget
                    }
                    RuntimeAction::Output(message) => Observed::Output(message),
                    RuntimeAction::Window(window::Action::Close(id)) => Observed::Close(id),
                    _ => panic!("the regression must not dispatch other OS work"),
                });
            }
            observed
        })
        .await
        .expect("in-memory task actions must complete after Iced scheduling yields")
    }

    #[tokio::test]
    async fn loading_close_ignores_late_success_without_starting_service_work() {
        let (mut state, started) = pending();
        assert!(
            actions(update(&mut state, Message::App(ui::Message::Refresh)))
                .await
                .is_empty()
        );
        let (release, wait) = std::sync::mpsc::channel();
        let (entered, waiting) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = entered.send(());
            let _ = wait.recv();
        });
        let reader_started = waiting.recv_timeout(std::time::Duration::from_secs(1));
        if reader_started.is_err() {
            let _ = release.send(());
            worker.join().expect("fixture reader must close");
            panic!("fixture reader did not start");
        }
        state.worker = Some(worker);
        let window = iced::window::Id::unique();
        let (returned, response) = std::sync::mpsc::channel();
        let closer = thread::spawn(move || {
            let close = update(&mut state, Message::Close(window));
            let _ = returned.send(());
            (state, close)
        });
        let closed_while_reader_pending = response.recv_timeout(std::time::Duration::from_secs(1));
        // Always unblock and join both owned threads before any assertion,
        // including when a regression makes close wait for the pending reader.
        let _ = release.send(());
        let (mut state, close) = closer.join().expect("fixture close must return");
        if let Some(worker) = state.worker.take() {
            worker.join().expect("fixture reader must close");
        }
        assert!(
            closed_while_reader_pending.is_ok(),
            "close waited for the reader"
        );
        let close = actions(close).await;
        assert!(matches!(close.as_slice(), [Observed::Close(id)] if *id == window));
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert!(title(&state).ends_with(" - Closing"));
    }

    #[tokio::test]
    async fn loading_failure_never_releases_boot_and_remains_closeable() {
        let (mut state, started) = pending();
        let error = "font reader fixture failed";
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Err(error.into()))))
                .await
                .is_empty()
        );
        assert!(title(&state).contains(error));
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );
        let window = iced::window::Id::unique();
        let mut request = task::into_stream(update(&mut state, Message::CloseRequested))
            .expect("the failure button must resolve the actual window");
        let close_message = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let Some(RuntimeAction::Window(window::Action::GetLatest(reply))) =
                request.next().await
            else {
                panic!("failure close must ask Iced for its live window");
            };
            reply
                .send(Some(window))
                .expect("window reply must be pending");
            let Some(RuntimeAction::Output(message)) = request.next().await else {
                panic!("window lookup must use the existing close route");
            };
            assert!(matches!(message, Message::Close(id) if id == window));
            assert!(request.next().await.is_none());
            message
        })
        .await
        .expect("failure close must finish after the synthetic window reply");
        let close = actions(update(&mut state, close_message)).await;
        assert!(matches!(close.as_slice(), [Observed::Close(id)] if *id == window));
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );
        assert_eq!(started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_view_close_button_accepts_keyboard_and_pointer_input() {
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Operation};
        use iced::advanced::{mouse, renderer::Headless};
        use iced::keyboard::{self as keys, key};
        type Ui<'a> = iced_runtime::UserInterface<'a, Message, Theme, iced::Renderer>;

        fn pressed(named: key::Named, code: key::Code, modifiers: keys::Modifiers) -> iced::Event {
            iced::Event::Keyboard(keys::Event::KeyPressed {
                key: keys::Key::Named(named),
                modified_key: keys::Key::Named(named),
                physical_key: key::Physical::Code(code),
                location: keys::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            })
        }

        fn close_bounds(ui: &mut Ui<'_>, renderer: &iced::Renderer) -> iced::Rectangle {
            #[derive(Default)]
            struct Probe(Vec<(Option<Id>, iced::Rectangle)>);
            impl Operation for Probe {
                fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                    visit(self);
                }

                fn focusable(
                    &mut self,
                    id: Option<&Id>,
                    bounds: iced::Rectangle,
                    _: &mut dyn Focusable,
                ) {
                    self.0.push((id.cloned(), bounds));
                }
            }
            let mut probe = Probe::default();
            ui.operate(renderer, &mut probe);
            assert_eq!(probe.0.len(), 1, "failure must expose one close control");
            assert_eq!(probe.0[0].0, Some(Id::new("ssh-startup-failure-close")));
            probe.0[0].1
        }

        let mut renderer = <iced::Renderer as Headless>::new(
            iced::Font::default(),
            16.0.into(),
            Some("tiny-skia"),
        )
        .await
        .expect("the existing CPU renderer supports widget regressions");
        let (mut state, started) = pending();
        drop(update(
            &mut state,
            Message::FontsLoaded(Err("font reader fixture failed".into())),
        ));
        for dark in [false, true] {
            drop(update(
                &mut state,
                Message::App(ui::Message::Appearance(dark, iced::Color::BLACK)),
            ));
            for size in [
                iced::Size::new(520.0, 480.0),
                iced::Size::new(1080.0, 720.0),
            ] {
                for reverse in [false, true] {
                    for (named, code) in [
                        (key::Named::Enter, key::Code::Enter),
                        (key::Named::Space, key::Code::Space),
                    ] {
                        let mut ui =
                            Ui::build(view(&state), size, Default::default(), &mut renderer);
                        let bounds = close_bounds(&mut ui, &renderer);
                        assert_eq!(bounds.size(), iced::Size::new(56.0, 56.0));
                        assert!(bounds.x >= 0.0 && bounds.y >= 0.0);
                        assert!(bounds.x + bounds.width <= size.width);
                        assert!(bounds.y + bounds.height <= size.height);
                        let mut messages = Vec::new();
                        let (_, statuses) = ui.update(
                            &[
                                pressed(
                                    key::Named::Tab,
                                    key::Code::Tab,
                                    if reverse {
                                        keys::Modifiers::SHIFT
                                    } else {
                                        keys::Modifiers::empty()
                                    },
                                ),
                                pressed(named, code, keys::Modifiers::empty()),
                            ],
                            mouse::Cursor::Unavailable,
                            &mut renderer,
                            &mut iced::advanced::clipboard::Null,
                            &mut messages,
                        );
                        assert!(
                            statuses
                                .iter()
                                .all(|status| *status == iced::event::Status::Captured)
                        );
                        assert!(matches!(messages.as_slice(), [Message::CloseRequested]));
                    }
                }

                // The focus frame surrounds the unchanged 48px stock button.
                // Its inner edges activate; the added outer spacing must not.
                for (x, y, inside_button) in [
                    (0.0, 0.0, true),
                    (-23.0, 0.0, true),
                    (23.0, 0.0, true),
                    (0.0, -23.0, true),
                    (0.0, 23.0, true),
                    (-26.0, 0.0, false),
                    (26.0, 0.0, false),
                    (0.0, -26.0, false),
                    (0.0, 26.0, false),
                ] {
                    let mut ui = Ui::build(view(&state), size, Default::default(), &mut renderer);
                    let bounds = close_bounds(&mut ui, &renderer);
                    let mut messages = Vec::new();
                    let (_, statuses) = ui.update(
                        &[
                            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                        ],
                        mouse::Cursor::Available(bounds.center() + iced::Vector::new(x, y)),
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    if inside_button {
                        assert_eq!(statuses.last(), Some(&iced::event::Status::Captured));
                        assert!(matches!(messages.as_slice(), [Message::CloseRequested]));
                    } else {
                        assert!(messages.is_empty(), "focus padding must not activate close");
                    }
                    assert_eq!(started.load(Ordering::SeqCst), 0);
                }
            }
        }
    }

    #[tokio::test]
    async fn loading_and_failed_views_follow_appearance_without_releasing_service_work() {
        let (mut state, started) = pending();
        let accent = iced::Color::from_rgb8(0x1b, 0x61, 0x91);
        for failed in [false, true] {
            if failed {
                assert!(
                    actions(update(
                        &mut state,
                        Message::FontsLoaded(Err("font fixture failed".into())),
                    ))
                    .await
                    .is_empty()
                );
            }
            for dark in [false, true] {
                assert!(
                    actions(update(
                        &mut state,
                        Message::App(ui::Message::Appearance(dark, accent)),
                    ))
                    .await
                    .is_empty()
                );
                let current = theme(&state);
                assert_eq!(current.extended_palette().is_dark, dark);
                assert_eq!(current.palette().primary, accent);
                assert!(state.app.startup_waiting_for_load());
                assert!(
                    actions(update(&mut state, Message::App(ui::Message::Refresh)))
                        .await
                        .is_empty()
                );
                assert_eq!(started.load(Ordering::SeqCst), 0);
            }
        }

        drop(update(
            &mut state,
            Message::Close(iced::window::Id::unique()),
        ));
        let closed = theme(&state).palette();
        assert!(
            actions(update(
                &mut state,
                Message::App(ui::Message::Appearance(false, iced::Color::BLACK)),
            ))
            .await
            .is_empty()
        );
        assert_eq!(theme(&state).palette().background, closed.background);
        assert_eq!(theme(&state).palette().primary, closed.primary);
        assert_eq!(started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn success_releases_boot_once_after_applying_latest_loading_resize() {
        let (mut state, started) = pending();
        for width in [640.0, 520.0] {
            assert!(
                actions(update(&mut state, Message::Resized(width)))
                    .await
                    .is_empty()
            );
        }
        let ready = update(&mut state, Message::FontsLoaded(Ok(())));
        assert_eq!(state.app.startup_layout_width(), 520.0);
        assert!(state.app.startup_waiting_for_load());
        assert_eq!(started.load(Ordering::SeqCst), 0);

        let ready = actions(ready).await;
        assert!(
            ready
                .iter()
                .any(|action| matches!(action, Observed::Widget))
        );
        let mut outputs = ready.into_iter().filter_map(|action| match action {
            Observed::Output(message) => Some(message),
            Observed::Widget => None,
            _ => panic!("readiness must not perform other OS work"),
        });
        let loaded = outputs.next().expect("the deferred load must be released");
        assert!(matches!(loaded, Message::App(ui::Message::Loaded(Err(_)))));
        assert!(outputs.next().is_none());
        assert_eq!(started.load(Ordering::SeqCst), 1);
        drop(update(&mut state, loaded));
        assert!(!state.app.startup_waiting_for_load());
        assert_eq!(title(&state), centeralssh_core::APP_DISPLAY_NAME);
        assert!(
            actions(update(&mut state, Message::FontsLoaded(Ok(()))))
                .await
                .is_empty()
        );

        // A resize already queued by the loading subscription still belongs to
        // the live layout when its delivery follows font readiness.
        drop(update(&mut state, Message::Resized(1080.0)));
        assert_eq!(state.app.startup_layout_width(), 1080.0);
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn queued_loading_close_waits_for_loaded_and_normal_ssh_shutdown() {
        let (mut state, started) = pending();
        let ready = update(&mut state, Message::FontsLoaded(Ok(())));
        let window = iced::window::Id::unique();
        let close = actions(update(&mut state, Message::Close(window))).await;
        assert!(
            close
                .iter()
                .all(|action| matches!(action, Observed::Widget))
        );
        assert!(state.app.startup_waiting_for_load());
        assert_eq!(state.app.startup_close_state(), (Some(window), false));

        let mut ready = actions(ready).await;
        let Observed::Output(loaded) = ready.pop().expect("deferred load output") else {
            panic!("boot must deliver its normal Loaded message");
        };
        assert!(ready.is_empty());
        assert!(matches!(loaded, Message::App(ui::Message::Loaded(Err(_)))));
        // Exercise the actual Loaded -> shutdown admission path, but never poll
        // its real external shutdown future in this in-memory regression.
        drop(update(&mut state, loaded));
        assert_eq!(state.app.startup_close_state(), (Some(window), true));
        let terminal = actions(update(
            &mut state,
            Message::App(ui::Message::ShutdownFinished(Ok(
                ui::ShutdownCompletion::Complete,
            ))),
        ))
        .await;
        assert!(matches!(terminal.as_slice(), [Observed::Close(id)] if *id == window));
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }
}
