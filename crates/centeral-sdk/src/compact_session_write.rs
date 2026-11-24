//! Versioned local IPC request representation; the handler still sees SessionWrite.
use crate::compact_wait::{WireEnvelope, WireResponse};
use crate::protocol::{Request, Response};
use crate::{Error, Result};
use serde::{Serialize, Serializer};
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
        offer_native_folder_actions_v1: false,
    })
}

pub(crate) struct Reply<'a> {
    pub ordinary: WireResponse<'a>,
    pub announce: bool,
}

impl Serialize for Reply<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if self.announce && matches!(self.ordinary.response, Response::Pong) {
            #[derive(Serialize)]
            struct Pong {
                result: &'static str,
                session_write_compact_v1: bool,
            }
            return Pong {
                result: "pong",
                session_write_compact_v1: true,
            }
            .serialize(serializer);
        }
        self.ordinary.serialize(serializer)
    }
}

#[cfg(test)]
mod tests;
