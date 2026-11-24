#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Instant;

/// Local provider lifetime. Endpoint credentials stay immutable for this owner.
#[derive(Clone, Debug)]
pub struct ProviderContext {
    pub account_id: String,
    pub generation: u64,
    pub endpoint: centeral_sdk::Endpoint,
}

/// A single negotiated stream, not the unrelated local provider generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamBinding {
    pub local_account: String,
    pub remote_account: String,
    pub session_id: String,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba,
    Bgra,
}

/// Packed, owned pixels. `captured_at` is a local monotonic observation only.
#[derive(Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    pub bytes: Arc<[u8]>,
    pub captured_at: Instant,
}

impl std::fmt::Debug for RawFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pixel_format", &self.pixel_format)
            .field("byte_len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct EncodedFrame {
    pub binding: StreamBinding,
    pub bytes: Arc<[u8]>,
    pub pts90k: u64,
    pub keyframe: bool,
    pub captured_at: Instant,
    pub encoded_at: Instant,
}

impl std::fmt::Debug for EncodedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncodedFrame")
            .field("binding", &self.binding)
            .field("byte_len", &self.bytes.len())
            .field("pts90k", &self.pts90k)
            .field("keyframe", &self.keyframe)
            .finish_non_exhaustive()
    }
}

/// Remote presentation timestamps are media positions, never local clock values.
#[derive(Clone)]
pub struct ReceivedFrame {
    pub binding: StreamBinding,
    pub bytes: Arc<[u8]>,
    pub pts90k: u64,
    pub keyframe: bool,
    pub reset_decoder: bool,
    pub received_at: Instant,
}

impl std::fmt::Debug for ReceivedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReceivedFrame")
            .field("binding", &self.binding)
            .field("byte_len", &self.bytes.len())
            .field("pts90k", &self.pts90k)
            .field("keyframe", &self.keyframe)
            .field("reset_decoder", &self.reset_decoder)
            .finish_non_exhaustive()
    }
}
