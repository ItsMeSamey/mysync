//! Bounded JNI handoff of complete H.264 access units.
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

pub const MAX_ACCESS_UNIT: usize = 4 * 1024 * 1024;
const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;
const MAX_QUEUED_FRAMES: usize = 3;
pub const HEADER_BYTES: usize = 40;

pub struct Frame {
    pub bytes: Arc<[u8]>,
    pub timestamp_90khz: u64,
    pub keyframe: bool,
    pub reset_decoder: bool,
    pub received_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Queued,
    AwaitingKeyframe,
    RequestKeyframe,
    Closed,
}

/// The queue drops a compressed chain only as a whole and requires a new IDR.
/// It never presents a surviving dependent frame after losing its references.
pub struct FrameMailbox {
    frames: VecDeque<Frame>,
    bytes: usize,
    awaiting_keyframe: bool,
    keyframe_requested: bool,
    closed: bool,
}

impl Default for FrameMailbox {
    fn default() -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            awaiting_keyframe: true,
            keyframe_requested: false,
            closed: false,
        }
    }
}

impl FrameMailbox {
    pub fn push(&mut self, mut frame: Frame) -> Admission {
        if self.closed {
            return Admission::Closed;
        }
        if frame.bytes.is_empty() || frame.bytes.len() > MAX_ACCESS_UNIT {
            return self.lose_chain();
        }
        if frame.reset_decoder {
            self.discard_chain();
        }
        if self.frames.len() == MAX_QUEUED_FRAMES
            || self.bytes.saturating_add(frame.bytes.len()) > MAX_QUEUED_BYTES
        {
            self.discard_chain();
        }
        if self.awaiting_keyframe {
            if !frame.keyframe {
                return self.request_once();
            }
            frame.reset_decoder = true;
            self.awaiting_keyframe = false;
            self.keyframe_requested = false;
        }
        self.bytes += frame.bytes.len();
        self.frames.push_back(frame);
        Admission::Queued
    }

    pub fn lose_chain(&mut self) -> Admission {
        if self.closed {
            return Admission::Closed;
        }
        self.discard_chain();
        self.request_once()
    }

    fn discard_chain(&mut self) {
        self.frames.clear();
        self.bytes = 0;
        self.awaiting_keyframe = true;
    }

    fn request_once(&mut self) -> Admission {
        if self.keyframe_requested {
            Admission::AwaitingKeyframe
        } else {
            self.keyframe_requested = true;
            Admission::RequestKeyframe
        }
    }

    pub fn take_packet(
        &mut self,
        ui_stream_generation: u64,
        now: Instant,
    ) -> Result<Option<Vec<u8>>, String> {
        if self.closed {
            return Ok(None);
        }
        let Some(frame) = self.frames.pop_front() else {
            return Ok(None);
        };
        self.bytes -= frame.bytes.len();
        let mut result = Vec::new();
        if result
            .try_reserve_exact(HEADER_BYTES + frame.bytes.len())
            .is_err()
        {
            self.discard_chain();
            return Err("The desktop frame could not be allocated".into());
        }
        result.extend_from_slice(b"CDVF");
        result.extend_from_slice(&1_u16.to_le_bytes());
        let flags = u16::from(frame.keyframe) | (u16::from(frame.reset_decoder) << 1);
        result.extend_from_slice(&flags.to_le_bytes());
        result.extend_from_slice(&ui_stream_generation.to_le_bytes());
        result.extend_from_slice(&frame.timestamp_90khz.to_le_bytes());
        // This is a local Rust receive-to-poll interval, not a remote clock value.
        let dwell = now
            .saturating_duration_since(frame.received_at)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        result.extend_from_slice(&dwell.to_le_bytes());
        result.extend_from_slice(&(frame.bytes.len() as u32).to_le_bytes());
        result.extend_from_slice(&0_u32.to_le_bytes());
        result.extend_from_slice(&frame.bytes);
        Ok(Some(result))
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.frames.clear();
        self.bytes = 0;
        self.awaiting_keyframe = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn frame(bytes: usize, keyframe: bool, now: Instant) -> Frame {
        Frame {
            bytes: vec![0x65; bytes].into(),
            timestamp_90khz: 90_000,
            keyframe,
            reset_decoder: false,
            received_at: now,
        }
    }

    #[test]
    fn a_stalled_viewer_never_receives_a_surviving_dependent_chain() {
        let now = Instant::now();
        let mut mailbox = FrameMailbox::default();
        assert_eq!(mailbox.push(frame(4, true, now)), Admission::Queued);
        assert_eq!(mailbox.push(frame(4, false, now)), Admission::Queued);
        assert_eq!(mailbox.push(frame(4, false, now)), Admission::Queued);
        assert_eq!(
            mailbox.push(frame(4, false, now)),
            Admission::RequestKeyframe
        );
        assert!(mailbox.take_packet(9, now).unwrap().is_none());
        assert_eq!(
            mailbox.push(frame(4, false, now)),
            Admission::AwaitingKeyframe
        );
        assert_eq!(mailbox.push(frame(4, true, now)), Admission::Queued);
        let packet = mailbox.take_packet(9, now).unwrap().unwrap();
        assert_eq!(u16::from_le_bytes(packet[6..8].try_into().unwrap()), 3);
    }

    #[test]
    fn byte_limit_also_discards_reference_chain() {
        let now = Instant::now();
        let mut mailbox = FrameMailbox::default();
        assert_eq!(
            mailbox.push(frame(MAX_ACCESS_UNIT, true, now)),
            Admission::Queued
        );
        assert_eq!(
            mailbox.push(frame(MAX_ACCESS_UNIT, false, now)),
            Admission::Queued
        );
        assert_eq!(
            mailbox.push(frame(1, false, now)),
            Admission::RequestKeyframe
        );
        assert_eq!(mailbox.bytes, 0);
        assert_eq!(mailbox.frames.len(), 0);
    }

    #[test]
    fn packet_binds_local_generation_and_reports_only_local_dwell() {
        let now = Instant::now();
        let mut mailbox = FrameMailbox::default();
        mailbox.push(frame(4, true, now));
        let packet = mailbox
            .take_packet(73, now + Duration::from_millis(2))
            .unwrap()
            .unwrap();
        assert_eq!(&packet[..4], b"CDVF");
        assert_eq!(packet.len(), HEADER_BYTES + 4);
        assert_eq!(u64::from_le_bytes(packet[8..16].try_into().unwrap()), 73);
        assert_eq!(
            u64::from_le_bytes(packet[16..24].try_into().unwrap()),
            90_000
        );
        assert_eq!(
            u64::from_le_bytes(packet[24..32].try_into().unwrap()),
            2_000_000
        );
        assert_eq!(u32::from_le_bytes(packet[32..36].try_into().unwrap()), 4);
        assert_eq!(&packet[36..40], &[0; 4]);
    }

    #[test]
    fn close_discards_pending_bytes_and_rejects_late_callback() {
        let now = Instant::now();
        let mut mailbox = FrameMailbox::default();
        mailbox.push(frame(4, true, now));
        mailbox.close();
        assert_eq!(mailbox.push(frame(4, true, now)), Admission::Closed);
        assert!(mailbox.take_packet(73, now).unwrap().is_none());
        assert_eq!(mailbox.bytes, 0);
    }
}
