#![forbid(unsafe_code)]

//! Windows lifecycle adapter for the shared encoder, WebRTC and input runtime.

use crate::backend::{BoxFuture, StartContext};
use crate::host_platform::{
    BoxedInputSink, FrameSource, HostPlatform, PlatformStartFailure, StartedPlatform,
};
use crate::input::InputGrants;
use crate::types::RawFrame;
use crate::windows_capture::{CaptureBinding, CaptureSession, LatestFrames, SourceChoice};
use crate::windows_input::WindowsInput;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

struct WindowsFrames(Arc<LatestFrames>);

impl FrameSource for WindowsFrames {
    fn wait_latest(&self, timeout: Duration) -> Result<Option<RawFrame>, String> {
        self.0
            .wait_latest(timeout)
            .map(|frame| frame.map(|frame| frame.into_shared()))
    }
}

struct WindowsOwner {
    capture: Option<CaptureSession>,
    closing: Option<JoinHandle<(CaptureSession, Result<(), String>)>>,
    lost_owner: Option<String>,
}

impl HostPlatform for WindowsOwner {
    fn check_current(&mut self) -> Result<(), String> {
        if let Some(error) = &self.lost_owner {
            return Err(error.clone());
        }
        if self.closing.is_some() {
            return Err("Desktop capture is stopping".into());
        }
        self.capture
            .as_mut()
            .ok_or("Desktop capture owner is unavailable")?
            .check_current()
    }

    fn request_stop(&mut self) {
        if let Some(capture) = self.capture.as_mut() {
            // CaptureSession retains the error and handle; close returns its outcome.
            let _ = capture.request_stop();
        }
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if let Some(error) = &self.lost_owner {
                return Err(error.clone());
            }
            if let Some(capture) = &self.capture {
                if capture.is_quiescent() {
                    return capture
                        .shutdown_error()
                        .map_or(Ok(()), |error| Err(error.to_owned()));
                }
            }
            if self.closing.is_none() {
                let Some(mut capture) = self.capture.take() else {
                    return Err("Desktop capture cleanup owner is unavailable".into());
                };
                self.closing = Some(tokio::task::spawn_blocking(move || {
                    let result = capture.stop_with_timeout(Duration::from_secs(2));
                    (capture, result)
                }));
            }
            // Keep the JoinHandle in self while awaiting so cancellation is resumable.
            let joined = self
                .closing
                .as_mut()
                .expect("the close job was retained")
                .await;
            self.closing = None;
            match joined {
                Ok((capture, result)) => {
                    self.capture = Some(capture);
                    result
                }
                Err(error) => {
                    let message = format!("Windows capture cleanup worker failed: {error}");
                    self.lost_owner = Some(message.clone());
                    Err(message)
                }
            }
        })
    }

    fn is_quiescent(&self) -> bool {
        self.lost_owner.is_none()
            && self.closing.is_none()
            && self
                .capture
                .as_ref()
                .is_some_and(CaptureSession::is_quiescent)
    }
}

/// binding and choice must come from the current local WindowsSourceCatalog.
pub async fn start_platform(
    context: &StartContext,
    binding: CaptureBinding,
    choice: SourceChoice,
) -> Result<StartedPlatform, PlatformStartFailure> {
    if binding.account_id != context.provider.account_id
        || binding.generation != context.provider.generation
    {
        return Err(
            "Desktop source selection belongs to another account lifetime"
                .to_owned()
                .into(),
        );
    }
    if *context.stop.borrow() {
        return Err("Desktop sharing was canceled".to_owned().into());
    }

    // Native startup is owned and joined even if the local stop flag changes meanwhile.
    let expected = binding.clone();
    let capture = tokio::task::spawn_blocking(move || CaptureSession::start(binding, choice))
        .await
        .map_err(|error| {
            let message = format!(
                "Windows capture start worker failed; native cleanup is unconfirmed: {error}"
            );
            PlatformStartFailure {
                message: message.clone(),
                cleanup: Some(Box::new(WindowsOwner {
                    capture: None,
                    closing: None,
                    lost_owner: Some(message),
                })),
            }
        })?
        .map_err(PlatformStartFailure::from)?;
    let frames: Arc<dyn FrameSource> = Arc::new(WindowsFrames(capture.frames.clone()));
    let mut owner = WindowsOwner {
        capture: Some(capture),
        closing: None,
        lost_owner: None,
    };
    if *context.stop.borrow() {
        owner.request_stop();
        return Err(PlatformStartFailure {
            message: "Desktop sharing was canceled".into(),
            cleanup: Some(Box::new(owner)),
        });
    }
    let input = if context.want_control {
        let result = owner
            .capture
            .as_ref()
            .expect("capture was retained")
            .approve_primary_display_control()
            .and_then(|grant| WindowsInput::new(grant, expected));
        match result {
            Ok(sink) => Some(BoxedInputSink::new(sink)),
            Err(message) => {
                owner.request_stop();
                return Err(PlatformStartFailure {
                    message,
                    cleanup: Some(Box::new(owner)),
                });
            }
        }
    } else {
        None
    };
    Ok(StartedPlatform {
        owner: Box::new(owner),
        frames,
        input,
        grants: InputGrants {
            pointer: context.want_control,
            keyboard: context.want_control,
        },
    })
}
