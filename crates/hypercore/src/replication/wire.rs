//! Hypercore 11 channel message codec.
//!
//! The replication scheduler consumes these messages; keeping the discriminant
//! mapping here makes the JS wire contract explicit and testable.

use compact_encoding::{CompactEncoding, EncodingError};

use super::protomux::Frame;

use crate::messages::{
    WireBitfield, WireCancel, WireData, WireExtension, WireNoData, WireRange, WireRequest,
    WireSync, WireWant,
};

/// Hypercore 11's Protomux message indices, in protocol order.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "wire messages stay inline to avoid one heap allocation per replication frame"
)]
pub enum WireMessage {
    /// Synchronization state.
    Sync(WireSync),
    /// Merkle/block/seek request.
    Request(WireRequest),
    /// Cancel a previous request.
    Cancel(WireCancel),
    /// Requested proof/data response.
    Data(WireData),
    /// Negative request response.
    NoData(WireNoData),
    /// Subscribe to availability for a range.
    Want(WireWant),
    /// Remove an availability subscription.
    Unwant(WireWant),
    /// Availability bitfield response.
    Bitfield(WireBitfield),
    /// Availability range update.
    Range(WireRange),
    /// Extension message.
    Extension(WireExtension),
}

impl WireMessage {
    /// Protomux message id for `sync`.
    pub const SYNC: u64 = 0;
    /// Protomux message id for `request`.
    pub const REQUEST: u64 = 1;
    /// Protomux message id for `cancel`.
    pub const CANCEL: u64 = 2;
    /// Protomux message id for `data`.
    pub const DATA: u64 = 3;
    /// Protomux message id for `no-data`.
    pub const NO_DATA: u64 = 4;
    /// Protomux message id for `want`.
    pub const WANT: u64 = 5;
    /// Protomux message id for `unwant`.
    pub const UNWANT: u64 = 6;
    /// Protomux message id for `bitfield`.
    pub const BITFIELD: u64 = 7;
    /// Protomux message id for `range`.
    pub const RANGE: u64 = 8;
    /// Protomux message id for `extension`.
    pub const EXTENSION: u64 = 9;

    /// Return this message's Hypercore Protomux message id.
    pub const fn message_id(&self) -> u64 {
        match self {
            Self::Sync(_) => Self::SYNC,
            Self::Request(_) => Self::REQUEST,
            Self::Cancel(_) => Self::CANCEL,
            Self::Data(_) => Self::DATA,
            Self::NoData(_) => Self::NO_DATA,
            Self::Want(_) => Self::WANT,
            Self::Unwant(_) => Self::UNWANT,
            Self::Bitfield(_) => Self::BITFIELD,
            Self::Range(_) => Self::RANGE,
            Self::Extension(_) => Self::EXTENSION,
        }
    }

    /// Return the compact-encoded payload size, excluding Protomux framing.
    pub fn encoded_payload_size(&self) -> Result<usize, EncodingError> {
        match self {
            Self::Sync(v) => v.encoded_size(),
            Self::Request(v) => v.encoded_size(),
            Self::Cancel(v) => v.encoded_size(),
            Self::Data(v) => v.encoded_size(),
            Self::NoData(v) => v.encoded_size(),
            Self::Want(v) | Self::Unwant(v) => v.encoded_size(),
            Self::Bitfield(v) => v.encoded_size(),
            Self::Range(v) => v.encoded_size(),
            Self::Extension(v) => v.encoded_size(),
        }
    }

    /// Encode only the Hypercore message payload into `buffer`.
    pub fn encode_payload<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        match self {
            Self::Sync(v) => v.encode(buffer),
            Self::Request(v) => v.encode(buffer),
            Self::Cancel(v) => v.encode(buffer),
            Self::Data(v) => v.encode(buffer),
            Self::NoData(v) => v.encode(buffer),
            Self::Want(v) | Self::Unwant(v) => v.encode(buffer),
            Self::Bitfield(v) => v.encode(buffer),
            Self::Range(v) => v.encode(buffer),
            Self::Extension(v) => v.encode(buffer),
        }
    }

    /// Encode this Hypercore message as one complete Protomux frame.
    pub fn encode_frame(&self, channel_id: u64) -> Result<Vec<u8>, EncodingError> {
        let mut payload = vec![0u8; self.encoded_payload_size()?];
        let rest = self.encode_payload(&mut payload)?;
        debug_assert!(rest.is_empty());
        Frame::raw_message(channel_id, self.message_id(), &payload)
    }

    /// Decode one Hypercore message payload by Protomux message id.
    pub fn decode(message_id: u64, payload: &[u8]) -> Result<Self, EncodingError> {
        macro_rules! decode_compat {
            ($ty:ty, $variant:ident) => {{
                let (value, _) = <$ty>::decode(payload)?;
                Ok(Self::$variant(value))
            }};
        }
        match message_id {
            Self::SYNC => decode_compat!(WireSync, Sync),
            Self::REQUEST => decode_compat!(WireRequest, Request),
            Self::CANCEL => decode_compat!(WireCancel, Cancel),
            Self::DATA => decode_compat!(WireData, Data),
            Self::NO_DATA => decode_compat!(WireNoData, NoData),
            Self::WANT => decode_compat!(WireWant, Want),
            Self::UNWANT => decode_compat!(WireWant, Unwant),
            Self::BITFIELD => decode_compat!(WireBitfield, Bitfield),
            Self::RANGE => decode_compat!(WireRange, Range),
            Self::EXTENSION => {
                // Extension's message is c.raw, so its decoder intentionally consumes the remainder.
                let (value, _) = WireExtension::decode(payload)?;
                Ok(Self::Extension(value))
            }
            _ => Err(EncodingError::invalid_data(
                "unknown Hypercore wire message id",
            )),
        }
    }

    /// Decode a normal Protomux frame into a Hypercore message.
    pub fn decode_frame(frame: &Frame) -> Result<Option<(u64, Self)>, EncodingError> {
        let Frame::Message {
            channel_id,
            message_id,
            payload,
        } = frame
        else {
            return Ok(None);
        };
        if *message_id > Self::EXTENSION {
            return Ok(None);
        }
        Ok(Some((*channel_id, Self::decode(*message_id, payload)?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(message: &WireMessage) {
        let mut payload = vec![0; message.encoded_payload_size().unwrap()];
        let rest = message.encode_payload(&mut payload).unwrap();
        assert!(rest.is_empty());
        let decoded = WireMessage::decode(message.message_id(), &payload).unwrap();
        assert_eq!(&decoded, message);
    }

    #[test]
    fn all_small_messages_roundtrip() {
        roundtrip(&WireMessage::Sync(WireSync {
            fork: 2,
            length: 17,
            remote_length: 9,
            can_upgrade: true,
            uploading: true,
            downloading: false,
            has_manifest: true,
            allow_push: false,
        }));
        roundtrip(&WireMessage::Cancel(WireCancel { request: 91 }));
        roundtrip(&WireMessage::Want(WireWant {
            start: 4,
            length: 8,
            any: true,
        }));
        roundtrip(&WireMessage::Unwant(WireWant {
            start: 4,
            length: 8,
            any: false,
        }));
        roundtrip(&WireMessage::Range(WireRange {
            drop: false,
            start: 12,
            length: 1,
        }));
        roundtrip(&WireMessage::NoData(WireNoData {
            request: 7,
            reason: 2,
        }));
        roundtrip(&WireMessage::Extension(WireExtension {
            name: "x".into(),
            message: vec![1, 2, 3],
        }));
    }

    #[test]
    fn arbitrary_wire_payloads_never_panic() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for case in 0..10_000u64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = (state as usize) & 0xff;
            let mut bytes = vec![0u8; len];
            for byte in &mut bytes {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *byte = state as u8;
            }
            let message_id = case % 12;
            let _ = WireMessage::decode(message_id, &bytes);
        }
    }

    #[test]
    fn framed_decoders_ignore_trailing_payload_like_javascript() {
        let sync = WireMessage::Sync(WireSync {
            fork: 0,
            length: 1,
            remote_length: 0,
            can_upgrade: false,
            uploading: true,
            downloading: true,
            has_manifest: false,
            allow_push: false,
        });
        let mut payload = vec![0; sync.encoded_payload_size().unwrap()];
        assert!(sync.encode_payload(&mut payload).unwrap().is_empty());
        payload.push(0xff);
        assert_eq!(
            WireMessage::decode(WireMessage::SYNC, &payload).unwrap(),
            sync
        );
    }

    #[test]
    fn decode_frame_ignores_unknown_message_ids_like_protomux_js() {
        let frame = Frame::Message {
            channel_id: 1,
            message_id: 10,
            payload: vec![0xff],
        };
        assert!(WireMessage::decode_frame(&frame).unwrap().is_none());
    }

    #[test]
    fn extension_name_uses_javascript_lossy_utf8_decode() {
        let decoded = WireMessage::decode(WireMessage::EXTENSION, &[1, 0xff, 1, 2]).unwrap();
        let WireMessage::Extension(extension) = decoded else {
            panic!()
        };
        assert_eq!(extension.name, "�");
        assert_eq!(extension.message, vec![1, 2]);
    }
}
