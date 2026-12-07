#![forbid(unsafe_code)]

use core::convert::Infallible;

/// Format bytes like `pretty-hash` 0.4.1 without its obsolete error dependency.
pub fn fmt(input: &[u8]) -> Result<String, Infallible> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(input.len().saturating_mul(2));
    for &byte in input {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    if encoded.len() > 8 {
        Ok(format!(
            "{}..{}",
            &encoded[..6],
            &encoded[encoded.len() - 2..]
        ))
    } else {
        Ok(encoded)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn matches_upstream_examples() {
        assert_eq!(super::fmt(b"1234").unwrap(), "31323334");
        assert_eq!(super::fmt(b"12345").unwrap(), "313233..35");
    }
}
