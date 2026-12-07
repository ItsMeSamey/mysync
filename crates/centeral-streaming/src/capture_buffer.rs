#![forbid(unsafe_code)]

pub use crate::types::{PixelFormat, RawFrame};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct CaptureLimits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_frame_bytes: usize,
    pub max_fps: u32,
}

impl Default for CaptureLimits {
    fn default() -> Self {
        Self {
            max_width: 4096,
            max_height: 4096,
            max_frame_bytes: 36 * 1024 * 1024,
            max_fps: 60,
        }
    }
}

impl CaptureLimits {
    pub fn validate(self) -> Result<Self, String> {
        if self.max_width == 0
            || self.max_height == 0
            || self.max_width > 8192
            || self.max_height > 8192
            || self.max_frame_bytes == 0
            || self.max_frame_bytes > 128 * 1024 * 1024
            || self.max_fps == 0
            || self.max_fps > 120
        {
            return Err("Unsupported capture limits".into());
        }
        Ok(self)
    }

    pub fn packed_len(self, width: u32, height: u32) -> Result<usize, String> {
        if width == 0 || height == 0 || width > self.max_width || height > self.max_height {
            return Err("The selected source exceeds the capture dimensions".into());
        }
        let len = usize::try_from(width)
            .ok()
            .and_then(|w| w.checked_mul(4))
            .and_then(|row| {
                usize::try_from(height)
                    .ok()
                    .and_then(|h| row.checked_mul(h))
            })
            .ok_or("Capture dimensions overflow")?;
        if len > self.max_frame_bytes {
            return Err("The selected source exceeds the frame memory budget".into());
        }
        Ok(len)
    }
}

#[derive(Default)]
struct LatestState {
    frame: Option<RawFrame>,
    replaced: u64,
    closed: bool,
}

#[derive(Clone, Default)]
pub struct LatestFrames {
    inner: Arc<(Mutex<LatestState>, Condvar)>,
}

impl LatestFrames {
    pub fn put(&self, frame: RawFrame) -> Result<(), String> {
        let expected = usize::try_from(frame.width)
            .ok()
            .and_then(|width| width.checked_mul(4))
            .and_then(|row| {
                usize::try_from(frame.height)
                    .ok()
                    .and_then(|height| row.checked_mul(height))
            })
            .ok_or("Raw frame dimensions overflow")?;
        if expected == 0 || expected > 128 * 1024 * 1024 || frame.bytes.len() != expected {
            return Err("Raw frame is not a bounded packed image".into());
        }
        let mut state = self.inner.0.lock().map_err(|_| "Capture queue poisoned")?;
        if state.closed {
            return Err("Capture stopped".into());
        }
        if state.frame.replace(frame).is_some() {
            state.replaced = state.replaced.saturating_add(1);
        }
        self.inner.1.notify_one();
        Ok(())
    }

    pub fn take_latest(&self) -> Option<RawFrame> {
        self.inner.0.lock().ok()?.frame.take()
    }

    pub fn wait_latest(&self, timeout: Duration) -> Option<RawFrame> {
        let state = self.inner.0.lock().ok()?;
        let (mut state, _) = self
            .inner
            .1
            .wait_timeout_while(state, timeout, |s| s.frame.is_none() && !s.closed)
            .ok()?;
        state.frame.take()
    }

    pub fn replaced(&self) -> u64 {
        self.inner.0.lock().map(|s| s.replaced).unwrap_or(0)
    }

    pub fn close(&self) {
        if let Ok(mut state) = self.inner.0.lock() {
            state.closed = true;
            state.frame = None;
        }
        self.inner.1.notify_all();
    }
}

/// Produces explicit black pixels for a source's neutral-content notification.
pub fn neutral_frame(
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    limits: CaptureLimits,
) -> Result<RawFrame, String> {
    let len = limits.packed_len(width, height)?;
    let mut bytes = vec![0; len];
    for alpha in bytes.iter_mut().skip(3).step_by(4) {
        *alpha = 255;
    }
    Ok(RawFrame {
        width,
        height,
        pixel_format,
        bytes: bytes.into(),
        captured_at: Instant::now(),
    })
}

/// Copies only negotiated packed RGB(A) rows. Padding and unrelated bytes never enter the encoder.
#[expect(
    clippy::too_many_arguments,
    reason = "Capture metadata stays explicit at the checked native-buffer boundary"
)]
pub fn copy_packed_frame(
    mapped: &[u8],
    offset: usize,
    chunk_size: usize,
    stride: i32,
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    unused_alpha: bool,
    limits: CaptureLimits,
) -> Result<RawFrame, String> {
    let packed_len = limits.packed_len(width, height)?;
    let row_bytes = usize::try_from(width)
        .map_err(|_| "Invalid width")?
        .checked_mul(4)
        .ok_or("Capture row overflow")?;
    let stride = usize::try_from(stride).map_err(|_| "Negative capture stride is unsupported")?;
    if stride < row_bytes {
        return Err("Capture stride is shorter than one pixel row".into());
    }
    let rows = usize::try_from(height).map_err(|_| "Invalid height")?;
    let occupied = stride
        .checked_mul(rows - 1)
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or("Capture stride overflow")?;
    let end = offset
        .checked_add(chunk_size)
        .ok_or("Capture chunk overflow")?;
    if occupied > chunk_size || end > mapped.len() {
        return Err("Capture chunk does not contain the negotiated image".into());
    }
    let source = &mapped[offset..end];
    let mut bytes = Vec::with_capacity(packed_len);
    for row in 0..rows {
        let start = row.checked_mul(stride).ok_or("Capture row overflow")?;
        bytes.extend_from_slice(&source[start..start + row_bytes]);
    }
    if unused_alpha {
        for alpha in bytes.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
    }
    Ok(RawFrame {
        width,
        height,
        pixel_format,
        bytes: bytes.into(),
        captured_at: Instant::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(value: u8) -> RawFrame {
        RawFrame {
            width: 1,
            height: 1,
            pixel_format: PixelFormat::Bgra,
            bytes: vec![value; 4].into(),
            captured_at: Instant::now(),
        }
    }

    #[test]
    fn stride_and_offset_copy_only_visible_pixels() {
        let mapped = [99, 98, 1, 2, 3, 0, 77, 76, 4, 5, 6, 0, 66, 65];
        let frame = copy_packed_frame(
            &mapped,
            2,
            10,
            6,
            1,
            2,
            PixelFormat::Bgra,
            true,
            CaptureLimits::default(),
        )
        .unwrap();
        assert_eq!(frame.bytes.as_ref(), [1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn truncated_and_wrapped_chunks_are_rejected() {
        let limits = CaptureLimits::default();
        assert!(
            copy_packed_frame(&[0; 8], 1, 8, 4, 1, 2, PixelFormat::Rgba, false, limits).is_err()
        );
        assert!(
            copy_packed_frame(
                &[0; 8],
                usize::MAX,
                8,
                4,
                1,
                2,
                PixelFormat::Rgba,
                false,
                limits
            )
            .is_err()
        );
        assert!(
            copy_packed_frame(&[0; 8], 0, 8, -4, 1, 2, PixelFormat::Rgba, false, limits).is_err()
        );
        assert!(
            copy_packed_frame(&[0; 8], 0, 8, 3, 1, 2, PixelFormat::Rgba, false, limits).is_err()
        );
    }

    #[test]
    fn excessive_dimensions_fail_before_allocating() {
        assert!(
            CaptureLimits::default()
                .packed_len(u32::MAX, u32::MAX)
                .is_err()
        );
        assert!(CaptureLimits::default().packed_len(0, 1).is_err());
        assert!(
            CaptureLimits {
                max_frame_bytes: 3,
                ..CaptureLimits::default()
            }
            .packed_len(1, 1)
            .is_err()
        );
    }

    #[test]
    fn rotated_four_k_capture_has_the_same_memory_bound() {
        let limits = CaptureLimits::default();
        assert_eq!(limits.packed_len(3840, 2160).unwrap(), 33_177_600);
        assert_eq!(limits.packed_len(2160, 3840).unwrap(), 33_177_600);
        assert!(limits.packed_len(4096, 4096).is_err());
    }

    #[test]
    fn neutral_content_is_black_and_opaque() {
        let frame = neutral_frame(2, 1, PixelFormat::Rgba, CaptureLimits::default()).unwrap();
        assert_eq!(frame.bytes.as_ref(), [0, 0, 0, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn latest_frame_replaces_backlog_and_close_discards_pixels() {
        let slot = LatestFrames::default();
        slot.put(sample(1)).unwrap();
        slot.put(sample(2)).unwrap();
        assert_eq!(slot.replaced(), 1);
        assert_eq!(slot.take_latest().unwrap().bytes.as_ref(), [2; 4]);
        slot.put(sample(3)).unwrap();
        slot.close();
        assert!(slot.take_latest().is_none());
        assert!(slot.put(sample(4)).is_err());
        assert!(slot.wait_latest(Duration::ZERO).is_none());
    }

    #[test]
    fn invalid_frame_cannot_replace_a_queued_image() {
        let slot = LatestFrames::default();
        slot.put(sample(1)).unwrap();
        let mut broken = sample(2);
        broken.bytes = vec![2; 3].into();
        assert!(slot.put(broken).is_err());
        assert_eq!(slot.replaced(), 0);
        assert_eq!(slot.take_latest().unwrap().bytes.as_ref(), [1; 4]);
    }
}
