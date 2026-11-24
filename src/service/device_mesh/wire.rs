//! Distinct bounded mesh framing, never the exit/VPN protocol.
use super::negotiation::{Control, MAX_MTU};
const MAGIC: &[u8; 6] = b"CMSH\x01\x00";
const MAX_CONTROL: usize = 4096;
const MAX_APP: usize = 1024;
const MAX_SESSION: usize = 256;
pub(super) const MAX_FRAME: usize = 11 + MAX_APP + MAX_SESSION + MAX_CONTROL;

pub(super) enum Body<'a> {
    Control(Control),
    Packet {
        first: [u8; 32],
        second: [u8; 32],
        bytes: &'a [u8],
    },
}
pub(super) struct Frame<'a> {
    pub app: &'a str,
    pub session: &'a str,
    pub body: Body<'a>,
}
pub(super) fn recognized(bytes: &[u8]) -> bool {
    bytes.starts_with(b"CMSH")
}
fn ids(app: &str, session: &str) -> bool {
    centeral_sdk::protocol::validate_app_id(app)
        && app.len() <= MAX_APP
        && !session.is_empty()
        && session.len() <= MAX_SESSION
}
fn header(app: &str, session: &str, kind: u8) -> Result<Vec<u8>, String> {
    if !ids(app, session) {
        return Err("invalid mesh frame identifiers".into());
    }
    let mut out = Vec::with_capacity(MAX_FRAME.min(11 + app.len() + session.len() + 256));
    out.extend_from_slice(MAGIC);
    out.push(kind);
    out.extend_from_slice(&(app.len() as u16).to_be_bytes());
    out.extend_from_slice(&(session.len() as u16).to_be_bytes());
    out.extend_from_slice(app.as_bytes());
    out.extend_from_slice(session.as_bytes());
    Ok(out)
}
pub(super) fn control(app: &str, session: &str, value: &Control) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_CONTROL {
        return Err("mesh control exceeds bound".into());
    }
    let mut out = header(app, session, 0)?;
    out.extend_from_slice(&bytes);
    Ok(out)
}
pub(super) fn packet(
    app: &str,
    session: &str,
    first: [u8; 32],
    second: [u8; 32],
    bytes: &[u8],
) -> Result<Vec<u8>, String> {
    if first == [0; 32]
        || second == [0; 32]
        || bytes.is_empty()
        || bytes.len() > usize::from(MAX_MTU)
    {
        return Err("invalid mesh datagram shape".into());
    }
    let mut out = header(app, session, 1)?;
    out.extend_from_slice(&first);
    out.extend_from_slice(&second);
    out.extend_from_slice(bytes);
    Ok(out)
}
pub(super) fn decode(bytes: &[u8]) -> Result<Frame<'_>, String> {
    if bytes.len() < 11 || bytes.len() > MAX_FRAME || &bytes[..6] != MAGIC {
        return Err("unsupported mesh frame".into());
    }
    let a = usize::from(u16::from_be_bytes([bytes[7], bytes[8]]));
    let s = usize::from(u16::from_be_bytes([bytes[9], bytes[10]]));
    if a > MAX_APP || s > MAX_SESSION || 11 + a + s > bytes.len() {
        return Err("invalid mesh frame lengths".into());
    }
    let app = std::str::from_utf8(&bytes[11..11 + a]).map_err(|_| "invalid mesh app")?;
    let session =
        std::str::from_utf8(&bytes[11 + a..11 + a + s]).map_err(|_| "invalid mesh session")?;
    if !ids(app, session) {
        return Err("invalid mesh frame identifiers".into());
    }
    let payload = &bytes[11 + a + s..];
    let body = match bytes[6] {
        0 if payload.len() <= MAX_CONTROL => {
            Body::Control(serde_json::from_slice(payload).map_err(|_| "invalid mesh control")?)
        }
        1 if (65..=64 + usize::from(MAX_MTU)).contains(&payload.len()) => {
            let first = payload[..32].try_into().map_err(|_| "mesh nonce")?;
            let second = payload[32..64].try_into().map_err(|_| "mesh nonce")?;
            if first == [0; 32] || second == [0; 32] {
                return Err("zero mesh nonce".into());
            }
            Body::Packet {
                first,
                second,
                bytes: &payload[64..],
            }
        }
        _ => return Err("invalid mesh frame kind or length".into()),
    };
    Ok(Frame { app, session, body })
}
