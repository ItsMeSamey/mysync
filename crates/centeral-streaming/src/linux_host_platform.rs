#![forbid(unsafe_code)]

use crate::backend::{BoxFuture, StartContext};
use crate::capture_buffer::{CaptureLimits, LatestFrames};
use crate::host_platform::{
    BoxedInputSink, FrameSource, HostPlatform, PlatformStartFailure, StartedPlatform,
};
use crate::input::InputGrants;
use crate::input_linux::PortalInputSink;
use crate::linux_capture::{
    CaptureStatus, CaptureWorker, PortalSelection, select_desktop_with_control,
};
use crate::portal_lifecycle::{PortalState, SelectionError};
use crate::types::RawFrame;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::JoinHandle;

struct LinuxFrames(LatestFrames);

impl FrameSource for LinuxFrames {
    fn wait_latest(&self, timeout: Duration) -> Result<Option<RawFrame>, String> {
        Ok(self.0.wait_latest(timeout))
    }
}

#[derive(Default)]
struct LinuxPlatform {
    selection: Option<PortalSelection>,
    pending_selection: Option<SelectionError>,
    capture: Option<CaptureWorker>,
    joining: Option<JoinHandle<Result<(), String>>>,
}

impl LinuxPlatform {
    fn failure(self, message: String) -> PlatformStartFailure {
        PlatformStartFailure {
            message,
            cleanup: Some(Box::new(self)),
        }
    }
}

impl HostPlatform for LinuxPlatform {
    fn check_current(&mut self) -> Result<(), String> {
        let selection = self
            .selection
            .as_ref()
            .ok_or("No current sharing permission")?;
        if !selection.permission_is_current() {
            return Err("Screen sharing permission ended".into());
        }
        let capture = self.capture.as_ref().ok_or("Desktop capture is closed")?;
        if !capture.input_geometry_validity().load(Ordering::Acquire) {
            return Err("The shared source changed size or stopped; select it again".into());
        }
        match capture.status() {
            CaptureStatus::Negotiating | CaptureStatus::Streaming { .. } => Ok(()),
            CaptureStatus::Stopped => Err("The shared source stopped".into()),
            CaptureStatus::Failed(error) => Err(error),
        }
    }

    fn request_stop(&mut self) {
        if let Some(capture) = &self.capture {
            capture.request_stop();
        }
    }

    fn close(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.request_stop();
            let mut errors = Vec::new();
            if let Some(capture) = self.capture.take() {
                self.joining = Some(tokio::task::spawn_blocking(move || capture.stop_and_join()));
            }
            if let Some(joining) = self.joining.as_mut() {
                let result = joining.await;
                self.joining = None;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => errors.push(error),
                    Err(_) => errors.push("Desktop capture join did not complete".into()),
                }
            }
            if let Some(selection) = &mut self.selection {
                match selection.close().await {
                    Ok(()) => self.selection = None,
                    Err(error) => errors.push(error),
                }
            }
            if let Some(selection) = &mut self.pending_selection {
                match selection.close_pending().await {
                    Ok(()) => self.pending_selection = None,
                    Err(error) => errors.push(error),
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        })
    }

    fn is_quiescent(&self) -> bool {
        self.capture.is_none()
            && self.joining.is_none()
            && self.selection.is_none()
            && self.pending_selection.is_none()
    }

    fn input_revoked_on_close(&self) -> bool {
        self.is_quiescent()
    }
}

/// The caller retains this future and forwards a failed owner's cleanup to the
/// shared runtime. Cancellation signals the existing portal request via stop.
pub async fn start_platform(
    context: &StartContext,
) -> Result<StartedPlatform, PlatformStartFailure> {
    if context.provider.account_id != context.binding.local_account || *context.stop.borrow() {
        return Err("The sharing account is no longer current"
            .to_string()
            .into());
    }
    let mut owner = LinuxPlatform::default();
    owner.selection = match select_desktop_with_control(
        context.binding.clone(),
        context.want_control,
        None,
        context.stop.clone(),
    )
    .await
    {
        Ok(selection) => Some(selection),
        Err(error) => {
            let message = error.message.clone();
            owner.pending_selection = Some(error);
            return Err(owner.failure(message));
        }
    };
    let selection = owner.selection.as_mut().expect("portal selection");
    let fd = match selection.take_remote_fd() {
        Ok(fd) => fd,
        Err(error) => return Err(owner.failure(error)),
    };
    let capture = match CaptureWorker::start(
        context.binding.clone(),
        fd,
        selection.node_id,
        CaptureLimits::default(),
    ) {
        Ok(capture) => capture,
        Err(error) => return Err(owner.failure(error)),
    };
    let geometry_valid = capture.input_geometry_validity();
    let frames: Arc<dyn FrameSource> = Arc::new(LinuxFrames(capture.frames.clone()));
    owner.capture = Some(capture);
    let control = selection.session.control();
    let granted = context.want_control
        && control.is_some()
        && selection.keyboard_granted
        && selection.pointer_granted
        && selection.logical_size.is_some();
    let input = if granted {
        let permission = selection.permission_changes();
        let admitted = Arc::new(move || {
            permission.has_changed().is_ok()
                && *permission.borrow() == PortalState::Active
                && geometry_valid.load(Ordering::Acquire)
        });
        let control = control.expect("checked RemoteDesktop input owner");
        let sink = match PortalInputSink::new(
            control.remote.clone(),
            control.session.clone(),
            selection.node_id,
            selection.logical_size.expect("checked logical geometry"),
            admitted,
        ) {
            Ok(sink) => sink,
            Err(error) => return Err(owner.failure(error)),
        };
        Some(BoxedInputSink::new(sink))
    } else {
        None
    };
    if *context.stop.borrow() {
        return Err(owner.failure("Screen sharing cancelled".into()));
    }
    Ok(StartedPlatform {
        owner: Box::new(owner),
        frames,
        input,
        grants: InputGrants {
            keyboard: granted,
            pointer: granted,
        },
    })
}
