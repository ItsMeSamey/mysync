#![forbid(unsafe_code)]

use crate::backend::BoxFuture;
use crate::input::{BackendInput, InputCapabilities, InputGrants, InputSink};
use crate::types::RawFrame;
use std::sync::Arc;
use std::time::Duration;

/// A bounded raw-frame source. Called only by the joined encoder worker.
/// The capture owner supplies the original observation time without retiming.
pub trait FrameSource: Send + Sync {
    fn wait_latest(&self, timeout: Duration) -> Result<Option<RawFrame>, String>;
}

/// Owns every capture/native lifecycle job and the selected source permission.
/// Input cleanup is awaited before request_stop and close are called.
pub trait HostPlatform: Send {
    /// Must inspect revocation, native closure, and selected-source geometry.
    fn check_current(&mut self) -> Result<(), String>;
    fn request_stop(&mut self);
    /// Retain native handles and join handles across cancellation or failure.
    fn close(&mut self) -> BoxFuture<'_, Result<(), String>>;
    fn is_quiescent(&self) -> bool;
    /// True only when confirmed closure revokes this session's input API.
    /// This does not establish that a previously failed key release succeeded.
    /// Global input APIs remain usable for cleanup after capture has closed.
    fn input_revoked_on_close(&self) -> bool {
        false
    }
}

trait NativeInput: Send {
    fn capabilities(&self) -> InputCapabilities;
    fn pending_transient(&self) -> usize;
    fn retire_for_cleanup(&mut self) -> Result<(), String>;
    fn release_transient(&mut self) -> BoxFuture<'_, Result<(), String>>;
    fn send(&mut self, input: BackendInput) -> BoxFuture<'_, Result<(), String>>;
}

impl<S: InputSink + Send> NativeInput for S {
    fn capabilities(&self) -> InputCapabilities {
        InputSink::capabilities(self)
    }
    fn pending_transient(&self) -> usize {
        InputSink::pending_transient(self)
    }
    fn retire_for_cleanup(&mut self) -> Result<(), String> {
        InputSink::retire_for_cleanup(self)
    }
    fn release_transient(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(InputSink::release_transient(self))
    }
    fn send(&mut self, input: BackendInput) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(InputSink::send(self, input))
    }
}

pub struct BoxedInputSink(Box<dyn NativeInput>);

impl BoxedInputSink {
    pub fn new<S: InputSink + Send + 'static>(sink: S) -> Self {
        Self(Box::new(sink))
    }
}

impl InputSink for BoxedInputSink {
    fn capabilities(&self) -> InputCapabilities {
        self.0.capabilities()
    }
    fn pending_transient(&self) -> usize {
        self.0.pending_transient()
    }
    fn retire_for_cleanup(&mut self) -> Result<(), String> {
        self.0.retire_for_cleanup()
    }
    fn release_transient(&mut self) -> impl Future<Output = Result<(), String>> + Send {
        self.0.release_transient()
    }
    fn send(&mut self, input: BackendInput) -> impl Future<Output = Result<(), String>> + Send {
        self.0.send(input)
    }
}

pub struct StartedPlatform {
    pub owner: Box<dyn HostPlatform>,
    pub frames: Arc<dyn FrameSource>,
    pub input: Option<BoxedInputSink>,
    pub grants: InputGrants,
}

/// Even failed selection/start may own unfinished native cleanup.
pub struct PlatformStartFailure {
    pub message: String,
    pub cleanup: Option<Box<dyn HostPlatform>>,
}

impl From<String> for PlatformStartFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            cleanup: None,
        }
    }
}
