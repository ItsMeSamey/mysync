//! Explicit new-file additions, never overwrite/delete or implicit Write upgrade.
//! Separate protocol keeps readonly v1 callers and frames unchanged. Receiving
//! bytes is not publication; a lost response requires original-operation Get.
use crate::app_unregister::AppRegistrationBinding;
use crate::live_folder::{MAX_CHUNK_BYTES, validate_id};
use crate::protocol::{
    Event, EventRecord, OwnAccountFolderContext, SessionOperationId, SessionPeerRecord,
    SessionRecord, SessionStatus, SessionTransport, SessionWriteContext, Target,
};
use crate::{Client, Endpoint, Error, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub const PROTOCOL: &str = "centeral.live-folder.upload.v1";
pub const PROFILE_METADATA: &str = "centeral.live_folder.upload_profile";
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_RECEIVING_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_OPERATIONS: usize = 8;
pub const MAX_FRAME_BYTES: usize = 64 * 1024;
const MAX_CONTROL_BYTES: usize = 4096;
pub const STREAM_CHUNK_BYTES: u32 = 32 * 1024;
/// Exact frame ceiling minus the binary Chunk header; explicit fresh approval only.
pub const LARGE_CHUNK_BYTES: u32 = (MAX_FRAME_BYTES - 33) as u32;
fn legacy_chunk_bytes() -> u32 {
    MAX_CHUNK_BYTES as u32
}
fn is_legacy_chunk_bytes(value: &u32) -> bool {
    *value == legacy_chunk_bytes()
}
/// A query ceiling is support only; it cannot change an advertised approval.
pub fn validate_chunk_limit(value: u32) -> Result<()> {
    if value == legacy_chunk_bytes() || value == STREAM_CHUNK_BYTES {
        Ok(())
    } else {
        Err(invalid())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadLimits {
    pub max_file_bytes: u64,
    pub max_receiving_bytes: u64,
    pub max_operations: u32,
    #[serde(
        default = "legacy_chunk_bytes",
        skip_serializing_if = "is_legacy_chunk_bytes"
    )]
    pub max_chunk_bytes: u32,
}
impl UploadLimits {
    pub fn validate(&self) -> Result<()> {
        if self.max_chunk_bytes != LARGE_CHUNK_BYTES {
            validate_chunk_limit(self.max_chunk_bytes)?;
        }
        if self.max_file_bytes == 0
            || self.max_file_bytes > MAX_RECEIVING_BYTES
            || self.max_receiving_bytes != MAX_RECEIVING_BYTES
            || self.max_operations != MAX_OPERATIONS as u32
        {
            return Err(invalid());
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UploadProfile {
    #[default]
    LegacyV1,
    StreamV2 {
        limits: UploadLimits,
    },
}
impl UploadProfile {
    pub fn is_legacy(&self) -> bool {
        matches!(self, Self::LegacyV1)
    }
    pub fn streaming() -> Self {
        Self::StreamV2 {
            limits: UploadLimits {
                max_file_bytes: MAX_RECEIVING_BYTES,
                max_receiving_bytes: MAX_RECEIVING_BYTES,
                max_operations: MAX_OPERATIONS as u32,
                max_chunk_bytes: legacy_chunk_bytes(),
            },
        }
    }
    /// Explicit opt-in for a freshly reviewed owner; existing streaming() remains 8KiB.
    pub fn streaming_with_chunk_bytes(max_chunk_bytes: u32) -> Result<Self> {
        validate_chunk_limit(max_chunk_bytes)?;
        let profile = Self::StreamV2 {
            limits: UploadLimits {
                max_chunk_bytes,
                ..Self::streaming().limits()
            },
        };
        profile.validate()?;
        Ok(profile)
    }
    /// Selected alternate profile only; this does not approve a local root.
    pub fn large_chunks() -> Self {
        Self::StreamV2 {
            limits: UploadLimits {
                max_chunk_bytes: LARGE_CHUNK_BYTES,
                ..Self::streaming().limits()
            },
        }
    }
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::LegacyV1 => Ok(()),
            Self::StreamV2 { limits } => limits.validate(),
        }
    }
    /// The registered transport stays v1 for every profile. The explicit
    /// immutable session marker selects CLU2/CUP2, never AppRecord mutation.
    pub fn protocol(&self) -> &'static str {
        PROTOCOL
    }
    pub fn bind_metadata(&self, metadata: &mut BTreeMap<String, String>) -> Result<()> {
        self.validate()?;
        if metadata.contains_key(PROFILE_METADATA) {
            return Err(invalid());
        }
        if !self.is_legacy() {
            let value = serde_json::to_string(self)?;
            if value.len() > 256 {
                return Err(invalid());
            }
            metadata.insert(PROFILE_METADATA.into(), value);
        }
        Ok(())
    }
    pub fn from_metadata(metadata: &BTreeMap<String, String>) -> Result<Self> {
        let Some(value) = metadata.get(PROFILE_METADATA) else {
            return Ok(Self::LegacyV1);
        };
        if value.len() > 256 {
            return Err(invalid());
        }
        let profile: Self = serde_json::from_str(value).map_err(|_| invalid())?;
        profile.validate()?;
        if profile.is_legacy() || serde_json::to_string(&profile)? != *value {
            return Err(invalid());
        }
        Ok(profile)
    }
    pub fn limits(&self) -> UploadLimits {
        match self {
            Self::LegacyV1 => UploadLimits {
                max_file_bytes: MAX_FILE_BYTES,
                max_receiving_bytes: MAX_RECEIVING_BYTES,
                max_operations: MAX_OPERATIONS as u32,
                max_chunk_bytes: legacy_chunk_bytes(),
            },
            Self::StreamV2 { limits } => *limits,
        }
    }
    /// Match a requested wire profile against an already approved owner.
    pub fn for_requested(&self, requested: &Self) -> Result<Self> {
        self.validate()?;
        requested.validate()?;
        if requested.is_legacy() && self.limits().max_file_bytes >= MAX_FILE_BYTES {
            return Ok(Self::LegacyV1);
        }
        if !requested.is_legacy() && self == requested {
            return Ok(*requested);
        }
        Err(invalid())
    }
    fn request_magic(&self) -> &'static [u8; 4] {
        match self {
            Self::LegacyV1 => b"CLU1",
            Self::StreamV2 { .. } => b"CLU2",
        }
    }
    fn response_magic(&self) -> &'static [u8; 4] {
        match self {
            Self::LegacyV1 => b"CUP1",
            Self::StreamV2 { .. } => b"CUP2",
        }
    }
}
/// Finite immutable local consent: one old profile, or exact32KiB plus the
/// explicit65503-byte alternative. This value alone is never root authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadApproval {
    base: UploadProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alternate: Option<UploadProfile>,
}
impl UploadApproval {
    pub fn single(base: UploadProfile) -> Result<Self> {
        Self::from_profiles(base, None)
    }
    pub fn from_profiles(base: UploadProfile, alternate: Option<UploadProfile>) -> Result<Self> {
        let value = Self { base, alternate };
        value.validate()?;
        Ok(value)
    }
    pub fn with_large_chunks() -> Self {
        Self {
            base: UploadProfile::StreamV2 {
                limits: UploadLimits {
                    max_chunk_bytes: STREAM_CHUNK_BYTES,
                    ..UploadProfile::streaming().limits()
                },
            },
            alternate: Some(UploadProfile::large_chunks()),
        }
    }
    pub fn base(&self) -> UploadProfile {
        self.base
    }
    pub fn alternate(&self) -> Option<UploadProfile> {
        self.alternate
    }
    pub fn validate(&self) -> Result<()> {
        self.base.validate()?;
        validate_chunk_limit(self.base.limits().max_chunk_bytes)?;
        if self.alternate.is_some() && *self != Self::with_large_chunks() {
            return Err(invalid());
        }
        Ok(())
    }
    pub fn for_requested(&self, requested: &UploadProfile) -> Result<UploadProfile> {
        self.validate()?;
        requested.validate()?;
        if self.alternate.as_ref() == Some(requested) {
            return Ok(*requested);
        }
        self.base.for_requested(requested)
    }
}
/// Ordered discovery hint, never root approval or permission to begin IO.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderUploadOffer {
    pub resource: crate::protocol::ResourceRecord,
    pub descriptor: crate::live_folder_catalog::ExportDescriptor,
    pub profile: UploadProfile,
}
impl FolderUploadOffer {
    pub fn validate(&self) -> Result<()> {
        crate::live_folder_catalog::FolderCatalogEntry {
            resource: self.resource.clone(),
            descriptor: self.descriptor.clone(),
        }
        .validate()?;
        self.profile.validate()?;
        if !matches!(self.profile, UploadProfile::StreamV2 { .. }) {
            return Err(invalid());
        }
        Ok(())
    }
}
fn invalid() -> Error {
    Error::Protocol("invalid original folder upload".into())
}
fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}
pub fn valid_name(value: &str) -> bool {
    crate::file_transfer::validate_file_name(value)
        && value.len() <= 255
        && !value.starts_with(".centeral-")
        && !value.starts_with(".centeralsync-")
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub parent: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}
impl Intent {
    pub fn validate(&self) -> Result<()> {
        self.validate_for(&UploadProfile::LegacyV1)
    }
    pub fn validate_for(&self, profile: &UploadProfile) -> Result<()> {
        profile.validate()?;
        validate_id(&self.parent)?;
        if !valid_name(&self.name)
            || self.size > profile.limits().max_file_bytes
            || !digest(&self.sha256)
        {
            return Err(invalid());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Capabilities,
    List {
        parent: String,
        cursor: Option<String>,
    },
    Begin {
        intent: Intent,
    },
    Chunk {
        operation: u64,
        offset: u64,
        bytes: Vec<u8>,
    },
    Commit {
        operation: u64,
    },
    Get {
        operation: u64,
    },
    Cancel {
        operation: u64,
    },
    Forget {
        receipt: Receipt,
    },
}
impl Command {
    pub fn operation(&self) -> Option<u64> {
        match self {
            Self::Capabilities | Self::List { .. } | Self::Begin { .. } => None,
            Self::Chunk { operation, .. }
            | Self::Commit { operation }
            | Self::Get { operation }
            | Self::Cancel { operation } => Some(*operation),
            Self::Forget { receipt } => Some(receipt.operation),
        }
    }
    pub fn mutates(&self) -> bool {
        matches!(
            self,
            Self::Begin { .. } | Self::Chunk { .. } | Self::Commit { .. }
        )
    }
    pub fn validate(&self) -> Result<()> {
        self.validate_for(&UploadProfile::LegacyV1)
    }
    pub fn validate_for(&self, profile: &UploadProfile) -> Result<()> {
        profile.validate()?;
        if self.operation() == Some(0) {
            return Err(invalid());
        }
        match self {
            Self::List { parent, cursor } => {
                validate_id(parent)?;
                if let Some(cursor) = cursor {
                    validate_id(cursor)?;
                }
            }
            Self::Begin { intent } => intent.validate_for(profile)?,
            Self::Chunk { offset, bytes, .. }
                if bytes.is_empty()
                    || bytes.len() > profile.limits().max_chunk_bytes as usize
                    || offset.checked_add(bytes.len() as u64).is_none() =>
            {
                return Err(invalid());
            }
            Self::Forget { receipt } => {
                receipt.validate_for(profile)?;
                if !receipt.terminal() {
                    return Err(invalid());
                }
            }
            _ => {}
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Receiving,
    Committed,
    Cancelled,
    Conflict,
    RecoveryRequired,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub operation: u64,
    pub intent: Intent,
    pub bytes: u64,
    pub sha256: String,
    pub phase: Phase,
}
impl Receipt {
    pub fn validate(&self) -> Result<()> {
        self.validate_for(&UploadProfile::LegacyV1)
    }
    pub fn validate_for(&self, profile: &UploadProfile) -> Result<()> {
        profile.validate()?;
        self.intent.validate_for(profile)?;
        if self.operation == 0
            || self.bytes > self.intent.size
            || !digest(&self.sha256)
            || self.phase == Phase::Committed
                && (self.bytes != self.intent.size || self.sha256 != self.intent.sha256)
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub fn terminal(&self) -> bool {
        matches!(
            self.phase,
            Phase::Committed | Phase::Cancelled | Phase::Conflict
        )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    PermissionLost,
    Changed,
    Invalid,
    Capacity,
    Unavailable,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    /// This exact retained host supports additions only. It is not root approval.
    Capabilities {
        max_file_bytes: u64,
        max_chunk_bytes: u32,
        new_file_only: bool,
    },
    Directory {
        page: crate::live_folder::FolderReadResult,
    },
    State {
        receipt: Receipt,
    },
    Forgotten {
        operation: u64,
    },
    /// The earlier original operation never registered and cannot be replayed.
    /// This is distinct from an unknown IO result or an acknowledged prefix.
    NotAdmitted {
        operation: u64,
        code: Failure,
    },
    Failed {
        code: Failure,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: u64,
    pub command: Command,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub id: u64,
    pub reply: Reply,
}
fn frame(magic: &[u8; 4], body: &[u8]) -> Result<Vec<u8>> {
    if body.is_empty() || body.len() > MAX_FRAME_BYTES - 8 {
        return Err(invalid());
    }
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(magic);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(body);
    Ok(out)
}
impl Request {
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.encode_for(&UploadProfile::LegacyV1)
    }
    pub fn encode_for(&self, profile: &UploadProfile) -> Result<Vec<u8>> {
        if self.id == 0 {
            return Err(invalid());
        }
        self.command.validate_for(profile)?;
        if let Command::Chunk {
            operation,
            offset,
            bytes,
        } = &self.command
        {
            let mut body = vec![1];
            body.extend_from_slice(&self.id.to_be_bytes());
            body.extend_from_slice(&operation.to_be_bytes());
            body.extend_from_slice(&offset.to_be_bytes());
            body.extend_from_slice(bytes);
            frame(profile.request_magic(), &body)
        } else {
            let mut body = vec![0];
            body.extend(serde_json::to_vec(self)?);
            if body.len() > MAX_CONTROL_BYTES {
                return Err(invalid());
            }
            frame(profile.request_magic(), &body)
        }
    }
    fn decode(body: &[u8], profile: &UploadProfile) -> Result<Self> {
        let value = match body.first() {
            Some(0) if body.len() <= MAX_CONTROL_BYTES => {
                let value: Self = serde_json::from_slice(&body[1..]).map_err(|_| invalid())?;
                if matches!(value.command, Command::Chunk { .. }) {
                    return Err(invalid());
                }
                value
            }
            Some(1) if body.len() >= 25 => Self {
                id: u64::from_be_bytes(body[1..9].try_into().map_err(|_| invalid())?),
                command: Command::Chunk {
                    operation: u64::from_be_bytes(body[9..17].try_into().map_err(|_| invalid())?),
                    offset: u64::from_be_bytes(body[17..25].try_into().map_err(|_| invalid())?),
                    bytes: body[25..].to_vec(),
                },
            },
            _ => return Err(invalid()),
        };
        if value.id == 0 {
            return Err(invalid());
        }
        value.command.validate_for(profile)?;
        Ok(value)
    }
}
impl Response {
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.encode_for(&UploadProfile::LegacyV1)
    }
    pub fn encode_for(&self, profile: &UploadProfile) -> Result<Vec<u8>> {
        self.validate_for(profile)?;
        frame(profile.response_magic(), &serde_json::to_vec(self)?)
    }
    fn validate_for(&self, profile: &UploadProfile) -> Result<()> {
        profile.validate()?;
        if self.id == 0 {
            return Err(invalid());
        }
        match &self.reply {
            Reply::Directory { page } => {
                if !matches!(page, crate::live_folder::FolderReadResult::Entries { .. }) {
                    return Err(invalid());
                }
                page.validate()?;
            }
            Reply::State { receipt } => receipt.validate_for(profile)?,
            Reply::Forgotten { operation } | Reply::NotAdmitted { operation, .. }
                if *operation == 0 =>
            {
                return Err(invalid());
            }
            Reply::Capabilities {
                max_file_bytes,
                max_chunk_bytes,
                new_file_only,
            } if *max_file_bytes != profile.limits().max_file_bytes
                || *max_chunk_bytes != profile.limits().max_chunk_bytes
                || !new_file_only =>
            {
                return Err(invalid());
            }
            _ => {}
        }
        Ok(())
    }
}
#[derive(Default)]
pub struct Decoder {
    partial: Vec<u8>,
    failed: bool,
    profile: UploadProfile,
}
impl Decoder {
    pub fn for_profile(profile: UploadProfile) -> Result<Self> {
        profile.validate()?;
        Ok(Self {
            profile,
            ..Self::default()
        })
    }
    fn bodies(&mut self, bytes: &[u8], magic: &[u8; 4]) -> Result<Vec<Vec<u8>>> {
        if self.failed || bytes.len() > 64 * 1024 {
            return Err(invalid());
        }
        let result = (|| {
            let mut out = Vec::new();
            for byte in bytes {
                self.partial.push(*byte);
                if self.partial.len() >= 8 {
                    if &self.partial[..4] != magic {
                        return Err(invalid());
                    }
                    let len =
                        u32::from_be_bytes(self.partial[4..8].try_into().map_err(|_| invalid())?)
                            as usize;
                    if len == 0 || len > MAX_FRAME_BYTES - 8 {
                        return Err(invalid());
                    }
                    if self.partial.len() == len + 8 {
                        out.push(self.partial[8..].to_vec());
                        self.partial.clear();
                    }
                }
            }
            Ok(out)
        })();
        if result.is_err() {
            self.failed = true;
            self.partial.clear();
        }
        result
    }
    pub fn requests(&mut self, bytes: &[u8]) -> Result<Vec<Request>> {
        self.bodies(bytes, self.profile.request_magic())?
            .iter()
            .map(|body| Request::decode(body, &self.profile))
            .collect()
    }
    fn responses(&mut self, bytes: &[u8]) -> Result<Vec<Response>> {
        self.bodies(bytes, self.profile.response_magic())?
            .iter()
            .map(|body| {
                let v: Response = serde_json::from_slice(body).map_err(|_| invalid())?;
                v.validate_for(&self.profile)?;
                Ok(v)
            })
            .collect()
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    pub registration: AppRegistrationBinding,
    pub session: SessionRecord,
    pub peer: SessionPeerRecord,
    pub export_id: String,
    pub export_revision: u64,
}
impl Context {
    pub fn validate(&self) -> Result<()> {
        self.validate_for(&UploadProfile::LegacyV1)
    }
    pub fn validate_for(&self, profile: &UploadProfile) -> Result<()> {
        profile.validate()?;
        self.registration.validate_for(&self.session.owner_app)?;
        validate_id(&self.export_id)?;
        if self.export_revision == 0
            || self.session.protocol != PROTOCOL
            || UploadProfile::from_metadata(&self.session.metadata)? != *profile
            || self.session.transport != SessionTransport::ReliableStream
            || self.session.status != SessionStatus::Open
            || self.peer.session_id != self.session.id
            || !self.peer.initiated_by_local
            || self.session.metadata.get("centeral.live_folder.export_id") != Some(&self.export_id)
            || self
                .session
                .metadata
                .get("centeral.live_folder.export_revision")
                != Some(&self.export_revision.to_string())
        {
            return Err(invalid());
        }
        Ok(())
    }
}
pub struct UploadRequester {
    client: Arc<Client>,
    context: Context,
    profile: UploadProfile,
    cursor: u64,
    next: u64,
    uncertain: Option<(u64, Command)>,
    originals: BTreeMap<u64, Intent>,
    acknowledged: u64,
    decoder: Decoder,
    original_guard: Option<OwnAccountFolderContext>,
}

impl UploadRequester {
    pub async fn adopt(endpoint: Endpoint, context: Context, opened: EventRecord) -> Result<Self> {
        Self::adopt_for(endpoint, context, opened, UploadProfile::LegacyV1).await
    }
    pub async fn adopt_for(
        endpoint: Endpoint,
        context: Context,
        opened: EventRecord,
        profile: UploadProfile,
    ) -> Result<Self> {
        let client = Arc::new(Client::from_pinned_endpoint(
            context.session.owner_app.clone(),
            endpoint,
        )?);
        Self::adopt_retained_client(client, context, opened, profile).await
    }
    async fn adopt_retained_client(
        client: Arc<Client>,
        context: Context,
        opened: EventRecord,
        profile: UploadProfile,
    ) -> Result<Self> {
        client.ensure_pinned_folder_endpoint()?;
        context.validate_for(&profile)?;
        if client.app_id() != context.session.owner_app.as_str()
            || opened.sequence == 0
            || !matches!(&opened.event,Event::SessionChanged(row) if row==&context.session)
        {
            return Err(invalid());
        }
        let value = Self {
            client,
            context,
            profile,
            cursor: opened.sequence,
            next: 1,
            uncertain: None,
            originals: BTreeMap::new(),
            acknowledged: 0,
            decoder: Decoder::for_profile(profile)?,
            original_guard: None,
        };
        value.verify().await?;
        Ok(value)
    }
    /// Dedicated own-account upload-only path. The caller must retain its
    /// exact selected direct offer and original durable Open operation. No
    /// ordinary write fallback, no context refresh on transport replacement.
    pub async fn adopt_own_account_for(
        endpoint: Endpoint,
        context: Context,
        opened: EventRecord,
        offer: &crate::android_upload_only::Offer,
        local_device: &str,
        operation: SessionOperationId,
    ) -> Result<Self> {
        let client = Arc::new(Client::from_pinned_endpoint(
            context.session.owner_app.clone(),
            endpoint,
        )?);
        Self::adopt_own_account_from_pinned_client(client, context, opened, offer, local_device, operation).await
    }
    /// Retains the exact already-pinned SDK owner used to discover and open the
    /// selected upload. Does not expose endpoint credentials or reconnect to a
    /// replacement Provider. The same durable operation/registration and route
    /// guards apply as the Endpoint-based compatibility constructor.
    pub async fn adopt_own_account_from_pinned_client(
        client: Arc<Client>,
        context: Context,
        opened: EventRecord,
        offer: &crate::android_upload_only::Offer,
        local_device: &str,
        operation: SessionOperationId,
    ) -> Result<Self> {
        offer.validate_selected_requester(
            &context.registration.account_public_key,
            local_device,
            &context.peer.device_id,
        )?;
        if offer.scope.export != context.export_id
            || offer.scope.revision != context.export_revision
            || context.peer.account_public_key != context.registration.account_public_key
            || context.peer.device_id == local_device
            || context
                .session
                .metadata
                .get(crate::android_upload_only::OUTGOING_MARKER)
                .map(String::as_str)
                != Some(crate::android_upload_only::OUTGOING_MARKER_VALUE)
            || !operation.is_valid()
            || !matches!(&context.session.target,Target::Device{device_id} if device_id==&context.peer.device_id)
        {
            return Err(invalid());
        }
        let mut requester = Self::adopt_retained_client(client, context, opened, offer.scope.profile).await?;
        let write = requester
            .client
            .session_write_context(&requester.context.session.id)
            .await?;
        if !own_upload_write_matches(&requester.context, local_device, &write) {
            return Err(invalid());
        }
        let original = OwnAccountFolderContext {
            write,
            registration: requester.context.registration.clone(),
            operation,
        };
        requester.original_guard = Some(original);
        requester.verify().await?;
        Ok(requester)
    }
    async fn verify(&self) -> Result<()> {
        if self.client.app_registration_binding().await?.as_ref()
            != Some(&self.context.registration)
            || self.client.session_peer(&self.context.session.id).await? != self.context.peer
        {
            return Err(invalid());
        }
        if let Some(original) = &self.original_guard {
            if self
                .client
                .current_session(&self.context.session.id)
                .await?
                .as_ref()
                != Some(&self.context.session)
                || self
                    .client
                    .session_operation(original.operation.clone())
                    .await?
                    .as_ref()
                    != Some(&self.context.session)
                || self
                    .client
                    .session_write_context(&self.context.session.id)
                    .await?
                    != original.write
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
    pub fn profile(&self) -> &UploadProfile {
        &self.profile
    }
    pub fn context(&self) -> &Context {
        &self.context
    }
    /// Actual immutable original guarded route, not credentials or a new grant.
    /// Only present for the dedicated own-account requester after adoption.
    pub fn original_own_account_context(&self) -> Option<&OwnAccountFolderContext> {
        self.original_guard.as_ref()
    }
    pub fn uncertain_operation(&self) -> Option<u64> {
        self.uncertain.as_ref().map(|(id, _)| *id)
    }
    /// For a caller's write-ahead Begin intent. This does not reserve the ID:
    /// retain exclusive ownership and issue no intervening request before Begin.
    pub fn next_request_id(&self) -> Result<u64> {
        self.next.checked_add(1).ok_or_else(invalid)?;
        Ok(self.next)
    }
    /// Ordinary original-session closure. This does not assert remote IO joined.
    pub async fn close(&self) -> Result<()> {
        if let Some(original) = &self.original_guard {
            self.client
                .close_own_account_folder_if_current(original.clone())
                .await
        } else {
            self.client.close_session(&self.context.session.id).await
        }
    }
    /// An unknown outcome permits only exact Get/Cancel, never another mutation.
    /// Get may reconcile a lost reply; it does not resume after process restart.
    pub async fn request(&mut self, command: Command, deadline: Duration) -> Result<Response> {
        command.validate_for(&self.profile)?;
        if let Some((operation, original)) = &self.uncertain {
            let recovery = match original {
                Command::Forget { receipt } => {
                    matches!(&command,Command::Forget{receipt:again} if again==receipt)
                }
                _ => {
                    matches!(&command,Command::Get{operation:id}|Command::Cancel{operation:id} if id==operation)
                }
            };
            if !recovery {
                return Err(invalid());
            }
        }
        let id = self.next;
        let next = id.checked_add(1).ok_or_else(invalid)?;
        if let Command::Begin { intent } = &command {
            if self.originals.len() >= MAX_OPERATIONS {
                return Err(invalid());
            }
            self.originals.insert(id, intent.clone());
        } else if let Some(operation) = command.operation() {
            let acknowledged =
                matches!(&command, Command::Forget { .. }) && operation <= self.acknowledged;
            if !acknowledged && !self.originals.contains_key(&operation) {
                return Err(invalid());
            }
            if let Command::Forget { receipt } = &command
                && !acknowledged
                && !original_receipt(&self.originals, receipt)
            {
                return Err(invalid());
            }
        }
        self.next = next;
        if self.uncertain.is_none()
            && (command.mutates()
                || matches!(command, Command::Cancel { .. } | Command::Forget { .. }))
        {
            self.uncertain = Some((command.operation().unwrap_or(id), command.clone()));
        }
        let response = tokio::time::timeout(deadline, self.perform(Request { id, command }))
            .await
            .map_err(|_| invalid())??;
        if !matches!(
            response.reply,
            Reply::Failed { .. }
                | Reply::State {
                    receipt: Receipt {
                        phase: Phase::RecoveryRequired,
                        ..
                    }
                }
        ) {
            self.uncertain = None;
        }
        if let Reply::NotAdmitted { operation, .. } = &response.reply {
            self.originals.remove(operation);
        }
        if let Reply::Forgotten { operation } = response.reply {
            self.acknowledged = self.acknowledged.max(operation);
            self.originals.retain(|id, _| *id > self.acknowledged);
        }
        Ok(response)
    }
    async fn perform(&mut self, request: Request) -> Result<Response> {
        self.verify().await?;
        let payload = request.encode_for(&self.profile)?;
        if let Some(original) = &self.original_guard {
            self.client
                .write_own_account_folder_if_current(original.clone(), payload)
                .await?;
        } else {
            self.client
                .session_write(&self.context.session.id, payload)
                .await?;
        }
        loop {
            for event in self
                .client
                .wait_events(self.cursor, 64, Duration::from_secs(1))
                .await?
            {
                if event.sequence <= self.cursor {
                    return Err(invalid());
                }
                self.cursor = event.sequence;
                match event.event {
                    Event::SessionChanged(row)
                        if row.id == self.context.session.id && row != self.context.session =>
                    {
                        return Err(invalid());
                    }
                    Event::SessionData {
                        session_id,
                        payload,
                    } if session_id == self.context.session.id => {
                        for response in self.decoder.responses(&payload)? {
                            if response.id < request.id {
                                continue;
                            }
                            if response.id != request.id {
                                return Err(invalid());
                            }
                            let correlated = match (&request.command, &response.reply) {
                                (_, Reply::Failed { .. }) => true,
                                (Command::Begin { .. }, Reply::NotAdmitted { operation, .. }) => {
                                    *operation == request.id
                                }
                                (
                                    Command::Get { operation },
                                    Reply::NotAdmitted {
                                        operation: original,
                                        ..
                                    },
                                ) => operation == original,
                                (Command::Capabilities, Reply::Capabilities { .. })
                                | (Command::List { .. }, Reply::Directory { .. }) => true,
                                (Command::Forget { receipt }, Reply::Forgotten { operation }) => {
                                    receipt.operation == *operation
                                }
                                (
                                    Command::Begin { .. }
                                    | Command::Chunk { .. }
                                    | Command::Commit { .. }
                                    | Command::Get { .. }
                                    | Command::Cancel { .. },
                                    Reply::State { .. },
                                ) => true,
                                _ => false,
                            };
                            if !correlated {
                                return Err(invalid());
                            }
                            if let Reply::State { receipt } = &response.reply {
                                let operation = request.command.operation().unwrap_or(request.id);
                                if receipt.operation != operation {
                                    return Err(invalid());
                                }
                                if !original_receipt(&self.originals, receipt) {
                                    return Err(invalid());
                                }
                            }
                            self.verify().await?;
                            return Ok(response);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn own_upload_write_matches(
    context: &Context,
    local_device: &str,
    write: &SessionWriteContext,
) -> bool {
    AppRegistrationBinding::valid_account(local_device)
        && context.registration.account_public_key == context.peer.account_public_key
        && write.expected_account == context.registration.account_public_key
        && write.expected_local_device == local_device
        && context.peer.device_id != local_device
        && write.expected_peer_device == context.peer.device_id
        && write.expected_initiated_by_local
        && context.peer.initiated_by_local
        && write.session_id == context.session.id
        && write.session_created_at == context.session.created_at
        && write.expected_protocol == PROTOCOL
        && context.session.protocol == PROTOCOL
        && write.peer_transport_generation > 0
        && !write.provider_generation.is_empty()
        && write.local_policy_revision.is_none()
        && matches!(&context.session.target,Target::Device{device_id} if device_id==&context.peer.device_id)
}
fn original_receipt(originals: &BTreeMap<u64, Intent>, receipt: &Receipt) -> bool {
    originals.get(&receipt.operation) == Some(&receipt.intent)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upload_wire_keeps_binary_chunks_and_readonly_protocol_distinct() {
        assert_ne!(PROTOCOL, crate::live_folder::PROTOCOL);
        let request = Request {
            id: 2,
            command: Command::Chunk {
                operation: 1,
                offset: 0,
                bytes: vec![255; MAX_CHUNK_BYTES],
            },
        };
        let bytes = request.encode().unwrap();
        assert_eq!(bytes.len(), MAX_CHUNK_BYTES + 33);
        let mut decoder = Decoder::default();
        assert!(decoder.requests(&bytes[..9]).unwrap().is_empty());
        assert_eq!(decoder.requests(&bytes[9..]).unwrap(), vec![request]);
        for name in ["../outside", "a/b", ".", ".centeral-folder-upload-other"] {
            assert!(!valid_name(name));
        }
        let receipt = Receipt {
            operation: 1,
            intent: Intent {
                parent: "root".into(),
                name: "new.txt".into(),
                size: 1,
                sha256: "a".repeat(64),
            },
            bytes: 0,
            sha256: "b".repeat(64),
            phase: Phase::Committed,
        };
        assert!(receipt.validate().is_err());
        let mut receipt = receipt;
        receipt.phase = Phase::Receiving;
        let originals = BTreeMap::from([(receipt.operation, receipt.intent.clone())]);
        assert!(original_receipt(&originals, &receipt));
        receipt.intent.name = "Changed recovery destination.txt".into();
        assert!(!original_receipt(&originals, &receipt));
        let streaming = UploadProfile::streaming();
        assert_eq!(streaming.limits().max_receiving_bytes, MAX_RECEIVING_BYTES);
        assert_eq!(streaming.protocol(), PROTOCOL);
        let mut metadata = BTreeMap::from([(
            "centeral.live_folder.export_id".into(),
            "original-export".into(),
        )]);
        let original = metadata.clone();
        UploadProfile::LegacyV1
            .bind_metadata(&mut metadata)
            .unwrap();
        assert_eq!(metadata, original);
        assert_eq!(
            UploadProfile::from_metadata(&metadata).unwrap(),
            UploadProfile::LegacyV1
        );
        streaming.bind_metadata(&mut metadata).unwrap();
        assert_eq!(UploadProfile::from_metadata(&metadata).unwrap(), streaming);
        let bound = metadata.clone();
        assert!(streaming.bind_metadata(&mut metadata).is_err());
        assert!(
            UploadProfile::LegacyV1
                .bind_metadata(&mut metadata)
                .is_err()
        );
        assert_eq!(metadata, bound);
        let canonical = metadata.get(PROFILE_METADATA).unwrap().clone();
        for invalid in [
            String::new(),
            "{\"kind\":\"legacy_v1\"}".into(),
            format!(" {canonical}"),
            canonical.replacen("{", "{\"extra\":true,", 1),
            "x".repeat(257),
        ] {
            metadata.insert(PROFILE_METADATA.into(), invalid);
            assert!(UploadProfile::from_metadata(&metadata).is_err());
        }
        assert_eq!(
            streaming.for_requested(&UploadProfile::LegacyV1).unwrap(),
            UploadProfile::LegacyV1
        );
        assert!(UploadProfile::LegacyV1.for_requested(&streaming).is_err());
        let smaller = UploadProfile::StreamV2 {
            limits: UploadLimits {
                max_file_bytes: 1,
                ..streaming.limits()
            },
        };
        assert!(smaller.for_requested(&UploadProfile::LegacyV1).is_err());
        let large = Intent {
            parent: "root".into(),
            name: "larger.bin".into(),
            size: MAX_FILE_BYTES + 1,
            sha256: "a".repeat(64),
        };
        assert!(large.validate().is_err());
        large.validate_for(&streaming).unwrap();
        let begin = Request {
            id: 1,
            command: Command::Begin {
                intent: large.clone(),
            },
        };
        assert!(begin.encode().is_err());
        let encoded = begin.encode_for(&streaming).unwrap();
        assert_eq!(&encoded[..4], b"CLU2");
        assert!(Decoder::default().requests(&encoded).is_err());
        assert_eq!(
            Decoder::for_profile(streaming)
                .unwrap()
                .requests(&encoded)
                .unwrap(),
            vec![begin]
        );
        let receipt = Receipt {
            operation: 1,
            intent: large.clone(),
            bytes: large.size,
            sha256: large.sha256.clone(),
            phase: Phase::Committed,
        };
        assert!(receipt.validate().is_err());
        receipt.validate_for(&streaming).unwrap();
        let response = Response {
            id: 9,
            reply: Reply::State { receipt },
        };
        assert!(response.encode().is_err());
        let encoded = response.encode_for(&streaming).unwrap();
        assert_eq!(
            Decoder::for_profile(streaming)
                .unwrap()
                .responses(&encoded)
                .unwrap(),
            vec![response]
        );
        let caps = Response {
            id: 1,
            reply: Reply::Capabilities {
                max_file_bytes: MAX_RECEIVING_BYTES,
                max_chunk_bytes: MAX_CHUNK_BYTES as u32,
                new_file_only: true,
            },
        };
        assert!(caps.encode().is_err());
        caps.encode_for(&streaming).unwrap();
        assert!(
            caps.encode_for(&UploadProfile::StreamV2 {
                limits: UploadLimits {
                    max_file_bytes: MAX_FILE_BYTES + 1,
                    ..streaming.limits()
                }
            })
            .is_err()
        );
        let old_caps = Response {
            id: 1,
            reply: Reply::Capabilities {
                max_file_bytes: MAX_FILE_BYTES,
                max_chunk_bytes: MAX_CHUNK_BYTES as u32,
                new_file_only: true,
            },
        }
        .encode()
        .unwrap();
        assert!(
            Decoder::for_profile(streaming)
                .unwrap()
                .responses(&old_caps)
                .is_err()
        );
        let mut beyond = large;
        beyond.size = MAX_RECEIVING_BYTES + 1;
        assert!(beyond.validate_for(&streaming).is_err());
        let legacy = Request {
            id: 7,
            command: Command::Capabilities,
        };
        let body = b"\x00{\"id\":7,\"command\":{\"kind\":\"capabilities\"}}";
        assert_eq!(legacy.encode().unwrap(), frame(b"CLU1", body).unwrap());
        assert_eq!(
            legacy.encode().unwrap(),
            legacy.encode_for(&UploadProfile::LegacyV1).unwrap()
        );
        // Old persisted profile and marker bytes remain canonical, not upgraded.
        let old_marker = r#"{"kind":"stream_v2","limits":{"max_file_bytes":67108864,"max_receiving_bytes":67108864,"max_operations":8}}"#;
        let restored: UploadProfile = serde_json::from_str(old_marker).unwrap();
        assert_eq!(restored, streaming);
        assert_eq!(serde_json::to_string(&restored).unwrap(), old_marker);
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PreviousLimits {
            max_file_bytes: u64,
            max_receiving_bytes: u64,
            max_operations: u32,
        }
        let old: PreviousLimits =
            serde_json::from_value(serde_json::to_value(streaming.limits()).unwrap()).unwrap();
        assert_eq!(
            (
                old.max_file_bytes,
                old.max_receiving_bytes,
                old.max_operations
            ),
            (MAX_RECEIVING_BYTES, MAX_RECEIVING_BYTES, 8)
        );
        let larger_chunks = UploadProfile::streaming_with_chunk_bytes(STREAM_CHUNK_BYTES).unwrap();
        assert!(
            serde_json::from_value::<PreviousLimits>(
                serde_json::to_value(larger_chunks.limits()).unwrap()
            )
            .is_err()
        );
        assert!(larger_chunks.for_requested(&streaming).is_err());
        assert_eq!(
            larger_chunks
                .for_requested(&UploadProfile::LegacyV1)
                .unwrap(),
            UploadProfile::LegacyV1
        );
        let mut metadata = BTreeMap::new();
        larger_chunks.bind_metadata(&mut metadata).unwrap();
        assert_eq!(
            UploadProfile::from_metadata(&metadata).unwrap(),
            larger_chunks
        );
        let chunk = Request {
            id: 3,
            command: Command::Chunk {
                operation: 1,
                offset: 0,
                bytes: vec![173; STREAM_CHUNK_BYTES as usize],
            },
        };
        assert!(chunk.encode().is_err());
        assert!(chunk.encode_for(&streaming).is_err());
        let encoded = chunk.encode_for(&larger_chunks).unwrap();
        assert_eq!(encoded.len(), 32768 + 33);
        let mut decoder = Decoder::for_profile(larger_chunks).unwrap();
        assert!(decoder.requests(&encoded[..17]).unwrap().is_empty());
        assert_eq!(
            decoder.requests(&encoded[17..]).unwrap(),
            vec![chunk.clone()]
        );
        let mut doubled = encoded.clone();
        doubled.extend_from_slice(&encoded);
        // Each transport fragment remains bounded; decoder retains coalesced frames.
        let mut decoder = Decoder::for_profile(larger_chunks).unwrap();
        let mut decoded = decoder.requests(&doubled[..MAX_FRAME_BYTES]).unwrap();
        decoded.extend(decoder.requests(&doubled[MAX_FRAME_BYTES..]).unwrap());
        assert_eq!(decoded, vec![chunk.clone(), chunk.clone()]);
        let mut too_large = chunk;
        if let Command::Chunk { bytes, .. } = &mut too_large.command {
            bytes.push(0);
        }
        assert!(too_large.encode_for(&larger_chunks).is_err());
        for invalid in [0, 8193, 16384, 65536, u32::MAX] {
            assert!(UploadProfile::streaming_with_chunk_bytes(invalid).is_err());
        }
        assert!(caps.encode_for(&larger_chunks).is_err());
        let larger_caps = Response {
            id: 1,
            reply: Reply::Capabilities {
                max_file_bytes: MAX_RECEIVING_BYTES,
                max_chunk_bytes: STREAM_CHUNK_BYTES,
                new_file_only: true,
            },
        };
        assert!(larger_caps.encode_for(&streaming).is_err());
        larger_caps.encode_for(&larger_chunks).unwrap();
        // The existing read-only query is additive on the wire. Previous unit
        // variants consume unknown fields with the locked serde implementation.
        #[derive(Deserialize)]
        #[serde(tag = "operation", rename_all = "snake_case")]
        enum PreviousRequest {
            ListFolderUploadOffers,
        }
        let old_query = r#"{"operation":"list_folder_upload_offers"}"#;
        let parsed: crate::protocol::Request = serde_json::from_str(old_query).unwrap();
        assert!(matches!(
            &parsed,
            crate::protocol::Request::ListFolderUploadOffers {
                supported_max_chunk_bytes: None,
                include_large_chunks: None
            }
        ));
        assert_eq!(serde_json::to_string(&parsed).unwrap(), old_query);
        let query = crate::protocol::Request::ListFolderUploadOffers {
            supported_max_chunk_bytes: Some(STREAM_CHUNK_BYTES),
            include_large_chunks: None,
        };
        let query_bytes = serde_json::to_vec(&query).unwrap();
        assert!(matches!(
            serde_json::from_slice::<PreviousRequest>(&query_bytes).unwrap(),
            PreviousRequest::ListFolderUploadOffers
        ));
        assert_eq!(
            serde_json::from_slice::<crate::protocol::Request>(&query_bytes).unwrap(),
            query
        );
        // Lock the immediately preceding numeric-query decoder as well as the unit variant.
        #[derive(Deserialize)]
        #[serde(tag = "operation", rename_all = "snake_case")]
        enum NumericRequest {
            ListFolderUploadOffers {
                supported_max_chunk_bytes: Option<u32>,
            },
        }
        assert_eq!(
            serde_json::to_string(&query).unwrap(),
            r#"{"operation":"list_folder_upload_offers","supported_max_chunk_bytes":32768}"#
        );
        let extended = crate::protocol::Request::ListFolderUploadOffers {
            supported_max_chunk_bytes: Some(STREAM_CHUNK_BYTES),
            include_large_chunks: Some(true),
        };
        let NumericRequest::ListFolderUploadOffers {
            supported_max_chunk_bytes,
        } = serde_json::from_slice(&serde_json::to_vec(&extended).unwrap()).unwrap();
        assert_eq!(supported_max_chunk_bytes, Some(STREAM_CHUNK_BYTES));
        assert!(validate_chunk_limit(LARGE_CHUNK_BYTES).is_err());
        assert!(UploadProfile::streaming_with_chunk_bytes(LARGE_CHUNK_BYTES).is_err());
        assert_eq!(
            serde_json::to_string(&larger_chunks).unwrap(),
            r#"{"kind":"stream_v2","limits":{"max_file_bytes":67108864,"max_receiving_bytes":67108864,"max_operations":8,"max_chunk_bytes":32768}}"#
        );
        let approval = UploadApproval::with_large_chunks();
        let alternate = UploadProfile::large_chunks();
        assert_eq!(approval.base(), larger_chunks);
        assert_eq!(
            approval.for_requested(&larger_chunks).unwrap(),
            larger_chunks
        );
        assert_eq!(approval.for_requested(&alternate).unwrap(), alternate);
        assert_eq!(
            approval.for_requested(&UploadProfile::LegacyV1).unwrap(),
            UploadProfile::LegacyV1
        );
        assert!(approval.for_requested(&streaming).is_err());
        assert!(larger_chunks.for_requested(&alternate).is_err());
        assert!(UploadApproval::single(alternate).is_err());
        assert!(UploadApproval::from_profiles(streaming, Some(alternate)).is_err());
        let mut forged = serde_json::to_value(approval).unwrap();
        forged["alternate"]["limits"]["max_file_bytes"] = serde_json::json!(MAX_FILE_BYTES);
        assert!(
            serde_json::from_value::<UploadApproval>(forged)
                .unwrap()
                .validate()
                .is_err()
        );
        let mut alternate_metadata = BTreeMap::new();
        alternate.bind_metadata(&mut alternate_metadata).unwrap();
        assert_eq!(
            UploadProfile::from_metadata(&alternate_metadata).unwrap(),
            alternate
        );
        let edge = Request {
            id: 4,
            command: Command::Chunk {
                operation: 1,
                offset: 0,
                bytes: vec![41; LARGE_CHUNK_BYTES as usize],
            },
        };
        assert!(edge.encode_for(&larger_chunks).is_err());
        let encoded = edge.encode_for(&alternate).unwrap();
        assert_eq!(encoded.len(), MAX_FRAME_BYTES);
        let mut decoder = Decoder::for_profile(alternate).unwrap();
        assert!(
            decoder
                .requests(&encoded[..encoded.len() - 1])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            decoder.requests(&encoded[encoded.len() - 1..]).unwrap(),
            vec![edge.clone()]
        );
        let mut oversized = edge;
        if let Command::Chunk { bytes, .. } = &mut oversized.command {
            bytes.push(0);
        }
        assert!(oversized.encode_for(&alternate).is_err());
        assert!(larger_caps.encode_for(&alternate).is_err());
    }
}
