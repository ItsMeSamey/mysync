//! Bounded requester on one already-open, authenticated live-folder session.
//! No endpoint discovery, implicit retry, local path, or detached worker lives here.
//! A failed/cancelled request poisons this owner; Stop retains the original session.

use crate::app_unregister::AppRegistrationBinding;
use crate::live_folder::{self as wire, FolderFrameDecoder, FolderReadOperation, FolderReadResult};
use crate::protocol::{
    Event, EventRecord, SessionPeerRecord, SessionRecord, SessionStatus, SessionTransport,
};
use crate::{Client, Endpoint, Error, Result};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

const MAGIC: &[u8; 4] = b"CLQ1";
pub const MAX_REQUEST_BYTES: usize = 4096;

fn invalid(message: &'static str) -> Error {
    Error::Protocol(message.into())
}
fn digest_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyDescriptor {
    pub token: String,
    pub item: String,
    pub version: String,
    pub size: u64,
}
impl CopyDescriptor {
    pub fn validate(&self) -> Result<()> {
        wire::validate_id(&self.token)?;
        wire::validate_id(&self.item)?;
        wire::validate_id(&self.version)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyComplete {
    pub token: String,
    pub version: String,
    pub size: u64,
    pub sha256: String,
    pub eof: bool,
}
impl CopyComplete {
    pub fn validate(&self) -> Result<()> {
        wire::validate_id(&self.token)?;
        wire::validate_id(&self.version)?;
        if !self.eof || !digest_valid(&self.sha256) {
            return Err(invalid("invalid live folder digest or EOF proof"));
        }
        Ok(())
    }
    pub fn matches(&self, descriptor: &CopyDescriptor) -> bool {
        self.validate().is_ok()
            && descriptor.validate().is_ok()
            && self.token == descriptor.token
            && self.version == descriptor.version
            && self.size == descriptor.size
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestOperation {
    Browse {
        operation: FolderReadOperation,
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
impl RequestOperation {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Browse { operation } => {
                if !matches!(
                    operation,
                    FolderReadOperation::List { .. }
                        | FolderReadOperation::Stat { .. }
                        | FolderReadOperation::ReadRange { .. }
                ) {
                    return Err(invalid("nested live folder copy operation"));
                }
                operation.validate()
            }
            Self::OpenCopy { item } => wire::validate_id(item),
            Self::ReadCopy {
                token,
                offset,
                length,
            } => {
                wire::validate_id(token)?;
                if *length == 0
                    || *length > wire::MAX_READ_BYTES
                    || offset.checked_add(u64::from(*length)).is_none()
                {
                    return Err(invalid("invalid live folder copy range"));
                }
                Ok(())
            }
            Self::FinishCopy { token } | Self::CloseCopy { token } => wire::validate_id(token),
        }
    }
    pub fn provider_operation(&self) -> Result<FolderReadOperation> {
        self.validate()?;
        Ok(match self {
            Self::Browse { operation } => operation.clone(),
            Self::OpenCopy { item } => FolderReadOperation::OpenCopy { item: item.clone() },
            Self::ReadCopy {
                token,
                offset,
                length,
            } => FolderReadOperation::ReadCopy {
                token: token.clone(),
                offset: *offset,
                length: *length,
            },
            Self::FinishCopy { token } => FolderReadOperation::FinishCopy {
                token: token.clone(),
            },
            Self::CloseCopy { token } => FolderReadOperation::CloseCopy {
                token: token.clone(),
            },
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRequest {
    pub version: u16,
    pub export_id: String,
    pub export_revision: u64,
    pub request_id: u64,
    /// Only outputs actually consumed by the original requester. Host retirement
    /// additionally requires its original worker join and output settlement.
    pub acknowledged_through: u64,
    pub operation: RequestOperation,
}
impl FolderRequest {
    pub fn validate(&self) -> Result<()> {
        wire::validate_id(&self.export_id)?;
        if self.version != 1
            || self.export_revision == 0
            || self.request_id == 0
            || self.acknowledged_through >= self.request_id
        {
            return Err(invalid("invalid live folder request identity"));
        }
        self.operation.validate()
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        FolderMessage::Request {
            request: self.clone(),
        }
        .encode()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderClose {
    pub version: u16,
    pub export_id: String,
    pub export_revision: u64,
    pub acknowledged_through: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FolderMessage {
    Request { request: FolderRequest },
    Close { close: FolderClose },
}
impl FolderMessage {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Request { request } => request.validate(),
            Self::Close { close } => {
                wire::validate_id(&close.export_id)?;
                if close.version != 1 || close.export_revision == 0 {
                    return Err(invalid("invalid live folder close identity"));
                }
                Ok(())
            }
        }
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let body = serde_json::to_vec(self)?;
        if body.len() > MAX_REQUEST_BYTES - 8 {
            return Err(invalid("live folder request exceeds bound"));
        }
        let mut bytes = Vec::with_capacity(8 + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }
}

/// Split/coalesced reliable-stream input; any malformed input poisons this decoder.
#[derive(Default)]
pub struct RequestDecoder {
    partial: Vec<u8>,
    failed: bool,
    ended: bool,
}
impl RequestDecoder {
    pub fn push(&mut self, mut bytes: &[u8]) -> Result<Vec<FolderMessage>> {
        if self.failed || self.ended {
            return Err(invalid("live folder request decoder closed"));
        }
        let result = (|| {
            if bytes.len() > wire::MAX_FRAME_BYTES {
                return Err(invalid("live folder request input exceeds bound"));
            }
            let mut decoded = Vec::new();
            while !bytes.is_empty() {
                let target = if self.partial.len() < 8 {
                    8
                } else {
                    if &self.partial[..4] != MAGIC {
                        return Err(invalid("invalid live folder request magic"));
                    }
                    let count = u32::from_be_bytes([
                        self.partial[4],
                        self.partial[5],
                        self.partial[6],
                        self.partial[7],
                    ]) as usize;
                    if count == 0 || count > MAX_REQUEST_BYTES - 8 {
                        return Err(invalid("invalid live folder request length"));
                    }
                    count + 8
                };
                let take = (target - self.partial.len()).min(bytes.len());
                self.partial.extend_from_slice(&bytes[..take]);
                bytes = &bytes[take..];
                if self.partial.len() == target && target > 8 {
                    let frame: FolderMessage = serde_json::from_slice(&self.partial[8..])
                        .map_err(|_| invalid("invalid live folder request JSON"))?;
                    frame.validate()?;
                    decoded.push(frame);
                    self.partial.clear();
                }
            }
            Ok(decoded)
        })();
        if result.is_err() {
            self.failed = true;
            self.partial.clear();
        }
        result
    }
    pub fn finish(&mut self) -> Result<()> {
        self.ended = true;
        if self.failed || !self.partial.is_empty() {
            return Err(invalid("truncated live folder request"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestContext {
    pub registration: AppRegistrationBinding,
    pub session: SessionRecord,
    pub peer: SessionPeerRecord,
    pub export_id: String,
    pub export_revision: u64,
}
impl RequestContext {
    pub fn validate(&self) -> Result<()> {
        self.registration.validate_for(&self.session.owner_app)?;
        wire::validate_id(&self.session.id)?;
        wire::validate_id(&self.export_id)?;
        if self.export_revision == 0
            || self.session.protocol != wire::PROTOCOL
            || self.session.transport != SessionTransport::ReliableStream
            || self.session.status != SessionStatus::Open
            || self.peer.session_id != self.session.id
            || !self.peer.initiated_by_local
        {
            return Err(invalid(
                "live folder requires the original open reliable session",
            ));
        }
        Ok(())
    }
}

/// Stop may run independently of a blocked requester/UI delivery path. Success
/// here means only the local Provider accepted Close, never worker/peer join.
#[derive(Clone)]
pub struct RequestStop {
    client: Arc<Client>,
    session_id: String,
    stopped: Arc<AtomicBool>,
}
impl RequestStop {
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub async fn close(&self) -> Result<()> {
        self.stopped.store(true, Ordering::Release);
        self.client.close_session(&self.session_id).await
    }
    pub fn stop_admission(&self) {
        self.stopped.store(true, Ordering::Release);
    }
}

pub struct FolderRequester {
    context: RequestContext,
    client: Arc<Client>,
    stop: RequestStop,
    event_sequence: u64,
    next_request: u64,
    completed: u64,
    acknowledged: u64,
    poisoned: bool,
    decoder: FolderFrameDecoder,
}
impl FolderRequester {
    /// Adopts the original session only after its exact Open event was observed.
    /// Earlier Requested/acceptance events belong to the caller's open operation,
    /// not this request window. Any later session change remains a hard failure.
    pub async fn adopt(
        endpoint: Endpoint,
        context: RequestContext,
        opened: EventRecord,
    ) -> Result<Self> {
        context.validate()?;
        let event_sequence = opened_sequence(&context.session, &opened)?;
        let client = Arc::new(Client::from_pinned_endpoint(
            context.session.owner_app.clone(),
            endpoint,
        )?);
        verify_context(&client, &context).await?;
        let stop = RequestStop {
            client: client.clone(),
            session_id: context.session.id.clone(),
            stopped: Arc::new(AtomicBool::new(false)),
        };
        Ok(Self {
            context,
            client,
            stop,
            event_sequence,
            next_request: 1,
            completed: 0,
            acknowledged: 0,
            poisoned: false,
            decoder: FolderFrameDecoder::default(),
        })
    }
    pub fn context(&self) -> &RequestContext {
        &self.context
    }
    pub fn stop_handle(&self) -> RequestStop {
        self.stop.clone()
    }
    pub fn acknowledge(&mut self, request: u64) -> Result<()> {
        if request != self.completed || request <= self.acknowledged || self.poisoned {
            return Err(invalid(
                "live folder acknowledgment does not match completed request",
            ));
        }
        self.acknowledged = request;
        Ok(())
    }
    /// Best-effort final consumption acknowledgment on the original session.
    /// A successful local write is not a remote retirement/join receipt.
    pub async fn acknowledge_and_close(&mut self) -> Result<()> {
        self.stop.stop_admission();
        let message = FolderMessage::Close {
            close: FolderClose {
                version: 1,
                export_id: self.context.export_id.clone(),
                export_revision: self.context.export_revision,
                acknowledged_through: self.acknowledged,
            },
        };
        let sent = self
            .client
            .session_write(&self.context.session.id, message.encode()?)
            .await;
        let closed = self.stop.close().await;
        sent.and(closed)
    }
    pub async fn request(
        &mut self,
        operation: RequestOperation,
        deadline: Duration,
    ) -> Result<(u64, Vec<FolderReadResult>)> {
        operation.validate()?;
        if self.poisoned || self.stop.is_stopped() || self.completed != self.acknowledged {
            return Err(invalid(
                "live folder requester is closed or has unacknowledged output",
            ));
        }
        let id = self.next_request;
        self.next_request = id
            .checked_add(1)
            .ok_or_else(|| invalid("live folder request identity exhausted"))?;
        // Set before the first await. Dropping this future cannot permit a new
        // identity or replay an uncertain write on the same owner.
        self.poisoned = true;
        let result = tokio::time::timeout(deadline, self.perform(id, operation))
            .await
            .map_err(|_| invalid("live folder request timed out"))?;
        match result {
            Ok(results) => {
                self.completed = id;
                self.poisoned = false;
                Ok((id, results))
            }
            Err(error) => Err(error),
        }
    }
    async fn perform(
        &mut self,
        id: u64,
        operation: RequestOperation,
    ) -> Result<Vec<FolderReadResult>> {
        verify_context(&self.client, &self.context).await?;
        if self.stop.is_stopped() {
            return Err(invalid("live folder requester stopped"));
        }
        let request = FolderRequest {
            version: 1,
            export_id: self.context.export_id.clone(),
            export_revision: self.context.export_revision,
            request_id: id,
            acknowledged_through: self.acknowledged,
            operation: operation.clone(),
        };
        self.client
            .session_write(&self.context.session.id, request.encode()?)
            .await?;
        let admitted = operation.provider_operation()?;
        let mut progress = 0;
        let mut sequence = 1;
        let mut output = Vec::new();
        let mut completed = false;
        loop {
            if self.stop.is_stopped() {
                return Err(invalid("live folder requester stopped"));
            }
            let events = self
                .client
                .wait_events(self.event_sequence, 64, Duration::from_secs(1))
                .await?;
            for record in events {
                if record.sequence <= self.event_sequence {
                    return Err(invalid("live folder event order changed"));
                }
                self.event_sequence = record.sequence;
                match record.event {
                    Event::SessionChanged(session) if session.id == self.context.session.id => {
                        if session != self.context.session {
                            return Err(invalid("live folder session changed"));
                        }
                    }
                    Event::SessionData {
                        session_id,
                        payload,
                    } if session_id == self.context.session.id => {
                        for frame in self.decoder.push(&payload)? {
                            if completed || output.len() >= wire::MAX_OUTPUTS {
                                return Err(invalid("live folder response correlation failed"));
                            }
                            let (next, done) =
                                correlate(&admitted, id, sequence, progress, &frame)?;
                            progress = next;
                            sequence += 1;
                            output.push(frame.result);
                            completed = done;
                        }
                    }
                    _ => {}
                }
            }
            if completed {
                std::mem::take(&mut self.decoder).finish()?;
                verify_context(&self.client, &self.context).await?;
                if self.stop.is_stopped() {
                    return Err(invalid("live folder requester stopped"));
                }
                return Ok(output);
            }
        }
    }
}

fn opened_sequence(expected: &SessionRecord, record: &EventRecord) -> Result<u64> {
    if record.sequence == 0
        || !matches!(&record.event, Event::SessionChanged(session) if session == expected && session.status == SessionStatus::Open)
    {
        return Err(invalid(
            "live folder requires its exact observed Open event",
        ));
    }
    Ok(record.sequence)
}

fn correlate(
    operation: &FolderReadOperation,
    request_id: u64,
    sequence: u64,
    progress: u64,
    frame: &wire::FolderResultFrame,
) -> Result<(u64, bool)> {
    frame.validate()?;
    if frame.request_id != request_id || frame.sequence != sequence {
        return Err(invalid("live folder response correlation failed"));
    }
    frame.result.validate_for(operation, progress)
}

async fn verify_context(client: &Client, context: &RequestContext) -> Result<()> {
    if client.app_registration_binding().await?.as_ref() != Some(&context.registration)
        || client.session_peer(&context.session.id).await? != context.peer
    {
        return Err(invalid(
            "live folder original account, Provider, registration or peer changed",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> FolderRequest {
        FolderRequest {
            version: 1,
            export_id: "export1".into(),
            export_revision: 7,
            request_id: 2,
            acknowledged_through: 1,
            operation: RequestOperation::Browse {
                operation: FolderReadOperation::List {
                    directory: "root".into(),
                    cursor: None,
                },
            },
        }
    }
    #[test]
    fn request_codec_preserves_epoch_and_every_split() {
        let frame = request().encode().unwrap();
        for split in 0..=frame.len() {
            let mut decoder = RequestDecoder::default();
            let mut result = decoder.push(&frame[..split]).unwrap();
            result.extend(decoder.push(&frame[split..]).unwrap());
            assert_eq!(result, vec![FolderMessage::Request { request: request() }]);
            decoder.finish().unwrap();
        }
        let mut two = frame.clone();
        two.extend_from_slice(&frame);
        assert_eq!(
            RequestDecoder::default().push(&two).unwrap(),
            vec![FolderMessage::Request { request: request() }; 2]
        );
    }
    #[test]
    fn invalid_ack_unknown_fields_and_truncation_poison() {
        let mut invalid_request = request();
        invalid_request.acknowledged_through = invalid_request.request_id;
        assert!(invalid_request.encode().is_err());
        let mut bytes = request().encode().unwrap();
        bytes[0] = b'X';
        let mut decoder = RequestDecoder::default();
        assert!(decoder.push(&bytes).is_err());
        assert!(decoder.push(&request().encode().unwrap()).is_err());
        let mut decoder = RequestDecoder::default();
        decoder.push(&request().encode().unwrap()[..9]).unwrap();
        assert!(decoder.finish().is_err());
        let mut value = serde_json::to_value(request()).unwrap();
        value["path"] = "/tmp/remote".into();
        assert!(serde_json::from_value::<FolderRequest>(value).is_err());
    }
    #[test]
    fn copy_completion_requires_original_token_version_size_and_digest_shape() {
        let descriptor = CopyDescriptor {
            token: "copy1".into(),
            item: "item1".into(),
            version: "v1".into(),
            size: 3,
        };
        let mut completion = CopyComplete {
            token: "copy1".into(),
            version: "v1".into(),
            size: 3,
            sha256: "0".repeat(64),
            eof: true,
        };
        assert!(completion.matches(&descriptor));
        completion.version = "v2".into();
        assert!(!completion.matches(&descriptor));
        completion.version = "v1".into();
        completion.size = 4;
        assert!(!completion.matches(&descriptor));
        completion.size = 3;
        completion.sha256 = "F".repeat(64);
        assert!(!completion.matches(&descriptor));
    }
    #[test]
    fn response_correlation_rejects_stale_request_sequence_and_noncontiguous_range() {
        let operation = FolderReadOperation::ReadRange {
            item: "item1".into(),
            offset: 5,
            length: 3,
        };
        let mut frame = wire::FolderResultFrame {
            version: 1,
            request_id: 2,
            sequence: 1,
            result: FolderReadResult::Chunk {
                offset: 5,
                bytes: vec![1, 2, 3],
                eof: false,
            },
        };
        assert_eq!(correlate(&operation, 2, 1, 0, &frame).unwrap(), (3, true));
        assert!(correlate(&operation, 3, 1, 0, &frame).is_err());
        assert!(correlate(&operation, 2, 2, 0, &frame).is_err());
        frame.result = FolderReadResult::Chunk {
            offset: 6,
            bytes: vec![1, 2],
            eof: true,
        };
        assert!(correlate(&operation, 2, 1, 0, &frame).is_err());
    }
    #[test]
    fn requester_starts_after_exact_open_event_not_requested_history() {
        let open = SessionRecord {
            id: "session1".into(),
            owner_app: "org.example.copytest".into(),
            target: crate::protocol::Target::Device {
                device_id: "device1".into(),
            },
            protocol: wire::PROTOCOL.into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Open,
            metadata: Default::default(),
            created_at: 1,
        };
        let mut requested = open.clone();
        requested.status = SessionStatus::Requested;
        let establishment = EventRecord {
            sequence: 10,
            created_at: 1,
            event: Event::SessionChanged(requested),
        };
        assert!(opened_sequence(&open, &establishment).is_err());
        let accepted = EventRecord {
            sequence: 11,
            created_at: 1,
            event: Event::SessionChanged(open.clone()),
        };
        assert_eq!(opened_sequence(&open, &accepted).unwrap(), 11);
        let mut closed = open.clone();
        closed.status = SessionStatus::Closed;
        let closure = EventRecord {
            sequence: 12,
            created_at: 1,
            event: Event::SessionChanged(closed),
        };
        assert!(opened_sequence(&open, &closure).is_err());
        let mut other = open.clone();
        other.id = "replacement".into();
        assert!(opened_sequence(&other, &accepted).is_err());
    }
}
