//! Bounded requester on one already-open, authenticated live-folder session.
//! No endpoint discovery, implicit retry, local path, or detached worker lives here.
//! A failed/cancelled request poisons this owner; Stop retains the original session.

use crate::app_unregister::AppRegistrationBinding;
use crate::live_folder::{self as wire, FolderFrameDecoder, FolderReadOperation, FolderReadResult};
use crate::live_folder_catalog::{ExportState, FolderCatalogEntry, ReadSelection};
use crate::protocol::{
    Event, EventRecord, OwnAccountFolderContext, SessionPeerRecord, SessionRecord,
    SessionStatus, SessionTransport, Target,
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
                    let count =
                        u32::from_be_bytes(self.partial[4..8].try_into().expect("checked prefix"))
                            as usize;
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

/// Immutable original reviewed discovery row and native outgoing context.
/// This does not grant a folder or refresh authority; native independently
/// checks the original session/registration/operation/generation at queue commit.
struct GuardedRead {
    selected: ReadSelection,
    original: OwnAccountFolderContext,
    close_entered: AtomicBool,
}
impl GuardedRead {
    fn validate(context: &RequestContext, catalog: &FolderCatalogEntry, original: &OwnAccountFolderContext) -> Result<()> {
        context.validate()?;
        catalog.validate()?;
        let d = &catalog.descriptor;
        let w = &original.write;
        if context.session.owner_app != "centeral.shared-folders"
            || catalog.resource.key.app_id != context.session.owner_app
            || !matches!(d.state, ExportState::Active)
            || d.host_account != context.registration.account_public_key
            || d.host_account != context.peer.account_public_key
            || d.host_device != context.peer.device_id
            || d.export_id != context.export_id
            || d.export_revision != context.export_revision
            || context.session.metadata.get("centeral.live_folder.export_id") != Some(&d.export_id)
            || context.session.metadata.get("centeral.live_folder.export_revision") != Some(&d.export_revision.to_string())
            || !matches!(&context.session.target, Target::Device { device_id } if device_id == &d.host_device)
            || !original.operation.is_valid()
            || original.registration != context.registration
            || w.local_policy_revision.is_some()
            || w.expected_account != d.host_account
            || w.expected_local_device == d.host_device
            || !AppRegistrationBinding::valid_account(&w.expected_local_device)
            || w.session_id != context.session.id
            || w.session_created_at != context.session.created_at
            || w.expected_peer_device != d.host_device
            || w.expected_protocol != wire::PROTOCOL
            || !w.expected_initiated_by_local
            || w.provider_generation.len() != 32
            || !w.provider_generation.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || w.peer_transport_generation == 0
        {
            return Err(invalid("original reviewed own-account folder context changed"));
        }
        Ok(())
    }
    #[cfg(test)]
    fn same_catalog(&self, row: &FolderCatalogEntry) -> bool {
        ReadSelection::from_entry(row).is_ok_and(|selected| selected==self.selected)
    }
    async fn verify(&self, client: &Client) -> Result<()> {
        // Single native state-lock comparison of exact selected descriptor,
        // resource READ ACL, registration/session/operation and live generation.
        // No full catalog rescan per block and no new guard.
        client.check_own_account_folder_read_if_current(self.original.clone(),self.selected.clone()).await
    }
}
/// Stop may run independently of a blocked requester/UI delivery path. Success
/// here means only the local Provider accepted Close, never worker/peer join.
#[derive(Clone)]
pub struct RequestStop {
    client: Arc<Client>,
    session_id: String,
    stopped: Arc<AtomicBool>,
    guarded: Option<Arc<GuardedRead>>,
}
impl RequestStop {
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    fn enter_close(&self) -> Result<()> {
        self.stopped.store(true, Ordering::Release);
        if self.guarded.as_ref().is_some_and(|original|
            original.close_entered.swap(true, Ordering::AcqRel)) {
            return Err(invalid("original guarded folder close already entered"));
        }
        Ok(())
    }
    async fn close_entered(&self) -> Result<()> {
        if let Some(original) = &self.guarded {
            return self.client.close_own_account_folder_if_current(original.original.clone()).await;
        }
        self.client.close_session(&self.session_id).await
    }
    pub async fn close(&self) -> Result<()> {
        self.enter_close()?;
        self.close_entered().await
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
        let client = Arc::new(Client::from_pinned_endpoint(
            context.session.owner_app.clone(),
            endpoint,
        )?);
        Self::adopt_retained(client, context, opened, None).await
    }
    /// Opt-in direct desktop requester. The caller must already own the exact
    /// native selected-Open observation and retained durable operation/context.
    /// No new context is captured here, and no generic fallback or replacement
    /// route can be adopted. Existing Android/external callers use adopt().
    /// Initial native selected-Open admission is a separate prerequisite.
    pub async fn adopt_own_account_from_original(
        client: Arc<Client>,
        context: RequestContext,
        opened: EventRecord,
        catalog: FolderCatalogEntry,
        original: OwnAccountFolderContext,
    ) -> Result<Self> {
        if !cfg!(target_os = "linux") {
            return Err(invalid("direct desktop guarded read only"));
        }
        GuardedRead::validate(&context, &catalog, &original)?;
        let selected=ReadSelection::from_entry(&catalog)?;
        let guarded = Arc::new(GuardedRead { selected, original, close_entered: AtomicBool::new(false) });
        Self::adopt_retained(client, context, opened, Some(guarded)).await
    }
    async fn adopt_retained(
        client: Arc<Client>,
        context: RequestContext,
        opened: EventRecord,
        guarded: Option<Arc<GuardedRead>>,
    ) -> Result<Self> {
        client.ensure_pinned_folder_endpoint()?;
        context.validate()?;
        if client.app_id() != context.session.owner_app.as_str() {
            return Err(invalid("original folder requester app changed"));
        }
        let event_sequence = opened_sequence(&context.session, &opened)?;
        verify_context(&client, &context).await?;
        if let Some(original) = &guarded {
            original.verify(&client).await?;
        }
        let stop = RequestStop {
            client: client.clone(),
            session_id: context.session.id.clone(),
            stopped: Arc::new(AtomicBool::new(false)),
            guarded,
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
    pub fn original_own_account_context(&self) -> Option<&OwnAccountFolderContext> {
        self.stop.guarded.as_ref().map(|owner| &owner.original)
    }
    pub fn next_request_id(&self) -> Result<u64> {
        if self.poisoned || self.stop.is_stopped() || self.completed != self.acknowledged
            || self.next_request == u64::MAX {
            return Err(invalid("original folder request identity unavailable"));
        }
        Ok(self.next_request)
    }
    async fn send_original(&self, payload: Vec<u8>) -> Result<()> {
        if let Some(owner) = &self.stop.guarded {
            self.client.write_own_account_folder_read_if_current(owner.original.clone(),owner.selected.clone(),payload).await
        } else {
            self.client.session_write(&self.context.session.id, payload).await
        }
    }
    async fn verify_original(&self) -> Result<()> {
        if let Some(owner) = &self.stop.guarded {
            return owner.verify(&self.client).await;
        }
        verify_context(&self.client, &self.context).await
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
        if let Some(owner) = &self.stop.guarded {
            // Reserve original wire/local close exactly once, shared with Stop.
            // Cleanup is permitted under retained exact route even after READ
            // ACL loss: wire Close is not a new read. No generic fallback.
            self.stop.enter_close()?;
            let sent = match message.encode() {
                Ok(payload) => self.client.write_own_account_folder_if_current(owner.original.clone(),payload).await,
                Err(error) => Err(error),
            };
            let closed = self.stop.close_entered().await;
            return sent.and(closed);
        }
        let sent = self.client.session_write(&self.context.session.id, message.encode()?).await;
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
        self.verify_original().await?;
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
        self.send_original(request.encode()?).await?;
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
                self.verify_original().await?;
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
    #[test]
    fn guarded_read_requires_exact_selected_resource_export_and_native_owner_shape() {
        use crate::live_folder_catalog::ExportDescriptor;
        use crate::protocol::{AppRecord, ResourceKey, ResourceKind, ResourceRecord, SessionOperationId, SessionWriteContext};
        let app = "centeral.shared-folders".to_string();
        let account = "a".repeat(64);
        let peer = "b".repeat(64);
        let local = "c".repeat(64);
        let public_key = "d".repeat(64);
        let registration = AppRegistrationBinding {
            account_public_key: account.clone(), provider_instance: "e".repeat(32),
            app: AppRecord { id: app.clone(), display_name: "Owned fixture".into(), protocols: vec![wire::PROTOCOL.into()] },
            registration_revision: "owned-revision".into(),
        };
        let context = RequestContext {
            registration: registration.clone(),
            session: SessionRecord {
                id: "owned-session".into(), owner_app: app.clone(), target: Target::Device { device_id: peer.clone() },
                protocol: wire::PROTOCOL.into(), transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open, metadata: std::collections::BTreeMap::from([
                    ("centeral.live_folder.export_id".into(), "owned-export".into()),
                    ("centeral.live_folder.export_revision".into(), "1".into()),
                ]), created_at: 1,
            },
            peer: SessionPeerRecord { session_id: "owned-session".into(), account_public_key: account.clone(),
                device_id: peer.clone(), initiated_by_local: true },
            export_id: "owned-export".into(), export_revision: 1,
        };
        let catalog = FolderCatalogEntry {
            resource: ResourceRecord {
                key: ResourceKey { app_id: app, resource_id: "owned-folder".into() },
                display_name: "Owned fixtures".into(), kind: ResourceKind::BlobStore,
                metadata: Default::default(), public_key: public_key.clone(),
            },
            descriptor: ExportDescriptor { version: 1, export_id: "owned-export".into(), export_revision: 1,
                protocol: wire::PROTOCOL.into(), host_account: account.clone(), host_device: peer.clone(),
                resource_public_key: public_key.clone(), root: wire::ROOT_HANDLE.into(), state: ExportState::Active },
        };
        let original = OwnAccountFolderContext {
            write: SessionWriteContext { provider_generation:"f".repeat(32), local_policy_revision:None,
                expected_account:account, expected_local_device:local, session_id:"owned-session".into(), session_created_at:1,
                expected_peer_device:peer, expected_protocol:wire::PROTOCOL.into(), expected_initiated_by_local:true, peer_transport_generation:2 },
            registration, operation:SessionOperationId { namespace:"2".repeat(32), sequence:1 }
        };
        assert!(GuardedRead::validate(&context,&catalog,&original).is_ok());
        let owner = GuardedRead { selected:ReadSelection::from_entry(&catalog).unwrap(), original:original.clone(), close_entered:AtomicBool::new(false) };
        assert!(owner.same_catalog(&catalog));
        let mut row = catalog.clone(); row.resource.display_name = "Different UI label".into(); assert!(owner.same_catalog(&row));
        row.resource.key.resource_id = "other-folder".into(); assert!(!owner.same_catalog(&row));
        row = catalog.clone(); row.descriptor.export_revision += 1; assert!(!owner.same_catalog(&row));
        assert!(GuardedRead::validate(&context,&row,&original).is_err());
        row = catalog.clone(); row.descriptor.state = ExportState::Stopped; assert!(GuardedRead::validate(&context,&row,&original).is_err());
        row = catalog.clone(); row.descriptor.host_device = "3".repeat(64); assert!(GuardedRead::validate(&context,&row,&original).is_err());
        let mut changed = original.clone(); changed.write.provider_generation = "f".repeat(64);
        assert!(GuardedRead::validate(&context,&catalog,&changed).is_err());
        changed = original.clone(); changed.write.local_policy_revision = Some(1);
        assert!(GuardedRead::validate(&context,&catalog,&changed).is_err());
        changed = original.clone(); changed.write.session_created_at += 1;
        assert!(GuardedRead::validate(&context,&catalog,&changed).is_err());
        changed = original.clone(); changed.registration.registration_revision = "replacement".into();
        assert!(GuardedRead::validate(&context,&catalog,&changed).is_err());
        changed = original.clone(); changed.operation.namespace = "unknown".into();
        assert!(GuardedRead::validate(&context,&catalog,&changed).is_err());
        changed = original.clone(); changed.write.expected_peer_device = "4".repeat(64);
        assert!(GuardedRead::validate(&context,&catalog,&changed).is_err());
        assert!(!owner.close_entered.swap(true, Ordering::AcqRel));
        assert!(owner.close_entered.swap(true, Ordering::AcqRel));
    }

}
