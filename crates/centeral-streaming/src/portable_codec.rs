#![forbid(unsafe_code)]

//! Portable software H.264. The session owner supplies ordered complete access
//! units and runs these synchronous adapters on its joined media worker.

use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig, Flush};
use openh264::encoder::{
    BitRate, ColorPrimaries, Complexity, Encoder, EncoderConfig, FrameRate, FrameType,
    IntraFramePeriod, Profile, RateControlMode, SpsPpsStrategy, TransferCharacteristics, UsageType,
    VuiConfig,
};
use openh264::formats::{BgraSliceU8, RgbaSliceU8, YUVBuffer, YUVSource};
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

const MAX_RAW_BYTES: usize = 64 * 1024 * 1024;
const MAX_ACCESS_UNIT_BYTES: usize = 8 * 1024 * 1024;
const MAX_PARAMETER_SET_BYTES: usize = 64 * 1024;
const MAX_NALS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra,
    Rgba,
}

#[derive(Clone, Copy)]
pub struct PackedFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub bytes: &'a [u8],
    pub captured_at: Instant,
}

impl fmt::Debug for PackedFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackedFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .field("byte_len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct EncodedAccessUnit {
    pub bytes: Arc<[u8]>,
    pub pts90k: u64,
    /// True only for an IDR accompanied by SPS and PPS in this access unit.
    pub keyframe: bool,
    pub captured_at: Instant,
    pub encoded_at: Instant,
}

impl fmt::Debug for EncodedAccessUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncodedAccessUnit")
            .field("byte_len", &self.bytes.len())
            .field("pts90k", &self.pts90k)
            .field("keyframe", &self.keyframe)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub bitrate: u32,
}

impl Config {
    pub fn validate(self) -> Result<Self, Error> {
        packed_len(self.width, self.height)?;
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(Error::Invalid("H.264 output dimensions must be even"));
        }
        if self.width.max(self.height) > 3840 || self.width.min(self.height) > 2160 {
            return Err(Error::Invalid(
                "OpenH264 output exceeds its supported dimensions",
            ));
        }
        if !(1..=120).contains(&self.max_fps) {
            return Err(Error::Invalid("frame rate must be between 1 and 120"));
        }
        if !(100_000..=100_000_000).contains(&self.bitrate) {
            return Err(Error::Invalid(
                "bitrate must be between 100 Kbit/s and 100 Mbit/s",
            ));
        }
        Ok(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid(&'static str),
    Codec(String),
    NeedsKeyframe,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::Codec(message) => write!(f, "OpenH264: {message}"),
            Self::NeedsKeyframe => f.write_str("waiting for a complete H.264 keyframe"),
        }
    }
}

impl std::error::Error for Error {}

fn packed_len(width: u32, height: u32) -> Result<usize, Error> {
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err(Error::Invalid(
            "video dimensions are outside the supported range",
        ));
    }
    let len = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(Error::Invalid("video dimensions overflow"))?;
    if len > MAX_RAW_BYTES {
        return Err(Error::Invalid(
            "video frame exceeds the 64 MiB raw-frame limit",
        ));
    }
    Ok(len)
}

fn codec_error(error: openh264::Error) -> Error {
    Error::Codec(error.to_string())
}

/// Software fallback: this reports neither hardware acceleration nor a latency
/// target. Caller backpressure must stop encode admission rather than drop AUs.
pub struct PortableEncoder {
    encoder: Encoder,
    config: Config,
    yuv: YUVBuffer,
    resized: Vec<u8>,
    last_pts: Option<u64>,
    last_capture: Option<Instant>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    needs_idr: bool,
}

impl PortableEncoder {
    pub fn new(config: Config) -> Result<Self, Error> {
        let config = config.validate()?;
        let encoder = Encoder::with_api_config(
            OpenH264API::from_source(),
            EncoderConfig::new()
                .usage_type(UsageType::ScreenContentRealTime)
                .rate_control_mode(RateControlMode::Bitrate)
                .bitrate(BitRate::from_bps(config.bitrate))
                .max_frame_rate(FrameRate::from_hz(config.max_fps as f32))
                .skip_frames(true)
                .profile(Profile::Baseline)
                .complexity(Complexity::Low)
                // The wrapper converts packed SDR RGB using a limited-range
                // BT.601 matrix; announce that matrix to native phone decoders.
                .vui(
                    VuiConfig::bt601()
                        .color_primaries(ColorPrimaries::Bt709)
                        .transfer_characteristics(TransferCharacteristics::Srgb),
                )
                .sps_pps_strategy(SpsPpsStrategy::ConstantId)
                .intra_frame_period(IntraFramePeriod::from_num_frames(config.max_fps))
                .num_threads(1),
        )
        .map_err(codec_error)?;
        Ok(Self {
            encoder,
            config,
            yuv: YUVBuffer::new(config.width as usize, config.height as usize),
            resized: Vec::new(),
            last_pts: None,
            last_capture: None,
            sps: None,
            pps: None,
            needs_idr: true,
        })
    }

    pub fn request_keyframe(&mut self) {
        self.needs_idr = true;
    }

    pub fn encode(
        &mut self,
        frame: PackedFrame<'_>,
        pts90k: u64,
    ) -> Result<Option<EncodedAccessUnit>, Error> {
        if frame.bytes.len() != packed_len(frame.width, frame.height)? {
            return Err(Error::Invalid(
                "packed capture bytes do not match dimensions",
            ));
        }
        if frame.captured_at > Instant::now() {
            return Err(Error::Invalid("capture timestamp is in the future"));
        }
        if self.last_pts.is_some_and(|previous| pts90k <= previous)
            || self
                .last_capture
                .is_some_and(|previous| frame.captured_at <= previous)
        {
            return Err(Error::Invalid("capture timestamps must increase"));
        }
        // Validate before the safe wrapper's timestamp-to-i64 conversion.
        let milliseconds = pts90k / 90;
        if milliseconds > i64::MAX as u64 {
            return Err(Error::Invalid("video timestamp is outside the codec range"));
        }

        let dimensions = (self.config.width as usize, self.config.height as usize);
        let input = if frame.width == self.config.width && frame.height == self.config.height {
            frame.bytes
        } else {
            resize_packed(
                frame,
                self.config.width,
                self.config.height,
                &mut self.resized,
            )?;
            self.resized.as_slice()
        };
        match frame.format {
            PixelFormat::Bgra => self.yuv.read_rgb8(BgraSliceU8::new(input, dimensions)),
            PixelFormat::Rgba => self.yuv.read_rgb8(RgbaSliceU8::new(input, dimensions)),
        }
        if self.needs_idr && self.last_pts.is_some() {
            self.encoder.force_intra_frame();
        }
        let required_recovery = self.needs_idr;
        // Any failure after admission may leave a reference picture unreported.
        // Only successful output of this AU clears the recovery requirement.
        self.needs_idr = true;
        let bitstream = self
            .encoder
            .encode_at(&self.yuv, openh264::Timestamp::from_millis(milliseconds))
            .map_err(codec_error)?;
        self.last_pts = Some(pts90k);
        self.last_capture = Some(frame.captured_at);

        if bitstream.frame_type() == FrameType::Skip {
            self.needs_idr = required_recovery;
            return Ok(None);
        }
        if bitstream.frame_type() == FrameType::Invalid {
            self.needs_idr = true;
            return Err(Error::Codec("encoder did not produce a valid frame".into()));
        }

        // Inspect the wrapper's complete NAL slices before allocating the output.
        let mut nals = Vec::new();
        let mut bytes = 0usize;
        let mut summary = NalSummary::default();
        let mut staged_sps = None;
        let mut staged_pps = None;
        if bitstream.num_layers() > MAX_NALS {
            return Err(Error::Invalid("too many encoded layers"));
        }
        let layers = (0..bitstream.num_layers())
            .map(|index| {
                bitstream
                    .layer(index)
                    .ok_or_else(|| Error::Codec("encoder layer is missing".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for layer in &layers {
            for nal_index in 0..layer.nal_count() {
                if nals.len() == MAX_NALS {
                    self.needs_idr = true;
                    return Err(Error::Invalid("too many NAL units in one access unit"));
                }
                let nal = layer
                    .nal_unit(nal_index)
                    .ok_or(Error::Codec("encoder NAL unit is missing".into()))?;
                let kind = annex_b_kind(nal)?;
                summary.observe(kind);
                bytes = bytes
                    .checked_add(nal.len())
                    .ok_or(Error::Invalid("access unit length overflow"))?;
                if bytes > MAX_ACCESS_UNIT_BYTES {
                    self.needs_idr = true;
                    return Err(Error::Invalid("encoded access unit exceeds 8 MiB"));
                }
                if kind == 7 || kind == 8 {
                    if nal.len() > MAX_PARAMETER_SET_BYTES {
                        self.needs_idr = true;
                        return Err(Error::Invalid(
                            "H.264 parameter set exceeds the supported limit",
                        ));
                    }
                    if kind == 7 {
                        staged_sps = Some(nal.to_vec());
                    } else {
                        staged_pps = Some(nal.to_vec());
                    }
                }
                nals.push(nal);
            }
        }
        if !summary.vcl {
            self.needs_idr = true;
            return Err(Error::Codec("encoder produced no video picture".into()));
        }

        let prefix_configuration = summary.idr && (!summary.sps || !summary.pps);
        let sps = if prefix_configuration {
            staged_sps
                .as_deref()
                .or(self.sps.as_deref())
                .ok_or(Error::NeedsKeyframe)?
        } else {
            &[]
        };
        let pps = if prefix_configuration {
            staged_pps
                .as_deref()
                .or(self.pps.as_deref())
                .ok_or(Error::NeedsKeyframe)?
        } else {
            &[]
        };
        let total = bytes
            .checked_add(sps.len())
            .and_then(|total| total.checked_add(pps.len()))
            .filter(|total| *total <= MAX_ACCESS_UNIT_BYTES)
            .ok_or(Error::Invalid("encoded access unit exceeds 8 MiB"))?;
        let mut output = Vec::with_capacity(total);
        // Keep an optional AUD first, then put SPS before PPS before the IDR.
        let leading_aud = nals
            .first()
            .copied()
            .filter(|nal| annex_b_kind(nal) == Ok(9));
        if let Some(aud) = leading_aud {
            output.extend_from_slice(aud);
        }
        output.extend_from_slice(sps);
        output.extend_from_slice(pps);
        for (index, nal) in nals.into_iter().enumerate() {
            if index == 0 && leading_aud.is_some() {
                continue;
            }
            if prefix_configuration && matches!(annex_b_kind(nal)?, 7 | 8) {
                continue;
            }
            output.extend_from_slice(nal);
        }
        let keyframe = summary.idr
            && (summary.sps || prefix_configuration)
            && (summary.pps || prefix_configuration);
        if required_recovery && !keyframe {
            // Do not release a delta frame after a previous output was rejected.
            return Ok(None);
        }
        if let Some(sps) = staged_sps {
            self.sps = Some(sps);
        }
        if let Some(pps) = staged_pps {
            self.pps = Some(pps);
        }
        self.needs_idr = false;
        Ok(Some(EncodedAccessUnit {
            bytes: output.into(),
            pts90k,
            keyframe,
            captured_at: frame.captured_at,
            encoded_at: Instant::now(),
        }))
    }
}

/// Checked bilinear scaling preserves the supplied packed channel order.
/// The output buffer is reused. The caller negotiates the output aspect ratio.
fn resize_packed(
    source: PackedFrame<'_>,
    width: u32,
    height: u32,
    target: &mut Vec<u8>,
) -> Result<(), Error> {
    let len = packed_len(width, height)?;
    if source.bytes.len() != packed_len(source.width, source.height)? {
        return Err(Error::Invalid("invalid source pixels"));
    }
    target.resize(len, 0);
    let sw = source.width as usize;
    let sh = source.height as usize;
    let dw = width as usize;
    let dh = height as usize;
    for y in 0..dh {
        let sy = ((y as f64 + 0.5) * sh as f64 / dh as f64 - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f64;
        for x in 0..dw {
            let sx = ((x as f64 + 0.5) * sw as f64 / dw as f64 - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f64;
            for channel in 0..4 {
                let top = f64::from(source.bytes[(y0 * sw + x0) * 4 + channel]) * (1.0 - fx)
                    + f64::from(source.bytes[(y0 * sw + x1) * 4 + channel]) * fx;
                let bottom = f64::from(source.bytes[(y1 * sw + x0) * 4 + channel]) * (1.0 - fx)
                    + f64::from(source.bytes[(y1 * sw + x1) * 4 + channel]) * fx;
                target[(y * dw + x) * 4 + channel] = (top * (1.0 - fy) + bottom * fy).round() as u8;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct DecodeLimits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_access_unit_bytes: usize,
}

impl DecodeLimits {
    fn validate(self) -> Result<Self, Error> {
        packed_len(self.max_width, self.max_height)?;
        if self.max_access_unit_bytes == 0 || self.max_access_unit_bytes > MAX_ACCESS_UNIT_BYTES {
            return Err(Error::Invalid(
                "decoder access-unit limit must be between 1 byte and 8 MiB",
            ));
        }
        Ok(self)
    }
}

#[derive(Clone)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub bytes: Arc<[u8]>,
    pub pts90k: u64,
    /// Local receiver times only; these are not the sender's capture clock.
    pub decode_started_at: Instant,
    pub decoded_at: Instant,
}

impl fmt::Debug for RgbaFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RgbaFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("byte_len", &self.bytes.len())
            .field("pts90k", &self.pts90k)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct DecodeResult {
    pub frame: Option<RgbaFrame>,
    /// The session owner sends one PLI when true, then waits for recovery.
    pub request_keyframe: bool,
}

pub struct PortableDecoder {
    decoder: Decoder,
    limits: DecodeLimits,
    waiting_for_idr: bool,
    requested_keyframe: bool,
    last_pts: Option<u64>,
}

impl PortableDecoder {
    pub fn new(limits: DecodeLimits) -> Result<Self, Error> {
        let limits = limits.validate()?;
        Ok(Self {
            decoder: Self::fresh_decoder()?,
            limits,
            waiting_for_idr: true,
            requested_keyframe: false,
            last_pts: None,
        })
    }

    fn fresh_decoder() -> Result<Decoder, Error> {
        Decoder::with_api_config(
            OpenH264API::from_source(),
            DecoderConfig::new().flush_after_decode(Flush::NoFlush),
        )
        .map_err(codec_error)
    }

    /// Call after transport loss, encoded-queue overflow or a renderer restart.
    /// No compressed packet is silently skipped while retaining old references.
    pub fn discontinuity(&mut self) {
        self.waiting_for_idr = true;
    }

    /// After a recoverable error, the owner can consume this one-shot request.
    /// Recovery is acknowledged only after the decoder accepts a complete IDR.
    pub fn take_keyframe_request(&mut self) -> bool {
        if !self.waiting_for_idr || self.requested_keyframe {
            return false;
        }
        self.requested_keyframe = true;
        true
    }

    fn wait_for_keyframe(&mut self) -> DecodeResult {
        let request_keyframe = self.take_keyframe_request();
        DecodeResult {
            frame: None,
            request_keyframe,
        }
    }

    pub fn decode(
        &mut self,
        bytes: &[u8],
        pts90k: u64,
        contiguous: bool,
    ) -> Result<DecodeResult, Error> {
        if bytes.is_empty() || bytes.len() > self.limits.max_access_unit_bytes {
            self.discontinuity();
            return Err(Error::Invalid(
                "encoded access unit is empty or exceeds the negotiated limit",
            ));
        }
        if self.last_pts.is_some_and(|previous| pts90k <= previous) {
            return Err(Error::Invalid("decoded frame timestamps must increase"));
        }
        if !contiguous {
            self.discontinuity();
        }
        let summary = summarize_access_unit(bytes).inspect_err(|_| {
            self.waiting_for_idr = true;
        })?;
        if self.waiting_for_idr && !summary.random_access() {
            return Ok(self.wait_for_keyframe());
        }
        if self.waiting_for_idr {
            self.decoder = Self::fresh_decoder()?;
        }
        // Accepted packet state differs from presentation: a valid IDR can be
        // buffered without a picture, and its next delta must still be admitted.
        self.waiting_for_idr = true;
        self.last_pts = Some(pts90k);
        let started = Instant::now();
        let result = self.decoder.decode(bytes);
        let picture = match result {
            Ok(Some(picture)) => picture,
            Ok(None) => {
                self.waiting_for_idr = false;
                self.requested_keyframe = false;
                return Ok(DecodeResult {
                    frame: None,
                    request_keyframe: false,
                });
            }
            Err(error) => {
                self.waiting_for_idr = true;
                return Err(codec_error(error));
            }
        };
        let (width, height) = picture.dimensions();
        let width =
            u32::try_from(width).map_err(|_| Error::Invalid("decoded width is unsupported"))?;
        let height =
            u32::try_from(height).map_err(|_| Error::Invalid("decoded height is unsupported"))?;
        if width > self.limits.max_width || height > self.limits.max_height {
            self.waiting_for_idr = true;
            return Err(Error::Invalid(
                "decoded dimensions exceed the negotiated limit",
            ));
        }
        // This bounds application output; OpenH264's internal decode allocation
        // has already occurred and is not represented as a hard memory sandbox.
        let mut rgba = vec![0; packed_len(width, height)?];
        picture.write_rgba8(&mut rgba);
        self.waiting_for_idr = false;
        self.requested_keyframe = false;
        self.last_pts = Some(pts90k);
        Ok(DecodeResult {
            frame: Some(RgbaFrame {
                width,
                height,
                bytes: rgba.into(),
                pts90k,
                decode_started_at: started,
                decoded_at: Instant::now(),
            }),
            request_keyframe: false,
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct NalSummary {
    sps: bool,
    pps: bool,
    idr: bool,
    vcl: bool,
}

impl NalSummary {
    fn observe(&mut self, kind: u8) {
        self.sps |= kind == 7;
        self.pps |= kind == 8;
        self.idr |= kind == 5;
        self.vcl |= matches!(kind, 1..=5);
    }

    fn random_access(self) -> bool {
        self.sps && self.pps && self.idr
    }
}

fn annex_b_kind(nal: &[u8]) -> Result<u8, Error> {
    let body = nal
        .strip_prefix(&[0, 0, 0, 1])
        .or_else(|| nal.strip_prefix(&[0, 0, 1]))
        .ok_or(Error::Invalid("H.264 access unit is not Annex B"))?;
    let header = *body.first().ok_or(Error::Invalid("empty H.264 NAL unit"))?;
    if header & 0x80 != 0 {
        return Err(Error::Invalid("invalid H.264 NAL header"));
    }
    Ok(header & 0x1f)
}

fn summarize_access_unit(bytes: &[u8]) -> Result<NalSummary, Error> {
    let mut summary = NalSummary::default();
    let mut count = 0usize;
    for nal in openh264::nal_units(bytes) {
        count += 1;
        if count > MAX_NALS {
            return Err(Error::Invalid("too many H.264 NAL units"));
        }
        summary.observe(annex_b_kind(nal)?);
    }
    if count == 0 || !summary.vcl {
        return Err(Error::Invalid("H.264 access unit has no video picture"));
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn config() -> Config {
        Config {
            width: 64,
            height: 64,
            max_fps: 30,
            bitrate: 500_000,
        }
    }

    fn image(format: PixelFormat) -> Vec<u8> {
        let color = match format {
            PixelFormat::Rgba => [220, 35, 20, 255],
            PixelFormat::Bgra => [20, 35, 220, 255],
        };
        color.repeat(64 * 64)
    }

    #[test]
    fn invalid_input_is_rejected_before_rgb_wrapper_assertions() {
        let mut encoder = PortableEncoder::new(config()).unwrap();
        let error = encoder
            .encode(
                PackedFrame {
                    width: 64,
                    height: 64,
                    format: PixelFormat::Rgba,
                    bytes: &[0; 7],
                    captured_at: Instant::now(),
                },
                0,
            )
            .unwrap_err();
        assert!(matches!(error, Error::Invalid(_)));
        assert!(
            Config {
                width: 63,
                ..config()
            }
            .validate()
            .is_err()
        );
        assert!(
            Config {
                width: 4096,
                height: 2160,
                ..config()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn actual_codec_roundtrip_preserves_channel_order_and_dimensions() {
        for format in [PixelFormat::Rgba, PixelFormat::Bgra] {
            let pixels = image(format);
            let mut encoder = PortableEncoder::new(config()).unwrap();
            let unit = encoder
                .encode(
                    PackedFrame {
                        width: 64,
                        height: 64,
                        format,
                        bytes: &pixels,
                        captured_at: Instant::now(),
                    },
                    0,
                )
                .unwrap()
                .unwrap();
            assert!(unit.keyframe);
            assert!(summarize_access_unit(&unit.bytes).unwrap().random_access());
            let mut decoder = PortableDecoder::new(DecodeLimits {
                max_width: 64,
                max_height: 64,
                max_access_unit_bytes: MAX_ACCESS_UNIT_BYTES,
            })
            .unwrap();
            let decoded = decoder.decode(&unit.bytes, 0, true).unwrap().frame.unwrap();
            assert_eq!(
                (decoded.width, decoded.height, decoded.bytes.len()),
                (64, 64, 64 * 64 * 4)
            );
            let center = (32 * 64 + 32) * 4;
            let rgb = &decoded.bytes[center..center + 3];
            assert!(rgb[0] > rgb[1].saturating_add(100));
            assert!(rgb[0] > rgb[2].saturating_add(100));
        }
    }

    #[test]
    fn packet_loss_recovers_only_from_actual_new_idr_and_headers() {
        let pixels = image(PixelFormat::Rgba);
        let now = Instant::now() - Duration::from_secs(1);
        let mut encoder = PortableEncoder::new(config()).unwrap();
        let mut decoder = PortableDecoder::new(DecodeLimits {
            max_width: 64,
            max_height: 64,
            max_access_unit_bytes: MAX_ACCESS_UNIT_BYTES,
        })
        .unwrap();
        let first = encoder
            .encode(
                PackedFrame {
                    width: 64,
                    height: 64,
                    format: PixelFormat::Rgba,
                    bytes: &pixels,
                    captured_at: now,
                },
                0,
            )
            .unwrap()
            .unwrap();
        assert!(
            decoder
                .decode(&first.bytes, 0, true)
                .unwrap()
                .frame
                .is_some()
        );
        decoder.discontinuity();
        // This actual previously emitted frame is not new and cannot advance state.
        assert!(decoder.decode(&first.bytes, 0, false).is_err());
        encoder.request_keyframe();
        let recovery = encoder
            .encode(
                PackedFrame {
                    width: 64,
                    height: 64,
                    format: PixelFormat::Rgba,
                    bytes: &pixels,
                    captured_at: now + Duration::from_millis(34),
                },
                3060,
            )
            .unwrap()
            .unwrap();
        assert!(recovery.keyframe);
        assert!(
            decoder
                .decode(&recovery.bytes, 3060, false)
                .unwrap()
                .frame
                .is_some()
        );
    }

    #[test]
    fn software_scaling_accepts_odd_source_without_wrapper_panic() {
        let source = PackedFrame {
            width: 3,
            height: 3,
            format: PixelFormat::Rgba,
            bytes: &[60; 36],
            captured_at: Instant::now(),
        };
        let mut output = Vec::new();
        resize_packed(source, 2, 2, &mut output).unwrap();
        assert_eq!(output, vec![60; 16]);
    }

    #[test]
    fn rejected_access_unit_requests_recovery_once() {
        let pixels = image(PixelFormat::Rgba);
        let mut encoder = PortableEncoder::new(config()).unwrap();
        let first = encoder
            .encode(
                PackedFrame {
                    width: 64,
                    height: 64,
                    format: PixelFormat::Rgba,
                    bytes: &pixels,
                    captured_at: Instant::now(),
                },
                0,
            )
            .unwrap()
            .unwrap();
        let mut decoder = PortableDecoder::new(DecodeLimits {
            max_width: 64,
            max_height: 64,
            max_access_unit_bytes: MAX_ACCESS_UNIT_BYTES,
        })
        .unwrap();
        assert!(
            decoder
                .decode(&first.bytes, 0, true)
                .unwrap()
                .frame
                .is_some()
        );
        // A delimiter-only unit is not the complete picture this API accepts.
        assert!(decoder.decode(&[0, 0, 1, 9, 0], 3000, true).is_err());
        assert!(decoder.take_keyframe_request());
        assert!(!decoder.take_keyframe_request());
    }

    #[test]
    fn application_decoder_output_respects_negotiated_dimensions() {
        let pixels = image(PixelFormat::Rgba);
        let mut encoder = PortableEncoder::new(config()).unwrap();
        let unit = encoder
            .encode(
                PackedFrame {
                    width: 64,
                    height: 64,
                    format: PixelFormat::Rgba,
                    bytes: &pixels,
                    captured_at: Instant::now(),
                },
                0,
            )
            .unwrap()
            .unwrap();
        let mut decoder = PortableDecoder::new(DecodeLimits {
            max_width: 32,
            max_height: 32,
            max_access_unit_bytes: MAX_ACCESS_UNIT_BYTES,
        })
        .unwrap();
        assert!(matches!(
            decoder.decode(&unit.bytes, 0, true),
            Err(Error::Invalid(_))
        ));
    }
}
