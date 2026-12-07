#![forbid(unsafe_code)]
// macOS-only. The caller owns the worker that prepares, starts, reads and stops this session.
// Native SCK start/stop wait for OS completion without a cancellable timeout. Keep the
// worker/handle owned if that completion is delayed; never report it joined prematurely.
use crate::types::{PixelFormat, RawFrame};
use core_foundation::error::CFError;
use core_graphics::geometry::CGRect;
use core_media_rs::{cm_sample_buffer::CMSampleBuffer, cm_time::CMTime};
use core_video_rs::cv_pixel_buffer::lock::LockTrait;
use screencapturekit::{
    output::sc_stream_frame_info::{SCFrameStatus, SCStreamFrameInfo},
    shareable_content::SCShareableContent,
    stream::{
        SCStream,
        configuration::{SCStreamConfiguration, pixel_format::PixelFormat as NativePixelFormat},
        content_filter::SCContentFilter,
        delegate_trait::SCStreamDelegateTrait,
        output_trait::SCStreamOutputTrait,
        output_type::SCStreamOutputType,
    },
};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct SourceRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
impl SourceRect {
    fn from_native(r: CGRect) -> Result<Self, String> {
        let values = [r.origin.x, r.origin.y, r.size.width, r.size.height];
        if values.iter().any(|v| !v.is_finite()) || r.size.width < 2. || r.size.height < 2. {
            return Err("Selected macOS source has invalid geometry".into());
        }
        Ok(Self {
            x: r.origin.x,
            y: r.origin.y,
            width: r.size.width,
            height: r.size.height,
        })
    }
}
#[derive(Clone, Debug)]
pub struct CaptureBinding {
    pub account_id: String,
    pub generation: u64,
    pub endpoint: centeral_sdk::Endpoint,
}

impl PartialEq for CaptureBinding {
    fn eq(&self, other: &Self) -> bool {
        self.account_id == other.account_id
            && self.generation == other.generation
            && self.endpoint.port == other.endpoint.port
            && self.endpoint.token == other.endpoint.token
    }
}

impl Eq for CaptureBinding {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceIdentity {
    Window {
        window_id: u32,
        pid: i32,
        bundle_id: String,
    },
    Display {
        display_id: u32,
    },
}
/// Created only by the local source catalogue. Never deserialize a wire request into this.
#[derive(Clone, Debug)]
pub struct MacSource {
    binding: CaptureBinding,
    identity: SourceIdentity,
    rect: SourceRect,
    label: String,
}
impl MacSource {
    pub fn identity(&self) -> &SourceIdentity {
        &self.identity
    }
    pub fn rect(&self) -> &SourceRect {
        &self.rect
    }
    pub fn label(&self) -> &str {
        &self.label
    }
    pub fn binding(&self) -> &CaptureBinding {
        &self.binding
    }

    #[cfg(test)]
    pub(crate) fn test_display(binding: CaptureBinding, display_id: u32) -> Self {
        Self {
            binding,
            identity: SourceIdentity::Display { display_id },
            rect: SourceRect {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            label: "Synthetic display".into(),
        }
    }
}
/// Call only after the local host explicitly chooses Share. Screen Recording TCC
/// consent belongs to macOS. This performs no permission/settings mutation.
pub fn list_sources(binding: &CaptureBinding) -> Result<Vec<MacSource>, String> {
    let content = SCShareableContent::with_options()
        .exclude_desktop()
        .on_screen_windows_only()
        .get()
        .map_err(|e| format!("Screen Recording access: {e}"))?;
    let mut sources = Vec::new();
    for display in content.displays().into_iter().take(32) {
        sources.push(MacSource {
            binding: binding.clone(),
            label: format!("Display {}", display.display_id()),
            identity: SourceIdentity::Display {
                display_id: display.display_id(),
            },
            rect: SourceRect::from_native(display.frame())?,
        });
    }
    for window in content
        .windows()
        .into_iter()
        .filter(|w| w.is_on_screen())
        .take(512)
    {
        let app = window.owning_application();
        if app.process_id() <= 0 {
            continue;
        }
        let Ok(rect) = SourceRect::from_native(window.get_frame()) else {
            continue;
        };
        sources.push(MacSource {
            binding: binding.clone(),
            label: format!("{} — {}", app.application_name(), window.title()),
            identity: SourceIdentity::Window {
                window_id: window.window_id(),
                pid: app.process_id(),
                bundle_id: app.bundle_identifier(),
            },
            rect,
        });
    }
    Ok(sources)
}
/// Refresh before granting input. A reused PID alone is insufficient identity.
/// Geometry changes invalidate the old mapping; the controller must release held input,
/// publish new geometry and require its acknowledgement before resuming control.
pub fn refresh_source(source: &MacSource) -> Result<MacSource, String> {
    list_sources(&source.binding)?
        .into_iter()
        .find(|s| s.identity == source.identity)
        .ok_or_else(|| "The selected macOS source is no longer available".into())
}

#[derive(Clone, Copy, Debug)]
pub struct MacCaptureOptions {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}
impl MacCaptureOptions {
    fn validate(self) -> Result<Self, String> {
        if self.width < 2
            || self.height < 2
            || self.width.max(self.height) > 3840
            || self.width.min(self.height) > 2160
            || self.width % 2 != 0
            || self.height % 2 != 0
            || !(1..=60).contains(&self.fps)
        {
            return Err(
                "Use even macOS capture dimensions up to 3840x2160 or portrait and 1-60 fps".into(),
            );
        }
        Ok(self)
    }
}
#[derive(Default)]
struct QueueState {
    frame: Option<RawFrame>,
    closed: bool,
    error: Option<String>,
    replaced: u64,
}
#[derive(Clone, Default)]
pub struct MacFrames(Arc<(Mutex<QueueState>, Condvar)>);
impl MacFrames {
    pub fn stop_admission(&self) {
        self.close(None);
    }

    pub fn is_open(&self) -> bool {
        self.0
            .0
            .lock()
            .is_ok_and(|state| !state.closed && state.error.is_none())
    }

    pub fn take_frame(&self) -> Result<Option<RawFrame>, String> {
        let mut state = self
            .0
            .0
            .lock()
            .map_err(|_| "macOS capture queue poisoned")?;
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        Ok(state.frame.take())
    }

    pub fn take_latest(&self, timeout: Duration) -> Result<Option<RawFrame>, String> {
        let state = self
            .0
            .0
            .lock()
            .map_err(|_| "macOS capture queue poisoned")?;
        let (mut state, _) = self
            .0
            .1
            .wait_timeout_while(state, timeout.min(Duration::from_secs(1)), |s| {
                !s.closed && s.frame.is_none() && s.error.is_none()
            })
            .map_err(|_| "macOS capture queue poisoned")?;
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        Ok(state.frame.take())
    }
    pub fn replaced(&self) -> u64 {
        self.0.0.lock().map(|s| s.replaced).unwrap_or_default()
    }
    fn close(&self, error: Option<String>) {
        if let Ok(mut state) = self.0.0.lock() {
            state.closed = true;
            state.frame = None;
            if state.error.is_none() {
                state.error = error;
            }
        }
        self.0.1.notify_all();
    }
}

struct Output {
    frames: MacFrames,
    options: MacCaptureOptions,
}
impl SCStreamOutputTrait for Output {
    fn did_output_sample_buffer(&self, sample: CMSampleBuffer, kind: SCStreamOutputType) {
        if kind != SCStreamOutputType::Screen {
            return;
        }
        let captured_at = Instant::now(); // local callback receipt, not cross-device capture time
        let Ok(mut state) = self.frames.0.0.lock() else {
            return;
        };
        if state.closed {
            return;
        }
        let Ok(info) = SCStreamFrameInfo::from_sample_buffer(&sample) else {
            return;
        };
        match info.status() {
            SCFrameStatus::Complete => {}
            SCFrameStatus::Blank | SCFrameStatus::Suspended | SCFrameStatus::Stopped => {
                state.closed = true;
                state.frame = None;
                state.error = Some(
                    "macOS paused or ended sharing; stop before starting a new session".into(),
                );
                self.frames.0.1.notify_all();
                return;
            }
            SCFrameStatus::Idle | SCFrameStatus::Started => return,
        }
        // Idle/metadata-only callbacks have no image and are not frame failures.
        let Ok(pixel) = sample.get_pixel_buffer() else {
            return;
        };
        let result = (|| {
            let width = pixel.get_width();
            let height = pixel.get_height();
            if pixel.is_planar() || width != self.options.width || height != self.options.height {
                return Err("macOS changed the negotiated packed frame dimensions".to_string());
            }
            let stride = pixel.get_bytes_per_row() as usize;
            let rect = info
                .content_rect()
                .ok_or("macOS omitted the captured content rectangle")?;
            // The patched screencapturekit 0.3.6 wrapper preserves point fractions.
            // contentScale is already reflected in this surface rectangle; only
            // scaleFactor converts it to the CVPixelBuffer's physical pixels.
            let crop = PackedCrop::new(width, height, stride, rect, info.scale_factor())?;
            let guard = pixel
                .lock()
                .map_err(|e| format!("Could not read macOS capture frame: {e:?}"))?;
            let native_bytes = guard.as_slice();
            let bytes = crop.copy(native_bytes)?;
            // Frame memory is owned before the Core Video lock guard is released.
            Ok(RawFrame {
                width: crop.width,
                height: crop.height,
                pixel_format: PixelFormat::Bgra,
                bytes: bytes.into(),
                captured_at,
            })
        })();
        match result {
            Ok(frame) => {
                if state.frame.replace(frame).is_some() {
                    state.replaced = state.replaced.saturating_add(1);
                }
            }
            Err(error) => {
                state.error = Some(error);
                state.closed = true;
                state.frame = None;
            }
        }
        self.frames.0.1.notify_one();
    }
}
struct Delegate(MacFrames);
impl SCStreamDelegateTrait for Delegate {
    fn did_stop_with_error(&self, _stream: SCStream, error: CFError) {
        self.0
            .close(Some(format!("macOS sharing stopped: {error}")));
    }
}
pub struct MacCapture {
    source: MacSource,
    stream: Option<SCStream>,
    frames: MacFrames,
    started: bool,
    start_attempted: bool,
}
impl MacCapture {
    /// Construct on an owned worker, after the host selected this source locally.
    /// No capture starts until start() succeeds. If start fails the caller retains
    /// this handle and must close it before reporting its worker quiescent.
    pub fn prepare(
        source: MacSource,
        expected_binding: &CaptureBinding,
        options: MacCaptureOptions,
    ) -> Result<Self, String> {
        if &source.binding != expected_binding {
            return Err("Stale macOS sharing selection".into());
        }
        let options = options.validate()?;
        let content = SCShareableContent::with_options()
            .exclude_desktop()
            .on_screen_windows_only()
            .get()
            .map_err(|e| format!("Screen Recording access: {e}"))?;
        let filter = match &source.identity {
            SourceIdentity::Window {
                window_id,
                pid,
                bundle_id,
            } => {
                let window = content
                    .windows()
                    .into_iter()
                    .find(|w| {
                        let app = w.owning_application();
                        w.window_id() == *window_id
                            && app.process_id() == *pid
                            && app.bundle_identifier() == *bundle_id
                            && w.is_on_screen()
                    })
                    .ok_or("The selected window closed before sharing started")?;
                if SourceRect::from_native(window.get_frame())? != source.rect {
                    return Err(
                        "The selected window changed; choose its current preview again".into(),
                    );
                }
                SCContentFilter::new().with_desktop_independent_window(&window)
            }
            SourceIdentity::Display { display_id } => {
                let display = content
                    .displays()
                    .into_iter()
                    .find(|d| d.display_id() == *display_id)
                    .ok_or("The selected display disconnected")?;
                if SourceRect::from_native(display.frame())? != source.rect {
                    return Err("The selected display geometry changed".into());
                }
                SCContentFilter::new().with_display_excluding_windows(&display, &[])
            }
        };
        let interval = CMTime {
            value: 1,
            timescale: options.fps as i32,
            flags: 1,
            epoch: 0,
        };
        // Audio defaults to disabled. Its setter requires macOS 13, while this
        // video-only path deliberately uses the ScreenCaptureKit 12.3 surface.
        let configuration = SCStreamConfiguration::new()
            .set_width(options.width)
            .map_err(|e| e.to_string())?
            .set_height(options.height)
            .map_err(|e| e.to_string())?
            .set_pixel_format(NativePixelFormat::BGRA)
            .map_err(|e| e.to_string())?
            .set_shows_cursor(true)
            .map_err(|e| e.to_string())?
            .set_scales_to_fit(true)
            .map_err(|e| e.to_string())?
            .set_queue_depth(3)
            .map_err(|e| e.to_string())?
            .set_minimum_frame_interval(&interval)
            .map_err(|e| e.to_string())?;
        let frames = MacFrames::default();
        let mut stream =
            SCStream::new_with_delegate(&filter, &configuration, Delegate(frames.clone()));
        if stream
            .add_output_handler(
                Output {
                    frames: frames.clone(),
                    options,
                },
                SCStreamOutputType::Screen,
            )
            .is_none()
        {
            return Err("macOS rejected the video output handler".into());
        }
        Ok(Self {
            source,
            stream: Some(stream),
            frames,
            started: false,
            start_attempted: false,
        })
    }
    pub fn source(&self) -> &MacSource {
        &self.source
    }
    pub fn frames(&self) -> MacFrames {
        self.frames.clone()
    }
    pub fn is_active(&self) -> bool {
        self.started && self.stream.is_some() && self.frames.is_open()
    }
    pub fn start(&mut self) -> Result<(), String> {
        if self.start_attempted {
            return Err("macOS sharing has already attempted to start".into());
        }
        self.start_attempted = true;
        self.stream
            .as_ref()
            .ok_or("macOS sharing is closed")?
            .start_capture()
            .map_err(|e| format!("Could not start macOS sharing: {e}"))?;
        self.started = true;
        Ok(())
    }
    /// Must run on the same owned lifecycle worker, never the UI thread.
    /// Stops accepting pixels first, then waits for actual native completion.
    /// A failed stop retains the native stream for an explicit cleanup retry.
    pub fn stop(&mut self) -> Result<(), String> {
        self.frames.close(None);
        if !self.start_attempted {
            self.stream = None;
            return Ok(());
        }
        let Some(stream) = self.stream.as_ref() else {
            return Ok(());
        };
        stream
            .stop_capture()
            .map_err(|e| format!("macOS sharing has not confirmed stop: {e}"))?;
        self.stream = None; // library Drop cleans up handlers and releases retained stream
        self.started = false;
        Ok(())
    }
    pub fn is_stopped(&self) -> bool {
        self.stream.is_none()
    }
}
impl Drop for MacCapture {
    fn drop(&mut self) {
        // Explicit stop's error is the UI/worker receipt. Drop is only a fallback.
        let _ = self.stop();
    }
}

/// Content metadata identifies the picture inside SCK's output letterboxing.
/// Remove that padding before encoding so normalized input maps to the picture.
#[derive(Clone, Debug)]
struct PackedCrop {
    width: u32,
    height: u32,
    stride: usize,
    offset: usize,
    row_bytes: usize,
    length: usize,
    occupied: usize,
}

impl PackedCrop {
    fn new(
        width: u32,
        height: u32,
        stride: usize,
        rect: CGRect,
        scale_factor: Option<f64>,
    ) -> Result<Self, String> {
        let scale = scale_factor.ok_or("macOS omitted the frame's point-to-pixel scale")?;
        if !scale.is_finite() || !(1.0..=4.0).contains(&scale) {
            return Err("macOS returned an invalid point-to-pixel scale".into());
        }
        let values = [
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        ];
        if values
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
            || rect.size.width <= 0.0
            || rect.size.height <= 0.0
        {
            return Err("macOS returned an invalid content rectangle".into());
        }
        // Transform edges before rounding, retaining half-point Retina offsets.
        // Cover every touched pixel, including partially covered perimeter pixels.
        // Rounding individual point components first can shift or truncate content.
        // Never clip a rectangle to the buffer: that would drop visible content
        // while normalized input still spans the whole selected source.
        let edges = [
            rect.origin.x * scale,
            rect.origin.y * scale,
            (rect.origin.x + rect.size.width) * scale,
            (rect.origin.y + rect.size.height) * scale,
        ];
        if edges.iter().any(|edge| !edge.is_finite())
            || edges[2] > f64::from(width)
            || edges[3] > f64::from(height)
        {
            return Err("macOS content rectangle exceeds the captured frame".into());
        }
        let [left, top, right, bottom] = edges;
        let (x, y, right, bottom) = (
            left.floor() as u32,
            top.floor() as u32,
            right.ceil() as u32,
            bottom.ceil() as u32,
        );
        let crop_width = right.checked_sub(x).ok_or("Invalid macOS content width")?;
        let crop_height = bottom
            .checked_sub(y)
            .ok_or("Invalid macOS content height")?;
        if width < 2
            || height < 2
            || crop_width < 2
            || crop_height < 2
            || right > width
            || bottom > height
        {
            return Err("macOS content rectangle exceeds the captured frame".into());
        }
        let full_row = (width as usize)
            .checked_mul(4)
            .ok_or("Frame row overflow")?;
        if stride < full_row {
            return Err("macOS capture stride is truncated".into());
        }
        let row_bytes = (crop_width as usize)
            .checked_mul(4)
            .ok_or("Frame row overflow")?;
        let length = row_bytes
            .checked_mul(crop_height as usize)
            .ok_or("Frame length overflow")?;
        if length > 36 * 1024 * 1024 {
            return Err("macOS content exceeds the frame limit".into());
        }
        let offset = (y as usize)
            .checked_mul(stride)
            .and_then(|n| (x as usize).checked_mul(4).and_then(|x| n.checked_add(x)))
            .ok_or("Frame offset overflow")?;
        let occupied = (crop_height as usize - 1)
            .checked_mul(stride)
            .and_then(|n| n.checked_add(offset))
            .and_then(|n| n.checked_add(row_bytes))
            .ok_or("Frame stride overflow")?;
        Ok(Self {
            width: crop_width,
            height: crop_height,
            stride,
            offset,
            row_bytes,
            length,
            occupied,
        })
    }

    fn copy(&self, source: &[u8]) -> Result<Vec<u8>, String> {
        if self.occupied > source.len() {
            return Err("macOS capture buffer is truncated".into());
        }
        let mut output = Vec::with_capacity(self.length);
        for row in 0..self.height as usize {
            let offset = self.offset + row * self.stride;
            output.extend_from_slice(&source[offset..offset + self.row_bytes]);
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::geometry::{CGPoint, CGSize};

    #[test]
    fn capture_binding_compares_every_owner_field_without_logging_credentials() {
        let binding = CaptureBinding {
            account_id: "test-account".into(),
            generation: 4,
            endpoint: centeral_sdk::Endpoint {
                port: 32100,
                token: "synthetic-test-credential".into(),
            },
        };
        assert_eq!(binding, binding.clone());
        let mut changed = binding.clone();
        changed.account_id.push_str("-other");
        assert_ne!(binding, changed);
        changed = binding.clone();
        changed.generation += 1;
        assert_ne!(binding, changed);
        changed = binding.clone();
        changed.endpoint.port += 1;
        assert_ne!(binding, changed);
        changed = binding.clone();
        changed.endpoint.token.push_str("-other");
        assert_ne!(binding, changed);
        assert!(!format!("{binding:?}").contains(&binding.endpoint.token));
    }

    #[test]
    fn cropped_content_discards_letterboxing_and_stride_padding() {
        let rect = CGRect::new(&CGPoint::new(1.0, 1.0), &CGSize::new(2.0, 2.0));
        let crop = PackedCrop::new(4, 4, 20, rect, Some(1.0)).unwrap();
        let source: Vec<u8> = (0..80).collect();
        assert_eq!(
            crop.copy(&source).unwrap(),
            [source[24..32].to_vec(), source[44..52].to_vec()].concat()
        );
        assert_eq!((crop.width, crop.height), (2, 2));
        assert!(crop.copy(&source[..51]).is_err());
    }

    #[test]
    fn rejects_content_outside_buffer_or_invalid_metadata() {
        let rect = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(4.0, 4.0));
        assert!(PackedCrop::new(4, 4, 15, rect, Some(1.0)).is_err());
        assert!(PackedCrop::new(2, 4, 16, rect, Some(1.0)).is_err());
        assert!(
            PackedCrop::new(
                4,
                4,
                16,
                CGRect::new(&CGPoint::new(f64::NAN, 0.0), &rect.size),
                Some(1.0)
            )
            .is_err()
        );
        assert!(
            PackedCrop::new(
                4,
                4,
                16,
                CGRect::new(&CGPoint::new(0.5, 0.0), &rect.size),
                Some(1.0)
            )
            .is_err()
        );
    }

    #[test]
    fn retina_surface_points_become_full_pixel_frame() {
        let rect = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(960.0, 540.0));
        let crop = PackedCrop::new(1920, 1080, 7680, rect, Some(2.0)).unwrap();
        assert_eq!((crop.width, crop.height, crop.offset), (1920, 1080, 0));
        assert_eq!(crop.length, 1920 * 1080 * 4);
    }

    #[test]
    fn fractional_retina_points_preserve_fitted_letterbox_pixels() {
        // A surface rect already fitted from larger original content: contentScale
        // must not be applied again. Half-point origins represent whole pixels.
        let rect = CGRect::new(&CGPoint::new(0.5, 1.5), &CGSize::new(3.0, 2.0));
        let crop = PackedCrop::new(8, 8, 40, rect, Some(2.0)).unwrap();
        let source: Vec<u8> = (0..320).map(|i| (i % 251) as u8).collect();
        let expected: Vec<u8> = (3..7)
            .flat_map(|row| source[row * 40 + 4..row * 40 + 28].iter().copied())
            .collect();
        assert_eq!((crop.width, crop.height, crop.offset), (6, 4, 124));
        assert_eq!(crop.copy(&source).unwrap(), expected);
        // Pinned upstream used to round point components before the conversion,
        // shifting this source by one pixel right and one row down on Retina.
        let premature_round = CGRect::new(
            &CGPoint::new(rect.origin.x.round(), rect.origin.y.round()),
            &CGSize::new(rect.size.width.round(), rect.size.height.round()),
        );
        let old_crop = PackedCrop::new(8, 8, 40, premature_round, Some(2.0)).unwrap();
        assert_ne!(old_crop.offset, crop.offset);
        assert_ne!(old_crop.copy(&source).unwrap(), expected);
        let half_extent = CGRect::new(&CGPoint::new(0.5, 0.5), &CGSize::new(1.5, 2.5));
        let half_crop = PackedCrop::new(8, 8, 32, half_extent, Some(2.0)).unwrap();
        assert_eq!(
            (half_crop.width, half_crop.height, half_crop.offset),
            (3, 5, 36)
        );
    }

    #[test]
    fn rejects_missing_invalid_scale_and_scaled_out_of_bounds() {
        let rect = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(4.0, 4.0));
        for scale in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(0.0),
            Some(-1.0),
            Some(0.5),
            Some(4.1),
        ] {
            assert!(PackedCrop::new(8, 8, 32, rect, scale).is_err());
        }
        assert!(PackedCrop::new(7, 8, 32, rect, Some(2.0)).is_err());
        let offset = CGRect::new(&CGPoint::new(0.5, 0.0), &rect.size);
        assert!(PackedCrop::new(8, 8, 32, offset, Some(2.0)).is_err());
        let overflow = CGRect::new(&CGPoint::new(f64::MAX, 0.0), &rect.size);
        assert!(PackedCrop::new(8, 8, 32, overflow, Some(4.0)).is_err());
        let negative = CGRect::new(&CGPoint::new(-0.25, 0.0), &CGSize::new(2.0, 2.0));
        assert!(PackedCrop::new(8, 8, 32, negative, Some(2.0)).is_err());
        let empty = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(0.0, 2.0));
        assert!(PackedCrop::new(8, 8, 32, empty, Some(2.0)).is_err());
    }

    #[test]
    fn subpixel_edges_preserve_complete_pixel_coverage_without_clipping() {
        let rect = CGRect::new(&CGPoint::new(0.75, 1.25), &CGSize::new(2.0, 1.5));
        let crop = PackedCrop::new(8, 8, 32, rect, Some(2.0)).unwrap();
        // Scaled edges (1.5,2.5)-(5.5,5.5) cover raster (1,2)-(6,6).
        assert_eq!((crop.width, crop.height, crop.offset), (5, 4, 68));
        let source: Vec<u8> = (0..256).map(|i| i as u8).collect();
        let expected: Vec<u8> = (2..6)
            .flat_map(|row| source[row * 32 + 4..row * 32 + 24].iter().copied())
            .collect();
        assert_eq!(crop.copy(&source).unwrap(), expected);
        let beyond = CGRect::new(&CGPoint::new(0.75, 1.25), &CGSize::new(3.5, 1.5));
        assert!(PackedCrop::new(8, 8, 32, beyond, Some(2.0)).is_err());
    }

    #[test]
    fn closed_queue_invalidates_capture_control() {
        let frames = MacFrames::default();
        assert!(frames.is_open());
        frames.close(Some("sharing ended".into()));
        assert!(!frames.is_open());
        assert!(frames.take_frame().is_err());
    }
}
