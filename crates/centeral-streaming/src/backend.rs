#![forbid(unsafe_code)]

use crate::types::{ProviderContext, ReceivedFrame, StreamBinding};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use tokio::sync::watch;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub can_host: bool,
    pub can_control: bool,
    pub uses_system_picker: bool,
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    Display,
    Window,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaptureSource {
    pub id: String,
    pub label: String,
    pub kind: CaptureKind,
    pub can_control: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sps_annex_b: Vec<u8>,
    pub pps_annex_b: Vec<u8>,
}

impl VideoFormat {
    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0
            || self.height == 0
            || self.width.max(self.height) > 3840
            || self.width.min(self.height) > 2160
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || self.fps == 0
            || self.fps > 60
            || self.sps_annex_b.is_empty()
            || self.pps_annex_b.is_empty()
            || self.sps_annex_b.len() > 4096
            || self.pps_annex_b.len() > 4096
        {
            return Err("Unsupported desktop video format".into());
        }
        Ok(())
    }
}

/// SDP is passed only inside the authenticated provider message, never logged.
#[derive(Clone, Serialize, Deserialize)]
pub struct Description {
    pub sdp: String,
    pub candidates: Vec<SocketAddr>,
}

impl std::fmt::Debug for Description {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Description")
            .field("sdp", &"<redacted>")
            .field("candidate_count", &self.candidates.len())
            .finish()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InputReleaseReport {
    pub released_keys: usize,
    pub released_buttons: usize,
    pub unreleased_keys: usize,
    pub unreleased_buttons: usize,
    pub unreleased_transient: usize,
    pub errors: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ControlCapabilities {
    pub committed_text: bool,
    pub key_repeat: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ShutdownReport {
    pub joined: bool,
    pub cleanup_pending: bool,
    pub input_release: Option<InputReleaseReport>,
    pub errors: Vec<String>,
}

/// Durations observed on one device; these are not end-to-end display latency.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MediaMetrics {
    pub capture_to_encode_us: Option<u64>,
    pub send_queue_age_us: Option<u64>,
    pub receive_to_decode_us: Option<u64>,
    pub dropped_frames: u64,
    /// Optional scalar-only transport observations; absent for older producers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::transport::TransportDiagnosticsMetrics>,
}

#[derive(Clone, Debug)]
pub enum MediaEvent {
    Connected,
    ControlReady(bool),
    Frame(ReceivedFrame),
    Format(VideoFormat),
    ControlPermission { permitted: bool, active: bool },
    InputReleased(InputReleaseReport),
    Metrics(MediaMetrics),
    Failed(String),
    Ended,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputAdmission {
    Accepted,
    NotReady,
    Closed(String),
}

pub struct StartContext {
    pub provider: ProviderContext,
    pub binding: StreamBinding,
    pub want_control: bool,
    /// Owned I/O for an explicitly selected, accepted Provider relay.
    /// None retains the direct WebRTC path.
    pub provider_route: Option<crate::transport::ProviderDatagramIo>,
    /// A fresh local catalogue choice. Linux instead shows its OS picker.
    pub source_id: Option<String>,
    /// The start future must observe this and complete cleanup before returning.
    /// Its owner never aborts or drops an in-progress platform picker.
    pub stop: watch::Receiver<bool>,
}

pub struct StartedHost {
    pub media: Box<dyn LiveMedia>,
    pub offer: Description,
    pub format: VideoFormat,
    pub control_permitted: bool,
    pub control_capabilities: ControlCapabilities,
}

pub struct StartedViewer {
    pub media: Box<dyn LiveMedia>,
    pub answer: Description,
}

/// Even a failed picker/start can own unfinished platform cleanup.
pub struct StartFailure {
    pub message: String,
    pub cleanup: Option<Box<dyn LiveMedia>>,
}

impl From<String> for StartFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            cleanup: None,
        }
    }
}

pub trait MediaBackend: Send + Sync + 'static {
    fn capabilities(&self) -> Capabilities;
    /// Drops matching source catalogue credentials after all catalogue jobs join.
    fn retire_context(&self, _provider: &ProviderContext) {}
    /// Inert input-release debt, retained independently of Provider credentials.
    fn cleanup_status(&self) -> Option<InputReleaseReport> {
        None
    }
    fn retry_cleanup(&self) -> BoxFuture<'static, ShutdownReport> {
        Box::pin(async {
            ShutdownReport {
                joined: true,
                ..Default::default()
            }
        })
    }
    fn sources(
        &self,
        _provider: ProviderContext,
    ) -> BoxFuture<'static, Result<Vec<CaptureSource>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn start_host(
        &self,
        context: StartContext,
    ) -> BoxFuture<'static, Result<StartedHost, StartFailure>>;
    fn start_viewer(
        &self,
        context: StartContext,
        offer: Description,
        format: VideoFormat,
        control_permitted: bool,
    ) -> BoxFuture<'static, Result<StartedViewer, StartFailure>>;
}

/// The controller retains this owner until stop reports that every job joined.
/// A failed stop must preserve its handles for a subsequent cleanup attempt.
pub trait LiveMedia: Send {
    fn next_event(&mut self) -> BoxFuture<'_, Result<MediaEvent, String>>;
    fn apply_answer(&mut self, answer: Description) -> BoxFuture<'_, Result<(), String>>;
    fn try_input(&mut self, payload: Vec<u8>) -> InputAdmission;
    fn request_keyframe(&mut self) -> Result<(), String>;
    fn resume_control(&mut self) -> Result<(), String>;
    fn pause_control(&mut self) -> BoxFuture<'_, Result<InputReleaseReport, String>>;
    fn stop(&mut self) -> BoxFuture<'_, ShutdownReport>;
}

pub use crate::viewer_backend::ViewerBackend;

#[cfg(test)]
mod metrics_compatibility_tests {
    use super::MediaMetrics;

    #[test]
    fn old_metrics_without_transport_diagnostics_remain_readable() {
        let metrics: MediaMetrics = serde_json::from_str(
            r#"{"capture_to_encode_us":7,"send_queue_age_us":8,"receive_to_decode_us":null,"dropped_frames":0}"#,
        ).unwrap();
        assert!(metrics.transport.is_none());
        let value = serde_json::to_value(metrics).unwrap();
        assert!(value.get("transport").is_none());
    }
}
