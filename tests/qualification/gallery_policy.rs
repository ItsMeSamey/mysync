//! Offline MyGallery schema 1 policy. No registration or provider hooks.
//! Inputs model a current approved pair, verified original writers (never relay IDs),
//! and an atomic snapshot of this exact key. The provider must verify the signed
//! account, resource, key, revision and bytes and serialize decisions with commits.
//! Whole-image integrity and cross-record dependencies require separate checks.

#[derive(Clone, Copy)]
pub struct Pair<'a> {
    pub account: &'a str,
    pub phone: &'a str,
    pub desktop: &'a str,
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
