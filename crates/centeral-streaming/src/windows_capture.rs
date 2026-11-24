#![forbid(unsafe_code)]

//! Windows capture adapter. Invoke enumeration and start only from the local
//! share-source flow; nothing is persisted or automatically resumed on startup.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba,
}

pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    pub bytes: Vec<u8>,
    /// Local callback arrival time, not the compositor's capture clock.
    pub captured_at: Instant,
}

impl std::fmt::Debug for RawFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RawFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pixel_format", &self.pixel_format)
            .field("byte_len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl RawFrame {
    pub fn into_shared(self) -> crate::types::RawFrame {
        crate::types::RawFrame {
            width: self.width,
            height: self.height,
            pixel_format: crate::types::PixelFormat::Rgba,
            bytes: self.bytes.into(),
            captured_at: self.captured_at,
        }
    }
}

#[derive(Default)]
pub struct LatestFrames {
    slot: Mutex<Option<RawFrame>>,
    available: Condvar,
    replaced: AtomicU64,
    closed: AtomicBool,
}

impl LatestFrames {
    fn replace(&self, frame: RawFrame) -> Result<(), String> {
        let mut slot = self
            .slot
            .lock()
            .map_err(|_| "capture frame slot poisoned")?;
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        if slot.replace(frame).is_some() {
            let _ = self
                .replaced
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    Some(count.saturating_add(1))
                });
        }
        self.available.notify_one();
        Ok(())
    }

    pub fn take_latest(&self) -> Result<Option<RawFrame>, String> {
        self.slot
            .lock()
            .map(|mut slot| slot.take())
            .map_err(|_| "capture frame slot poisoned".into())
    }

    pub fn wait_latest(&self, timeout: Duration) -> Result<Option<RawFrame>, String> {
        let slot = self
            .slot
            .lock()
            .map_err(|_| "capture frame slot poisoned")?;
        let (mut slot, _) = self
            .available
            .wait_timeout_while(slot, timeout, |slot| {
                slot.is_none() && !self.closed.load(Ordering::Acquire)
            })
            .map_err(|_| "capture frame slot poisoned")?;
        Ok(slot.take())
    }

    pub fn replaced_frames(&self) -> u64 {
        self.replaced.load(Ordering::Relaxed)
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut slot) = self.slot.lock() {
            *slot = None;
        }
        self.available.notify_all();
    }
}

fn packed_rgba_len(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err("capture dimensions are unsupported".into());
    }
    let bytes = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(height as usize))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("capture dimensions overflow")?;
    if bytes > MAX_FRAME_BYTES {
        return Err("capture exceeds the frame memory limit".into());
    }
    Ok(bytes)
}

fn copy_rgba_rows(raw: &[u8], width: u32, height: u32, stride: u32) -> Result<Vec<u8>, String> {
    let expected = packed_rgba_len(width, height)?;
    let row = width as usize * 4;
    let stride = stride as usize;
    if stride < row {
        return Err("capture stride is smaller than its pixel row".into());
    }
    let needed = stride
        .checked_mul(height as usize - 1)
        .and_then(|offset| offset.checked_add(row))
        .ok_or("capture row span overflow")?;
    if raw.len() < needed {
        return Err("capture pixel rows are truncated".into());
    }
    let mut packed = Vec::with_capacity(expected);
    for index in 0..height as usize {
        let start = index * stride;
        packed.extend_from_slice(&raw[start..start + row]);
    }
    Ok(packed)
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use ::windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
    use ::windows_capture::frame::Frame;
    use ::windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
    use ::windows_capture::monitor::Monitor;
    use ::windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    };
    use ::windows_capture::window::Window;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SourceTarget {
        Monitor(Monitor),
        Window(Window),
    }

    /// An in-memory choice returned by a fresh enumeration. The application must
    /// show label/kind and require an explicit selection before passing it to start.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SourceChoice {
        pub label: String,
        pub kind: SourceKind,
        pub primary_display_control: bool,
        target: SourceTarget,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SourceKind {
        Display,
        Window,
    }

    /// Query OS capture availability without enumerating sources or starting a
    /// capture session. This is not source consent or a guarantee of later start.
    pub fn capture_supported() -> Result<bool, String> {
        GraphicsCaptureApi::is_supported().map_err(|error| error.to_string())
    }

    pub fn sources() -> Result<Vec<SourceChoice>, String> {
        if !capture_supported()? {
            return Err("Windows Graphics Capture is unavailable on this device".into());
        }
        let primary = Monitor::primary().map_err(|error| error.to_string())?;
        let mut choices = Vec::new();
        for (index, monitor) in Monitor::enumerate()
            .map_err(|error| error.to_string())?
            .into_iter()
            .enumerate()
        {
            let name = monitor
                .name()
                .unwrap_or_else(|_| format!("Display {}", index + 1));
            choices.push(SourceChoice {
                label: name,
                kind: SourceKind::Display,
                primary_display_control: monitor == primary,
                target: SourceTarget::Monitor(monitor),
            });
        }
        for window in Window::enumerate().map_err(|error| error.to_string())? {
            let title = window.title().map_err(|error| error.to_string())?;
            if !title.trim().is_empty() {
                choices.push(SourceChoice {
                    label: title,
                    kind: SourceKind::Window,
                    primary_display_control: false,
                    target: SourceTarget::Window(window),
                });
            }
        }
        Ok(choices)
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct CaptureBinding {
        pub account_id: String,
        pub generation: u64,
    }

    fn source_extent(target: SourceTarget) -> Result<(u32, u32), String> {
        let (width, height) = match target {
            SourceTarget::Monitor(monitor) => (
                monitor.width().map_err(|error| error.to_string())?,
                monitor.height().map_err(|error| error.to_string())?,
            ),
            SourceTarget::Window(window) => {
                let rect = window.rect().map_err(|error| error.to_string())?;
                let width = rect
                    .right
                    .checked_sub(rect.left)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or("Selected window width is unavailable")?;
                let height = rect
                    .bottom
                    .checked_sub(rect.top)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or("Selected window height is unavailable")?;
                (width, height)
            }
        };
        packed_rgba_len(width, height)?;
        Ok((width, height))
    }

    struct CaptureFlags {
        frames: Arc<LatestFrames>,
        active: Arc<AtomicBool>,
        terminal_error: Arc<Mutex<Option<String>>>,
    }

    struct Handler {
        flags: CaptureFlags,
    }

    impl GraphicsCaptureApiHandler for Handler {
        type Flags = CaptureFlags;
        type Error = String;

        fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self {
                flags: context.flags,
            })
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut Frame,
            capture_control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            if !self.flags.active.load(Ordering::Acquire) {
                capture_control.stop();
                return Ok(());
            }
            let result = (|| {
                let captured_at = Instant::now();
                let width = frame.width();
                let height = frame.height();
                packed_rgba_len(width, height)?;
                let mut buffer = frame.buffer().map_err(|error| error.to_string())?;
                if buffer.color_format() != ColorFormat::Rgba8 {
                    return Err("capture did not produce negotiated RGBA pixels".into());
                }
                let stride = buffer.row_pitch();
                let bytes = copy_rgba_rows(buffer.as_raw_buffer(), width, height, stride)?;
                self.flags.frames.replace(RawFrame {
                    width,
                    height,
                    pixel_format: PixelFormat::Rgba,
                    bytes,
                    captured_at,
                })
            })();
            if let Err(error) = &result {
                self.flags.active.store(false, Ordering::Release);
                self.flags.frames.close();
                if let Ok(mut terminal) = self.flags.terminal_error.lock() {
                    *terminal = Some(error.clone());
                }
            }
            result
        }

        fn on_closed(&mut self) -> Result<(), Self::Error> {
            self.flags.active.store(false, Ordering::Release);
            self.flags.frames.close();
            Ok(())
        }
    }

    /// No clone: one coordinator owns the native thread and must stop it before
    /// retiring its account/provider generation. Stop may block, so run off the UI thread.
    pub struct CaptureSession {
        binding: CaptureBinding,
        extent: (u32, u32),
        pub choice: SourceChoice,
        pub frames: Arc<LatestFrames>,
        active: Arc<AtomicBool>,
        terminal_error: Arc<Mutex<Option<String>>>,
        control: Option<CaptureControl<Handler, String>>,
        stop_error: Option<String>,
        joined: bool,
    }

    impl CaptureSession {
        pub fn start(binding: CaptureBinding, choice: SourceChoice) -> Result<Self, String> {
            if binding.account_id.is_empty() {
                return Err("capture requires a current account binding".into());
            }
            let extent = source_extent(choice.target)?;
            let frames = Arc::new(LatestFrames::default());
            let active = Arc::new(AtomicBool::new(true));
            let terminal_error = Arc::new(Mutex::new(None));
            let flags = CaptureFlags {
                frames: frames.clone(),
                active: active.clone(),
                terminal_error: terminal_error.clone(),
            };
            // Default retains Windows' capture indicator. Never request borderless capture.
            let make_settings = |target, flags| {
                Settings::new(
                    target,
                    CursorCaptureSettings::Default,
                    DrawBorderSettings::Default,
                    SecondaryWindowSettings::Default,
                    MinimumUpdateIntervalSettings::Default,
                    DirtyRegionSettings::Default,
                    ColorFormat::Rgba8,
                    flags,
                )
            };
            let control = match choice.target {
                SourceTarget::Monitor(monitor) => {
                    Handler::start_free_threaded(make_settings(monitor, flags))
                }
                SourceTarget::Window(window) => {
                    // Settings is generic over its target; keep the window branch explicit.
                    Handler::start_free_threaded(Settings::new(
                        window,
                        CursorCaptureSettings::Default,
                        DrawBorderSettings::Default,
                        SecondaryWindowSettings::Default,
                        MinimumUpdateIntervalSettings::Default,
                        DirtyRegionSettings::Default,
                        ColorFormat::Rgba8,
                        flags,
                    ))
                }
            }
            .map_err(|error| error.to_string())?;
            Ok(Self {
                binding,
                extent,
                choice,
                frames,
                active,
                terminal_error,
                control: Some(control),
                stop_error: None,
                joined: false,
            })
        }

        /// Called only after the local host explicitly approves control for this share.
        pub fn approve_primary_display_control(&self) -> Result<PrimaryDisplayGrant, String> {
            if !self.active.load(Ordering::Acquire) {
                return Err("capture is no longer active".into());
            }
            let SourceTarget::Monitor(monitor) = self.choice.target else {
                return Err("window sharing currently supports viewing only on Windows".into());
            };
            if monitor != Monitor::primary().map_err(|error| error.to_string())? {
                return Err("Windows control currently requires the primary display".into());
            }
            let width = monitor.width().map_err(|error| error.to_string())?;
            let height = monitor.height().map_err(|error| error.to_string())?;
            packed_rgba_len(width, height)?;
            Ok(PrimaryDisplayGrant {
                binding: self.binding.clone(),
                monitor,
                width,
                height,
                active: self.active.clone(),
            })
        }

        pub fn binding(&self) -> &CaptureBinding {
            &self.binding
        }

        pub fn check_current(&mut self) -> Result<(), String> {
            if self.poll_termination()? || !self.active.load(Ordering::Acquire) {
                return Err(self
                    .capture_error()
                    .unwrap_or_else(|| "Desktop capture ended".into()));
            }
            if source_extent(self.choice.target)? != self.extent {
                self.active.store(false, Ordering::Release);
                self.frames.close();
                return Err("Desktop source size changed; share the source again".into());
            }
            Ok(())
        }

        pub fn request_stop(&mut self) -> Result<(), String> {
            self.active.store(false, Ordering::Release);
            self.frames.close();
            if let Some(control) = &mut self.control {
                if let Err(error) = control.request_stop() {
                    let error = format!("Windows capture shutdown request failed: {error}");
                    self.stop_error = Some(error.clone());
                    return Err(error);
                }
            }
            Ok(())
        }

        /// The patched dependency retains its handle on request failure and timeout.
        /// Keep this session alive until is_quiescent, even when this call fails.
        pub fn stop(&mut self) -> Result<(), String> {
            self.stop_with_timeout(Duration::from_secs(2))
        }

        pub fn stop_with_timeout(&mut self, timeout: Duration) -> Result<(), String> {
            let request = self.request_stop();
            let deadline = Instant::now()
                .checked_add(timeout)
                .ok_or("Windows capture shutdown deadline overflow")?;
            loop {
                match self.poll_termination() {
                    Ok(true) => return self.stop_error.clone().map_or(Ok(()), Err),
                    Err(error) => return Err(error),
                    Ok(false) => {}
                }
                if let Err(error) = &request {
                    return Err(error.clone());
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let error =
                        "Windows capture shutdown timed out; cleanup remains owned".to_owned();
                    self.stop_error = Some(error.clone());
                    return Err(error);
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
        }

        pub fn is_quiescent(&self) -> bool {
            self.joined
        }

        /// Call from the owning controller's status loop. A native exit revokes
        /// input before its result is reported, even when no frame callback ran.
        pub fn poll_termination(&mut self) -> Result<bool, String> {
            let completed = self.control.as_mut().and_then(CaptureControl::try_join);
            if let Some(result) = completed {
                self.active.store(false, Ordering::Release);
                self.frames.close();
                self.control = None;
                self.joined = true;
                if let Err(error) = result {
                    let error = format!("Windows capture ended with an error: {error}");
                    self.stop_error = Some(error.clone());
                    return Err(error);
                }
                return Ok(true);
            }
            Ok(self.joined)
        }

        pub fn capture_error(&self) -> Option<String> {
            self.terminal_error
                .lock()
                .ok()
                .and_then(|error| error.clone())
        }

        pub fn shutdown_error(&self) -> Option<&str> {
            self.stop_error.as_deref()
        }
    }

    impl Drop for CaptureSession {
        fn drop(&mut self) {
            if self.control.is_some() {
                let _ = self.stop();
            }
        }
    }

    /// Opaque, non-serializable consent from the current selected primary-display share.
    pub struct PrimaryDisplayGrant {
        binding: CaptureBinding,
        pub(super) monitor: Monitor,
        pub(super) width: u32,
        pub(super) height: u32,
        pub(super) active: Arc<AtomicBool>,
    }

    impl PrimaryDisplayGrant {
        pub fn validate_for(&self, expected: &CaptureBinding) -> Result<(u32, u32), String> {
            if &self.binding != expected {
                return Err("desktop control belongs to another account lifetime".into());
            }
            if !self.active.load(Ordering::Acquire) {
                return Err("desktop control was revoked".into());
            }
            if self.monitor != Monitor::primary().map_err(|error| error.to_string())?
                || self.monitor.width().map_err(|error| error.to_string())? != self.width
                || self.monitor.height().map_err(|error| error.to_string())? != self.height
            {
                return Err("display layout changed; share the display again".into());
            }
            Ok((self.width, self.height))
        }
    }
}

#[cfg(target_os = "windows")]
pub use platform::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_limits_cover_zero_overflow_and_oversized_surfaces() {
        assert!(packed_rgba_len(0, 1080).is_err());
        assert!(packed_rgba_len(u32::MAX, u32::MAX).is_err());
        assert!(packed_rgba_len(8192, 8192).is_err());
        assert_eq!(packed_rgba_len(1920, 1080).unwrap(), 8_294_400);
    }

    #[test]
    fn latest_slot_does_not_keep_a_raw_frame_backlog() {
        let frames = LatestFrames::default();
        for value in 0..3 {
            frames
                .replace(RawFrame {
                    width: 1,
                    height: 1,
                    pixel_format: PixelFormat::Rgba,
                    bytes: vec![value; 4],
                    captured_at: Instant::now(),
                })
                .unwrap();
        }
        assert_eq!(frames.replaced_frames(), 2);
        assert_eq!(frames.take_latest().unwrap().unwrap().bytes, vec![2; 4]);
        assert!(frames.take_latest().unwrap().is_none());
        frames.close();
        frames
            .replace(RawFrame {
                width: 1,
                height: 1,
                pixel_format: PixelFormat::Rgba,
                bytes: vec![9; 4],
                captured_at: Instant::now(),
            })
            .unwrap();
        assert!(frames.take_latest().unwrap().is_none());
    }

    #[test]
    fn padded_native_rows_copy_only_pixels_and_reject_truncation() {
        let raw = [1, 2, 3, 4, 90, 91, 92, 93, 5, 6, 7, 8];
        assert_eq!(
            copy_rgba_rows(&raw, 1, 2, 8).unwrap(),
            vec![1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert!(copy_rgba_rows(&raw[..11], 1, 2, 8).is_err());
        assert!(copy_rgba_rows(&raw, 1, 2, 3).is_err());
    }
}
