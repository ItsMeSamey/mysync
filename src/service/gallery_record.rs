//! MyGallery v1 record validation. The caller supplies the approved pair and
//! resource incarnation from the current provider session, never the relay.

#[derive(Clone, Copy)]
pub struct Pair<'a> {
    pub account: &'a str,
    pub phone: &'a str,
    pub desktop: &'a str,
}

impl Pair<'_> {
    pub fn wakes(self, local: &str, writer: &str, key: &str) -> bool {
        (local == self.desktop
            && writer == self.phone
            && key.strip_prefix("head.") == Some(self.phone))
            || (local == self.phone
                && writer == self.desktop
                && key.strip_prefix("ack.").and_then(|s| s.split_once('.'))
                    == Some((self.desktop, self.phone)))
    }
}

#[derive(Clone, Copy)]
pub struct Origin<'a> {
    pub account: &'a str,
    pub device: &'a str,
}

pub enum Prior<'a> {
    Absent,
    Unverified,
    Verified(Origin<'a>, &'a [u8]),
}

pub enum Operation<'a> {
    Get,
    Put(&'a [u8]),
    Delete,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision<'a> {
    Reject,
    Absent,
    Read,
    Unchanged,
    Commit { wake: Option<&'a str> },
}

fn id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn number(s: &str) -> Option<i64> {
    if s.len() > 19
        || (s.starts_with('0') && s.len() != 1)
        || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse().ok()
}

enum Format<'a> {
    Counter,
    Manifest(Option<&'a str>),
    Part(i64),
}

impl Format<'_> {
    // A validated counter or zero for immutable content.
    fn validate(&self, bytes: &[u8]) -> Option<i64> {
        if let Self::Part(index) = self {
            const CHUNK: i64 = 1 << 20;
            let len = i64::try_from(bytes.len()).ok()?;
            index.checked_mul(CHUNK)?.checked_add(len)?;
            return (1..=CHUNK).contains(&len).then_some(0);
        }
        if bytes.len() > 86 {
            return None;
        }
        let body = std::str::from_utf8(bytes).ok()?.strip_prefix("1 ")?;
        match self {
            Self::Counter => number(body),
            Self::Manifest(expected) => {
                let (digest, len) = body.split_once(' ')?;
                (id(digest) && expected.is_none_or(|hash| hash == digest) && number(len)? > 0)
                    .then_some(0)
            }
            Self::Part(_) => unreachable!(),
        }
    }
}

pub fn decide<'a>(
    pair: Option<Pair<'a>>,
    actor: Option<Origin<'_>>,
    key: &str,
    prior: Prior<'_>,
    op: Operation<'_>,
) -> Decision<'a> {
    use Decision::*;
    let (Some(pair), Some(actor)) = (pair, actor) else {
        return Reject;
    };
    let Pair {
        account,
        phone,
        desktop,
    } = pair;
    if !id(account)
        || !id(phone)
        || !id(desktop)
        || phone == desktop
        || key.len() > 136
        || actor.account != account
        || (actor.device != phone && actor.device != desktop)
    {
        return Reject;
    }
    let mut fields = key.split('.');
    let (writer, wake, format) = match (fields.next(), fields.next(), fields.next(), fields.next())
    {
        (Some("head"), Some(p), None, None) if p == phone => {
            (phone, Some(desktop), Format::Counter)
        }
        (Some("ack"), Some(d), Some(p), None) if d == desktop && p == phone => {
            (desktop, Some(phone), Format::Counter)
        }
        (Some("image"), Some(p), Some(n), None) if p == phone && number(n).is_some() => {
            (phone, None, Format::Manifest(None))
        }
        (Some("stored"), Some(d), Some(h), None) if d == desktop && id(h) => {
            (desktop, None, Format::Manifest(Some(h)))
        }
        (Some("part"), Some(h), Some(i), None) if id(h) => {
            let Some(index) = number(i) else {
                return Reject;
            };
            if index > (i64::MAX - 1) / (1 << 20) {
                return Reject;
            }
            (phone, None, Format::Part(index))
        }
        _ => return Reject,
    };
    let existing = match prior {
        Prior::Absent => None,
        Prior::Verified(origin, bytes) if origin.account == account && origin.device == writer => {
            let Some(previous) = format.validate(bytes) else {
                return Reject;
            };
            Some((bytes, previous))
        }
        _ => return Reject,
    };
    match op {
        Operation::Get => {
            if existing.is_some() {
                Read
            } else {
                Absent
            }
        }
        Operation::Put(value) if actor.device == writer => {
            let Some(next) = format.validate(value) else {
                return Reject;
            };
            if let Some((old, previous)) = existing {
                if value == old {
                    return Unchanged;
                }
                if !matches!(format, Format::Counter) || next <= previous {
                    return Reject;
                }
            }
            Commit { wake }
        }
        _ => Reject,
    }
}

/// Exact account-only Gallery resource and outer KV revision.
#[derive(Clone, Copy)]
pub struct Record<'a> {
    pub pair: Pair<'a>,
    pub incarnation: &'a str,
    pub key: &'a str,
    pub counter: u64,
    pub writer: &'a str,
}

impl Record<'_> {
    fn message(self, value: &[u8]) -> Option<Vec<u8>> {
        let origin = Origin {
            account: self.pair.account,
            device: self.writer,
        };
        if self.counter == 0
            || !id(self.incarnation)
            || !matches!(
                decide(
                    Some(self.pair),
                    Some(origin),
                    self.key,
                    Prior::Absent,
                    Operation::Put(value)
                ),
                Decision::Commit { .. }
            )
        {
            return None;
        }
        use sha2::{Digest, Sha256};
        let mut message =
            b"MySync\0mygallery\0account-only-v1:mygallery-images-v1\0Ed25519-v1\0".to_vec();
        // All IDs are canonical 64-byte hex. Only the key varies in length.
        for field in [
            self.pair.account,
            self.pair.phone,
            self.pair.desktop,
            self.incarnation,
            self.writer,
        ] {
            message.extend_from_slice(field.as_bytes());
        }
        message.extend_from_slice(&self.counter.to_be_bytes());
        message.extend_from_slice(&(self.key.len() as u16).to_be_bytes());
        message.extend_from_slice(self.key.as_bytes());
        message.extend_from_slice(&Sha256::digest(value));
        Some(message)
    }

    pub fn seal(self, value: &[u8], sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Option<Vec<u8>> {
        let signature = sign(&self.message(value)?);
        let mut envelope = Vec::with_capacity(64 + value.len());
        envelope.extend_from_slice(&signature);
        envelope.extend_from_slice(value);
        Some(envelope)
    }

    /// Bad signatures are errors, never an absent value.
    pub fn verify(self, envelope: &[u8]) -> Option<&[u8]> {
        use ed25519_dalek::{Signature, VerifyingKey};
        let (signature, value) = envelope.split_first_chunk::<64>()?;
        let message = self.message(value)?;
        let mut public = [0; 32];
        hex::decode_to_slice(self.writer, &mut public).ok()?;
        VerifyingKey::from_bytes(&public)
            .ok()?
            .verify_strict(&message, &Signature::from_bytes(signature))
            .ok()?;
        Some(value)
    }
}
