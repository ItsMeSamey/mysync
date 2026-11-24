//! Optional TCP-v2 Payload representation, carried by the existing encrypted stream.
//! Decoding supplies the original envelope to the ordinary TCP-v2 handler; it is
//! never admission, a consumption acknowledgement, or a cleanup receipt.
#![forbid(unsafe_code)]

use super::controlled_io::{MAX_PAYLOAD_BYTES, WireData};
use super::tcp_v2_bridge::WireEvent;
use super::{
    CenteralService, MAX_SESSION_ID_BYTES, PeerFrame, serialize_with_limit, validate_app_id,
};

const MAGIC: &[u8; 6] = b"CTPD\x01\x00";
const HEADER_BYTES: usize = 24;
const MAX_APP_BYTES: usize = 1024;
const MAX_FRAME: usize =
    HEADER_BYTES + MAX_APP_BYTES + 2 * MAX_SESSION_ID_BYTES + MAX_PAYLOAD_BYTES;

pub(super) fn recognized(bytes: &[u8]) -> bool {
    bytes.starts_with(b"CTPD")
}

fn valid_binding(app: &str, session: &str, generation: &str) -> bool {
    validate_app_id(app)
        && !session.is_empty()
        && session.len() <= MAX_SESSION_ID_BYTES
        && !generation.is_empty()
        && generation.len() <= MAX_SESSION_ID_BYTES
}

/// Control events and old-peer payloads retain their exact existing JSON shape.
pub(super) fn encode_frame(
    app: &str,
    session: &str,
    generation: &str,
    event: WireEvent,
    binary: bool,
) -> Result<Vec<u8>, String> {
    if binary
        && let WireEvent::Data {
            data: WireData::Payload { sequence, bytes },
        } = &event
    {
        return encode_payload(app, session, generation, *sequence, bytes);
    }
    serialize_with_limit(
        &PeerFrame::TcpSocketV2 {
            app_id: app.into(),
            session_id: session.into(),
            generation: generation.into(),
            event,
        },
        crate::net::MAX_PEER_FRAME_SIZE,
    )
    .map_err(|_| "TCP frame exceeds transport limit".into())
}

pub(super) fn encode_payload(
    app: &str,
    session: &str,
    generation: &str,
    sequence: u64,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    if !valid_binding(app, session, generation)
        || sequence == 0
        || payload.is_empty()
        || payload.len() > MAX_PAYLOAD_BYTES
    {
        return Err("Invalid binary TCP payload binding or size".into());
    }
    let size = HEADER_BYTES + app.len() + session.len() + generation.len() + payload.len();
    if size > MAX_FRAME || size > crate::net::MAX_PEER_FRAME_SIZE {
        return Err("Binary TCP payload exceeds transport limit".into());
    }
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(MAGIC);
    for length in [app.len(), session.len(), generation.len()] {
        out.extend_from_slice(&(length as u16).to_be_bytes());
    }
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(app.as_bytes());
    out.extend_from_slice(session.as_bytes());
    out.extend_from_slice(generation.as_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub(super) fn decode(bytes: &[u8]) -> Result<PeerFrame, String> {
    if bytes.len() < HEADER_BYTES
        || bytes.len() > MAX_FRAME
        || bytes.len() > crate::net::MAX_PEER_FRAME_SIZE
        || &bytes[..MAGIC.len()] != MAGIC
    {
        return Err("Unsupported binary TCP payload frame".into());
    }
    let app_len = usize::from(u16::from_be_bytes([bytes[6], bytes[7]]));
    let session_len = usize::from(u16::from_be_bytes([bytes[8], bytes[9]]));
    let generation_len = usize::from(u16::from_be_bytes([bytes[10], bytes[11]]));
    let payload_len = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let sequence = u64::from_be_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);
    if app_len > MAX_APP_BYTES
        || session_len > MAX_SESSION_ID_BYTES
        || generation_len > MAX_SESSION_ID_BYTES
        || payload_len == 0
        || payload_len > MAX_PAYLOAD_BYTES as u32
        || sequence == 0
    {
        return Err("Invalid binary TCP payload lengths or sequence".into());
    }
    // Every component is bounded before arithmetic, slicing or allocation.
    let app_end = HEADER_BYTES + app_len;
    let session_end = app_end + session_len;
    let generation_end = session_end + generation_len;
    if generation_end + payload_len as usize != bytes.len() {
        return Err("Binary TCP payload length mismatch".into());
    }
    let app = std::str::from_utf8(&bytes[HEADER_BYTES..app_end])
        .map_err(|_| "Invalid binary TCP app identifier")?;
    let session = std::str::from_utf8(&bytes[app_end..session_end])
        .map_err(|_| "Invalid binary TCP session identifier")?;
    let generation = std::str::from_utf8(&bytes[session_end..generation_end])
        .map_err(|_| "Invalid binary TCP generation identifier")?;
    if !valid_binding(app, session, generation) {
        return Err("Invalid binary TCP payload identifiers".into());
    }
    Ok(PeerFrame::TcpSocketV2 {
        app_id: app.into(),
        session_id: session.into(),
        generation: generation.into(),
        event: WireEvent::Data {
            data: WireData::Payload {
                sequence,
                bytes: bytes[generation_end..].to_vec(),
            },
        },
    })
}

impl CenteralService {
    pub(super) async fn handle_tcp_payload_binary(
        &self,
        peer: [u8; 32],
        transport_generation: u64,
        bytes: &[u8],
    ) {
        if self.peer_event_generation != Some((peer, transport_generation))
            || !self.peer_has_account_proof(peer)
            || !self.tcp_v2.payload_supported(&peer, transport_generation)
            || !self
                .network
                .as_ref()
                .is_some_and(|network| network.is_current_generation(&peer, transport_generation))
        {
            return;
        }
        let Ok(frame) = decode(bytes) else {
            return;
        };
        // This path keeps trust, frame shape, exact owner/app/session/peer/account,
        // transport generation, Ready/Stop and bounded pump delivery checks.
        self.handle_peer_frame(peer, frame).await;
    }
}

#[cfg(test)]
#[path = "tcp_payload_wire_tests.rs"]
mod tests;
