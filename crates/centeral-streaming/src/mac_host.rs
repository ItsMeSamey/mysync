#![forbid(unsafe_code)]

use crate::backend::{BoxFuture, StartContext};
use crate::host_platform::{
    BoxedInputSink, FrameSource, HostPlatform, PlatformStartFailure, StartedPlatform,
};
use crate::input::{ControlBinding, InputGrants};
use crate::mac_capture::{
    CaptureBinding, MacCapture, MacCaptureOptions, MacFrames, MacSource, SourceIdentity, SourceRect,
};
use crate::mac_input::MacDisplayInputSink;
use crate::types::RawFrame;
use core_graphics::display::CGDisplay;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

const OBSERVATION_INTERVAL: Duration = Duration::from_millis(100);

impl FrameSource for MacFrames {
    fn wait_latest(&self, timeout: Duration) -> Result<Option<RawFrame>, String> {
        self.take_latest(timeout)
    }
}

#[derive(Default)]
struct NativeStatus {
    error: Option<String>,
    stopped: bool,
}

struct Ready {
    frames: MacFrames,
    input: Option<BoxedInputSink>,
    grants: InputGrants,
}

enum Command {
    Close(oneshot::Sender<Result<(), String>>),
}

/// One native worker owns prepare, start, repeated close attempts and the SCK
/// handle. No native completion wait blocks the async runtime or UI thread.
struct MacHostOwner {
    commands: Option<mpsc::SyncSender<Command>>,
    status: Arc<Mutex<NativeStatus>>,
    frames: Option<MacFrames>,
    worker: Option<thread::JoinHandle<Result<(), String>>>,
    joining: Option<JoinHandle<Result<(), String>>>,
    closing: Option<oneshot::Receiver<Result<(), String>>>,
    joined: bool,
    join_error: Option<String>,
}

impl MacHostOwner {
    fn begin_close(&mut self) -> Result<(), String> {
        if self.closing.is_some() || self.joined || self.joining.is_some() {
            return Ok(());
        }
        let (send, receive) = oneshot::channel();
        let Some(commands) = self.commands.as_ref() else {
            return Err("The macOS lifecycle command channel is closed".into());
        };
        match commands.try_send(Command::Close(send)) {
            Ok(()) => self.closing = Some(receive),
            Err(mpsc::TrySendError::Full(_)) => {
                return Err("A macOS lifecycle command is still pending".into());
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                // The retained thread must still be joined to classify its exit.
                self.begin_join();
            }
        }
        Ok(())
    }

    fn begin_join(&mut self) {
        if self.joining.is_none() {
            if let Some(worker) = self.worker.take() {
                self.joining = Some(tokio::task::spawn_blocking(move || {
                    worker
                        .join()
                        .map_err(|_| "The macOS capture worker panicked".to_owned())?
                }));
            }
        }
    }

    async fn close_owned(&mut self) -> Result<(), String> {
        self.request_stop();
        if let Some(error) = &self.join_error {
            return Err(error.clone());
        }
        self.begin_close()?;
        if let Some(closing) = self.closing.as_mut() {
            let result = closing.await;
            self.closing = None;
            match result {
                Ok(Ok(())) => self.begin_join(),
                Ok(Err(error)) => return Err(error),
                Err(_) => self.begin_join(),
            }
        }
        if let Some(joining) = self.joining.as_mut() {
            let result = joining.await;
            self.joining = None;
            match result {
                Ok(Ok(())) => {
                    self.joined = true;
                    self.commands = None;
                }
                Ok(Err(error)) => {
                    self.join_error = Some(error.clone());
                    return Err(error);
                }
                Err(error) => {
                    let error = format!("The macOS worker join did not complete: {error}");
                    self.join_error = Some(error.clone());
                    return Err(error);
                }
            }
        }
        if self.is_quiescent() {
            Ok(())
        } else {
            Err("macOS capture has not confirmed native stop and worker closure".into())
        }
    }
}

impl HostPlatform for MacHostOwner {
    fn check_current(&mut self) -> Result<(), String> {
        let status = self
            .status
            .lock()
            .map_err(|_| "The macOS lifecycle status is unavailable")?;
        if let Some(error) = &status.error {
            return Err(error.clone());
        }
        if status.stopped || self.frames.as_ref().is_none_or(|frames| !frames.is_open()) {
            return Err("macOS sharing has ended".into());
        }
        Ok(())
    }

    fn request_stop(&mut self) {
        if let Some(frames) = &self.frames {
            frames.stop_admission();
        }
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(self.close_owned())
    }

    fn is_quiescent(&self) -> bool {
        self.joined
            && self.status.lock().is_ok_and(|status| status.stopped)
            && self.worker.is_none()
            && self.joining.is_none()
            && self.closing.is_none()
    }
}

impl Drop for MacHostOwner {
    fn drop(&mut self) {
        // Normal teardown uses close() and retains this owner on failure.
        self.request_stop();
        self.commands = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub async fn start_platform(
    context: &StartContext,
    source: MacSource,
) -> Result<StartedPlatform, PlatformStartFailure> {
    let expected = CaptureBinding {
        account_id: context.provider.account_id.clone(),
        generation: context.provider.generation,
        endpoint: context.provider.endpoint.clone(),
    };
    if source.binding() != &expected {
        return Err("The macOS source belongs to an earlier provider lifetime"
            .to_owned()
            .into());
    }
    let options = capture_options(source.rect()).map_err(PlatformStartFailure::from)?;
    let control = ControlBinding {
        local_account: context.binding.local_account.clone(),
        remote_account: context.binding.remote_account.clone(),
        session_id: context.binding.session_id.clone(),
        generation: context.binding.generation,
    };
    let stop = context.stop.clone();
    let want_control = context.want_control;
    let status = Arc::new(Mutex::new(NativeStatus::default()));
    let worker_status = status.clone();
    let (commands, receive) = mpsc::sync_channel(1);
    let (ready_send, ready_receive) = oneshot::channel();
    let worker = thread::Builder::new()
        .name("centeral-mac-capture".into())
        .spawn(move || {
            native_worker(
                source,
                expected,
                options,
                control,
                want_control,
                stop,
                worker_status,
                receive,
                ready_send,
            )
        })
        .map_err(|error| {
            PlatformStartFailure::from(format!("Start macOS capture worker: {error}"))
        })?;
    let mut owner = MacHostOwner {
        commands: Some(commands),
        status,
        frames: None,
        worker: Some(worker),
        joining: None,
        closing: None,
        joined: false,
        join_error: None,
    };
    let ready = ready_receive.await;
    match ready {
        Ok(Ok(ready)) if !*context.stop.borrow() => {
            owner.frames = Some(ready.frames.clone());
            Ok(StartedPlatform {
                owner: Box::new(owner),
                frames: Arc::new(ready.frames),
                input: ready.input,
                grants: ready.grants,
            })
        }
        Ok(Ok(ready)) => {
            // No input was dispatched yet. Return the actual native cleanup owner.
            owner.frames = Some(ready.frames);
            drop(ready.input);
            Err(PlatformStartFailure {
                message: "macOS sharing was cancelled".into(),
                cleanup: Some(Box::new(owner)),
            })
        }
        Ok(Err(message)) => Err(PlatformStartFailure {
            message,
            cleanup: Some(Box::new(owner)),
        }),
        Err(_) => Err(PlatformStartFailure {
            message: "The macOS capture worker ended during startup".into(),
            cleanup: Some(Box::new(owner)),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn native_worker(
    source: MacSource,
    expected: CaptureBinding,
    options: MacCaptureOptions,
    control: ControlBinding,
    want_control: bool,
    stop: watch::Receiver<bool>,
    status: Arc<Mutex<NativeStatus>>,
    commands: mpsc::Receiver<Command>,
    ready: oneshot::Sender<Result<Ready, String>>,
) -> Result<(), String> {
    let mut capture = None;
    let initialization = (|| {
        if *stop.borrow() {
            return Err("macOS sharing was cancelled".to_owned());
        }
        capture = Some(MacCapture::prepare(source, &expected, options)?);
        let capture = capture.as_mut().ok_or("macOS capture preparation failed")?;
        if *stop.borrow() {
            return Err("macOS sharing was cancelled".to_owned());
        }
        capture.start()?;
        if *stop.borrow() {
            return Err("macOS sharing was cancelled".to_owned());
        }
        let input = if want_control {
            Some(BoxedInputSink::new(MacDisplayInputSink::for_capture(
                capture, &expected, control,
            )?))
        } else {
            None
        };
        Ok(Ready {
            frames: capture.frames(),
            input,
            grants: InputGrants {
                pointer: want_control,
                keyboard: want_control,
            },
        })
    })();
    if let Err(error) = &initialization {
        set_error(&status, error.clone());
    }
    if ready.send(initialization).is_err() {
        // Startup receiver disappeared; this worker still owns cleanup.
        close_native(&mut capture, &status)?;
        return Ok(());
    }
    loop {
        match commands.recv_timeout(OBSERVATION_INTERVAL) {
            Ok(Command::Close(reply)) => {
                let result = close_native(&mut capture, &status);
                let stopped = result.is_ok();
                let _ = reply.send(result);
                if stopped {
                    return Ok(());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                close_native(&mut capture, &status)?;
                return Ok(());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(capture) = capture.as_ref() {
                    if let Err(error) = check_capture_current(capture) {
                        set_error(&status, error);
                    }
                }
            }
        }
    }
}

fn check_capture_current(capture: &MacCapture) -> Result<(), String> {
    if !capture.is_active() {
        return Err("macOS paused or ended the selected capture".into());
    }
    if let SourceIdentity::Display { display_id } = capture.source().identity() {
        let display = CGDisplay::new(*display_id);
        let bounds = display.bounds();
        let expected = capture.source().rect();
        if !display.is_active()
            || !display.is_online()
            || display.is_asleep()
            || bounds.origin.x != expected.x
            || bounds.origin.y != expected.y
            || bounds.size.width != expected.width
            || bounds.size.height != expected.height
        {
            return Err("The shared display changed; choose its current layout again".into());
        }
    }
    Ok(())
}

fn close_native(
    capture: &mut Option<MacCapture>,
    status: &Arc<Mutex<NativeStatus>>,
) -> Result<(), String> {
    if let Some(capture) = capture.as_mut() {
        capture.stop()?;
        if !capture.is_stopped() {
            return Err("macOS has not confirmed capture stop".into());
        }
    }
    *capture = None;
    status
        .lock()
        .map_err(|_| "The macOS lifecycle status is unavailable")?
        .stopped = true;
    Ok(())
}

fn set_error(status: &Arc<Mutex<NativeStatus>>, error: String) {
    if let Ok(mut status) = status.lock() {
        if status.error.is_none() {
            status.error = Some(error);
        }
    }
}

fn capture_options(rect: &SourceRect) -> Result<MacCaptureOptions, String> {
    if !rect.width.is_finite() || !rect.height.is_finite() || rect.width < 2.0 || rect.height < 2.0
    {
        return Err("The selected source has invalid dimensions".into());
    }
    let (max_width, max_height) = if rect.width >= rect.height {
        (1920.0_f64, 1080.0_f64)
    } else {
        (1080.0, 1920.0)
    };
    let scale = (max_width / rect.width)
        .min(max_height / rect.height)
        .min(1.0);
    let width = (rect.width * scale).floor() as u32 & !1;
    let height = (rect.height * scale).floor() as u32 & !1;
    if width < 2 || height < 2 {
        return Err("The selected source is too narrow for streaming".into());
    }
    Ok(MacCaptureOptions {
        width,
        height,
        fps: 60,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_owner(
        commands: mpsc::SyncSender<Command>,
        status: Arc<Mutex<NativeStatus>>,
        worker: thread::JoinHandle<Result<(), String>>,
    ) -> MacHostOwner {
        MacHostOwner {
            commands: Some(commands),
            status,
            frames: None,
            worker: Some(worker),
            joining: None,
            closing: None,
            joined: false,
            join_error: None,
        }
    }

    #[tokio::test]
    async fn failed_native_close_retains_worker_for_retry() {
        let status = Arc::new(Mutex::new(NativeStatus::default()));
        let worker_status = status.clone();
        let (send, receive) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let Command::Close(reply) = receive
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| "missing first close".to_owned())?;
            let _ = reply.send(Err("native stop incomplete".into()));
            let Command::Close(reply) = receive
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| "missing retry close".to_owned())?;
            worker_status.lock().unwrap().stopped = true;
            let _ = reply.send(Ok(()));
            Ok(())
        });
        let mut owner = test_owner(send, status, worker);
        assert_eq!(
            owner.close_owned().await.unwrap_err(),
            "native stop incomplete"
        );
        assert!(owner.worker.is_some());
        assert!(!owner.is_quiescent());
        owner.close_owned().await.unwrap();
        assert!(owner.is_quiescent());
    }

    #[tokio::test]
    async fn cancelled_close_reuses_its_pending_reply_and_joins_once() {
        let status = Arc::new(Mutex::new(NativeStatus::default()));
        let worker_status = status.clone();
        let commands_seen = Arc::new(AtomicUsize::new(0));
        let worker_commands_seen = commands_seen.clone();
        let (send, receive) = mpsc::sync_channel(1);
        let (seen_send, seen_receive) = oneshot::channel();
        let (release_send, release_receive) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let Command::Close(reply) = receive
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| "missing close".to_owned())?;
            worker_commands_seen.fetch_add(1, Ordering::SeqCst);
            let _ = seen_send.send(());
            release_receive
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| "missing controlled completion".to_owned())?;
            worker_status.lock().unwrap().stopped = true;
            let _ = reply.send(Ok(()));
            Ok(())
        });
        let mut owner = test_owner(send, status, worker);
        let mut pending = Box::pin(owner.close_owned());
        tokio::select! {
            result = &mut pending => panic!("close unexpectedly completed: {result:?}"),
            result = seen_receive => result.unwrap(),
        }
        drop(pending);
        assert!(owner.closing.is_some());
        assert!(owner.worker.is_some());
        release_send.send(()).unwrap();
        owner.close_owned().await.unwrap();
        assert_eq!(commands_seen.load(Ordering::SeqCst), 1);
        assert!(owner.is_quiescent());
    }

    #[tokio::test]
    async fn disconnected_native_command_channel_still_joins_worker() {
        let status = Arc::new(Mutex::new(NativeStatus::default()));
        let worker_status = status.clone();
        let (send, receive) = mpsc::sync_channel::<Command>(1);
        let worker = thread::spawn(move || {
            drop(receive);
            worker_status.lock().unwrap().stopped = true;
            Ok(())
        });
        let mut owner = test_owner(send, status, worker);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !owner.worker.as_ref().unwrap().is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        owner.close_owned().await.unwrap();
        assert!(owner.is_quiescent());
    }

    #[test]
    fn source_size_fits_both_orientations_without_upscaling() {
        let landscape = capture_options(&SourceRect {
            x: 0.0,
            y: 0.0,
            width: 5120.0,
            height: 2880.0,
        })
        .unwrap();
        assert_eq!((landscape.width, landscape.height), (1920, 1080));
        let portrait = capture_options(&SourceRect {
            x: 0.0,
            y: 0.0,
            width: 2160.0,
            height: 3840.0,
        })
        .unwrap();
        assert_eq!((portrait.width, portrait.height), (1080, 1920));
        let small = capture_options(&SourceRect {
            x: 0.0,
            y: 0.0,
            width: 641.0,
            height: 481.0,
        })
        .unwrap();
        assert_eq!((small.width, small.height), (640, 480));
        assert!(
            capture_options(&SourceRect {
                x: 0.0,
                y: 0.0,
                width: f64::INFINITY,
                height: 100.0
            })
            .is_err()
        );
    }
}
