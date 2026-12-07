//! Bounded authoritative device-name messages shared by native platform adapters.
//! No socket, cache, recursion, mesh admission or operating-system DNS configuration.
//! These helpers do not establish authority: obtain each answer from the original
//! live Endpoint owner. A formatted name does not imply native name resolution.
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

pub const MAX_MESSAGE: usize = 4096;
const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// Canonical, untruncated base32 encoding used by the identity-qualified namespace.
pub fn identity_label(prefix: &str, key: &[u8; 32]) -> String {
    let mut result = String::from(prefix);
    let mut bits = 0u8;
    let mut value = 0u16;
    for byte in key {
        value = (value << 8) | u16::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            result.push(ALPHABET[usize::from((value >> bits) & 31)] as char);
        }
    }
    if bits != 0 {
        result.push(ALPHABET[usize::from((value << (5 - bits)) & 31)] as char);
    }
    result
}
/// Exact authoritative account suffix; never a recursive resolver configuration.
pub fn zone(account: &[u8; 32]) -> String {
    format!("{}.centeral.internal", identity_label("a-", account))
}
/// Stable display name, independent of mutable device labels.
pub fn device_hostname(account: &[u8; 32], device: &[u8; 32]) -> String {
    format!("{}.{}", identity_label("d-", device), zone(account))
}
fn device(label: &str) -> Option<[u8; 32]> {
    let tail = label.strip_prefix("d-")?;
    if tail.len() != 52 {
        return None;
    }
    let mut result = [0u8; 32];
    let (mut value, mut bits, mut at) = (0u16, 0u8, 0usize);
    for ch in tail.bytes() {
        value = (value << 5) | u16::try_from(ALPHABET.iter().position(|b| *b == ch)?).ok()?;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if at == result.len() {
                return None;
            }
            result[at] = (value >> bits) as u8;
            at += 1;
        }
    }
    (at == 32 && identity_label("d-", &result) == label).then_some(result)
}

/// A recognized exact-account question target; neither form grants access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameTarget {
    Device([u8; 32]),
    Alias(String),
}

/// An exact device display name usable as one DNS label. No trimming, Unicode
/// conversion, truncation or slugging; the entire canonical d- prefix is reserved.
pub fn alias_label(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    if !(1..=63).contains(&bytes.len())
        || !bytes.first()?.is_ascii_alphanumeric()
        || !bytes.last()?.is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return None;
    }
    let label = name.to_ascii_lowercase();
    (!label.starts_with("d-")).then_some(label)
}

/// A fresh Provider observation. It never grants packet permission or native readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum NameAnswer {
    Address(Ipv4Addr),
    NotFound,
    Unavailable,
}

/// One bounded IN-class question. Unsupported or foreign zones receive REFUSED;
/// a platform needing ordinary DNS must route those separately, never recursively here.
#[derive(Clone, Debug)]
pub struct Question {
    id: [u8; 2],
    rd: bool,
    encoded: Vec<u8>,
    kind: u16,
    target: Option<NameTarget>,
    inside: bool,
}
impl Question {
    pub fn parse(bytes: &[u8], account: &[u8; 32]) -> Option<Self> {
        if !(12..=MAX_MESSAGE).contains(&bytes.len())
            || bytes[2] & 0xf8 != 0
            || bytes[3] & 0x0f != 0
            || bytes[4..6] != [0, 1]
            || bytes[6..10] != [0, 0, 0, 0]
        {
            return None;
        }
        let mut at = 12;
        let labels = read_name(bytes, &mut at)?;
        let kind = read_u16(bytes, &mut at)?;
        if read_u16(bytes, &mut at)? != 1 {
            return None;
        }
        let additional = u16::from_be_bytes([bytes[10], bytes[11]]);
        if additional > 1 {
            return None;
        }
        if additional == 1 {
            if !read_name(bytes, &mut at)?.is_empty() || read_u16(bytes, &mut at)? != 41 {
                return None;
            }
            read_u16(bytes, &mut at)?;
            if *bytes.get(at + 1)? != 0 {
                return None;
            } // EDNS version zero only.
            at = at.checked_add(4)?;
            let length = usize::from(read_u16(bytes, &mut at)?);
            at = at.checked_add(length)?;
        }
        if at != bytes.len() {
            return None;
        }
        let suffix = zone(account);
        let name = labels.join(".").to_ascii_lowercase();
        let inside = name == suffix || name.ends_with(&format!(".{suffix}"));
        let target = if labels.len() == 4 && inside {
            let label = labels[0].to_ascii_lowercase();
            device(&label)
                .map(NameTarget::Device)
                .or_else(|| alias_label(&label).map(NameTarget::Alias))
        } else {
            None
        };
        let mut encoded = Vec::with_capacity(name.len() + 6);
        for label in &labels {
            encoded.push(label.len() as u8);
            encoded.extend_from_slice(label.as_bytes());
        }
        encoded.push(0);
        encoded.extend_from_slice(&kind.to_be_bytes());
        encoded.extend_from_slice(&1u16.to_be_bytes());
        Some(Self {
            id: [bytes[0], bytes[1]],
            rd: bytes[2] & 1 != 0,
            encoded,
            kind,
            target,
            inside,
        })
    }
    /// Canonical device only within the account supplied to `parse`.
    pub fn remote(&self) -> Option<[u8; 32]> {
        match self.target.as_ref() {
            Some(NameTarget::Device(device)) => Some(*device),
            _ => None,
        }
    }
    /// Recognized canonical identity or alias within the original account zone.
    pub fn target(&self) -> Option<NameTarget> {
        self.target.clone()
    }
    pub fn response(&self, answer: NameAnswer) -> Vec<u8> {
        let code = if !self.inside {
            5
        } else {
            match answer {
                NameAnswer::Unavailable => 2,
                NameAnswer::NotFound => 3,
                NameAnswer::Address(_) => 0,
            }
        };
        let address = match answer {
            NameAnswer::Address(value)
                if self.inside && self.target.is_some() && self.kind == 1 =>
            {
                Some(value)
            }
            _ => None,
        };
        let mut out = Vec::with_capacity(12 + self.encoded.len() + 16);
        out.extend_from_slice(&self.id);
        // Authoritative only in our zone; never claim recursion or DNSSEC validation.
        out.extend_from_slice(&[
            0x80 | if self.inside { 4 } else { 0 } | u8::from(self.rd),
            code,
        ]);
        out.extend_from_slice(&[0, 1, 0, u8::from(address.is_some()), 0, 0, 0, 0]);
        out.extend_from_slice(&self.encoded);
        if let Some(value) = address {
            out.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4]);
            out.extend_from_slice(&value.octets());
        }
        out
    }
}
fn read_u16(bytes: &[u8], at: &mut usize) -> Option<u16> {
    let value = bytes.get(*at..at.checked_add(2)?)?;
    *at += 2;
    Some(u16::from_be_bytes([value[0], value[1]]))
}
fn read_name(bytes: &[u8], at: &mut usize) -> Option<Vec<String>> {
    let mut cursor = *at;
    let mut labels = Vec::new();
    let mut end = None;
    let mut length = 1;
    // A pointer loop cannot consume unbounded CPU or stack; no recursion.
    for _ in 0..128 {
        let size = *bytes.get(cursor)?;
        if size & 0xc0 == 0xc0 {
            let next = *bytes.get(cursor + 1)?;
            end.get_or_insert(cursor + 2);
            let offset = (usize::from(size & 63) << 8) | usize::from(next);
            if offset >= cursor {
                return None;
            }
            cursor = offset;
            continue;
        }
        if size > 63 {
            return None;
        }
        cursor += 1;
        if size == 0 {
            *at = end.unwrap_or(cursor);
            return Some(labels);
        }
        length += usize::from(size) + 1;
        if length > 255 {
            return None;
        }
        let label = bytes.get(cursor..cursor + usize::from(size))?;
        if !label
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return None;
        }
        labels.push(String::from_utf8(label.to_vec()).ok()?);
        cursor += usize::from(size);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn query(account: [u8; 32], remote: [u8; 32], kind: u16) -> Vec<u8> {
        named_query(
            &format!("{}.{}", identity_label("d-", &remote), zone(&account)),
            kind,
        )
    }
    fn named_query(name: &str, kind: u16) -> Vec<u8> {
        let mut value = vec![0x21, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            value.push(label.len() as u8);
            value.extend_from_slice(label.as_bytes());
        }
        value.push(0);
        value.extend_from_slice(&kind.to_be_bytes());
        value.extend_from_slice(&[0, 1]);
        value
    }
    #[test]
    fn full_identity_account_and_address_response_survive_codec_without_aliasing() {
        for key in [[0; 32], [255; 32], std::array::from_fn(|i| i as u8)] {
            assert_eq!(device(&identity_label("d-", &key)), Some(key));
            let q = query([17; 32], key, 1);
            let parsed = Question::parse(&q, &[17; 32]).unwrap();
            assert_eq!(parsed.remote(), Some(key));
            let response = parsed.response(NameAnswer::Address(Ipv4Addr::new(100, 64, 2, 3)));
            assert_eq!(&response[..8], &[0x21, 0x34, 0x85, 0, 0, 1, 0, 1]);
            assert_eq!(&response[response.len() - 4..], &[100, 64, 2, 3]);
            assert_eq!(
                Question::parse(&q, &[18; 32])
                    .unwrap()
                    .response(NameAnswer::NotFound)[3],
                5
            );
        }
    }
    #[test]
    fn revocation_unavailable_and_ipv4_only_answers_are_distinct() {
        let q = Question::parse(&query([1; 32], [2; 32], 1), &[1; 32]).unwrap();
        assert_eq!(q.response(NameAnswer::NotFound)[3], 3);
        assert_eq!(q.response(NameAnswer::Unavailable)[3], 2);
        let q6 = Question::parse(&query([1; 32], [2; 32], 28), &[1; 32]).unwrap();
        let answer = q6.response(NameAnswer::Address(Ipv4Addr::new(100, 64, 1, 1)));
        assert_eq!(&answer[3..8], &[0, 0, 1, 0, 0]);
    }
    #[test]
    fn mixed_case_question_is_echoed_without_changing_identity() {
        let mut q = query([1; 32], [2; 32], 1);
        for (index, byte) in q[12..].iter_mut().enumerate() {
            if index % 2 == 0 && byte.is_ascii_lowercase() {
                *byte = byte.to_ascii_uppercase();
            }
        }
        let parsed = Question::parse(&q, &[1; 32]).unwrap();
        assert_eq!(parsed.remote(), Some([2; 32]));
        let answer = parsed.response(NameAnswer::Address(Ipv4Addr::new(100, 64, 1, 1)));
        assert_eq!(&answer[12..q.len()], &q[12..]);
        let mut label = identity_label("d-", &[0; 32]);
        label.pop();
        label.push('b');
        assert!(device(&label).is_none());
    }
    #[test]
    fn aliases_are_exact_ascii_labels_and_never_reinterpret_canonical_or_foreign_names() {
        assert_eq!(alias_label("Work-Laptop9"), Some("work-laptop9".into()));
        assert_eq!(alias_label(&"A".repeat(63)), Some("a".repeat(63)));
        for invalid in [
            "",
            " laptop",
            "laptop ",
            "two words",
            "a.b",
            "a_b",
            "-a",
            "a-",
            "é",
            "D-broken",
        ] {
            assert!(alias_label(invalid).is_none(), "{invalid}");
        }
        assert!(alias_label(&"a".repeat(64)).is_none());
        let account = [7; 32];
        let query = named_query(&format!("WoRk-LaPtOp9.{}", zone(&account)), 1);
        let question = Question::parse(&query, &account).unwrap();
        assert_eq!(
            question.target(),
            Some(NameTarget::Alias("work-laptop9".into()))
        );
        assert_eq!(question.remote(), None);
        let answer = question.response(NameAnswer::Address(Ipv4Addr::new(100, 64, 2, 3)));
        assert_eq!(&answer[6..8], &[0, 1]);
        assert_eq!(&answer[12..query.len()], &query[12..]);
        assert_eq!(&answer[answer.len() - 10..answer.len() - 6], &[0, 0, 0, 0]); // TTL zero.
        assert_eq!(Question::parse(&query, &[8; 32]).unwrap().target(), None);
        assert_eq!(
            Question::parse(&query, &[8; 32])
                .unwrap()
                .response(NameAnswer::NotFound)[3],
            5
        );
        for label in ["d-broken", "D-broken", "-bad", "bad-"] {
            let q = Question::parse(
                &named_query(&format!("{label}.{}", zone(&account)), 1),
                &account,
            )
            .unwrap();
            assert_eq!(q.target(), None);
            assert_eq!(
                &q.response(NameAnswer::Address(Ipv4Addr::LOCALHOST))[6..8],
                &[0, 0]
            );
        }
        let nested = Question::parse(
            &named_query(&format!("a.b.{}", zone(&account)), 1),
            &account,
        )
        .unwrap();
        assert_eq!(nested.target(), None);
        let v6 = Question::parse(
            &named_query(&format!("laptop.{}", zone(&account)), 28),
            &account,
        )
        .unwrap();
        assert_eq!(
            &v6.response(NameAnswer::Address(Ipv4Addr::LOCALHOST))[6..8],
            &[0, 0]
        );
    }
    #[test]
    fn truncated_compressed_and_trailing_input_are_bounded() {
        let q = query([1; 32], [2; 32], 1);
        for end in 0..q.len() {
            assert!(Question::parse(&q[..end], &[1; 32]).is_none());
        }
        let mut cycle = q.clone();
        cycle[12] = 0xc0;
        cycle[13] = 12;
        assert!(Question::parse(&cycle, &[1; 32]).is_none());
        let mut extra = q;
        extra.push(1);
        assert!(Question::parse(&extra, &[1; 32]).is_none());
    }
}
