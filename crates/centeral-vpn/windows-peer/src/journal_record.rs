//! Platform-neutral journal framing and pre-admission draft classification.
use std::io;

use sha2::{Digest, Sha256};

pub(super) const LIMIT: usize = 32 * 1024;
const MAGIC: &[u8; 8] = b"CTRADMT1";
const HEADER: usize = MAGIC.len() + 8 + 32 + 32;
pub(super) const MAX_RECORD_BYTES: usize = LIMIT + HEADER;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DraftStatus {
    Absent,
    /// Complete and linked to the known predecessor. Still unissued.
    Reclaimable,
    /// Present but unreadable, torn, or linked to some other predecessor.
    Blocked,
}

pub(super) fn classify_draft(
    draft: Option<io::Result<Record>>,
    live: Option<&Record>,
) -> DraftStatus {
    match draft {
        None => DraftStatus::Absent,
        Some(Ok(draft))
            if successor(live)
                .is_ok_and(|(number, parent)| draft.number == number && draft.parent == parent) =>
        {
            DraftStatus::Reclaimable
        }
        Some(_) => DraftStatus::Blocked,
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "foreign or uncertain Windows admission journal record",
    )
}

pub(super) struct Record {
    pub(super) number: u64,
    pub(super) parent: [u8; 32],
    pub(super) bytes: Vec<u8>,
}

impl Record {
    pub(super) fn digest(&self) -> [u8; 32] {
        Sha256::digest(&self.bytes).into()
    }

    pub(super) fn payload(&self) -> &[u8] {
        &self.bytes[HEADER..]
    }
}

pub(super) fn record_from_bytes(bytes: Vec<u8>) -> io::Result<Record> {
    if bytes.len() > MAX_RECORD_BYTES || bytes.len() < HEADER || &bytes[..MAGIC.len()] != MAGIC {
        return Err(invalid());
    }
    let number = u64::from_le_bytes(bytes[8..16].try_into().map_err(|_| invalid())?);
    let parent = bytes[16..48].try_into().map_err(|_| invalid())?;
    let payload_digest: [u8; 32] = Sha256::digest(&bytes[HEADER..]).into();
    if number == 0 || (number == 1 && parent != [0; 32]) || bytes[48..HEADER] != payload_digest {
        return Err(invalid());
    }
    Ok(Record {
        number,
        parent,
        bytes,
    })
}

pub(super) fn encode_record(number: u64, parent: [u8; 32], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER + payload.len());
    bytes.extend(MAGIC);
    bytes.extend(number.to_le_bytes());
    bytes.extend(parent);
    bytes.extend(Sha256::digest(payload));
    bytes.extend(payload);
    bytes
}

pub(super) fn successor(live: Option<&Record>) -> io::Result<(u64, [u8; 32])> {
    match live {
        None => Ok((1, [0; 32])),
        Some(record) => Ok((
            record.number.checked_add(1).ok_or_else(invalid)?,
            record.digest(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preadmission_draft_requires_complete_exact_lineage() {
        let original = record_from_bytes(encode_record(1, [0; 32], b"issued pending")).unwrap();
        let (number, parent) = successor(Some(&original)).unwrap();
        let full = encode_record(number, parent, b"unissued proposal");
        assert_eq!(classify_draft(None, Some(&original)), DraftStatus::Absent);
        assert_eq!(
            classify_draft(Some(record_from_bytes(full.clone())), Some(&original)),
            DraftStatus::Reclaimable
        );
        assert_eq!(
            classify_draft(
                Some(record_from_bytes(full[..full.len() - 1].to_vec())),
                Some(&original)
            ),
            DraftStatus::Blocked
        );
        let fork = encode_record(number, [9; 32], b"complete but unrelated");
        assert_eq!(
            classify_draft(Some(record_from_bytes(fork)), Some(&original)),
            DraftStatus::Blocked
        );
        let unreadable = io::Error::new(io::ErrorKind::PermissionDenied, "draft owner unknown");
        assert_eq!(
            classify_draft(Some(Err(unreadable)), Some(&original)),
            DraftStatus::Blocked
        );
        assert_eq!(original.payload(), b"issued pending");
    }

    #[test]
    fn empty_journal_distinguishes_no_draft_from_torn_first_draft() {
        assert_eq!(classify_draft(None, None), DraftStatus::Absent);
        assert_eq!(
            classify_draft(Some(record_from_bytes(Vec::new())), None),
            DraftStatus::Blocked
        );
        let first = encode_record(1, [0; 32], b"first proposal");
        assert_eq!(
            classify_draft(Some(record_from_bytes(first)), None),
            DraftStatus::Reclaimable
        );
    }
}
