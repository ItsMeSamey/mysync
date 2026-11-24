//! Keep the window responsive while the complete system font database loads.
use crate::app;
use iced::{Element, Subscription, Task, Theme};
use std::borrow::Cow;
use std::thread::{self, JoinHandle};

const FONT: &[u8] = include_bytes!("../assets/SpaceGrotesk.ttf");

pub(super) static OWN_WELCOME_OFFSCREEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub(super) static OWN_WELCOME_SURFACE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapturePhase {
    Disabled,
    Armed,
    Requested(iced::window::Id),
    Finished,
}

struct CaptureOutput {
    rgba: std::fs::File,
    receipt: std::fs::File,
}

impl CaptureOutput {
    #[cfg(target_os = "linux")]
    fn prepare(surface: bool) -> std::io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let cwd = std::env::current_dir()?;
        let directory = std::fs::symlink_metadata(&cwd)?;
        let marker = cwd.join(if surface {
            ".centeral-owned-welcome-surface"
        } else {
            ".centeral-owned-welcome-offscreen"
        });
        let metadata = std::fs::symlink_metadata(&marker)?;
        let contents: &[u8] = if surface {
            b"centeral-owned-welcome-surface-v1\n"
        } else {
            b"centeral-owned-welcome-offscreen-v1\n"
        };
        if !directory.is_dir()
            || directory.permissions().mode() & 0o777 != 0o700
            || !metadata.is_file()
            || metadata.permissions().mode() & 0o777 != 0o600
            || metadata.uid() != directory.uid()
            || metadata.len() != contents.len() as u64
            || std::fs::read(marker)? != contents
        {
            return Err(std::io::Error::other("Invalid owned diagnostic fixture"));
        }
        let create = |name| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(cwd.join(name))
        };
        Ok(Self {
            rgba: create(if surface {
                "welcome-surface.rgba"
            } else {
                "welcome-offscreen.rgba"
            })?,
            receipt: create(if surface {
                "welcome-surface.json"
            } else {
                "welcome-offscreen.json"
            })?,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn prepare(_surface: bool) -> std::io::Result<Self> {
        Err(std::io::Error::other("Unsupported diagnostic platform"))
    }

    fn save(mut self, screenshot: iced::window::Screenshot) -> std::io::Result<()> {
        use std::io::Write as _;
        let expected = u64::from(screenshot.size.width)
            .checked_mul(u64::from(screenshot.size.height))
            .and_then(|pixels| pixels.checked_mul(4));
        if screenshot.size.width == 0
            || screenshot.size.height == 0
            || expected != Some(screenshot.rgba.len() as u64)
            || !screenshot.scale_factor.is_finite()
            || screenshot.scale_factor <= 0.0
        {
            return Err(std::io::Error::other("Invalid offscreen dimensions"));
        }
        let nonblack_pixels = screenshot
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] != 0 || pixel[1] != 0 || pixel[2] != 0)
            .count();
        self.rgba.write_all(&screenshot.rgba)?;
        self.rgba.sync_all()?;
        serde_json::to_writer_pretty(
            &mut self.receipt,
            &serde_json::json!({
                "status": "owned_welcome_offscreen_complete",
                "width": screenshot.size.width,
                "height": screenshot.size.height,
                "scale_factor": screenshot.scale_factor,
                "rgba_bytes": screenshot.rgba.len(),
                "nonblack_pixels": nonblack_pixels,
                "visible_presentation_proven": false,
                "format": "RGBA8 sRGB",
            }),
        )?;
        self.receipt.write_all(b"\n")?;
        self.receipt.sync_all()
    }

    fn save_surface(
        mut self,
        result: Result<iced_wgpu::owned_surface::Readback, iced_wgpu::owned_surface::Failure>,
    ) -> std::io::Result<()> {
        use sha2::{Digest, Sha256};
        use std::io::Write as _;
        let config = |value: &iced_wgpu::owned_surface::Configuration| {
            serde_json::json!({
                "window_key": value.window_key, "width": value.width, "height": value.height,
                "source_format": value.format, "alpha_mode": value.alpha_mode, "present_mode": value.present_mode,
                "supported_usages": value.supported_usages, "configured_usages": value.configured_usages,
            })
        };
        let record = match result {
            Ok(value) => {
                let expected = u64::from(value.configuration.width)
                    * u64::from(value.configuration.height)
                    * 4;
                if expected != value.rgba.len() as u64 || !value.frame_present_called {
                    return Err(std::io::Error::other(
                        "Invalid same-surface readback result",
                    ));
                }
                self.rgba.write_all(&value.rgba)?;
                self.rgba.sync_all()?;
                serde_json::json!({
                    "status": "owned_welcome_surface_complete", "configuration": config(&value.configuration),
                    "rgba_bytes": value.rgba.len(), "rgba_sha256": hex::encode(Sha256::digest(&value.rgba)),
                    "nonblack_pixels": value.rgba.as_chunks::<4>().0.iter().filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0).count(),
                    "alpha_min": value.rgba.as_chunks::<4>().0.iter().map(|p| p[3]).min(),
                    "alpha_max": value.rgba.as_chunks::<4>().0.iter().map(|p| p[3]).max(),
                    "padded_bytes_per_row": value.padded_bytes_per_row,
                    "render_submission": value.render_submission, "copy_submission": value.copy_submission,
                    "same_frame_present_called": true, "mapping_completed": true,
                    "visible_presentation_proven": false, "baseline_configuration_unchanged": false,
                    "encoding": "RGBA8; source sRGB/linear interpretation retained without gamma conversion",
                })
            }
            Err(error) => serde_json::json!({
                "status": "owned_welcome_surface_incomplete", "stage": error.stage, "reason": error.reason,
                "configuration": error.configuration.as_ref().map(config),
                "mapping_completed": false, "visible_presentation_proven": false,
            }),
        };
        serde_json::to_writer_pretty(&mut self.receipt, &record)?;
        self.receipt.write_all(b"\n")?;
        self.receipt.sync_all()
    }
}

pub struct State {
    app: app::State,
    phase: Phase,
    deferred_boot: Option<Task<app::Message>>,
    worker: Option<JoinHandle<()>>,
    pulse: u8,
    capture: CapturePhase,
    capture_output: Option<CaptureOutput>,
    surface_capture: bool,
}

#[derive(Debug)]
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
    App(app::Message),
    FontsLoaded(Result<(), String>),
    Close(iced::window::Id),
    CloseRequested,
    Pulse,
    OwnWelcomeFrame(iced::window::Id),
    OwnWelcomeScreenshot(iced::window::Id, iced::window::Screenshot),
    OwnWelcomeSurfaceReady(iced::window::Id, Option<String>),
    OwnWelcomeSurface(
        Result<iced_wgpu::owned_surface::Readback, iced_wgpu::owned_surface::Failure>,
    ),
}

pub fn boot() -> (State, Task<Message>) {
    let surface_requested = OWN_WELCOME_SURFACE.swap(false, std::sync::atomic::Ordering::AcqRel);
    let (mut capture, mut capture_output) = if OWN_WELCOME_OFFSCREEN
        .swap(false, std::sync::atomic::Ordering::AcqRel)
        || surface_requested
    {
        match CaptureOutput::prepare(surface_requested) {
            Ok(output) => (CapturePhase::Armed, Some(output)),
            Err(_) => {
                eprintln!("centeral.offscreen status=fixture_refused");
                (CapturePhase::Finished, None)
            }
        }
    } else {
        (CapturePhase::Disabled, None)
    };
    let (app, deferred_boot) = app::boot();
    // A marker in the wrong profile must not suppress saved-account startup.
    // Refusal restores ordinary message handling before any deferred work runs.
    if capture == CapturePhase::Armed && !clean_welcome_app(&app) {
        capture = CapturePhase::Finished;
        capture_output = None;
        eprintln!("centeral.offscreen status=welcome_refused");
    }
    let surface_capture = surface_requested && capture == CapturePhase::Armed;
    let surface_task = if surface_capture {
        let (sender, receiver) = futures::channel::oneshot::channel();
        match iced_wgpu::owned_surface::arm(move |result| {
            let _ = sender.send(result);
        }) {
            Ok(()) => Task::perform(
                async move {
                    match receiver.await {
                        Ok(result) => result,
                        Err(_) => Err(iced_wgpu::owned_surface::Failure {
                            stage: "completion",
                            reason: "Surface readback callback was lost".into(),
                            configuration: None,
                        }),
                    }
                },
                Message::OwnWelcomeSurface,
            ),
            Err(reason) => {
                capture = CapturePhase::Finished;
                if let Some(output) = capture_output.take() {
                    let _ = output.save_surface(Err(iced_wgpu::owned_surface::Failure {
                        stage: "arm",
                        reason: reason.into(),
                        configuration: None,
                    }));
                }
                Task::none()
            }
        }
    } else {
        Task::none()
    };
    let (sender, receiver) = futures::channel::oneshot::channel();
    let worker = thread::Builder::new()
        .name("centeral-fonts".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(|| {
                // This is the same complete, process-global initializer used by
                // compositor.load_font, followed by the same bundled font.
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
            pulse: 0,
            capture,
            capture_output,
            surface_capture,
        },
        Task::batch([task, surface_task]),
    )
}

pub fn update(state: &mut State, message: Message) -> Task<Message> {
    if state.surface_capture {
        let closing = matches!(
            &message,
            Message::Close(_) | Message::App(app::Message::WindowCloseRequested(_))
        );
        if closing || !clean_welcome_app(&state.app) {
            iced_wgpu::owned_surface::cancel("Normal close or clean Welcome state ended");
            state.capture = CapturePhase::Finished;
            if let Some(output) = state.capture_output.take() {
                let _ = output.save_surface(Err(iced_wgpu::owned_surface::Failure {
                    stage: "cancelled",
                    reason: "Normal close or clean Welcome state ended".into(),
                    configuration: None,
                }));
            }
            if !closing {
                return Task::none();
            }
        } else if matches!(&message, Message::App(inner) if !matches!(inner, app::Message::SystemAppearance(_)))
        {
            return Task::none();
        }
    }
    if matches!(
        state.capture,
        CapturePhase::Armed | CapturePhase::Requested(_)
    ) && !clean_welcome_app(&state.app)
    {
        state.capture = CapturePhase::Finished;
        state.capture_output = None;
        eprintln!("centeral.offscreen status=welcome_refused");
    }
    let diagnostic_pending = matches!(
        state.capture,
        CapturePhase::Armed | CapturePhase::Requested(_)
    );
    if diagnostic_pending {
        if matches!(
            &message,
            Message::Close(_) | Message::App(app::Message::WindowCloseRequested(_))
        ) {
            state.capture = CapturePhase::Finished;
            state.capture_output = None;
        } else if matches!(&message, Message::App(message) if !matches!(message, app::Message::SystemAppearance(_)))
        {
            // Explicit diagnostic only: prevent account/dialog transitions while
            // the owned Welcome action is queued. Normal close still runs.
            return Task::none();
        }
    }
    match message {
        Message::OwnWelcomeFrame(window)
            if state.surface_capture && state.capture == CapturePhase::Armed =>
        {
            if !clean_welcome(state) {
                return Task::none();
            }
            state.capture = CapturePhase::Requested(window);
            iced::window::run(window, |window| {
                window
                    .window_handle()
                    .ok()
                    .map(|handle| format!("{:?}", handle.as_raw()))
            })
            .map(move |key| Message::OwnWelcomeSurfaceReady(window, key))
        }
        Message::OwnWelcomeSurfaceReady(window, key)
            if state.surface_capture && state.capture == CapturePhase::Requested(window) =>
        {
            if clean_welcome(state)
                && let Some(key) = key
            {
                iced_wgpu::owned_surface::request(key);
                return iced_winit::runtime::task::effect(iced_winit::runtime::Action::Window(
                    iced_winit::runtime::window::Action::RedrawAll,
                ));
            }
            iced_wgpu::owned_surface::cancel("Selected live Welcome window unavailable");
            Task::none()
        }
        Message::OwnWelcomeSurface(result)
            if state.surface_capture && state.capture != CapturePhase::Finished =>
        {
            state.capture = CapturePhase::Finished;
            let result = if result.is_ok() && !clean_welcome(state) {
                Err(iced_wgpu::owned_surface::Failure {
                    stage: "application",
                    reason: "Welcome state changed before readback receipt".into(),
                    configuration: None,
                })
            } else {
                result
            };
            if let Some(output) = state.capture_output.take()
                && output.save_surface(result).is_err()
            {
                eprintln!("centeral.surface status=output_incomplete");
            }
            Task::none()
        }
        Message::OwnWelcomeFrame(window) if state.capture == CapturePhase::Armed => {
            state.capture = CapturePhase::Finished;
            if !clean_welcome(state) {
                state.capture_output = None;
                eprintln!("centeral.offscreen status=welcome_refused");
                return Task::none();
            }
            state.capture = CapturePhase::Requested(window);
            eprintln!("centeral.offscreen status=requested");
            // This existing action performs a synchronous GPU wait with no
            // deadline. Only the external owner can supervise a stalled driver.
            iced::window::screenshot(window)
                .map(move |screenshot| Message::OwnWelcomeScreenshot(window, screenshot))
        }
        Message::OwnWelcomeScreenshot(window, screenshot)
            if state.capture == CapturePhase::Requested(window) =>
        {
            state.capture = CapturePhase::Finished;
            let output = state.capture_output.take();
            if clean_welcome(state) && output.is_some_and(|output| output.save(screenshot).is_ok())
            {
                eprintln!("centeral.offscreen status=complete");
            } else {
                eprintln!("centeral.offscreen status=incomplete");
            }
            Task::none()
        }
        Message::App(message) if matches!(state.phase, Phase::Ready) => {
            app::update_with_status_scroll(&mut state.app, message).map(Message::App)
        }
        Message::App(app::Message::SystemAppearance(appearance))
            if matches!(state.phase, Phase::Loading | Phase::Failed(_)) =>
        {
            // Preference changes only update in-memory appearance. Keep every
            // provider task and other application message behind font readiness.
            app::update(&mut state.app, app::Message::SystemAppearance(appearance))
                .map(Message::App)
        }
        Message::FontsLoaded(result) if matches!(state.phase, Phase::Loading) => {
            // Receipt of the result means all font work and its write lock have
            // finished. Join only here; window close must never wait for a scan.
            let joined = state.worker.take().map_or(Ok(()), |worker| {
                worker
                    .join()
                    .map_err(|_| "The font loader stopped unexpectedly".to_owned())
            });
            match result.and(joined) {
                Ok(()) => {
                    state.phase = Phase::Ready;
                    state
                        .deferred_boot
                        .take()
                        .unwrap_or_else(Task::none)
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
            // A close observed by the loading subscription can arrive after
            // font completion. Preserve the normal provider cleanup path.
            app::update_with_status_scroll(
                &mut state.app,
                app::Message::WindowCloseRequested(window),
            )
            .map(Message::App)
        }
        Message::Close(window) => {
            state.phase = Phase::Closing;
            state.deferred_boot = None;
            // No provider task has run yet. The font reader owns no subprocess
            // or durable state; normal application exit ends this process and
            // its reader thread. Do not use spawn_blocking: executor shutdown
            // would wait for an unfinished font scan.
            iced::window::close(window)
        }
        Message::Pulse if matches!(state.phase, Phase::Loading) => {
            state.pulse = (state.pulse + 1) % 8;
            Task::none()
        }
        _ => Task::none(),
    }
}

pub fn title(state: &State) -> String {
    match &state.phase {
        Phase::Loading => "Centeral - Starting".into(),
        Phase::Ready => "Centeral".into(),
        Phase::Failed(error) => format!("Centeral - {error}; close to exit"),
        Phase::Closing => "Centeral - Closing".into(),
    }
}

fn clean_welcome(state: &State) -> bool {
    matches!(state.phase, Phase::Ready) && clean_welcome_app(&state.app)
}

fn clean_welcome_app(app: &app::State) -> bool {
    matches!(app.screen, app::Screen::Welcome)
        && app.public_key.is_empty()
        && app.service_runtime.is_none()
        && !app.service_starting
        && app.swarm.is_none()
        && !app.swarm_starting
        && app.pending_operation.is_none()
        && app.pending_destructive.is_none()
        && app.modal.is_none()
        && app.modal_error.is_none()
        && app.status.is_none()
        && app.restore_seed_input.is_empty()
        && app.invite_code_input.is_empty()
}

pub fn theme(state: &State) -> Theme {
    app::theme(&state.app)
}

pub fn view(state: &State) -> Element<'_, Message> {
    if matches!(state.phase, Phase::Ready) {
        return app::view(&state.app).map(Message::App);
    }

    // Keep this whole branch free of text, icon fonts, editors and tooltips:
    // their first layout would wait on the very same global font initializer.
    // The bundled caption is outlined paths, with no SVG text or font references.
    let palette = theme(state).palette();
    if matches!(state.phase, Phase::Failed(_)) {
        return failure_view(palette);
    }
    let color = palette.text;
    let size = if matches!(state.phase, Phase::Loading) && !state.app.reduced_motion {
        60.0 + f32::from(state.pulse.min(8 - state.pulse))
    } else {
        64.0
    };
    let mark = iced::widget::container(app::logo_mark(color, size).map(Message::App))
        .center_x(64)
        .center_y(64);
    let content: Element<'_, Message> = if matches!(state.phase, Phase::Loading) {
        use iced::widget::svg;
        use std::sync::OnceLock;

        static CAPTION: OnceLock<svg::Handle> = OnceLock::new();
        let caption = svg(CAPTION
            .get_or_init(|| {
                svg::Handle::from_memory(include_bytes!("../assets/startup-caption.svg"))
            })
            .clone())
        .width(218)
        .height(32)
        .style(|theme: &Theme, _| svg::Style {
            color: Some(theme.palette().text),
        });
        iced::widget::column![mark, caption]
            .spacing(16)
            .align_x(iced::Center)
            .into()
    } else {
        mark.into()
    };
    iced::widget::container(content)
        .center_x(iced::Fill)
        .center_y(iced::Fill)
        .into()
}

// Only rectangles are used here: even the close symbol must render without
// acquiring the font system whose initialization may have failed.
fn failure_view(palette: iced::theme::Palette) -> Element<'static, Message> {
    use iced::widget::{Space, button, column, container, row};

    let color = palette.text;
    let bar = move |width, height| {
        container(Space::new())
            .width(width)
            .height(height)
            .style(move |_| iced::widget::container::Style {
                background: Some(color.into()),
                ..Default::default()
            })
    };
    let error = container(column![bar(6.0, 22.0), bar(6.0, 6.0)].spacing(6))
        .center_x(64)
        .center_y(64)
        .style(move |_| iced::widget::container::Style {
            border: iced::Border {
                color,
                width: 3.0,
                radius: 12.0.into(),
            },
            ..Default::default()
        });
    let cross = column((0_u8..11).map(|line| {
        let inset = f32::from(line.min(10 - line) * 2);
        let span = 24.0 - 2.0 * inset;
        let strokes: Element<'_, Message> = if span <= 8.0 {
            bar(span, 2.0).into()
        } else {
            row![bar(4.0, 2.0), Space::new().width(span - 8.0), bar(4.0, 2.0)].into()
        };
        row![
            Space::new().width(inset),
            strokes,
            Space::new().width(inset)
        ]
        .into()
    }));
    let close = app::keyboard::keyboard_control(
        "centeral-startup-close",
        Some(Message::CloseRequested),
        // Keep the keyboard focus ring outside the button's own visible frame.
        container(
            button(container(cross).center_x(iced::Fill).center_y(iced::Fill))
                .width(48)
                .height(48)
                .padding(0)
                .on_press(Message::CloseRequested)
                .style(move |_, status| iced::widget::button::Style {
                    background: Some(palette.background.into()),
                    text_color: color,
                    border: iced::Border {
                        color,
                        width: if matches!(
                            status,
                            iced::widget::button::Status::Hovered
                                | iced::widget::button::Status::Pressed
                        ) {
                            3.0
                        } else {
                            2.0
                        },
                        radius: 6.0.into(),
                    },
                    ..Default::default()
                }),
        )
        .padding(4),
    );
    app::keyboard::navigation(
        None,
        container(column![error, close].spacing(16).align_x(iced::Center))
            .center_x(iced::Fill)
            .center_y(iced::Fill),
    )
}

pub fn subscription(state: &State) -> Subscription<Message> {
    if matches!(state.phase, Phase::Ready) {
        let capture = if state.capture == CapturePhase::Armed {
            iced::event::listen_raw(|event, _, window| match event {
                iced::Event::Window(iced::window::Event::RedrawRequested(_)) => {
                    Some(Message::OwnWelcomeFrame(window))
                }
                _ => None,
            })
        } else {
            Subscription::none()
        };
        return Subscription::batch([app::subscription(&state.app).map(Message::App), capture]);
    }

    let appearance = if matches!(state.phase, Phase::Loading | Phase::Failed(_)) {
        Subscription::run(app::system_preference_stream).map(Message::App)
    } else {
        Subscription::none()
    };
    let pulse = if matches!(state.phase, Phase::Loading) && !state.app.reduced_motion {
        iced::time::every(std::time::Duration::from_millis(150)).map(|_| Message::Pulse)
    } else {
        Subscription::none()
    };
    Subscription::batch([
        iced::window::close_requests().map(Message::Close),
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
        pulse,
        appearance,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{FutureExt, StreamExt};
    use iced_runtime::{Action, clipboard, task, window};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn pending() -> (State, Arc<AtomicUsize>) {
        let started = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&started);
        let deferred_boot = Task::perform(
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                app::Message::Poll
            },
            |message| message,
        );
        (
            State {
                app: app::tests::empty_state(),
                phase: Phase::Loading,
                deferred_boot: Some(deferred_boot),
                worker: None,
                pulse: 0,
                capture: CapturePhase::Disabled,
                capture_output: None,
                surface_capture: false,
            },
            started,
        )
    }

    fn immediate_actions(task: Task<Message>) -> Vec<Action<Message>> {
        let Some(actions) = task::into_stream(task) else {
            return Vec::new();
        };
        actions
            .collect::<Vec<_>>()
            .now_or_never()
            .expect("the test task must complete without external work")
    }

    #[test]
    fn owned_welcome_capture_refuses_other_state_and_dispatches_once_with_normal_close() {
        let window = iced::window::Id::unique();
        let (mut state, _) = pending();
        state.phase = Phase::Ready;
        state.capture = CapturePhase::Armed;
        state.app.screen = app::Screen::Dashboard;
        assert!(immediate_actions(update(&mut state, Message::OwnWelcomeFrame(window))).is_empty());
        assert_eq!(state.capture, CapturePhase::Finished);

        state.capture = CapturePhase::Armed;
        state.app.screen = app::Screen::Welcome;
        state.app.public_key = "saved-account".into();
        assert!(immediate_actions(update(&mut state, Message::OwnWelcomeFrame(window))).is_empty());
        assert_eq!(state.capture, CapturePhase::Finished);

        state.capture = CapturePhase::Armed;
        state.app.public_key.clear();
        state.app.status = Some(("private account error".into(), true));
        assert!(immediate_actions(update(&mut state, Message::OwnWelcomeFrame(window))).is_empty());
        assert_eq!(state.capture, CapturePhase::Finished);

        state.capture = CapturePhase::Armed;
        state.app.status = None;
        assert!(clean_welcome(&state));
        let capture = update(&mut state, Message::OwnWelcomeFrame(window));
        assert_eq!(state.capture, CapturePhase::Requested(window));
        let mut actions = task::into_stream(capture).expect("one screenshot action");
        assert!(matches!(
            actions.next().now_or_never().flatten(),
            Some(Action::Window(window::Action::Screenshot(id, _))) if id == window
        ));
        assert!(immediate_actions(update(&mut state, Message::OwnWelcomeFrame(window))).is_empty());
        assert!(
            immediate_actions(update(
                &mut state,
                Message::App(app::Message::AppSearchChanged(
                    "must remain unchanged".into()
                ))
            ))
            .is_empty()
        );
        assert!(state.app.app_search.is_empty());
        let close = update(&mut state, Message::Close(window));
        assert_eq!(state.capture, CapturePhase::Finished);
        assert!(immediate_actions(close).iter().any(|action| {
            matches!(action, Action::Window(window::Action::Close(id)) if *id == window)
        }));
        assert!(immediate_actions(update(&mut state, Message::OwnWelcomeFrame(window))).is_empty());
    }

    #[test]
    fn owned_surface_requires_ready_window_and_rejects_late_binding_after_close() {
        let window = iced::window::Id::unique();
        let other = iced::window::Id::unique();
        let (mut state, _) = pending();
        state.surface_capture = true;
        state.capture = CapturePhase::Armed;
        assert!(immediate_actions(update(&mut state, Message::OwnWelcomeFrame(window))).is_empty());
        assert_eq!(state.capture, CapturePhase::Armed);
        state.phase = Phase::Ready;
        let run = update(&mut state, Message::OwnWelcomeFrame(window));
        let mut actions = task::into_stream(run).expect("one live window-handle action");
        assert!(matches!(actions.next().now_or_never().flatten(),
            Some(Action::Window(window::Action::Run(id, _))) if id == window));
        assert_eq!(state.capture, CapturePhase::Requested(window));
        assert!(
            immediate_actions(update(
                &mut state,
                Message::OwnWelcomeSurfaceReady(other, Some("other".into()))
            ))
            .is_empty()
        );
        assert_eq!(state.capture, CapturePhase::Requested(window));
        assert!(
            immediate_actions(update(
                &mut state,
                Message::App(app::Message::AppSearchChanged("blocked".into()))
            ))
            .is_empty()
        );
        assert!(state.app.app_search.is_empty());
        let close = update(&mut state, Message::Close(window));
        assert_eq!(state.capture, CapturePhase::Finished);
        assert!(
            immediate_actions(close)
                .iter()
                .any(|action| matches!(action,
            Action::Window(window::Action::Close(id)) if *id == window))
        );
        assert!(
            immediate_actions(update(
                &mut state,
                Message::OwnWelcomeSurfaceReady(window, Some("late".into()))
            ))
            .is_empty()
        );
    }

    #[test]
    fn owned_surface_failure_receipt_is_not_black_pixel_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let rgba = directory.path().join("owned.rgba");
        let receipt = directory.path().join("owned.json");
        let output = CaptureOutput {
            rgba: std::fs::File::create(&rgba).unwrap(),
            receipt: std::fs::File::create(&receipt).unwrap(),
        };
        output
            .save_surface(Err(iced_wgpu::owned_surface::Failure {
                stage: "mapping_wait",
                reason: "copy submitted; completion unqualified".into(),
                configuration: None,
            }))
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_slice(&std::fs::read(receipt).unwrap()).unwrap();
        assert_eq!(result["status"], "owned_welcome_surface_incomplete");
        assert_eq!(result["mapping_completed"], false);
        assert_eq!(result["stage"], "mapping_wait");
        assert!(result.get("nonblack_pixels").is_none());
        assert_eq!(std::fs::metadata(rgba).unwrap().len(), 0);
    }

    #[test]
    fn owned_welcome_refusal_preserves_app_completion_and_pending_appearance() {
        let (mut state, _) = pending();
        state.phase = Phase::Ready;
        state.capture = CapturePhase::Armed;
        state.app.screen = app::Screen::Dashboard;
        state.app.pending_operation = Some("fixture operation");
        let effect = update(
            &mut state,
            Message::App(app::Message::AsyncFinished(
                Err("fixture completion".into()),
            )),
        );
        let mut effects = task::into_stream(effect).expect("dashboard feedback scroll action");
        // Widget operations await their runtime reply; inspect the yielded action
        // rather than requiring the entire response-bearing task to be complete.
        let first = effects
            .next()
            .now_or_never()
            .flatten()
            .expect("one immediately yielded widget operation");
        assert!(matches!(&first, Action::Widget(_)));
        // The operation owns the channel sender. Dropping it lets the task end
        // without pretending that a widget tree executed the scroll operation.
        drop(first);
        assert!(matches!(effects.next().now_or_never(), Some(None)));
        assert_eq!(state.capture, CapturePhase::Finished);
        assert_eq!(state.app.pending_operation, None);
        assert_eq!(state.app.status, Some(("fixture completion".into(), false)));

        for phase in [Phase::Loading, Phase::Ready] {
            let (mut state, _) = pending();
            state.phase = phase;
            state.capture = CapturePhase::Armed;
            state.app.theme_mode = app::ThemeMode::System;
            let accent = iced::Color::from_rgb8(20, 90, 160);
            let appearance = app::tests::appearance_fixture(true, true, true, accent);
            let _ = update(&mut state, Message::App(appearance));
            assert_eq!(state.capture, CapturePhase::Armed);
            assert!(state.app.system_dark);
            assert!(state.app.high_contrast);
            assert!(state.app.reduced_motion);
            assert_eq!(state.app.accent, accent);
        }
    }

    async fn complete<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(1), future)
            .await
            .expect("test actions must finish after their in-memory replies")
    }

    #[test]
    fn loading_appearance_updates_preferences_without_starting_provider_work() {
        let (mut state, started) = pending();
        state.app.theme_mode = app::ThemeMode::Light;
        state.app.reduced_motion = false;
        state.app.page_transition = 0.25;
        state.app.navigation_transition = 0.5;
        let accent = iced::Color::from_rgb8(20, 90, 160);
        let appearance = app::tests::appearance_fixture(true, true, true, accent);
        assert!(immediate_actions(update(&mut state, Message::App(appearance))).is_empty());
        assert!(state.app.system_dark);
        assert!(state.app.high_contrast);
        assert!(state.app.reduced_motion);
        assert_eq!(state.app.accent, accent);
        assert_eq!(state.app.page_transition, 1.0);
        assert_eq!(state.app.navigation_transition, 1.0);
        assert_eq!(state.app.theme_mode, app::ThemeMode::Light);
        assert_eq!(theme(&state).palette().background, iced::Color::WHITE);
        assert_eq!(theme(&state).palette().text, iced::Color::BLACK);

        // Even queued non-appearance messages cannot cross the loading boundary.
        for message in [
            app::Message::Poll,
            app::Message::PeerPoll,
            app::Message::RetryRuntime,
            app::Message::ThemeChanged(app::ThemeMode::Dark),
            app::Message::AppSearchChanged("must stay deferred".into()),
        ] {
            assert!(immediate_actions(update(&mut state, Message::App(message))).is_empty());
        }
        assert_eq!(state.app.theme_mode, app::ThemeMode::Light);
        assert!(state.app.app_search.is_empty());
        assert!(state.deferred_boot.is_some());
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert!(!state.app.service_starting);
        assert!(!state.app.swarm_starting);
        assert!(state.app.service_runtime.is_none());
        assert!(state.app.swarm.is_none());

        assert!(
            immediate_actions(update(
                &mut state,
                Message::FontsLoaded(Err("font fixture failed".into()))
            ))
            .is_empty()
        );
        state.app.theme_mode = app::ThemeMode::System;
        let failed_accent = iced::Color::from_rgb8(80, 120, 30);
        let appearance = app::tests::appearance_fixture(true, false, false, failed_accent);
        assert!(immediate_actions(update(&mut state, Message::App(appearance))).is_empty());
        assert!(!state.app.high_contrast);
        assert!(!state.app.reduced_motion);
        assert_eq!(state.app.accent, failed_accent);
        // Startup uses the authored workspace palette while preserving the
        // system accent; high-contrast overrides were checked above.
        let palette = theme(&state).palette();
        assert_eq!(palette.background, iced::Color::from_rgb8(0x10, 0x1b, 0x20));
        assert_eq!(palette.text, iced::Color::from_rgb8(0xe7, 0xf0, 0xef));
        assert_eq!(palette.primary, failed_accent);
        assert!(state.deferred_boot.is_none());
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert!(!state.app.service_starting);
        assert!(!state.app.swarm_starting);
        assert!(state.app.service_runtime.is_none());
        assert!(state.app.swarm.is_none());

        let window = iced::window::Id::unique();
        let close = immediate_actions(update(&mut state, Message::Close(window)));
        assert!(
            matches!(close.as_slice(), [Action::Window(window::Action::Close(id))] if *id == window)
        );
        let ignored = app::tests::appearance_fixture(false, true, true, accent);
        assert!(immediate_actions(update(&mut state, Message::App(ignored))).is_empty());
        assert!(state.app.system_dark);
        assert!(!state.app.high_contrast);
        assert!(!state.app.reduced_motion);
        assert_eq!(state.app.accent, failed_accent);
        assert_eq!(started.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn loading_close_keeps_late_success_from_starting_provider_work() {
        let (mut state, started) = pending();
        let window = iced::window::Id::unique();
        let actions = immediate_actions(update(&mut state, Message::Close(window)));
        assert!(
            matches!(actions.as_slice(), [Action::Window(window::Action::Close(id))] if *id == window)
        );

        let late = immediate_actions(update(&mut state, Message::FontsLoaded(Ok(()))));
        assert!(
            late.is_empty(),
            "late completion must not dispatch deferred work"
        );
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(title(&state), "Centeral - Closing");
    }

    #[test]
    fn loading_failure_never_starts_provider_work() {
        let (mut state, started) = pending();
        let error = "font reader fixture failed";
        let actions =
            immediate_actions(update(&mut state, Message::FontsLoaded(Err(error.into()))));
        assert!(actions.is_empty());
        assert!(title(&state).contains(error));
        assert!(immediate_actions(update(&mut state, Message::FontsLoaded(Ok(())))).is_empty());

        let window = iced::window::Id::unique();
        let close = immediate_actions(update(&mut state, Message::Close(window)));
        assert!(
            matches!(close.as_slice(), [Action::Window(window::Action::Close(id))] if *id == window)
        );
        assert_eq!(started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_view_close_is_reachable_by_keyboard_and_pointer() {
        use iced::advanced::renderer::Headless;
        use iced::advanced::widget::Id;
        use iced::advanced::widget::operation::{Focusable, Operation};
        use iced::keyboard::{self as keys, key};
        use iced::{Point, Rectangle, Renderer, Size, mouse};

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

        let mut renderer =
            <Renderer as Headless>::new(iced::Font::default(), 16.0.into(), Some("tiny-skia"))
                .await
                .expect("the existing CPU renderer supports failed-view widget tests");
        fn capture(renderer: &mut Renderer, theme: &Theme, name: &str) {
            use std::io::Write as _;
            // An optional, pre-created artifact directory owned by this test run.
            // This is never read by the application or its startup worker.
            let Some(directory) = std::env::var_os("CENTERAL_STARTUP_TEST_CAPTURE_DIR") else {
                return;
            };
            let pixels = renderer.screenshot(Size::new(520, 480), 1.0, theme.palette().background);
            assert_eq!(pixels.len(), 520 * 480 * 4);
            let path = std::path::PathBuf::from(directory)
                .join(format!("provider-failed-{name}-520x480.rgba"));
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .expect("the test capture path must be fresh and owned by this run")
                .write_all(&pixels)
                .expect("write the actual offscreen RGBA pixels");
        }

        let size = Size::new(520.0, 480.0);
        for (mode, high_contrast, appearance) in [
            (app::ThemeMode::Light, false, "light"),
            (app::ThemeMode::Dark, false, "dark"),
            (app::ThemeMode::Light, true, "light-high-contrast"),
            (app::ThemeMode::Dark, true, "dark-high-contrast"),
        ] {
            let (mut state, started) = pending();
            state.app.theme_mode = mode;
            state.app.high_contrast = high_contrast;
            assert!(
                immediate_actions(update(
                    &mut state,
                    Message::FontsLoaded(Err("failed view fixture".into()))
                ))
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
                if activation == Some(key::Named::Enter) {
                    capture(&mut renderer, &actual_theme, &format!("{appearance}-idle"));
                }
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
                    assert_eq!(id, &Id::new("centeral-startup-close"));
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
                assert!(matches!(messages.as_slice(), [Message::CloseRequested]));
                let mut controls = Controls::default();
                ui.operate(&renderer, &mut controls);
                assert_eq!(controls.0.len(), 1);
                assert_eq!(controls.0[0].0, Id::new("centeral-startup-close"));
                assert!(controls.0[0].2);
                if activation == Some(key::Named::Enter) {
                    ui.draw(
                        &mut renderer,
                        &actual_theme,
                        &iced::advanced::renderer::Style {
                            text_color: actual_theme.palette().text,
                        },
                        mouse::Cursor::Unavailable,
                    );
                    capture(
                        &mut renderer,
                        &actual_theme,
                        &format!("{appearance}-focused"),
                    );
                }
            }
            assert_eq!(started.load(Ordering::SeqCst), 0);
            assert!(state.deferred_boot.is_none());
        }
    }

    #[tokio::test]
    async fn failed_close_button_keeps_late_success_from_starting_provider_work() {
        let (mut state, started) = pending();
        assert!(immediate_actions(update(&mut state, Message::CloseRequested)).is_empty());
        assert!(state.deferred_boot.is_some());
        assert!(
            immediate_actions(update(
                &mut state,
                Message::FontsLoaded(Err("font reader fixture failed".into()))
            ))
            .is_empty()
        );
        assert!(state.deferred_boot.is_none());

        // Resolve the same window query used by pointer and keyboard activation.
        // No window action is dispatched to the OS by this regression.
        let mut query = task::into_stream(update(&mut state, Message::CloseRequested))
            .expect("the failed-state close control must resolve its window");
        let Action::Window(window::Action::GetLatest(channel)) =
            complete(query.next()).await.expect("window query")
        else {
            panic!("the close control must use the current window");
        };
        assert!(query.next().now_or_never().is_none());
        assert!(immediate_actions(update(&mut state, Message::FontsLoaded(Ok(())))).is_empty());
        assert!(matches!(state.phase, Phase::Failed(_)));
        let window = iced::window::Id::unique();
        channel.send(Some(window)).unwrap();
        let Action::Output(close) = complete(query.next()).await.expect("close message") else {
            panic!("window lookup must deliver the existing close message");
        };
        assert!(matches!(&close, Message::Close(id) if *id == window));
        assert!(complete(query.next()).await.is_none());
        let terminal = immediate_actions(update(&mut state, close));
        assert!(
            matches!(terminal.as_slice(), [Action::Window(window::Action::Close(id))] if *id == window)
        );
        assert!(matches!(state.phase, Phase::Closing));
        assert!(immediate_actions(update(&mut state, Message::FontsLoaded(Ok(())))).is_empty());
        assert!(immediate_actions(update(&mut state, Message::CloseRequested)).is_empty());
        assert!(state.deferred_boot.is_none());
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert!(!state.app.service_starting);
        assert!(!state.app.swarm_starting);
        assert!(state.app.service_runtime.is_none());
        assert!(state.app.swarm.is_none());
    }

    #[tokio::test]
    async fn queued_loading_close_after_success_preserves_provider_cleanup() {
        let (mut state, started) = pending();
        // Synthetic ownership requires the real Provider clipboard-cleanup
        // handshake. These actions are inspected, never sent to the OS.
        state.app.sensitive_clipboard_hash = Some([1; 32]);
        state.app.sensitive_clipboard_generation = 7;
        // Iced tasks deliberately yield before producing their output. Drive
        // those scheduler turns while keeping every OS-facing action synthetic.
        let boot = complete(
            task::into_stream(update(&mut state, Message::FontsLoaded(Ok(()))))
                .expect("font readiness must release the deferred boot task")
                .collect::<Vec<_>>(),
        )
        .await;
        assert!(matches!(
            boot.as_slice(),
            [Action::Output(Message::App(app::Message::Poll))]
        ));
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert!(immediate_actions(update(&mut state, Message::FontsLoaded(Ok(())))).is_empty());

        let window = iced::window::Id::unique();
        let mut close = task::into_stream(update(&mut state, Message::Close(window)))
            .expect("ordinary Provider cleanup must wait for its clipboard read");
        let first = complete(close.next()).await.expect("clipboard read action");
        let Action::Clipboard(clipboard::Action::Read { channel, .. }) = first else {
            panic!("close bypassed ordinary Provider clipboard cleanup");
        };
        assert!(close.next().now_or_never().is_none());
        channel
            .send(Some("unrelated clipboard fixture".into()))
            .unwrap();
        let Action::Output(response) = complete(close.next()).await.expect("clipboard completion")
        else {
            panic!("cleanup must deliver the Provider completion");
        };
        assert!(
            matches!(&response, Message::App(app::Message::SensitiveClipboardShutdownContents { window: id, .. }) if *id == window)
        );
        assert!(
            complete(close.next()).await.is_none(),
            "cleanup must not emit extra actions after its clipboard response"
        );
        let terminal = immediate_actions(update(&mut state, response));
        assert!(
            matches!(terminal.as_slice(), [Action::Window(window::Action::Close(id))] if *id == window)
        );
        assert!(state.app.sensitive_clipboard_hash.is_none());
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }
}
