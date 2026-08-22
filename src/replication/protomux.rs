//! Minimal, byte-exact Protomux framing used by Hypercore replication.
//!
//! Protomux multiplexes logical channels over an already framed duplex stream.
//! Hypercore runs on protocol `hypercore/alpha`, keyed by the core discovery key.
//! This module intentionally owns only Protomux's frame grammar; transport
//! encryption and Hypercore request scheduling live above/below it.

use compact_encoding::{CompactEncoding, EncodingError, write_slice};

const CONTROL_CHANNEL: u64 = 0;
const CONTROL_BATCH: u64 = 0;
const CONTROL_OPEN: u64 = 1;
const CONTROL_REJECT: u64 = 2;
const CONTROL_CLOSE: u64 = 3;

fn optional_buffer_size(value: Option<&[u8]>) -> Result<usize, EncodingError> {
    match value {
        None => 0u64.encoded_size(),
        Some(value) => Ok((value.len() as u64).encoded_size()? + value.len()),
    }
}

fn encode_optional_buffer<'a>(
    value: Option<&[u8]>,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    match value {
        None => 0u64.encode(buffer),
        Some(value) => {
            let rest = (value.len() as u64).encode(buffer)?;
            write_slice(value, rest)
        }
    }
}

fn decode_optional_buffer(buffer: &[u8]) -> Result<(Option<Vec<u8>>, &[u8]), EncodingError> {
    let (encoded, rest) = crate::encoding::decode_uint(buffer)?;
    if encoded == 0 {
        return Ok((None, rest));
    }
    let len = usize::try_from(encoded)
        .map_err(|_| EncodingError::invalid_data("Protomux optional buffer too large"))?;
    if rest.len() < len {
        return Err(EncodingError::invalid_data(
            "truncated Protomux optional buffer",
        ));
    }
    Ok((Some(rest[..len].to_vec()), &rest[len..]))
}

fn encode_exact<T: CompactEncoding>(value: &T) -> Result<Vec<u8>, EncodingError> {
    let mut out = vec![0u8; value.encoded_size()?];
    let rest = value.encode(&mut out)?;
    debug_assert!(rest.is_empty());
    Ok(out)
}

/// A decoded Protomux frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Open a logical channel. `handshake` is the protocol-specific remainder.
    Open {
        /// Logical channel identifier.
        channel_id: u64,
        /// Protocol name.
        protocol: String,
        /// Optional channel identifier payload.
        id: Option<Vec<u8>>,
        /// Protocol-specific handshake payload.
        handshake: Vec<u8>,
    },
    /// Reject a locally opened channel.
    Reject {
        /// Rejected logical channel identifier.
        channel_id: u64,
    },
    /// Close a logical channel.
    Close {
        /// Closed logical channel identifier.
        channel_id: u64,
    },
    /// A logical-channel message. `payload` is protocol-specific.
    Message {
        /// Logical channel identifier.
        channel_id: u64,
        /// Protocol message identifier.
        message_id: u64,
        /// Protocol-specific message payload.
        payload: Vec<u8>,
    },
}

impl Frame {
    /// Encode an outgoing channel-open control frame.
    pub fn open<T: CompactEncoding>(
        channel_id: u64,
        protocol: &str,
        id: Option<&[u8]>,
        handshake: &T,
    ) -> Result<Vec<u8>, EncodingError> {
        if channel_id == 0 {
            return Err(EncodingError::invalid_data(
                "Protomux channel id zero is reserved",
            ));
        }
        let h = encode_exact(handshake)?;
        let size = CONTROL_CHANNEL.encoded_size()?
            + CONTROL_OPEN.encoded_size()?
            + crate::encoding::uint_encoded_size(channel_id)?
            + protocol.to_owned().encoded_size()?
            + optional_buffer_size(id)?
            + h.len();
        let mut out = vec![0u8; size];
        let rest = CONTROL_CHANNEL.encode(&mut out)?;
        let rest = CONTROL_OPEN.encode(rest)?;
        let rest = crate::encoding::encode_uint(channel_id, rest)?;
        let rest = protocol.to_owned().encode(rest)?;
        let rest = encode_optional_buffer(id, rest)?;
        let rest = write_slice(&h, rest)?;
        debug_assert!(rest.is_empty());
        Ok(out)
    }

    /// Encode a reject control frame.
    pub fn reject(channel_id: u64) -> Result<Vec<u8>, EncodingError> {
        encode_control_id(CONTROL_REJECT, channel_id)
    }

    /// Encode a close control frame.
    pub fn close(channel_id: u64) -> Result<Vec<u8>, EncodingError> {
        encode_control_id(CONTROL_CLOSE, channel_id)
    }

    /// Encode a normal channel message whose payload is already compact-encoded.
    pub fn raw_message(
        channel_id: u64,
        message_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, EncodingError> {
        if channel_id == 0 {
            return Err(EncodingError::invalid_data(
                "normal Protomux message cannot use control channel",
            ));
        }
        let size = crate::encoding::uint_encoded_size(channel_id)?
            + crate::encoding::uint_encoded_size(message_id)?
            + payload.len();
        let mut out = vec![0u8; size];
        let rest = crate::encoding::encode_uint(channel_id, &mut out)?;
        let rest = crate::encoding::encode_uint(message_id, rest)?;
        let rest = write_slice(payload, rest)?;
        debug_assert!(rest.is_empty());
        Ok(out)
    }

    /// Encode a normal channel message.
    pub fn message<T: CompactEncoding>(
        channel_id: u64,
        message_id: u64,
        message: &T,
    ) -> Result<Vec<u8>, EncodingError> {
        if channel_id == 0 {
            return Err(EncodingError::invalid_data(
                "normal Protomux message cannot use control channel",
            ));
        }
        let size = crate::encoding::uint_encoded_size(channel_id)?
            + crate::encoding::uint_encoded_size(message_id)?
            + message.encoded_size()?;
        let mut out = vec![0u8; size];
        let rest = crate::encoding::encode_uint(channel_id, &mut out)?;
        let rest = crate::encoding::encode_uint(message_id, rest)?;
        let rest = message.encode(rest)?;
        debug_assert!(rest.is_empty());
        Ok(out)
    }

    /// Encode multiple logical frames using Protomux's corked batch format.
    ///
    /// Protomux batches carry one active channel id followed by length-prefixed
    /// `message-id || payload` bodies. A zero length switches the active channel.
    /// Control messages use channel zero and are encoded identically after
    /// stripping their leading control-channel id.
    pub fn batch(frames: &[Self]) -> Result<Vec<u8>, EncodingError> {
        if frames.is_empty() {
            return Ok(Vec::new());
        }

        let mut encoded = Vec::with_capacity(frames.len());
        for frame in frames {
            encoded.push(frame.batch_part()?);
        }

        let mut size = CONTROL_CHANNEL.encoded_size()? + CONTROL_BATCH.encoded_size()?;
        let mut channel = encoded[0].0;
        size += crate::encoding::uint_encoded_size(channel)?;
        for (next, body) in &encoded {
            if *next != channel {
                size += 0u64.encoded_size()? + crate::encoding::uint_encoded_size(*next)?;
                channel = *next;
            }
            size += crate::encoding::uint_encoded_size(body.len() as u64)? + body.len();
        }

        let mut out = vec![0u8; size];
        let rest = CONTROL_CHANNEL.encode(&mut out)?;
        let rest = CONTROL_BATCH.encode(rest)?;
        let mut channel = encoded[0].0;
        let mut rest = crate::encoding::encode_uint(channel, rest)?;
        for (next, body) in encoded {
            if next != channel {
                rest = 0u64.encode(rest)?;
                rest = crate::encoding::encode_uint(next, rest)?;
                channel = next;
            }
            rest = crate::encoding::encode_uint(body.len() as u64, rest)?;
            rest = write_slice(&body, rest)?;
        }
        debug_assert!(rest.is_empty());
        Ok(out)
    }

    fn batch_part(&self) -> Result<(u64, Vec<u8>), EncodingError> {
        match self {
            Self::Open {
                channel_id,
                protocol,
                id,
                handshake,
            } => {
                if *channel_id == 0 {
                    return Err(EncodingError::invalid_data(
                        "Protomux channel id zero is reserved",
                    ));
                }
                let size = CONTROL_OPEN.encoded_size()?
                    + crate::encoding::uint_encoded_size(*channel_id)?
                    + protocol.encoded_size()?
                    + optional_buffer_size(id.as_deref())?
                    + handshake.len();
                let mut body = vec![0u8; size];
                let rest = CONTROL_OPEN.encode(&mut body)?;
                let rest = crate::encoding::encode_uint(*channel_id, rest)?;
                let rest = protocol.encode(rest)?;
                let rest = encode_optional_buffer(id.as_deref(), rest)?;
                let rest = write_slice(handshake, rest)?;
                debug_assert!(rest.is_empty());
                Ok((CONTROL_CHANNEL, body))
            }
            Self::Reject { channel_id } => Ok((
                CONTROL_CHANNEL,
                encode_body_id(CONTROL_REJECT, *channel_id)?,
            )),
            Self::Close { channel_id } => {
                Ok((CONTROL_CHANNEL, encode_body_id(CONTROL_CLOSE, *channel_id)?))
            }
            Self::Message {
                channel_id,
                message_id,
                payload,
            } => {
                if *channel_id == 0 {
                    return Err(EncodingError::invalid_data(
                        "normal Protomux message cannot use control channel",
                    ));
                }
                let mut body =
                    vec![0u8; crate::encoding::uint_encoded_size(*message_id)? + payload.len()];
                let rest = crate::encoding::encode_uint(*message_id, &mut body)?;
                let rest = write_slice(payload, rest)?;
                debug_assert!(rest.is_empty());
                Ok((*channel_id, body))
            }
        }
    }

    /// Decode one framed Protomux packet. Batches are flattened into logical
    /// messages/control frames in wire order.
    pub fn decode(buffer: &[u8]) -> Result<Vec<Self>, EncodingError> {
        let (channel_id, rest) = crate::encoding::decode_uint(buffer)?;
        let (message_id, rest) = crate::encoding::decode_uint(rest)?;
        if channel_id != CONTROL_CHANNEL {
            return Ok(vec![Self::Message {
                channel_id,
                message_id,
                payload: rest.to_vec(),
            }]);
        }

        match message_id {
            CONTROL_BATCH => decode_batch(rest),
            CONTROL_OPEN => {
                let (channel_id, rest) = crate::encoding::decode_uint(rest)?;
                let (protocol, rest) = crate::encoding::decode_string_lossy(rest)?;
                let (id, rest) = decode_optional_buffer(rest)?;
                Ok(vec![Self::Open {
                    channel_id,
                    protocol,
                    id,
                    handshake: rest.to_vec(),
                }])
            }
            CONTROL_REJECT => {
                let (channel_id, _) = crate::encoding::decode_uint(rest)?;
                Ok(vec![Self::Reject { channel_id }])
            }
            CONTROL_CLOSE => {
                let (channel_id, _) = crate::encoding::decode_uint(rest)?;
                Ok(vec![Self::Close { channel_id }])
            }
            _ => Ok(Vec::new()),
        }
    }
}

fn encode_body_id(kind: u64, channel_id: u64) -> Result<Vec<u8>, EncodingError> {
    let mut out = vec![0u8; kind.encoded_size()? + crate::encoding::uint_encoded_size(channel_id)?];
    let rest = kind.encode(&mut out)?;
    let rest = crate::encoding::encode_uint(channel_id, rest)?;
    debug_assert!(rest.is_empty());
    Ok(out)
}

fn encode_control_id(kind: u64, channel_id: u64) -> Result<Vec<u8>, EncodingError> {
    let mut out = vec![
        0u8;
        CONTROL_CHANNEL.encoded_size()?
            + kind.encoded_size()?
            + crate::encoding::uint_encoded_size(channel_id)?
    ];
    let rest = CONTROL_CHANNEL.encode(&mut out)?;
    let rest = kind.encode(rest)?;
    let rest = crate::encoding::encode_uint(channel_id, rest)?;
    debug_assert!(rest.is_empty());
    Ok(out)
}

fn decode_batch(mut buffer: &[u8]) -> Result<Vec<Frame>, EncodingError> {
    let (mut channel_id, rest) = crate::encoding::decode_uint(buffer)?;
    buffer = rest;
    let mut frames = Vec::new();

    while !buffer.is_empty() {
        let (len, rest) = crate::encoding::decode_uint(buffer)?;
        buffer = rest;
        if len == 0 {
            let (next_channel, rest) = crate::encoding::decode_uint(buffer)?;
            channel_id = next_channel;
            buffer = rest;
            continue;
        }
        let len = usize::try_from(len)
            .map_err(|_| EncodingError::invalid_data("Protomux batch message too large"))?;
        if buffer.len() < len {
            return Err(EncodingError::invalid_data(
                "truncated Protomux batch message",
            ));
        }
        let body = &buffer[..len];
        buffer = &buffer[len..];
        let (message_id, payload) = crate::encoding::decode_uint(body)?;
        if channel_id == CONTROL_CHANNEL {
            let mut full = Vec::with_capacity(2 + body.len());
            full.extend_from_slice(&encode_exact(&CONTROL_CHANNEL)?);
            full.extend_from_slice(body);
            frames.extend(Frame::decode(&full)?);
        } else {
            frames.push(Frame::Message {
                channel_id,
                message_id,
                payload: payload.to_vec(),
            });
        }
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::WireHandshake;

    #[test]
    fn hypercore_open_roundtrip() {
        let hs = WireHandshake {
            seeks: true,
            capability: [7; 32],
        };
        let frame = Frame::open(1, "hypercore/alpha", Some(&[3; 32]), &hs).unwrap();
        // c.optionalBuffer encodes a present 32-byte id as 0x20 followed by 32 bytes.
        let id_offset = 2 + 1 + 1 + "hypercore/alpha".len();
        assert_eq!(frame[id_offset], 32);
        assert_eq!(&frame[id_offset + 1..id_offset + 33], &[3; 32]);
        let decoded = Frame::decode(&frame).unwrap();
        let Frame::Open {
            channel_id,
            protocol,
            id,
            handshake,
        } = &decoded[0]
        else {
            panic!()
        };
        assert_eq!(*channel_id, 1);
        assert_eq!(protocol, "hypercore/alpha");
        assert_eq!(id.as_deref(), Some(&[3; 32][..]));
        let (actual, rest) = WireHandshake::decode(handshake).unwrap();
        assert!(rest.is_empty());
        assert_eq!(actual, hs);
    }

    #[test]
    fn normal_message_preserves_raw_payload() {
        let frame = Frame::message(9, 3, &42u64).unwrap();
        let decoded = Frame::decode(&frame).unwrap();
        let Frame::Message {
            channel_id,
            message_id,
            payload,
        } = &decoded[0]
        else {
            panic!()
        };
        assert_eq!((*channel_id, *message_id), (9, 3));
        let (v, rest) = crate::encoding::decode_uint(payload).unwrap();
        assert_eq!(v, 42);
        assert!(rest.is_empty());
    }

    #[test]
    fn batch_matches_protomux_channel_switch_grammar() {
        let frames = [
            Frame::Message {
                channel_id: 2,
                message_id: 3,
                payload: vec![9],
            },
            Frame::Message {
                channel_id: 2,
                message_id: 4,
                payload: vec![8, 7],
            },
            Frame::Close { channel_id: 2 },
            Frame::Message {
                channel_id: 5,
                message_id: 1,
                payload: vec![6],
            },
        ];
        let batch = Frame::batch(&frames).unwrap();
        assert_eq!(
            batch,
            [0, 0, 2, 2, 3, 9, 3, 4, 8, 7, 0, 0, 2, 3, 2, 0, 5, 2, 1, 6]
        );
        assert_eq!(Frame::decode(&batch).unwrap(), frames);
    }

    #[test]
    fn control_decode_matches_javascript_forward_compatibility() {
        let mut reject = Frame::reject(7).unwrap();
        reject.extend_from_slice(&[0xff, 1, 2]);
        assert_eq!(
            Frame::decode(&reject).unwrap(),
            vec![Frame::Reject { channel_id: 7 }]
        );

        let mut close = Frame::close(8).unwrap();
        close.push(0xff);
        assert_eq!(
            Frame::decode(&close).unwrap(),
            vec![Frame::Close { channel_id: 8 }]
        );

        let mut unknown = vec![0; 2];
        let rest = 0u64.encode(&mut unknown).unwrap();
        let rest = 99u64.encode(rest).unwrap();
        assert!(rest.is_empty());
        assert!(Frame::decode(&unknown).unwrap().is_empty());
    }

    #[test]
    fn open_protocol_uses_javascript_lossy_utf8_decode() {
        let encoded = [0, 1, 1, 1, 0xff, 0];
        let frames = Frame::decode(&encoded).unwrap();
        let Frame::Open {
            channel_id,
            protocol,
            id,
            ..
        } = &frames[0]
        else {
            panic!()
        };
        assert_eq!(*channel_id, 1);
        assert_eq!(protocol, "�");
        assert!(id.is_none());
    }

    #[test]
    fn remote_open_zero_decodes_for_mux_rejection() {
        let encoded = [0, 1, 0, 1, b'x', 0];
        let frames = Frame::decode(&encoded).unwrap();
        assert!(matches!(&frames[0], Frame::Open { channel_id: 0, .. }));
    }
}
