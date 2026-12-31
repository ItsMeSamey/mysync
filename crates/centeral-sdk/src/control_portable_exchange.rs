//! Typed Control portable-data commands inside the common ORE1 exchange.
//! No app ID, account, resource, provider address or peer grant is supplied
//! in a command. The verified service owner binds those before this codec.
use std::io::{Read, Write};

pub const CONTROL_CHUNK_BYTES: usize = 49_152;
/// Only the typed local head wait may exceed the ordinary frame deadline.
pub const CONTROL_HEAD_WAIT_SECS: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ControlHeadEvent {
    Initial = 1,
    Changed = 2,
    ReconcileTimeout = 3,
}
impl ControlHeadEvent {
    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        match bytes {
            [1] => Ok(Self::Initial),
            [2] => Ok(Self::Changed),
            [3] => Ok(Self::ReconcileTimeout),
            _ => Err("Control head event invalid"),
        }
    }
}
const MAX_KEY_BYTES: usize = 152;
const MAX_FRAME_BYTES: usize = 1 + 4 + MAX_KEY_BYTES + 4 + CONTROL_CHUNK_BYTES;
const MAX_ROSTER: usize = 128;

fn hex_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Historical Control writer key. Keep canonical index and lower-case
/// fixed-width identifiers exactly as the existing portable data format.
pub fn writer_for(key: &str) -> Result<&str, &'static str> {
    let mut parts = key.split('/');
    if parts.next() != Some("writer") {
        return Err("Control portable key invalid");
    }
    let writer = parts
        .next()
        .filter(|s| hex_id(s))
        .ok_or("Control portable key invalid")?;
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("index"), None, None, None) => Ok(writer),
        (Some("blob"), Some(digest), Some(index), None)
            if hex_id(digest)
                && index
                    .parse::<u32>()
                    .ok()
                    .is_some_and(|n| n.to_string() == index) =>
        {
            Ok(writer)
        }
        _ => Err("Control portable key invalid"),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ControlPortableCommand {
    Read { key: String },
    Write { key: String, bytes: Vec<u8> },
    Close,
    WaitHeads,
}

#[derive(Clone, Copy, Debug)]
pub enum ControlPortableCommandRef<'a> {
    Read { key: &'a str },
    Write { key: &'a str, bytes: &'a [u8] },
    Close,
    WaitHeads,
}

fn take_bytes(input: &mut impl Read, max: usize, nonempty: bool) -> Result<Vec<u8>, &'static str> {
    let mut raw = [0; 4];
    input
        .read_exact(&mut raw)
        .map_err(|_| "Control portable frame incomplete")?;
    let len = u32::from_be_bytes(raw) as usize;
    if len > max || (nonempty && len == 0) {
        return Err("Control portable frame exceeds bound");
    }
    let mut value = vec![0; len];
    input
        .read_exact(&mut value)
        .map_err(|_| "Control portable frame incomplete")?;
    Ok(value)
}

fn key(input: &mut impl Read) -> Result<String, &'static str> {
    let value = String::from_utf8(take_bytes(input, MAX_KEY_BYTES, true)?)
        .map_err(|_| "Control portable key invalid")?;
    writer_for(&value)?;
    Ok(value)
}

/// One bounded exact command frame: big-endian u32 byte length, op byte,
/// key as u32 length + UTF-8 bytes, optionally raw chunk as u32 length + bytes.
/// Close and WaitHeads have no fields. Neither extra bytes declared in a frame nor invalid
/// key/size/operation can be passed into a service mutation.
pub fn read_control_command(input: &mut impl Read) -> Result<ControlPortableCommand, &'static str> {
    let mut length = [0; 4];
    input
        .read_exact(&mut length)
        .map_err(|_| "Control portable frame incomplete")?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err("Control portable frame exceeds bound");
    }
    // Do not allocate a second complete command buffer.
    let mut frame = (&mut *input).take(length as u64);
    let mut op = [0];
    frame
        .read_exact(&mut op)
        .map_err(|_| "Control portable frame incomplete")?;
    let command = match op[0] {
        1 => ControlPortableCommand::Read {
            key: key(&mut frame)?,
        },
        2 => ControlPortableCommand::Write {
            key: key(&mut frame)?,
            bytes: take_bytes(&mut frame, CONTROL_CHUNK_BYTES, false)?,
        },
        3 => ControlPortableCommand::Close,
        4 => ControlPortableCommand::WaitHeads,
        _ => return Err("Control portable operation unavailable"),
    };
    if frame.limit() != 0 {
        return Err("Control portable trailing fields");
    }
    Ok(command)
}

fn put_field(output: &mut impl Write, bytes: &[u8]) -> Result<(), &'static str> {
    output
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|_| output.write_all(bytes))
        .map_err(|_| "Control portable exchange closed")
}

impl ControlPortableCommandRef<'_> {
    /// Validate all borrowed input before emitting any bytes. The caller
    /// owns mutation-uncertain handling after a successful or partial write.
    pub fn write(self, output: &mut impl Write) -> Result<(), &'static str> {
        let (op, key, bytes) = match self {
            Self::Read { key } => (1, Some(key), None),
            Self::Write { key, bytes } => (2, Some(key), Some(bytes)),
            Self::Close => (3, None, None),
            Self::WaitHeads => (4, None, None),
        };
        if let Some(key) = key {
            if key.len() > MAX_KEY_BYTES {
                return Err("Control portable key invalid");
            }
            writer_for(key)?;
        }
        if bytes.is_some_and(|value| value.len() > CONTROL_CHUNK_BYTES) {
            return Err("Control portable frame exceeds bound");
        }
        let len = 1 + key.map_or(0, |v| 4 + v.len()) + bytes.map_or(0, |v| 4 + v.len());
        output
            .write_all(&(len as u32).to_be_bytes())
            .and_then(|_| output.write_all(&[op]))
            .map_err(|_| "Control portable exchange closed")?;
        if let Some(key) = key {
            put_field(output, key.as_bytes())?;
        }
        if let Some(bytes) = bytes {
            put_field(output, bytes)?;
        }
        output
            .flush()
            .map_err(|_| "Control portable exchange closed")
    }
}

/// Binding receipt consists solely of sorted unique active writer IDs.
/// The common ORE1 identity already carries the pinned account and local ID.
pub fn encode_control_roster(ids: &[String], local: &str) -> Result<Vec<u8>, &'static str> {
    if !hex_id(local)
        || ids.is_empty()
        || ids.len() > MAX_ROSTER
        || ids.iter().any(|id| !hex_id(id))
        || !ids.windows(2).all(|w| w[0] < w[1])
        || !ids.iter().any(|id| id == local)
    {
        return Err("Control portable roster invalid");
    }
    let mut out = Vec::with_capacity(2 + ids.len() * 64);
    out.extend_from_slice(&(ids.len() as u16).to_be_bytes());
    for id in ids {
        out.extend_from_slice(id.as_bytes());
    }
    Ok(out)
}

pub fn decode_control_roster(bytes: &[u8], local: &str) -> Result<Vec<String>, &'static str> {
    let count_bytes: [u8; 2] = bytes
        .get(..2)
        .ok_or("Control portable roster incomplete")?
        .try_into()
        .map_err(|_| "Control portable roster incomplete")?;
    let count = u16::from_be_bytes(count_bytes) as usize;
    if count == 0 || count > MAX_ROSTER || bytes.len() != 2 + count * 64 || !hex_id(local) {
        return Err("Control portable roster invalid");
    }
    let mut result = Vec::with_capacity(count);
    for chunk in bytes[2..].chunks_exact(64) {
        let id = std::str::from_utf8(chunk).map_err(|_| "Control portable roster invalid")?;
        if !hex_id(id)
            || result
                .last()
                .is_some_and(|prior: &String| prior.as_str() >= id)
        {
            return Err("Control portable roster invalid");
        }
        result.push(id.to_owned());
    }
    if !result.iter().any(|id| id == local) {
        return Err("Control portable roster invalid");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_exact_keys_and_maximum_borrowed_value() {
        let writer = "a".repeat(64);
        let sha = "b".repeat(64);
        let key = format!("writer/{writer}/blob/{sha}/4294967295");
        assert_eq!(key.len(), MAX_KEY_BYTES);
        assert_eq!(writer_for(&key), Ok(writer.as_str()));
        let bytes = vec![0xfe; CONTROL_CHUNK_BYTES];
        let mut out = Vec::new();
        ControlPortableCommandRef::Write {
            key: &key,
            bytes: &bytes,
        }
        .write(&mut out)
        .unwrap();
        assert_eq!(out.len(), 4 + MAX_FRAME_BYTES);
        assert_eq!(
            read_control_command(&mut out.as_slice()).unwrap(),
            ControlPortableCommand::Write {
                key: key.clone(),
                bytes: bytes.clone()
            }
        );
        for bad in [
            format!("writer/{writer}/blob/{sha}/01"),
            format!("writer/{writer}/blob/{sha}/4294967296"),
            format!("writer/{writer}/index/"),
            format!("writer/{}/index", writer.to_uppercase()),
        ] {
            let mut rejected = Vec::new();
            assert!(
                ControlPortableCommandRef::Read { key: &bad }
                    .write(&mut rejected)
                    .is_err()
            );
            assert!(rejected.is_empty());
        }
        let mut rejected = Vec::new();
        assert!(
            ControlPortableCommandRef::Write {
                key: &key,
                bytes: &vec![0; CONTROL_CHUNK_BYTES + 1]
            }
            .write(&mut rejected)
            .is_err()
        );
        assert!(rejected.is_empty());
    }

    #[test]
    fn read_write_empty_close_and_reject_extra_or_incomplete_fields() {
        let key = format!("writer/{}/index", "b".repeat(64));
        for (borrowed, expected) in [
            (
                ControlPortableCommandRef::Read { key: &key },
                ControlPortableCommand::Read { key: key.clone() },
            ),
            (
                ControlPortableCommandRef::Write {
                    key: &key,
                    bytes: &[],
                },
                ControlPortableCommand::Write {
                    key: key.clone(),
                    bytes: vec![],
                },
            ),
            (
                ControlPortableCommandRef::Close,
                ControlPortableCommand::Close,
            ),
            (ControlPortableCommandRef::WaitHeads, ControlPortableCommand::WaitHeads),
        ] {
            let mut wire = Vec::new();
            borrowed.write(&mut wire).unwrap();
            assert_eq!(
                read_control_command(&mut wire.as_slice()).unwrap(),
                expected
            );
            let mut trailing = wire.clone();
            let length = u32::from_be_bytes(trailing[..4].try_into().unwrap()) + 1;
            trailing[..4].copy_from_slice(&length.to_be_bytes());
            trailing.push(0);
            assert!(read_control_command(&mut trailing.as_slice()).is_err());
            assert!(read_control_command(&mut &wire[..wire.len() - 1]).is_err());
        }
        assert!(read_control_command(&mut &[0, 0, 0, 1, 99][..]).is_err());
    }

    #[test]
    fn control_head_events_exact_one_byte() {
        for event in [ControlHeadEvent::Initial, ControlHeadEvent::Changed, ControlHeadEvent::ReconcileTimeout] {
            assert_eq!(ControlHeadEvent::decode(&[event as u8]), Ok(event));
        }
        for bad in [&[][..], &[0], &[4], &[1, 2]] {
            assert!(ControlHeadEvent::decode(bad).is_err());
        }
    }

    #[test]
    fn roster_exact_bound_sorted_active_and_original_local() {
        let local = "b".repeat(64);
        let ids = vec!["a".repeat(64), local.clone(), "c".repeat(64)];
        let encoded = encode_control_roster(&ids, &local).unwrap();
        assert_eq!(decode_control_roster(&encoded, &local), Ok(ids.clone()));
        assert!(decode_control_roster(&encoded, &"d".repeat(64)).is_err());
        assert!(encode_control_roster(&[local.clone(), local.clone()], &local).is_err());
        assert!(encode_control_roster(&[local.clone(), "a".repeat(64)], &local).is_err());
        let mut oversized = encoded;
        oversized[..2].copy_from_slice(&129u16.to_be_bytes());
        assert!(decode_control_roster(&oversized, &local).is_err());
    }
}
