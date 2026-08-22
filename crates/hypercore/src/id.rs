//! Hypercore ID encoding.
//!
//! Hypercore IDs are z-base-32 encodings of 32-byte public keys, matching the
//! `hypercore-id-encoding` JavaScript package.

use crate::HypercoreError;

const ALPHABET: &[u8; 32] = b"ybndrfg8ejkmcpqxot1uwisza345h769";

/// Encode a 32-byte Hypercore key as its 52-character z-base-32 ID.
pub fn encode_id(key: &[u8; 32]) -> String {
    let mut out = String::with_capacity(52);
    let mut acc = 0u16;
    let mut bits = 0u8;

    for &byte in key {
        acc = (acc << 8) | u16::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 31) as usize] as char);
            acc &= if bits == 0 { 0 } else { (1u16 << bits) - 1 };
        }
    }

    if bits != 0 {
        out.push(ALPHABET[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Decode a Hypercore ID, 64-character hexadecimal key, or `pear://` URL.
pub fn decode_id(input: &str) -> Result<[u8; 32], HypercoreError> {
    let input = input
        .strip_prefix("pear://")
        .map_or(input, |rest| rest.split('/').next().unwrap_or_default());

    if input.len() == 64 {
        let bytes = input.as_bytes();
        let mut out = [0u8; 32];
        for (i, dst) in out.iter_mut().enumerate() {
            let hi = hex(bytes[2 * i]).ok_or_else(invalid_id)?;
            let lo = hex(bytes[2 * i + 1]).ok_or_else(invalid_id)?;
            *dst = (hi << 4) | lo;
        }
        return Ok(out);
    }

    if input.len() != 52 {
        return Err(invalid_id());
    }

    let mut out = [0u8; 32];
    let mut out_index = 0usize;
    let mut acc = 0u16;
    let mut bits = 0u8;
    for byte in input.bytes() {
        let value = ALPHABET
            .iter()
            .position(|&candidate| candidate == byte)
            .ok_or_else(invalid_id)? as u16;
        acc = (acc << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if out_index >= out.len() {
                return Err(invalid_id());
            }
            out[out_index] = (acc >> bits) as u8;
            out_index += 1;
            acc &= if bits == 0 { 0 } else { (1u16 << bits) - 1 };
        }
    }

    // hypercore-id-encoding ignores the unused low four bits in the last z32
    // symbol. Keep decode/is_valid permissive and let normalize_id canonicalize.
    if out_index != 32 || bits != 4 {
        return Err(invalid_id());
    }
    Ok(out)
}

/// Normalize any accepted textual Hypercore key representation to z-base-32.
pub fn normalize_id(input: &str) -> Result<String, HypercoreError> {
    decode_id(input).map(|key| encode_id(&key))
}

/// Return whether a textual Hypercore key representation is valid.
pub fn is_valid_id(input: &str) -> bool {
    decode_id(input).is_ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn invalid_id() -> HypercoreError {
    HypercoreError::BadArgument {
        context: "Invalid Hypercore key".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_id_vector() {
        let key = [b'a'; 32];
        let id = "cfosnambcfosnambcfosnambcfosnambcfosnambcfosnambcfoo";
        assert_eq!(encode_id(&key), id);
        assert_eq!(decode_id(id).unwrap(), key);
        assert_eq!(decode_id(&format!("pear://{id}/foo")).unwrap(), key);
        assert_eq!(
            decode_id(&key.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap(),
            key
        );
        assert!(!is_valid_id("not-an-id"));
    }

    #[test]
    fn javascript_accepts_noncanonical_final_z32_nibble() {
        let key = [b'a'; 32];
        let canonical = "cfosnambcfosnambcfosnambcfosnambcfosnambcfosnambcfoo";
        let noncanonical = "cfosnambcfosnambcfosnambcfosnambcfosnambcfosnambcfot";
        assert_eq!(decode_id(noncanonical).unwrap(), key);
        assert!(is_valid_id(noncanonical));
        assert_eq!(normalize_id(noncanonical).unwrap(), canonical);
    }
}
