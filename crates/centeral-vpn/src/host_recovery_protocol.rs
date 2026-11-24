//! One-request recovery protocol for the fixed installed recovery-only helper role.
#![forbid(unsafe_code)]
use crate::helper_protocol::{FailureCode, LeaseId};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ARGUMENT: &str = "--recover-exit-stdio-v1";
const MAGIC: [u8; 6] = *b"CVHR\x01\x00";
const MAX_FRAME: usize = 16_384;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryRequest {
    pub request_id: [u8; 16],
    pub open_nonce: [u8; 16],
    pub expected_lease: Option<LeaseId>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryReceipt {
    pub request_id: [u8; 16],
    pub recorded_open_nonce: Option<[u8; 16]>,
    pub lease_id: LeaseId,
    pub invoking_uid: u32,
    pub original_owner_pid: u32,
    pub original_owner_start_ticks: u64,
    pub original_owner_boot_id: String,
    pub namespace_device: u64,
    pub namespace_inode: u64,
    pub cleanup: KernelRecoveryOutcome,
    pub root_journal_closed: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelRecoveryOutcome {
    pub original_owner_generation_gone_observed: bool,
    pub owned_firewall_removed: bool,
    pub original_link_and_route_absent: bool,
    pub journal_finalized: bool,
}
impl KernelRecoveryOutcome {
    pub fn complete(&self) -> bool {
        self.original_owner_generation_gone_observed
            && self.owned_firewall_removed
            && self.original_link_and_route_absent
            && self.journal_finalized
    }
}
impl RecoveryReceipt {
    pub fn validates(&self, request: &RecoveryRequest, uid: u32) -> bool {
        self.request_id == request.request_id
            && self.invoking_uid == uid
            && uid != 0
            && self.original_owner_pid != 0
            && self.original_owner_start_ticks != 0
            && !self.original_owner_boot_id.is_empty()
            && self.original_owner_boot_id.len() <= 64
            && self.namespace_inode != 0
            && self.cleanup.complete()
            && self.root_journal_closed
            && request
                .expected_lease
                .is_none_or(|expected| expected == self.lease_id)
            && match self.recorded_open_nonce {
                Some(actual) => actual == request.open_nonce,
                None => request.expected_lease == Some(self.lease_id),
            }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RecoveryReply {
    Closed(RecoveryReceipt),
    Failed {
        request_id: [u8; 16],
        code: FailureCode,
    },
}
pub async fn write<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut frame = Vec::with_capacity(8 + bytes.len());
    frame.extend_from_slice(&MAGIC);
    frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    frame.extend_from_slice(&bytes);
    // This future belongs to the retained recovery worker, never a cancellable UI wait.
    stream.write_all(&frame).await
}
pub async fn read<T: serde::de::DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
) -> std::io::Result<T> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header).await?;
    let count = u16::from_be_bytes([header[6], header[7]]) as usize;
    if header[..6] != MAGIC || count == 0 || count > MAX_FRAME {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; count];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(std::io::Error::other)
}

#[cfg(test)]
#[path = "host_recovery_protocol_tests.rs"]
mod tests;
