//! One-off file transfers over explicitly accepted Centeral sessions.
//!
//! This module is independent of filesystem paths: Android receivers can use SAF
//! documents. The storage adapter must flush staged bytes before persisting a
//! checkpoint, and persist that checkpoint before acknowledging it. A resumed
//! session must match the complete binding, obtained using `Client::session_peer`.
//! No sync attachment or resource grant is created by a transfer.

use crate::protocol::{SessionPeerRecord, validate_app_id};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const PROTOCOL: &str = "centeral.file-transfer.v1";
pub const OFFER_METADATA_KEY: &str = "centeral.file_transfer.offer.v1";
pub const MAX_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_FRAME_BYTES: usize = MAX_CHUNK_BYTES + 17;
/// Sender policy: fit the 17-byte Chunk envelope in the current 64 KiB reliable
/// session payload. Receivers still accept the full `MAX_CHUNK_BYTES`.
pub const PREFERRED_CHUNK_BYTES: usize = MAX_CHUNK_BYTES - 17;
pub const MAX_JOURNAL_BYTES: usize = 16 * 1024;

fn invalid(message: &'static str) -> Error {
    Error::Protocol(message.into())
}

fn lower_hex(value: &str, bytes: usize) -> bool {
    value.len() == bytes * 2
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A display name, never a remote destination path. The receiver chooses where
/// to save it and must use an exclusive/no-overwrite destination operation.
pub fn validate_file_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|ch| ch.is_control() || "/\\:<>\"|?*".contains(ch))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferOffer {
    pub id: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
}

impl TransferOffer {
    pub fn new(file_name: String, size: u64, sha256: String) -> Result<Self> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| invalid("could not create transfer identity"))?;
        let id = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let offer = Self {
            id,
            file_name,
            size,
            sha256,
        };
        offer.validate()?;
        Ok(offer)
    }

    pub fn validate(&self) -> Result<()> {
        if !lower_hex(&self.id, 16)
            || !lower_hex(&self.sha256, 32)
            || !validate_file_name(&self.file_name)
        {
            return Err(invalid("invalid file transfer offer"));
        }
        Ok(())
    }

    pub fn metadata(&self) -> Result<BTreeMap<String, String>> {
        self.validate()?;
        Ok(BTreeMap::from([(
            OFFER_METADATA_KEY.into(),
            serde_json::to_string(self)?,
        )]))
    }

    pub fn from_metadata(metadata: &BTreeMap<String, String>) -> Result<Self> {
        let value = metadata
            .get(OFFER_METADATA_KEY)
            .ok_or_else(|| invalid("missing file transfer offer"))?;
        if value.len() > 2048 {
            return Err(invalid("file transfer offer is too large"));
        }
        let offer: Self =
            serde_json::from_str(value).map_err(|_| invalid("invalid file transfer offer"))?;
        offer.validate()?;
        Ok(offer)
    }
}

/// Stable across sessions but bound to the exact local account, remote device,
/// application and immutable offered bytes. Session IDs deliberately change on
/// reconnect; they must be resolved to this binding through the Provider again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferBinding {
    pub app_id: String,
    pub local_account: String,
    pub peer_account: String,
    pub peer_device: String,
    pub offer: TransferOffer,
}

impl TransferBinding {
    pub fn for_incoming_session(
        app_id: String,
        local_account: String,
        peer: &SessionPeerRecord,
        offer: TransferOffer,
    ) -> Result<Self> {
        if peer.initiated_by_local || peer.session_id.is_empty() {
            return Err(invalid(
                "transfer requires an incoming authenticated session",
            ));
        }
        let binding = Self {
            app_id,
            local_account,
            peer_account: peer.account_public_key.clone(),
            peer_device: peer.device_id.clone(),
            offer,
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn validate(&self) -> Result<()> {
        self.offer.validate()?;
        if !validate_app_id(&self.app_id)
            || !lower_hex(&self.local_account, 32)
            || !lower_hex(&self.peer_account, 32)
            || !lower_hex(&self.peer_device, 32)
        {
            return Err(invalid("invalid file transfer identity binding"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiveState {
    Offered,
    Receiving,
    Verified,
    Committed,
    Rejected,
    Cancelled,
}

/// Serialize after flushing bytes, then acknowledge. Reopening storage must
/// discard any uncheckpointed suffix and rehash the acknowledged prefix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiveJournal {
    pub version: u8,
    pub binding: TransferBinding,
    pub state: ReceiveState,
    pub next_offset: u64,
}

impl ReceiveJournal {
    pub fn offered(binding: TransferBinding) -> Result<Self> {
        binding.validate()?;
        Ok(Self {
            version: 1,
            binding,
            state: ReceiveState::Offered,
            next_offset: 0,
        })
    }

    pub fn validate(&self) -> Result<()> {
        self.binding.validate()?;
        if self.version != 1
            || self.next_offset > self.binding.offer.size
            || (matches!(self.state, ReceiveState::Offered | ReceiveState::Rejected)
                && self.next_offset != 0)
            || (matches!(self.state, ReceiveState::Verified | ReceiveState::Committed)
                && self.next_offset != self.binding.offer.size)
        {
            return Err(invalid("invalid file transfer checkpoint"));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_JOURNAL_BYTES {
            return Err(invalid("file transfer checkpoint is too large"));
        }
        Ok(bytes)
    }

    pub fn reopen(bytes: &[u8], expected: &TransferBinding) -> Result<Self> {
        if bytes.len() > MAX_JOURNAL_BYTES {
            return Err(invalid("file transfer checkpoint is too large"));
        }
        let journal: Self = serde_json::from_slice(bytes)
            .map_err(|_| invalid("invalid file transfer checkpoint"))?;
        journal.validate()?;
        if &journal.binding != expected {
            return Err(invalid("file transfer resume identity changed"));
        }
        Ok(journal)
    }

    pub fn accept(&mut self) -> Result<()> {
        if self.state != ReceiveState::Offered {
            return Err(invalid("file transfer is not awaiting acceptance"));
        }
        self.state = ReceiveState::Receiving;
        Ok(())
    }

    pub fn reject(&mut self) -> Result<()> {
        if self.state != ReceiveState::Offered {
            return Err(invalid("file transfer is not awaiting acceptance"));
        }
        self.state = ReceiveState::Rejected;
        Ok(())
    }

    /// Check before touching storage. Chunks are contiguous; replay/duplicates
    /// receive the persisted checkpoint instead of rewriting accepted bytes.
    pub fn check_chunk(&self, offset: u64, length: usize) -> Result<()> {
        if self.state != ReceiveState::Receiving
            || offset != self.next_offset
            || length == 0
            || length > MAX_CHUNK_BYTES
            || offset
                .checked_add(length as u64)
                .is_none_or(|end| end > self.binding.offer.size)
        {
            return Err(invalid("file transfer chunk is not admissible"));
        }
        Ok(())
    }

    /// Call only after the matching payload bytes have been durably staged.
    pub fn checkpoint_chunk(&mut self, offset: u64, length: usize) -> Result<()> {
        self.check_chunk(offset, length)?;
        self.next_offset += length as u64;
        Ok(())
    }

    pub fn verified(&mut self, digest: &TransferDigest) -> Result<()> {
        if self.state != ReceiveState::Receiving || self.next_offset != self.binding.offer.size {
            return Err(invalid("file transfer has not received all bytes"));
        }
        digest.verify(&self.binding.offer)?;
        self.state = ReceiveState::Verified;
        Ok(())
    }

    /// Call only after an exclusive destination commit succeeds. Sending
    /// Complete before that point would falsely acknowledge a saved file.
    pub fn committed(&mut self) -> Result<()> {
        if self.state != ReceiveState::Verified {
            return Err(invalid("file transfer is not verified"));
        }
        self.state = ReceiveState::Committed;
        Ok(())
    }

    pub fn cancel(&mut self) -> Result<()> {
        if matches!(self.state, ReceiveState::Committed | ReceiveState::Rejected) {
            return Err(invalid("completed file transfer cannot be cancelled"));
        }
        self.state = ReceiveState::Cancelled;
        Ok(())
    }
}

/// Streaming integrity state, including when replaying a checkpointed prefix.
#[derive(Clone, Default)]
pub struct TransferDigest {
    hasher: Sha256,
    bytes: u64,
}

impl TransferDigest {
    pub fn update(&mut self, bytes: &[u8]) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid("file transfer length overflow"))?;
        self.hasher.update(bytes);
        Ok(())
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn sha256(&self) -> String {
        self.hasher
            .clone()
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn verify(&self, offer: &TransferOffer) -> Result<()> {
        offer.validate()?;
        if self.bytes != offer.size || self.sha256() != offer.sha256 {
            return Err(invalid("received file failed size or SHA-256 verification"));
        }
        Ok(())
    }
}

/// Length-prefixed payload carried by authenticated Provider SessionData events.
/// Event boundaries are not frame boundaries; use `TransferFrameDecoder`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferFrame {
    Chunk { offset: u64, bytes: Vec<u8> },
    Checkpoint { next_offset: u64 },
    Finish,
    Complete,
    Cancel,
}

impl TransferFrame {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = b"CTF1".to_vec();
        out.extend_from_slice(&0u32.to_be_bytes());
        match self {
            Self::Chunk { offset, bytes } => {
                if bytes.is_empty() || bytes.len() > MAX_CHUNK_BYTES {
                    return Err(invalid("invalid file transfer chunk length"));
                }
                out.push(0);
                out.extend_from_slice(&offset.to_be_bytes());
                out.extend_from_slice(bytes);
            }
            Self::Checkpoint { next_offset } => {
                out.push(1);
                out.extend_from_slice(&next_offset.to_be_bytes());
            }
            Self::Finish => out.push(2),
            Self::Complete => out.push(3),
            Self::Cancel => out.push(4),
        }
        let payload_len = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&payload_len.to_be_bytes());
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 9 || bytes.len() > MAX_FRAME_BYTES || &bytes[..4] != b"CTF1" {
            return Err(invalid("invalid file transfer frame"));
        }
        let payload_len = u32::from_be_bytes(
            bytes[4..8]
                .try_into()
                .map_err(|_| invalid("invalid frame length"))?,
        ) as usize;
        if payload_len != bytes.len() - 8 {
            return Err(invalid("file transfer frame length mismatch"));
        }
        match bytes[8] {
            0 if bytes.len() > 17 => Ok(Self::Chunk {
                offset: u64::from_be_bytes(
                    bytes[9..17]
                        .try_into()
                        .map_err(|_| invalid("invalid chunk offset"))?,
                ),
                bytes: bytes[17..].to_vec(),
            }),
            1 if bytes.len() == 17 => Ok(Self::Checkpoint {
                next_offset: u64::from_be_bytes(
                    bytes[9..17]
                        .try_into()
                        .map_err(|_| invalid("invalid checkpoint offset"))?,
                ),
            }),
            2 if bytes.len() == 9 => Ok(Self::Finish),
            3 if bytes.len() == 9 => Ok(Self::Complete),
            4 if bytes.len() == 9 => Ok(Self::Cancel),
            _ => Err(invalid("invalid file transfer frame")),
        }
    }
}

/// Incremental bounded decoder. Malformed input permanently closes this decoder;
/// a new authenticated session gets a new decoder, never byte resynchronization.
#[derive(Default)]
pub struct TransferFrameDecoder {
    pending: Vec<u8>,
    failed: bool,
}

impl TransferFrameDecoder {
    pub fn push(&mut self, fragment: &[u8]) -> Result<Vec<TransferFrame>> {
        let result = self.push_inner(fragment);
        if result.is_err() {
            self.pending.clear();
            self.failed = true;
        }
        result
    }

    fn push_inner(&mut self, fragment: &[u8]) -> Result<Vec<TransferFrame>> {
        if self.failed
            || fragment.len() > MAX_FRAME_BYTES
            || self.pending.len() + fragment.len() > MAX_FRAME_BYTES * 2
        {
            return Err(invalid("file transfer stream exceeds its receive bound"));
        }
        // Preferred chunks usually arrive as one complete session payload.
        // Decode directly while preserving owned frame data and the stream bounds above.
        if self.pending.is_empty()
            && fragment.len() >= 9
            && &fragment[..4] == b"CTF1"
            && u32::from_be_bytes([fragment[4], fragment[5], fragment[6], fragment[7]]) as usize
                == fragment.len() - 8
        {
            return TransferFrame::decode(fragment).map(|frame| vec![frame]);
        }
        self.pending.extend_from_slice(fragment);
        let mut frames = Vec::new();
        let mut consumed = 0;
        while self.pending.len() - consumed >= 8 {
            let header = &self.pending[consumed..consumed + 8];
            if &header[..4] != b"CTF1" {
                return Err(invalid("invalid file transfer stream magic"));
            }
            let payload_len = u32::from_be_bytes(
                header[4..8]
                    .try_into()
                    .map_err(|_| invalid("invalid frame length"))?,
            ) as usize;
            if payload_len == 0 || payload_len > MAX_FRAME_BYTES - 8 {
                return Err(invalid("invalid file transfer stream length"));
            }
            let length = payload_len + 8;
            if self.pending.len() - consumed < length {
                break;
            }
            frames.push(TransferFrame::decode(
                &self.pending[consumed..consumed + length],
            )?);
            consumed += length;
        }
        self.pending.drain(..consumed);
        Ok(frames)
    }

    pub fn finish(self) -> Result<()> {
        if self.failed || !self.pending.is_empty() {
            return Err(invalid(
                "file transfer stream ended with an incomplete frame",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_and_stream_decode_match_shared_android_wire_vectors() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/protocol/file-transfer-v1.json"))
                .unwrap();
        assert_eq!(fixture["schema_version"], 1);
        assert_eq!(fixture["protocol"], PROTOCOL);
        assert_eq!(fixture["offer_metadata_key"], OFFER_METADATA_KEY);
        fn hex_bytes(value: &str) -> Vec<u8> {
            assert_eq!(value.len() % 2, 0);
            value
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect()
        }
        let mut expected_frames = Vec::new();
        let mut wire = Vec::new();
        for vector in fixture["frames"].as_array().unwrap() {
            let offset = || vector["offset"].as_str().unwrap().parse::<u64>().unwrap();
            let frame = match vector["kind"].as_str().unwrap() {
                "chunk" => TransferFrame::Chunk {
                    offset: offset(),
                    bytes: hex_bytes(vector["data_hex"].as_str().unwrap()),
                },
                "checkpoint" => TransferFrame::Checkpoint {
                    next_offset: offset(),
                },
                "finish" => TransferFrame::Finish,
                "complete" => TransferFrame::Complete,
                "cancel" => TransferFrame::Cancel,
                _ => panic!("unknown fixed fixture kind"),
            };
            let expected = hex_bytes(vector["encoded_hex"].as_str().unwrap());
            assert_eq!(frame.encode().unwrap(), expected, "{}", vector["name"]);
            assert_eq!(TransferFrame::decode(&expected).unwrap(), frame);
            wire.extend(expected);
            expected_frames.push(frame);
        }
        for fragment_size in [1, 7, 65536] {
            let mut decoder = TransferFrameDecoder::default();
            let mut actual = Vec::new();
            for fragment in wire.chunks(fragment_size) {
                actual.extend(decoder.push(fragment).unwrap());
            }
            decoder.finish().unwrap();
            assert_eq!(actual, expected_frames);
        }
        let offer_json = fixture["offer_json"].as_str().unwrap();
        let offer: TransferOffer = serde_json::from_str(offer_json).unwrap();
        offer.validate().unwrap();
        assert_eq!(offer.metadata().unwrap()[OFFER_METADATA_KEY], offer_json);
        for name in fixture["valid_file_names"].as_array().unwrap() {
            assert!(validate_file_name(name.as_str().unwrap()), "{name}");
        }
        for name in fixture["invalid_file_names"].as_array().unwrap() {
            assert!(!validate_file_name(name.as_str().unwrap()), "{name}");
        }
    }

    #[test]
    fn stream_decoder_handles_provider_splits_and_rejects_truncation() {
        let chunk = TransferFrame::Chunk {
            offset: 0,
            bytes: vec![123; MAX_CHUNK_BYTES],
        };
        let mut stream = chunk.encode().unwrap();
        stream.extend(TransferFrame::Finish.encode().unwrap());
        for fragment_size in [1, 7, 65536] {
            let mut decoder = TransferFrameDecoder::default();
            let mut observed = Vec::new();
            for fragment in stream.chunks(fragment_size) {
                observed.extend(decoder.push(fragment).unwrap());
            }
            decoder.finish().unwrap();
            assert_eq!(observed, vec![chunk.clone(), TransferFrame::Finish]);
        }
        // Complete preferred frames still own their data after the input is reused.
        let preferred = TransferFrame::Chunk {
            offset: 41,
            bytes: vec![79; PREFERRED_CHUNK_BYTES],
        };
        let mut wire = preferred.encode().unwrap();
        let mut decoder = TransferFrameDecoder::default();
        let decoded = decoder.push(&wire).unwrap();
        wire.fill(0);
        assert_eq!(decoded, vec![preferred]);
        // The same decoder must then resume ordinary fragmented/coalesced decoding.
        assert!(decoder.push(&stream[..7]).unwrap().is_empty());
        let mut remainder = Vec::new();
        for fragment in stream[7..].chunks(65536) {
            remainder.extend(decoder.push(fragment).unwrap());
        }
        assert_eq!(remainder, vec![chunk.clone(), TransferFrame::Finish]);
        decoder.finish().unwrap();

        // A complete malformed frame poisons the stream just like fragmented errors.
        let mut malformed = TransferFrame::Finish.encode().unwrap();
        malformed[8] = 255;
        let mut decoder = TransferFrameDecoder::default();
        assert!(decoder.push(&malformed).is_err());
        assert!(
            decoder
                .push(&TransferFrame::Complete.encode().unwrap())
                .is_err()
        );
        assert!(decoder.finish().is_err());

        let mut decoder = TransferFrameDecoder::default();
        decoder.push(&stream[..100]).unwrap();
        assert!(decoder.finish().is_err());
        let mut decoder = TransferFrameDecoder::default();
        assert!(decoder.push(b"CTF1\xff\xff\xff\xff").is_err());
        assert!(
            decoder
                .push(&TransferFrame::Finish.encode().unwrap())
                .is_err()
        );
    }

    fn binding(bytes: &[u8]) -> TransferBinding {
        let mut digest = TransferDigest::default();
        digest.update(bytes).unwrap();
        TransferBinding {
            app_id: "test.files".into(),
            local_account: "11".repeat(32),
            peer_account: "22".repeat(32),
            peer_device: "33".repeat(32),
            offer: TransferOffer {
                id: "44".repeat(16),
                file_name: "report.txt".into(),
                size: bytes.len() as u64,
                sha256: digest.sha256(),
            },
        }
    }

    #[test]
    fn restart_requires_the_same_peer_app_offer_and_checkpoint() {
        let expected = binding(b"abcdef");
        let mut journal = ReceiveJournal::offered(expected.clone()).unwrap();
        assert!(journal.check_chunk(0, 3).is_err());
        journal.accept().unwrap();
        journal.checkpoint_chunk(0, 3).unwrap();
        let saved = journal.encode().unwrap();
        let mut reopened = ReceiveJournal::reopen(&saved, &expected).unwrap();
        assert!(reopened.check_chunk(0, 3).is_err());
        assert!(reopened.check_chunk(4, 2).is_err());
        reopened.checkpoint_chunk(3, 3).unwrap();
        for field in 0..5 {
            let mut changed = expected.clone();
            match field {
                0 => changed.app_id.push('x'),
                1 => changed.peer_device = "55".repeat(32),
                2 => changed.peer_account = "66".repeat(32),
                3 => changed.offer.sha256 = "77".repeat(32),
                _ => changed.local_account = "88".repeat(32),
            };
            assert!(ReceiveJournal::reopen(&saved, &changed).is_err());
        }
    }

    #[test]
    fn checksum_failure_cannot_be_committed_and_cancel_stops_writes() {
        let mut journal = ReceiveJournal::offered(binding(b"abc")).unwrap();
        journal.accept().unwrap();
        journal.checkpoint_chunk(0, 3).unwrap();
        let mut corrupt = TransferDigest::default();
        corrupt.update(b"abd").unwrap();
        assert!(journal.verified(&corrupt).is_err());
        assert!(journal.committed().is_err());
        journal.cancel().unwrap();
        assert!(journal.check_chunk(3, 1).is_err());
        assert!(journal.verified(&corrupt).is_err());
        let saved = journal.encode().unwrap();
        assert_eq!(
            ReceiveJournal::reopen(&saved, &journal.binding)
                .unwrap()
                .state,
            ReceiveState::Cancelled
        );
    }

    #[test]
    fn empty_files_and_rehashed_resume_require_verified_commit() {
        for bytes in [b"".as_slice(), b"abcdef".as_slice()] {
            let mut journal = ReceiveJournal::offered(binding(bytes)).unwrap();
            journal.accept().unwrap();
            let mut digest = TransferDigest::default();
            for chunk in bytes.chunks(2) {
                digest.update(chunk).unwrap();
                journal
                    .checkpoint_chunk(journal.next_offset, chunk.len())
                    .unwrap();
            }
            journal.verified(&digest).unwrap();
            journal.committed().unwrap();
            assert!(journal.cancel().is_err());
            assert_eq!(
                ReceiveJournal::reopen(&journal.encode().unwrap(), &journal.binding)
                    .unwrap()
                    .state,
                ReceiveState::Committed
            );
        }
    }

    #[test]
    fn malicious_names_and_oversized_truncated_frames_are_rejected() {
        for name in ["../x", "a/b", "C:\\x", "..", "CON.txt", "a\0b", "a."] {
            assert!(!validate_file_name(name));
        }
        assert!(validate_file_name("holiday photo.png"));
        assert!(TransferFrame::decode(b"CTF1\0").is_err());
        assert!(TransferFrame::decode(b"CTF1\x02garbage").is_err());
        assert!(
            TransferFrame::Chunk {
                offset: 0,
                bytes: vec![0; MAX_CHUNK_BYTES + 1]
            }
            .encode()
            .is_err()
        );
        let frame = TransferFrame::Chunk {
            offset: u64::MAX,
            bytes: vec![0; MAX_CHUNK_BYTES],
        };
        assert_eq!(
            TransferFrame::decode(&frame.encode().unwrap()).unwrap(),
            frame
        );
    }
}
