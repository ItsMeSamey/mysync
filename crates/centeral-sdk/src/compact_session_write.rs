//! Versioned local IPC request representation; the handler still sees SessionWrite.
use crate::compact_wait::{WireEnvelope, WireResponse};
use crate::protocol::{Request, Response, SessionWriteContext};
use crate::{Error, Result};
use serde::{Deserialize, Serialize, Serializer};
use tokio::io::{AsyncWrite, AsyncWriteExt};

const MAGIC: &[u8; 4] = b"CSW1";
const TOKEN_BYTES: usize = 64;
const FIXED_HEADER: usize = MAGIC.len() + TOKEN_BYTES + 2;
const MIN_PAYLOAD: usize = 8 * 1024;
const MAX_PAYLOAD: usize = crate::file_transfer::MAX_FRAME_BYTES;

fn bad_frame() -> Error {
    Error::Protocol("invalid compact SessionWrite frame".into())
}

pub(crate) fn eligible(token: &str, app_id: &str, session_id: &str, payload: &[u8]) -> bool {
    token.len() == TOKEN_BYTES && compact_session_write_eligible(app_id, session_id, payload.len())
}

/// Whether this write can benefit from compact framing if its pinned provider advertises it.
pub fn compact_session_write_eligible(app_id: &str, session_id: &str, payload_len: usize) -> bool {
    u8::try_from(app_id.len()).is_ok()
        && u8::try_from(session_id.len()).is_ok()
        && (MIN_PAYLOAD..=MAX_PAYLOAD).contains(&payload_len)
}

pub(crate) async fn write<W: AsyncWrite + Unpin>(
    writer: &mut W,
    token: &str,
    app_id: &str,
    session_id: &str,
    payload: &[u8],
) -> Result<()> {
    if !eligible(token, app_id, session_id, payload) {
        return Err(bad_frame());
    }
    let length = FIXED_HEADER + app_id.len() + session_id.len() + payload.len();
    if length > crate::framing::MAX_MESSAGE {
        return Err(bad_frame());
    }
    let mut header = Vec::with_capacity(4 + length - payload.len());
    header.extend_from_slice(&(length as u32).to_be_bytes());
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(token.as_bytes());
    header.extend_from_slice(&[app_id.len() as u8, session_id.len() as u8]);
    header.extend_from_slice(app_id.as_bytes());
    header.extend_from_slice(session_id.as_bytes());
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) fn decode(mut body: Vec<u8>) -> Result<WireEnvelope> {
    if body.starts_with(GUARDED_MAGIC) {
        return decode_guarded(body);
    }
    if !body.starts_with(MAGIC) {
        return Ok(serde_json::from_slice(&body)?);
    }
    if body.len() < FIXED_HEADER {
        return Err(bad_frame());
    }
    let app_end = FIXED_HEADER + usize::from(body[FIXED_HEADER - 2]);
    let session_end = app_end + usize::from(body[FIXED_HEADER - 1]);
    let length = body.len().checked_sub(session_end).ok_or_else(bad_frame)?;
    if !(MIN_PAYLOAD..=MAX_PAYLOAD).contains(&length) {
        return Err(bad_frame());
    }
    let token = std::str::from_utf8(&body[MAGIC.len()..MAGIC.len() + TOKEN_BYTES])
        .map_err(|_| bad_frame())?
        .to_owned();
    let app_id = std::str::from_utf8(&body[FIXED_HEADER..app_end])
        .map_err(|_| bad_frame())?
        .to_owned();
    let session_id = std::str::from_utf8(&body[app_end..session_end])
        .map_err(|_| bad_frame())?
        .to_owned();
    // Reuse the already budgeted frame allocation for the ordinary Vec payload.
    body.copy_within(session_end.., 0);
    body.truncate(length);
    Ok(WireEnvelope {
        token,
        app_id,
        request: Request::SessionWrite {
            session_id,
            payload: body,
        },
        accept_events_compact_v1: false,
        offer_session_write_compact_v1: false,
        offer_guarded_session_write_compact_v1: false,
        offer_native_folder_actions_v1: false,
    })
}

// This is a different, additive local representation. CSW1 does not carry
// a reviewed context and its capability must never authorize the new codec.
// The initial scope is the existing MySync v1 complete frame only.
pub(crate) const GUARDED_MAGIC: &[u8; 4] = b"CGW1";
const GUARDED_APP: &str = "dev.itsmesamey.mysync";
const GUARDED_PROTOCOL: &str = "mysync.files.v1";
const GUARDED_HEADER: usize = GUARDED_MAGIC.len() + TOKEN_BYTES + 2 + 2 + 4;
// Session IDs are at most 256 bytes, protocol <=255, provider generation 32
// hex, account/device IDs 64 hex. Even worst-case JSON escaping of a 256-byte
// session ID fits here alongside all of the remaining fields.
const MAX_CONTEXT_BYTES: usize = 4096;
const MAX_GUARDED_PAYLOAD: usize = 600_004;
pub(crate) const MAX_GUARDED_BODY: usize =
    GUARDED_HEADER + GUARDED_APP.len() + MAX_CONTEXT_BYTES + MAX_GUARDED_PAYLOAD;

#[derive(Deserialize)]
pub(crate) struct Capabilities {
    #[serde(default)]
    pub session_write_compact_v1: bool,
    #[serde(default)]
    pub guarded_session_write_compact_v1: bool,
}

fn bad_guarded_frame() -> Error {
    Error::Protocol("invalid compact guarded SessionWrite frame".into())
}

fn guarded_payload_eligible(app_id: &str, context: &SessionWriteContext, payload: &[u8]) -> bool {
    app_id == GUARDED_APP
        && context.expected_protocol == GUARDED_PROTOCOL
        && (MIN_PAYLOAD..=MAX_GUARDED_PAYLOAD).contains(&payload.len())
        && payload
            .first_chunk::<4>()
            .is_some_and(|header| u32::from_be_bytes(*header) as usize == payload.len() - 4)
}

// Decide representation before any request bytes are sent. Oversized or
// unsupported contexts retain the ordinary guarded JSON request.
pub(crate) fn guarded_metadata(
    token: &str,
    app_id: &str,
    context: &SessionWriteContext,
    payload: &[u8],
) -> Option<Vec<u8>> {
    if token.len() != TOKEN_BYTES || !guarded_payload_eligible(app_id, context, payload) {
        return None;
    }
    // Bound temporary allocation even for arbitrary caller-supplied contexts;
    // a legal but atypical context can still use ordinary guarded JSON.
    if [
        &context.provider_generation,
        &context.expected_account,
        &context.expected_local_device,
        &context.session_id,
        &context.expected_peer_device,
        &context.expected_protocol,
    ]
    .iter()
    .any(|part| part.len() > 256)
    {
        return None;
    }
    let metadata = serde_json::to_vec(context).ok()?;
    (metadata.len() <= MAX_CONTEXT_BYTES).then_some(metadata)
}

// Only called with metadata and payload from guarded_metadata before mutation.
pub(crate) async fn write_guarded<W: AsyncWrite + Unpin>(
    writer: &mut W,
    token: &str,
    app_id: &str,
    metadata: &[u8],
    payload: &[u8],
) -> Result<()> {
    if token.len() != TOKEN_BYTES
        || app_id != GUARDED_APP
        || metadata.is_empty()
        || metadata.len() > MAX_CONTEXT_BYTES
        || !(MIN_PAYLOAD..=MAX_GUARDED_PAYLOAD).contains(&payload.len())
    {
        return Err(bad_guarded_frame());
    }
    let length = GUARDED_HEADER + app_id.len() + metadata.len() + payload.len();
    if length > crate::framing::MAX_MESSAGE {
        return Err(bad_guarded_frame());
    }
    // One tiny metadata allocation. No second payload allocation.
    let mut header = Vec::with_capacity(4 + length - payload.len());
    header.extend_from_slice(&(length as u32).to_be_bytes());
    header.extend_from_slice(GUARDED_MAGIC);
    header.extend_from_slice(token.as_bytes());
    header.extend_from_slice(&(app_id.len() as u16).to_be_bytes());
    header.extend_from_slice(&(metadata.len() as u16).to_be_bytes());
    header.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    header.extend_from_slice(app_id.as_bytes());
    header.extend_from_slice(metadata);
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

fn decode_guarded(mut body: Vec<u8>) -> Result<WireEnvelope> {
    if body.len() < GUARDED_HEADER {
        return Err(bad_guarded_frame());
    }
    let index = GUARDED_MAGIC.len() + TOKEN_BYTES;
    let app_len = u16::from_be_bytes([body[index], body[index + 1]]) as usize;
    let metadata_len = u16::from_be_bytes([body[index + 2], body[index + 3]]) as usize;
    let payload_len = u32::from_be_bytes(
        body[index + 4..index + 8]
            .try_into()
            .map_err(|_| bad_guarded_frame())?,
    ) as usize;
    if app_len != GUARDED_APP.len()
        || !(1..=MAX_CONTEXT_BYTES).contains(&metadata_len)
        || !(MIN_PAYLOAD..=MAX_GUARDED_PAYLOAD).contains(&payload_len)
    {
        return Err(bad_guarded_frame());
    }
    let app_end = GUARDED_HEADER
        .checked_add(app_len)
        .ok_or_else(bad_guarded_frame)?;
    let metadata_end = app_end
        .checked_add(metadata_len)
        .ok_or_else(bad_guarded_frame)?;
    if metadata_end.checked_add(payload_len) != Some(body.len()) {
        return Err(bad_guarded_frame());
    }
    let token = std::str::from_utf8(&body[GUARDED_MAGIC.len()..index])
        .map_err(|_| bad_guarded_frame())?
        .to_owned();
    let app_id = std::str::from_utf8(&body[GUARDED_HEADER..app_end])
        .map_err(|_| bad_guarded_frame())?
        .to_owned();
    // Uses the original strictly typed context (including Android grant revision),
    // not values inferred from a route or a newly minted context.
    let context: SessionWriteContext = serde_json::from_slice(&body[app_end..metadata_end])?;
    if !guarded_payload_eligible(&app_id, &context, &body[metadata_end..]) {
        return Err(bad_guarded_frame());
    }
    // Keep ownership and byte reservation of the original frame allocation.
    body.copy_within(metadata_end.., 0);
    body.truncate(payload_len);
    Ok(WireEnvelope {
        token,
        app_id,
        request: Request::SessionWriteIfCurrent {
            context,
            payload: body,
        },
        accept_events_compact_v1: false,
        offer_session_write_compact_v1: false,
        offer_guarded_session_write_compact_v1: false,
        offer_native_folder_actions_v1: false,
    })
}

pub(crate) struct Reply<'a> {
    pub ordinary: WireResponse<'a>,
    pub announce: bool,
    pub announce_guarded: bool,
}

impl Serialize for Reply<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if (self.announce || self.announce_guarded)
            && matches!(self.ordinary.response, Response::Pong)
        {
            #[derive(Serialize)]
            struct Pong {
                result: &'static str,
                #[serde(skip_serializing_if = "std::ops::Not::not")]
                session_write_compact_v1: bool,
                #[serde(skip_serializing_if = "std::ops::Not::not")]
                guarded_session_write_compact_v1: bool,
            }
            return Pong {
                result: "pong",
                session_write_compact_v1: self.announce,
                guarded_session_write_compact_v1: self.announce_guarded,
            }
            .serialize(serializer);
        }
        self.ordinary.serialize(serializer)
    }
}

#[cfg(test)]
mod tests;
