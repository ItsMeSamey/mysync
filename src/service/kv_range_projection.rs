//! Project a page from the writer-shaped envelope; keep legacy decoding as fallback.
use centeral_core::kv::{KvOp, Revision};
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Operation {
    pub(super) key: String,
    pub(super) revision: Revision,
    pub(super) value: Option<Page>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Page {
    pub(super) bytes: Vec<u8>,
    pub(super) total_size: u64,
    pub(super) digest: Option<[u8; 32]>,
}

#[derive(Clone, Copy)]
struct Window {
    offset: u64,
    length: u32,
    hash: bool,
}

pub(super) fn decode(
    payload: &[u8],
    offset: u64,
    length: u32,
    hash: bool,
) -> centeral_core::Result<Operation> {
    let window = Window {
        offset,
        length,
        hash,
    };
    if let Some(operation) = try_writer(payload, window) {
        return Ok(operation);
    }
    // All speculative state has dropped. This exact decoder owns public errors,
    // and still accepts positional rows and any other legacy grammar.
    let operation = KvOp::decode(payload)?;
    Ok(Operation {
        key: operation.key,
        revision: operation.revision,
        value: operation.value.map(|value| {
            let total_size = value.len() as u64;
            let digest = hash.then(|| Sha256::digest(&value).into());
            let bytes = if offset <= total_size {
                let start = offset as usize;
                let end = start.saturating_add(length as usize).min(value.len());
                value[start..end].to_vec()
            } else {
                Vec::new()
            };
            Page {
                bytes,
                total_size,
                digest,
            }
        }),
    })
}

fn try_writer(payload: &[u8], window: Window) -> Option<Operation> {
    let input = payload.strip_prefix(b"{\"key\":")?;
    if input.first() != Some(&b'"') {
        return None;
    }
    // Only a successful String token supplies its byte offset. Serde handles
    // escapes and UTF-8; the following comma/field name is checked separately.
    let mut keys = serde_json::Deserializer::from_slice(input).into_iter::<String>();
    let key = keys.next()?.ok()?;
    let input = input
        .get(keys.byte_offset()..)?
        .strip_prefix(b",\"value\":[")?;
    // This search accepts no array contents. Check the entire envelope tail
    // before allocating a page or hashing a large value that must fall back.
    let close = memchr::memchr(b']', input)?;
    let (array, tail) = input.split_at(close + 1);
    // The final root brace is separate from Revision's complete JSON value.
    // Typed tokens retain Serde's grammar, not byte-identical writer spelling.
    let revision = serde_json::from_slice::<Revision>(
        tail.strip_prefix(b",\"revision\":")?.strip_suffix(b"}")?,
    )
    .ok()?;
    let value = if window.hash {
        scan_bytes::<true>(array, window)?
    } else {
        scan_bytes::<false>(array, window)?
    };
    // Preserve full-input validation before the owned decoder's key check.
    if key.is_empty() || key.len() > 4096 {
        return None;
    }
    Some(Operation {
        key,
        revision,
        value: Some(value),
    })
}

fn scan_bytes<const HASH: bool>(mut input: &[u8], window: Window) -> Option<Page> {
    let mut bytes = Vec::new();
    let mut total_size = 0_u64;
    let end = window.offset.saturating_add(u64::from(window.length));
    let mut hasher = Sha256::new();
    let mut batch = [0_u8; 4096];
    let mut used = 0;
    if let Some(tail) = input.strip_prefix(b"]") {
        input = tail;
    } else {
        loop {
            let first = *input.first()?;
            if !first.is_ascii_digit() {
                return None;
            }
            let mut byte = u16::from(first - b'0');
            input = &input[1..];
            // A nonzero canonical u8 has at most three decimal digits. Zero
            // must be followed immediately by a comma or the closing bracket.
            if first != b'0' {
                if let Some(second) = input.first().copied().filter(u8::is_ascii_digit) {
                    byte = byte * 10 + u16::from(second - b'0');
                    input = &input[1..];
                    if let Some(third) = input.first().copied().filter(u8::is_ascii_digit) {
                        byte = byte * 10 + u16::from(third - b'0');
                        input = &input[1..];
                    }
                }
            }
            if byte > 255 {
                return None;
            }
            let separator = *input.first()?;
            if separator != b',' && separator != b']' {
                return None;
            }
            input = &input[1..];
            let byte = byte as u8;
            if total_size >= window.offset && total_size < end {
                bytes.push(byte);
            }
            if HASH {
                batch[used] = byte;
                used += 1;
                if used == batch.len() {
                    hasher.update(&batch[..]);
                    used = 0;
                }
            }
            total_size = total_size.checked_add(1)?;
            if separator == b']' {
                break;
            }
        }
    }
    if !input.is_empty() {
        return None;
    }
    let digest = if HASH {
        hasher.update(&batch[..used]);
        Some(hasher.finalize().into())
    } else {
        None
    };
    Some(Page {
        bytes,
        total_size,
        digest,
    })
}

#[cfg(test)]
#[path = "kv_range_projection_tests.rs"]
mod tests;
