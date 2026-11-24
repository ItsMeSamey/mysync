//! Read-only live-folder protocol. These types confer neither filesystem nor session authority.
//! Opaque item handles belong to one approved export/session; names are presentation only.
//! A committed output may remain undelivered. Provider closure cannot prove adapter-worker join.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const PROTOCOL: &str = "centeral.live-folder.v1";
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_ENTRIES: usize = 32;
pub const MAX_CHUNK_BYTES: usize = 8 * 1024;
pub const MAX_READ_BYTES: u32 = 256 * 1024;
pub const MAX_TICKETS: usize = 64;
pub const MAX_EXPORTS: usize = 16;
pub const MAX_OUTPUTS: usize = 33;
/// Includes the eight-byte prefix, keeping one output within one session payload.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;
pub const ROOT_HANDLE: &str = "root";
const MAGIC: &[u8; 4] = b"CLF1";

pub fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn validate_id(value: &str) -> Result<()> {
    if valid_id(value) {
        Ok(())
    } else {
        Err(invalid("invalid live folder identifier"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FolderReadOperation {
    List {
        directory: String,
        cursor: Option<String>,
    },
    Stat {
        item: String,
    },
    ReadRange {
        item: String,
        offset: u64,
        length: u32,
    },
    OpenCopy {
        item: String,
    },
    ReadCopy {
        token: String,
        offset: u64,
        length: u32,
    },
    FinishCopy {
        token: String,
    },
    CloseCopy {
        token: String,
    },
}

impl FolderReadOperation {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::List { directory, cursor } => {
                validate_id(directory)?;
                if let Some(cursor) = cursor {
                    validate_id(cursor)?;
                }
            }
            Self::Stat { item } | Self::OpenCopy { item } => validate_id(item)?,
            Self::FinishCopy { token } | Self::CloseCopy { token } => validate_id(token)?,
            Self::ReadRange {
                item,
                offset,
                length,
            }
            | Self::ReadCopy {
                token: item,
                offset,
                length,
            } => {
                validate_id(item)?;
                if *length == 0
                    || *length > MAX_READ_BYTES
                    || offset.checked_add(u64::from(*length)).is_none()
                {
                    return Err(invalid("invalid live folder read range"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderEntry {
    pub handle: String,
    /// Display only, never a path component or lookup authority.
    pub name: String,
    pub directory: bool,
    pub size: Option<u64>,
}

impl FolderEntry {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.handle)?;
        if self.name.is_empty()
            || self.name.len() > 255
            || self.name.chars().any(char::is_control)
            || self.directory && self.size.is_some()
        {
            return Err(invalid("invalid live folder entry"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderReadFailure {
    Unavailable,
    PermissionLost,
    Changed,
    Unsupported,
    Io,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FolderReadResult {
    Entries {
        entries: Vec<FolderEntry>,
        next_cursor: Option<String>,
    },
    Stat {
        entry: FolderEntry,
    },
    Chunk {
        offset: u64,
        bytes: Vec<u8>,
        eof: bool,
    },
    Failed {
        code: FolderReadFailure,
    },
    CopyOpened {
        descriptor: crate::live_folder_request::CopyDescriptor,
    },
    CopyComplete {
        completion: crate::live_folder_request::CopyComplete,
    },
    CopyClosed {
        token: String,
    },
}

impl FolderReadResult {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Entries {
                entries,
                next_cursor,
            } => {
                if entries.len() > MAX_ENTRIES {
                    return Err(invalid("live folder page exceeds bound"));
                }
                let mut handles = BTreeSet::new();
                for entry in entries {
                    entry.validate()?;
                    if !handles.insert(&entry.handle) {
                        return Err(invalid("duplicate live folder item"));
                    }
                }
                if let Some(cursor) = next_cursor {
                    validate_id(cursor)?;
                }
            }
            Self::Stat { entry } => entry.validate()?,
            Self::Chunk { offset, bytes, eof } => {
                if bytes.len() > MAX_CHUNK_BYTES
                    || bytes.is_empty() && !eof
                    || offset.checked_add(bytes.len() as u64).is_none()
                {
                    return Err(invalid("invalid live folder chunk"));
                }
            }
            Self::Failed { .. } => {}
            Self::CopyOpened { descriptor } => descriptor.validate()?,
            Self::CopyComplete { completion } => completion.validate()?,
            Self::CopyClosed { token } => validate_id(token)?,
        }
        Ok(())
    }

    /// Return cumulative admitted bytes and whether this result completes the operation.
    /// Short non-EOF reads remain incomplete; neither completion nor EOF proves delivery.
    pub fn validate_for(
        &self,
        operation: &FolderReadOperation,
        already_sent: u64,
    ) -> Result<(u64, bool)> {
        operation.validate()?;
        self.validate()?;
        let allowed_progress = match operation {
            FolderReadOperation::ReadRange { length, .. }
            | FolderReadOperation::ReadCopy { length, .. } => u64::from(*length),
            _ => 0,
        };
        if already_sent > allowed_progress {
            return Err(invalid("invalid live folder progress"));
        }
        match (operation, self) {
            (_, Self::Failed { .. }) => Ok((already_sent, true)),
            (FolderReadOperation::List { cursor, .. }, Self::Entries { next_cursor, .. }) => {
                if cursor.is_some() && cursor == next_cursor {
                    return Err(invalid("live folder cursor did not advance"));
                }
                Ok((0, true))
            }
            (FolderReadOperation::Stat { item }, Self::Stat { entry }) if item == &entry.handle => {
                Ok((0, true))
            }
            (FolderReadOperation::OpenCopy { item }, Self::CopyOpened { descriptor })
                if item == &descriptor.item =>
            {
                Ok((0, true))
            }
            (FolderReadOperation::FinishCopy { token }, Self::CopyComplete { completion })
                if token == &completion.token =>
            {
                Ok((0, true))
            }
            (FolderReadOperation::CloseCopy { token }, Self::CopyClosed { token: closed })
                if token == closed =>
            {
                Ok((0, true))
            }
            (
                FolderReadOperation::ReadRange {
                    offset: start,
                    length,
                    ..
                }
                | FolderReadOperation::ReadCopy {
                    offset: start,
                    length,
                    ..
                },
                Self::Chunk { offset, bytes, eof },
            ) => {
                let next = already_sent
                    .checked_add(bytes.len() as u64)
                    .ok_or_else(|| invalid("live folder progress overflow"))?;
                if start.checked_add(already_sent) != Some(*offset) || next > u64::from(*length) {
                    return Err(invalid("live folder chunk does not match admitted range"));
                }
                Ok((next, *eof || next == u64::from(*length)))
            }
            _ => Err(invalid(
                "live folder output does not match admitted operation",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderReadAdmission {
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderOutputSettlement {
    Pending,
    Written,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderFilesystemWorkers {
    NotObserved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderReadOutputRecord {
    pub sequence: u64,
    pub settlement: FolderOutputSettlement,
    /// Fixed Provider code only. Never filesystem errors, names, URIs or output bytes.
    pub error: Option<String>,
}

impl FolderReadOutputRecord {
    pub fn validate(&self) -> Result<()> {
        let fixed_error = matches!(
            self.error.as_deref(),
            Some(
                "unavailable"
                    | "permission_lost"
                    | "changed"
                    | "unsupported"
                    | "io"
                    | "cancelled"
                    | "transport"
            )
        );
        if self.sequence == 0
            || match self.settlement {
                FolderOutputSettlement::Failed => !fixed_error,
                _ => self.error.is_some(),
            }
        {
            return Err(invalid("invalid live folder output receipt"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderReadTicket {
    pub id: String,
    pub export_id: String,
    pub export_revision: u64,
    pub session_id: String,
    pub request_id: u64,
    pub operation: FolderReadOperation,
    pub admission: FolderReadAdmission,
    pub next_sequence: u64,
    /// Final typed result committed, not delivery or remote receipt.
    pub completed: bool,
    pub outputs: Vec<FolderReadOutputRecord>,
    pub provider_outputs_settled: bool,
    pub filesystem_workers: FolderFilesystemWorkers,
}

impl FolderReadTicket {
    pub fn validate(&self) -> Result<()> {
        for id in [&self.id, &self.export_id, &self.session_id] {
            validate_id(id)?;
        }
        self.operation.validate()?;
        if self.export_revision == 0
            || self.request_id == 0
            || self.outputs.len() > MAX_OUTPUTS
            || self.next_sequence != self.outputs.len() as u64 + 1
            || self.completed
                && (self.admission != FolderReadAdmission::Closed || self.outputs.is_empty())
        {
            return Err(invalid("invalid live folder ticket"));
        }
        for (index, record) in self.outputs.iter().enumerate() {
            record.validate()?;
            if record.sequence != index as u64 + 1 {
                return Err(invalid("invalid live folder output sequence"));
            }
        }
        if self.provider_outputs_settled
            != self
                .outputs
                .iter()
                .all(|record| record.settlement != FolderOutputSettlement::Pending)
        {
            return Err(invalid("invalid live folder settlement state"));
        }
        Ok(())
    }
}

/// Persist the immutable request identity before dispatch. Repeated identity is not new IO.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginFolderReadRequest {
    pub export_id: String,
    pub export_revision: u64,
    pub session_id: String,
    pub request_id: u64,
    #[serde(rename = "read_operation")]
    pub operation: FolderReadOperation,
}
impl BeginFolderReadRequest {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.export_id)?;
        validate_id(&self.session_id)?;
        if self.export_revision == 0 || self.request_id == 0 {
            return Err(invalid("invalid live folder request identity"));
        }
        self.operation.validate()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderReadOutputRequest {
    pub ticket: String,
    pub sequence: u64,
    pub result: FolderReadResult,
}
impl FolderReadOutputRequest {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.ticket)?;
        if self.sequence == 0 || self.sequence > MAX_OUTPUTS as u64 {
            return Err(invalid("invalid live folder output sequence"));
        }
        self.result.validate()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderReadTicketRequest {
    pub ticket: String,
}
impl FolderReadTicketRequest {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.ticket)
    }
}

/// Retirement acknowledges only terminal settled reads in the original session.
/// Unused holes in the retired prefix cannot subsequently become IO admissions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireFolderReadsRequest {
    pub export_id: String,
    pub export_revision: u64,
    pub session_id: String,
    pub through_request: u64,
}
impl RetireFolderReadsRequest {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.export_id)?;
        validate_id(&self.session_id)?;
        if self.export_revision == 0 || self.through_request == 0 {
            return Err(invalid("invalid live folder retirement prefix"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderReadsRetired {
    pub export_id: String,
    pub export_revision: u64,
    pub session_id: String,
    pub through_request: u64,
}
impl FolderReadsRetired {
    pub fn validate(&self) -> Result<()> {
        RetireFolderReadsRequest {
            export_id: self.export_id.clone(),
            export_revision: self.export_revision,
            session_id: self.session_id.clone(),
            through_request: self.through_request,
        }
        .validate()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderResultFrame {
    pub version: u16,
    pub request_id: u64,
    pub sequence: u64,
    pub result: FolderReadResult,
}

impl FolderResultFrame {
    pub fn validate(&self) -> Result<()> {
        if self.version != 1
            || self.request_id == 0
            || self.sequence == 0
            || self.sequence > MAX_OUTPUTS as u64
        {
            return Err(invalid("invalid live folder frame identity"));
        }
        self.result.validate()
    }
}

/// One frame is one bounded SessionPayload, committed under the original Provider owner.
/// The receiver still correlates request/sequence and validates results against its operation.
pub fn encode_result_frame(
    ticket: &FolderReadTicket,
    sequence: u64,
    result: &FolderReadResult,
) -> Result<Vec<u8>> {
    ticket.validate()?;
    if ticket.admission != FolderReadAdmission::Open
        || ticket.completed
        || sequence != ticket.next_sequence
    {
        return Err(invalid("live folder ticket is not open for this output"));
    }
    let frame = FolderResultFrame {
        version: 1,
        request_id: ticket.request_id,
        sequence,
        result: result.clone(),
    };
    frame.validate()?;
    let mut output = Vec::new();
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&[0; 4]);
    match &frame.result {
        FolderReadResult::Chunk { offset, bytes, eof } => {
            // Fixed binary body: tag, version, request, sequence, offset, EOF, length, raw bytes.
            // This avoids numeric-byte JSON inside the unchanged outer session JSON transport.
            output.push(1);
            output.extend_from_slice(&frame.version.to_be_bytes());
            output.extend_from_slice(&frame.request_id.to_be_bytes());
            output.extend_from_slice(&frame.sequence.to_be_bytes());
            output.extend_from_slice(&offset.to_be_bytes());
            output.push(u8::from(*eof));
            output.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            output.extend_from_slice(bytes);
        }
        _ => {
            output.push(0);
            let metadata = serde_json::to_vec(&frame)
                .map_err(|_| invalid("cannot encode live folder metadata"))?;
            output.extend_from_slice(&metadata);
        }
    }
    if output.len() > MAX_FRAME_BYTES {
        return Err(invalid("live folder output exceeds frame bound"));
    }
    let length = (output.len() - 8) as u32;
    output[4..8].copy_from_slice(&length.to_be_bytes());
    Ok(output)
}

pub fn decode_result_frame(bytes: &[u8]) -> Result<FolderResultFrame> {
    if bytes.len() < 9 || bytes.len() > MAX_FRAME_BYTES || &bytes[..4] != MAGIC {
        return Err(invalid("invalid live folder frame"));
    }
    let length = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    if length != bytes.len() - 8 {
        return Err(invalid("invalid live folder frame length"));
    }
    let frame: FolderResultFrame = match bytes[8] {
        0 => {
            let frame: FolderResultFrame = serde_json::from_slice(&bytes[9..])
                .map_err(|_| invalid("invalid live folder metadata JSON"))?;
            if matches!(&frame.result, FolderReadResult::Chunk { .. }) {
                return Err(invalid("live folder chunks require binary framing"));
            }
            frame
        }
        1 => {
            if bytes.len() < 40 || bytes[35] > 1 {
                return Err(invalid("invalid live folder binary header"));
            }
            let count = u32::from_be_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]) as usize;
            if count > MAX_CHUNK_BYTES || count != bytes.len() - 40 {
                return Err(invalid("invalid live folder binary length"));
            }
            FolderResultFrame {
                version: u16::from_be_bytes([bytes[9], bytes[10]]),
                request_id: u64::from_be_bytes([
                    bytes[11], bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17],
                    bytes[18],
                ]),
                sequence: u64::from_be_bytes([
                    bytes[19], bytes[20], bytes[21], bytes[22], bytes[23], bytes[24], bytes[25],
                    bytes[26],
                ]),
                result: FolderReadResult::Chunk {
                    offset: u64::from_be_bytes([
                        bytes[27], bytes[28], bytes[29], bytes[30], bytes[31], bytes[32],
                        bytes[33], bytes[34],
                    ]),
                    eof: bytes[35] == 1,
                    bytes: bytes[40..].to_vec(),
                },
            }
        }
        _ => return Err(invalid("unsupported live folder frame encoding")),
    };
    frame.validate()?;
    Ok(frame)
}

/// Streaming decoder for ordinary session splits. Invalid input permanently poisons this decoder.
/// At most one partial frame is retained; each call accepts at most MAX_FRAME_BYTES input bytes.
/// Coalesced frames may belong to different requests; their count is bounded by those bytes.
#[derive(Default)]
pub struct FolderFrameDecoder {
    buffer: Vec<u8>,
    failed: bool,
    ended: bool,
}

impl FolderFrameDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<FolderResultFrame>> {
        if self.failed || self.ended {
            return Err(invalid("live folder decoder is closed"));
        }
        let result = self.push_inner(bytes);
        if result.is_err() {
            self.failed = true;
            self.buffer.clear();
        }
        result
    }

    fn push_inner(&mut self, mut bytes: &[u8]) -> Result<Vec<FolderResultFrame>> {
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(invalid("live folder input exceeds frame bound"));
        }
        let mut frames = Vec::new();
        while !bytes.is_empty() {
            let target = if self.buffer.len() < 8 {
                8
            } else {
                if &self.buffer[..4] != MAGIC {
                    return Err(invalid("invalid live folder frame magic"));
                }
                let length = u32::from_be_bytes([
                    self.buffer[4],
                    self.buffer[5],
                    self.buffer[6],
                    self.buffer[7],
                ]) as usize;
                if length == 0 || length > MAX_FRAME_BYTES - 8 {
                    return Err(invalid("invalid live folder frame length"));
                }
                length + 8
            };
            let count = (target - self.buffer.len()).min(bytes.len());
            self.buffer.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if self.buffer.len() == target && target > 8 {
                frames.push(decode_result_frame(&self.buffer)?);
                self.buffer.clear();
            }
        }
        Ok(frames)
    }

    pub fn finish(&mut self) -> Result<()> {
        self.ended = true;
        if self.failed || !self.buffer.is_empty() {
            self.failed = true;
            self.buffer.clear();
            Err(invalid("incomplete live folder stream"))
        } else {
            Ok(())
        }
    }
}

fn invalid(message: &'static str) -> Error {
    Error::Protocol(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(operation: FolderReadOperation) -> FolderReadTicket {
        FolderReadTicket {
            id: "ticket-1".into(),
            export_id: "export-1".into(),
            export_revision: 1,
            session_id: "session-1".into(),
            request_id: 7,
            operation,
            admission: FolderReadAdmission::Open,
            next_sequence: 1,
            completed: false,
            outputs: vec![],
            provider_outputs_settled: true,
            filesystem_workers: FolderFilesystemWorkers::NotObserved,
        }
    }

    fn entry() -> FolderEntry {
        FolderEntry {
            handle: "item-1".into(),
            name: "Photo.jpg".into(),
            directory: false,
            size: Some(4),
        }
    }

    #[test]
    fn operation_and_entry_bounds_preserve_opaque_handles() {
        for bad in [
            "",
            "../child",
            "file:///private",
            "content:tree",
            "a/b",
            "a\\b",
            "a b",
            "é",
        ] {
            assert!(
                FolderReadOperation::Stat { item: bad.into() }
                    .validate()
                    .is_err()
            );
        }
        assert!(valid_id(&"a".repeat(MAX_ID_BYTES)));
        assert!(!valid_id(&"a".repeat(MAX_ID_BYTES + 1)));
        for (offset, length) in [(0, 0), (0, MAX_READ_BYTES + 1), (u64::MAX, 1)] {
            assert!(
                FolderReadOperation::ReadRange {
                    item: "item".into(),
                    offset,
                    length
                }
                .validate()
                .is_err()
            );
            assert!(
                FolderReadOperation::ReadCopy {
                    token: "copy-1".into(),
                    offset,
                    length
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            FolderReadOperation::ReadRange {
                item: "item".into(),
                offset: 4,
                length: MAX_READ_BYTES
            }
            .validate()
            .is_ok()
        );
        let mut display = entry();
        display.name = "../display only".into();
        display.validate().unwrap(); // The label never becomes an item handle or path.
        display.name = "line\nbreak".into();
        assert!(display.validate().is_err());
        let retirement = RetireFolderReadsRequest {
            export_id: "export-1".into(),
            export_revision: 2,
            session_id: "session-1".into(),
            through_request: 4,
        };
        retirement.validate().unwrap();
        let mut wrong = retirement.clone();
        wrong.export_revision = 0;
        assert!(wrong.validate().is_err());
        let mut wrong = retirement;
        wrong.export_id = "../another".into();
        assert!(wrong.validate().is_err());
        display.name = "é".repeat(128);
        assert!(display.validate().is_err());
    }

    #[test]
    fn results_match_original_range_and_distinguish_short_reads_eof_and_failure() {
        let operation = FolderReadOperation::ReadRange {
            item: "item".into(),
            offset: 10,
            length: 4,
        };
        let short = FolderReadResult::Chunk {
            offset: 10,
            bytes: vec![1, 2],
            eof: false,
        };
        assert_eq!(short.validate_for(&operation, 0).unwrap(), (2, false));
        assert!(short.validate_for(&operation, 2).is_err());
        let final_chunk = FolderReadResult::Chunk {
            offset: 12,
            bytes: vec![3, 4],
            eof: false,
        };
        assert_eq!(final_chunk.validate_for(&operation, 2).unwrap(), (4, true));
        assert!(
            FolderReadResult::Chunk {
                offset: 12,
                bytes: vec![0; 3],
                eof: false
            }
            .validate_for(&operation, 2)
            .is_err()
        );
        assert_eq!(
            FolderReadResult::Chunk {
                offset: 12,
                bytes: vec![],
                eof: true
            }
            .validate_for(&operation, 2)
            .unwrap(),
            (2, true)
        );
        assert!(
            FolderReadResult::Chunk {
                offset: 12,
                bytes: vec![],
                eof: false
            }
            .validate_for(&operation, 2)
            .is_err()
        );
        assert_eq!(
            FolderReadResult::Failed {
                code: FolderReadFailure::PermissionLost
            }
            .validate_for(&operation, 2)
            .unwrap(),
            (2, true)
        );
        assert!(
            FolderReadResult::Stat { entry: entry() }
                .validate_for(&operation, 0)
                .is_err()
        );
        assert!(
            FolderReadResult::Stat { entry: entry() }
                .validate_for(
                    &FolderReadOperation::Stat {
                        item: "another".into()
                    },
                    0
                )
                .is_err()
        );
        let list = FolderReadOperation::List {
            directory: "root".into(),
            cursor: Some("page1".into()),
        };
        assert!(
            FolderReadResult::Entries {
                entries: vec![entry(), entry()],
                next_cursor: None
            }
            .validate_for(&list, 0)
            .is_err()
        );
        assert!(
            FolderReadResult::Entries {
                entries: vec![],
                next_cursor: Some("page1".into())
            }
            .validate_for(&list, 0)
            .is_err()
        );
        assert_eq!(
            FolderReadResult::Entries {
                entries: vec![],
                next_cursor: None
            }
            .validate_for(&list, 0)
            .unwrap(),
            (0, true)
        );
        let completion = crate::live_folder_request::CopyComplete {
            token: "copy-1".into(),
            version: "version-1".into(),
            size: 4,
            sha256: "ab".repeat(32),
            eof: true,
        };
        let finish = FolderReadOperation::FinishCopy {
            token: "copy-1".into(),
        };
        assert_eq!(
            FolderReadResult::CopyComplete {
                completion: completion.clone()
            }
            .validate_for(&finish, 0)
            .unwrap(),
            (0, true)
        );
        assert!(
            FolderReadResult::CopyComplete {
                completion: completion.clone()
            }
            .validate_for(
                &FolderReadOperation::FinishCopy {
                    token: "another-copy".into()
                },
                0
            )
            .is_err()
        );
        let mut no_eof = completion;
        no_eof.eof = false;
        assert!(
            FolderReadResult::CopyComplete { completion: no_eof }
                .validate_for(&finish, 0)
                .is_err()
        );
        assert!(
            FolderReadResult::CopyClosed {
                token: "copy-1".into()
            }
            .validate_for(
                &FolderReadOperation::CloseCopy {
                    token: "another-copy".into()
                },
                0
            )
            .is_err()
        );
    }

    #[test]
    fn frame_codec_handles_every_split_and_coalesced_results_without_exposing_paths() {
        let cases = [
            (
                FolderReadOperation::Stat {
                    item: "item-1".into(),
                },
                FolderReadResult::Stat { entry: entry() },
            ),
            (
                FolderReadOperation::ReadRange {
                    item: "item-1".into(),
                    offset: 5,
                    length: 4,
                },
                FolderReadResult::Chunk {
                    offset: 5,
                    bytes: vec![0, 127, 128, 255],
                    eof: true,
                },
            ),
            (
                FolderReadOperation::OpenCopy {
                    item: "item-1".into(),
                },
                FolderReadResult::CopyOpened {
                    descriptor: crate::live_folder_request::CopyDescriptor {
                        token: "copy-1".into(),
                        item: "item-1".into(),
                        version: "version-1".into(),
                        size: 4,
                    },
                },
            ),
            (
                FolderReadOperation::FinishCopy {
                    token: "copy-1".into(),
                },
                FolderReadResult::CopyComplete {
                    completion: crate::live_folder_request::CopyComplete {
                        token: "copy-1".into(),
                        version: "version-1".into(),
                        size: 4,
                        sha256: "ab".repeat(32),
                        eof: true,
                    },
                },
            ),
            (
                FolderReadOperation::CloseCopy {
                    token: "copy-1".into(),
                },
                FolderReadResult::CopyClosed {
                    token: "copy-1".into(),
                },
            ),
        ];
        for (operation, result) in cases {
            let owned = ticket(operation);
            let bytes = encode_result_frame(&owned, 1, &result).unwrap();
            let expected = decode_result_frame(&bytes).unwrap();
            assert_eq!(expected.request_id, 7);
            assert_eq!(expected.result, result);
            for split in 0..=bytes.len() {
                let mut decoder = FolderFrameDecoder::default();
                let mut frames = decoder.push(&bytes[..split]).unwrap();
                frames.extend(decoder.push(&bytes[split..]).unwrap());
                decoder.finish().unwrap();
                assert_eq!(frames, vec![expected.clone()], "split {split}");
                assert!(decoder.push(&bytes).is_err());
            }
            let mut decoder = FolderFrameDecoder::default();
            assert_eq!(
                decoder.push(&[bytes.clone(), bytes].concat()).unwrap(),
                vec![expected.clone(), expected]
            );
            decoder.finish().unwrap();
        }
        // The per-ticket output budget must not reject coalesced results for distinct requests.
        let mut coalesced = Vec::new();
        let mut expected = Vec::new();
        for request_id in 1..=34 {
            let mut owned = ticket(FolderReadOperation::Stat {
                item: "item-1".into(),
            });
            owned.id = format!("ticket-{request_id}");
            owned.request_id = request_id;
            let bytes =
                encode_result_frame(&owned, 1, &FolderReadResult::Stat { entry: entry() }).unwrap();
            expected.push(decode_result_frame(&bytes).unwrap());
            coalesced.extend_from_slice(&bytes);
        }
        assert!(coalesced.len() <= MAX_FRAME_BYTES);
        let mut decoder = FolderFrameDecoder::default();
        assert_eq!(decoder.push(&coalesced).unwrap(), expected);
        decoder.finish().unwrap();
    }

    #[test]
    fn frame_bounds_reject_unknown_fields_truncation_and_poisoned_continuations() {
        let owned = ticket(FolderReadOperation::ReadRange {
            item: "item".into(),
            offset: 0,
            length: MAX_READ_BYTES,
        });
        let result = FolderReadResult::Chunk {
            offset: 0,
            bytes: vec![255; MAX_CHUNK_BYTES],
            eof: false,
        };
        let frame = encode_result_frame(&owned, 1, &result).unwrap();
        assert!(frame.len() <= MAX_FRAME_BYTES);
        assert_eq!(decode_result_frame(&frame).unwrap().result, result);
        assert_eq!(frame.len(), MAX_CHUNK_BYTES + 40);
        for index in [8usize, 9, 35, 36] {
            let mut invalid = frame.clone();
            invalid[index] = 2; // Unknown encoding/version, invalid EOF, or mismatched length.
            assert!(decode_result_frame(&invalid).is_err());
        }
        let json_chunk = serde_json::to_vec(&decode_result_frame(&frame).unwrap()).unwrap();
        let forbidden_json_chunk = [
            MAGIC.as_slice(),
            &((json_chunk.len() + 1) as u32).to_be_bytes(),
            &[0],
            &json_chunk,
        ]
        .concat();
        assert!(decode_result_frame(&forbidden_json_chunk).is_err());
        for (label, bytes) in [
            ("zero", vec![0; MAX_CHUNK_BYTES]),
            ("all255", vec![255; MAX_CHUNK_BYTES]),
            (
                "representative",
                (0..MAX_CHUNK_BYTES)
                    .map(|index| (index % 251) as u8)
                    .collect(),
            ),
        ] {
            let result = FolderReadResult::Chunk {
                offset: 0,
                bytes,
                eof: false,
            };
            let binary = encode_result_frame(&owned, 1, &result).unwrap();
            let previous_json = serde_json::to_vec(&FolderResultFrame {
                version: 1,
                request_id: 7,
                sequence: 1,
                result,
            })
            .unwrap();
            let previous = [
                MAGIC.as_slice(),
                &(previous_json.len() as u32).to_be_bytes(),
                &previous_json,
            ]
            .concat();
            let outer = |payload: &[u8]| {
                serde_json::to_vec(&serde_json::json!({
                "frame": "session_payload", "app_id": "live-folder-test", "session_id": "session-1",
                "payload": payload, "datagram": false,
            })).unwrap().len()
            };
            assert_eq!(binary.len(), MAX_CHUNK_BYTES + 40);
            assert!(binary.len() < previous.len());
            assert!(outer(&binary) < outer(&previous));
            let expected = match label {
                "zero" => (16_492, 16_580, 49_642),
                "all255" => (32_876, 32_964, 98_795),
                _ => (29_246, 29_334, 87_904),
            };
            assert_eq!((previous.len(), outer(&binary), outer(&previous)), expected);
            println!(
                "live-folder-size {label}: raw={} binary={} previous_inner_json={} outer_binary={} outer_previous_json={}",
                MAX_CHUNK_BYTES,
                binary.len(),
                previous.len(),
                outer(&binary),
                outer(&previous)
            );
        }
        assert!(
            encode_result_frame(
                &owned,
                1,
                &FolderReadResult::Chunk {
                    offset: 0,
                    bytes: vec![255; MAX_CHUNK_BYTES + 1],
                    eof: false
                }
            )
            .is_err()
        );
        let entries = (0..MAX_ENTRIES)
            .map(|index| FolderEntry {
                handle: format!("item-{index}"),
                name: "\"".repeat(255),
                directory: false,
                size: Some(u64::MAX),
            })
            .collect();
        let list = ticket(FolderReadOperation::List {
            directory: "root".into(),
            cursor: None,
        });
        assert!(
            encode_result_frame(
                &list,
                1,
                &FolderReadResult::Entries {
                    entries,
                    next_cursor: Some("a".repeat(MAX_ID_BYTES))
                }
            )
            .unwrap()
            .len()
                <= MAX_FRAME_BYTES
        );
        let mut raw = serde_json::to_value(FolderResultFrame {
            version: 1,
            request_id: 7,
            sequence: 1,
            result: FolderReadResult::Stat { entry: entry() },
        })
        .unwrap();
        raw["private_path"] = serde_json::json!("not accepted");
        let json = serde_json::to_vec(&raw).unwrap();
        let malformed = [
            MAGIC.as_slice(),
            &((json.len() + 1) as u32).to_be_bytes(),
            &[0],
            &json,
        ]
        .concat();
        assert!(decode_result_frame(&malformed).is_err());
        let mut decoder = FolderFrameDecoder::default();
        assert!(decoder.push(&malformed).is_err());
        assert!(decoder.push(&frame).is_err());
        let mut incomplete = FolderFrameDecoder::default();
        incomplete.push(&frame[..frame.len() - 1]).unwrap();
        assert!(incomplete.finish().is_err());
        let oversized = [
            MAGIC.as_slice(),
            &(MAX_FRAME_BYTES as u32).to_be_bytes(),
            &[0],
        ]
        .concat();
        assert!(FolderFrameDecoder::default().push(&oversized).is_err());
        assert!(
            serde_json::from_str::<FolderReadOperation>(
                r#"{"kind":"stat","item":"item","path":"/tmp"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn status_distinguishes_committed_completion_from_settlement_and_worker_join() {
        let mut owned = ticket(FolderReadOperation::Stat {
            item: "item-1".into(),
        });
        owned.validate().unwrap();
        owned.outputs.push(FolderReadOutputRecord {
            sequence: 1,
            settlement: FolderOutputSettlement::Pending,
            error: None,
        });
        owned.next_sequence = 2;
        owned.completed = true;
        owned.admission = FolderReadAdmission::Closed;
        owned.provider_outputs_settled = false;
        owned.validate().unwrap();
        assert!(
            encode_result_frame(&owned, 2, &FolderReadResult::Stat { entry: entry() }).is_err()
        );
        owned.provider_outputs_settled = true;
        assert!(owned.validate().is_err());
        owned.outputs[0].settlement = FolderOutputSettlement::Failed;
        owned.outputs[0].error = Some("transport".into());
        owned.validate().unwrap();
        owned.outputs[0].error = Some("private filesystem text".into());
        assert!(owned.validate().is_err());
        owned.outputs[0].error = Some("transport".into());
        owned.outputs[0].sequence = 2;
        assert!(owned.validate().is_err());
        let mut raw = serde_json::to_value(ticket(FolderReadOperation::Stat {
            item: "item".into(),
        }))
        .unwrap();
        raw["filesystem_workers"] = serde_json::json!("joined");
        assert!(serde_json::from_value::<FolderReadTicket>(raw).is_err());
        let mut final_slot = ticket(FolderReadOperation::ReadRange {
            item: "item".into(),
            offset: 0,
            length: MAX_READ_BYTES,
        });
        final_slot.outputs = (1..MAX_OUTPUTS as u64)
            .map(|sequence| FolderReadOutputRecord {
                sequence,
                settlement: FolderOutputSettlement::Written,
                error: None,
            })
            .collect();
        final_slot.next_sequence = MAX_OUTPUTS as u64;
        let failed = FolderReadResult::Failed {
            code: FolderReadFailure::Io,
        };
        let frame = encode_result_frame(&final_slot, MAX_OUTPUTS as u64, &failed).unwrap();
        assert_eq!(decode_result_frame(&frame).unwrap().result, failed);
        assert!(encode_result_frame(&final_slot, MAX_OUTPUTS as u64 + 1, &failed).is_err());
    }
}
