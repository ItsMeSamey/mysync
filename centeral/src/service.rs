//! Authenticated local provider used by applications through `centeral-sdk`.

use blake2::{Blake2b512, Digest as Blake2Digest};
#[cfg(test)]
use centeral_sdk::protocol::FileEntry;
use centeral_sdk::protocol::{
    AccountRecord, AppRecord, ConnectionPolicy, ConnectionRequestRecord, ConnectionStatus,
    DeviceInvite, DevicePairingRequestRecord, DeviceRecord, Event, EventRecord, GroupMember,
    GroupRecord, GroupRole, LocalForwardRecord, NotificationRequest, Request, ResourceKey,
    ResourceKind, ResourceRecord, Response, SessionRecord, SessionStatus, SessionTransport, Target,
    TunnelRecord, TunnelTransport, validate_app_id, validate_protocol, validate_resource_id,
};
use centeral_sdk::{Handler, Server};
use chacha20poly1305::{
    Tag, XChaCha20Poly1305, XNonce,
    aead::{AeadInOut, KeyInit},
};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::Rng;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeSeed, SeqAccess, Visitor},
    ser::{SerializeMap, SerializeSeq, SerializeStruct},
};
use sha2::Sha256;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, watch};

use crate::backend::{BackendWorker, FileOperation, FileResult};

const MAX_SERVICE_REGISTRY_BYTES: usize = 512 * 1024 * 1024;
const ENCRYPTED_REGISTRY_V2_MAGIC: &[u8; 6] = b"CTRAL2";
const ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES: usize = 16;
const ENCRYPTED_REGISTRY_V2_CHUNK_BYTES: usize = 1024 * 1024;
const ENCRYPTED_REGISTRY_V2_TAG_BYTES: usize = 16;

fn xchacha_encrypt_detached(
    cipher: &XChaCha20Poly1305,
    nonce: &[u8; 24],
    aad: &[u8],
    buffer: &mut [u8],
) -> Result<Tag, chacha20poly1305::aead::Error> {
    let nonce = XNonce::from(*nonce);
    cipher.encrypt_inout_detached(&nonce, aad, buffer.into())
}

fn xchacha_decrypt_detached(
    cipher: &XChaCha20Poly1305,
    nonce: &[u8; 24],
    aad: &[u8],
    buffer: &mut [u8],
    tag: &[u8; 16],
) -> Result<(), chacha20poly1305::aead::Error> {
    let nonce = XNonce::from(*nonce);
    let tag = Tag::from(*tag);
    cipher.decrypt_inout_detached(&nonce, aad, buffer.into(), &tag)
}
const MAX_EVENTS_PER_APP: usize = 1_000;
const MAX_EVENT_BYTES_PER_APP: usize = 32 * 1024 * 1024;
const MAX_EVENT_BYTES_TOTAL: usize = MAX_SERVICE_REGISTRY_BYTES;
const MAX_EVENT_POLL: u32 = 1_000;
const MAX_EVENT_RESPONSE_BYTES: usize = 15 * 1024 * 1024;
const MAX_LIST_RESPONSE_BYTES: usize = 15 * 1024 * 1024;
const MAX_DATAGRAM: usize = 65_507;
const MAX_RELIABLE_PAYLOAD_CHUNK: usize = 3 * 1024 * 1024;
const MAX_TUNNEL_STREAM_CHUNK: usize = 64 * 1024;
const MAX_RELIABLE_RELAY_QUEUE: usize = 8;
const MAX_DATAGRAM_RELAY_QUEUE: usize = 64;
const MAX_ACTIVE_TUNNEL_RELAYS: usize = 1_024;
const MAX_CONNECTION_MESSAGE_BYTES: usize = 4 * 1024;
const MAX_CONTROL_TOKEN_BYTES: usize = 256;
const MAX_NOTIFICATION_TITLE_BYTES: usize = 512;
const MAX_NOTIFICATION_BODY_BYTES: usize = 16 * 1024;
const MAX_NOTIFICATION_TAG_BYTES: usize = 256;
const MAX_DISPLAY_NAME_BYTES: usize = 256;
const MAX_APP_PROTOCOLS: usize = 64;
const MAX_RESOURCE_METADATA_ENTRIES: usize = 128;
const MAX_RESOURCE_METADATA_BYTES: usize = 64 * 1024;
const MAX_RESOURCE_METADATA_KEY_BYTES: usize = 256;
const MAX_RESOURCE_METADATA_VALUE_BYTES: usize = 4 * 1024;
const MAX_TUNNEL_HOST_BYTES: usize = 255;
const MAX_ACCOUNT_GROUPS: usize = 4_096;
const MAX_GROUP_MEMBERS: usize = 4_096;
const MAX_GROUP_RESOURCES: usize = 4_096;
const MAX_TUNNEL_ACL_TARGETS: usize = 1_024;
const MAX_SESSION_METADATA_ENTRIES: usize = 64;
const MAX_SESSION_METADATA_BYTES: usize = 16 * 1024;
const MAX_SESSION_METADATA_KEY_BYTES: usize = 256;
const MAX_SESSION_METADATA_VALUE_BYTES: usize = 4 * 1024;
const MAX_SESSION_ID_BYTES: usize = 256;
const MAX_DURABLE_SESSIONS: usize = 16_384;
const MAX_SESSION_ROUTES: usize = MAX_GROUP_MEMBERS;
const MAX_REVISION_BYTES: usize = 256;
const MAX_REPLICATION_TOMBSTONES: usize = 65_536;
const MAX_DEVICE_NAME_BYTES: usize = 256;
const MAX_DEVICE_PLATFORM_BYTES: usize = 128;
const MAX_PAIRING_INVITE_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_PAIRING_INVITE_ENDPOINTS: usize = 32;
const MAX_PAIRING_INVITE_ENDPOINT_BYTES: usize = 128;
const MAX_ACCOUNT_DEVICES: usize = 256;
const MAX_REMOTE_ACCOUNT_TRANSPORTS: usize = MAX_ACCOUNT_DEVICES;
const MAX_PEER_ACCOUNT_MAPPINGS: usize = 32_768;
const MAX_PENDING_DEVICE_PAIRING_REQUESTS: usize = 64;
const MAX_ACTIVE_DEVICE_INVITES: usize = 64;
const MAX_PENDING_CONNECTION_REQUESTS: usize = 1_024;
const MAX_ACCOUNT_APPS: usize = 4_096;
const MAX_ACCOUNT_RESOURCES: usize = 16_384;
const MAX_PENDING_RESOURCE_DELETIONS: usize = MAX_ACCOUNT_RESOURCES;
const MAX_ACCOUNT_PEOPLE: usize = 16_384;
const MAX_ACCOUNT_TUNNELS: usize = 4_096;
const MAX_RESOURCE_MUTATION_BYTES: usize = centeral_core::protocol::MAX_FRAME_SIZE;
const MAX_RESOURCE_PATH_BYTES: usize = 4 * 1024;
const MAX_RESOURCE_FILE_PATHS: usize = 65_536;
const MAX_MESSAGE_PAYLOAD_BYTES: usize = 3 * 1024 * 1024;
const MAX_LOCAL_BINARY_PAYLOAD_BYTES: usize = 3 * 1024 * 1024;
const MAX_KV_KEY_BYTES: usize = 4 * 1024;
const MAX_PENDING_RESOURCE_MUTATIONS: usize = 8;
const MAX_PENDING_RESOURCE_MUTATION_BYTES: usize = 32 * 1024 * 1024;
const MAX_PENDING_RESOURCE_MUTATIONS_PER_PEER: usize = 2;
const MAX_CONCURRENT_PEER_SENDS: usize = 16;
const MAX_PEER_FRAME_SERIALIZATION_BYTES: usize = 64 * 1024 * 1024;
const RECONNECT_TOMBSTONE_BATCH: usize = 256;
const RECONNECT_FILE_PATH_BATCH: usize = 256;
const MAX_LEGACY_MUTATION_CLOCKS: usize = MAX_ACCOUNT_RESOURCES + MAX_PENDING_RESOURCE_DELETIONS;
const RESOURCE_MUTATION_ASSEMBLY_TTL_MS: u64 = 60_000;
const MAX_DEVICE_INVITE_LIFETIME_MS: u64 = 24 * 60 * 60 * 1_000;
const DEVICE_LAST_SEEN_PERSIST_INTERVAL_MS: u64 = 60_000;
const MAX_FILE_MUTATION_INTENTS: usize = 1_024;
const MAX_FILE_MUTATION_INTENT_BYTES: usize = 128 * 1024;
const FILE_MUTATION_INTENT_MAGIC: &[u8; 6] = b"CFMI01";
const FILE_MUTATION_INTENT_AAD: &[u8] = b"centeral-file-mutation-intent-v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredDeviceInvite {
    code_hash: String,
    expires_at: u64,
    #[serde(default)]
    code: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredDevicePairingRequest {
    id: String,
    device_name: String,
    platform: String,
    requested_at: u64,
    expires_at: u64,
    code_hash: String,
}

impl StoredDevicePairingRequest {
    fn public(&self) -> DevicePairingRequestRecord {
        DevicePairingRequestRecord {
            id: self.id.clone(),
            device_name: self.device_name.clone(),
            platform: self.platform.clone(),
            requested_at: self.requested_at,
            expires_at: self.expires_at,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "peer frames are serialized/deserialized directly; boxing the sync variant adds a heap allocation without changing the wire format"
)]
enum PeerFrame {
    AccountHello {
        account_public_key: String,
        device_id: String,
        device_name: String,
        platform: String,
        signature: String,
    },
    ConnectionRequest {
        message: Option<String>,
    },
    ConnectionDecision {
        accepted: bool,
    },
    ConnectionDecisionAck {
        accepted: bool,
    },
    Disconnect {
        #[serde(default)]
        id: String,
    },
    DisconnectAck {
        #[serde(default)]
        id: String,
    },
    GroupSync {
        group: GroupRecord,
        #[serde(default)]
        revision: String,
        #[serde(default)]
        resources: Vec<ResourceRecord>,
        #[serde(default)]
        resource_owners: BTreeMap<String, String>,
    },
    GroupDelete {
        group_id: String,
        #[serde(default)]
        revision: String,
    },
    DeviceSync {
        devices: Vec<DeviceRecord>,
    },
    AccountStateSync {
        #[serde(default)]
        revision: String,
        #[serde(default)]
        revisions: AccountStateRevisions,
        #[serde(default)]
        entities: AccountEntityRevisions,
        connection_policy: ConnectionPolicy,
        apps: Vec<AppRecord>,
        resources: Vec<ResourceRecord>,
        #[serde(default)]
        resource_owners: BTreeMap<String, String>,
        people: Vec<AccountRecord>,
        connection_requests: Vec<ConnectionRequestRecord>,
        #[serde(default)]
        pending_connection_decisions: BTreeMap<String, bool>,
        pending_disconnects: BTreeMap<String, String>,
        tunnels: Vec<TunnelRecord>,
    },
    ResourceMutation {
        group_id: String,
        resource: ResourceRecord,
        mutation_id: String,
        mutation: ResourceMutation,
    },
    ResourceMutationChunk {
        group_id: String,
        resource: ResourceRecord,
        mutation_id: String,
        kind: ResourceMutationChunkKind,
        index: u32,
        total: u32,
        bytes: Vec<u8>,
    },
    DevicePairRequest {
        code: String,
        device_name: String,
        platform: String,
    },
    DevicePairApproved {
        seed: Vec<u8>,
        devices: Vec<DeviceRecord>,
    },
    DevicePairDenied {
        reason: String,
    },
    DevicePairCommitted,
    Message {
        app_id: String,
        target: Target,
        protocol: String,
        payload: Vec<u8>,
    },
    SessionRequest {
        app_id: String,
        session: SessionRecord,
    },
    SessionState {
        app_id: String,
        session_id: String,
        status: SessionStatus,
    },
    SessionPayload {
        app_id: String,
        session_id: String,
        payload: Vec<u8>,
        datagram: bool,
    },
}

#[derive(Serialize)]
struct AccountStateFrameRef<'a> {
    frame: &'static str,
    revision: &'a str,
    revisions: &'a AccountStateRevisions,
    entities: &'a AccountEntityRevisions,
    connection_policy: &'a ConnectionPolicy,
    apps: &'a [AppRecord],
    resources: &'a [ResourceRecord],
    resource_owners: &'a BTreeMap<String, String>,
    people: &'a [AccountRecord],
    connection_requests: &'a [ConnectionRequestRecord],
    pending_connection_decisions: &'a BTreeMap<String, bool>,
    pending_disconnects: &'a BTreeMap<String, String>,
    tunnels: &'a [TunnelRecord],
}

impl<'a> AccountStateFrameRef<'a> {
    fn from_state(state: &'a ServiceState) -> Self {
        Self {
            frame: "account_state_sync",
            revision: &state.account_state_revision,
            revisions: &state.account_state_revisions,
            entities: &state.account_entity_revisions,
            connection_policy: &state.connection_policy,
            apps: &state.apps,
            resources: &state.resources,
            resource_owners: &state.resource_owners,
            people: &state.people,
            connection_requests: &state.connection_requests,
            pending_connection_decisions: &state.pending_connection_decisions,
            pending_disconnects: &state.pending_disconnects,
            tunnels: &state.tunnels,
        }
    }
}

struct GroupSyncFrameRef<'a> {
    frame: &'static str,
    group: &'a GroupRecord,
    revision: &'a str,
    state: &'a ServiceState,
    resource_keys: HashSet<(&'a str, &'a str)>,
}

struct GroupResourceRefs<'a, 'b> {
    resources: &'a [ResourceRecord],
    resource_keys: &'b HashSet<(&'a str, &'a str)>,
}

impl Serialize for GroupResourceRefs<'_, '_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let count = self
            .resources
            .iter()
            .filter(|resource| {
                self.resource_keys.contains(&(
                    resource.key.app_id.as_str(),
                    resource.key.resource_id.as_str(),
                ))
            })
            .count();
        let mut sequence = serializer.serialize_seq(Some(count))?;
        for resource in self.resources.iter().filter(|resource| {
            self.resource_keys.contains(&(
                resource.key.app_id.as_str(),
                resource.key.resource_id.as_str(),
            ))
        }) {
            sequence.serialize_element(resource)?;
        }
        sequence.end()
    }
}

struct GroupResourceOwnersRef<'a, 'b> {
    resource_owners: &'a BTreeMap<String, String>,
    resource_keys: &'b HashSet<(&'a str, &'a str)>,
}

impl Serialize for GroupResourceOwnersRef<'_, '_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let belongs_to_group = |entity_id: &str| {
            resource_entity_parts(entity_id)
                .is_some_and(|parts| self.resource_keys.contains(&parts))
        };
        let count = self
            .resource_owners
            .keys()
            .filter(|entity_id| belongs_to_group(entity_id))
            .count();
        let mut map = serializer.serialize_map(Some(count))?;
        for (entity_id, owner) in self
            .resource_owners
            .iter()
            .filter(|(entity_id, _)| belongs_to_group(entity_id))
        {
            map.serialize_entry(entity_id, owner)?;
        }
        map.end()
    }
}

impl Serialize for GroupSyncFrameRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut frame = serializer.serialize_struct("GroupSyncFrameRef", 5)?;
        frame.serialize_field("frame", self.frame)?;
        frame.serialize_field("group", self.group)?;
        frame.serialize_field("revision", self.revision)?;
        frame.serialize_field(
            "resources",
            &GroupResourceRefs {
                resources: &self.state.resources,
                resource_keys: &self.resource_keys,
            },
        )?;
        frame.serialize_field(
            "resource_owners",
            &GroupResourceOwnersRef {
                resource_owners: &self.state.resource_owners,
                resource_keys: &self.resource_keys,
            },
        )?;
        frame.end()
    }
}

#[derive(Serialize)]
struct ResourceMutationFrameRef<'a> {
    frame: &'static str,
    group_id: &'a str,
    resource: &'a ResourceRecord,
    mutation_id: &'a str,
    mutation: ResourceMutationRef<'a>,
}

#[derive(Serialize)]
struct MessageFrameRef<'a> {
    frame: &'static str,
    app_id: &'a str,
    target: &'a Target,
    protocol: &'a str,
    payload: &'a [u8],
}

#[derive(Serialize)]
struct ResourceMutationChunkFrameRef<'a> {
    frame: &'static str,
    group_id: &'a str,
    resource: &'a ResourceRecord,
    mutation_id: &'a str,
    kind: &'a ResourceMutationChunkKind,
    index: u32,
    total: u32,
    bytes: &'a [u8],
}

#[derive(Serialize)]
struct SessionPayloadFrameRef<'a> {
    frame: &'static str,
    app_id: &'a str,
    session_id: &'a str,
    payload: &'a [u8],
    datagram: bool,
}

impl<'a> GroupSyncFrameRef<'a> {
    fn from_state(state: &'a ServiceState, group: &'a GroupRecord) -> Self {
        Self {
            frame: "group_sync",
            group,
            revision: state
                .group_revisions
                .get(&group.id)
                .map(String::as_str)
                .unwrap_or_default(),
            state,
            resource_keys: group
                .resources
                .iter()
                .map(|key| (key.app_id.as_str(), key.resource_id.as_str()))
                .collect(),
        }
    }
}

struct SizeLimitedWriter {
    bytes: usize,
    limit: usize,
}

struct SizeLimitedVecWriter {
    bytes: Vec<u8>,
    limit: usize,
}

struct SizeLimitedIoWriter<W> {
    inner: W,
    bytes: usize,
    limit: usize,
}

impl<W> SizeLimitedIoWriter<W> {
    fn new(inner: W, limit: usize) -> Self {
        Self {
            inner,
            bytes: 0,
            limit,
        }
    }
}

fn encrypted_registry_v2_nonce(
    prefix: &[u8; ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES],
    index: u64,
) -> [u8; 24] {
    let mut nonce = [0_u8; 24];
    nonce[..ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES].copy_from_slice(prefix);
    nonce[ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES..].copy_from_slice(&index.to_be_bytes());
    nonce
}

fn encrypted_registry_v2_data_aad(index: u64, len: u32) -> Vec<u8> {
    let mut aad = Vec::with_capacity(32);
    aad.extend_from_slice(b"centeral-registry-v2-data");
    aad.extend_from_slice(&index.to_be_bytes());
    aad.extend_from_slice(&len.to_be_bytes());
    aad
}

fn encrypted_registry_v2_final_aad(chunk_count: u64, plaintext_bytes: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(40);
    aad.extend_from_slice(b"centeral-registry-v2-final");
    aad.extend_from_slice(&chunk_count.to_be_bytes());
    aad.extend_from_slice(&plaintext_bytes.to_be_bytes());
    aad
}

struct EncryptedRegistryV2Writer<W> {
    inner: W,
    cipher: XChaCha20Poly1305,
    nonce_prefix: [u8; ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES],
    chunk: Vec<u8>,
    chunk_index: u64,
    plaintext_bytes: u64,
    output_bytes: usize,
    limit: usize,
}

impl<W: Write> EncryptedRegistryV2Writer<W> {
    fn new(mut inner: W, key: &[u8; 32], limit: usize) -> std::io::Result<Self> {
        let nonce_prefix = rand::random::<[u8; ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES]>();
        let header_bytes = ENCRYPTED_REGISTRY_V2_MAGIC.len() + nonce_prefix.len();
        if header_bytes > limit {
            return Err(std::io::Error::other(
                "encrypted registry size limit exceeded",
            ));
        }
        inner.write_all(ENCRYPTED_REGISTRY_V2_MAGIC)?;
        inner.write_all(&nonce_prefix)?;
        Ok(Self {
            inner,
            cipher: XChaCha20Poly1305::new(key.into()),
            nonce_prefix,
            chunk: Vec::with_capacity(ENCRYPTED_REGISTRY_V2_CHUNK_BYTES),
            chunk_index: 0,
            plaintext_bytes: 0,
            output_bytes: header_bytes,
            limit,
        })
    }

    fn write_output(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let projected = self
            .output_bytes
            .checked_add(bytes.len())
            .ok_or_else(|| std::io::Error::other("encrypted registry size overflow"))?;
        if projected > self.limit {
            return Err(std::io::Error::other(
                "encrypted registry size limit exceeded",
            ));
        }
        self.inner.write_all(bytes)?;
        self.output_bytes = projected;
        Ok(())
    }

    fn flush_chunk(&mut self) -> std::io::Result<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        let len = u32::try_from(self.chunk.len())
            .map_err(|_| std::io::Error::other("encrypted registry chunk is too large"))?;
        let nonce = encrypted_registry_v2_nonce(&self.nonce_prefix, self.chunk_index);
        let aad = encrypted_registry_v2_data_aad(self.chunk_index, len);
        let tag = xchacha_encrypt_detached(&self.cipher, &nonce, &aad, &mut self.chunk)
            .map_err(|_| std::io::Error::other("encrypt service registry chunk"))?;
        let frame_bytes = 4usize
            .checked_add(ENCRYPTED_REGISTRY_V2_TAG_BYTES)
            .and_then(|bytes| bytes.checked_add(self.chunk.len()))
            .ok_or_else(|| std::io::Error::other("encrypted registry size overflow"))?;
        if self.output_bytes.saturating_add(frame_bytes) > self.limit {
            return Err(std::io::Error::other(
                "encrypted registry size limit exceeded",
            ));
        }
        self.write_output(&len.to_be_bytes())?;
        self.write_output(tag.as_slice())?;
        let encrypted = std::mem::take(&mut self.chunk);
        self.write_output(&encrypted)?;
        self.chunk = encrypted;
        self.chunk.clear();
        self.chunk_index = self
            .chunk_index
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("encrypted registry chunk counter overflow"))?;
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<W> {
        self.flush_chunk()?;
        let nonce = encrypted_registry_v2_nonce(&self.nonce_prefix, self.chunk_index);
        let aad = encrypted_registry_v2_final_aad(self.chunk_index, self.plaintext_bytes);
        let mut empty = [];
        let tag = xchacha_encrypt_detached(&self.cipher, &nonce, &aad, &mut empty)
            .map_err(|_| std::io::Error::other("encrypt service registry final marker"))?;
        self.write_output(&0_u32.to_be_bytes())?;
        self.write_output(tag.as_slice())?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for EncryptedRegistryV2Writer<W> {
    fn write(&mut self, mut buffer: &[u8]) -> std::io::Result<usize> {
        let original_len = buffer.len();
        self.plaintext_bytes = self
            .plaintext_bytes
            .checked_add(original_len as u64)
            .ok_or_else(|| std::io::Error::other("registry plaintext size overflow"))?;
        while !buffer.is_empty() {
            let available = ENCRYPTED_REGISTRY_V2_CHUNK_BYTES - self.chunk.len();
            let take = available.min(buffer.len());
            self.chunk.extend_from_slice(&buffer[..take]);
            buffer = &buffer[take..];
            if self.chunk.len() == ENCRYPTED_REGISTRY_V2_CHUNK_BYTES {
                self.flush_chunk()?;
            }
        }
        Ok(original_len)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct EncryptedRegistryV2Reader<R> {
    inner: R,
    cipher: XChaCha20Poly1305,
    nonce_prefix: [u8; ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES],
    chunk: Vec<u8>,
    offset: usize,
    chunk_index: u64,
    plaintext_bytes: u64,
    finished: bool,
}

impl<R: Read> EncryptedRegistryV2Reader<R> {
    fn new(
        inner: R,
        key: &[u8; 32],
        nonce_prefix: [u8; ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES],
    ) -> Self {
        Self {
            inner,
            cipher: XChaCha20Poly1305::new(key.into()),
            nonce_prefix,
            chunk: Vec::new(),
            offset: 0,
            chunk_index: 0,
            plaintext_bytes: 0,
            finished: false,
        }
    }

    fn read_exact_or_truncated(inner: &mut R, bytes: &mut [u8]) -> std::io::Result<()> {
        inner.read_exact(bytes).map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "encrypted service registry is truncated",
                )
            } else {
                error
            }
        })
    }

    fn load_next_chunk(&mut self) -> std::io::Result<()> {
        let mut len_bytes = [0_u8; 4];
        Self::read_exact_or_truncated(&mut self.inner, &mut len_bytes)?;
        let len = u32::from_be_bytes(len_bytes);
        let mut tag = [0_u8; ENCRYPTED_REGISTRY_V2_TAG_BYTES];
        Self::read_exact_or_truncated(&mut self.inner, &mut tag)?;
        let nonce = encrypted_registry_v2_nonce(&self.nonce_prefix, self.chunk_index);
        if len == 0 {
            let aad = encrypted_registry_v2_final_aad(self.chunk_index, self.plaintext_bytes);
            let mut empty = [];
            xchacha_decrypt_detached(&self.cipher, &nonce, &aad, &mut empty, &tag).map_err(
                |_| {
                    std::io::Error::other(
                        "decrypt service registry: invalid account key or corrupted final marker",
                    )
                },
            )?;
            let mut trailing = [0_u8; 1];
            if self.inner.read(&mut trailing)? != 0 {
                return Err(std::io::Error::other(
                    "encrypted service registry has trailing data",
                ));
            }
            self.finished = true;
            self.chunk.clear();
            self.offset = 0;
            return Ok(());
        }
        let len = len as usize;
        if len > ENCRYPTED_REGISTRY_V2_CHUNK_BYTES {
            return Err(std::io::Error::other(
                "encrypted service registry chunk exceeds limit",
            ));
        }
        self.chunk.resize(len, 0);
        Self::read_exact_or_truncated(&mut self.inner, &mut self.chunk)?;
        let aad = encrypted_registry_v2_data_aad(self.chunk_index, len as u32);
        xchacha_decrypt_detached(&self.cipher, &nonce, &aad, &mut self.chunk, &tag).map_err(
            |_| {
                std::io::Error::other(
                    "decrypt service registry: invalid account key or corrupted chunk",
                )
            },
        )?;
        self.plaintext_bytes = self
            .plaintext_bytes
            .checked_add(len as u64)
            .ok_or_else(|| std::io::Error::other("registry plaintext size overflow"))?;
        self.chunk_index = self
            .chunk_index
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("encrypted registry chunk counter overflow"))?;
        self.offset = 0;
        Ok(())
    }
}

impl<R: Read> Read for EncryptedRegistryV2Reader<R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            if self.offset < self.chunk.len() {
                let count = (self.chunk.len() - self.offset).min(output.len());
                output[..count].copy_from_slice(&self.chunk[self.offset..self.offset + count]);
                self.offset += count;
                return Ok(count);
            }
            if self.finished {
                return Ok(0);
            }
            self.load_next_chunk()?;
        }
    }
}

impl SizeLimitedVecWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    fn with_prefix(limit: usize, prefix: &[u8]) -> Result<Self, String> {
        if prefix.len() > limit {
            return Err("serialized size limit exceeded".to_string());
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(prefix.len())
            .map_err(|error| error.to_string())?;
        bytes.extend_from_slice(prefix);
        Ok(Self { bytes, limit })
    }

    fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for SizeLimitedVecWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let projected = self
            .bytes
            .len()
            .checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::other("serialized size overflow"))?;
        if projected > self.limit {
            return Err(std::io::Error::other("serialized size limit exceeded"));
        }
        if projected > self.bytes.capacity() {
            // serde_json commonly emits many small writes. Reserving exactly each
            // fragment can turn a large registry/frame serialization into repeated
            // realloc-and-copy growth. Grow geometrically, but cap the requested
            // capacity at the same hard serialized-size limit.
            let target_capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(4 * 1024)
                .max(projected)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(target_capacity.saturating_sub(self.bytes.len()))
                .map_err(|error| std::io::Error::other(error.to_string()))?;
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<W: Write> Write for SizeLimitedIoWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let projected = self
            .bytes
            .checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::other("serialized size overflow"))?;
        if projected > self.limit {
            return Err(std::io::Error::other("serialized size limit exceeded"));
        }
        let written = self.inner.write(buffer)?;
        self.bytes = self
            .bytes
            .checked_add(written)
            .ok_or_else(|| std::io::Error::other("serialized size overflow"))?;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Write for SizeLimitedWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let projected = self
            .bytes
            .checked_add(buffer.len())
            .ok_or_else(|| std::io::Error::other("serialized size overflow"))?;
        if projected > self.limit {
            return Err(std::io::Error::other("serialized size limit exceeded"));
        }
        self.bytes = projected;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_size_with_limit(value: &impl Serialize, limit: usize) -> Result<usize, String> {
    let mut writer = SizeLimitedWriter { bytes: 0, limit };
    serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
    Ok(writer.bytes)
}

fn serialize_with_limit(value: &impl Serialize, limit: usize) -> Result<Vec<u8>, String> {
    let mut writer = SizeLimitedVecWriter::new(limit);
    serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
    Ok(writer.into_inner())
}

fn serialize_with_prefix_limit(
    value: &impl Serialize,
    prefix: &[u8],
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut writer = SizeLimitedVecWriter::with_prefix(limit, prefix)?;
    serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
    Ok(writer.into_inner())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResourceMutation {
    CoreBlock { block: Vec<u8> },
    FilePut { path: String, bytes: Vec<u8> },
    FileDelete { path: String },
}

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResourceMutationRef<'a> {
    CoreBlock { block: &'a [u8] },
    FilePut { path: &'a str, bytes: &'a [u8] },
    FileDelete { path: &'a str },
}

impl<'a> From<&'a ResourceMutation> for ResourceMutationRef<'a> {
    fn from(mutation: &'a ResourceMutation) -> Self {
        match mutation {
            ResourceMutation::CoreBlock { block } => Self::CoreBlock { block },
            ResourceMutation::FilePut { path, bytes } => Self::FilePut { path, bytes },
            ResourceMutation::FileDelete { path } => Self::FileDelete { path },
        }
    }
}

enum LocalFileMutation {
    Put { path: String, bytes: Arc<Vec<u8>> },
    Delete { path: String },
}

impl LocalFileMutation {
    fn path(&self) -> &str {
        match self {
            Self::Put { path, .. } | Self::Delete { path } => path,
        }
    }

    fn as_resource_ref(&self) -> ResourceMutationRef<'_> {
        match self {
            Self::Put { path, bytes } => ResourceMutationRef::FilePut {
                path,
                bytes: bytes.as_slice(),
            },
            Self::Delete { path } => ResourceMutationRef::FileDelete { path },
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum FileMutationIntentOperation {
    Put { content_sha256: String, size: u64 },
    Delete,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
enum FileMutationBootstrapGuard {
    Account {
        #[serde(default, alias = "revision")]
        resource_tombstone_revision: String,
    },
    Group {
        group_id: String,
        revision: String,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct FileMutationIntent {
    resource: ResourceRecord,
    path: String,
    mutation_id: String,
    operation: FileMutationIntentOperation,
    #[serde(default)]
    owner_to_insert: Option<String>,
    resource_was_present: bool,
    #[serde(default)]
    bootstrap_guard: Option<FileMutationBootstrapGuard>,
    #[serde(default)]
    emit_resource_event: bool,
}

struct FileMutationIntentHandle {
    path: PathBuf,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum ResourceMutationChunkKind {
    CoreBlock,
    FilePut { path: String },
}

struct PendingResourceMutation {
    group_id: String,
    resource: ResourceRecord,
    kind: ResourceMutationChunkKind,
    total: u32,
    chunks: Vec<Option<Vec<u8>>>,
    received_bytes: usize,
    updated_at: u64,
}

struct ResourceMutationFlightGuard {
    in_flight: Arc<std::sync::Mutex<HashSet<(String, String)>>>,
    key: (String, String),
}

impl ResourceMutationFlightGuard {
    fn acquire(
        in_flight: Arc<std::sync::Mutex<HashSet<(String, String)>>>,
        key: (String, String),
    ) -> Option<Self> {
        let mut entries = in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !entries.insert(key.clone()) {
            return None;
        }
        drop(entries);
        Some(Self { in_flight, key })
    }
}

impl Drop for ResourceMutationFlightGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AccountStateRevisions {
    #[serde(default)]
    connection_policy: String,
    #[serde(default)]
    apps: String,
    #[serde(default)]
    resources: String,
    #[serde(default)]
    people: String,
    #[serde(default)]
    connection_requests: String,
    #[serde(default)]
    pending_connection_decisions: String,
    #[serde(default)]
    pending_disconnects: String,
    #[serde(default)]
    tunnels: String,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AccountEntityRevisions {
    #[serde(default)]
    apps: BTreeMap<String, String>,
    #[serde(default)]
    app_tombstones: BTreeMap<String, String>,
    #[serde(default)]
    resources: BTreeMap<String, String>,
    #[serde(default)]
    resource_tombstones: BTreeMap<String, String>,
    #[serde(default)]
    people: BTreeMap<String, String>,
    #[serde(default)]
    people_tombstones: BTreeMap<String, String>,
    #[serde(default)]
    connection_requests: BTreeMap<String, String>,
    #[serde(default)]
    connection_request_tombstones: BTreeMap<String, String>,
    #[serde(default)]
    pending_connection_decisions: BTreeMap<String, String>,
    #[serde(default)]
    pending_connection_decision_tombstones: BTreeMap<String, String>,
    #[serde(default)]
    pending_disconnects: BTreeMap<String, String>,
    #[serde(default)]
    pending_disconnect_tombstones: BTreeMap<String, String>,
    #[serde(default)]
    tunnels: BTreeMap<String, String>,
    #[serde(default)]
    tunnel_tombstones: BTreeMap<String, String>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AccountEntityFingerprints {
    #[serde(default)]
    apps: BTreeMap<String, String>,
    #[serde(default)]
    resources: BTreeMap<String, String>,
    #[serde(default)]
    people: BTreeMap<String, String>,
    #[serde(default)]
    connection_requests: BTreeMap<String, String>,
    #[serde(default)]
    pending_connection_decisions: BTreeMap<String, String>,
    #[serde(default)]
    pending_disconnects: BTreeMap<String, String>,
    #[serde(default)]
    tunnels: BTreeMap<String, String>,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AccountStateFingerprints {
    #[serde(default)]
    connection_policy: String,
    #[serde(default)]
    apps: String,
    #[serde(default)]
    resources: String,
    #[serde(default)]
    people: String,
    #[serde(default)]
    connection_requests: String,
    #[serde(default)]
    pending_connection_decisions: String,
    #[serde(default)]
    pending_disconnects: String,
    #[serde(default)]
    tunnels: String,
}

#[derive(Clone, Copy, Default)]
struct AccountStateSyncChangeMask {
    connection_policy: bool,
    apps: bool,
    resources: bool,
    resource_owners: bool,
    people: bool,
    connection_requests: bool,
    pending_connection_decisions: bool,
    pending_disconnects: bool,
    tunnels: bool,
}

impl AccountStateSyncChangeMask {
    fn any(self) -> bool {
        self.connection_policy
            || self.apps
            || self.resources
            || self.resource_owners
            || self.people
            || self.connection_requests
            || self.pending_connection_decisions
            || self.pending_disconnects
            || self.tunnels
    }

    fn resource_revision_changed(self) -> bool {
        self.resources || self.resource_owners
    }
}

struct AccountRevisionRollback {
    account_state_revision: String,
    next_mutation_sequence: u64,
    state_revisions: AccountStateRevisions,
    state_fingerprints: AccountStateFingerprints,
    apps: AccountEntityMetadataRollback,
    resources: AccountEntityMetadataRollback,
    people: AccountEntityMetadataRollback,
    connection_requests: AccountEntityMetadataRollback,
    pending_connection_decisions: AccountEntityMetadataRollback,
    pending_disconnects: AccountEntityMetadataRollback,
    tunnels: AccountEntityMetadataRollback,
}

impl AccountRevisionRollback {
    fn snapshot(state: &ServiceState, _mask: AccountStateSyncChangeMask) -> Self {
        Self {
            account_state_revision: state.account_state_revision.clone(),
            next_mutation_sequence: state.next_mutation_sequence,
            state_revisions: state.account_state_revisions.clone(),
            state_fingerprints: state.account_state_fingerprints.clone(),
            apps: AccountEntityMetadataRollback::default(),
            resources: AccountEntityMetadataRollback::default(),
            people: AccountEntityMetadataRollback::default(),
            connection_requests: AccountEntityMetadataRollback::default(),
            pending_connection_decisions: AccountEntityMetadataRollback::default(),
            pending_disconnects: AccountEntityMetadataRollback::default(),
            tunnels: AccountEntityMetadataRollback::default(),
        }
    }

    fn restore(self, state: &mut ServiceState) {
        state.account_state_revision = self.account_state_revision;
        state.next_mutation_sequence = self.next_mutation_sequence;
        state.account_state_revisions = self.state_revisions;
        state.account_state_fingerprints = self.state_fingerprints;
        self.apps.restore(
            &mut state.account_entity_revisions.apps,
            &mut state.account_entity_revisions.app_tombstones,
            &mut state.account_entity_fingerprints.apps,
        );
        self.resources.restore(
            &mut state.account_entity_revisions.resources,
            &mut state.account_entity_revisions.resource_tombstones,
            &mut state.account_entity_fingerprints.resources,
        );
        self.people.restore(
            &mut state.account_entity_revisions.people,
            &mut state.account_entity_revisions.people_tombstones,
            &mut state.account_entity_fingerprints.people,
        );
        self.connection_requests.restore(
            &mut state.account_entity_revisions.connection_requests,
            &mut state.account_entity_revisions.connection_request_tombstones,
            &mut state.account_entity_fingerprints.connection_requests,
        );
        self.pending_connection_decisions.restore(
            &mut state.account_entity_revisions.pending_connection_decisions,
            &mut state
                .account_entity_revisions
                .pending_connection_decision_tombstones,
            &mut state
                .account_entity_fingerprints
                .pending_connection_decisions,
        );
        self.pending_disconnects.restore(
            &mut state.account_entity_revisions.pending_disconnects,
            &mut state.account_entity_revisions.pending_disconnect_tombstones,
            &mut state.account_entity_fingerprints.pending_disconnects,
        );
        self.tunnels.restore(
            &mut state.account_entity_revisions.tunnels,
            &mut state.account_entity_revisions.tunnel_tombstones,
            &mut state.account_entity_fingerprints.tunnels,
        );
    }

    fn restore_from(&self, state: &mut ServiceState) {
        state.account_state_revision = self.account_state_revision.clone();
        state.next_mutation_sequence = self.next_mutation_sequence;
        state.account_state_revisions = self.state_revisions.clone();
        state.account_state_fingerprints = self.state_fingerprints.clone();
        self.apps.restore_from(
            &mut state.account_entity_revisions.apps,
            &mut state.account_entity_revisions.app_tombstones,
            &mut state.account_entity_fingerprints.apps,
        );
        self.resources.restore_from(
            &mut state.account_entity_revisions.resources,
            &mut state.account_entity_revisions.resource_tombstones,
            &mut state.account_entity_fingerprints.resources,
        );
        self.people.restore_from(
            &mut state.account_entity_revisions.people,
            &mut state.account_entity_revisions.people_tombstones,
            &mut state.account_entity_fingerprints.people,
        );
        self.connection_requests.restore_from(
            &mut state.account_entity_revisions.connection_requests,
            &mut state.account_entity_revisions.connection_request_tombstones,
            &mut state.account_entity_fingerprints.connection_requests,
        );
        self.pending_connection_decisions.restore_from(
            &mut state.account_entity_revisions.pending_connection_decisions,
            &mut state
                .account_entity_revisions
                .pending_connection_decision_tombstones,
            &mut state
                .account_entity_fingerprints
                .pending_connection_decisions,
        );
        self.pending_disconnects.restore_from(
            &mut state.account_entity_revisions.pending_disconnects,
            &mut state.account_entity_revisions.pending_disconnect_tombstones,
            &mut state.account_entity_fingerprints.pending_disconnects,
        );
        self.tunnels.restore_from(
            &mut state.account_entity_revisions.tunnels,
            &mut state.account_entity_revisions.tunnel_tombstones,
            &mut state.account_entity_fingerprints.tunnels,
        );
    }
}

#[derive(Default)]
struct AccountSyncTouchedEntities {
    apps: BTreeSet<String>,
    resources: BTreeSet<String>,
    resource_owners: BTreeSet<String>,
    people: BTreeSet<String>,
    connection_requests: BTreeSet<String>,
    pending_connection_decisions: BTreeSet<String>,
    pending_disconnects: BTreeSet<String>,
    tunnels: BTreeSet<String>,
}

enum AccountVecSectionRollback<T> {
    Full(Vec<T>),
    Delta {
        entries: Vec<(String, Option<(usize, T)>)>,
    },
}

impl<T: Clone> AccountVecSectionRollback<T> {
    fn snapshot<F>(local: &[T], touched: &BTreeSet<String>, explicit_metadata: bool, key: F) -> Self
    where
        F: for<'a> Fn(&'a T) -> Cow<'a, str>,
    {
        if !explicit_metadata {
            return Self::Full(local.to_vec());
        }
        let mut entries = touched
            .iter()
            .cloned()
            .map(|id| (id, None))
            .collect::<BTreeMap<_, _>>();
        for (index, item) in local.iter().enumerate() {
            let id = key(item);
            if let Some(previous) = entries.get_mut(id.as_ref()) {
                *previous = Some((index, item.clone()));
            }
        }
        Self::Delta {
            entries: entries.into_iter().collect(),
        }
    }

    fn for_each_previous(&self, mut visit: impl FnMut(&T)) {
        match self {
            Self::Full(previous) => {
                for item in previous {
                    visit(item);
                }
            }
            Self::Delta { entries } => {
                for (_, previous) in entries {
                    if let Some((_, item)) = previous {
                        visit(item);
                    }
                }
            }
        }
    }

    fn previous_count(&self) -> usize {
        match self {
            Self::Full(previous) => previous.len(),
            Self::Delta { entries } => entries
                .iter()
                .filter(|(_, previous)| previous.is_some())
                .count(),
        }
    }

    fn restore<F>(self, local: &mut Vec<T>, key: F)
    where
        F: for<'a> Fn(&'a T) -> Cow<'a, str>,
    {
        match self {
            Self::Full(previous) => *local = previous,
            Self::Delta { entries } => {
                // Delta entries originate from a BTreeMap and are already sorted by
                // entity id. Use that ordering directly instead of allocating a second
                // HashSet solely to remove touched records before restoration.
                local.retain(|item| {
                    let id = key(item);
                    entries
                        .binary_search_by(|(candidate, _)| candidate.as_str().cmp(id.as_ref()))
                        .is_err()
                });

                let mut previous = entries
                    .into_iter()
                    .filter_map(|(_, previous)| previous)
                    .collect::<Vec<_>>();
                previous.sort_unstable_by_key(|(index, _)| *index);
                for (index, item) in previous {
                    local.insert(index.min(local.len()), item);
                }
            }
        }
    }
}

#[derive(Default)]
struct AccountMapSectionRollback<V> {
    entries: Vec<(String, Option<V>)>,
}

impl<V: Clone> AccountMapSectionRollback<V> {
    fn snapshot(local: &BTreeMap<String, V>, touched: &BTreeSet<String>) -> Self {
        Self {
            entries: touched
                .iter()
                .map(|id| (id.clone(), local.get(id).cloned()))
                .collect(),
        }
    }

    fn restore(self, local: &mut BTreeMap<String, V>) {
        for (id, previous) in self.entries {
            match previous {
                Some(value) => {
                    local.insert(id, value);
                }
                None => {
                    local.remove(&id);
                }
            }
        }
    }
}

struct AccountEntityMetadataEntryRollback {
    id: String,
    revision: Option<String>,
    tombstone: Option<String>,
    fingerprint: Option<String>,
}

#[derive(Default)]
struct AccountEntityMetadataRollback {
    entries: Vec<AccountEntityMetadataEntryRollback>,
}

impl AccountEntityMetadataRollback {
    fn snapshot_entry(
        &mut self,
        id: &str,
        revisions: &BTreeMap<String, String>,
        tombstones: &BTreeMap<String, String>,
        fingerprints: &BTreeMap<String, String>,
    ) {
        self.entries.push(AccountEntityMetadataEntryRollback {
            id: id.to_string(),
            revision: revisions.get(id).cloned(),
            tombstone: tombstones.get(id).cloned(),
            fingerprint: fingerprints.get(id).cloned(),
        });
    }

    fn snapshot(
        ids: &BTreeSet<String>,
        revisions: &BTreeMap<String, String>,
        tombstones: &BTreeMap<String, String>,
        fingerprints: &BTreeMap<String, String>,
    ) -> Self {
        Self {
            entries: ids
                .iter()
                .map(|id| AccountEntityMetadataEntryRollback {
                    id: id.clone(),
                    revision: revisions.get(id).cloned(),
                    tombstone: tombstones.get(id).cloned(),
                    fingerprint: fingerprints.get(id).cloned(),
                })
                .collect(),
        }
    }

    fn restore_from(
        &self,
        revisions: &mut BTreeMap<String, String>,
        tombstones: &mut BTreeMap<String, String>,
        fingerprints: &mut BTreeMap<String, String>,
    ) {
        for entry in &self.entries {
            match &entry.revision {
                Some(value) => {
                    revisions.insert(entry.id.clone(), value.clone());
                }
                None => {
                    revisions.remove(&entry.id);
                }
            }
            match &entry.tombstone {
                Some(value) => {
                    tombstones.insert(entry.id.clone(), value.clone());
                }
                None => {
                    tombstones.remove(&entry.id);
                }
            }
            match &entry.fingerprint {
                Some(value) => {
                    fingerprints.insert(entry.id.clone(), value.clone());
                }
                None => {
                    fingerprints.remove(&entry.id);
                }
            }
        }
    }

    fn restore(
        self,
        revisions: &mut BTreeMap<String, String>,
        tombstones: &mut BTreeMap<String, String>,
        fingerprints: &mut BTreeMap<String, String>,
    ) {
        for entry in self.entries {
            match entry.revision {
                Some(value) => {
                    revisions.insert(entry.id.clone(), value);
                }
                None => {
                    revisions.remove(&entry.id);
                }
            }
            match entry.tombstone {
                Some(value) => {
                    tombstones.insert(entry.id.clone(), value);
                }
                None => {
                    tombstones.remove(&entry.id);
                }
            }
            match entry.fingerprint {
                Some(value) => {
                    fingerprints.insert(entry.id, value);
                }
                None => {
                    fingerprints.remove(&entry.id);
                }
            }
        }
    }
}

struct AccountSyncRevisionRollback {
    account_state_revision: String,
    next_mutation_sequence: u64,
    state_revisions: AccountStateRevisions,
    state_fingerprints: AccountStateFingerprints,
    apps: AccountEntityMetadataRollback,
    resources: AccountEntityMetadataRollback,
    people: AccountEntityMetadataRollback,
    connection_requests: AccountEntityMetadataRollback,
    pending_connection_decisions: AccountEntityMetadataRollback,
    pending_disconnects: AccountEntityMetadataRollback,
    tunnels: AccountEntityMetadataRollback,
}

impl AccountSyncRevisionRollback {
    fn snapshot(state: &ServiceState, touched: &AccountSyncTouchedEntities) -> Self {
        Self {
            account_state_revision: state.account_state_revision.clone(),
            next_mutation_sequence: state.next_mutation_sequence,
            state_revisions: state.account_state_revisions.clone(),
            state_fingerprints: state.account_state_fingerprints.clone(),
            apps: AccountEntityMetadataRollback::snapshot(
                &touched.apps,
                &state.account_entity_revisions.apps,
                &state.account_entity_revisions.app_tombstones,
                &state.account_entity_fingerprints.apps,
            ),
            resources: AccountEntityMetadataRollback::snapshot(
                &touched.resources,
                &state.account_entity_revisions.resources,
                &state.account_entity_revisions.resource_tombstones,
                &state.account_entity_fingerprints.resources,
            ),
            people: AccountEntityMetadataRollback::snapshot(
                &touched.people,
                &state.account_entity_revisions.people,
                &state.account_entity_revisions.people_tombstones,
                &state.account_entity_fingerprints.people,
            ),
            connection_requests: AccountEntityMetadataRollback::snapshot(
                &touched.connection_requests,
                &state.account_entity_revisions.connection_requests,
                &state.account_entity_revisions.connection_request_tombstones,
                &state.account_entity_fingerprints.connection_requests,
            ),
            pending_connection_decisions: AccountEntityMetadataRollback::snapshot(
                &touched.pending_connection_decisions,
                &state.account_entity_revisions.pending_connection_decisions,
                &state
                    .account_entity_revisions
                    .pending_connection_decision_tombstones,
                &state
                    .account_entity_fingerprints
                    .pending_connection_decisions,
            ),
            pending_disconnects: AccountEntityMetadataRollback::snapshot(
                &touched.pending_disconnects,
                &state.account_entity_revisions.pending_disconnects,
                &state.account_entity_revisions.pending_disconnect_tombstones,
                &state.account_entity_fingerprints.pending_disconnects,
            ),
            tunnels: AccountEntityMetadataRollback::snapshot(
                &touched.tunnels,
                &state.account_entity_revisions.tunnels,
                &state.account_entity_revisions.tunnel_tombstones,
                &state.account_entity_fingerprints.tunnels,
            ),
        }
    }

    fn restore(self, state: &mut ServiceState) {
        state.account_state_revision = self.account_state_revision;
        state.next_mutation_sequence = self.next_mutation_sequence;
        state.account_state_revisions = self.state_revisions;
        state.account_state_fingerprints = self.state_fingerprints;
        self.apps.restore(
            &mut state.account_entity_revisions.apps,
            &mut state.account_entity_revisions.app_tombstones,
            &mut state.account_entity_fingerprints.apps,
        );
        self.resources.restore(
            &mut state.account_entity_revisions.resources,
            &mut state.account_entity_revisions.resource_tombstones,
            &mut state.account_entity_fingerprints.resources,
        );
        self.people.restore(
            &mut state.account_entity_revisions.people,
            &mut state.account_entity_revisions.people_tombstones,
            &mut state.account_entity_fingerprints.people,
        );
        self.connection_requests.restore(
            &mut state.account_entity_revisions.connection_requests,
            &mut state.account_entity_revisions.connection_request_tombstones,
            &mut state.account_entity_fingerprints.connection_requests,
        );
        self.pending_connection_decisions.restore(
            &mut state.account_entity_revisions.pending_connection_decisions,
            &mut state
                .account_entity_revisions
                .pending_connection_decision_tombstones,
            &mut state
                .account_entity_fingerprints
                .pending_connection_decisions,
        );
        self.pending_disconnects.restore(
            &mut state.account_entity_revisions.pending_disconnects,
            &mut state.account_entity_revisions.pending_disconnect_tombstones,
            &mut state.account_entity_fingerprints.pending_disconnects,
        );
        self.tunnels.restore(
            &mut state.account_entity_revisions.tunnels,
            &mut state.account_entity_revisions.tunnel_tombstones,
            &mut state.account_entity_fingerprints.tunnels,
        );
    }
}

struct AccountStateSyncRollback {
    connection_policy: Option<ConnectionPolicy>,
    apps: Option<AccountVecSectionRollback<AppRecord>>,
    resources: Option<AccountVecSectionRollback<ResourceRecord>>,
    resource_owners: Option<AccountMapSectionRollback<String>>,
    people: Option<AccountVecSectionRollback<AccountRecord>>,
    connection_requests: Option<AccountVecSectionRollback<ConnectionRequestRecord>>,
    pending_connection_decisions: Option<AccountMapSectionRollback<bool>>,
    pending_disconnects: Option<AccountMapSectionRollback<String>>,
    tunnels: Option<AccountVecSectionRollback<TunnelRecord>>,
    revisions: AccountSyncRevisionRollback,
}

impl AccountStateSyncRollback {
    fn snapshot(
        state: &ServiceState,
        mask: AccountStateSyncChangeMask,
        touched: &AccountSyncTouchedEntities,
        entities: &AccountEntityRevisions,
    ) -> Self {
        Self {
            connection_policy: mask.connection_policy.then_some(state.connection_policy),
            apps: mask.apps.then(|| {
                AccountVecSectionRollback::snapshot(
                    &state.apps,
                    &touched.apps,
                    !entities.apps.is_empty() || !entities.app_tombstones.is_empty(),
                    |item| Cow::Borrowed(item.id.as_str()),
                )
            }),
            resources: mask.resources.then(|| {
                AccountVecSectionRollback::snapshot(
                    &state.resources,
                    &touched.resources,
                    !entities.resources.is_empty() || !entities.resource_tombstones.is_empty(),
                    |item| Cow::Owned(resource_entity_id(&item.key)),
                )
            }),
            resource_owners: mask.resource_owners.then(|| {
                AccountMapSectionRollback::snapshot(
                    &state.resource_owners,
                    &touched.resource_owners,
                )
            }),
            people: mask.people.then(|| {
                AccountVecSectionRollback::snapshot(
                    &state.people,
                    &touched.people,
                    !entities.people.is_empty() || !entities.people_tombstones.is_empty(),
                    |item| Cow::Borrowed(item.public_key.as_str()),
                )
            }),
            connection_requests: mask.connection_requests.then(|| {
                AccountVecSectionRollback::snapshot(
                    &state.connection_requests,
                    &touched.connection_requests,
                    !entities.connection_requests.is_empty()
                        || !entities.connection_request_tombstones.is_empty(),
                    |item| Cow::Owned(connection_request_entity_id(item)),
                )
            }),
            pending_connection_decisions: mask.pending_connection_decisions.then(|| {
                AccountMapSectionRollback::snapshot(
                    &state.pending_connection_decisions,
                    &touched.pending_connection_decisions,
                )
            }),
            pending_disconnects: mask.pending_disconnects.then(|| {
                AccountMapSectionRollback::snapshot(
                    &state.pending_disconnects,
                    &touched.pending_disconnects,
                )
            }),
            tunnels: mask.tunnels.then(|| {
                AccountVecSectionRollback::snapshot(
                    &state.tunnels,
                    &touched.tunnels,
                    !entities.tunnels.is_empty() || !entities.tunnel_tombstones.is_empty(),
                    |item| Cow::Owned(tunnel_entity_id(item)),
                )
            }),
            revisions: AccountSyncRevisionRollback::snapshot(state, touched),
        }
    }

    fn restore(self, state: &mut ServiceState) {
        if let Some(connection_policy) = self.connection_policy {
            state.connection_policy = connection_policy;
        }
        if let Some(apps) = self.apps {
            apps.restore(&mut state.apps, |item| Cow::Borrowed(item.id.as_str()));
        }
        if let Some(resources) = self.resources {
            resources.restore(&mut state.resources, |item| {
                Cow::Owned(resource_entity_id(&item.key))
            });
        }
        if let Some(resource_owners) = self.resource_owners {
            resource_owners.restore(&mut state.resource_owners);
        }
        if let Some(people) = self.people {
            people.restore(&mut state.people, |item| {
                Cow::Borrowed(item.public_key.as_str())
            });
        }
        if let Some(connection_requests) = self.connection_requests {
            connection_requests.restore(&mut state.connection_requests, |item| {
                Cow::Owned(connection_request_entity_id(item))
            });
        }
        if let Some(pending_connection_decisions) = self.pending_connection_decisions {
            pending_connection_decisions.restore(&mut state.pending_connection_decisions);
        }
        if let Some(pending_disconnects) = self.pending_disconnects {
            pending_disconnects.restore(&mut state.pending_disconnects);
        }
        if let Some(tunnels) = self.tunnels {
            tunnels.restore(&mut state.tunnels, |item| {
                Cow::Owned(tunnel_entity_id(item))
            });
        }
        self.revisions.restore(state);
    }
}

struct RemovedResourceStateRollback {
    storage: String,
    tombstones: Option<BTreeSet<String>>,
    revisions: Option<BTreeMap<String, String>>,
    kv_sequence: Option<u64>,
}

struct AccountStateSideEffectsRollback {
    sessions: SessionMutationRollback,
    removed_resources: Vec<RemovedResourceStateRollback>,
    pending_resource_deletions_len: usize,
}

struct RemovedAppResourceRollback {
    index: usize,
    resource: ResourceRecord,
    owner: Option<String>,
}

struct GroupResourceRemovalRollback {
    group_index: usize,
    resources: Vec<(usize, ResourceKey)>,
    revisions: GroupRevisionMetadata,
}

impl GroupResourceRemovalRollback {
    fn restore(self, state: &mut ServiceState) {
        let group_id = state
            .groups
            .get(self.group_index)
            .map(|group| group.id.clone());
        if let Some(group) = state.groups.get_mut(self.group_index) {
            for (index, resource) in self.resources {
                group
                    .resources
                    .insert(index.min(group.resources.len()), resource);
            }
        }
        if let Some(group_id) = group_id {
            self.revisions.restore(state, &group_id);
        }
    }
}

struct RemovedTunnelRollback {
    index: usize,
    tunnel: TunnelRecord,
}

struct UnregisterAppRollback {
    app_index: usize,
    app: AppRecord,
    resources: Vec<RemovedAppResourceRollback>,
    groups: Vec<GroupResourceRemovalRollback>,
    tunnels: Vec<RemovedTunnelRollback>,
    events: Option<VecDeque<StoredEventRecord>>,
    event_bytes: Option<usize>,
    event_total_bytes: usize,
    side_effects: AccountStateSideEffectsRollback,
    revisions: AccountRevisionRollback,
}

impl UnregisterAppRollback {
    fn restore(self, state: &mut ServiceState) {
        self.side_effects.restore(state);
        match self.events {
            Some(events) => {
                state.events.insert(self.app.id.clone(), events);
            }
            None => {
                state.events.remove(&self.app.id);
            }
        }
        match self.event_bytes {
            Some(bytes) => {
                state.event_bytes.insert(self.app.id.clone(), bytes);
            }
            None => {
                state.event_bytes.remove(&self.app.id);
            }
        }
        state.event_total_bytes = self.event_total_bytes;
        for removed in self.tunnels {
            state
                .tunnels
                .insert(removed.index.min(state.tunnels.len()), removed.tunnel);
        }
        for group in self.groups {
            group.restore(state);
        }
        for removed in self.resources {
            let entity_id = resource_entity_id(&removed.resource.key);
            state
                .resources
                .insert(removed.index.min(state.resources.len()), removed.resource);
            match removed.owner {
                Some(owner) => {
                    state.resource_owners.insert(entity_id, owner);
                }
                None => {
                    state.resource_owners.remove(&entity_id);
                }
            }
        }
        state
            .apps
            .insert(self.app_index.min(state.apps.len()), self.app);
        self.revisions.restore(state);
    }
}

impl AccountStateSideEffectsRollback {
    fn restore(self, state: &mut ServiceState) {
        self.sessions.restore(state);
        for rollback in self.removed_resources {
            match rollback.tombstones {
                Some(tombstones) => {
                    state
                        .file_tombstones
                        .insert(rollback.storage.clone(), tombstones);
                }
                None => {
                    state.file_tombstones.remove(&rollback.storage);
                }
            }
            match rollback.revisions {
                Some(revisions) => {
                    state
                        .file_revisions
                        .insert(rollback.storage.clone(), revisions);
                }
                None => {
                    state.file_revisions.remove(&rollback.storage);
                }
            }
            match rollback.kv_sequence {
                Some(sequence) => {
                    state
                        .kv_revision_sequences
                        .insert(rollback.storage, sequence);
                }
                None => {
                    state.kv_revision_sequences.remove(&rollback.storage);
                }
            }
        }
        state
            .pending_resource_deletions
            .truncate(self.pending_resource_deletions_len);
    }
}

#[derive(Clone)]
struct GroupRevisionMetadata {
    revision: Option<String>,
    tombstone: Option<String>,
    sequence: Option<u64>,
}

enum GroupMemberMutationRollback {
    Added { index: usize },
    Removed { index: usize, member: GroupMember },
    Role { index: usize, previous: GroupRole },
}

impl GroupMemberMutationRollback {
    fn restore(self, group: &mut GroupRecord) {
        match self {
            Self::Added { index } => {
                if index < group.members.len() {
                    group.members.remove(index);
                }
            }
            Self::Removed { index, member } => {
                group.members.insert(index.min(group.members.len()), member);
            }
            Self::Role { index, previous } => {
                if let Some(member) = group.members.get_mut(index) {
                    member.role = previous;
                }
            }
        }
    }
}

enum GroupResourceMutationRollback {
    Added { index: usize },
    Removed { index: usize, resource: ResourceKey },
}

impl GroupResourceMutationRollback {
    fn restore(self, group: &mut GroupRecord) {
        match self {
            Self::Added { index } => {
                if index < group.resources.len() {
                    group.resources.remove(index);
                }
            }
            Self::Removed { index, resource } => {
                group
                    .resources
                    .insert(index.min(group.resources.len()), resource);
            }
        }
    }
}

struct TunnelTargetRollback {
    // Keep one flat allocation for the sparse set of removed ACL positions.
    // Positions are captured in tunnel/index order, so replaying them in the
    // same order reconstructs the original vectors after retain-based removal.
    entries: Vec<(usize, usize)>,
}

impl TunnelTargetRollback {
    fn snapshot(state: &ServiceState, target: &Target) -> Self {
        let entries = state
            .tunnels
            .iter()
            .enumerate()
            .flat_map(|(tunnel_index, tunnel)| {
                tunnel
                    .allowed
                    .iter()
                    .enumerate()
                    .filter_map(move |(position, allowed)| {
                        (allowed == target).then_some((tunnel_index, position))
                    })
            })
            .collect();
        Self { entries }
    }

    fn changed(&self) -> bool {
        !self.entries.is_empty()
    }

    fn restore(self, state: &mut ServiceState, target: &Target) {
        for (tunnel_index, position) in self.entries {
            let Some(tunnel) = state.tunnels.get_mut(tunnel_index) else {
                continue;
            };
            tunnel
                .allowed
                .insert(position.min(tunnel.allowed.len()), target.clone());
        }
    }
}

struct GroupRemovalRollback {
    revisions: GroupRevisionMetadata,
    account_revisions: Option<AccountRevisionRollback>,
    tunnels: TunnelTargetRollback,
    sessions: SessionMutationRollback,
}

impl GroupRemovalRollback {
    fn snapshot(state: &ServiceState, group_id: &str, target: &Target) -> Self {
        let tunnels = TunnelTargetRollback::snapshot(state, target);
        let account_revisions = tunnels.changed().then(|| {
            AccountRevisionRollback::snapshot(
                state,
                AccountStateSyncChangeMask {
                    tunnels: true,
                    ..Default::default()
                },
            )
        });
        Self {
            revisions: GroupRevisionMetadata::snapshot(state, group_id),
            account_revisions,
            tunnels,
            sessions: SessionMutationRollback::default(),
        }
    }

    fn prepare_account_revision(&mut self, state: &mut ServiceState) -> Result<(), String> {
        match self.account_revisions.as_mut() {
            Some(previous) => prepare_account_state_revision_scoped(
                state,
                previous,
                AccountStateSyncChangeMask {
                    tunnels: true,
                    ..Default::default()
                },
            )
            .map(|_| ()),
            None => Ok(()),
        }
    }

    fn restore(
        self,
        state: &mut ServiceState,
        group_id: &str,
        target: &Target,
        removed_group: Option<(usize, GroupRecord)>,
    ) {
        self.sessions.restore(state);
        self.tunnels.restore(state, target);
        if let Some((index, group)) = removed_group {
            state.groups.insert(index.min(state.groups.len()), group);
        }
        self.revisions.restore(state, group_id);
        if let Some(account_revisions) = self.account_revisions {
            account_revisions.restore(state);
        }
    }
}

impl GroupRevisionMetadata {
    fn snapshot(state: &ServiceState, group_id: &str) -> Self {
        Self {
            revision: state.group_revisions.get(group_id).cloned(),
            tombstone: state.group_tombstones.get(group_id).cloned(),
            sequence: state.group_revision_sequences.get(group_id).copied(),
        }
    }

    fn restore(self, state: &mut ServiceState, group_id: &str) {
        match self.revision {
            Some(revision) => {
                state.group_revisions.insert(group_id.to_string(), revision);
            }
            None => {
                state.group_revisions.remove(group_id);
            }
        }
        match self.tombstone {
            Some(tombstone) => {
                state
                    .group_tombstones
                    .insert(group_id.to_string(), tombstone);
            }
            None => {
                state.group_tombstones.remove(group_id);
            }
        }
        match self.sequence {
            Some(sequence) => {
                state
                    .group_revision_sequences
                    .insert(group_id.to_string(), sequence);
            }
            None => {
                state.group_revision_sequences.remove(group_id);
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SessionRoute {
    account_public_key: String,
    device_id: Option<String>,
    initiated_by_local: bool,
    #[serde(default = "requested_session_status")]
    status: SessionStatus,
}

fn requested_session_status() -> SessionStatus {
    SessionStatus::Requested
}

#[derive(Clone, Default)]
struct LegacyMutationClocks(BTreeMap<String, u64>);

impl LegacyMutationClocks {
    fn clear(&mut self) {
        self.0.clear();
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn insert_id(&mut self, id: &str) -> Result<(), String> {
        let Some(storage_id) = resource_storage_id_from_mutation_id(id) else {
            return Ok(());
        };
        let Some(sequence) = mutation_sequence(id) else {
            return Ok(());
        };
        if let Some(clock) = self.0.get_mut(storage_id) {
            *clock = (*clock).max(sequence);
            return Ok(());
        }
        if self.0.len() >= MAX_LEGACY_MUTATION_CLOCKS {
            return Err(format!(
                "legacy mutation metadata exceeds {MAX_LEGACY_MUTATION_CLOCKS} resource clocks"
            ));
        }
        self.0.insert(storage_id.to_string(), sequence);
        Ok(())
    }
}

struct LegacyMutationIdSeed<'a>(&'a mut LegacyMutationClocks);

impl<'de> DeserializeSeed<'de> for LegacyMutationIdSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct LegacyMutationIdVisitor<'a>(&'a mut LegacyMutationClocks);

        impl Visitor<'_> for LegacyMutationIdVisitor<'_> {
            type Value = ();

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a legacy resource mutation id")
            }

            fn visit_borrowed_str<E>(self, id: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.0.insert_id(id).map_err(E::custom)
            }

            fn visit_str<E>(self, id: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.0.insert_id(id).map_err(E::custom)
            }

            fn visit_string<E>(self, id: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.0.insert_id(&id).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(LegacyMutationIdVisitor(self.0))
    }
}

impl<'de> Deserialize<'de> for LegacyMutationClocks {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct LegacyMutationVisitor;

        impl<'de> Visitor<'de> for LegacyMutationVisitor {
            type Value = LegacyMutationClocks;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a legacy sequence of resource mutation ids")
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut clocks = LegacyMutationClocks::default();
                while sequence
                    .next_element_seed(LegacyMutationIdSeed(&mut clocks))?
                    .is_some()
                {}
                Ok(clocks)
            }
        }

        deserializer.deserialize_seq(LegacyMutationVisitor)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct StoredEventRecord {
    sequence: u64,
    created_at: u64,
    event: Arc<Event>,
    event_encoded_bytes: usize,
}

impl From<EventRecord> for StoredEventRecord {
    fn from(record: EventRecord) -> Self {
        let event_encoded_bytes = serialized_event_size(&record.event);
        Self {
            sequence: record.sequence,
            created_at: record.created_at,
            event: Arc::new(record.event),
            event_encoded_bytes,
        }
    }
}

impl StoredEventRecord {
    fn to_event_record(&self) -> EventRecord {
        EventRecord {
            sequence: self.sequence,
            created_at: self.created_at,
            event: self.event.as_ref().clone(),
        }
    }
}

impl Serialize for StoredEventRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut record = serializer.serialize_struct("EventRecord", 3)?;
        record.serialize_field("sequence", &self.sequence)?;
        record.serialize_field("created_at", &self.created_at)?;
        record.serialize_field("event", self.event.as_ref())?;
        record.end()
    }
}

impl<'de> Deserialize<'de> for StoredEventRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        EventRecord::deserialize(deserializer).map(Into::into)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct ServiceState {
    #[serde(default)]
    local_public_key: String,
    #[serde(default = "default_connection_policy")]
    connection_policy: ConnectionPolicy,
    #[serde(default)]
    apps: Vec<AppRecord>,
    #[serde(default)]
    resources: Vec<ResourceRecord>,
    #[serde(default)]
    resource_owners: BTreeMap<String, String>,
    #[serde(default)]
    people: Vec<AccountRecord>,
    #[serde(default)]
    connection_requests: Vec<ConnectionRequestRecord>,
    #[serde(default)]
    pending_connection_decisions: BTreeMap<String, bool>,
    #[serde(default)]
    pending_disconnects: BTreeMap<String, String>,
    #[serde(default)]
    devices: Vec<DeviceRecord>,
    #[serde(default)]
    current_device_id: String,
    #[serde(default)]
    device_invites: Vec<StoredDeviceInvite>,
    #[serde(default)]
    device_pairing_requests: Vec<StoredDevicePairingRequest>,
    #[serde(default)]
    pending_pairing_commits: BTreeMap<String, String>,
    #[serde(default)]
    groups: Vec<GroupRecord>,
    #[serde(default)]
    group_revisions: BTreeMap<String, String>,
    #[serde(default)]
    group_tombstones: BTreeMap<String, String>,
    #[serde(default)]
    account_state_revision: String,
    #[serde(default)]
    account_state_revisions: AccountStateRevisions,
    #[serde(default)]
    account_entity_revisions: AccountEntityRevisions,
    #[serde(default)]
    account_state_fingerprints: AccountStateFingerprints,
    #[serde(default)]
    account_entity_fingerprints: AccountEntityFingerprints,
    #[serde(default)]
    sessions: Vec<SessionRecord>,
    #[serde(default)]
    session_routes: BTreeMap<String, Vec<SessionRoute>>,
    #[serde(default)]
    tunnels: Vec<TunnelRecord>,
    #[serde(default, serialize_with = "serialize_events_without_session_payloads")]
    events: HashMap<String, VecDeque<StoredEventRecord>>,
    #[serde(skip)]
    event_bytes: HashMap<String, usize>,
    #[serde(skip)]
    event_total_bytes: usize,
    #[serde(default)]
    next_event_sequence: u64,
    #[serde(default)]
    next_mutation_sequence: u64,
    #[serde(default)]
    group_revision_sequences: BTreeMap<String, u64>,
    #[serde(default)]
    resource_mutation_sequences: BTreeMap<String, u64>,
    #[serde(default)]
    kv_revision_sequences: BTreeMap<String, u64>,
    #[serde(default, rename = "seen_mutations", skip_serializing)]
    legacy_mutation_clocks: LegacyMutationClocks,
    #[serde(default)]
    file_tombstones: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    file_revisions: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pending_resource_deletions: Vec<ResourceKey>,
}

fn default_connection_policy() -> ConnectionPolicy {
    ConnectionPolicy::Open
}

fn account_hello_bytes(
    account_public_key: &str,
    device_id: &str,
    device_name: &str,
    platform: &str,
) -> Vec<u8> {
    format!(
        "centeral-account-device-alpha\0{account_public_key}\0{device_id}\0{device_name}\0{platform}"
    )
    .into_bytes()
}

fn bind_peer_account(
    accounts: &mut HashMap<[u8; 32], String>,
    peer: [u8; 32],
    account_public_key: &str,
    same_account: bool,
    trusted: bool,
) -> bool {
    if let Some(existing) = accounts.get(&peer) {
        return existing == account_public_key;
    }
    if same_account && !trusted {
        return false;
    }
    if accounts.len() >= MAX_PEER_ACCOUNT_MAPPINGS {
        return false;
    }
    if !same_account
        && accounts
            .values()
            .filter(|mapped| mapped.as_str() == account_public_key)
            .count()
            >= MAX_REMOTE_ACCOUNT_TRANSPORTS
    {
        return false;
    }
    accounts.insert(peer, account_public_key.to_string());
    true
}

fn verify_account_hello(
    peer: [u8; 32],
    account_public_key: &str,
    device_id: &str,
    device_name: &str,
    platform: &str,
    signature: &str,
) -> bool {
    if account_public_key.len() != 64
        || device_id.len() != 64
        || device_id != hex::encode(peer)
        || device_name.is_empty()
        || device_name.len() > MAX_DEVICE_NAME_BYTES
        || platform.is_empty()
        || platform.len() > MAX_DEVICE_PLATFORM_BYTES
        || signature.len() != 128
    {
        return false;
    }
    let Ok(public): Result<[u8; 32], _> = hex::decode(account_public_key).and_then(|bytes| {
        bytes
            .try_into()
            .map_err(|_| hex::FromHexError::InvalidStringLength)
    }) else {
        return false;
    };
    let Ok(signature): Result<[u8; 64], _> = hex::decode(signature).and_then(|bytes| {
        bytes
            .try_into()
            .map_err(|_| hex::FromHexError::InvalidStringLength)
    }) else {
        return false;
    };
    VerifyingKey::from_bytes(&public).is_ok_and(|key| {
        key.verify(
            &account_hello_bytes(account_public_key, device_id, device_name, platform),
            &Signature::from_bytes(&signature),
        )
        .is_ok()
    })
}

#[derive(Clone)]
struct TunnelInput {
    datagram: bool,
    sender: tokio::sync::mpsc::Sender<Vec<u8>>,
}

struct LocalForwardTask {
    session_id: String,
    app_id: String,
    abort: tokio::task::AbortHandle,
}

#[derive(Default)]
struct CoreMutationIndex {
    complete: bool,
    physical_length: u64,
    physical_ids_sorted: bool,
    last_physical_id: Option<String>,
}

#[derive(Clone)]
struct KvReadIndex {
    key_fingerprint: [u8; 32],
    scanned_length: u64,
    latest: Option<(centeral_core::kv::Revision, u64)>,
}

fn mutation_id_fingerprint(mutation_id: &str) -> [u8; 32] {
    let digest = Sha256::digest(mutation_id.as_bytes());
    let mut fingerprint = [0_u8; 32];
    fingerprint.copy_from_slice(&digest);
    fingerprint
}

fn retain_legacy_log_candidate(
    candidates: &mut BTreeMap<String, u64>,
    max_entries: usize,
    mutation_id: Cow<'_, str>,
    physical_index: u64,
) {
    if max_entries == 0 || candidates.contains_key(mutation_id.as_ref()) {
        return;
    }
    let should_keep = candidates.len() < max_entries
        || candidates
            .last_key_value()
            .is_some_and(|(largest, _)| mutation_id.as_ref() < largest.as_str());
    if !should_keep {
        return;
    }
    candidates.insert(mutation_id.into_owned(), physical_index);
    if candidates.len() > max_entries {
        candidates.pop_last();
    }
}

type PendingResourceMutationMap = HashMap<([u8; 32], String), PendingResourceMutation>;
type FileMutationLockMap = HashMap<(String, String), std::sync::Weak<Mutex<()>>>;

#[derive(Clone)]
pub struct CenteralService {
    base_path: PathBuf,
    state: Arc<Mutex<ServiceState>>,
    backends: BackendWorker,
    network: Option<Arc<crate::net::Swarm>>,
    pairing_seed: Option<[u8; 32]>,
    tunnel_inputs: Arc<Mutex<HashMap<String, TunnelInput>>>,
    tunnel_status: Arc<Mutex<HashMap<String, watch::Sender<SessionStatus>>>>,
    local_forwards: Arc<Mutex<HashMap<String, LocalForwardTask>>>,
    active_tunnel_relays: Arc<Semaphore>,
    peer_frame_serialization_bytes: Arc<Semaphore>,
    peer_accounts: Arc<std::sync::RwLock<HashMap<[u8; 32], String>>>,
    pending_resource_mutations: Arc<Mutex<PendingResourceMutationMap>>,
    resource_mutations_in_flight: Arc<std::sync::Mutex<HashSet<(String, String)>>>,
    core_mutation_indexes: Arc<Mutex<HashMap<String, CoreMutationIndex>>>,
    kv_read_indexes: Arc<Mutex<HashMap<String, KvReadIndex>>>,
    core_mutation_index_locks: Arc<std::sync::Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
    file_mutation_locks: Arc<std::sync::Mutex<FileMutationLockMap>>,
    file_mutation_intent_gate: Arc<Mutex<()>>,
    resource_lifecycle_locks: Arc<std::sync::Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
    event_notify: Arc<Notify>,
    app_event_notifies: Arc<std::sync::Mutex<HashMap<String, std::sync::Weak<Notify>>>>,
    state_key: Option<[u8; 32]>,
}

#[derive(Clone, Default, Serialize)]
pub struct UiSnapshot {
    pub local_public_key: String,
    pub connection_policy: ConnectionPolicy,
    pub apps: Vec<AppRecord>,
    pub resources: Vec<ResourceRecord>,
    pub people: Vec<AccountRecord>,
    pub connection_requests: Vec<ConnectionRequestRecord>,
    pub groups: Vec<GroupRecord>,
    pub tunnels: Vec<TunnelRecord>,
    pub devices: Vec<DeviceRecord>,
    pub device_pairing_requests: Vec<DevicePairingRequestRecord>,
}

impl CenteralService {
    pub fn open(base_path: PathBuf) -> Result<Self, String> {
        Self::open_with_state_key(base_path, None)
    }

    fn open_with_state_key(
        base_path: PathBuf,
        state_key: Option<[u8; 32]>,
    ) -> Result<Self, String> {
        let mut state = load_state(&base_path, state_key.as_ref())?;
        if !state.local_public_key.is_empty() {
            validate_public_key(&state.local_public_key)
                .map_err(|_| "persisted account public key is malformed".to_string())?;
        }
        if !state.current_device_id.is_empty() {
            validate_public_key(&state.current_device_id)
                .map_err(|_| "persisted current device id is malformed".to_string())?;
        }
        if !valid_device_records(&state.devices) {
            return Err("persisted device registry is malformed or exceeds provider limits".into());
        }
        if !valid_persisted_state_shape(&state) {
            return Err(
                "persisted service registry is malformed or exceeds provider limits".into(),
            );
        }
        if !state.current_device_id.is_empty()
            && state
                .devices
                .iter()
                .find(|device| device.id == state.current_device_id)
                .is_some_and(|device| device.revoked)
        {
            return Err("persisted current device is revoked".into());
        }
        if !state.current_device_id.is_empty()
            && !state
                .devices
                .iter()
                .any(|device| device.id == state.current_device_id)
            && state.devices.len() >= MAX_ACCOUNT_DEVICES
        {
            return Err("persisted device registry has no capacity for the current device".into());
        }
        let mut dirty = sanitize_persisted_events(&mut state);
        state.next_event_sequence = state
            .next_event_sequence
            .max(unix_millis().saturating_mul(1_000_000));
        for index in 0..state.sessions.len() {
            let stale = {
                let session = &state.sessions[index];
                session
                    .metadata
                    .get("centeral.local_forward")
                    .is_some_and(|value| value == "true")
                    && matches!(
                        session.status,
                        SessionStatus::Requested | SessionStatus::Open
                    )
            };
            if !stale {
                continue;
            }
            dirty = true;
            let (session_id, app_id, session) = {
                let session = &mut state.sessions[index];
                session.status = SessionStatus::Closed;
                (
                    session.id.clone(),
                    session.owner_app.clone(),
                    session.clone(),
                )
            };
            if let Some(routes) = state.session_routes.get_mut(&session_id) {
                for route in routes {
                    route.status = SessionStatus::Closed;
                }
            }
            push_event(&mut state, &app_id, Event::SessionChanged(session));
        }
        if state.local_public_key.is_empty() {
            state.local_public_key = hex::encode(rand::random::<[u8; 32]>());
            dirty = true;
        }
        if state.current_device_id.is_empty() {
            state.current_device_id = new_device_id();
            dirty = true;
        }
        if !state
            .devices
            .iter()
            .any(|device| device.id == state.current_device_id)
        {
            let now = unix_millis();
            dirty = true;
            state.devices.push(DeviceRecord {
                id: state.current_device_id.clone(),
                name: local_device_name(),
                platform: std::env::consts::OS.into(),
                added_at: now,
                last_seen_at: now,
                current: true,
                revoked: false,
            });
        }
        let current_device_id = state.current_device_id.clone();
        for device in &mut state.devices {
            let current = device.id == current_device_id;
            if device.current != current {
                device.current = current;
                dirty = true;
            }
        }
        // Group/resource ordering clocks are scoped to the object whose remote writers are
        // authorized to mutate it. Seed these maps when opening older registries that predate
        // scoped clocks; afterwards the maps are persisted directly.
        for (group_id, revision) in state
            .group_revisions
            .iter()
            .chain(state.group_tombstones.iter())
        {
            if let Some(sequence) = mutation_sequence(revision) {
                let clock = state
                    .group_revision_sequences
                    .entry(group_id.clone())
                    .or_default();
                if *clock < sequence {
                    *clock = sequence;
                    dirty = true;
                }
            }
        }
        // Legacy registries persisted every seen mutation id. Deserialize that historical
        // set directly into one max clock per resource instead of materializing the full
        // set in memory, then merge those bounded clocks into current scoped metadata.
        for (storage_id, sequence) in &state.legacy_mutation_clocks.0 {
            let clock = state
                .resource_mutation_sequences
                .entry(storage_id.clone())
                .or_default();
            if *clock < *sequence {
                *clock = *sequence;
                dirty = true;
            }
        }
        {
            let file_revisions = &state.file_revisions;
            let clocks = &mut state.resource_mutation_sequences;
            for (storage_id, paths) in file_revisions {
                for id in paths.values() {
                    let Some(sequence) = mutation_sequence(id) else {
                        continue;
                    };
                    let clock = clocks.entry(storage_id.clone()).or_default();
                    if *clock < sequence {
                        *clock = sequence;
                        dirty = true;
                    }
                }
            }
        }
        // Historical core mutation ids are recoverable from the authoritative core
        // blocks themselves. Keep them only long enough to seed scoped clocks, then
        // drop the unbounded registry set; exact replay dedupe is rebuilt lazily per
        // resource after startup.
        if !state.legacy_mutation_clocks.is_empty() {
            state.legacy_mutation_clocks.clear();
            dirty = true;
        }

        // Repair any crash window from older builds where account data reached disk before
        // its replication revision metadata. Persist only if this or another startup repair
        // actually changed state; clean restarts should not rewrite the registry.
        dirty |= prepare_account_state_revision_in_place(&mut state)?;
        if dirty {
            persist_state(&base_path, &state, state_key.as_ref())?;
        }
        Ok(Self {
            base_path,
            state: Arc::new(Mutex::new(state)),
            backends: BackendWorker::start()?,
            network: None,
            pairing_seed: None,
            tunnel_inputs: Arc::new(Mutex::new(HashMap::new())),
            tunnel_status: Arc::new(Mutex::new(HashMap::new())),
            local_forwards: Arc::new(Mutex::new(HashMap::new())),
            active_tunnel_relays: Arc::new(Semaphore::new(MAX_ACTIVE_TUNNEL_RELAYS)),
            peer_frame_serialization_bytes: Arc::new(Semaphore::new(
                MAX_PEER_FRAME_SERIALIZATION_BYTES,
            )),
            peer_accounts: Arc::new(std::sync::RwLock::new(HashMap::new())),
            pending_resource_mutations: Arc::new(Mutex::new(HashMap::new())),
            resource_mutations_in_flight: Arc::new(std::sync::Mutex::new(HashSet::new())),
            core_mutation_indexes: Arc::new(Mutex::new(HashMap::new())),
            kv_read_indexes: Arc::new(Mutex::new(HashMap::new())),
            core_mutation_index_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            file_mutation_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            file_mutation_intent_gate: Arc::new(Mutex::new(())),
            resource_lifecycle_locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            event_notify: Arc::new(Notify::new()),
            app_event_notifies: Arc::new(std::sync::Mutex::new(HashMap::new())),
            state_key,
        })
    }

    pub fn with_network(mut self, network: Arc<crate::net::Swarm>) -> Self {
        self.network = Some(network);
        self
    }

    pub fn with_pairing_seed(mut self, seed: Option<[u8; 32]>) -> Self {
        self.pairing_seed = seed;
        self
    }

    async fn set_current_device_identity(&self, device_id: String) -> Result<(), String> {
        validate_public_key(&device_id)?;
        let mut state = self.state.lock().await;
        if state
            .devices
            .iter()
            .any(|device| device.id == device_id && device.revoked)
        {
            return Err(
                "current transport identity has been revoked; create a new device identity".into(),
            );
        }
        if state.current_device_id == device_id {
            return Ok(());
        }
        let previous_devices = state.devices.clone();
        let previous_current_device_id = state.current_device_id.clone();
        let old_id = state.current_device_id.clone();
        if state.devices.iter().any(|device| device.id == device_id) {
            state.devices.retain(|device| device.id != old_id);
        } else if let Some(device) = state.devices.iter_mut().find(|device| device.id == old_id) {
            device.id = device_id.clone();
        }
        state.current_device_id = device_id.clone();
        for device in &mut state.devices {
            device.current = device.id == device_id;
        }
        match self.persist(&state) {
            Ok(()) => Ok(()),
            Err(error) => {
                state.devices = previous_devices;
                state.current_device_id = previous_current_device_id;
                Err(error)
            }
        }
    }

    async fn restore_account_discovery(&self) {
        let Some(network) = &self.network else { return };
        let targets = {
            let state = self.state.lock().await;
            state
                .people
                .iter()
                .filter(|person| person.status == ConnectionStatus::Connected)
                .map(|person| &person.public_key)
                .chain(
                    state
                        .connection_requests
                        .iter()
                        .filter(|request| !request.incoming)
                        .map(|request| &request.public_key),
                )
                .chain(state.pending_connection_decisions.keys())
                .chain(state.pending_disconnects.keys())
                .filter(|key| *key != &state.local_public_key)
                .filter_map(|key| decode_public_key(key).ok())
                .collect::<BTreeSet<_>>()
        };
        for public_key in targets {
            if let Err(error) = network.connect_account(public_key).await {
                tracing::warn!(%error, "failed to restore persisted account discovery");
            }
        }
    }

    async fn run_peer_events(self) {
        let Some(network) = &self.network else {
            return;
        };
        // This task is owned by ServiceRuntime and starts only after IPC binds.
        // Restore dialing intent, not trust: the normal handshake/ACL path
        // still decides which incoming frames are authorized.
        self.restore_account_discovery().await;
        while let Some(incoming) = network.receive().await {
            match incoming {
                crate::net::NetworkEvent::Connected { peer } => {
                    self.handle_peer_connected(peer).await;
                }
                crate::net::NetworkEvent::Disconnected { peer } => {
                    self.handle_peer_disconnected(peer).await;
                }
                crate::net::NetworkEvent::Frame { peer, bytes, .. } => {
                    if bytes.len() > crate::net::MAX_PEER_FRAME_SIZE {
                        tracing::debug!(
                            peer = %hex::encode(peer),
                            size = bytes.len(),
                            "ignored oversized peer frame"
                        );
                        continue;
                    }
                    match serde_json::from_slice(&bytes) {
                        Ok(frame) => self.handle_peer_frame(peer, frame).await,
                        Err(error) => tracing::debug!(
                            peer = %hex::encode(peer),
                            %error,
                            "ignored invalid peer frame"
                        ),
                    }
                }
            }
        }
    }

    async fn handle_peer_frame(&self, peer: [u8; 32], frame: PeerFrame) {
        let frame = match frame {
            PeerFrame::ResourceMutation {
                group_id,
                resource,
                mutation_id,
                mutation,
            } => {
                if self.peer_is_trusted(peer).await {
                    self.apply_resource_mutation(peer, &group_id, resource, &mutation_id, mutation)
                        .await;
                }
                return;
            }
            PeerFrame::ResourceMutationChunk {
                group_id,
                resource,
                mutation_id,
                kind,
                index,
                total,
                bytes,
            } => {
                if self.peer_is_trusted(peer).await {
                    self.handle_resource_mutation_chunk(
                        peer,
                        group_id,
                        resource,
                        mutation_id,
                        kind,
                        index,
                        total,
                        bytes,
                    )
                    .await;
                }
                return;
            }
            PeerFrame::GroupSync {
                group,
                revision,
                resources,
                resource_owners,
            } => {
                if self.peer_is_trusted(peer).await {
                    self.apply_group_sync(peer, group, &revision, resources, resource_owners)
                        .await;
                }
                return;
            }
            PeerFrame::DeviceSync { devices } => {
                if self.peer_is_trusted(peer).await {
                    self.apply_device_sync(peer, devices).await;
                }
                return;
            }
            PeerFrame::AccountStateSync {
                revision,
                revisions,
                entities,
                connection_policy,
                apps,
                resources,
                resource_owners,
                people,
                connection_requests,
                pending_connection_decisions,
                pending_disconnects,
                tunnels,
            } => {
                if self.peer_is_trusted(peer).await {
                    self.apply_account_state_sync(
                        peer,
                        &revision,
                        revisions,
                        entities,
                        connection_policy,
                        apps,
                        resources,
                        resource_owners,
                        people,
                        connection_requests,
                        pending_connection_decisions,
                        pending_disconnects,
                        tunnels,
                    )
                    .await;
                }
                return;
            }
            frame => frame,
        };
        match &frame {
            PeerFrame::AccountHello {
                account_public_key,
                device_id,
                device_name,
                platform,
                signature,
            } => {
                if verify_account_hello(
                    peer,
                    account_public_key,
                    device_id,
                    device_name,
                    platform,
                    signature,
                ) {
                    let (trusted, same_account) = {
                        let mut state = self.state.lock().await;
                        let same_account = account_public_key == &state.local_public_key;
                        let own_device = if same_account {
                            if let Some(index) = state
                                .devices
                                .iter()
                                .position(|device| device.id == *device_id)
                            {
                                if state.devices[index].revoked {
                                    false
                                } else {
                                    // AccountHello proves identity and liveness, not metadata
                                    // freshness. Device name/platform are replicated through
                                    // DeviceSync; accepting them here lets a reconnecting device
                                    // roll a newer remote rename back to stale local values.
                                    let now = unix_millis();
                                    if now.saturating_sub(state.devices[index].last_seen_at)
                                        >= DEVICE_LAST_SEEN_PERSIST_INTERVAL_MS
                                    {
                                        let previous_device = state.devices[index].clone();
                                        state.devices[index].last_seen_at = now;
                                        let changed = state.devices[index].clone();
                                        let event_rollback = broadcast_event_with_rollback(
                                            &mut state,
                                            Event::DeviceChanged(changed),
                                        );
                                        if let Err(error) = self.persist(&state) {
                                            state.devices[index] = previous_device;
                                            restore_broadcast_events(&mut state, event_rollback);
                                            tracing::error!(
                                                %error,
                                                "failed to persist device hello liveness; rolled back in-memory mutation"
                                            );
                                        }
                                    }
                                    true
                                }
                            } else {
                                // Account-key possession proves the stable account identity but
                                // does not enroll an unknown transport. Every linked device also
                                // receives the account key today, so auto-enrollment here would let
                                // a revoked device generate a fresh transport key and bypass
                                // revocation. Fresh transports must complete explicit pairing.
                                false
                            }
                        } else {
                            false
                        };
                        (
                            own_device
                                || state.people.iter().any(|person| {
                                    person.public_key == *account_public_key
                                        && person.status == ConnectionStatus::Connected
                                }),
                            same_account,
                        )
                    };
                    let mapping_bound = {
                        let mut accounts = self
                            .peer_accounts
                            .write()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        bind_peer_account(
                            &mut accounts,
                            peer,
                            account_public_key,
                            same_account,
                            trusted,
                        )
                    };
                    if !mapping_bound {
                        tracing::warn!(
                            peer = %hex::encode(peer),
                            account = %account_public_key,
                            "rejected account hello because transport/account binding is invalid or over limit"
                        );
                        return;
                    }
                    self.send_pending_connection_request(peer, account_public_key)
                        .await;
                    self.send_pending_connection_decision(peer, account_public_key)
                        .await;
                    self.send_pending_disconnect(peer, account_public_key).await;
                    if trusted && same_account {
                        self.finalize_device_pairing(peer).await;
                    }
                    if trusted {
                        self.sync_peer(peer).await;
                        self.replay_sessions_for_peer(peer).await;
                    }
                }
                return;
            }
            PeerFrame::ConnectionRequest { message } => {
                if !self.account_control_frame_allowed(peer).await {
                    return;
                }
                self.handle_connection_request(peer, message.clone()).await;
                return;
            }
            PeerFrame::ConnectionDecision { accepted } => {
                if !self.account_control_frame_allowed(peer).await {
                    return;
                }
                if self.handle_connection_decision(peer, *accepted).await {
                    self.send_connection_decision_ack(peer, *accepted).await;
                }
                return;
            }
            PeerFrame::ConnectionDecisionAck { accepted } => {
                if !self.account_control_frame_allowed(peer).await {
                    return;
                }
                self.handle_connection_decision_ack(peer, *accepted).await;
                return;
            }
            PeerFrame::Disconnect { id } => {
                if id.is_empty()
                    || id.len() > MAX_CONTROL_TOKEN_BYTES
                    || !self.account_control_frame_allowed(peer).await
                {
                    return;
                }
                let account = self.peer_account_id(peer);
                if self.handle_account_disconnect(peer).await {
                    let _ = self
                        .send_direct_peer_frame(peer, &PeerFrame::DisconnectAck { id: id.clone() })
                        .await;
                    if self.has_pending_disconnect(&account).await {
                        self.send_pending_disconnect(peer, &account).await;
                    } else {
                        self.disconnect_account_transports(&account).await;
                        self.peer_accounts
                            .write()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .retain(|_, mapped| mapped != &account);
                    }
                }
                return;
            }
            PeerFrame::DisconnectAck { id } => {
                if id.is_empty()
                    || id.len() > MAX_CONTROL_TOKEN_BYTES
                    || !self.account_control_frame_allowed(peer).await
                {
                    return;
                }
                self.handle_disconnect_ack(peer, id).await;
                return;
            }
            PeerFrame::GroupDelete { group_id, revision } => {
                if !self.peer_is_trusted(peer).await {
                    return;
                }
                self.apply_group_delete(peer, group_id, revision).await;
                return;
            }
            _ => {}
        }
        if let PeerFrame::DevicePairRequest {
            code,
            device_name,
            platform,
        } = &frame
        {
            tracing::debug!(peer = %hex::encode(peer), "received device pairing request frame");
            self.handle_device_pair_request(peer, code, device_name, platform)
                .await;
            return;
        }
        if matches!(
            frame,
            PeerFrame::DevicePairApproved { .. } | PeerFrame::DevicePairDenied { .. }
        ) {
            return;
        }
        if matches!(frame, PeerFrame::DevicePairCommitted) {
            self.finalize_device_pairing(peer).await;
            return;
        }
        if !self.peer_is_trusted(peer).await {
            return;
        }
        if let PeerFrame::SessionRequest { app_id, session } = &frame
            && !valid_session_record_shape(app_id, session)
        {
            return;
        }
        if let PeerFrame::SessionRequest { app_id, session } = &frame
            && matches!(
                session.protocol.as_str(),
                "centeral.tunnel.tcp" | "centeral.tunnel.udp"
            )
        {
            self.handle_tunnel_request(peer, app_id, session.clone())
                .await;
            return;
        }
        let tunnel_input = if let PeerFrame::SessionPayload {
            app_id,
            session_id,
            payload,
            datagram,
        } = &frame
            && payload.len()
                <= if *datagram {
                    MAX_DATAGRAM
                } else {
                    MAX_TUNNEL_STREAM_CHUNK
                }
            && self
                .open_session_accepts_peer_for_app(session_id, peer, app_id)
                .await
        {
            self.tunnel_inputs.lock().await.get(session_id).cloned()
        } else {
            None
        };
        if let Some(input) = tunnel_input {
            let PeerFrame::SessionPayload {
                app_id,
                session_id,
                payload,
                datagram,
            } = frame
            else {
                return;
            };
            if input.datagram != datagram {
                return;
            }
            let delivery = if datagram {
                input.sender.try_send(payload)
            } else {
                // Reliable streams must apply bounded backpressure, not reset
                // healthy connections when a short burst fills the small queue.
                match input
                    .sender
                    .send_timeout(payload, std::time::Duration::from_secs(30))
                    .await
                {
                    Ok(()) => Ok(()),
                    Err(tokio::sync::mpsc::error::SendTimeoutError::Timeout(payload)) => {
                        Err(tokio::sync::mpsc::error::TrySendError::Full(payload))
                    }
                    Err(tokio::sync::mpsc::error::SendTimeoutError::Closed(payload)) => {
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(payload))
                    }
                }
            };
            match delivery {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) if datagram => {
                    tracing::debug!(%session_id, "dropping congested UDP tunnel datagram");
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(%session_id, "closing reliable tunnel after local relay backpressure timed out");
                    match self
                        .record_session_status(&app_id, &session_id, SessionStatus::Closed)
                        .await
                    {
                        Ok(()) => {
                            let _ = self
                                .send_transport_frame_to(
                                    &[peer],
                                    PeerFrame::SessionState {
                                        app_id,
                                        session_id,
                                        status: SessionStatus::Closed,
                                    },
                                )
                                .await;
                        }
                        Err(error) => {
                            tracing::warn!(%error, %session_id, "failed to persist reliable-tunnel congestion closure");
                        }
                    }
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
            }
            return;
        }
        let mut tunnel_status_update = None;
        let mut close_session_runtime = None;
        let mut transient_event_app = None;
        let mut state = self.state.lock().await;
        let mut new_session_rollback = None;
        let mut existing_session_rollback = None;
        let mut event_rollback = None;
        match frame {
            PeerFrame::Message {
                app_id,
                target,
                protocol,
                payload,
            } if payload.len() <= MAX_MESSAGE_PAYLOAD_BYTES
                && validate_protocol(&protocol)
                && Self::app_accepts_protocol(&state, &app_id, &protocol)
                && Self::incoming_target_allowed(&state, &self.peer_account_id(peer), &target) =>
            {
                event_rollback = Some(push_event_with_rollback(
                    &mut state,
                    &app_id,
                    Event::Message {
                        from: self.peer_account_id(peer),
                        target,
                        protocol,
                        payload,
                    },
                ));
            }
            PeerFrame::SessionRequest { app_id, session } => {
                if session.status != SessionStatus::Requested {
                    return;
                }
                if session.owner_app == app_id
                    && Self::app_accepts_protocol(&state, &app_id, &session.protocol)
                    && Self::incoming_target_allowed(
                        &state,
                        &self.peer_account_id(peer),
                        &session.target,
                    )
                {
                    let existing_session = state
                        .sessions
                        .iter()
                        .find(|existing| existing.id == session.id);
                    if let Some(existing) = existing_session
                        && !Self::same_live_session_request(existing, &session)
                    {
                        return;
                    }
                    let route = SessionRoute {
                        account_public_key: self.peer_account_id(peer),
                        device_id: Some(hex::encode(peer)),
                        initiated_by_local: false,
                        status: SessionStatus::Requested,
                    };
                    if !Self::session_route_capacity_available(&state, &session.id, &route) {
                        return;
                    }
                    let route_exists =
                        state.session_routes.get(&session.id).is_some_and(|routes| {
                            routes.iter().any(|existing| {
                                existing.account_public_key == route.account_public_key
                                    && existing.device_id == route.device_id
                            })
                        });
                    if existing_session.is_none() {
                        let Some(capacity_rollback) = Self::ensure_session_capacity(&mut state)
                        else {
                            return;
                        };
                        let previous_routes = state.session_routes.get(&session.id).cloned();
                        state.sessions.push(session.clone());
                        let event_rollback = push_event_with_rollback(
                            &mut state,
                            &app_id,
                            Event::SessionRequested(session.clone()),
                        );
                        new_session_rollback = Some(NewSessionRollback {
                            session_id: session.id.clone(),
                            previous_routes,
                            capacity: capacity_rollback,
                            event: event_rollback,
                        });
                    }
                    if !route_exists {
                        if new_session_rollback.is_none() {
                            existing_session_rollback =
                                snapshot_existing_session_state(&state, &app_id, &session.id);
                        }
                        state
                            .session_routes
                            .entry(session.id.clone())
                            .or_default()
                            .push(route);
                    }
                }
            }
            PeerFrame::SessionState {
                app_id,
                session_id,
                status,
            } => {
                if !validate_app_id(&app_id)
                    || session_id.is_empty()
                    || session_id.len() > MAX_SESSION_ID_BYTES
                {
                    return;
                }
                let Some(index) = state
                    .sessions
                    .iter()
                    .position(|session| session.id == session_id && session.owner_app == app_id)
                else {
                    return;
                };
                let Some(existing_routes) = state.session_routes.get(&session_id) else {
                    return;
                };
                if !existing_routes
                    .iter()
                    .any(|route| self.route_matches_peer(route, peer))
                    || existing_routes.iter().any(|route| {
                        self.route_matches_peer(route, peer)
                            && !Self::valid_session_transition(route.status, status)
                    })
                {
                    return;
                }
                if existing_routes
                    .iter()
                    .any(|route| self.route_matches_peer(route, peer) && route.status != status)
                {
                    existing_session_rollback =
                        snapshot_existing_session_state(&state, &app_id, &session_id);
                }
                let Some(routes) = state.session_routes.get_mut(&session_id) else {
                    return;
                };
                let mut changed_route = false;
                let peer_device = hex::encode(peer);
                for route in routes
                    .iter_mut()
                    .filter(|route| self.route_matches_peer(route, peer))
                {
                    if route.status != status {
                        route.status = status;
                        if route.initiated_by_local
                            && status == SessionStatus::Open
                            && route.device_id.is_none()
                        {
                            // An account/group wildcard is only a discovery route. Once one
                            // concrete transport accepts, bind the capability to that exact
                            // device so another device on the account cannot inherit it.
                            route.device_id = Some(peer_device.clone());
                        }
                        changed_route = true;
                    }
                }
                let aggregate = Self::aggregate_route_status(routes);
                tunnel_status_update = Some((session_id.clone(), aggregate));
                if matches!(aggregate, SessionStatus::Closed | SessionStatus::Rejected) {
                    close_session_runtime = Some(session_id.clone());
                }
                if changed_route && state.sessions[index].status != aggregate {
                    state.sessions[index].status = aggregate;
                    let changed = state.sessions[index].clone();
                    event_rollback = Some(push_event_with_rollback(
                        &mut state,
                        &app_id,
                        Event::SessionChanged(changed),
                    ));
                }
            }
            PeerFrame::SessionPayload {
                app_id,
                session_id,
                payload,
                datagram,
            } => {
                if !validate_app_id(&app_id)
                    || session_id.is_empty()
                    || session_id.len() > MAX_SESSION_ID_BYTES
                {
                    return;
                }
                let max_payload = if datagram {
                    MAX_DATAGRAM
                } else {
                    MAX_TUNNEL_STREAM_CHUNK
                };
                if payload.len() > max_payload {
                    return;
                }
                let peer_open = state.session_routes.get(&session_id).is_some_and(|routes| {
                    routes.iter().any(|route| {
                        route.status == SessionStatus::Open && self.route_matches_peer(route, peer)
                    })
                });
                let valid = peer_open
                    && state.sessions.iter().any(|session| {
                        session.id == session_id
                            && session.owner_app == app_id
                            && session.status == SessionStatus::Open
                            && session.transport
                                == if datagram {
                                    SessionTransport::Datagram
                                } else {
                                    SessionTransport::ReliableStream
                                }
                    });
                if !valid {
                    return;
                }
                transient_event_app = Some(app_id.clone());
                let event = if datagram {
                    Event::SessionDatagram {
                        session_id,
                        payload,
                    }
                } else {
                    Event::SessionData {
                        session_id,
                        payload,
                    }
                };
                push_event(&mut state, &app_id, event);
            }
            PeerFrame::Message { .. } => return,
            PeerFrame::DevicePairRequest { .. }
            | PeerFrame::DevicePairApproved { .. }
            | PeerFrame::DevicePairDenied { .. }
            | PeerFrame::DevicePairCommitted => return,
            PeerFrame::AccountHello { .. }
            | PeerFrame::ConnectionRequest { .. }
            | PeerFrame::ConnectionDecision { .. }
            | PeerFrame::ConnectionDecisionAck { .. }
            | PeerFrame::Disconnect { .. }
            | PeerFrame::DisconnectAck { .. }
            | PeerFrame::GroupSync { .. }
            | PeerFrame::GroupDelete { .. }
            | PeerFrame::DeviceSync { .. }
            | PeerFrame::AccountStateSync { .. }
            | PeerFrame::ResourceMutation { .. }
            | PeerFrame::ResourceMutationChunk { .. } => return,
        }
        if (new_session_rollback.is_some()
            || existing_session_rollback.is_some()
            || event_rollback.is_some())
            && let Err(error) = self.persist(&state)
        {
            if let Some(rollback) = new_session_rollback {
                restore_new_session(&mut state, rollback);
            } else {
                if let Some(rollback) = existing_session_rollback {
                    restore_existing_session_state(&mut state, rollback);
                }
                if let Some(rollback) = event_rollback {
                    restore_app_event_push(&mut state, rollback);
                }
            }
            tracing::warn!("persist incoming peer event: {error}; rolled back in-memory event");
            return;
        }
        drop(state);
        if let Some(app_id) = transient_event_app {
            self.notify_app_event(&app_id);
        }
        if let Some((session_id, status)) = tunnel_status_update
            && let Some(sender) = self.tunnel_status.lock().await.get(&session_id).cloned()
        {
            let _ = sender.send(status);
        }
        if let Some(session_id) = close_session_runtime {
            self.tunnel_inputs.lock().await.remove(&session_id);
            self.tunnel_status.lock().await.remove(&session_id);
        }
    }

    async fn finalize_device_pairing(&self, peer: [u8; 32]) -> bool {
        let device_id = hex::encode(peer);
        let mut state = self.state.lock().await;
        let Some(code_hash) = state.pending_pairing_commits.get(&device_id).cloned() else {
            return false;
        };
        let previous_invites = state.device_invites.clone();
        let previous_requests = state.device_pairing_requests.clone();
        let previous_commits = state.pending_pairing_commits.clone();
        let consumed_code = state
            .device_invites
            .iter()
            .find(|invite| invite.code_hash == code_hash)
            .map(|invite| invite.code.clone())
            .filter(|code| !code.is_empty());
        state
            .pending_pairing_commits
            .retain(|_, pending_hash| pending_hash != &code_hash);
        state
            .device_pairing_requests
            .retain(|request| request.code_hash != code_hash);
        state
            .device_invites
            .retain(|invite| invite.code_hash != code_hash);
        if let Err(error) = self.persist(&state) {
            state.device_invites = previous_invites;
            state.device_pairing_requests = previous_requests;
            state.pending_pairing_commits = previous_commits;
            tracing::warn!(%error, %device_id, "failed to finalize durable device pairing");
            return false;
        }
        drop(state);
        if let (Some(network), Some(code)) = (&self.network, consumed_code)
            && let Err(error) = network.unannounce_pairing_code(&code).await
        {
            tracing::debug!(%error, "failed to stop consumed pairing-code announcement");
        }
        self.event_notify.notify_waiters();
        self.broadcast_devices().await;
        true
    }

    async fn handle_device_pair_request(
        &self,
        peer: [u8; 32],
        code: &str,
        device_name: &str,
        platform: &str,
    ) {
        if self.pairing_seed.is_none()
            || device_name.len() > MAX_DEVICE_NAME_BYTES
            || platform.len() > MAX_DEVICE_PLATFORM_BYTES
        {
            return;
        }
        let now = unix_millis();
        let mut state = self.state.lock().await;
        let Some(invite) = state
            .device_invites
            .iter()
            .find(|invite| invite.expires_at > now && invite.code_hash == hash_device_invite(code))
        else {
            return;
        };
        let id = hex::encode(peer);
        if state
            .devices
            .iter()
            .any(|device| device.id == id && device.revoked)
        {
            return;
        }
        let expires_at = invite.expires_at;
        let code_hash = invite.code_hash.clone();
        if state
            .pending_pairing_commits
            .values()
            .any(|pending_hash| pending_hash == &code_hash)
        {
            return;
        }
        let device_name = fallback_name(device_name, "Device");
        let platform = fallback_name(platform, "Android");
        if state
            .device_pairing_requests
            .iter()
            .any(|request| request.id == id && request.expires_at > now)
        {
            // Pairing requests are immutable once pending. This prevents a holder of
            // the pairing capability from forcing registry rewrites by varying display
            // metadata on retries.
            return;
        }
        if state
            .device_pairing_requests
            .iter()
            .filter(|request| request.expires_at > now)
            .count()
            >= MAX_PENDING_DEVICE_PAIRING_REQUESTS
        {
            return;
        }
        let previous_requests = state.device_pairing_requests.clone();
        state
            .device_pairing_requests
            .retain(|request| request.expires_at > now);
        state
            .device_pairing_requests
            .push(StoredDevicePairingRequest {
                id,
                device_name,
                platform,
                requested_at: now,
                expires_at,
                code_hash,
            });
        if let Err(error) = self.persist(&state) {
            state.device_pairing_requests = previous_requests;
            tracing::warn!(%error, "failed to persist device pairing request; rolled back in-memory request");
            return;
        }
        self.event_notify.notify_waiters();
    }

    async fn open_local_tcp_forward(
        &self,
        app_id: &str,
        target: Target,
        tunnel_id: String,
    ) -> Response {
        if !validate_resource_id(&tunnel_id) {
            return rejected("tunnel", "invalid remote tunnel id");
        }
        let relay_permit = match self.active_tunnel_relays.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return rejected("tunnel_limit", "active tunnel relay limit reached"),
        };
        let listener = match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await
        {
            Ok(listener) => listener,
            Err(error) => return rejected("network", &format!("bind loopback forward: {error}")),
        };
        let port = match listener.local_addr() {
            Ok(address) => address.port(),
            Err(error) => {
                return rejected("network", &format!("inspect loopback forward: {error}"));
            }
        };
        let (session, peers) = {
            let mut state = self.state.lock().await;
            if let Err(response) = Self::validate_target(&state, &target) {
                return *response;
            }
            if matches!(target, Target::Group { .. }) {
                return rejected(
                    "target",
                    "a local TCP forward must target one account or device, not an entire group",
                );
            }
            let mut peers = self.resolve_target_transports(&state, &target);
            peers.truncate(1);
            let Some(capacity_rollback) = Self::ensure_session_capacity(&mut state) else {
                return rejected("session_limit", "durable session limit reached");
            };
            let session = SessionRecord {
                id: new_id(),
                owner_app: app_id.into(),
                target: target.clone(),
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                metadata: BTreeMap::from([
                    ("tunnel_id".into(), tunnel_id.clone()),
                    ("centeral.local_forward".into(), "true".into()),
                ]),
                created_at: unix_millis(),
            };
            let routes = Self::target_session_routes(&state, &session.target);
            let previous_routes = state.session_routes.get(&session.id).cloned();
            state.sessions.push(session.clone());
            state.session_routes.insert(session.id.clone(), routes);
            let event_rollback = push_event_with_rollback(
                &mut state,
                app_id,
                Event::SessionChanged(session.clone()),
            );
            if let Err(error) = self.persist(&state) {
                restore_new_session(
                    &mut state,
                    NewSessionRollback {
                        session_id: session.id.clone(),
                        previous_routes,
                        capacity: capacity_rollback,
                        event: event_rollback,
                    },
                );
                return rejected("storage", &error);
            }
            (session, peers)
        };

        let forward_id = new_id();
        let (input, mut incoming) = tokio::sync::mpsc::channel::<Vec<u8>>(MAX_RELIABLE_RELAY_QUEUE);
        let (status_tx, mut status_rx) = watch::channel(SessionStatus::Requested);
        self.tunnel_inputs.lock().await.insert(
            session.id.clone(),
            TunnelInput {
                datagram: false,
                sender: input,
            },
        );
        self.tunnel_status
            .lock()
            .await
            .insert(session.id.clone(), status_tx);
        if let Err(error) = self
            .send_transport_frame(
                peers,
                PeerFrame::SessionRequest {
                    app_id: app_id.into(),
                    session: session.clone(),
                },
            )
            .await
        {
            // Local forwards use the same durable requested-session state as
            // OpenTunnel. Keep the loopback listener alive while the target is
            // offline; reconnect replay can establish the session later.
            tracing::debug!(%error, session_id = %session.id, "local-forward request queued for reconnect replay");
        }

        let inputs = self.tunnel_inputs.clone();
        let statuses = self.tunnel_status.clone();
        let forwards = self.local_forwards.clone();
        let network = self.network.clone();
        let service = self.clone();
        let task_session_id = session.id.clone();
        let task_forward_id = forward_id.clone();
        let task_app_id = app_id.to_string();
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _relay_permit = relay_permit;
            if start_rx.await.is_err() {
                return;
            }
            let relay = async {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    loop {
                        match *status_rx.borrow() {
                            SessionStatus::Open => return Ok(()),
                            SessionStatus::Rejected | SessionStatus::Closed => {
                                return Err("remote tunnel was rejected".to_string());
                            }
                            SessionStatus::Requested => {}
                        }
                        status_rx.changed().await.map_err(|_| "remote tunnel closed".to_string())?;
                    }
                })
                .await
                .map_err(|_| "remote tunnel timed out".to_string())??;
                let peer = service
                    .resolve_session_peers_matching(&task_session_id, true)
                    .await
                    .into_iter()
                    .next()
                    .ok_or_else(|| "opened tunnel has no connected transport".to_string())?;
                let (mut socket, _) = tokio::time::timeout(
                    std::time::Duration::from_secs(120),
                    listener.accept(),
                )
                .await
                .map_err(|_| "local client did not connect".to_string())?
                .map_err(|error| error.to_string())?;
                let mut buffer = vec![0; 64 * 1024];
                loop {
                    tokio::select! {
                        input = incoming.recv() => {
                            let Some(payload) = input else { break };
                            use tokio::io::AsyncWriteExt;
                            socket.write_all(&payload).await.map_err(|error| error.to_string())?;
                        }
                        read = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer) => {
                            let length = read.map_err(|error| error.to_string())?;
                            if length == 0 {
                                break;
                            }
                            send_network_value(&network, peer, &SessionPayloadFrameRef {
                                frame: "session_payload",
                                app_id: &task_app_id,
                                session_id: &task_session_id,
                                payload: &buffer[..length],
                                datagram: false,
                            }).await?;
                        }
                        changed = status_rx.changed() => {
                            if changed.is_err() || matches!(*status_rx.borrow(), SessionStatus::Rejected | SessionStatus::Closed) {
                                break;
                            }
                        }
                    }
                }
                Ok::<(), String>(())
            }
            .await;
            inputs.lock().await.remove(&task_session_id);
            statuses.lock().await.remove(&task_session_id);
            forwards.lock().await.remove(&task_forward_id);
            let final_status = match *status_rx.borrow() {
                SessionStatus::Requested | SessionStatus::Rejected => SessionStatus::Rejected,
                SessionStatus::Open | SessionStatus::Closed => SessionStatus::Closed,
            };
            match service
                .record_session_status(&task_app_id, &task_session_id, final_status)
                .await
            {
                Ok(()) => {
                    if let Some(peer) = service
                        .resolve_session_peers(&task_session_id)
                        .await
                        .into_iter()
                        .next()
                    {
                        let _ = send_network_frame(
                            &network,
                            peer,
                            &PeerFrame::SessionState {
                                app_id: task_app_id,
                                session_id: task_session_id.clone(),
                                status: final_status,
                            },
                        )
                        .await;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, session_id = %task_session_id, "failed to persist local-forward terminal state");
                }
            }
            if let Err(error) = relay {
                tracing::debug!(%error, session_id = %task_session_id, "local forward relay stopped");
            }
        });
        self.local_forwards.lock().await.insert(
            forward_id.clone(),
            LocalForwardTask {
                session_id: session.id.clone(),
                app_id: app_id.to_string(),
                abort: task.abort_handle(),
            },
        );
        if start_tx.send(()).is_err() {
            self.local_forwards.lock().await.remove(&forward_id);
            return rejected("runtime", "local forward task stopped before startup");
        }
        Response::LocalForward(LocalForwardRecord {
            id: forward_id,
            session_id: session.id,
            target,
            tunnel_id,
            host: std::net::Ipv4Addr::LOCALHOST.to_string(),
            port,
        })
    }

    async fn close_local_forward(&self, app_id: &str, forward_id: &str) -> Response {
        let (session_id, task_app_id) = {
            let forwards = self.local_forwards.lock().await;
            let Some(task) = forwards.get(forward_id) else {
                return rejected("not_found", "local forward does not exist");
            };
            if task.app_id != app_id {
                return rejected(
                    "permission_denied",
                    "local forward belongs to another application",
                );
            }
            (task.session_id.clone(), task.app_id.clone())
        };
        let peers = self.resolve_session_peers(&session_id).await;
        if let Err(error) = self
            .record_session_status(&task_app_id, &session_id, SessionStatus::Closed)
            .await
        {
            return rejected("storage", &error);
        }
        let Some(task) = self.local_forwards.lock().await.remove(forward_id) else {
            return rejected("not_found", "local forward disappeared");
        };
        task.abort.abort();
        self.tunnel_inputs.lock().await.remove(&session_id);
        self.tunnel_status.lock().await.remove(&session_id);
        if let Err(error) = self
            .send_transport_frame(
                peers,
                PeerFrame::SessionState {
                    app_id: task_app_id,
                    session_id,
                    status: SessionStatus::Closed,
                },
            )
            .await
        {
            tracing::debug!(%error, "closed local-forward state queued for reconnect replay");
        }
        Response::Applied
    }

    async fn handle_tunnel_request(
        &self,
        peer: [u8; 32],
        frame_app_id: &str,
        mut session: SessionRecord,
    ) {
        if session.owner_app != frame_app_id || session.status != SessionStatus::Requested {
            return;
        }
        let Some(tunnel_id) = session.metadata.get("tunnel_id").cloned() else {
            return;
        };
        let peer_account = self.peer_account_id(peer);
        let peer_device = hex::encode(peer);
        let tunnel = {
            let state = self.state.lock().await;
            if !Self::incoming_target_allowed(&state, &peer_account, &session.target) {
                return;
            }
            let (expected, expected_protocol) = if session.transport == SessionTransport::Datagram {
                (TunnelTransport::Udp, "centeral.tunnel.udp")
            } else {
                (TunnelTransport::Tcp, "centeral.tunnel.tcp")
            };
            if session.protocol != expected_protocol {
                return;
            }
            state
                .tunnels
                .iter()
                .find(|tunnel| {
                    tunnel.owner_app == session.owner_app
                        && tunnel.id == tunnel_id
                        && tunnel.transport == expected
                })
                .filter(|tunnel| {
                    tunnel.allowed.iter().any(|target| match target {
                        Target::Account { public_key } => public_key == &peer_account,
                        Target::Device { device_id } => device_id == &peer_device,
                        Target::Group { group_id } => state.groups.iter().any(|group| {
                            group.id == *group_id
                                && group
                                    .members
                                    .iter()
                                    .any(|member| member.public_key == peer_account)
                        }),
                    }) || state
                        .devices
                        .iter()
                        .any(|device| device.id == peer_device && !device.revoked)
                })
                .cloned()
        };
        let Some(tunnel) = tunnel else {
            let _ = self
                .send_transport_frame_to(
                    &[peer],
                    PeerFrame::SessionState {
                        app_id: session.owner_app.clone(),
                        session_id: session.id.clone(),
                        status: SessionStatus::Rejected,
                    },
                )
                .await;
            return;
        };
        let transport = match tunnel.transport {
            TunnelTransport::Tcp => centeral_core::tunnel::Transport::Tcp,
            TunnelTransport::Udp => centeral_core::tunnel::Transport::Udp,
        };
        let request = match centeral_core::tunnel::TunnelRequest::new(
            tunnel.id,
            transport,
            tunnel.host,
            tunnel.port,
        ) {
            Ok(request) => request,
            Err(_) => {
                let _ = self
                    .send_transport_frame_to(
                        &[peer],
                        PeerFrame::SessionState {
                            app_id: session.owner_app.clone(),
                            session_id: session.id.clone(),
                            status: SessionStatus::Rejected,
                        },
                    )
                    .await;
                return;
            }
        };

        if self.tunnel_inputs.lock().await.contains_key(&session.id) {
            let _ = self
                .send_transport_frame_to(
                    &[peer],
                    PeerFrame::SessionState {
                        app_id: session.owner_app.clone(),
                        session_id: session.id.clone(),
                        status: SessionStatus::Open,
                    },
                )
                .await;
            return;
        }
        let relay_permit = match self.active_tunnel_relays.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let _ = self
                    .send_transport_frame_to(
                        &[peer],
                        PeerFrame::SessionState {
                            app_id: session.owner_app.clone(),
                            session_id: session.id.clone(),
                            status: SessionStatus::Rejected,
                        },
                    )
                    .await;
                return;
            }
        };

        let route = SessionRoute {
            account_public_key: peer_account,
            device_id: Some(peer_device),
            initiated_by_local: false,
            status: SessionStatus::Open,
        };
        let datagram = request.transport == centeral_core::tunnel::Transport::Udp;
        let relay_queue = if datagram {
            MAX_DATAGRAM_RELAY_QUEUE
        } else {
            MAX_RELIABLE_RELAY_QUEUE
        };
        let (input, mut incoming) = tokio::sync::mpsc::channel::<Vec<u8>>(relay_queue);

        match request.transport {
            centeral_core::tunnel::Transport::Tcp => {
                let socket = match tokio::net::TcpStream::connect((
                    request.host.as_str(),
                    request.port,
                ))
                .await
                {
                    Ok(socket) => socket,
                    Err(error) => {
                        tracing::debug!(%error, session_id = %session.id, "rejecting tunnel because local TCP service is unavailable");
                        let _ = self
                            .send_transport_frame_to(
                                &[peer],
                                PeerFrame::SessionState {
                                    app_id: session.owner_app.clone(),
                                    session_id: session.id.clone(),
                                    status: SessionStatus::Rejected,
                                },
                            )
                            .await;
                        return;
                    }
                };
                session.status = SessionStatus::Open;
                if let Err(error) = self
                    .persist_incoming_tunnel_session(&session, route.clone())
                    .await
                {
                    tracing::warn!(%error, session_id = %session.id, "failed to persist accepted TCP tunnel session");
                    return;
                }
                self.tunnel_inputs.lock().await.insert(
                    session.id.clone(),
                    TunnelInput {
                        datagram,
                        sender: input,
                    },
                );
                let service = self.clone();
                let network = self.network.clone();
                let inputs = self.tunnel_inputs.clone();
                let session_id = session.id.clone();
                let app_id = session.owner_app.clone();
                tokio::spawn(async move {
                    let _relay_permit = relay_permit;
                    let mut socket = socket;
                    let mut buffer = vec![0; 64 * 1024];
                    let result = async {
                        loop {
                            tokio::select! {
                                input = incoming.recv() => {
                                    let Some(payload) = input else { break };
                                    use tokio::io::AsyncWriteExt;
                                    socket.write_all(&payload).await.map_err(|error| error.to_string())?;
                                }
                                read = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer) => {
                                    let length = read.map_err(|error| error.to_string())?;
                                    if length == 0 {
                                        break;
                                    }
                                    send_network_value(&network, peer, &SessionPayloadFrameRef {
                                        frame: "session_payload",
                                        app_id: &app_id,
                                        session_id: &session_id,
                                        payload: &buffer[..length],
                                        datagram: false,
                                    }).await?;
                                }
                            }
                        }
                        Ok::<(), String>(())
                    }.await;
                    inputs.lock().await.remove(&session_id);
                    if let Err(error) = service
                        .record_session_status(&app_id, &session_id, SessionStatus::Closed)
                        .await
                    {
                        tracing::warn!(%error, %session_id, "failed to persist closed TCP tunnel session");
                    }
                    if let Err(error) = result {
                        tracing::debug!(%error, %session_id, "TCP tunnel relay ended with error");
                    }
                    let _ = send_network_frame(
                        &network,
                        peer,
                        &PeerFrame::SessionState {
                            app_id,
                            session_id,
                            status: SessionStatus::Closed,
                        },
                    )
                    .await;
                });
            }
            centeral_core::tunnel::Transport::Udp => {
                let socket = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
                    Ok(socket) => socket,
                    Err(error) => {
                        tracing::debug!(%error, session_id = %session.id, "rejecting tunnel because UDP socket could not bind");
                        let _ = self
                            .send_transport_frame_to(
                                &[peer],
                                PeerFrame::SessionState {
                                    app_id: session.owner_app.clone(),
                                    session_id: session.id.clone(),
                                    status: SessionStatus::Rejected,
                                },
                            )
                            .await;
                        return;
                    }
                };
                if let Err(error) = socket.connect((request.host.as_str(), request.port)).await {
                    tracing::debug!(%error, session_id = %session.id, "rejecting tunnel because UDP destination is unavailable");
                    let _ = self
                        .send_transport_frame_to(
                            &[peer],
                            PeerFrame::SessionState {
                                app_id: session.owner_app.clone(),
                                session_id: session.id.clone(),
                                status: SessionStatus::Rejected,
                            },
                        )
                        .await;
                    return;
                }
                session.status = SessionStatus::Open;
                if let Err(error) = self.persist_incoming_tunnel_session(&session, route).await {
                    tracing::warn!(%error, session_id = %session.id, "failed to persist accepted UDP tunnel session");
                    return;
                }
                self.tunnel_inputs.lock().await.insert(
                    session.id.clone(),
                    TunnelInput {
                        datagram,
                        sender: input,
                    },
                );
                let service = self.clone();
                let network = self.network.clone();
                let inputs = self.tunnel_inputs.clone();
                let session_id = session.id.clone();
                let app_id = session.owner_app.clone();
                tokio::spawn(async move {
                    let _relay_permit = relay_permit;
                    let mut buffer = vec![0; MAX_DATAGRAM];
                    let result = async {
                        loop {
                            tokio::select! {
                                input = incoming.recv() => {
                                    let Some(payload) = input else { break };
                                    let sent = socket.send(&payload).await.map_err(|error| error.to_string())?;
                                    if sent != payload.len() {
                                        return Err(format!("partial UDP tunnel write: sent {sent} of {} bytes", payload.len()));
                                    }
                                }
                                read = socket.recv(&mut buffer) => {
                                    let length = read.map_err(|error| error.to_string())?;
                                    send_network_value(&network, peer, &SessionPayloadFrameRef {
                                        frame: "session_payload",
                                        app_id: &app_id,
                                        session_id: &session_id,
                                        payload: &buffer[..length],
                                        datagram: true,
                                    }).await?;
                                }
                            }
                        }
                        Ok::<(), String>(())
                    }.await;
                    inputs.lock().await.remove(&session_id);
                    if let Err(error) = service
                        .record_session_status(&app_id, &session_id, SessionStatus::Closed)
                        .await
                    {
                        tracing::warn!(%error, %session_id, "failed to persist closed UDP tunnel session");
                    }
                    if let Err(error) = result {
                        tracing::debug!(%error, %session_id, "UDP tunnel relay ended with error");
                    }
                    let _ = send_network_frame(
                        &network,
                        peer,
                        &PeerFrame::SessionState {
                            app_id,
                            session_id,
                            status: SessionStatus::Closed,
                        },
                    )
                    .await;
                });
            }
        }

        let _ = self
            .send_transport_frame_to(
                &[peer],
                PeerFrame::SessionState {
                    app_id: session.owner_app,
                    session_id: session.id,
                    status: SessionStatus::Open,
                },
            )
            .await;
    }

    async fn persist_incoming_tunnel_session(
        &self,
        session: &SessionRecord,
        route: SessionRoute,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let existing_session = state
            .sessions
            .iter()
            .find(|existing| existing.id == session.id)
            .cloned();
        if let Some(existing) = existing_session.as_ref() {
            if !Self::same_session_identity(existing, session)
                || matches!(
                    existing.status,
                    SessionStatus::Rejected | SessionStatus::Closed
                )
            {
                return Err("conflicting or terminal tunnel session id".into());
            }
            let duplicate_session = existing.status == session.status;
            let duplicate_route = state
                .session_routes
                .get(&session.id)
                .is_some_and(|routes| routes.iter().any(|existing| existing == &route));
            if duplicate_session && duplicate_route {
                return Ok(());
            }
        }
        if !Self::session_route_capacity_available(&state, &session.id, &route) {
            return Err("session route limit reached".into());
        }

        let existing_rollback = if existing_session.is_some() {
            snapshot_existing_session_state(&state, &session.owner_app, &session.id)
        } else {
            None
        };
        let capacity_rollback = if existing_session.is_none() {
            Some(
                Self::ensure_session_capacity(&mut state)
                    .ok_or_else(|| "durable session limit reached".to_string())?,
            )
        } else {
            None
        };
        let previous_routes = existing_session
            .is_none()
            .then(|| state.session_routes.get(&session.id).cloned())
            .flatten();
        match state
            .sessions
            .iter_mut()
            .find(|existing| existing.id == session.id)
        {
            Some(existing) => existing.status = session.status,
            None => state.sessions.push(session.clone()),
        }
        let routes = state.session_routes.entry(session.id.clone()).or_default();
        if let Some(existing) = routes.iter_mut().find(|existing| {
            existing.account_public_key == route.account_public_key
                && existing.device_id == route.device_id
        }) {
            *existing = route;
        } else {
            routes.push(route);
        }
        let event_rollback = push_event_with_rollback(
            &mut state,
            &session.owner_app,
            Event::SessionChanged(session.clone()),
        );
        if let Err(error) = self.persist(&state) {
            if let Some(rollback) = existing_rollback {
                restore_existing_session_state(&mut state, rollback);
                restore_app_event_push(&mut state, event_rollback);
            } else if let Some(capacity) = capacity_rollback {
                restore_new_session(
                    &mut state,
                    NewSessionRollback {
                        session_id: session.id.clone(),
                        previous_routes,
                        capacity,
                        event: event_rollback,
                    },
                );
            }
            return Err(error);
        }
        Ok(())
    }

    async fn send_direct_peer_frame(
        &self,
        peer: [u8; 32],
        frame: &PeerFrame,
    ) -> Result<(), String> {
        let network = self
            .network
            .as_ref()
            .ok_or_else(|| "network is unavailable".to_string())?;
        let (bytes, _serialization_permit) = self
            .serialize_peer_value(frame, "peer frame exceeds maximum size")
            .await?;
        network.send_shared(peer, bytes).await
    }

    async fn send_pending_connection_request(&self, peer: [u8; 32], account: &str) {
        let message = {
            let state = self.state.lock().await;
            state
                .connection_requests
                .iter()
                .find(|request| request.public_key == account && !request.incoming)
                .map(|request| request.message.clone())
        };
        if let Some(message) = message {
            let _ = self
                .send_direct_peer_frame(peer, &PeerFrame::ConnectionRequest { message })
                .await;
        }
    }

    async fn send_pending_connection_decision(&self, peer: [u8; 32], account: &str) {
        let decision = self
            .state
            .lock()
            .await
            .pending_connection_decisions
            .get(account)
            .copied();
        if let Some(accepted) = decision {
            let _ = self
                .send_direct_peer_frame(peer, &PeerFrame::ConnectionDecision { accepted })
                .await;
        }
    }

    async fn send_pending_connection_decision_to_account(&self, account: &str) {
        let decision = self
            .state
            .lock()
            .await
            .pending_connection_decisions
            .get(account)
            .copied();
        let (Some(accepted), Ok(account_key)) = (decision, decode_public_key(account)) else {
            return;
        };
        let _ = self
            .send_single_account_frame(account_key, PeerFrame::ConnectionDecision { accepted })
            .await;
    }

    async fn send_connection_decision_ack(&self, peer: [u8; 32], accepted: bool) {
        if let Err(error) = self
            .send_direct_peer_frame(peer, &PeerFrame::ConnectionDecisionAck { accepted })
            .await
        {
            tracing::debug!(%error, peer = %hex::encode(peer), "failed to acknowledge connection decision");
        }
    }

    async fn has_pending_disconnect(&self, account: &str) -> bool {
        self.state
            .lock()
            .await
            .pending_disconnects
            .contains_key(account)
    }

    async fn send_pending_disconnect(&self, peer: [u8; 32], account: &str) {
        let id = self
            .state
            .lock()
            .await
            .pending_disconnects
            .get(account)
            .cloned();
        if let Some(id) = id {
            let _ = self
                .send_direct_peer_frame(peer, &PeerFrame::Disconnect { id })
                .await;
        }
    }

    async fn handle_disconnect_ack(&self, peer: [u8; 32], id: &str) {
        let account = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        if account == state.local_public_key
            || state.pending_disconnects.get(&account).map(String::as_str) != Some(id)
        {
            return;
        }
        let previous_disconnect = state.pending_disconnects.remove(&account);
        let revision_mask = AccountStateSyncChangeMask {
            pending_disconnects: true,
            ..Default::default()
        };
        let mut revision_rollback = AccountRevisionRollback::snapshot(&state, revision_mask);
        if let Err(error) =
            prepare_account_state_revision_scoped(&mut state, &mut revision_rollback, revision_mask)
                .and_then(|_| self.persist(&state))
        {
            if let Some(previous_disconnect) = previous_disconnect {
                state
                    .pending_disconnects
                    .insert(account.clone(), previous_disconnect);
            }
            revision_rollback.restore(&mut state);
            tracing::error!(%error, "failed to persist disconnect acknowledgement; rolled back in-memory mutation");
            return;
        }
        drop(revision_rollback);
        drop(state);
        self.broadcast_current_account_state().await;
        self.disconnect_account_transports(&account).await;
        self.peer_accounts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, mapped| mapped != &account);
    }

    async fn send_pending_disconnect_to_account(&self, account: &str) {
        let Some(id) = self
            .state
            .lock()
            .await
            .pending_disconnects
            .get(account)
            .cloned()
        else {
            return;
        };
        let Ok(account_key) = decode_public_key(account) else {
            return;
        };
        let _ = self
            .send_single_account_frame(account_key, PeerFrame::Disconnect { id })
            .await;
    }

    fn peer_account_id(&self, peer: [u8; 32]) -> String {
        self.peer_accounts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&peer)
            .cloned()
            .unwrap_or_else(|| hex::encode(peer))
    }

    fn peer_has_account_proof(&self, peer: [u8; 32]) -> bool {
        self.peer_accounts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&peer)
    }

    async fn account_control_frame_allowed(&self, peer: [u8; 32]) -> bool {
        if self.pairing_seed.is_some() && !self.peer_has_account_proof(peer) {
            return false;
        }
        let account = self.peer_account_id(peer);
        account != self.state.lock().await.local_public_key
    }

    async fn peer_is_trusted(&self, peer: [u8; 32]) -> bool {
        if self.pairing_seed.is_some() && !self.peer_has_account_proof(peer) {
            return false;
        }
        let peer_device = hex::encode(peer);
        let peer_account = self.peer_account_id(peer);
        let state = self.state.lock().await;
        state.devices.iter().any(|device| {
            device.id == peer_device && !device.revoked && peer_account == state.local_public_key
        }) || state.people.iter().any(|person| {
            person.public_key == peer_account && person.status == ConnectionStatus::Connected
        })
    }

    fn app_accepts_protocol(state: &ServiceState, app_id: &str, protocol: &str) -> bool {
        state
            .apps
            .iter()
            .find(|app| app.id == app_id)
            .is_some_and(|app| {
                app.protocols
                    .iter()
                    .any(|registered| registered == protocol)
            })
    }

    fn incoming_target_allowed(state: &ServiceState, peer_account: &str, target: &Target) -> bool {
        match target {
            Target::Account { public_key } => public_key == &state.local_public_key,
            Target::Device { device_id } => device_id == &state.current_device_id,
            Target::Group { group_id } => state.groups.iter().any(|group| {
                group.id == *group_id
                    && group
                        .members
                        .iter()
                        .any(|member| member.public_key == state.local_public_key)
                    && group
                        .members
                        .iter()
                        .any(|member| member.public_key == peer_account)
            }),
        }
    }

    fn ensure_session_capacity(state: &mut ServiceState) -> Option<SessionCapacityRollback> {
        if state.sessions.len() < MAX_DURABLE_SESSIONS {
            return Some(SessionCapacityRollback::default());
        }
        let remove_count = state
            .sessions
            .len()
            .saturating_sub(MAX_DURABLE_SESSIONS - 1);
        if remove_count == 1 {
            let (index, _) = state
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| {
                    matches!(
                        session.status,
                        SessionStatus::Rejected | SessionStatus::Closed
                    )
                })
                .min_by_key(|(_, session)| session.created_at)?;
            let session = state.sessions.remove(index);
            let routes = state.session_routes.remove(&session.id);
            return Some(SessionCapacityRollback {
                removed: vec![RemovedSessionRollback {
                    index,
                    session,
                    routes,
                }],
            });
        }

        let mut terminal = state
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                matches!(
                    session.status,
                    SessionStatus::Rejected | SessionStatus::Closed
                )
            })
            .map(|(index, session)| (session.created_at, index))
            .collect::<Vec<_>>();
        if terminal.len() < remove_count {
            return None;
        }
        terminal.sort_by_key(|(created_at, _)| *created_at);
        let mut selected = terminal
            .into_iter()
            .take(remove_count)
            .map(|(_, index)| index)
            .collect::<Vec<_>>();
        selected.sort_unstable_by(|left, right| right.cmp(left));
        let mut removed = Vec::with_capacity(selected.len());
        for index in selected {
            let session = state.sessions.remove(index);
            let routes = state.session_routes.remove(&session.id);
            removed.push(RemovedSessionRollback {
                index,
                session,
                routes,
            });
        }
        Some(SessionCapacityRollback { removed })
    }

    fn session_route_capacity_available(
        state: &ServiceState,
        session_id: &str,
        route: &SessionRoute,
    ) -> bool {
        state.session_routes.get(session_id).is_none_or(|routes| {
            routes.iter().any(|existing| {
                existing.account_public_key == route.account_public_key
                    && existing.device_id == route.device_id
            }) || routes.len() < MAX_SESSION_ROUTES
        })
    }

    fn target_session_routes(state: &ServiceState, target: &Target) -> Vec<SessionRoute> {
        match target {
            Target::Account { public_key } => vec![SessionRoute {
                account_public_key: public_key.clone(),
                device_id: None,
                initiated_by_local: true,
                status: SessionStatus::Requested,
            }],
            Target::Device { device_id } => vec![SessionRoute {
                account_public_key: state.local_public_key.clone(),
                device_id: Some(device_id.clone()),
                initiated_by_local: true,
                status: SessionStatus::Requested,
            }],
            Target::Group { group_id } => state
                .groups
                .iter()
                .find(|group| group.id == *group_id)
                .into_iter()
                .flat_map(|group| group.members.iter())
                .filter(|member| member.public_key != state.local_public_key)
                .map(|member| SessionRoute {
                    account_public_key: member.public_key.clone(),
                    device_id: None,
                    initiated_by_local: true,
                    status: SessionStatus::Requested,
                })
                .collect(),
        }
    }

    fn route_matches_peer(&self, route: &SessionRoute, peer: [u8; 32]) -> bool {
        let device_id = hex::encode(peer);
        if let Some(expected_device) = route.device_id.as_deref() {
            return expected_device == device_id;
        }
        if decode_public_key(&route.account_public_key).is_ok_and(|account| account == peer) {
            return true;
        }
        self.peer_accounts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&peer)
            .is_some_and(|account| account == &route.account_public_key)
    }

    async fn resolve_session_peers_matching(
        &self,
        session_id: &str,
        open_only: bool,
    ) -> Vec<[u8; 32]> {
        let (account_keys, direct_devices) = {
            let state = self.state.lock().await;
            let Some(routes) = state.session_routes.get(session_id) else {
                return Vec::new();
            };
            let mut account_keys = Vec::with_capacity(routes.len());
            let mut direct_devices = Vec::new();
            for route in routes {
                if open_only && route.status != SessionStatus::Open {
                    continue;
                }
                if let Some(device_id) = route.device_id.as_deref() {
                    if let Ok(device) = decode_public_key(device_id) {
                        direct_devices.push(device);
                    }
                } else if let Ok(account) = decode_public_key(&route.account_public_key) {
                    account_keys.push(account);
                }
            }
            (account_keys, direct_devices)
        };

        // Session routes historically resolve account targets through the bound
        // transport map rather than implicitly treating the account key itself as
        // a transport. Preserve that behavior while avoiding one full map scan per
        // route.
        let mut peers = self.resolve_account_transports_matching(account_keys, false);
        if let Some(network) = self.network.as_ref() {
            peers.extend(
                direct_devices
                    .into_iter()
                    .filter(|device| network.is_connected(device)),
            );
        }
        peers.sort_unstable();
        peers.dedup();
        peers
    }

    async fn resolve_session_peers(&self, session_id: &str) -> Vec<[u8; 32]> {
        self.resolve_session_peers_matching(session_id, false).await
    }

    async fn resolve_open_session_peers(&self, session_id: &str) -> Vec<[u8; 32]> {
        self.resolve_session_peers_matching(session_id, true).await
    }

    fn tunnel_route_allowed(
        state: &ServiceState,
        tunnel: &TunnelRecord,
        route: &SessionRoute,
    ) -> bool {
        if route.account_public_key == state.local_public_key
            && let Some(device_id) = route.device_id.as_deref()
            && state
                .devices
                .iter()
                .any(|device| device.id == device_id && !device.revoked)
        {
            return true;
        }

        tunnel.allowed.iter().any(|target| match target {
            Target::Account { public_key } => public_key == &route.account_public_key,
            Target::Device { device_id } => route.device_id.as_deref() == Some(device_id.as_str()),
            Target::Group { group_id } => state.groups.iter().any(|group| {
                group.id == *group_id
                    && group
                        .members
                        .iter()
                        .any(|member| member.public_key == route.account_public_key)
            }),
        })
    }

    fn close_invalid_tunnel_sessions(
        state: &mut ServiceState,
        owner_app: &str,
        tunnel_id: &str,
        force_close: bool,
        mut rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String)> {
        let tunnel_index = state
            .tunnels
            .iter()
            .position(|tunnel| tunnel.owner_app == owner_app && tunnel.id == tunnel_id);
        let mut closed = Vec::new();
        for index in 0..state.sessions.len() {
            let should_close =
                {
                    let session = &state.sessions[index];
                    let tunnel = tunnel_index.and_then(|index| state.tunnels.get(index));
                    session.owner_app == owner_app
                        && session
                            .metadata
                            .get("tunnel_id")
                            .is_some_and(|id| id == tunnel_id)
                        && matches!(
                            session.status,
                            SessionStatus::Requested | SessionStatus::Open
                        )
                        && state.session_routes.get(&session.id).is_some_and(|routes| {
                            routes.iter().any(|route| !route.initiated_by_local)
                        })
                        && (force_close
                            || tunnel.is_none()
                            || state.session_routes.get(&session.id).is_none_or(|routes| {
                                routes.iter().filter(|route| !route.initiated_by_local).all(
                                    |route| {
                                        tunnel.is_none_or(|tunnel| {
                                            !Self::tunnel_route_allowed(state, tunnel, route)
                                        })
                                    },
                                )
                            }))
                };
            if !should_close {
                continue;
            }
            closed.push(Self::close_tunnel_session_index(
                state,
                index,
                rollback.as_deref_mut(),
            ));
        }
        closed
    }

    fn close_tunnel_session_index(
        state: &mut ServiceState,
        index: usize,
        mut rollback: Option<&mut SessionMutationRollback>,
    ) -> (String, String) {
        if let Some(rollback) = rollback.as_deref_mut() {
            rollback.snapshot_index(state, index);
        }
        let session_id = state.sessions[index].id.clone();
        let owner_app = state.sessions[index].owner_app.clone();
        state.sessions[index].status = SessionStatus::Closed;
        let changed = state.sessions[index].clone();
        if let Some(rollback) = rollback {
            rollback.events.push(push_event_with_rollback(
                state,
                &owner_app,
                Event::SessionChanged(changed),
            ));
        } else {
            push_event(state, &owner_app, Event::SessionChanged(changed));
        }
        if let Some(routes) = state.session_routes.get_mut(&session_id) {
            for route in routes.iter_mut().filter(|route| !route.initiated_by_local) {
                route.status = SessionStatus::Closed;
            }
        }
        (session_id, owner_app)
    }

    fn close_tunnel_session_indices(
        state: &mut ServiceState,
        session_indices: Vec<usize>,
        mut rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String)> {
        let mut closed = Vec::with_capacity(session_indices.len());
        for index in session_indices {
            closed.push(Self::close_tunnel_session_index(
                state,
                index,
                rollback.as_deref_mut(),
            ));
        }
        closed
    }

    fn target_is_group(target: &Target, group_id: &str) -> bool {
        matches!(target, Target::Group { group_id: candidate } if candidate == group_id)
    }

    fn close_group_target_sessions(
        state: &mut ServiceState,
        group_id: &str,
        rollback: &mut SessionMutationRollback,
    ) -> Vec<(String, String)> {
        let mut closed = Vec::new();
        for index in 0..state.sessions.len() {
            if !Self::target_is_group(&state.sessions[index].target, group_id) {
                continue;
            }
            rollback.snapshot_index(state, index);
            let session_id = state.sessions[index].id.clone();
            if let Some(routes) = state.session_routes.get_mut(&session_id) {
                for route in routes {
                    route.status = SessionStatus::Closed;
                }
            }
            state.sessions[index].status = SessionStatus::Closed;
            closed.push((session_id, state.sessions[index].owner_app.clone()));
        }
        closed
    }

    fn close_group_authorized_tunnel_sessions(
        state: &mut ServiceState,
        group_id: &str,
        rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String)> {
        let session_indices = {
            // A group can authorize thousands of tunnels. The old implementation
            // rescanned every durable session once per tunnel. Index the affected
            // tunnel identities with borrowed strings and classify sessions once.
            let affected_tunnels = state
                .tunnels
                .iter()
                .filter(|tunnel| {
                    tunnel
                        .allowed
                        .iter()
                        .any(|target| Self::target_is_group(target, group_id))
                })
                .map(|tunnel| ((tunnel.owner_app.as_str(), tunnel.id.as_str()), tunnel))
                .collect::<HashMap<_, _>>();
            state
                .sessions
                .iter()
                .enumerate()
                .filter_map(|(index, session)| {
                    let tunnel_id = session.metadata.get("tunnel_id")?;
                    let tunnel =
                        affected_tunnels.get(&(session.owner_app.as_str(), tunnel_id.as_str()))?;
                    if !matches!(
                        session.status,
                        SessionStatus::Requested | SessionStatus::Open
                    ) {
                        return None;
                    }
                    state
                        .session_routes
                        .get(&session.id)
                        .filter(|routes| routes.iter().any(|route| !route.initiated_by_local))
                        .filter(|routes| {
                            routes
                                .iter()
                                .filter(|route| !route.initiated_by_local)
                                .all(|route| !Self::tunnel_route_allowed(state, tunnel, route))
                        })
                        .map(|_| index)
                })
                .collect::<Vec<_>>()
        };
        let mut closed = Self::close_tunnel_session_indices(state, session_indices, rollback);
        closed.sort();
        closed.dedup();
        closed
    }

    fn close_all_sessions_for_app(
        state: &mut ServiceState,
        app_id: &str,
        rollback: &mut SessionMutationRollback,
    ) -> Vec<(String, String)> {
        let mut closed = Vec::new();
        for index in 0..state.sessions.len() {
            if state.sessions[index].owner_app != app_id {
                continue;
            }
            rollback.snapshot_index(state, index);
            let session_id = state.sessions[index].id.clone();
            if let Some(routes) = state.session_routes.get_mut(&session_id) {
                for route in routes {
                    route.status = SessionStatus::Closed;
                }
            }
            state.sessions[index].status = SessionStatus::Closed;
            closed.push((session_id, state.sessions[index].owner_app.clone()));
        }
        closed
    }

    fn close_sessions_for_app(
        state: &mut ServiceState,
        app_id: &str,
        mut rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String)> {
        let mut closed = Vec::new();
        for index in 0..state.sessions.len() {
            if state.sessions[index].owner_app != app_id
                || !matches!(
                    state.sessions[index].status,
                    SessionStatus::Requested | SessionStatus::Open
                )
            {
                continue;
            }
            if let Some(rollback) = rollback.as_deref_mut() {
                rollback.snapshot_index(state, index);
            }
            let session_id = state.sessions[index].id.clone();
            if let Some(routes) = state.session_routes.get_mut(&session_id) {
                for route in routes {
                    route.status = SessionStatus::Closed;
                }
            }
            state.sessions[index].status = SessionStatus::Closed;
            closed.push((session_id, state.sessions[index].owner_app.clone()));
        }
        closed
    }

    fn matching_route_targets<F>(state: &ServiceState, predicate: F) -> Vec<SessionRouteTarget>
    where
        F: Fn(&SessionRoute) -> bool,
    {
        // Build one borrowed session-id index instead of performing a linear
        // session lookup for every matching route. Orphan route entries retain
        // their old behavior and are the only case that clones an ID here.
        let session_indices = state
            .sessions
            .iter()
            .enumerate()
            .map(|(index, session)| (session.id.as_str(), index))
            .collect::<HashMap<_, _>>();
        state
            .session_routes
            .iter()
            .filter(|(_, routes)| routes.iter().any(&predicate))
            .map(|(session_id, _)| {
                session_indices
                    .get(session_id.as_str())
                    .copied()
                    .map_or_else(
                        || SessionRouteTarget::Orphan(session_id.clone()),
                        SessionRouteTarget::Session,
                    )
            })
            .collect()
    }

    fn close_account_routes(
        state: &mut ServiceState,
        account_public_key: &str,
        mut rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String, bool)> {
        let targets = Self::matching_route_targets(state, |route| {
            route.account_public_key == account_public_key
                && matches!(route.status, SessionStatus::Requested | SessionStatus::Open)
        });
        let mut closed = Vec::with_capacity(targets.len());
        for target in targets {
            let (session_id, index) = match target {
                SessionRouteTarget::Session(index) => {
                    if let Some(rollback) = rollback.as_deref_mut() {
                        rollback.snapshot_index(state, index);
                    }
                    (state.sessions[index].id.clone(), Some(index))
                }
                SessionRouteTarget::Orphan(session_id) => {
                    if let Some(rollback) = rollback.as_deref_mut() {
                        rollback.snapshot(state, &session_id);
                    }
                    (session_id, None)
                }
            };
            let mut route_changed = false;
            let mut all_terminal = false;
            if let Some(routes) = state.session_routes.get_mut(&session_id) {
                for route in routes.iter_mut().filter(|route| {
                    route.account_public_key == account_public_key
                        && matches!(route.status, SessionStatus::Requested | SessionStatus::Open)
                }) {
                    route.status = SessionStatus::Closed;
                    route_changed = true;
                }
                all_terminal = routes.iter().all(|route| {
                    matches!(
                        route.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    )
                });
            }
            if !route_changed {
                continue;
            }
            let Some(index) = index else {
                continue;
            };
            let owner_app = state.sessions[index].owner_app.clone();
            if all_terminal && state.sessions[index].status != SessionStatus::Closed {
                state.sessions[index].status = SessionStatus::Closed;
                let changed = state.sessions[index].clone();
                if let Some(rollback) = rollback.as_deref_mut() {
                    rollback.events.push(push_event_with_rollback(
                        state,
                        &owner_app,
                        Event::SessionChanged(changed),
                    ));
                } else {
                    push_event(state, &owner_app, Event::SessionChanged(changed));
                }
            }
            closed.push((session_id, owner_app, all_terminal));
        }
        closed
    }

    fn remove_account_connection(
        state: &mut ServiceState,
        account_public_key: &str,
        rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String, bool)> {
        state
            .people
            .retain(|account| account.public_key != account_public_key);
        state
            .connection_requests
            .retain(|request| request.public_key != account_public_key);
        state
            .pending_connection_decisions
            .remove(account_public_key);
        Self::close_account_routes(state, account_public_key, rollback)
    }

    fn close_device_routes(
        state: &mut ServiceState,
        device_id: &str,
        mut rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String)> {
        let targets = Self::matching_route_targets(state, |route| {
            route.device_id.as_deref() == Some(device_id)
                && matches!(route.status, SessionStatus::Requested | SessionStatus::Open)
        });
        let mut closed_sessions = Vec::with_capacity(targets.len());
        for target in targets {
            let (session_id, index) = match target {
                SessionRouteTarget::Session(index) => {
                    if let Some(rollback) = rollback.as_deref_mut() {
                        rollback.snapshot_index(state, index);
                    }
                    (state.sessions[index].id.clone(), Some(index))
                }
                SessionRouteTarget::Orphan(session_id) => {
                    if let Some(rollback) = rollback.as_deref_mut() {
                        rollback.snapshot(state, &session_id);
                    }
                    (session_id, None)
                }
            };
            let mut changed = false;
            let mut all_terminal = false;
            if let Some(routes) = state.session_routes.get_mut(&session_id) {
                for route in routes.iter_mut().filter(|route| {
                    route.device_id.as_deref() == Some(device_id)
                        && matches!(route.status, SessionStatus::Requested | SessionStatus::Open)
                }) {
                    route.status = SessionStatus::Closed;
                    changed = true;
                }
                all_terminal = routes.iter().all(|route| {
                    matches!(
                        route.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    )
                });
            }
            if !changed || !all_terminal {
                continue;
            }
            let Some(index) = index else {
                continue;
            };
            if state.sessions[index].status != SessionStatus::Closed {
                state.sessions[index].status = SessionStatus::Closed;
                let app_id = state.sessions[index].owner_app.clone();
                let changed_session = state.sessions[index].clone();
                if let Some(rollback) = rollback.as_deref_mut() {
                    rollback.events.push(push_event_with_rollback(
                        state,
                        &app_id,
                        Event::SessionChanged(changed_session),
                    ));
                } else {
                    push_event(state, &app_id, Event::SessionChanged(changed_session));
                }
                closed_sessions.push((session_id, app_id));
            }
        }
        closed_sessions
    }

    fn close_group_member_routes(
        state: &mut ServiceState,
        group_id: &str,
        account_public_key: &str,
        mut rollback: Option<&mut SessionMutationRollback>,
    ) -> Vec<(String, String, bool)> {
        let mut closed = Vec::new();
        for index in 0..state.sessions.len() {
            let matches_route = {
                let session = &state.sessions[index];
                Self::target_is_group(&session.target, group_id)
                    && matches!(
                        session.status,
                        SessionStatus::Requested | SessionStatus::Open
                    )
                    && state.session_routes.get(&session.id).is_some_and(|routes| {
                        routes.iter().any(|route| {
                            route.account_public_key == account_public_key
                                && matches!(
                                    route.status,
                                    SessionStatus::Requested | SessionStatus::Open
                                )
                        })
                    })
            };
            if !matches_route {
                continue;
            }
            if let Some(rollback) = rollback.as_deref_mut() {
                rollback.snapshot_index(state, index);
            }
            let session_id = state.sessions[index].id.clone();
            let mut route_changed = false;
            let mut all_terminal = false;
            if let Some(routes) = state.session_routes.get_mut(&session_id) {
                for route in routes.iter_mut().filter(|route| {
                    route.account_public_key == account_public_key
                        && matches!(route.status, SessionStatus::Requested | SessionStatus::Open)
                }) {
                    route.status = SessionStatus::Closed;
                    route_changed = true;
                }
                all_terminal = routes.iter().all(|route| {
                    matches!(
                        route.status,
                        SessionStatus::Closed | SessionStatus::Rejected
                    )
                });
            }
            if !route_changed {
                continue;
            }
            let owner_app = state.sessions[index].owner_app.clone();
            if all_terminal && state.sessions[index].status != SessionStatus::Closed {
                state.sessions[index].status = SessionStatus::Closed;
                let changed = state.sessions[index].clone();
                if let Some(rollback) = rollback.as_deref_mut() {
                    rollback.events.push(push_event_with_rollback(
                        state,
                        &owner_app,
                        Event::SessionChanged(changed),
                    ));
                } else {
                    push_event(state, &owner_app, Event::SessionChanged(changed));
                }
            }
            closed.push((session_id, owner_app, all_terminal));
        }
        closed
    }

    async fn notify_account_route_closures(
        &self,
        account_public_key: &str,
        closed: Vec<(String, String, bool)>,
    ) {
        let peer = decode_public_key(account_public_key).ok();
        for (session_id, app_id, all_terminal) in closed {
            if all_terminal {
                self.tunnel_inputs.lock().await.remove(&session_id);
                self.tunnel_status.lock().await.remove(&session_id);
            }
            let Some(peer) = peer else {
                continue;
            };
            if let Err(error) = self
                .send_single_account_frame(
                    peer,
                    PeerFrame::SessionState {
                        app_id,
                        session_id: session_id.clone(),
                        status: SessionStatus::Closed,
                    },
                )
                .await
            {
                tracing::debug!(%error, %session_id, "group-member session closure queued for reconnect replay");
            }
        }
    }

    async fn teardown_closed_tunnel_sessions(&self, closed: Vec<(String, String)>) {
        for (session_id, app_id) in closed {
            let peers = self.resolve_session_peers(&session_id).await;
            self.tunnel_inputs.lock().await.remove(&session_id);
            self.tunnel_status.lock().await.remove(&session_id);
            if let Err(error) = self
                .send_transport_frame(
                    peers,
                    PeerFrame::SessionState {
                        app_id,
                        session_id: session_id.clone(),
                        status: SessionStatus::Closed,
                    },
                )
                .await
            {
                tracing::debug!(%error, %session_id, "closed tunnel state queued for reconnect replay");
            }
        }
    }

    fn target_includes_local(state: &ServiceState, target: &Target) -> bool {
        match target {
            Target::Account { public_key } => public_key == &state.local_public_key,
            Target::Device { device_id } => device_id == &state.current_device_id,
            Target::Group { group_id } => state.groups.iter().any(|group| {
                group.id == *group_id
                    && group
                        .members
                        .iter()
                        .any(|member| member.public_key == state.local_public_key)
            }),
        }
    }

    async fn open_session_accepts_peer_for_app(
        &self,
        session_id: &str,
        peer: [u8; 32],
        app_id: &str,
    ) -> bool {
        let state = self.state.lock().await;
        let session_open = state.sessions.iter().any(|session| {
            session.id == session_id
                && session.owner_app == app_id
                && session.status == SessionStatus::Open
        });
        session_open
            && state.session_routes.get(session_id).is_some_and(|routes| {
                routes.iter().any(|route| {
                    route.status == SessionStatus::Open && self.route_matches_peer(route, peer)
                })
            })
    }

    async fn replay_sessions_for_peer(&self, peer: [u8; 32]) {
        // Keep the reconnect snapshot light. A SessionRecord can carry up to 16 KiB
        // of metadata, so cloning every matching session at once can transiently
        // duplicate a large fraction of the durable-session registry. Classify the
        // replay while borrowing the registry and retain only the fields each send
        // actually needs.
        enum SessionReplay {
            Request {
                index: usize,
                session_id: String,
            },
            State {
                index: usize,
                session_id: String,
                status: SessionStatus,
            },
        }

        let replays = {
            let state = self.state.lock().await;
            state
                .sessions
                .iter()
                .enumerate()
                .filter_map(|(index, session)| {
                    let route = state
                        .session_routes
                        .get(&session.id)?
                        .iter()
                        .find(|route| self.route_matches_peer(route, peer))?;
                    if route.initiated_by_local
                        && matches!(route.status, SessionStatus::Requested | SessionStatus::Open)
                    {
                        return Some(SessionReplay::Request {
                            index,
                            session_id: session.id.clone(),
                        });
                    }
                    let tunnel_open_needs_request = !route.initiated_by_local
                        && route.status == SessionStatus::Open
                        && matches!(
                            session.protocol.as_str(),
                            "centeral.tunnel.tcp" | "centeral.tunnel.udp"
                        );
                    (!tunnel_open_needs_request
                        && matches!(
                            route.status,
                            SessionStatus::Open | SessionStatus::Rejected | SessionStatus::Closed
                        ))
                    .then(|| SessionReplay::State {
                        index,
                        session_id: session.id.clone(),
                        status: route.status,
                    })
                })
                .collect::<Vec<_>>()
        };
        for replay in replays {
            match replay {
                SessionReplay::Request { index, session_id } => {
                    let request = {
                        let state = self.state.lock().await;
                        state
                            .sessions
                            .get(index)
                            .filter(|session| session.id == session_id)
                            .or_else(|| {
                                state
                                    .sessions
                                    .iter()
                                    .find(|session| session.id == session_id)
                            })
                            .cloned()
                    };
                    let Some(mut request) = request else {
                        continue;
                    };
                    request.status = SessionStatus::Requested;
                    let _ = self
                        .send_transport_frame_to(
                            &[peer],
                            PeerFrame::SessionRequest {
                                app_id: request.owner_app.clone(),
                                session: request,
                            },
                        )
                        .await;
                }
                SessionReplay::State {
                    index,
                    session_id,
                    status,
                } => {
                    let app_id = {
                        let state = self.state.lock().await;
                        state
                            .sessions
                            .get(index)
                            .filter(|session| session.id == session_id)
                            .or_else(|| {
                                state
                                    .sessions
                                    .iter()
                                    .find(|session| session.id == session_id)
                            })
                            .map(|session| session.owner_app.clone())
                    };
                    let Some(app_id) = app_id else {
                        continue;
                    };
                    let _ = self
                        .send_transport_frame_to(
                            &[peer],
                            PeerFrame::SessionState {
                                app_id,
                                session_id,
                                status,
                            },
                        )
                        .await;
                }
            }
        }
    }

    async fn handle_peer_connected(&self, peer: [u8; 32]) {
        if let (Some(_network), Some(seed)) = (&self.network, self.pairing_seed) {
            let (account_public_key, device_id, device_name, platform) = {
                let state = self.state.lock().await;
                let current = state
                    .devices
                    .iter()
                    .find(|device| device.id == state.current_device_id);
                (
                    state.local_public_key.clone(),
                    state.current_device_id.clone(),
                    current
                        .map(|device| device.name.clone())
                        .unwrap_or_else(local_device_name),
                    current
                        .map(|device| device.platform.clone())
                        .unwrap_or_else(|| std::env::consts::OS.into()),
                )
            };
            let signature = SigningKey::from_bytes(&seed)
                .sign(&account_hello_bytes(
                    &account_public_key,
                    &device_id,
                    &device_name,
                    &platform,
                ))
                .to_bytes();
            let frame = PeerFrame::AccountHello {
                account_public_key,
                device_id,
                device_name,
                platform,
                signature: hex::encode(signature),
            };
            let _ = self.send_direct_peer_frame(peer, &frame).await;
        }
        let public_key = hex::encode(peer);
        let (outgoing, trusted) = {
            let state = self.state.lock().await;
            (
                state
                    .connection_requests
                    .iter()
                    .find(|request| request.public_key == public_key && !request.incoming)
                    .map(|request| request.message.clone()),
                self.pairing_seed.is_none()
                    && (state
                        .devices
                        .iter()
                        .any(|device| device.id == public_key && !device.revoked)
                        || state.people.iter().any(|person| {
                            person.public_key == public_key
                                && person.status == ConnectionStatus::Connected
                        })),
            )
        };
        if self.pairing_seed.is_none()
            && let Some(message) = outgoing
        {
            let _ = self
                .send_direct_peer_frame(peer, &PeerFrame::ConnectionRequest { message })
                .await;
        }
        if trusted {
            self.sync_peer(peer).await;
        }
    }

    async fn handle_connection_request(&self, peer: [u8; 32], message: Option<String>) {
        if message
            .as_ref()
            .is_some_and(|message| message.len() > MAX_CONNECTION_MESSAGE_BYTES)
        {
            tracing::debug!(peer = %hex::encode(peer), "ignored oversized connection request message");
            return;
        }
        let public_key = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        if public_key == state.local_public_key {
            return;
        }
        if state.people.iter().any(|person| {
            person.public_key == public_key && person.status == ConnectionStatus::Connected
        }) {
            return;
        }
        let outgoing = state
            .connection_requests
            .iter()
            .position(|request| request.public_key == public_key && !request.incoming);
        if state.connection_policy == ConnectionPolicy::Mutual && outgoing.is_some() {
            if !person_capacity_available(&state.people, &public_key)
                || !connection_decision_capacity_available(
                    &state.pending_connection_decisions,
                    &public_key,
                )
            {
                return;
            }
            let previous_requests =
                snapshot_connection_requests_for(&state.connection_requests, &public_key);
            let previous_people_len = state.people.len();
            let previous_person = snapshot_person(&state.people, &public_key);
            let previous_decision = state.pending_connection_decisions.get(&public_key).copied();
            let revision_mask = AccountStateSyncChangeMask {
                people: true,
                connection_requests: true,
                pending_connection_decisions: true,
                ..Default::default()
            };
            let mut revision_rollback = AccountRevisionRollback::snapshot(&state, revision_mask);
            state
                .connection_requests
                .retain(|request| request.public_key != public_key);
            let account =
                upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
            let event_rollback =
                broadcast_event_with_rollback(&mut state, Event::ConnectionChanged(account));
            state
                .pending_connection_decisions
                .insert(public_key.clone(), true);
            if let Err(error) = prepare_account_state_revision_scoped(
                &mut state,
                &mut revision_rollback,
                revision_mask,
            )
            .and_then(|_| self.persist(&state))
            {
                restore_connection_requests(&mut state.connection_requests, previous_requests);
                restore_person(&mut state.people, previous_people_len, previous_person);
                restore_pending_connection_decision(
                    &mut state.pending_connection_decisions,
                    &public_key,
                    previous_decision,
                );
                revision_rollback.restore(&mut state);
                restore_broadcast_events(&mut state, event_rollback);
                tracing::error!(%error, "failed to persist mutual connection acceptance; rolled back in-memory mutation");
                return;
            }
            drop(revision_rollback);
            drop(event_rollback);
            drop(previous_requests);
            drop(previous_person);
            drop(state);
            self.broadcast_current_account_state().await;
            self.send_pending_connection_decision(peer, &public_key)
                .await;
            self.sync_peer(peer).await;
            return;
        }
        if state
            .connection_requests
            .iter()
            .any(|request| request.public_key == public_key && request.incoming)
        {
            // A pending request is immutable. Treat all retries as replay instead of
            // allowing an untrusted account to force encrypted-registry rewrites by
            // varying the optional message.
            return;
        }
        if state.connection_requests.len() >= MAX_PENDING_CONNECTION_REQUESTS {
            tracing::warn!(%public_key, "dropping connection request because the pending-request limit was reached");
            return;
        }
        let previous_request_len = state.connection_requests.len();
        let revision_mask = AccountStateSyncChangeMask {
            connection_requests: true,
            ..Default::default()
        };
        let mut revision_rollback = AccountRevisionRollback::snapshot(&state, revision_mask);
        let request = ConnectionRequestRecord {
            id: new_id(),
            public_key,
            incoming: true,
            message,
            created_at: unix_millis(),
        };
        state.connection_requests.push(request.clone());
        let event_rollback =
            broadcast_event_with_rollback(&mut state, Event::ConnectionRequest(request));
        if let Err(error) =
            prepare_account_state_revision_scoped(&mut state, &mut revision_rollback, revision_mask)
                .and_then(|_| self.persist(&state))
        {
            state.connection_requests.truncate(previous_request_len);
            revision_rollback.restore(&mut state);
            restore_broadcast_events(&mut state, event_rollback);
            tracing::error!(%error, "failed to persist incoming connection request; rolled back in-memory mutation");
            return;
        }
        drop(revision_rollback);
        drop(event_rollback);
        drop(state);
        self.broadcast_current_account_state().await;
    }

    async fn handle_connection_decision(&self, peer: [u8; 32], accepted: bool) -> bool {
        let public_key = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        if public_key == state.local_public_key {
            return false;
        }
        let has_outgoing = state
            .connection_requests
            .iter()
            .any(|request| request.public_key == public_key && !request.incoming);
        if !has_outgoing {
            // A decision may be replayed when its acknowledgement was lost. Only
            // acknowledge a duplicate acceptance when the accepted state is already
            // durable. A duplicate rejection is safe when no relationship exists.
            return if accepted {
                state.people.iter().any(|person| {
                    person.public_key == public_key && person.status == ConnectionStatus::Connected
                })
            } else {
                !state.people.iter().any(|person| {
                    person.public_key == public_key && person.status == ConnectionStatus::Connected
                })
            };
        }
        if accepted && !person_capacity_available(&state.people, &public_key) {
            return false;
        }
        let previous_requests =
            snapshot_connection_requests_for(&state.connection_requests, &public_key);
        let previous_people_len = state.people.len();
        let previous_person = accepted
            .then(|| snapshot_person(&state.people, &public_key))
            .flatten();
        let revision_mask = AccountStateSyncChangeMask {
            people: accepted,
            connection_requests: true,
            ..Default::default()
        };
        let mut revision_rollback = AccountRevisionRollback::snapshot(&state, revision_mask);
        state
            .connection_requests
            .retain(|request| request.public_key != public_key);
        let event_rollback = if accepted {
            let account =
                upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
            Some(broadcast_event_with_rollback(
                &mut state,
                Event::ConnectionChanged(account),
            ))
        } else {
            None
        };
        if let Err(error) =
            prepare_account_state_revision_scoped(&mut state, &mut revision_rollback, revision_mask)
                .and_then(|_| self.persist(&state))
        {
            restore_connection_requests(&mut state.connection_requests, previous_requests);
            if accepted {
                restore_person(&mut state.people, previous_people_len, previous_person);
            }
            revision_rollback.restore(&mut state);
            if let Some(event_rollback) = event_rollback {
                restore_broadcast_events(&mut state, event_rollback);
            }
            tracing::error!(%error, "failed to persist connection decision; rolled back in-memory mutation");
            return false;
        }
        drop(revision_rollback);
        drop(event_rollback);
        drop(previous_requests);
        drop(previous_person);
        drop(state);
        self.broadcast_current_account_state().await;
        if accepted {
            self.sync_peer(peer).await;
        }
        true
    }

    async fn handle_connection_decision_ack(&self, peer: [u8; 32], accepted: bool) {
        let public_key = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        if public_key == state.local_public_key
            || state.pending_connection_decisions.get(&public_key) != Some(&accepted)
        {
            return;
        }
        let previous_decision = state.pending_connection_decisions.remove(&public_key);
        let revision_mask = AccountStateSyncChangeMask {
            pending_connection_decisions: true,
            ..Default::default()
        };
        let mut revision_rollback = AccountRevisionRollback::snapshot(&state, revision_mask);
        if let Err(error) =
            prepare_account_state_revision_scoped(&mut state, &mut revision_rollback, revision_mask)
                .and_then(|_| self.persist(&state))
        {
            if let Some(previous_decision) = previous_decision {
                state
                    .pending_connection_decisions
                    .insert(public_key.clone(), previous_decision);
            }
            revision_rollback.restore(&mut state);
            tracing::error!(%error, "failed to persist connection-decision acknowledgement; rolled back in-memory mutation");
            return;
        }
        drop(revision_rollback);
        drop(state);
        self.broadcast_current_account_state().await;
        if accepted {
            self.sync_peer(peer).await;
            self.replay_sessions_for_peer(peer).await;
        }
    }

    async fn handle_peer_disconnected(&self, peer: [u8; 32]) {
        self.peer_accounts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&peer);
        self.pending_resource_mutations
            .lock()
            .await
            .retain(|(pending_peer, _), _| *pending_peer != peer);
        // Transport presence is ephemeral. Persisted account trust is changed
        // only by an explicit disconnect action.
    }

    async fn handle_account_disconnect(&self, peer: [u8; 32]) -> bool {
        let public_key = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        if public_key == state.local_public_key {
            tracing::warn!(peer = %hex::encode(peer), "ignoring account disconnect from linked device");
            return false;
        }
        let has_relationship = state
            .people
            .iter()
            .any(|account| account.public_key == public_key)
            || state
                .connection_requests
                .iter()
                .any(|request| request.public_key == public_key)
            || state.pending_connection_decisions.contains_key(&public_key)
            || state.session_routes.values().any(|routes| {
                routes.iter().any(|route| {
                    route.account_public_key == public_key
                        && matches!(route.status, SessionStatus::Requested | SessionStatus::Open)
                })
            });
        if !has_relationship {
            return true;
        }
        let mut rollback = snapshot_account_disconnect(&state, &public_key, false);
        let closed =
            Self::remove_account_connection(&mut state, &public_key, Some(&mut rollback.sessions));
        if let Err(error) = prepare_account_state_revision_scoped(
            &mut state,
            &mut rollback.revisions,
            rollback.revision_mask,
        )
        .and_then(|_| self.persist(&state))
        {
            restore_account_disconnect(&mut state, &public_key, rollback);
            tracing::error!(%error, "failed to persist remote account disconnect; rolled back in-memory mutation");
            return false;
        }
        drop(rollback);
        drop(state);
        self.notify_account_route_closures(&public_key, closed)
            .await;
        self.broadcast_current_account_state().await;
        true
    }

    async fn apply_group_sync(
        &self,
        peer: [u8; 32],
        group: GroupRecord,
        revision: &str,
        shared_resources: Vec<ResourceRecord>,
        mut shared_resource_owners: BTreeMap<String, String>,
    ) {
        if !valid_group_record_shape(&group)
            || revision.len() > MAX_REVISION_BYTES
            || shared_resource_owners.len() > MAX_GROUP_RESOURCES
        {
            return;
        }
        let sender_device = hex::encode(peer);
        let sender = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        let own_device = state
            .devices
            .iter()
            .any(|device| device.id == sender_device && !device.revoked);
        let existing_index = state.groups.iter().position(|item| item.id == group.id);
        let group_id = group.id.clone();
        if existing_index.is_none() && state.groups.len() >= MAX_ACCOUNT_GROUPS {
            return;
        }
        if !own_device {
            let sender_is_admin = existing_index
                .and_then(|index| state.groups.get(index))
                .map_or_else(
                    || {
                        group.members.iter().any(|member| {
                            member.public_key == sender && member.role == GroupRole::Admin
                        })
                    },
                    |existing| {
                        existing.members.iter().any(|member| {
                            member.public_key == sender && member.role == GroupRole::Admin
                        })
                    },
                );
            if !sender_is_admin {
                return;
            }
        }

        // Group membership authorizes data access, not the authority to invent a
        // resource's storage identity.  Canonical metadata is advertised by a
        // group admin (or one of our own linked devices) and must remain stable.
        let group_resource_keys = group.resources.iter().collect::<HashSet<_>>();
        let existing_resources = state
            .resources
            .iter()
            .filter(|resource| group_resource_keys.contains(&resource.key))
            .map(|resource| (&resource.key, resource))
            .collect::<HashMap<_, _>>();
        let mut advertised = BTreeMap::new();
        for resource in shared_resources {
            let entity_id = resource_entity_id(&resource.key);
            if !group_resource_keys.contains(&resource.key)
                || !valid_resource_record_shape(&resource)
                || advertised.contains_key(&entity_id)
            {
                return;
            }
            let claimed_owner = shared_resource_owners
                .remove(&entity_id)
                .unwrap_or_else(|| sender.clone());
            if validate_public_key(&claimed_owner).is_err() {
                return;
            }
            let existing_resource = existing_resources.get(&resource.key).copied();
            if existing_resource.is_some_and(|existing| existing != &resource) {
                return;
            }
            if let Some(existing_owner) = state.resource_owners.get(&entity_id) {
                if existing_owner != &claimed_owner {
                    return;
                }
            } else if !own_device && claimed_owner != sender {
                // A remote admin may advertise resources it owns. It may forward an
                // already-known resource owned by another account, but it cannot be
                // the first authority to assign that other account's ownership.
                return;
            }
            advertised.insert(
                entity_id,
                (resource, claimed_owner, existing_resource.is_none()),
            );
        }
        drop(existing_resources);
        drop(group_resource_keys);

        let local_is_member = group
            .members
            .iter()
            .any(|member| member.public_key == state.local_public_key);
        if let Some(tombstone) = state.group_tombstones.get(&group_id)
            && !revision_is_newer(revision, tombstone)
        {
            return;
        }
        if let Some(current_revision) = state.group_revisions.get(&group_id)
            && !revision_is_newer(revision, current_revision)
        {
            return;
        }
        if !local_is_member {
            if existing_index.is_none() {
                return;
            }
            if !revision.is_empty()
                && !state.group_tombstones.contains_key(&group_id)
                && state.group_tombstones.len() >= MAX_REPLICATION_TOMBSTONES
            {
                return;
            }
            let target = Target::Group {
                group_id: group_id.clone(),
            };
            let Some(group_index) = existing_index else {
                tracing::warn!(
                    %group_id,
                    "group membership removal lost its existing group before mutation"
                );
                return;
            };
            let mut rollback = GroupRemovalRollback::snapshot(&state, &group_id, &target);
            let tunnel_acl_changed = rollback.tunnels.changed();
            let removed_group = state.groups.remove(group_index);
            state.group_revisions.remove(&group_id);
            let mut closed_tunnel_sessions = Self::close_group_authorized_tunnel_sessions(
                &mut state,
                &group_id,
                Some(&mut rollback.sessions),
            );
            if !revision.is_empty() {
                state
                    .group_tombstones
                    .insert(group_id.clone(), revision.to_string());
                advance_group_revision_clock(&mut state, &group_id, revision);
            }
            for tunnel in &mut state.tunnels {
                tunnel.allowed.retain(|allowed| allowed != &target);
            }
            let removed_session_ids =
                Self::close_group_target_sessions(&mut state, &group_id, &mut rollback.sessions);
            let event_rollback = broadcast_event_with_rollback(
                &mut state,
                Event::GroupRemoved {
                    group_id: group_id.clone(),
                },
            );
            if let Err(error) = rollback
                .prepare_account_revision(&mut state)
                .and_then(|_| self.persist(&state))
            {
                restore_broadcast_events(&mut state, event_rollback);
                rollback.restore(
                    &mut state,
                    &group_id,
                    &target,
                    Some((group_index, removed_group)),
                );
                tracing::error!(
                    %error,
                    context = "apply group membership removal",
                    "failed to persist account state; rolled back in-memory mutation"
                );
                return;
            }
            closed_tunnel_sessions.extend(removed_session_ids);
            closed_tunnel_sessions.sort();
            closed_tunnel_sessions.dedup();
            drop(rollback);
            drop(event_rollback);
            drop(state);
            self.teardown_closed_tunnel_sessions(closed_tunnel_sessions)
                .await;
            if tunnel_acl_changed {
                self.broadcast_current_account_state().await;
            }
            return;
        }
        let incoming_members = group
            .members
            .iter()
            .map(|member| member.public_key.as_str())
            .collect::<HashSet<_>>();
        let removed_members = existing_index
            .and_then(|index| state.groups.get(index))
            .map(|existing| {
                existing
                    .members
                    .iter()
                    .filter(|member| !incoming_members.contains(member.public_key.as_str()))
                    .map(|member| member.public_key.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        drop(incoming_members);
        let new_resource_count = advertised.values().filter(|(_, _, is_new)| *is_new).count();
        if state
            .resources
            .len()
            .checked_add(new_resource_count)
            .is_none_or(|count| count > MAX_ACCOUNT_RESOURCES)
        {
            return;
        }
        if removed_members.is_empty() {
            let mut previous_group = None;
            let previous_group_len = state.groups.len();
            let previous_resource_len = state.resources.len();
            let group_revision_rollback = GroupRevisionMetadata::snapshot(&state, &group_id);
            let account_revision_mask = AccountStateSyncChangeMask {
                resources: advertised.values().any(|(_, _, is_new)| *is_new),
                resource_owners: advertised
                    .keys()
                    .any(|entity_id| !state.resource_owners.contains_key(entity_id)),
                ..Default::default()
            };
            let mut account_revision_rollback = account_revision_mask
                .any()
                .then(|| AccountRevisionRollback::snapshot(&state, account_revision_mask));
            let mut inserted_owner_ids = Vec::new();

            let group_index = existing_index.unwrap_or(previous_group_len);
            if let Some(index) = existing_index {
                previous_group = Some(std::mem::replace(&mut state.groups[index], group));
            } else {
                state.groups.push(group);
            }
            if !revision.is_empty() {
                state
                    .group_revisions
                    .insert(group_id.clone(), revision.to_string());
                state.group_tombstones.remove(&group_id);
                advance_group_revision_clock(&mut state, &group_id, revision);
            }
            for (entity_id, (resource, owner, is_new)) in advertised {
                if is_new {
                    state.resources.push(resource);
                }
                if !state.resource_owners.contains_key(&entity_id) {
                    state.resource_owners.insert(entity_id.clone(), owner);
                    inserted_owner_ids.push(entity_id);
                }
            }
            let event_group = state.groups[group_index].clone();
            let mut event_rollback = Some(broadcast_event_with_rollback(
                &mut state,
                Event::GroupChanged(event_group),
            ));

            let account_changed = match Self::ensure_group_sync_frame_encodable(&state, &group_id)
                .and_then(|_| {
                    if let Some(previous) = account_revision_rollback.as_mut() {
                        prepare_account_state_revision_scoped(
                            &mut state,
                            previous,
                            account_revision_mask,
                        )
                    } else {
                        Ok(false)
                    }
                }) {
                Ok(changed) => changed,
                Err(error) => {
                    if let (Some(index), Some(previous)) = (existing_index, previous_group.take()) {
                        state.groups[index] = previous;
                    } else if existing_index.is_none() {
                        state.groups.truncate(previous_group_len);
                    }
                    state.resources.truncate(previous_resource_len);
                    for entity_id in &inserted_owner_ids {
                        state.resource_owners.remove(entity_id);
                    }
                    group_revision_rollback.restore(&mut state, &group_id);
                    if let Some(metadata) = account_revision_rollback {
                        metadata.restore(&mut state);
                    }
                    if let Some(events) = event_rollback.take() {
                        restore_broadcast_events(&mut state, events);
                    }
                    tracing::warn!(
                        %error,
                        group_id = %group_id,
                        "ignored group sync that cannot be safely replicated"
                    );
                    return;
                }
            };
            if let Err(error) = self.persist(&state) {
                if let (Some(index), Some(previous)) = (existing_index, previous_group.take()) {
                    state.groups[index] = previous;
                } else if existing_index.is_none() {
                    state.groups.truncate(previous_group_len);
                }
                state.resources.truncate(previous_resource_len);
                for entity_id in &inserted_owner_ids {
                    state.resource_owners.remove(entity_id);
                }
                group_revision_rollback.restore(&mut state, &group_id);
                if let Some(metadata) = account_revision_rollback {
                    metadata.restore(&mut state);
                }
                if let Some(events) = event_rollback.take() {
                    restore_broadcast_events(&mut state, events);
                }
                tracing::warn!(%error, group_id = %group_id, "failed to persist group sync");
                return;
            }
            drop(previous_group);
            drop(group_revision_rollback);
            drop(account_revision_rollback);
            drop(inserted_owner_ids);
            drop(event_rollback);
            drop(state);
            if account_changed {
                self.broadcast_current_account_state().await;
            }
            return;
        }

        let mut previous_group = None;
        let previous_group_len = state.groups.len();
        let previous_resource_len = state.resources.len();
        let group_revision_rollback = GroupRevisionMetadata::snapshot(&state, &group_id);
        let account_revision_mask = AccountStateSyncChangeMask {
            resources: advertised.values().any(|(_, _, is_new)| *is_new),
            resource_owners: advertised
                .keys()
                .any(|entity_id| !state.resource_owners.contains_key(entity_id)),
            ..Default::default()
        };
        let mut account_revision_rollback = account_revision_mask
            .any()
            .then(|| AccountRevisionRollback::snapshot(&state, account_revision_mask));
        let mut inserted_owner_ids = Vec::new();
        let mut session_rollback = SessionMutationRollback::default();
        let mut revoked_routes = Vec::new();
        for account in &removed_members {
            revoked_routes.push((
                account.clone(),
                Self::close_group_member_routes(
                    &mut state,
                    &group_id,
                    account,
                    Some(&mut session_rollback),
                ),
            ));
        }
        let group_index = existing_index.unwrap_or(previous_group_len);
        if let Some(index) = existing_index {
            previous_group = Some(std::mem::replace(&mut state.groups[index], group));
        } else {
            state.groups.push(group);
        }
        let closed_tunnel_sessions = Self::close_group_authorized_tunnel_sessions(
            &mut state,
            &group_id,
            Some(&mut session_rollback),
        );
        if !revision.is_empty() {
            state
                .group_revisions
                .insert(group_id.clone(), revision.to_string());
            state.group_tombstones.remove(&group_id);
            advance_group_revision_clock(&mut state, &group_id, revision);
        }
        for (entity_id, (resource, owner, is_new)) in advertised {
            if is_new {
                state.resources.push(resource);
            }
            if !state.resource_owners.contains_key(&entity_id) {
                state.resource_owners.insert(entity_id.clone(), owner);
                inserted_owner_ids.push(entity_id);
            }
        }
        let event_group = state.groups[group_index].clone();
        let mut event_rollback = Some(broadcast_event_with_rollback(
            &mut state,
            Event::GroupChanged(event_group),
        ));
        let account_changed = match Self::ensure_group_sync_frame_encodable(&state, &group_id)
            .and_then(|_| {
                if let Some(previous) = account_revision_rollback.as_mut() {
                    prepare_account_state_revision_scoped(
                        &mut state,
                        previous,
                        account_revision_mask,
                    )
                } else {
                    Ok(false)
                }
            }) {
            Ok(changed) => changed,
            Err(error) => {
                if let Some(events) = event_rollback.take() {
                    restore_broadcast_events(&mut state, events);
                }
                session_rollback.restore(&mut state);
                if let (Some(index), Some(previous)) = (existing_index, previous_group.take()) {
                    state.groups[index] = previous;
                } else if existing_index.is_none() {
                    state.groups.truncate(previous_group_len);
                }
                state.resources.truncate(previous_resource_len);
                for entity_id in &inserted_owner_ids {
                    state.resource_owners.remove(entity_id);
                }
                group_revision_rollback.restore(&mut state, &group_id);
                if let Some(metadata) = account_revision_rollback {
                    metadata.restore(&mut state);
                }
                tracing::warn!(
                    %error,
                    group_id = %group_id,
                    "ignored group sync that cannot be safely replicated"
                );
                return;
            }
        };
        if let Err(error) = self.persist(&state) {
            if let Some(events) = event_rollback.take() {
                restore_broadcast_events(&mut state, events);
            }
            session_rollback.restore(&mut state);
            if let (Some(index), Some(previous)) = (existing_index, previous_group.take()) {
                state.groups[index] = previous;
            } else if existing_index.is_none() {
                state.groups.truncate(previous_group_len);
            }
            state.resources.truncate(previous_resource_len);
            for entity_id in &inserted_owner_ids {
                state.resource_owners.remove(entity_id);
            }
            group_revision_rollback.restore(&mut state, &group_id);
            if let Some(metadata) = account_revision_rollback {
                metadata.restore(&mut state);
            }
            tracing::warn!(%error, group_id = %group_id, "failed to persist group sync");
            return;
        }
        drop(previous_group);
        drop(group_revision_rollback);
        drop(account_revision_rollback);
        drop(inserted_owner_ids);
        drop(event_rollback);
        drop(session_rollback);
        drop(state);
        if account_changed {
            self.broadcast_current_account_state().await;
        }
        for (account, closed) in revoked_routes {
            self.notify_account_route_closures(&account, closed).await;
        }
        self.teardown_closed_tunnel_sessions(closed_tunnel_sessions)
            .await;
    }

    fn merge_device_record(existing: &mut DeviceRecord, incoming: DeviceRecord) -> bool {
        let incoming_wins = incoming.last_seen_at > existing.last_seen_at
            || (incoming.last_seen_at == existing.last_seen_at
                && (
                    incoming.name.as_str(),
                    incoming.platform.as_str(),
                    incoming.added_at,
                ) > (
                    existing.name.as_str(),
                    existing.platform.as_str(),
                    existing.added_at,
                ));
        if incoming_wins {
            let current = existing.current;
            let revoked = existing.revoked || incoming.revoked;
            let mut merged = incoming;
            merged.current = current;
            merged.revoked = revoked;
            if *existing != merged {
                *existing = merged;
                return true;
            }
        } else if incoming.revoked && !existing.revoked {
            // Revocation is monotonic and independent of metadata LWW ordering.
            existing.revoked = true;
            return true;
        }
        false
    }

    async fn apply_device_sync(&self, peer: [u8; 32], devices: Vec<DeviceRecord>) {
        if !valid_device_records(&devices) {
            return;
        }
        let sender = hex::encode(peer);
        let mut state = self.state.lock().await;
        if !state
            .devices
            .iter()
            .any(|device| device.id == sender && !device.revoked)
        {
            return;
        }

        let previous_devices = state.devices.clone();
        let mut next_devices = previous_devices.clone();
        let mut indexes = next_devices
            .iter()
            .enumerate()
            .map(|(index, device)| (device.id.clone(), index))
            .collect::<HashMap<_, _>>();
        for incoming in devices {
            if let Some(index) = indexes.get(&incoming.id).copied() {
                Self::merge_device_record(&mut next_devices[index], incoming);
            } else {
                if next_devices.len() >= MAX_ACCOUNT_DEVICES {
                    return;
                }
                let id = incoming.id.clone();
                next_devices.push(incoming);
                indexes.insert(id, next_devices.len() - 1);
            }
        }
        let current = state.current_device_id.clone();
        for device in &mut next_devices {
            device.current = device.id == current;
        }
        if next_devices == previous_devices {
            return;
        }

        let previously_revoked = previous_devices
            .iter()
            .filter(|device| device.revoked)
            .map(|device| device.id.as_str())
            .collect::<HashSet<_>>();
        let newly_revoked = next_devices
            .iter()
            .filter(|device| device.revoked && !previously_revoked.contains(device.id.as_str()))
            .map(|device| device.id.clone())
            .collect::<Vec<_>>();

        if newly_revoked.is_empty() {
            state.devices = next_devices;
            if let Err(error) = self.persist(&state) {
                state.devices = previous_devices;
                tracing::error!(%error, "failed to persist device sync; rolled back device metadata");
            }
            return;
        }

        let mut route_rollback = SessionMutationRollback::default();
        state.devices = next_devices;
        let mut closed_sessions = Vec::new();
        for device_id in &newly_revoked {
            closed_sessions.extend(Self::close_device_routes(
                &mut state,
                device_id,
                Some(&mut route_rollback),
            ));
        }
        if let Err(error) = self.persist(&state) {
            route_rollback.restore(&mut state);
            state.devices = previous_devices;
            tracing::error!(%error, "failed to persist device sync; rolled back revocation side effects");
            return;
        }
        drop(state);
        self.teardown_closed_tunnel_sessions(closed_sessions).await;
        if let Some(network) = &self.network {
            for device_id in newly_revoked {
                if let Ok(peer) = decode_public_key(&device_id) {
                    network.disconnect(peer);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_account_state_sync(
        &self,
        peer: [u8; 32],
        legacy_revision: &str,
        revisions: AccountStateRevisions,
        entities: AccountEntityRevisions,
        connection_policy: ConnectionPolicy,
        apps: Vec<AppRecord>,
        resources: Vec<ResourceRecord>,
        resource_owners: BTreeMap<String, String>,
        people: Vec<AccountRecord>,
        connection_requests: Vec<ConnectionRequestRecord>,
        pending_connection_decisions: BTreeMap<String, bool>,
        pending_disconnects: BTreeMap<String, String>,
        tunnels: Vec<TunnelRecord>,
    ) {
        if !valid_account_revision_shape(legacy_revision, &revisions, &entities)
            || !valid_account_state_shape(
                &apps,
                &resources,
                &resource_owners,
                &people,
                &connection_requests,
                &pending_connection_decisions,
                &pending_disconnects,
                &tunnels,
            )
        {
            tracing::warn!(peer = %hex::encode(peer), "ignored malformed or oversized account-state sync");
            return;
        }
        let sender_device = hex::encode(peer);
        let mut state = self.state.lock().await;
        if !state
            .devices
            .iter()
            .any(|device| device.id == sender_device && !device.revoked)
        {
            return;
        }
        let local_account = &state.local_public_key;
        if people
            .iter()
            .any(|account| &account.public_key == local_account)
            || connection_requests
                .iter()
                .any(|request| &request.public_key == local_account)
            || pending_connection_decisions.contains_key(local_account)
            || pending_disconnects.contains_key(local_account)
        {
            tracing::warn!(peer = %hex::encode(peer), "ignored account-state sync containing a self relationship");
            return;
        }
        let effective = revisions.with_legacy_fallback(legacy_revision);
        if !account_tombstone_merge_within_limits(
            &state,
            &entities,
            &effective,
            &apps,
            &resources,
            &people,
            &connection_requests,
            &pending_connection_decisions,
            &pending_disconnects,
            &tunnels,
        ) {
            tracing::warn!(peer = %hex::encode(peer), "ignored account-state sync that exceeds tombstone limits");
            return;
        }

        let change_mask = account_state_sync_change_mask(
            &state,
            &effective,
            &entities,
            &apps,
            &resources,
            &resource_owners,
            &people,
            &connection_requests,
            &pending_connection_decisions,
            &pending_disconnects,
            &tunnels,
        );
        if !change_mask.any()
            && (legacy_revision.is_empty()
                || !revision_is_newer(legacy_revision, &state.account_state_revision))
        {
            return;
        }
        // Only account sections whose incoming revision can win are copied for
        // data rollback. Entity revision/tombstone/fingerprint metadata is saved
        // only for IDs that this frame can touch.
        let touched_entities = account_state_sync_touched_entities(
            &state,
            change_mask,
            &effective,
            &entities,
            &apps,
            &resources,
            &resource_owners,
            &people,
            &connection_requests,
            &pending_connection_decisions,
            &pending_disconnects,
            &tunnels,
        );
        let account_rollback =
            AccountStateSyncRollback::snapshot(&state, change_mask, &touched_entities, &entities);
        let mut changed = false;

        if !effective.connection_policy.is_empty()
            && revision_is_newer(
                &effective.connection_policy,
                &state.account_state_revisions.connection_policy,
            )
        {
            state.connection_policy = connection_policy;
            state.account_state_revisions.connection_policy = effective.connection_policy.clone();
            state.account_state_fingerprints.connection_policy =
                state_fingerprint(&state.connection_policy);
            advance_revision_clock(&mut state, &effective.connection_policy);
            changed = true;
        }

        let current_section_revisions = state.account_state_revisions.clone();
        let mut local_entities = std::mem::take(&mut state.account_entity_revisions);
        if change_mask.apps {
            changed |= merge_account_entities(
                &mut state.apps,
                apps,
                &mut local_entities.apps,
                &mut local_entities.app_tombstones,
                &entities.apps,
                &entities.app_tombstones,
                &effective.apps,
                &current_section_revisions.apps,
                |item| Cow::Borrowed(item.id.as_str()),
            );
        }
        if change_mask.resources {
            changed |= merge_account_entities(
                &mut state.resources,
                resources,
                &mut local_entities.resources,
                &mut local_entities.resource_tombstones,
                &entities.resources,
                &entities.resource_tombstones,
                &effective.resources,
                &current_section_revisions.resources,
                |item| Cow::Owned(resource_entity_id(&item.key)),
            );
        }
        if change_mask.resource_owners {
            // Linked devices replicate ownership alongside resource metadata. Existing
            // ownership is immutable: a conflicting frame is ignored rather than
            // allowing a linked device race to rewrite the authority boundary.
            let ServiceState {
                resources,
                resource_owners: local_resource_owners,
                ..
            } = &mut *state;
            let live_resources = borrowed_resource_entities(resources);
            let owner_count = local_resource_owners.len();
            local_resource_owners
                .retain(|entity_id, _| resource_entity_is_live(entity_id, &live_resources));
            changed |= local_resource_owners.len() != owner_count;
            for (entity_id, owner) in resource_owners {
                if !resource_entity_is_live(&entity_id, &live_resources)
                    || validate_public_key(&owner).is_err()
                {
                    continue;
                }
                match local_resource_owners.get(&entity_id) {
                    Some(existing) if existing != &owner => {
                        tracing::warn!(%entity_id, %existing, %owner, "ignoring conflicting replicated resource ownership");
                    }
                    Some(_) => {}
                    None => {
                        local_resource_owners.insert(entity_id, owner);
                        changed = true;
                    }
                }
            }
        }
        if change_mask.people {
            changed |= merge_account_entities(
                &mut state.people,
                people,
                &mut local_entities.people,
                &mut local_entities.people_tombstones,
                &entities.people,
                &entities.people_tombstones,
                &effective.people,
                &current_section_revisions.people,
                |item| Cow::Borrowed(item.public_key.as_str()),
            );
        }
        if change_mask.connection_requests {
            changed |= merge_account_entities(
                &mut state.connection_requests,
                connection_requests,
                &mut local_entities.connection_requests,
                &mut local_entities.connection_request_tombstones,
                &entities.connection_requests,
                &entities.connection_request_tombstones,
                &effective.connection_requests,
                &current_section_revisions.connection_requests,
                |item| Cow::Owned(connection_request_entity_id(item)),
            );
        }
        if change_mask.pending_connection_decisions {
            changed |= merge_account_map_entities(
                &mut state.pending_connection_decisions,
                pending_connection_decisions,
                &mut local_entities.pending_connection_decisions,
                &mut local_entities.pending_connection_decision_tombstones,
                &entities.pending_connection_decisions,
                &entities.pending_connection_decision_tombstones,
                &effective.pending_connection_decisions,
                &current_section_revisions.pending_connection_decisions,
            );
        }
        if change_mask.pending_disconnects {
            changed |= merge_account_map_entities(
                &mut state.pending_disconnects,
                pending_disconnects,
                &mut local_entities.pending_disconnects,
                &mut local_entities.pending_disconnect_tombstones,
                &entities.pending_disconnects,
                &entities.pending_disconnect_tombstones,
                &effective.pending_disconnects,
                &current_section_revisions.pending_disconnects,
            );
        }
        if change_mask.tunnels {
            changed |= merge_account_entities(
                &mut state.tunnels,
                tunnels,
                &mut local_entities.tunnels,
                &mut local_entities.tunnel_tombstones,
                &entities.tunnels,
                &entities.tunnel_tombstones,
                &effective.tunnels,
                &current_section_revisions.tunnels,
                |item| Cow::Owned(tunnel_entity_id(item)),
            );
        }
        state.account_entity_revisions = local_entities;

        // Replicated account-state changes must have the same live side effects as
        // the originating local request. Otherwise a linked device can observe a
        // tombstone while still retaining open sessions, transports, or storage.
        const LINEAR_SIDE_EFFECT_LOOKUP_THRESHOLD: usize = 8;

        let mut removed_apps = Vec::new();
        if let Some(previous_apps) = account_rollback.apps.as_ref() {
            if previous_apps.previous_count() <= LINEAR_SIDE_EFFECT_LOOKUP_THRESHOLD {
                previous_apps.for_each_previous(|previous| {
                    if !state.apps.iter().any(|current| current.id == previous.id) {
                        removed_apps.push(previous.id.clone());
                    }
                });
            } else {
                let current_app_ids = state
                    .apps
                    .iter()
                    .map(|app| app.id.as_str())
                    .collect::<HashSet<_>>();
                previous_apps.for_each_previous(|previous| {
                    if !current_app_ids.contains(previous.id.as_str()) {
                        removed_apps.push(previous.id.clone());
                    }
                });
            }
        }

        let mut removed_resources = Vec::new();
        if let Some(previous_resources) = account_rollback.resources.as_ref() {
            if previous_resources.previous_count() <= LINEAR_SIDE_EFFECT_LOOKUP_THRESHOLD {
                previous_resources.for_each_previous(|previous| {
                    if !state
                        .resources
                        .iter()
                        .any(|current| current.key == previous.key)
                    {
                        removed_resources.push(previous.key.clone());
                    }
                });
            } else {
                let current_resource_keys = state
                    .resources
                    .iter()
                    .map(|resource| &resource.key)
                    .collect::<HashSet<_>>();
                previous_resources.for_each_previous(|previous| {
                    if !current_resource_keys.contains(&previous.key) {
                        removed_resources.push(previous.key.clone());
                    }
                });
            }
        }
        if !pending_resource_deletions_within_limit(
            &state.pending_resource_deletions,
            &removed_resources,
        ) {
            account_rollback.restore(&mut state);
            tracing::warn!(
                peer = %hex::encode(peer),
                "ignored account-state sync that would overflow pending resource deletions"
            );
            return;
        }

        let mut removed_people = Vec::new();
        if let Some(previous_people) = account_rollback.people.as_ref() {
            if previous_people.previous_count() <= LINEAR_SIDE_EFFECT_LOOKUP_THRESHOLD {
                previous_people.for_each_previous(|previous| {
                    if !state
                        .people
                        .iter()
                        .any(|current| current.public_key == previous.public_key)
                    {
                        removed_people.push(previous.public_key.clone());
                    }
                });
            } else {
                let current_people = state
                    .people
                    .iter()
                    .map(|person| person.public_key.as_str())
                    .collect::<HashSet<_>>();
                previous_people.for_each_previous(|previous| {
                    if !current_people.contains(previous.public_key.as_str()) {
                        removed_people.push(previous.public_key.clone());
                    }
                });
            }
        }

        let mut tunnel_revalidations = Vec::new();
        if let Some(previous_tunnels) = account_rollback.tunnels.as_ref() {
            let mut record_revalidation =
                |previous_tunnel: &TunnelRecord, current: Option<&TunnelRecord>| {
                    let force_close = current.is_none_or(|current| {
                        current.transport != previous_tunnel.transport
                            || current.host != previous_tunnel.host
                            || current.port != previous_tunnel.port
                    });
                    let authorization_changed =
                        current.is_some_and(|current| current.allowed != previous_tunnel.allowed);
                    if force_close || authorization_changed {
                        tunnel_revalidations.push((
                            previous_tunnel.owner_app.clone(),
                            previous_tunnel.id.clone(),
                            force_close,
                        ));
                    }
                };
            if previous_tunnels.previous_count() <= LINEAR_SIDE_EFFECT_LOOKUP_THRESHOLD {
                previous_tunnels.for_each_previous(|previous_tunnel| {
                    let current = state.tunnels.iter().find(|current| {
                        current.owner_app == previous_tunnel.owner_app
                            && current.id == previous_tunnel.id
                    });
                    record_revalidation(previous_tunnel, current);
                });
            } else {
                let current_tunnels = state
                    .tunnels
                    .iter()
                    .map(|tunnel| ((tunnel.owner_app.as_str(), tunnel.id.as_str()), tunnel))
                    .collect::<HashMap<_, _>>();
                previous_tunnels.for_each_previous(|previous_tunnel| {
                    let current = current_tunnels
                        .get(&(
                            previous_tunnel.owner_app.as_str(),
                            previous_tunnel.id.as_str(),
                        ))
                        .copied();
                    record_revalidation(previous_tunnel, current);
                });
            }
        }

        // Roll back only session/route records and event deltas actually touched
        // by the live side effects below. This avoids cloning whole app event queues.
        let mut side_effect_rollback = AccountStateSideEffectsRollback {
            sessions: SessionMutationRollback::default(),
            removed_resources: Vec::with_capacity(removed_resources.len()),
            pending_resource_deletions_len: state.pending_resource_deletions.len(),
        };

        let mut closed_app_sessions = Vec::new();
        for removed_app in &removed_apps {
            closed_app_sessions.extend(Self::close_sessions_for_app(
                &mut state,
                removed_app,
                Some(&mut side_effect_rollback.sessions),
            ));
        }
        let mut closed_account_routes = Vec::new();
        for removed_account in &removed_people {
            closed_account_routes.push((
                removed_account.clone(),
                Self::close_account_routes(
                    &mut state,
                    removed_account,
                    Some(&mut side_effect_rollback.sessions),
                ),
            ));
        }
        for key in &removed_resources {
            let storage = storage_id(key);
            side_effect_rollback
                .removed_resources
                .push(RemovedResourceStateRollback {
                    tombstones: state.file_tombstones.remove(&storage),
                    revisions: state.file_revisions.remove(&storage),
                    kv_sequence: state.kv_revision_sequences.remove(&storage),
                    storage,
                });
        }
        extend_pending_resource_deletions(
            &mut state.pending_resource_deletions,
            &removed_resources,
        );

        let mut closed_tunnel_sessions = Vec::new();
        for (owner_app, tunnel_id, force_close) in &tunnel_revalidations {
            closed_tunnel_sessions.extend(Self::close_invalid_tunnel_sessions(
                &mut state,
                owner_app,
                tunnel_id,
                *force_close,
                Some(&mut side_effect_rollback.sessions),
            ));
        }

        macro_rules! advance_section_revision {
            ($enabled:expr, $field:ident) => {
                if $enabled
                    && !effective.$field.is_empty()
                    && revision_is_newer(&effective.$field, &state.account_state_revisions.$field)
                {
                    state.account_state_revisions.$field = effective.$field.clone();
                    changed = true;
                }
            };
        }
        advance_section_revision!(change_mask.apps, apps);
        advance_section_revision!(change_mask.resources, resources);
        advance_section_revision!(change_mask.people, people);
        advance_section_revision!(change_mask.connection_requests, connection_requests);
        advance_section_revision!(
            change_mask.pending_connection_decisions,
            pending_connection_decisions
        );
        advance_section_revision!(change_mask.pending_disconnects, pending_disconnects);
        advance_section_revision!(change_mask.tunnels, tunnels);

        if changed {
            if change_mask.apps {
                state.account_state_fingerprints.apps = state_fingerprint(&state.apps);
            }
            if change_mask.resource_revision_changed() {
                state.account_state_fingerprints.resources = resource_state_fingerprint(&state);
            }
            if change_mask.people {
                state.account_state_fingerprints.people = state_fingerprint(&state.people);
            }
            if change_mask.connection_requests {
                state.account_state_fingerprints.connection_requests =
                    state_fingerprint(&state.connection_requests);
            }
            if change_mask.pending_connection_decisions {
                state
                    .account_state_fingerprints
                    .pending_connection_decisions =
                    state_fingerprint(&state.pending_connection_decisions);
            }
            if change_mask.pending_disconnects {
                state.account_state_fingerprints.pending_disconnects =
                    state_fingerprint(&state.pending_disconnects);
            }
            if change_mask.tunnels {
                state.account_state_fingerprints.tunnels = state_fingerprint(&state.tunnels);
            }
            refresh_account_entity_fingerprints_touched(&mut state, &touched_entities);
        }

        let previous_sequence = state.next_mutation_sequence;
        for revision in entities.all_revisions().chain(effective.all_revisions()) {
            advance_revision_clock(&mut state, revision);
        }
        changed |= state.next_mutation_sequence != previous_sequence;
        if !legacy_revision.is_empty()
            && revision_is_newer(legacy_revision, &state.account_state_revision)
        {
            state.account_state_revision = legacy_revision.to_string();
            advance_revision_clock(&mut state, legacy_revision);
            changed = true;
        }
        if !changed {
            return;
        }
        if let Err(error) = ensure_account_state_frame_encodable(&state) {
            side_effect_rollback.restore(&mut state);
            account_rollback.restore(&mut state);
            tracing::warn!(
                peer = %hex::encode(peer),
                %error,
                "ignored account-state sync that cannot be re-replicated"
            );
            return;
        }
        if let Err(error) = self.persist(&state) {
            side_effect_rollback.restore(&mut state);
            account_rollback.restore(&mut state);
            tracing::error!(
                %error,
                context = "apply account-state sync",
                "failed to persist service state; rolled back in-memory mutation"
            );
            return;
        }
        // Rollback payloads can contain large account revision maps. Release them
        // before any network teardown or storage cleanup await.
        drop(side_effect_rollback);
        drop(account_rollback);
        drop(state);

        for app_id in removed_apps {
            {
                let mut forwards = self.local_forwards.lock().await;
                forwards.retain(|_, task| {
                    if task.app_id == app_id {
                        task.abort.abort();
                        false
                    } else {
                        true
                    }
                });
            }
        }
        self.teardown_closed_tunnel_sessions(closed_app_sessions)
            .await;
        self.teardown_closed_tunnel_sessions(closed_tunnel_sessions)
            .await;
        for (account, closed) in closed_account_routes {
            self.notify_account_route_closures(&account, closed).await;
            if self
                .state
                .lock()
                .await
                .pending_disconnects
                .contains_key(&account)
            {
                self.send_pending_disconnect_to_account(&account).await;
            } else {
                self.disconnect_account_transports(&account).await;
            }
        }
        for key in removed_resources {
            if let Err(error) = self.finish_resource_deletion(&key).await {
                tracing::warn!(%error, app_id = %key.app_id, resource_id = %key.resource_id, "replicated resource deletion remains queued");
            }
        }
    }

    fn encode_account_state_frame(state: &ServiceState) -> Result<Vec<u8>, String> {
        serialize_with_limit(
            &AccountStateFrameRef::from_state(state),
            crate::net::MAX_PEER_FRAME_SIZE,
        )
        .map_err(|_| "account replication state exceeds the 16 MiB peer-frame limit".to_string())
    }

    async fn send_account_state_to_peer(&self, peer: [u8; 32]) {
        let Ok(_serialization_permit) = self
            .reserve_peer_frame_serialization(crate::net::MAX_PEER_FRAME_SIZE)
            .await
        else {
            return;
        };
        let bytes = {
            let state = self.state.lock().await;
            Self::encode_account_state_frame(&state).map(Arc::<[u8]>::from)
        };
        if let Ok(bytes) = bytes {
            let _ = self.send_transport_bytes_to(&[peer], bytes).await;
        }
    }

    async fn broadcast_current_account_state(&self) {
        let Ok(_serialization_permit) = self
            .reserve_peer_frame_serialization(crate::net::MAX_PEER_FRAME_SIZE)
            .await
        else {
            return;
        };
        let encoded = {
            let state = self.state.lock().await;
            let peers = Self::linked_device_peers(&state);
            if peers.is_empty() {
                None
            } else {
                Some(
                    Self::encode_account_state_frame(&state)
                        .map(|bytes| (peers, Arc::<[u8]>::from(bytes))),
                )
            }
        };
        if let Some(Ok((peers, bytes))) = encoded {
            let _ = self.send_transport_bytes(peers, bytes).await;
        }
    }

    async fn apply_group_delete(&self, peer: [u8; 32], group_id: &str, revision: &str) {
        if group_id.is_empty() || group_id.len() > 1024 || revision.len() > 256 {
            return;
        }
        let sender_device = hex::encode(peer);
        let sender = self.peer_account_id(peer);
        let mut state = self.state.lock().await;
        let own_device = state
            .devices
            .iter()
            .any(|device| device.id == sender_device && !device.revoked);
        let Some(group_index) = state.groups.iter().position(|group| group.id == group_id) else {
            let known_absent_group = state.group_revisions.contains_key(group_id)
                || state.group_tombstones.contains_key(group_id)
                || state.tunnels.iter().any(|tunnel| {
                    tunnel
                        .allowed
                        .iter()
                        .any(|target| Self::target_is_group(target, group_id))
                })
                || state
                    .sessions
                    .iter()
                    .any(|session| Self::target_is_group(&session.target, group_id));
            if !own_device
                || !known_absent_group
                || revision.is_empty()
                || state
                    .group_tombstones
                    .get(group_id)
                    .is_some_and(|current| !revision_is_newer(revision, current))
                || (!state.group_tombstones.contains_key(group_id)
                    && state.group_tombstones.len() >= MAX_REPLICATION_TOMBSTONES)
            {
                return;
            }
            let target = Target::Group {
                group_id: group_id.to_string(),
            };
            let mut rollback = GroupRemovalRollback::snapshot(&state, group_id, &target);
            let tunnel_acl_changed = rollback.tunnels.changed();
            let mut closed_tunnel_sessions = Self::close_group_authorized_tunnel_sessions(
                &mut state,
                group_id,
                Some(&mut rollback.sessions),
            );
            for tunnel in &mut state.tunnels {
                tunnel.allowed.retain(|allowed| allowed != &target);
            }
            closed_tunnel_sessions.extend(Self::close_group_target_sessions(
                &mut state,
                group_id,
                &mut rollback.sessions,
            ));
            closed_tunnel_sessions.sort();
            closed_tunnel_sessions.dedup();
            state
                .group_tombstones
                .insert(group_id.to_string(), revision.to_string());
            state.group_revisions.remove(group_id);
            advance_group_revision_clock(&mut state, group_id, revision);
            if let Err(error) = rollback
                .prepare_account_revision(&mut state)
                .and_then(|_| self.persist(&state))
            {
                rollback.restore(&mut state, group_id, &target, None);
                tracing::error!(
                    %error,
                    context = "persist group tombstone for already-absent group",
                    "failed to persist account state; rolled back in-memory mutation"
                );
                return;
            }
            drop(rollback);
            drop(state);
            self.teardown_closed_tunnel_sessions(closed_tunnel_sessions)
                .await;
            if tunnel_acl_changed {
                self.broadcast_current_account_state().await;
            }
            return;
        };
        if !own_device
            && !state.groups[group_index]
                .members
                .iter()
                .any(|member| member.public_key == sender && member.role == GroupRole::Admin)
        {
            return;
        }
        if let Some(current) = state.group_revisions.get(group_id)
            && !revision_is_newer(revision, current)
        {
            return;
        }
        if let Some(current) = state.group_tombstones.get(group_id)
            && !revision_is_newer(revision, current)
        {
            return;
        }
        if !state.group_tombstones.contains_key(group_id)
            && state.group_tombstones.len() >= MAX_REPLICATION_TOMBSTONES
        {
            return;
        }
        let target = Target::Group {
            group_id: group_id.to_string(),
        };
        let mut rollback = GroupRemovalRollback::snapshot(&state, group_id, &target);
        let tunnel_acl_changed = rollback.tunnels.changed();
        let removed_group = state.groups.remove(group_index);
        state.group_revisions.remove(group_id);
        let mut closed_tunnel_sessions = Self::close_group_authorized_tunnel_sessions(
            &mut state,
            group_id,
            Some(&mut rollback.sessions),
        );
        for tunnel in &mut state.tunnels {
            tunnel.allowed.retain(|allowed| allowed != &target);
        }
        let removed_session_ids =
            Self::close_group_target_sessions(&mut state, group_id, &mut rollback.sessions);
        if !revision.is_empty() {
            state
                .group_tombstones
                .insert(group_id.to_string(), revision.to_string());
            advance_group_revision_clock(&mut state, group_id, revision);
        }
        let event_rollback = broadcast_event_with_rollback(
            &mut state,
            Event::GroupRemoved {
                group_id: group_id.to_string(),
            },
        );
        if let Err(error) = rollback
            .prepare_account_revision(&mut state)
            .and_then(|_| self.persist(&state))
        {
            restore_broadcast_events(&mut state, event_rollback);
            rollback.restore(
                &mut state,
                group_id,
                &target,
                Some((group_index, removed_group)),
            );
            tracing::error!(
                %error,
                context = "apply group deletion",
                "failed to persist account state; rolled back in-memory mutation"
            );
            return;
        }
        closed_tunnel_sessions.extend(removed_session_ids);
        closed_tunnel_sessions.sort();
        closed_tunnel_sessions.dedup();
        drop(rollback);
        drop(event_rollback);
        drop(state);
        self.teardown_closed_tunnel_sessions(closed_tunnel_sessions)
            .await;
        if tunnel_acl_changed {
            self.broadcast_current_account_state().await;
        }
    }

    fn resource_mutation_kind_matches(
        resource_kind: ResourceKind,
        mutation: &ResourceMutation,
    ) -> bool {
        matches!(
            (resource_kind, mutation),
            (
                ResourceKind::KeyValue | ResourceKind::AppendOnlyLog,
                ResourceMutation::CoreBlock { .. }
            ) | (
                ResourceKind::Hyperdrive | ResourceKind::BlobStore,
                ResourceMutation::FilePut { .. } | ResourceMutation::FileDelete { .. }
            )
        )
    }

    fn resource_chunk_kind_matches(
        resource_kind: ResourceKind,
        kind: &ResourceMutationChunkKind,
    ) -> bool {
        matches!(
            (resource_kind, kind),
            (
                ResourceKind::KeyValue | ResourceKind::AppendOnlyLog,
                ResourceMutationChunkKind::CoreBlock
            ) | (
                ResourceKind::Hyperdrive | ResourceKind::BlobStore,
                ResourceMutationChunkKind::FilePut { .. }
            )
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arguments mirror the chunked resource-mutation wire frame and avoid an extra aggregate allocation"
    )]
    async fn handle_resource_mutation_chunk(
        &self,
        peer: [u8; 32],
        group_id: String,
        resource: ResourceRecord,
        mutation_id: String,
        kind: ResourceMutationChunkKind,
        index: u32,
        total: u32,
        bytes: Vec<u8>,
    ) {
        let max_chunks = MAX_RESOURCE_MUTATION_BYTES.div_ceil(MAX_RELIABLE_PAYLOAD_CHUNK) as u32;
        if group_id.len() > 1024
            || !valid_resource_record_shape(&resource)
            || !Self::resource_chunk_kind_matches(resource.kind, &kind)
            || !valid_resource_mutation_id(&mutation_id, &storage_id(&resource.key))
            || total == 0
            || total > max_chunks
            || index >= total
            || bytes.len() > MAX_RELIABLE_PAYLOAD_CHUNK
            || matches!(
                &kind,
                ResourceMutationChunkKind::FilePut { path }
                    if path.len() > MAX_RESOURCE_PATH_BYTES
            )
        {
            return;
        }

        // Reject unauthorized or metadata-conflicting chunks before allocating an
        // assembly buffer. The completed mutation is checked again by
        // `apply_resource_mutation` so authorization changes while chunks are in
        // flight cannot widen access.
        let sender_device = hex::encode(peer);
        let sender = self.peer_account_id(peer);
        {
            let state = self.state.lock().await;
            let own_device = state
                .devices
                .iter()
                .any(|device| device.id == sender_device && !device.revoked);
            let matching_group = state
                .groups
                .iter()
                .find(|group| group.id == group_id && group.resources.contains(&resource.key));
            let sender_role = matching_group.and_then(|group| {
                group
                    .members
                    .iter()
                    .find(|member| member.public_key == sender)
                    .map(|member| member.role)
            });
            if !own_device && !sender_role.is_some_and(GroupRole::can_write) {
                return;
            }
            if state.pending_resource_deletions.contains(&resource.key) {
                return;
            }
            if let Some(existing) = state.resources.iter().find(|item| item.key == resource.key) {
                if existing != &resource {
                    return;
                }
            } else if !own_device && sender_role != Some(GroupRole::Admin) {
                return;
            }
        }

        let key = (peer, mutation_id.clone());
        let complete = {
            let mut pending = self.pending_resource_mutations.lock().await;
            let now = unix_millis();
            pending.retain(|_, entry| {
                now.saturating_sub(entry.updated_at) <= RESOURCE_MUTATION_ASSEMBLY_TTL_MS
            });
            if !pending.contains_key(&key) {
                let peer_pending = pending
                    .keys()
                    .filter(|(pending_peer, _)| *pending_peer == peer)
                    .count();
                if pending.len() >= MAX_PENDING_RESOURCE_MUTATIONS
                    || peer_pending >= MAX_PENDING_RESOURCE_MUTATIONS_PER_PEER
                {
                    tracing::warn!(peer = %hex::encode(peer), "dropping resource chunk because the assembly limit was reached");
                    return;
                }
            }
            let pending_bytes = pending.values().fold(0usize, |total, entry| {
                total.saturating_add(entry.received_bytes)
            });
            if pending_bytes.saturating_add(bytes.len()) > MAX_PENDING_RESOURCE_MUTATION_BYTES {
                tracing::warn!(peer = %hex::encode(peer), "dropping resource chunk because the assembly byte budget was reached");
                return;
            }
            let entry = pending
                .entry(key.clone())
                .or_insert_with(|| PendingResourceMutation {
                    group_id: group_id.clone(),
                    resource: resource.clone(),
                    kind: kind.clone(),
                    total,
                    chunks: vec![None; total as usize],
                    received_bytes: 0,
                    updated_at: now,
                });
            if entry.group_id != group_id
                || entry.resource != resource
                || entry.kind != kind
                || entry.total != total
            {
                pending.remove(&key);
                return;
            }
            let slot = &mut entry.chunks[index as usize];
            if let Some(existing) = slot {
                if existing != &bytes {
                    pending.remove(&key);
                }
                return;
            }
            let Some(received_bytes) = entry.received_bytes.checked_add(bytes.len()) else {
                pending.remove(&key);
                return;
            };
            if received_bytes > MAX_RESOURCE_MUTATION_BYTES {
                pending.remove(&key);
                return;
            }
            entry.received_bytes = received_bytes;
            entry.updated_at = now;
            *slot = Some(bytes);
            if entry.chunks.iter().any(Option::is_none) {
                return;
            }
            pending.remove(&key)
        };

        let Some(complete) = complete else {
            return;
        };
        let mut payload = Vec::with_capacity(complete.received_bytes);
        for chunk in complete.chunks {
            let Some(chunk) = chunk else {
                return;
            };
            payload.extend_from_slice(&chunk);
        }
        let mutation = match complete.kind {
            ResourceMutationChunkKind::CoreBlock => ResourceMutation::CoreBlock { block: payload },
            ResourceMutationChunkKind::FilePut { path } => ResourceMutation::FilePut {
                path,
                bytes: payload,
            },
        };
        self.apply_resource_mutation(
            peer,
            &complete.group_id,
            complete.resource,
            &mutation_id,
            mutation,
        )
        .await;
    }

    async fn apply_resource_mutation(
        &self,
        peer: [u8; 32],
        group_id: &str,
        resource: ResourceRecord,
        mutation_id: &str,
        mutation: ResourceMutation,
    ) {
        if group_id.len() > 1024
            || !valid_resource_record_shape(&resource)
            || !Self::resource_mutation_kind_matches(resource.kind, &mutation)
            || !valid_resource_mutation_id(mutation_id, &storage_id(&resource.key))
        {
            return;
        }
        match &mutation {
            ResourceMutation::CoreBlock { block } if block.len() > MAX_RESOURCE_MUTATION_BYTES => {
                return;
            }
            ResourceMutation::FilePut { path, bytes }
                if path.len() > MAX_RESOURCE_PATH_BYTES
                    || bytes.len() > MAX_RESOURCE_MUTATION_BYTES =>
            {
                return;
            }
            ResourceMutation::FileDelete { path } if path.len() > MAX_RESOURCE_PATH_BYTES => {
                return;
            }
            _ => {}
        }
        let incoming_kv_revision = match (&resource.kind, &mutation) {
            (ResourceKind::KeyValue, ResourceMutation::CoreBlock { block }) => {
                let Ok(operation) = centeral_core::kv::KvOp::decode(block) else {
                    return;
                };
                if operation
                    .value
                    .as_ref()
                    .is_some_and(|value| value.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES)
                {
                    return;
                }
                Some(operation.revision.counter)
            }
            (ResourceKind::AppendOnlyLog, ResourceMutation::CoreBlock { block })
                if block.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES =>
            {
                return;
            }
            (
                ResourceKind::Hyperdrive | ResourceKind::BlobStore,
                ResourceMutation::FilePut { bytes, .. },
            ) if bytes.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES => {
                return;
            }
            _ => None,
        };
        let sender_device = hex::encode(peer);
        let sender = self.peer_account_id(peer);
        let resource_storage_id = storage_id(&resource.key);
        let _lifecycle_guard = self
            .resource_lifecycle_lock(&resource_storage_id)
            .lock_owned()
            .await;
        let _file_mutation_guard = match &mutation {
            ResourceMutation::FilePut { path, .. } | ResourceMutation::FileDelete { path } => Some(
                self.file_mutation_lock(&resource_storage_id, path)
                    .lock_owned()
                    .await,
            ),
            ResourceMutation::CoreBlock { .. } => None,
        };
        let (canonical_resource, missing_owner, resource_was_present_initially, bootstrap_guard) = {
            let mut state = self.state.lock().await;
            let own_device = state
                .devices
                .iter()
                .any(|device| device.id == sender_device && !device.revoked);
            let matching_group = state
                .groups
                .iter()
                .find(|group| group.id == group_id && group.resources.contains(&resource.key));
            let sender_role = matching_group.and_then(|group| {
                group
                    .members
                    .iter()
                    .find(|member| member.public_key == sender)
                    .map(|member| member.role)
            });
            let authorized = own_device || sender_role.is_some_and(GroupRole::can_write);
            if !authorized || state.pending_resource_deletions.contains(&resource.key) {
                return;
            }
            let resource_entity = resource_entity_id(&resource.key);
            if let Some(existing) = state.resources.iter().find(|item| item.key == resource.key) {
                if existing != &resource {
                    return;
                }
            } else {
                if state.resources.len() >= MAX_ACCOUNT_RESOURCES {
                    return;
                }
                if !own_device && sender_role != Some(GroupRole::Admin) {
                    // Writers may mutate an advertised resource, but only a group admin
                    // may bootstrap canonical metadata for mixed-version peers that did
                    // not receive it in GroupSync.
                    return;
                }
            }
            let missing_owner = if state.resource_owners.contains_key(&resource_entity) {
                None
            } else {
                let owner = if own_device {
                    state.local_public_key.clone()
                } else if sender_role == Some(GroupRole::Admin) {
                    sender.clone()
                } else {
                    return;
                };
                Some((resource_entity, owner))
            };
            let resource_present = state.resources.iter().any(|item| item.key == resource.key);
            if preflight_resource_account_state(
                &mut state,
                (!resource_present).then_some(&resource),
                missing_owner.as_ref(),
            )
            .is_err()
            {
                return;
            }
            if let ResourceMutation::FilePut { path, .. } | ResourceMutation::FileDelete { path } =
                &mutation
            {
                let revisions = state.file_revisions.get(&resource_storage_id);
                if revisions.is_some_and(|revisions| {
                    !revisions.contains_key(path) && revisions.len() >= MAX_RESOURCE_FILE_PATHS
                }) {
                    return;
                }
                if let Some(current) = revisions.and_then(|revisions| revisions.get(path))
                    && !mutation_is_newer(mutation_id, current)
                {
                    let owner_was_missing = missing_owner.is_some();
                    let persisted = self.persist_resource_mutation_marker(
                        &mut state,
                        &resource_storage_id,
                        mutation_id,
                        missing_owner,
                        "persist stale file-mutation revision clock",
                    );
                    drop(state);
                    if persisted && owner_was_missing {
                        self.broadcast_current_account_state().await;
                    }
                    return;
                }
            }
            let bootstrap_guard = if resource_present {
                None
            } else if own_device {
                Some(FileMutationBootstrapGuard::Account {
                    resource_tombstone_revision: state
                        .account_entity_revisions
                        .resource_tombstones
                        .get(&resource_entity_id(&resource.key))
                        .cloned()
                        .unwrap_or_default(),
                })
            } else {
                Some(FileMutationBootstrapGuard::Group {
                    group_id: group_id.to_string(),
                    revision: state
                        .group_revisions
                        .get(group_id)
                        .cloned()
                        .unwrap_or_default(),
                })
            };
            (
                state
                    .resources
                    .iter()
                    .find(|item| item.key == resource.key)
                    .cloned()
                    .unwrap_or_else(|| resource.clone()),
                missing_owner,
                resource_present,
                bootstrap_guard,
            )
        };

        if let ResourceMutation::FilePut { path, .. } | ResourceMutation::FileDelete { path } =
            &mutation
            && self
                .reconcile_committed_file_mutation_intent(&canonical_resource, path)
                .await
                .is_err()
        {
            return;
        }

        let Some(_flight) = ResourceMutationFlightGuard::acquire(
            self.resource_mutations_in_flight.clone(),
            (resource_storage_id.clone(), mutation_id.to_string()),
        ) else {
            return;
        };

        // Exact core dedupe is rebuilt lazily from authoritative core blocks after
        // restart without retaining one fingerprint per historical mutation. A duplicate
        // skips only the backend append: durable ordering/resource metadata still has to
        // converge after a prior registry-persistence failure.
        let core_already_applied = if matches!(&mutation, ResourceMutation::CoreBlock { .. }) {
            match self
                .core_mutation_seen(&canonical_resource, mutation_id)
                .await
            {
                Ok(seen) => seen,
                Err(_) => return,
            }
        } else {
            false
        };

        let path = self.resource_path(&canonical_resource.key);
        let mut file_intent_handle = None;
        if let ResourceMutation::FilePut {
            path: file_path,
            bytes,
        } = &mutation
        {
            let intent = FileMutationIntent {
                resource: canonical_resource.clone(),
                path: file_path.clone(),
                mutation_id: mutation_id.to_string(),
                operation: FileMutationIntentOperation::Put {
                    content_sha256: hex::encode(Sha256::digest(bytes)),
                    size: bytes.len() as u64,
                },
                owner_to_insert: missing_owner.as_ref().map(|(_, owner)| owner.clone()),
                resource_was_present: resource_was_present_initially,
                bootstrap_guard: bootstrap_guard.clone(),
                emit_resource_event: true,
            };
            match self.write_file_mutation_intent(&intent).await {
                Ok(handle) => file_intent_handle = Some(handle),
                Err(error) => {
                    tracing::warn!(%error, %mutation_id, path = %file_path, "failed to persist replicated file-mutation intent");
                    return;
                }
            }
        } else if let ResourceMutation::FileDelete { path: file_path } = &mutation {
            let intent = FileMutationIntent {
                resource: canonical_resource.clone(),
                path: file_path.clone(),
                mutation_id: mutation_id.to_string(),
                operation: FileMutationIntentOperation::Delete,
                owner_to_insert: missing_owner.as_ref().map(|(_, owner)| owner.clone()),
                resource_was_present: resource_was_present_initially,
                bootstrap_guard: bootstrap_guard.clone(),
                emit_resource_event: true,
            };
            match self.write_file_mutation_intent(&intent).await {
                Ok(handle) => file_intent_handle = Some(handle),
                Err(error) => {
                    tracing::warn!(%error, %mutation_id, path = %file_path, "failed to persist replicated file-mutation intent");
                    return;
                }
            }
        }
        if !core_already_applied
            && self
                .backends
                .create(path.clone(), canonical_resource.kind)
                .await
                .is_err()
        {
            if let Some(handle) = file_intent_handle.as_ref()
                && let Err(error) = clear_file_mutation_intent(handle)
            {
                tracing::warn!(%error, %mutation_id, "failed to clear intent after resource backend creation failure");
            }
            return;
        }
        // Strictly ordered histories use binary-search replay lookups. Legacy
        // out-of-order histories use bounded scans, while the in-process flight guard
        // serializes identical concurrent deliveries.

        let is_core_mutation = matches!(&mutation, ResourceMutation::CoreBlock { .. });
        // Backend application consumes the mutation. Retain only the small path/kind
        // metadata needed for registry bookkeeping rather than cloning a potentially
        // multi-megabyte block or file payload.
        let file_mutation = match &mutation {
            ResourceMutation::FilePut { path, .. } => Some((path.clone(), false)),
            ResourceMutation::FileDelete { path } => Some((path.clone(), true)),
            ResourceMutation::CoreBlock { .. } => None,
        };
        let applied = if core_already_applied {
            Ok(())
        } else {
            match mutation {
                ResourceMutation::CoreBlock { block }
                    if matches!(
                        canonical_resource.kind,
                        ResourceKind::KeyValue | ResourceKind::AppendOnlyLog
                    ) =>
                {
                    match encode_core_entry(mutation_id, &block) {
                        Ok(stored) => self.backends.append(path.clone(), stored).await.map(|_| ()),
                        Err(error) => Err(error),
                    }
                }
                ResourceMutation::FilePut { path: name, bytes }
                    if matches!(
                        canonical_resource.kind,
                        ResourceKind::Hyperdrive | ResourceKind::BlobStore
                    ) =>
                {
                    self.backends
                        .file(path.clone(), FileOperation::Put(name, Arc::new(bytes)))
                        .await
                        .map(|_| ())
                }
                ResourceMutation::FileDelete { path: name }
                    if matches!(
                        canonical_resource.kind,
                        ResourceKind::Hyperdrive | ResourceKind::BlobStore
                    ) =>
                {
                    self.backends
                        .file(path.clone(), FileOperation::Delete(name))
                        .await
                        .map(|_| ())
                }
                _ => Err("resource mutation kind does not match resource".into()),
            }
        };
        if let Err(error) = applied {
            if let Some(handle) = file_intent_handle.as_ref()
                && let Err(clear_error) = clear_file_mutation_intent(handle)
            {
                tracing::warn!(%clear_error, %error, %mutation_id, "replicated file mutation failed and intent cleanup also failed");
            }
            return;
        }

        if is_core_mutation {
            self.remember_core_mutation(
                &canonical_resource.key,
                mutation_id,
                !core_already_applied,
            )
            .await;
        }
        let mut state = self.state.lock().await;
        if state
            .pending_resource_deletions
            .contains(&canonical_resource.key)
        {
            drop(state);
            if let Some(handle) = file_intent_handle.as_ref()
                && let Err(error) = clear_file_mutation_intent(handle)
            {
                tracing::warn!(%error, %mutation_id, "failed to clear file intent after resource deletion");
            }
            return;
        }
        if let Some((file_path, _)) = file_mutation.as_ref()
            && state
                .file_revisions
                .get(&resource_storage_id)
                .is_some_and(|revisions| {
                    !revisions.contains_key(file_path) && revisions.len() >= MAX_RESOURCE_FILE_PATHS
                })
        {
            tracing::error!(
                %mutation_id,
                path = %file_path,
                "resource file-path limit changed while lifecycle lock was held; leaving durable intent for recovery"
            );
            return;
        }
        let is_file_mutation = file_mutation.is_some();
        let previous_clock = (!is_file_mutation).then(|| {
            state
                .resource_mutation_sequences
                .get(&resource_storage_id)
                .copied()
        });
        let previous_kv_clock = (!is_file_mutation).then(|| {
            state
                .kv_revision_sequences
                .get(&resource_storage_id)
                .copied()
        });
        let resource_was_present = state
            .resources
            .iter()
            .any(|item| item.key == canonical_resource.key);
        let account_revision_mask = AccountStateSyncChangeMask {
            resources: !resource_was_present,
            resource_owners: missing_owner
                .as_ref()
                .is_some_and(|(entity_id, _)| !state.resource_owners.contains_key(entity_id)),
            ..Default::default()
        };
        let account_may_change = account_revision_mask.any();
        let mut account_revision_rollback = account_may_change
            .then(|| AccountRevisionRollback::snapshot(&state, account_revision_mask));
        let inserted_owner = if let Some((entity_id, owner)) = missing_owner {
            if state.resource_owners.contains_key(&entity_id) {
                None
            } else {
                state.resource_owners.insert(entity_id.clone(), owner);
                Some(entity_id)
            }
        } else {
            None
        };
        if !resource_was_present {
            state.resources.push(canonical_resource.clone());
        }
        advance_resource_mutation_clock(&mut state, &resource_storage_id, mutation_id);
        if let Some(incoming_counter) = incoming_kv_revision {
            let counter = state
                .kv_revision_sequences
                .entry(resource_storage_id.clone())
                .or_default();
            *counter = (*counter).max(incoming_counter);
        }
        let tombstones = state
            .file_tombstones
            .entry(resource_storage_id.clone())
            .or_default();
        if let Some((file_path, is_delete)) = file_mutation.as_ref() {
            if *is_delete {
                tombstones.insert(file_path.clone());
            } else {
                tombstones.remove(file_path);
            }
            state
                .file_revisions
                .entry(resource_storage_id.clone())
                .or_default()
                .insert(file_path.clone(), mutation_id.to_string());
        }
        let event_rollback = broadcast_event_with_rollback(
            &mut state,
            Event::ResourceChanged(canonical_resource.clone()),
        );
        let account_changed = !resource_was_present || inserted_owner.is_some();
        debug_assert_eq!(account_changed, account_may_change);

        let account_revision_ready = if account_changed {
            account_revision_rollback.as_mut().is_none_or(|previous| {
                prepare_account_state_revision_scoped(&mut state, previous, account_revision_mask)
                    .is_ok()
            })
        } else {
            true
        };
        let persist_result = if account_revision_ready {
            self.persist(&state)
                .and_then(|_| sync_service_state_directory(&self.base_path))
        } else {
            Err("account replication revision could not be prepared".into())
        };
        if let Err(error) = persist_result {
            if is_file_mutation {
                // Hyperdrive and the fsynced intent are already the durable commit
                // record. Keep the converged in-memory metadata and leave the intent
                // for startup recovery instead of allocating/rewriting the previous
                // file contents solely to roll this transaction backward.
                tracing::error!(
                    %error,
                    %mutation_id,
                    "registry persistence failed after durable replicated file mutation; keeping intent for recovery"
                );
                drop(event_rollback);
                drop(account_revision_rollback);
                drop(state);
                if account_changed && account_revision_ready {
                    self.broadcast_current_account_state().await;
                }
                return;
            }

            if let Some(entity_id) = inserted_owner.as_ref() {
                state.resource_owners.remove(entity_id);
            }
            if !resource_was_present {
                state
                    .resources
                    .retain(|item| item.key != canonical_resource.key);
            }
            if let Some(previous_clock) = previous_clock {
                match previous_clock {
                    Some(sequence) => {
                        state
                            .resource_mutation_sequences
                            .insert(resource_storage_id.clone(), sequence);
                    }
                    None => {
                        state
                            .resource_mutation_sequences
                            .remove(&resource_storage_id);
                    }
                }
            }
            if let Some(previous_kv_clock) = previous_kv_clock {
                match previous_kv_clock {
                    Some(counter) => {
                        state
                            .kv_revision_sequences
                            .insert(resource_storage_id.clone(), counter);
                    }
                    None => {
                        state.kv_revision_sequences.remove(&resource_storage_id);
                    }
                }
            }
            if let Some(metadata) = account_revision_rollback {
                metadata.restore(&mut state);
            }
            restore_broadcast_events(&mut state, event_rollback);
            drop(state);
            tracing::warn!(
                %error,
                %mutation_id,
                "failed to persist replicated core mutation metadata; a retry may append one physical duplicate, which logical reads deduplicate"
            );
            return;
        }
        drop(account_revision_rollback);
        drop(event_rollback);
        drop(state);
        if let Some(handle) = file_intent_handle.as_ref()
            && let Err(error) = clear_file_mutation_intent(handle)
        {
            tracing::warn!(%error, %mutation_id, "replicated file mutation committed but intent cleanup failed");
        }
        if account_changed {
            self.broadcast_current_account_state().await;
        }
    }

    fn linked_device_peers(state: &ServiceState) -> Vec<[u8; 32]> {
        state
            .devices
            .iter()
            .filter(|device| !device.current && !device.revoked)
            .filter_map(|device| decode_public_key(&device.id).ok())
            .collect()
    }

    fn resolve_account_transports_matching<I>(
        &self,
        account_keys: I,
        include_direct_accounts: bool,
    ) -> Vec<[u8; 32]>
    where
        I: IntoIterator<Item = [u8; 32]>,
    {
        let Some(network) = self.network.as_ref() else {
            return Vec::new();
        };
        let targets = account_keys.into_iter().collect::<HashSet<_>>();
        if targets.is_empty() {
            return Vec::new();
        }
        let accounts = self
            .peer_accounts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut transports = Vec::with_capacity(targets.len());
        if include_direct_accounts {
            transports.extend(
                targets
                    .iter()
                    .copied()
                    .filter(|account| network.is_connected(account)),
            );
        }
        transports.extend(accounts.iter().filter_map(|(device, account)| {
            (network.is_connected(device)
                && decode_public_key(account)
                    .is_ok_and(|account_key| targets.contains(&account_key)))
            .then_some(*device)
        }));
        transports.sort_unstable();
        transports.dedup();
        transports
    }

    fn resolve_account_transports<I>(&self, account_keys: I) -> Vec<[u8; 32]>
    where
        I: IntoIterator<Item = [u8; 32]>,
    {
        self.resolve_account_transports_matching(account_keys, true)
    }

    fn resolve_single_account_transports(&self, account_key: [u8; 32]) -> Vec<[u8; 32]> {
        let Some(network) = self.network.as_ref() else {
            return Vec::new();
        };
        let accounts = self
            .peer_accounts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut transports = Vec::new();
        if network.is_connected(&account_key) {
            transports.push(account_key);
        }
        transports.extend(accounts.iter().filter_map(|(device, account)| {
            (network.is_connected(device)
                && decode_public_key(account).is_ok_and(|account| account == account_key))
            .then_some(*device)
        }));
        transports.sort_unstable();
        transports.dedup();
        transports
    }

    fn resolve_target_transports(&self, state: &ServiceState, target: &Target) -> Vec<[u8; 32]> {
        match target {
            Target::Account { public_key } => decode_public_key(public_key)
                .ok()
                .map(|account| self.resolve_single_account_transports(account))
                .unwrap_or_default(),
            Target::Group { group_id } => self.resolve_account_transports(
                state
                    .groups
                    .iter()
                    .find(|group| group.id == *group_id)
                    .into_iter()
                    .flat_map(|group| &group.members)
                    .filter(|member| member.public_key != state.local_public_key)
                    .filter_map(|member| decode_public_key(&member.public_key).ok()),
            ),
            Target::Device { device_id } => {
                let Some(network) = self.network.as_ref() else {
                    return Vec::new();
                };
                decode_public_key(device_id)
                    .ok()
                    .filter(|device| network.is_connected(device))
                    .into_iter()
                    .collect()
            }
        }
    }

    async fn disconnect_account_transports(&self, account_public_key: &str) {
        let Some(network) = &self.network else {
            return;
        };
        {
            let peer_accounts = self
                .peer_accounts
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (transport, account) in peer_accounts.iter() {
                if account == account_public_key {
                    network.disconnect(*transport);
                }
            }
        }
        if let Ok(account) = decode_public_key(account_public_key) {
            // The first/default device may use the account key directly and may not
            // yet have an entry in `peer_accounts`. Disconnect it explicitly too.
            network.disconnect(account);
            let _ = network.disconnect_account(account).await;
        }
    }

    async fn reserve_peer_frame_serialization(
        &self,
        bytes: usize,
    ) -> Result<OwnedSemaphorePermit, String> {
        let permits = u32::try_from(bytes.max(1))
            .map_err(|_| "peer frame exceeds serialization byte budget".to_string())?;
        self.peer_frame_serialization_bytes
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|_| "peer frame serialization byte budget is unavailable".to_string())
    }

    async fn serialize_peer_value(
        &self,
        value: &impl Serialize,
        too_large: &'static str,
    ) -> Result<(Arc<[u8]>, OwnedSemaphorePermit), String> {
        let bytes = serialized_size_with_limit(value, crate::net::MAX_PEER_FRAME_SIZE)
            .map_err(|_| too_large.to_string())?;
        let permit = self.reserve_peer_frame_serialization(bytes).await?;
        let encoded = serialize_with_limit(value, crate::net::MAX_PEER_FRAME_SIZE)
            .map_err(|_| too_large.to_string())?;
        Ok((Arc::from(encoded), permit))
    }

    async fn send_transport_frame(
        &self,
        peers: Vec<[u8; 32]>,
        frame: PeerFrame,
    ) -> Result<(), String> {
        self.send_transport_frame_to(&peers, frame).await
    }

    async fn send_transport_frame_to(
        &self,
        peers: &[[u8; 32]],
        frame: PeerFrame,
    ) -> Result<(), String> {
        let (bytes, _serialization_permit) = self
            .serialize_peer_value(&frame, "peer frame exceeds maximum size")
            .await?;
        self.send_transport_bytes_to(peers, bytes).await
    }

    async fn send_transport_bytes(
        &self,
        peers: Vec<[u8; 32]>,
        bytes: Arc<[u8]>,
    ) -> Result<(), String> {
        self.send_transport_bytes_to(&peers, bytes).await
    }

    async fn send_transport_bytes_to(
        &self,
        peers: &[[u8; 32]],
        bytes: Arc<[u8]>,
    ) -> Result<(), String> {
        if peers.is_empty() {
            return Err("no peer target provided".into());
        }
        let Some(network) = self.network.as_ref() else {
            return Err("network is unavailable".into());
        };
        if let [peer] = peers {
            if !network.is_connected(peer) {
                return Err("no connected transport matched the requested target".into());
            }
            return network.send_shared(*peer, bytes).await;
        }
        let mut resolved = peers
            .iter()
            .copied()
            .filter(|peer| network.is_connected(peer))
            .collect::<Vec<_>>();
        resolved.sort_unstable();
        resolved.dedup();
        if resolved.is_empty() {
            return Err("no connected transport matched the requested target".into());
        }
        let mut sent = false;
        let mut last_error = None;
        for peers in resolved.chunks(MAX_CONCURRENT_PEER_SENDS) {
            let mut sends = tokio::task::JoinSet::new();
            for &peer in peers {
                let network = network.clone();
                let bytes = bytes.clone();
                sends.spawn(async move { network.send_shared(peer, bytes).await });
            }
            while let Some(result) = sends.join_next().await {
                match result {
                    Ok(Ok(())) => sent = true,
                    Ok(Err(error)) => last_error = Some(error),
                    Err(error) => last_error = Some(format!("peer send task failed: {error}")),
                }
            }
        }
        if sent {
            Ok(())
        } else {
            Err(last_error.unwrap_or_else(|| "peer send failed".into()))
        }
    }

    async fn send_single_account_frame(
        &self,
        account: [u8; 32],
        frame: PeerFrame,
    ) -> Result<(), String> {
        let transports = self.resolve_single_account_transports(account);
        self.send_transport_frame(transports, frame).await
    }

    fn encode_group_sync_frame(
        state: &ServiceState,
        group: &GroupRecord,
    ) -> Result<Vec<u8>, String> {
        serialize_with_limit(
            &GroupSyncFrameRef::from_state(state, group),
            crate::net::MAX_PEER_FRAME_SIZE,
        )
        .map_err(|_| "group replication state exceeds the 16 MiB peer-frame limit".to_string())
    }

    fn ensure_group_sync_frame_encodable(
        state: &ServiceState,
        group_id: &str,
    ) -> Result<(), String> {
        let group = state
            .groups
            .iter()
            .find(|group| group.id == group_id)
            .ok_or_else(|| "group not found".to_string())?;
        serialized_size_with_limit(
            &GroupSyncFrameRef::from_state(state, group),
            crate::net::MAX_PEER_FRAME_SIZE,
        )
        .map(|_| ())
        .map_err(|_| "group replication state exceeds the 16 MiB peer-frame limit".to_string())
    }

    async fn broadcast_group(&self, group_id: &str) {
        let Ok(_serialization_permit) = self
            .reserve_peer_frame_serialization(crate::net::MAX_PEER_FRAME_SIZE)
            .await
        else {
            return;
        };
        let encoded = {
            let state = self.state.lock().await;
            let Some(group) = state.groups.iter().find(|group| group.id == group_id) else {
                return;
            };
            let mut peers = self.resolve_account_transports(
                group
                    .members
                    .iter()
                    .filter(|member| member.public_key != state.local_public_key)
                    .filter_map(|member| decode_public_key(&member.public_key).ok()),
            );
            peers.extend(Self::linked_device_peers(&state));
            peers.sort_unstable();
            peers.dedup();
            Self::encode_group_sync_frame(&state, group)
                .map(|bytes| (peers, Arc::<[u8]>::from(bytes)))
        };
        let Ok((peers, bytes)) = encoded else {
            return;
        };
        let _ = self.send_transport_bytes(peers, bytes).await;
    }

    async fn broadcast_devices(&self) {
        let (devices, peers) = {
            let state = self.state.lock().await;
            (state.devices.clone(), Self::linked_device_peers(&state))
        };
        let _ = self
            .send_transport_frame(peers, PeerFrame::DeviceSync { devices })
            .await;
    }

    async fn broadcast_group_delete(&self, group: &GroupRecord) {
        let (local, device_peers, revision) = {
            let state = self.state.lock().await;
            (
                state.local_public_key.clone(),
                Self::linked_device_peers(&state),
                state
                    .group_tombstones
                    .get(&group.id)
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let mut peers = self.resolve_account_transports(
            group
                .members
                .iter()
                .filter(|member| member.public_key != local)
                .filter_map(|member| decode_public_key(&member.public_key).ok()),
        );
        peers.extend(device_peers);
        peers.sort_unstable();
        peers.dedup();
        let _ = self
            .send_transport_frame(
                peers,
                PeerFrame::GroupDelete {
                    group_id: group.id.clone(),
                    revision,
                },
            )
            .await;
    }

    async fn send_resource_mutation_frame(
        &self,
        peers: &[[u8; 32]],
        group_id: &str,
        resource: &ResourceRecord,
        mutation_id: &str,
        mutation: ResourceMutationRef<'_>,
    ) -> Result<(), String> {
        let (kind, payload) = match mutation {
            ResourceMutationRef::CoreBlock { block }
                if block.len() > MAX_RELIABLE_PAYLOAD_CHUNK =>
            {
                (Some(ResourceMutationChunkKind::CoreBlock), Some(block))
            }
            ResourceMutationRef::FilePut { path, bytes }
                if bytes.len() > MAX_RELIABLE_PAYLOAD_CHUNK =>
            {
                (
                    Some(ResourceMutationChunkKind::FilePut {
                        path: path.to_string(),
                    }),
                    Some(bytes),
                )
            }
            _ => (None, None),
        };
        let (Some(kind), Some(payload)) = (kind, payload) else {
            let (bytes, _serialization_permit) = self
                .serialize_peer_value(
                    &ResourceMutationFrameRef {
                        frame: "resource_mutation",
                        group_id,
                        resource,
                        mutation_id,
                        mutation,
                    },
                    "resource mutation exceeds the peer-frame limit",
                )
                .await?;
            return self.send_transport_bytes_to(peers, bytes).await;
        };
        if payload.len() > MAX_RESOURCE_MUTATION_BYTES {
            return Err("resource mutation exceeds maximum replicated size".into());
        }
        let total = payload.len().div_ceil(MAX_RELIABLE_PAYLOAD_CHUNK);
        let total = u32::try_from(total).map_err(|_| "resource mutation has too many chunks")?;
        for index in 0..total {
            let start = index as usize * MAX_RELIABLE_PAYLOAD_CHUNK;
            let end = (start + MAX_RELIABLE_PAYLOAD_CHUNK).min(payload.len());
            let (bytes, _serialization_permit) = self
                .serialize_peer_value(
                    &ResourceMutationChunkFrameRef {
                        frame: "resource_mutation_chunk",
                        group_id,
                        resource,
                        mutation_id,
                        kind: &kind,
                        index,
                        total,
                        bytes: &payload[start..end],
                    },
                    "resource mutation chunk exceeds the peer-frame limit",
                )
                .await?;
            self.send_transport_bytes_to(peers, bytes).await?;
        }
        Ok(())
    }

    async fn broadcast_resource_mutation(
        &self,
        resource: ResourceRecord,
        mutation_id: String,
        mutation: ResourceMutation,
    ) {
        self.broadcast_resource_mutation_ref(
            &resource,
            &mutation_id,
            ResourceMutationRef::from(&mutation),
        )
        .await;
    }

    async fn broadcast_resource_mutation_ref(
        &self,
        resource: &ResourceRecord,
        mutation_id: &str,
        mutation: ResourceMutationRef<'_>,
    ) {
        // Snapshot only matching group identities. Materializing every group's full
        // decoded member list at once scales as groups × members and can rival the
        // registry itself. Resolve one group's current membership at a time instead.
        let (groups, mut device_peers) = {
            let state = self.state.lock().await;
            let groups = state
                .groups
                .iter()
                .enumerate()
                .filter(|(_, group)| group.resources.contains(&resource.key))
                .map(|(index, group)| (index, group.id.clone()))
                .collect::<Vec<_>>();
            (groups, Self::linked_device_peers(&state))
        };
        device_peers.sort_unstable();
        device_peers.dedup();
        let _ = self
            .send_resource_mutation_frame(&device_peers, "", resource, mutation_id, mutation)
            .await;
        for (index, group_id) in groups {
            let accounts = {
                let state = self.state.lock().await;
                let group = state
                    .groups
                    .get(index)
                    .filter(|group| group.id == group_id)
                    .or_else(|| state.groups.iter().find(|group| group.id == group_id));
                let Some(group) = group else {
                    continue;
                };
                let local = state.local_public_key.as_str();
                group
                    .members
                    .iter()
                    .filter(|member| member.public_key != local)
                    .filter_map(|member| decode_public_key(&member.public_key).ok())
                    .collect::<Vec<_>>()
            };
            let mut peers = self.resolve_account_transports(accounts);
            peers.sort_unstable();
            peers.dedup();
            let _ = self
                .send_resource_mutation_frame(&peers, &group_id, resource, mutation_id, mutation)
                .await;
        }
    }

    async fn sync_peer(&self, peer: [u8; 32]) {
        let peer_device = hex::encode(peer);
        let public_key = self.peer_account_id(peer);
        let (own_device, same_account, group_ids, resource_keys, devices) = {
            let state = self.state.lock().await;
            let own_device = state
                .devices
                .iter()
                .any(|device| device.id == peer_device && !device.revoked);
            let mut group_ids = Vec::new();
            // Deduplicate borrowed group resource keys while the state lock is held.
            // A resource shared through many groups should be cloned once for reconnect
            // replay, not once per group before the set discards the duplicates. Own
            // devices already receive every local resource, so they do not need the
            // group-resource union at all.
            let mut shared_resource_keys = BTreeSet::new();
            for group in &state.groups {
                if own_device
                    || group
                        .members
                        .iter()
                        .any(|member| member.public_key == public_key)
                {
                    group_ids.push(group.id.clone());
                    if !own_device {
                        shared_resource_keys.extend(group.resources.iter());
                    }
                }
            }
            let resource_keys: Vec<ResourceKey> = if own_device {
                state
                    .resources
                    .iter()
                    .map(|resource| resource.key.clone())
                    .collect()
            } else {
                shared_resource_keys.into_iter().cloned().collect()
            };
            (
                own_device,
                state.local_public_key == public_key,
                group_ids,
                resource_keys,
                own_device.then(|| state.devices.clone()),
            )
        };

        if same_account && !own_device {
            return;
        }
        if own_device {
            if let Some(devices) = devices {
                let _ = self
                    .send_transport_frame_to(&[peer], PeerFrame::DeviceSync { devices })
                    .await;
            }
            self.send_account_state_to_peer(peer).await;
        }

        // Re-materialize one group at a time instead of holding a reconnect-wide
        // snapshot of group/resource ownership state. Authorization may have changed
        // while earlier frames were in flight, so re-check it under the state lock.
        for group_id in group_ids {
            let Ok(_serialization_permit) = self
                .reserve_peer_frame_serialization(crate::net::MAX_PEER_FRAME_SIZE)
                .await
            else {
                return;
            };
            let bytes = {
                let state = self.state.lock().await;
                let own_device_now = state
                    .devices
                    .iter()
                    .any(|device| device.id == peer_device && !device.revoked);
                if same_account && !own_device_now {
                    return;
                }
                let Some(group) = state.groups.iter().find(|group| group.id == group_id) else {
                    continue;
                };
                if !own_device_now
                    && !group
                        .members
                        .iter()
                        .any(|member| member.public_key == public_key)
                {
                    continue;
                }
                Self::encode_group_sync_frame(&state, group).map(Arc::<[u8]>::from)
            };
            if let Ok(bytes) = bytes {
                let _ = self.send_transport_bytes_to(&[peer], bytes).await;
            }
        }

        for resource_key in resource_keys {
            let Some((resource, group_id)) = ({
                let state = self.state.lock().await;
                let own_device_now = state
                    .devices
                    .iter()
                    .any(|device| device.id == peer_device && !device.revoked);
                if same_account && !own_device_now {
                    return;
                }
                let resource = state
                    .resources
                    .iter()
                    .find(|resource| resource.key == resource_key)
                    .cloned();
                resource.and_then(|resource| {
                    if own_device_now {
                        Some((resource, String::new()))
                    } else {
                        state
                            .groups
                            .iter()
                            .find(|group| {
                                group.resources.contains(&resource.key)
                                    && group
                                        .members
                                        .iter()
                                        .any(|member| member.public_key == public_key)
                            })
                            .map(|group| (resource, group.id.clone()))
                    }
                })
            }) else {
                continue;
            };

            match resource.kind {
                ResourceKind::KeyValue | ResourceKind::AppendOnlyLog => {
                    let _ = self
                        .sync_core_resource_to_peer(peer, &group_id, &resource)
                        .await;
                }
                ResourceKind::Hyperdrive | ResourceKind::BlobStore => {
                    let resource_storage_id = storage_id(&resource.key);
                    let backend_path = self.resource_path(&resource.key);
                    if let Ok(path_count) = self
                        .backends
                        .validate_file_paths(backend_path.clone(), MAX_RESOURCE_FILE_PATHS)
                        .await
                    {
                        let mut cursor: Option<String> = None;
                        let mut replayed = 0usize;
                        while replayed < path_count {
                            let page_limit = RECONNECT_FILE_PATH_BATCH.min(path_count - replayed);
                            let paths = match self
                                .backends
                                .file_paths_page(backend_path.clone(), cursor.clone(), page_limit)
                                .await
                            {
                                Ok(paths) => paths,
                                Err(_) => break,
                            };
                            if paths.is_empty() {
                                break;
                            }
                            let page_len = paths.len();
                            cursor = paths.last().cloned();
                            for path in paths {
                                let bytes = match self
                                    .backends
                                    .file(backend_path.clone(), FileOperation::Get(path.clone()))
                                    .await
                                {
                                    Ok(FileResult::Value(Some(bytes))) => bytes,
                                    Ok(FileResult::Value(None)) => continue,
                                    Ok(FileResult::Applied) | Err(_) => continue,
                                };
                                let mutation_id = self
                                    .state
                                    .lock()
                                    .await
                                    .file_revisions
                                    .get(&resource_storage_id)
                                    .and_then(|revisions| revisions.get(&path))
                                    .cloned()
                                    .unwrap_or_else(|| {
                                        stable_mutation_id_parts(
                                            &resource.key,
                                            0,
                                            &[path.as_bytes(), &bytes],
                                        )
                                    });
                                let mutation = ResourceMutation::FilePut { path, bytes };
                                let _ = self
                                    .send_resource_mutation_frame(
                                        std::slice::from_ref(&peer),
                                        &group_id,
                                        &resource,
                                        &mutation_id,
                                        ResourceMutationRef::from(&mutation),
                                    )
                                    .await;
                            }
                            replayed = replayed.saturating_add(page_len);
                            if page_len < page_limit {
                                break;
                            }
                        }
                    }

                    // A resource may retain tens of thousands of deletion tombstones.
                    // Cursor through a small batch so reconnect does not clone the whole
                    // BTreeSet or the account-wide revision map into one transient snapshot.
                    let mut cursor: Option<String> = None;
                    loop {
                        let batch = {
                            let state = self.state.lock().await;
                            let Some(paths) = state.file_tombstones.get(&resource_storage_id)
                            else {
                                break;
                            };
                            let revisions = state.file_revisions.get(&resource_storage_id);
                            if let Some(cursor) = cursor.as_ref() {
                                paths
                                    .range((
                                        std::ops::Bound::Excluded(cursor.clone()),
                                        std::ops::Bound::Unbounded,
                                    ))
                                    .take(RECONNECT_TOMBSTONE_BATCH)
                                    .map(|path| {
                                        (
                                            path.clone(),
                                            revisions
                                                .and_then(|revisions| revisions.get(path))
                                                .cloned(),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            } else {
                                paths
                                    .iter()
                                    .take(RECONNECT_TOMBSTONE_BATCH)
                                    .map(|path| {
                                        (
                                            path.clone(),
                                            revisions
                                                .and_then(|revisions| revisions.get(path))
                                                .cloned(),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            }
                        };
                        if batch.is_empty() {
                            break;
                        }
                        cursor = batch.last().map(|(path, _)| path.clone());
                        let batch_len = batch.len();
                        for (path, revision) in batch {
                            let mutation_id = revision.unwrap_or_else(|| {
                                stable_mutation_id_parts(
                                    &resource.key,
                                    0,
                                    &[b"delete:", path.as_bytes()],
                                )
                            });
                            let mutation = ResourceMutation::FileDelete { path };
                            let _ = self
                                .send_resource_mutation_frame(
                                    std::slice::from_ref(&peer),
                                    &group_id,
                                    &resource,
                                    &mutation_id,
                                    ResourceMutationRef::from(&mutation),
                                )
                                .await;
                        }
                        if batch_len < RECONNECT_TOMBSTONE_BATCH {
                            break;
                        }
                    }
                }
            }
        }
    }

    pub async fn set_local_public_key(&self, public_key: String) -> Result<(), String> {
        validate_public_key(&public_key)?;
        let mut state = self.state.lock().await;
        if state.local_public_key == public_key {
            return Ok(());
        }
        let previous_public_key = std::mem::replace(&mut state.local_public_key, public_key);
        match self.persist(&state) {
            Ok(()) => Ok(()),
            Err(error) => {
                state.local_public_key = previous_public_key;
                Err(error)
            }
        }
    }

    fn resource_lifecycle_lock(&self, resource_storage_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self
            .resource_lifecycle_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = locks
            .get(resource_storage_id)
            .and_then(std::sync::Weak::upgrade)
        {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(resource_storage_id.to_string(), Arc::downgrade(&lock));
        lock
    }

    fn core_mutation_index_lock(&self, resource_storage_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self
            .core_mutation_index_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = locks
            .get(resource_storage_id)
            .and_then(std::sync::Weak::upgrade)
        {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(resource_storage_id.to_string(), Arc::downgrade(&lock));
        lock
    }

    async fn ensure_core_mutation_index(&self, resource: &ResourceRecord) -> Result<(), String> {
        let storage = storage_id(&resource.key);
        if self
            .core_mutation_indexes
            .lock()
            .await
            .get(&storage)
            .is_some_and(|index| index.complete)
        {
            return Ok(());
        }

        let _index_guard = self.core_mutation_index_lock(&storage).lock_owned().await;
        if self
            .core_mutation_indexes
            .lock()
            .await
            .get(&storage)
            .is_some_and(|index| index.complete)
        {
            return Ok(());
        }

        let mut start = 0_u64;
        let mut max_sequence = None::<u64>;
        let mut last_physical_id = None::<String>;
        let mut physical_ids_sorted = true;
        loop {
            let blocks = self
                .backends
                .blocks(self.resource_path(&resource.key), start, 10_000)
                .await?;
            if blocks.is_empty() {
                break;
            }
            let count = blocks.len() as u64;
            for (offset, block) in blocks.into_iter().enumerate() {
                let id = decode_core_entry_id_ref(&resource.key, start + offset as u64, &block);
                if let Some(sequence) = mutation_sequence(id.as_ref()) {
                    max_sequence =
                        Some(max_sequence.map_or(sequence, |current| current.max(sequence)));
                }
                // Strict ordering proves both ordering and uniqueness without retaining
                // one fingerprint per historical block. Any duplicate necessarily creates
                // a non-increasing adjacent pair somewhere in the physical sequence.
                if last_physical_id
                    .as_ref()
                    .is_some_and(|previous| previous.as_str() >= id.as_ref())
                {
                    physical_ids_sorted = false;
                }
                if let Some(previous) = last_physical_id.as_mut() {
                    previous.clear();
                    previous.push_str(id.as_ref());
                } else {
                    last_physical_id = Some(id.into_owned());
                }
            }
            start = start
                .checked_add(count)
                .ok_or_else(|| "core history index overflow".to_string())?;
        }
        {
            let mut indexes = self.core_mutation_indexes.lock().await;
            let index = indexes.entry(storage.clone()).or_default();
            index.physical_length = start;
            index.physical_ids_sorted = physical_ids_sorted;
            index.last_physical_id = last_physical_id;
            index.complete = true;
        }
        if let Some(sequence) = max_sequence {
            let mut state = self.state.lock().await;
            let clock = state
                .resource_mutation_sequences
                .entry(storage)
                .or_default();
            *clock = (*clock).max(sequence);
        }
        Ok(())
    }

    async fn core_mutation_seen(
        &self,
        resource: &ResourceRecord,
        mutation_id: &str,
    ) -> Result<bool, String> {
        self.ensure_core_mutation_index(resource).await?;
        let storage = storage_id(&resource.key);
        let (physical_length, physical_ids_sorted) = {
            let indexes = self.core_mutation_indexes.lock().await;
            let index = indexes
                .get(&storage)
                .ok_or_else(|| "core mutation index disappeared".to_string())?;
            (index.physical_length, index.physical_ids_sorted)
        };
        if physical_length == 0 {
            return Ok(false);
        }

        let path = self.resource_path(&resource.key);
        if physical_ids_sorted {
            // Strictly sorted current histories need only O(log n) block reads and O(1)
            // retained memory for exact replay detection.
            let mut low = 0_u64;
            let mut high = physical_length;
            while low < high {
                let mid = low + (high - low) / 2;
                let mut blocks = self.backends.blocks(path.clone(), mid, 1).await?;
                let stored = blocks
                    .pop()
                    .ok_or_else(|| format!("core block {mid} disappeared during replay lookup"))?;
                let id = decode_core_entry_id_ref(&resource.key, mid, &stored);
                match id.as_ref().cmp(mutation_id) {
                    std::cmp::Ordering::Less => low = mid + 1,
                    std::cmp::Ordering::Greater => high = mid,
                    std::cmp::Ordering::Equal => return Ok(true),
                }
            }
            return Ok(false);
        }

        // Legacy/out-of-order histories cannot be binary-searched. Scan them in bounded
        // backend batches instead of retaining an unbounded fingerprint set for daemon
        // lifetime. This preserves exact replay protection at the cost of a slower legacy
        // lookup, while normal strictly ordered histories stay logarithmic.
        let mut start = 0_u64;
        while start < physical_length {
            let blocks = self.backends.blocks(path.clone(), start, 10_000).await?;
            if blocks.is_empty() {
                return Err(format!(
                    "core history ended at {start} below indexed length {physical_length}"
                ));
            }
            let count = blocks.len() as u64;
            for (offset, block) in blocks.into_iter().enumerate() {
                let index = start
                    .checked_add(offset as u64)
                    .ok_or_else(|| "core history index overflow".to_string())?;
                if decode_core_entry_id_ref(&resource.key, index, &block).as_ref() == mutation_id {
                    return Ok(true);
                }
            }
            start = start
                .checked_add(count)
                .ok_or_else(|| "core history index overflow".to_string())?;
        }
        Ok(false)
    }

    async fn remember_core_mutation(
        &self,
        resource: &ResourceKey,
        mutation_id: &str,
        appended: bool,
    ) {
        if !appended {
            return;
        }
        let mut indexes = self.core_mutation_indexes.lock().await;
        let index = indexes.entry(storage_id(resource)).or_default();
        if index.complete {
            if index
                .last_physical_id
                .as_ref()
                .is_some_and(|previous| previous.as_str() >= mutation_id)
            {
                index.physical_ids_sorted = false;
            }
            index.physical_length = index.physical_length.saturating_add(1);
            index.last_physical_id = Some(mutation_id.to_string());
        }
    }

    async fn reconcile_committed_file_mutation_intent(
        &self,
        resource: &ResourceRecord,
        path: &str,
    ) -> Result<(), String> {
        // A previous storage write may have succeeded while the registry rewrite failed.
        // Its fsynced intent deliberately remains. Before admitting another mutation for
        // the same path, make the already-converged in-memory metadata durable and retire
        // that intent instead of forcing a process restart to recover it.
        let _gate = self.file_mutation_intent_gate.lock().await;
        let Some((handle, intent)) = load_file_mutation_intent_for_path(
            &self.base_path,
            self.state_key.as_ref(),
            &resource.key,
            path,
        )?
        else {
            return Ok(());
        };
        if intent.resource != *resource {
            return Err("pending file mutation belongs to different resource metadata".into());
        }

        let state = self.state.lock().await;
        let storage = storage_id(&resource.key);
        let metadata_committed = state.resources.iter().any(|current| current == resource)
            && state
                .file_revisions
                .get(&storage)
                .and_then(|revisions| revisions.get(path))
                .is_some_and(|current| !mutation_is_newer(&intent.mutation_id, current));
        if !metadata_committed {
            return Err("previous file mutation still requires recovery".into());
        }
        self.persist(&state)
            .and_then(|_| sync_service_state_directory(&self.base_path))?;
        drop(state);
        clear_file_mutation_intent(&handle)
    }

    async fn write_file_mutation_intent(
        &self,
        intent: &FileMutationIntent,
    ) -> Result<FileMutationIntentHandle, String> {
        // The on-disk count and create must be one admission transaction. Per-path
        // mutation locks prevent duplicate mutations for one file, but mutations for
        // different paths can otherwise race past the global intent cap.
        let _gate = self.file_mutation_intent_gate.lock().await;
        persist_file_mutation_intent(&self.base_path, self.state_key.as_ref(), intent)
    }

    fn file_mutation_lock(&self, resource_storage_id: &str, path: &str) -> Arc<Mutex<()>> {
        let key = (resource_storage_id.to_string(), path.to_string());
        let mut locks = self
            .file_mutation_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = locks.get(&key).and_then(std::sync::Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }

    fn app_event_notifier(&self, app_id: &str) -> Arc<Notify> {
        let mut notifiers = self
            .app_event_notifies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        notifiers.retain(|_, notifier| notifier.strong_count() != 0);
        if let Some(notifier) = notifiers.get(app_id).and_then(std::sync::Weak::upgrade) {
            return notifier;
        }
        let notifier = Arc::new(Notify::new());
        notifiers.insert(app_id.to_string(), Arc::downgrade(&notifier));
        notifier
    }

    fn notify_app_event(&self, app_id: &str) {
        let notifier = self
            .app_event_notifies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(app_id)
            .and_then(std::sync::Weak::upgrade);
        if let Some(notifier) = notifier {
            notifier.notify_waiters();
        }
    }

    fn service_path(&self) -> PathBuf {
        self.base_path.join("service")
    }

    fn persist(&self, state: &ServiceState) -> Result<(), String> {
        let result = persist_state(&self.base_path, state, self.state_key.as_ref());
        if result.is_ok() {
            self.event_notify.notify_waiters();
        }
        result
    }

    fn persist_resource_mutation_marker(
        &self,
        state: &mut ServiceState,
        resource_storage_id: &str,
        mutation_id: &str,
        owner: Option<(String, String)>,
        context: &'static str,
    ) -> bool {
        let previous_sequence = state
            .resource_mutation_sequences
            .get(resource_storage_id)
            .copied();
        let inserted_owner = owner.and_then(|(entity_id, new_owner)| {
            if state.resource_owners.contains_key(&entity_id) {
                None
            } else {
                state.resource_owners.insert(entity_id.clone(), new_owner);
                Some(entity_id)
            }
        });
        let account_revision_mask = AccountStateSyncChangeMask {
            resource_owners: inserted_owner.is_some(),
            ..Default::default()
        };
        let mut account_revision_rollback = inserted_owner
            .as_ref()
            .map(|_| AccountRevisionRollback::snapshot(state, account_revision_mask));
        advance_resource_mutation_clock(state, resource_storage_id, mutation_id);
        let sequence_changed = state
            .resource_mutation_sequences
            .get(resource_storage_id)
            .copied()
            != previous_sequence;
        if !sequence_changed && inserted_owner.is_none() {
            return true;
        }
        let persist_result = if let Some(previous) = account_revision_rollback.as_mut() {
            prepare_account_state_revision_scoped(state, previous, account_revision_mask)
                .and_then(|_| self.persist(state))
        } else {
            self.persist(state)
        };
        if let Err(error) = persist_result {
            match previous_sequence {
                Some(sequence) => {
                    state
                        .resource_mutation_sequences
                        .insert(resource_storage_id.to_string(), sequence);
                }
                None => {
                    state
                        .resource_mutation_sequences
                        .remove(resource_storage_id);
                }
            }
            if let Some(entity_id) = inserted_owner {
                state.resource_owners.remove(&entity_id);
            }
            if let Some(metadata) = account_revision_rollback {
                metadata.restore(state);
            }
            tracing::error!(%error, context, %mutation_id, "failed to persist mutation ordering metadata");
            return false;
        }
        true
    }

    fn touch_group_revision(state: &mut ServiceState, group_id: &str) -> Result<String, String> {
        let previous_sequence = state.group_revision_sequences.get(group_id).copied();
        let previous_revision = state.group_revisions.get(group_id).cloned();
        let previous_tombstone = state.group_tombstones.get(group_id).cloned();
        let revision = next_group_revision(state, group_id)?;
        state
            .group_revisions
            .insert(group_id.to_string(), revision.clone());
        state.group_tombstones.remove(group_id);
        if let Err(error) = Self::ensure_group_sync_frame_encodable(state, group_id) {
            match previous_sequence {
                Some(sequence) => {
                    state
                        .group_revision_sequences
                        .insert(group_id.to_string(), sequence);
                }
                None => {
                    state.group_revision_sequences.remove(group_id);
                }
            }
            match previous_revision {
                Some(previous) => {
                    state.group_revisions.insert(group_id.to_string(), previous);
                }
                None => {
                    state.group_revisions.remove(group_id);
                }
            }
            match previous_tombstone {
                Some(previous) => {
                    state
                        .group_tombstones
                        .insert(group_id.to_string(), previous);
                }
                None => {
                    state.group_tombstones.remove(group_id);
                }
            }
            return Err(error);
        }
        Ok(revision)
    }

    fn tombstone_group(state: &mut ServiceState, group_id: &str) -> Result<String, String> {
        if !state.group_tombstones.contains_key(group_id)
            && state.group_tombstones.len() >= MAX_REPLICATION_TOMBSTONES
        {
            return Err("group tombstone limit reached".into());
        }
        let revision = next_group_revision(state, group_id)?;
        state.group_revisions.remove(group_id);
        state
            .group_tombstones
            .insert(group_id.to_string(), revision.clone());
        Ok(revision)
    }

    async fn reserve_mutation_id(&self, resource: &ResourceKey) -> Result<String, String> {
        let mut state = self.state.lock().await;
        let resource_storage_id = storage_id(resource);
        let previous_sequence = state
            .resource_mutation_sequences
            .get(&resource_storage_id)
            .copied();
        let id = allocate_resource_mutation_id(&mut state, resource)?;
        if let Err(error) = self.persist(&state) {
            match previous_sequence {
                Some(sequence) => {
                    state
                        .resource_mutation_sequences
                        .insert(resource_storage_id, sequence);
                }
                None => {
                    state
                        .resource_mutation_sequences
                        .remove(&resource_storage_id);
                }
            }
            return Err(error);
        }
        Ok(id)
    }

    async fn register_resource(
        &self,
        app_id: &str,
        registration: centeral_sdk::protocol::ResourceRegistration,
    ) -> Response {
        if !validate_resource_id(&registration.id) {
            return rejected(
                "resource_id",
                "resource id cannot be empty or exceed 1024 bytes",
            );
        }
        if registration.display_name.trim().is_empty()
            || registration.display_name.trim().len() > MAX_DISPLAY_NAME_BYTES
        {
            return rejected("display_name", "display name must be 1-256 bytes");
        }
        if !resource_metadata_within_limits(&registration.metadata) {
            return rejected("metadata", "resource metadata exceeds provider limits");
        }
        let key = ResourceKey {
            app_id: app_id.to_string(),
            resource_id: registration.id,
        };
        let storage = storage_id(&key);
        let _lifecycle_guard = self.resource_lifecycle_lock(&storage).lock_owned().await;
        {
            let state = self.state.lock().await;
            if let Some(existing) = state.resources.iter().find(|item| item.key == key) {
                if existing.kind == registration.kind {
                    return Response::Resource(existing.clone());
                }
                return rejected(
                    "resource_conflict",
                    "the resource is already registered with another kind",
                );
            }
            if state.resources.len() >= MAX_ACCOUNT_RESOURCES {
                return rejected("resource_limit", "resource registration limit reached");
            }
            if state.pending_resource_deletions.contains(&key) {
                drop(state);
                if let Err(error) = self.finish_resource_deletion_locked(&key).await {
                    return rejected("storage", &error);
                }
            }
        }

        let path = self.resource_path(&key);
        let storage_existed = path.exists();
        let public_key = match self.backends.create(path.clone(), registration.kind).await {
            Ok(key) => key,
            Err(error) => {
                if !storage_existed {
                    self.cleanup_uncommitted_resource_backend(path).await;
                }
                return rejected("storage", &error);
            }
        };
        let resource = ResourceRecord {
            key,
            display_name: registration.display_name.trim().to_string(),
            kind: registration.kind,
            public_key,
            metadata: registration.metadata,
        };
        let mut state = self.state.lock().await;
        if let Some(existing) = state.resources.iter().find(|item| item.key == resource.key) {
            if existing.kind == resource.kind {
                return Response::Resource(existing.clone());
            }
            let cleanup = !storage_existed;
            drop(state);
            if cleanup {
                self.cleanup_uncommitted_resource_backend(path).await;
            }
            return rejected(
                "resource_conflict",
                "the resource was concurrently registered with another kind",
            );
        }
        if state.pending_resource_deletions.contains(&resource.key) {
            drop(state);
            if let Err(error) = self.finish_resource_deletion_locked(&resource.key).await {
                return rejected("storage", &error);
            }
            return rejected(
                "resource_deleted",
                "the resource was deleted while registration was creating its backend",
            );
        }
        if state.resources.len() >= MAX_ACCOUNT_RESOURCES {
            let cleanup = !storage_existed;
            drop(state);
            if cleanup {
                self.cleanup_uncommitted_resource_backend(path).await;
            }
            return rejected("resource_limit", "resource registration limit reached");
        }
        let previous_resource_len = state.resources.len();
        let owner_id = resource_entity_id(&resource.key);
        let revision_mask = AccountStateSyncChangeMask {
            resources: true,
            resource_owners: true,
            ..Default::default()
        };
        let mut revision_rollback = AccountRevisionRollback::snapshot(&state, revision_mask);
        state.resources.push(resource.clone());
        let local_public_key = state.local_public_key.clone();
        state
            .resource_owners
            .insert(owner_id.clone(), local_public_key);
        let event_rollback =
            push_event_with_rollback(&mut state, app_id, Event::ResourceChanged(resource.clone()));
        if let Err(error) =
            prepare_account_state_revision_scoped(&mut state, &mut revision_rollback, revision_mask)
                .and_then(|_| self.persist(&state))
        {
            state.resources.truncate(previous_resource_len);
            state.resource_owners.remove(&owner_id);
            restore_app_event_push(&mut state, event_rollback);
            revision_rollback.restore(&mut state);
            let cleanup = !storage_existed;
            drop(state);
            if cleanup {
                self.cleanup_uncommitted_resource_backend(path).await;
            }
            return rejected("storage", &error);
        }
        drop(revision_rollback);
        drop(event_rollback);
        drop(state);
        self.broadcast_current_account_state().await;
        Response::Resource(resource)
    }

    async fn cleanup_uncommitted_resource_backend(&self, path: PathBuf) {
        if let Err(error) = self.backends.close(path.clone()).await {
            tracing::warn!(%error, path = %path.display(), "failed to close uncommitted resource backend");
        }
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "failed to remove uncommitted resource backend")
            }
        }
    }

    fn resource_path(&self, key: &ResourceKey) -> PathBuf {
        self.service_path().join("resources").join(storage_id(key))
    }

    async fn finish_resource_deletion(&self, key: &ResourceKey) -> Result<(), String> {
        let storage = storage_id(key);
        let _lifecycle_guard = self.resource_lifecycle_lock(&storage).lock_owned().await;
        self.finish_resource_deletion_locked(key).await
    }

    async fn finish_resource_deletion_locked(&self, key: &ResourceKey) -> Result<(), String> {
        // Keep the state lock across physical deletion. Resource deletion is rare, and this
        // prevents account/group replication from resurrecting the same key between the
        // pending-state check and removal of its backend directory.
        let mut state = self.state.lock().await;
        if !state.pending_resource_deletions.contains(key)
            || state.resources.iter().any(|resource| resource.key == *key)
        {
            return Ok(());
        }

        let path = self.resource_path(key);
        self.backends.close(path.clone()).await?;
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "delete resource storage {}: {error}",
                    path.display()
                ));
            }
        }

        let storage = storage_id(key);
        let pending_index = state
            .pending_resource_deletions
            .iter()
            .position(|pending| pending == key)
            .ok_or_else(|| "resource deletion marker disappeared".to_string())?;
        let removed_pending = state.pending_resource_deletions.remove(pending_index);
        let previous_mutation_sequence = state.resource_mutation_sequences.remove(&storage);
        if let Err(error) = self.persist(&state) {
            state
                .pending_resource_deletions
                .insert(pending_index, removed_pending);
            if let Some(sequence) = previous_mutation_sequence {
                state.resource_mutation_sequences.insert(storage, sequence);
            }
            return Err(error);
        }
        drop(state);
        self.core_mutation_indexes.lock().await.remove(&storage);
        self.kv_read_indexes.lock().await.remove(&storage);
        Ok(())
    }

    async fn cleanup_pending_resource_deletions(&self) {
        // Process the startup queue in place instead of cloning every ResourceKey.
        // Successful deletion removes the current slot, while a failed/no-op entry
        // remains and advances the cursor. Cap the scan at the initial queue length
        // so deletions appended concurrently are left for their normal caller.
        let mut remaining = self.state.lock().await.pending_resource_deletions.len();
        let mut index = 0_usize;
        while remaining != 0 {
            let key = {
                let state = self.state.lock().await;
                state.pending_resource_deletions.get(index).cloned()
            };
            let Some(key) = key else {
                break;
            };
            if let Err(error) = self.finish_resource_deletion(&key).await {
                tracing::warn!(%error, app_id = %key.app_id, resource_id = %key.resource_id, "resource deletion remains queued");
            }
            let key_still_at_index = self
                .state
                .lock()
                .await
                .pending_resource_deletions
                .get(index)
                == Some(&key);
            if key_still_at_index {
                index += 1;
            }
            remaining -= 1;
        }
    }

    async fn recover_file_mutation_intents(&self) -> Result<(), String> {
        let intent_paths = list_file_mutation_intent_paths(&self.base_path)?;
        // A stale bootstrap intent must not immediately delete its whole backend:
        // another intent for a different path may still validly resurrect the same
        // resource. Defer orphan cleanup until every intent has been reconciled.
        let mut orphan_cleanup_candidates = BTreeMap::<String, ResourceKey>::new();
        for path in intent_paths {
            let (handle, intent) = load_file_mutation_intent(path, self.state_key.as_ref())?;
            let storage = storage_id(&intent.resource.key);
            let _lifecycle_guard = self.resource_lifecycle_lock(&storage).lock_owned().await;
            let _file_guard = self
                .file_mutation_lock(&storage, &intent.path)
                .lock_owned()
                .await;

            let (disposition, cleanup_orphan_backend) = {
                let state = self.state.lock().await;
                let resource_present = state
                    .resources
                    .iter()
                    .any(|resource| resource.key == intent.resource.key);
                let disposition = if state
                    .pending_resource_deletions
                    .contains(&intent.resource.key)
                {
                    0u8
                } else if let Some(existing) = state
                    .resources
                    .iter()
                    .find(|resource| resource.key == intent.resource.key)
                {
                    if existing == &intent.resource
                        && state
                            .file_revisions
                            .get(&storage)
                            .and_then(|revisions| revisions.get(&intent.path))
                            .is_none_or(|current| mutation_is_newer(&intent.mutation_id, current))
                    {
                        1
                    } else {
                        0
                    }
                } else if intent.resource_was_present
                    || !file_mutation_bootstrap_guard_matches(&state, &intent)
                {
                    0
                } else if state.resources.len() >= MAX_ACCOUNT_RESOURCES {
                    return Err("cannot recover file mutation: resource limit reached".into());
                } else {
                    1
                };
                (
                    disposition,
                    disposition == 0 && !resource_present && !intent.resource_was_present,
                )
            };
            if disposition == 0 {
                if let Err(error) = clear_file_mutation_intent(&handle) {
                    tracing::warn!(%error, path = %intent.path, "failed to clear stale file-mutation intent");
                }
                if cleanup_orphan_backend {
                    orphan_cleanup_candidates
                        .entry(storage.clone())
                        .or_insert_with(|| intent.resource.key.clone());
                }
                continue;
            }

            self.backends
                .create(
                    self.resource_path(&intent.resource.key),
                    intent.resource.kind,
                )
                .await
                .map_err(|error| format!("open storage while recovering file mutation: {error}"))?;
            let actual = match self
                .backends
                .file(
                    self.resource_path(&intent.resource.key),
                    FileOperation::Get(intent.path.clone()),
                )
                .await
                .map_err(|error| {
                    format!("inspect storage while recovering file mutation: {error}")
                })? {
                FileResult::Value(value) => value,
                FileResult::Applied => {
                    return Err("file read unexpectedly reported a mutation during recovery".into());
                }
            };
            let content_matches = match (&intent.operation, actual.as_ref()) {
                (
                    FileMutationIntentOperation::Put {
                        content_sha256,
                        size,
                    },
                    Some(bytes),
                ) => {
                    bytes.len() as u64 == *size
                        && hex::encode(Sha256::digest(bytes)) == *content_sha256
                }
                (FileMutationIntentOperation::Delete, None) => true,
                _ => false,
            };
            if !content_matches {
                if let Err(error) = clear_file_mutation_intent(&handle) {
                    tracing::warn!(%error, path = %intent.path, "failed to clear unapplied file-mutation intent");
                }
                if !intent.resource_was_present {
                    orphan_cleanup_candidates
                        .entry(storage.clone())
                        .or_insert_with(|| intent.resource.key.clone());
                }
                continue;
            }

            let mut state = self.state.lock().await;
            if state
                .pending_resource_deletions
                .contains(&intent.resource.key)
            {
                drop(state);
                if let Err(error) = clear_file_mutation_intent(&handle) {
                    tracing::warn!(%error, path = %intent.path, "failed to clear deletion-conflicted file-mutation intent");
                }
                continue;
            }
            if let Some(current) = state
                .file_revisions
                .get(&storage)
                .and_then(|revisions| revisions.get(&intent.path))
                && !mutation_is_newer(&intent.mutation_id, current)
            {
                drop(state);
                if let Err(error) = clear_file_mutation_intent(&handle) {
                    tracing::warn!(%error, path = %intent.path, "failed to clear already-committed file-mutation intent");
                }
                continue;
            }
            if state.file_revisions.get(&storage).is_some_and(|revisions| {
                !revisions.contains_key(&intent.path) && revisions.len() >= MAX_RESOURCE_FILE_PATHS
            }) {
                return Err(
                    "cannot recover file mutation: resource file-path limit reached".into(),
                );
            }

            let mut account_revision_mask = AccountStateSyncChangeMask::default();
            if let Some(existing) = state
                .resources
                .iter()
                .find(|resource| resource.key == intent.resource.key)
            {
                if existing != &intent.resource {
                    return Err("cannot recover file mutation: resource metadata changed".into());
                }
            } else {
                if intent.resource_was_present || state.resources.len() >= MAX_ACCOUNT_RESOURCES {
                    return Err("cannot recover file mutation: resource no longer exists".into());
                }
                state.resources.push(intent.resource.clone());
                account_revision_mask.resources = true;
            }
            if let Some(owner) = &intent.owner_to_insert {
                let owner_id = resource_entity_id(&intent.resource.key);
                match state.resource_owners.get(&owner_id) {
                    Some(existing) if existing != owner => {
                        return Err("cannot recover file mutation: resource owner changed".into());
                    }
                    Some(_) => {}
                    None => {
                        state.resource_owners.insert(owner_id, owner.clone());
                        account_revision_mask.resource_owners = true;
                    }
                }
            }

            advance_resource_mutation_clock(&mut state, &storage, &intent.mutation_id);
            let tombstones = state.file_tombstones.entry(storage.clone()).or_default();
            match intent.operation {
                FileMutationIntentOperation::Put { .. } => {
                    tombstones.remove(&intent.path);
                }
                FileMutationIntentOperation::Delete => {
                    tombstones.insert(intent.path.clone());
                }
            }
            state
                .file_revisions
                .entry(storage.clone())
                .or_default()
                .insert(intent.path.clone(), intent.mutation_id.clone());
            if intent.emit_resource_event {
                broadcast_event(&mut state, Event::ResourceChanged(intent.resource.clone()));
            }
            if account_revision_mask.any() {
                let mut revision_rollback =
                    AccountRevisionRollback::snapshot(&state, account_revision_mask);
                prepare_account_state_revision_scoped(
                    &mut state,
                    &mut revision_rollback,
                    account_revision_mask,
                )?;
            }
            self.persist(&state)
                .and_then(|_| sync_service_state_directory(&self.base_path))
                .map_err(|error| format!("persist recovered file mutation: {error}"))?;
            drop(state);
            if let Err(error) = clear_file_mutation_intent(&handle) {
                tracing::warn!(%error, path = %intent.path, "recovered file mutation but failed to clear intent");
            }
        }
        for (_, key) in orphan_cleanup_candidates {
            let resource_present = self
                .state
                .lock()
                .await
                .resources
                .iter()
                .any(|resource| resource.key == key);
            if !resource_present {
                let storage = storage_id(&key);
                let _lifecycle_guard = self.resource_lifecycle_lock(&storage).lock_owned().await;
                let resource_present = self
                    .state
                    .lock()
                    .await
                    .resources
                    .iter()
                    .any(|resource| resource.key == key);
                if !resource_present {
                    self.cleanup_uncommitted_resource_backend(self.resource_path(&key))
                        .await;
                }
            }
        }
        Ok(())
    }

    async fn restore_device_invites(&self) {
        let now = unix_millis();
        let codes = {
            let mut state = self.state.lock().await;
            let previous_invites = state.device_invites.clone();
            let previous_requests = state.device_pairing_requests.clone();
            let previous_commits = state.pending_pairing_commits.clone();
            // Older registries stored only a hash. Such invites cannot be reannounced after a
            // restart, so remove them instead of presenting unusable capabilities as live.
            // Also reject malformed/hash-mismatched records and cap legacy registries created
            // before active invite admission was bounded.
            state.device_invites.retain(|invite| {
                invite.expires_at > now
                    && normalize_pairing_code(&invite.code).is_ok()
                    && invite.code_hash == hash_device_invite(&invite.code)
            });
            if state.device_invites.len() > MAX_ACTIVE_DEVICE_INVITES {
                state
                    .device_invites
                    .sort_by_key(|invite| std::cmp::Reverse(invite.expires_at));
                state.device_invites.truncate(MAX_ACTIVE_DEVICE_INVITES);
            }
            let active_hashes = state
                .device_invites
                .iter()
                .map(|invite| invite.code_hash.clone())
                .collect::<HashSet<_>>();
            state
                .pending_pairing_commits
                .retain(|_, code_hash| active_hashes.contains(code_hash));
            let reservations = state.pending_pairing_commits.clone();
            state.device_pairing_requests.retain(|request| {
                request.expires_at > now
                    && active_hashes.contains(&request.code_hash)
                    && valid_device_pairing_request(request)
                    && !pairing_code_reserved_for_other(
                        &reservations,
                        &request.id,
                        &request.code_hash,
                    )
            });
            if state.device_pairing_requests.len() > MAX_PENDING_DEVICE_PAIRING_REQUESTS {
                state
                    .device_pairing_requests
                    .sort_by_key(|request| std::cmp::Reverse(request.requested_at));
                state
                    .device_pairing_requests
                    .truncate(MAX_PENDING_DEVICE_PAIRING_REQUESTS);
            }
            drop(active_hashes);
            let changed = state.device_invites != previous_invites
                || state.device_pairing_requests != previous_requests
                || state.pending_pairing_commits != previous_commits;
            if changed && let Err(error) = self.persist(&state) {
                state.device_invites = previous_invites;
                state.device_pairing_requests = previous_requests;
                state.pending_pairing_commits = previous_commits;
                tracing::warn!(%error, "failed to persist device-pairing startup cleanup");
            }
            state
                .device_invites
                .iter()
                .filter(|invite| invite.expires_at > now && !invite.code.is_empty())
                .map(|invite| {
                    (
                        invite.code.clone(),
                        invite.code_hash.clone(),
                        invite.expires_at,
                    )
                })
                .collect::<Vec<_>>()
        };
        let Some(network) = &self.network else {
            return;
        };
        for (code, code_hash, expires_at) in codes {
            if let Err(error) = network.announce_pairing_code(&code).await {
                tracing::warn!(%error, "failed to reannounce active device invite");
                continue;
            }
            self.schedule_pairing_invite_expiry(code_hash, expires_at);
        }
    }

    fn schedule_pairing_invite_expiry(&self, code_hash: String, expires_at: u64) {
        let service = self.clone();
        tokio::spawn(async move {
            let delay_ms = expires_at.saturating_sub(unix_millis());
            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }

            let mut state = service.state.lock().await;
            let code = state
                .device_invites
                .iter()
                .find(|invite| invite.code_hash == code_hash)
                .map(|invite| invite.code.clone());
            let previous_invites = state.device_invites.clone();
            let previous_requests = state.device_pairing_requests.clone();
            let previous_commits = state.pending_pairing_commits.clone();
            state
                .device_invites
                .retain(|invite| invite.code_hash != code_hash);
            state
                .device_pairing_requests
                .retain(|request| request.code_hash != code_hash);
            state
                .pending_pairing_commits
                .retain(|_, pending_hash| pending_hash != &code_hash);
            let changed = state.device_invites != previous_invites
                || state.device_pairing_requests != previous_requests
                || state.pending_pairing_commits != previous_commits;
            if changed && let Err(error) = service.persist(&state) {
                state.device_invites = previous_invites;
                state.device_pairing_requests = previous_requests;
                state.pending_pairing_commits = previous_commits;
                tracing::warn!(%error, "failed to persist expired pairing-invite cleanup");
            }
            drop(state);

            if let (Some(network), Some(code)) = (&service.network, code)
                && let Err(error) = network.unannounce_pairing_code(&code).await
            {
                tracing::debug!(%error, "failed to stop expired pairing-code announcement");
            }
        });
    }

    async fn sync_core_resource_to_peer(
        &self,
        peer: [u8; 32],
        group_id: &str,
        resource: &ResourceRecord,
    ) -> Result<(), String> {
        let mut start = 0_u64;
        loop {
            let blocks = self
                .backends
                .blocks(self.resource_path(&resource.key), start, 10_000)
                .await?;
            if blocks.is_empty() {
                return Ok(());
            }
            let count = blocks.len() as u64;
            for (offset, block) in blocks.into_iter().enumerate() {
                let (mutation_id, payload) =
                    decode_core_entry_owned(&resource.key, start + offset as u64, block);
                let mutation = ResourceMutation::CoreBlock { block: payload };
                let _ = self
                    .send_resource_mutation_frame(
                        std::slice::from_ref(&peer),
                        group_id,
                        resource,
                        &mutation_id,
                        ResourceMutationRef::from(&mutation),
                    )
                    .await;
            }
            start = start
                .checked_add(count)
                .ok_or_else(|| "core history index overflow".to_string())?;
        }
    }

    async fn materialize_kv_resource(
        &self,
        resource: &ResourceRecord,
        key: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let storage = storage_id(&resource.key);
        let key_fingerprint = mutation_id_fingerprint(key);
        let (mut start, mut latest) = {
            let indexes = self.kv_read_indexes.lock().await;
            indexes
                .get(&storage)
                .filter(|index| index.key_fingerprint == key_fingerprint)
                .map(|index| (index.scanned_length, index.latest))
                .unwrap_or((0, None))
        };

        loop {
            let blocks = self
                .backends
                .blocks(self.resource_path(&resource.key), start, 10_000)
                .await?;
            if blocks.is_empty() {
                break;
            }
            let count = blocks.len() as u64;
            for (offset, block) in blocks.into_iter().enumerate() {
                let physical_index = start
                    .checked_add(offset as u64)
                    .ok_or_else(|| "key-value history index overflow".to_string())?;
                let (_, payload) = decode_core_entry_ref(&resource.key, physical_index, &block);
                let operation =
                    centeral_core::kv::KvOp::decode(payload).map_err(|error| error.to_string())?;
                if operation.key != key
                    || latest
                        .as_ref()
                        .is_some_and(|(revision, _)| *revision >= operation.revision)
                {
                    continue;
                }
                latest = Some((operation.revision, physical_index));
            }
            start = start
                .checked_add(count)
                .ok_or_else(|| "key-value history index overflow".to_string())?;
        }

        self.kv_read_indexes.lock().await.insert(
            storage.clone(),
            KvReadIndex {
                key_fingerprint,
                scanned_length: start,
                latest,
            },
        );

        let Some((expected_revision, physical_index)) = latest else {
            return Ok(None);
        };
        let mut blocks = self
            .backends
            .blocks(self.resource_path(&resource.key), physical_index, 1)
            .await?;
        let block = blocks
            .pop()
            .ok_or_else(|| format!("key-value block {physical_index} disappeared"))?;
        let (_, payload) = decode_core_entry_ref(&resource.key, physical_index, &block);
        let operation =
            centeral_core::kv::KvOp::decode(payload).map_err(|error| error.to_string())?;
        if operation.key != key || operation.revision != expected_revision {
            self.kv_read_indexes.lock().await.remove(&storage);
            return Err("key-value read index no longer matches storage history".into());
        }
        Ok(operation.value)
    }

    async fn legacy_log_candidates(
        &self,
        resource: &ResourceRecord,
        physical_length: u64,
        after: Option<&str>,
        max_entries: usize,
    ) -> Result<BTreeMap<String, u64>, String> {
        let mut candidates = BTreeMap::<String, u64>::new();
        if max_entries == 0 || physical_length == 0 {
            return Ok(candidates);
        }
        let path = self.resource_path(&resource.key);
        let mut physical_start = 0_u64;
        while physical_start < physical_length {
            let remaining = physical_length - physical_start;
            let request_limit = u32::try_from(remaining.min(10_000)).unwrap_or(10_000);
            let blocks = self
                .backends
                .blocks(path.clone(), physical_start, request_limit)
                .await?;
            if blocks.is_empty() {
                return Err(format!(
                    "core history ended at {physical_start} below indexed length {physical_length}"
                ));
            }
            let count = blocks.len() as u64;
            for (offset, block) in blocks.into_iter().enumerate() {
                let physical_index = physical_start
                    .checked_add(offset as u64)
                    .ok_or_else(|| "core history index overflow".to_string())?;
                let (mutation_id, _) = decode_core_entry_ref(&resource.key, physical_index, &block);
                if after.is_some_and(|lower| mutation_id.as_ref() <= lower) {
                    continue;
                }
                retain_legacy_log_candidate(
                    &mut candidates,
                    max_entries,
                    mutation_id,
                    physical_index,
                );
            }
            physical_start = physical_start
                .checked_add(count)
                .ok_or_else(|| "core history index overflow".to_string())?;
        }
        Ok(candidates)
    }

    async fn read_log_range(
        &self,
        resource: &ResourceRecord,
        start: u64,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>, String> {
        self.ensure_core_mutation_index(resource).await?;
        let storage = storage_id(&resource.key);
        let (physical_length, physical_ids_sorted) = {
            let indexes = self.core_mutation_indexes.lock().await;
            let index = indexes
                .get(&storage)
                .ok_or_else(|| "core mutation index disappeared".to_string())?;
            (index.physical_length, index.physical_ids_sorted)
        };
        if physical_ids_sorted {
            if start >= physical_length || limit == 0 {
                return Ok(Vec::new());
            }
            let remaining = physical_length - start;
            let snapshot_limit = limit
                .min(10_000)
                .min(u32::try_from(remaining).unwrap_or(u32::MAX));
            let blocks = self
                .backends
                .blocks(self.resource_path(&resource.key), start, snapshot_limit)
                .await?;
            return Self::decode_log_read_blocks(resource, start, blocks);
        }

        let take = usize::try_from(limit.min(10_000)).unwrap_or(10_000);
        if take == 0 || physical_length == 0 {
            return Ok(Vec::new());
        }

        // Legacy/out-of-order histories must preserve logical mutation-id ordering and
        // first-occurrence de-duplication. Keep at most one bounded logical window instead
        // of materializing an index for the entire history. Large offsets may require
        // additional passes, which is deliberately confined to legacy histories.
        const LEGACY_LOG_WINDOW: usize = 10_000;
        let mut remaining_skip = start;
        let mut after = None::<String>;
        let selected = loop {
            let desired = if remaining_skip >= LEGACY_LOG_WINDOW as u64 {
                LEGACY_LOG_WINDOW
            } else {
                usize::try_from(remaining_skip)
                    .unwrap_or(LEGACY_LOG_WINDOW)
                    .saturating_add(take)
            };
            let candidates = self
                .legacy_log_candidates(resource, physical_length, after.as_deref(), desired)
                .await?;
            if candidates.is_empty() {
                return Ok(Vec::new());
            }
            let candidate_count = candidates.len() as u64;
            if remaining_skip >= candidate_count {
                remaining_skip -= candidate_count;
                let exhausted = candidates.len() < desired;
                after = candidates.last_key_value().map(|(id, _)| id.clone());
                if exhausted {
                    return Ok(Vec::new());
                }
                continue;
            }
            let skip = usize::try_from(remaining_skip).unwrap_or(usize::MAX);
            break candidates
                .into_values()
                .skip(skip)
                .take(take)
                .collect::<Vec<_>>();
        };

        let mut result = Vec::with_capacity(selected.len());
        let mut bytes = 0usize;
        for index in selected {
            let mut blocks = self
                .backends
                .blocks(self.resource_path(&resource.key), index, 1)
                .await?;
            let Some(stored) = blocks.pop() else {
                return Err(format!("core block {index} disappeared during log read"));
            };
            let (_, block) = decode_core_entry_owned(&resource.key, index, stored);
            if block.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES {
                return Err("log block exceeds 3 MiB application IPC read limit".into());
            }
            if !result.is_empty()
                && bytes.saturating_add(block.len()) > MAX_LOCAL_BINARY_PAYLOAD_BYTES
            {
                break;
            }
            bytes = bytes.saturating_add(block.len());
            result.push(block);
        }
        Ok(result)
    }

    fn decode_log_read_blocks(
        resource: &ResourceRecord,
        physical_start: u64,
        blocks: Vec<Vec<u8>>,
    ) -> Result<Vec<Vec<u8>>, String> {
        let mut result = Vec::with_capacity(blocks.len());
        let mut bytes = 0usize;
        for (offset, stored) in blocks.into_iter().enumerate() {
            let index = physical_start
                .checked_add(offset as u64)
                .ok_or_else(|| "core history index overflow".to_string())?;
            let (_, block) = decode_core_entry_owned(&resource.key, index, stored);
            if block.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES {
                return Err("log block exceeds 3 MiB application IPC read limit".into());
            }
            if !result.is_empty()
                && bytes.saturating_add(block.len()) > MAX_LOCAL_BINARY_PAYLOAD_BYTES
            {
                break;
            }
            bytes = bytes.saturating_add(block.len());
            result.push(block);
        }
        Ok(result)
    }

    async fn append_local_core_mutation(
        &self,
        resource: &ResourceRecord,
        block: Vec<u8>,
    ) -> Result<String, String> {
        if block.len() > MAX_RESOURCE_MUTATION_BYTES {
            return Err("resource mutation exceeds maximum replicated size".into());
        }
        let storage = storage_id(&resource.key);
        let _lifecycle_guard = self.resource_lifecycle_lock(&storage).lock_owned().await;
        {
            let state = self.state.lock().await;
            if state.pending_resource_deletions.contains(&resource.key)
                || !state.resources.iter().any(|item| item.key == resource.key)
            {
                return Err("resource was deleted before the mutation could be applied".into());
            }
        }
        self.ensure_core_mutation_index(resource).await?;
        let mutation_id = self.reserve_mutation_id(&resource.key).await?;
        let stored = encode_core_entry(&mutation_id, &block)?;
        self.backends
            .append(self.resource_path(&resource.key), stored)
            .await?;
        {
            let state = self.state.lock().await;
            if state.pending_resource_deletions.contains(&resource.key)
                || !state.resources.iter().any(|item| item.key == resource.key)
            {
                return Err("resource was deleted while the mutation was being applied".into());
            }
        }
        self.remember_core_mutation(&resource.key, &mutation_id, true)
            .await;
        self.broadcast_resource_mutation(
            resource.clone(),
            mutation_id.clone(),
            ResourceMutation::CoreBlock { block },
        )
        .await;
        Ok(mutation_id)
    }

    async fn owned_resource(
        &self,
        app_id: &str,
        resource_id: &str,
        kinds: &[ResourceKind],
    ) -> Result<ResourceRecord, Box<Response>> {
        let state = self.state.lock().await;
        let resource = state
            .resources
            .iter()
            .find(|item| item.key.app_id == app_id && item.key.resource_id == resource_id)
            .cloned()
            .ok_or_else(|| {
                Box::new(rejected(
                    "not_found",
                    "application resource is not registered or shared",
                ))
            })?;
        if !kinds.contains(&resource.kind) {
            return Err(Box::new(rejected(
                "resource_kind",
                "operation is invalid for this resource kind",
            )));
        }
        let entity_id = resource_entity_id(&resource.key);
        let owner = state.resource_owners.get(&entity_id);
        let shared_access = state.groups.iter().any(|group| {
            group.resources.contains(&resource.key)
                && group
                    .members
                    .iter()
                    .any(|member| member.public_key == state.local_public_key)
        });
        let locally_owned = owner
            .map(|owner| owner == &state.local_public_key)
            .unwrap_or_else(|| {
                // Legacy local resources predate explicit ownership metadata. If
                // they are not currently shared, preserve local ownership.
                !state
                    .groups
                    .iter()
                    .any(|group| group.resources.contains(&resource.key))
            });
        if !locally_owned && !shared_access {
            return Err(Box::new(rejected(
                "permission_denied",
                "resource is not owned by or currently shared with this account",
            )));
        }
        Ok(resource)
    }

    async fn ensure_resource_write(&self, resource: &ResourceRecord) -> Result<(), Box<Response>> {
        let state = self.state.lock().await;
        if state.pending_resource_deletions.contains(&resource.key)
            || !state.resources.iter().any(|item| item.key == resource.key)
        {
            return Err(Box::new(rejected(
                "not_found",
                "application resource is no longer registered",
            )));
        }
        let entity_id = resource_entity_id(&resource.key);
        let owner = state.resource_owners.get(&entity_id);
        let locally_owned = owner
            .map(|owner| owner == &state.local_public_key)
            .unwrap_or(false);
        let mut shared = false;
        let mut writable = false;
        for group in &state.groups {
            if !group.resources.contains(&resource.key) {
                continue;
            }
            shared = true;
            if group.members.iter().any(|member| {
                member.public_key == state.local_public_key && member.role.can_write()
            }) {
                writable = true;
                break;
            }
        }
        if locally_owned && !shared {
            return Ok(());
        }
        if writable {
            return Ok(());
        }
        if owner.is_none() && !shared {
            // Backward compatibility for a local resource created before ownership
            // metadata was introduced.
            return Ok(());
        }
        Err(Box::new(rejected(
            "permission_denied",
            "the local account does not have write access to this resource",
        )))
    }

    async fn file_operation(
        &self,
        app_id: &str,
        resource_id: String,
        operation: FileOperation,
    ) -> Response {
        match &operation {
            FileOperation::Put(path, bytes) => {
                if path.len() > MAX_RESOURCE_PATH_BYTES {
                    return rejected("path", "resource path exceeds 4096 bytes");
                }
                if bytes.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES {
                    return rejected(
                        "payload_too_large",
                        "file payload exceeds 3 MiB application IPC limit",
                    );
                }
            }
            FileOperation::Get(path)
            | FileOperation::Delete(path)
            | FileOperation::GetRange(path, _, _) => {
                if path.len() > MAX_RESOURCE_PATH_BYTES {
                    return rejected("path", "resource path exceeds 4096 bytes");
                }
            }
        }
        if let FileOperation::GetRange(_, offset, length) = &operation
            && (*length > centeral_sdk::protocol::MAX_FILE_GET_RANGE_BYTES
                || offset.checked_add(u64::from(*length)).is_none())
        {
            return rejected(
                "range",
                "file ranges must fit u64 and contain at most 32768 bytes",
            );
        }
        let direct_read = matches!(
            &operation,
            FileOperation::Get(_) | FileOperation::GetRange(_, _, _)
        );
        let resource = match self
            .owned_resource(
                app_id,
                &resource_id,
                &[ResourceKind::Hyperdrive, ResourceKind::BlobStore],
            )
            .await
        {
            Ok(resource) => resource,
            Err(response) => return *response,
        };
        let drive_path = self.resource_path(&resource.key);
        let resource_storage_id = storage_id(&resource.key);
        let _lifecycle_guard = self
            .resource_lifecycle_lock(&resource_storage_id)
            .lock_owned()
            .await;
        let mutation = match &operation {
            FileOperation::Put(path, bytes) => Some(LocalFileMutation::Put {
                path: path.clone(),
                bytes: bytes.clone(),
            }),
            FileOperation::Delete(path) => Some(LocalFileMutation::Delete { path: path.clone() }),
            FileOperation::Get(_) | FileOperation::GetRange(_, _, _) => None,
        };
        let _file_mutation_guard = if let Some(mutation) = mutation.as_ref() {
            Some(
                self.file_mutation_lock(&resource_storage_id, mutation.path())
                    .lock_owned()
                    .await,
            )
        } else {
            None
        };
        if mutation.is_some()
            && let Err(response) = self.ensure_resource_write(&resource).await
        {
            return *response;
        }
        if let Some(mutation) = mutation.as_ref() {
            let path = mutation.path();
            if let Err(error) = self
                .reconcile_committed_file_mutation_intent(&resource, path)
                .await
            {
                return rejected("storage", &error);
            }
            let state = self.state.lock().await;
            let storage = storage_id(&resource.key);
            if state.file_revisions.get(&storage).is_some_and(|revisions| {
                !revisions.contains_key(path) && revisions.len() >= MAX_RESOURCE_FILE_PATHS
            }) {
                return rejected("file_limit", "resource file-path limit reached");
            }
        }
        // Persist a compact intent before changing Hyperdrive. The intent contains
        // only the target state (resource/path/revision plus a content digest), never
        // the file payload. If the process dies after the storage write but before the
        // registry commit, startup can inspect Hyperdrive and finish the metadata side
        // of the transaction without retaining or rereading the previous file here.
        let mut intent_handle = None;
        let mutation_id = if let Some(mutation) = &mutation {
            let (id, previous_sequence) = {
                let mut state = self.state.lock().await;
                let previous = state
                    .resource_mutation_sequences
                    .get(&resource_storage_id)
                    .copied();
                let id = match allocate_resource_mutation_id(&mut state, &resource.key) {
                    Ok(id) => id,
                    Err(error) => return rejected("state_exhausted", &error),
                };
                (id, previous)
            };
            let (path, intent_operation) = match mutation {
                LocalFileMutation::Put { path, bytes } => (
                    path.clone(),
                    FileMutationIntentOperation::Put {
                        content_sha256: hex::encode(Sha256::digest(bytes.as_slice())),
                        size: bytes.len() as u64,
                    },
                ),
                LocalFileMutation::Delete { path } => {
                    (path.clone(), FileMutationIntentOperation::Delete)
                }
            };
            let intent = FileMutationIntent {
                resource: resource.clone(),
                path,
                mutation_id: id.clone(),
                operation: intent_operation,
                owner_to_insert: None,
                resource_was_present: true,
                bootstrap_guard: None,
                emit_resource_event: false,
            };
            match self.write_file_mutation_intent(&intent).await {
                Ok(handle) => intent_handle = Some(handle),
                Err(error) => {
                    let mut state = self.state.lock().await;
                    match previous_sequence {
                        Some(sequence) => {
                            state
                                .resource_mutation_sequences
                                .insert(resource_storage_id.clone(), sequence);
                        }
                        None => {
                            state
                                .resource_mutation_sequences
                                .remove(&resource_storage_id);
                        }
                    }
                    return rejected("storage", &error);
                }
            }
            Some(id)
        } else {
            None
        };
        match self.backends.file(drive_path.clone(), operation).await {
            Ok(FileResult::Applied) => {
                if let (Some(mutation), Some(mutation_id)) = (mutation, mutation_id) {
                    let mutation_path = mutation.path().to_string();
                    let persisted = {
                        let mut state = self.state.lock().await;
                        if state.pending_resource_deletions.contains(&resource.key)
                            || !state.resources.iter().any(|item| item.key == resource.key)
                        {
                            drop(state);
                            if let Some(handle) = intent_handle.as_ref()
                                && let Err(error) = clear_file_mutation_intent(handle)
                            {
                                tracing::warn!(%error, path = %mutation_path, "failed to clear file intent after concurrent resource deletion");
                            }
                            return rejected(
                                "not_found",
                                "application resource was deleted while the mutation was being applied",
                            );
                        }
                        if state
                            .file_revisions
                            .get(&resource_storage_id)
                            .is_some_and(|revisions| {
                                !revisions.contains_key(&mutation_path)
                                    && revisions.len() >= MAX_RESOURCE_FILE_PATHS
                            })
                        {
                            tracing::error!(
                                app_id,
                                resource_id,
                                path = %mutation_path,
                                "resource file-path limit changed while lifecycle lock was held; leaving durable intent for recovery"
                            );
                            return rejected("file_limit", "resource file-path limit reached");
                        }
                        let tombstones = state
                            .file_tombstones
                            .entry(resource_storage_id.clone())
                            .or_default();
                        match &mutation {
                            LocalFileMutation::Put { path, .. } => {
                                tombstones.remove(path);
                            }
                            LocalFileMutation::Delete { path } => {
                                tombstones.insert(path.clone());
                            }
                        }
                        state
                            .file_revisions
                            .entry(resource_storage_id.clone())
                            .or_default()
                            .insert(mutation_path.clone(), mutation_id.clone());
                        match self
                            .persist(&state)
                            .and_then(|_| sync_service_state_directory(&self.base_path))
                        {
                            Ok(()) => true,
                            Err(error) => {
                                // The intent was fsynced before Hyperdrive changed, so the
                                // mutation remains crash-recoverable even though the large
                                // registry rewrite failed. Keep the in-memory metadata and
                                // the intent instead of rereading/rewriting the old file.
                                tracing::error!(
                                    %error,
                                    %mutation_id,
                                    path = %mutation_path,
                                    "registry persistence failed after durable file mutation; keeping intent for startup recovery"
                                );
                                false
                            }
                        }
                    };
                    if persisted
                        && let Some(handle) = intent_handle.as_ref()
                        && let Err(error) = clear_file_mutation_intent(handle)
                    {
                        tracing::warn!(
                            %error,
                            %mutation_id,
                            path = %mutation_path,
                            "file mutation committed but intent cleanup failed"
                        );
                    }
                    self.broadcast_resource_mutation_ref(
                        &resource,
                        &mutation_id,
                        mutation.as_resource_ref(),
                    )
                    .await;
                }
                Response::Applied
            }
            Ok(FileResult::Value(value)) => {
                if value
                    .as_ref()
                    .is_some_and(|bytes| bytes.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES)
                {
                    rejected(
                        "payload_too_large",
                        "file exceeds 3 MiB application IPC read limit",
                    )
                } else {
                    Response::Value(value)
                }
            }
            Err(error) if direct_read && error.contains("resource limit exceeded") => rejected(
                "payload_too_large",
                "file exceeds 3 MiB application IPC read limit",
            ),
            Err(error) => {
                if let Some(handle) = intent_handle.as_ref()
                    && let Err(clear_error) = clear_file_mutation_intent(handle)
                {
                    tracing::warn!(%clear_error, %error, "storage mutation failed and intent cleanup also failed");
                }
                rejected("storage", &error)
            }
        }
    }

    async fn file_list(&self, app_id: &str, resource_id: String, prefix: String) -> Response {
        if prefix.len() > MAX_RESOURCE_PATH_BYTES {
            return rejected("path", "resource prefix exceeds 4096 bytes");
        }
        let resource = match self
            .owned_resource(
                app_id,
                &resource_id,
                &[ResourceKind::Hyperdrive, ResourceKind::BlobStore],
            )
            .await
        {
            Ok(resource) => resource,
            Err(response) => return *response,
        };
        match self
            .backends
            .files(self.resource_path(&resource.key), prefix, 1_024)
            .await
        {
            Ok(files) => Response::Files(files),
            Err(error) => rejected("storage", &error),
        }
    }

    async fn create_group(&self, app_id: &str, name: String) -> Response {
        if name.trim().is_empty() || name.trim().len() > MAX_DISPLAY_NAME_BYTES {
            return rejected("group_name", "group name must be 1-256 bytes");
        }
        let mut state = self.state.lock().await;
        if state.groups.len() >= MAX_ACCOUNT_GROUPS {
            return rejected("group_limit", "group limit reached");
        }
        let previous_group_len = state.groups.len();
        let group = GroupRecord {
            id: hex::encode(rand::random::<[u8; 32]>()),
            name: name.trim().to_string(),
            members: vec![GroupMember {
                public_key: state.local_public_key.clone(),
                role: GroupRole::Admin,
            }],
            resources: Vec::new(),
            created_at: unix_millis(),
        };
        let revision_rollback = GroupRevisionMetadata::snapshot(&state, &group.id);
        state.groups.push(group.clone());
        if let Err(error) = Self::touch_group_revision(&mut state, &group.id) {
            state.groups.truncate(previous_group_len);
            revision_rollback.restore(&mut state, &group.id);
            return rejected("state_exhausted", &error);
        }
        let event_rollback =
            push_event_with_rollback(&mut state, app_id, Event::GroupChanged(group.clone()));
        match self.persist(&state) {
            Ok(()) => Response::Group(group),
            Err(error) => {
                state.groups.truncate(previous_group_len);
                revision_rollback.restore(&mut state, &group.id);
                restore_app_event_push(&mut state, event_rollback);
                rejected("storage", &error)
            }
        }
    }

    fn ensure_group_admin(state: &ServiceState, group_id: &str) -> Result<usize, Box<Response>> {
        let index = state
            .groups
            .iter()
            .position(|group| group.id == group_id)
            .ok_or_else(|| Box::new(rejected("not_found", "group does not exist")))?;
        let is_admin = state.groups[index].members.iter().any(|member| {
            member.public_key == state.local_public_key && member.role == GroupRole::Admin
        });
        if !is_admin {
            return Err(Box::new(rejected(
                "permission_denied",
                "the local account is not a group admin",
            )));
        }
        Ok(index)
    }

    fn validate_target(state: &ServiceState, target: &Target) -> Result<(), Box<Response>> {
        match target {
            Target::Account { public_key } => {
                if state.people.iter().any(|account| {
                    account.public_key == *public_key
                        && account.status == ConnectionStatus::Connected
                }) {
                    Ok(())
                } else {
                    Err(Box::new(rejected(
                        "not_connected",
                        "account is not connected",
                    )))
                }
            }
            Target::Group { group_id } => {
                if state.groups.iter().any(|group| group.id == *group_id) {
                    Ok(())
                } else {
                    Err(Box::new(rejected("not_found", "group does not exist")))
                }
            }
            Target::Device { device_id } => {
                if state
                    .devices
                    .iter()
                    .any(|device| device.id == *device_id && !device.revoked)
                {
                    Ok(())
                } else {
                    Err(Box::new(rejected(
                        "not_found",
                        "device does not exist or has been revoked",
                    )))
                }
            }
        }
    }

    fn same_session_identity(existing: &SessionRecord, incoming: &SessionRecord) -> bool {
        existing.id == incoming.id
            && existing.owner_app == incoming.owner_app
            && existing.target == incoming.target
            && existing.protocol == incoming.protocol
            && existing.transport == incoming.transport
            && existing.metadata == incoming.metadata
            && existing.created_at == incoming.created_at
    }

    fn same_live_session_request(existing: &SessionRecord, incoming: &SessionRecord) -> bool {
        matches!(
            existing.status,
            SessionStatus::Requested | SessionStatus::Open
        ) && incoming.status == SessionStatus::Requested
            && Self::same_session_identity(existing, incoming)
    }

    fn valid_session_transition(current: SessionStatus, next: SessionStatus) -> bool {
        current == next
            || matches!(
                (current, next),
                (SessionStatus::Requested, SessionStatus::Open)
                    | (SessionStatus::Requested, SessionStatus::Rejected)
                    | (SessionStatus::Requested, SessionStatus::Closed)
                    | (SessionStatus::Open, SessionStatus::Closed)
            )
    }

    fn aggregate_route_status(routes: &[SessionRoute]) -> SessionStatus {
        if routes
            .iter()
            .any(|route| route.status == SessionStatus::Open)
        {
            SessionStatus::Open
        } else if routes
            .iter()
            .any(|route| route.status == SessionStatus::Requested)
        {
            SessionStatus::Requested
        } else if routes
            .iter()
            .any(|route| route.status == SessionStatus::Rejected)
        {
            SessionStatus::Rejected
        } else {
            SessionStatus::Closed
        }
    }

    #[expect(
        clippy::result_large_err,
        reason = "Response is the protocol-native rejection value; boxing it would add allocation and complicate request dispatch"
    )]
    fn update_session(
        state: &mut ServiceState,
        app_id: &str,
        session_id: &str,
        status: SessionStatus,
    ) -> Result<(bool, Option<AppEventPushRollback>), Response> {
        let Some(index) = state
            .sessions
            .iter()
            .position(|session| session.id == session_id && session.owner_app == app_id)
        else {
            return Err(rejected(
                "not_found",
                "session does not exist for this application",
            ));
        };
        let current = state.sessions[index].status;
        if !Self::valid_session_transition(current, status) {
            return Err(rejected(
                "session_state",
                "invalid session state transition",
            ));
        }
        if current == status {
            return Ok((false, None));
        }
        state.sessions[index].status = status;
        if let Some(routes) = state.session_routes.get_mut(session_id) {
            for route in routes {
                let locally_controls_route =
                    !route.initiated_by_local || status == SessionStatus::Closed;
                if locally_controls_route && Self::valid_session_transition(route.status, status) {
                    route.status = status;
                }
            }
        }
        let session = state.sessions[index].clone();
        let event_rollback =
            push_event_with_rollback(state, app_id, Event::SessionChanged(session));
        Ok((true, Some(event_rollback)))
    }

    async fn record_session_status(
        &self,
        app_id: &str,
        session_id: &str,
        status: SessionStatus,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let Some(current) = state
            .sessions
            .iter()
            .find(|session| session.id == session_id && session.owner_app == app_id)
            .map(|session| session.status)
        else {
            return Ok(());
        };
        if !Self::valid_session_transition(current, status) || current == status {
            return Ok(());
        }
        let Some(rollback) = snapshot_existing_session_state(&state, app_id, session_id) else {
            return Ok(());
        };
        let Ok((true, event_rollback)) =
            Self::update_session(&mut state, app_id, session_id, status)
        else {
            return Ok(());
        };
        if let Err(error) = self.persist(&state) {
            restore_existing_session_state(&mut state, rollback);
            if let Some(event_rollback) = event_rollback {
                restore_app_event_push(&mut state, event_rollback);
            }
            return Err(error);
        }
        drop(state);
        if matches!(status, SessionStatus::Closed | SessionStatus::Rejected) {
            self.tunnel_inputs.lock().await.remove(session_id);
            self.tunnel_status.lock().await.remove(session_id);
        }
        Ok(())
    }

    async fn change_session(
        &self,
        app_id: &str,
        session_id: &str,
        status: SessionStatus,
    ) -> Response {
        let mut state = self.state.lock().await;
        let Some(current) = state
            .sessions
            .iter()
            .find(|session| session.id == session_id && session.owner_app == app_id)
            .map(|session| session.status)
        else {
            return rejected("not_found", "session does not exist for this application");
        };
        if !Self::valid_session_transition(current, status) {
            return rejected("session_state", "invalid session state transition");
        }
        if current != status {
            let Some(rollback) = snapshot_existing_session_state(&state, app_id, session_id) else {
                return rejected("not_found", "session does not exist for this application");
            };
            let Ok((true, event_rollback)) =
                Self::update_session(&mut state, app_id, session_id, status)
            else {
                return rejected(
                    "session_state",
                    "session state changed while applying transition",
                );
            };
            if let Err(error) = self.persist(&state) {
                restore_existing_session_state(&mut state, rollback);
                if let Some(event_rollback) = event_rollback {
                    restore_app_event_push(&mut state, event_rollback);
                }
                return rejected("storage", &error);
            }
        }
        drop(state);
        let peers = self.resolve_session_peers(session_id).await;
        if let Err(error) = self
            .send_transport_frame(
                peers,
                PeerFrame::SessionState {
                    app_id: app_id.into(),
                    session_id: session_id.into(),
                    status,
                },
            )
            .await
        {
            tracing::debug!(%error, %session_id, "durable session state queued for reconnect replay");
        }
        if matches!(status, SessionStatus::Closed | SessionStatus::Rejected) {
            self.tunnel_inputs.lock().await.remove(session_id);
            self.tunnel_status.lock().await.remove(session_id);
        }
        Response::Applied
    }

    async fn send_session_payload(
        &self,
        app_id: &str,
        session_id: String,
        payload: Vec<u8>,
        datagram: bool,
    ) -> Response {
        let local_delivery = {
            let state = self.state.lock().await;
            let Some(session) = state
                .sessions
                .iter()
                .find(|session| session.id == session_id && session.owner_app == app_id)
            else {
                return rejected("not_found", "session does not exist");
            };
            let expected = if datagram {
                SessionTransport::Datagram
            } else {
                SessionTransport::ReliableStream
            };
            if session.status != SessionStatus::Open || session.transport != expected {
                return rejected("session_state", "session is not open for this transport");
            }
            Self::target_includes_local(&state, &session.target)
        };

        let chunk_size = if datagram {
            payload.len().max(1)
        } else {
            MAX_TUNNEL_STREAM_CHUNK
        };
        let chunk_count = payload.len().max(1).div_ceil(chunk_size);

        if local_delivery {
            let mut state = self.state.lock().await;
            for chunk_index in 0..chunk_count {
                let start = (chunk_index * chunk_size).min(payload.len());
                let end = (start + chunk_size).min(payload.len());
                let chunk = payload[start..end].to_vec();
                let event = if datagram {
                    Event::SessionDatagram {
                        session_id: session_id.clone(),
                        payload: chunk,
                    }
                } else {
                    Event::SessionData {
                        session_id: session_id.clone(),
                        payload: chunk,
                    }
                };
                push_event(&mut state, app_id, event);
            }
            drop(state);
            self.notify_app_event(app_id);
        }

        let peers = self.resolve_open_session_peers(&session_id).await;
        if peers.is_empty() {
            if local_delivery {
                return Response::Applied;
            }
            return rejected("network", "no accepted connected peer for session");
        }
        for chunk_index in 0..chunk_count {
            let start = (chunk_index * chunk_size).min(payload.len());
            let end = (start + chunk_size).min(payload.len());
            let (bytes, _serialization_permit) = match self
                .serialize_peer_value(
                    &SessionPayloadFrameRef {
                        frame: "session_payload",
                        app_id,
                        session_id: &session_id,
                        payload: &payload[start..end],
                        datagram,
                    },
                    "session payload exceeds the peer-frame limit",
                )
                .await
            {
                Ok(encoded) => encoded,
                Err(error) => return rejected("network", &error),
            };
            if let Err(error) = self.send_transport_bytes_to(&peers, bytes).await {
                return rejected("network", &error);
            }
        }
        Response::Applied
    }

    #[cfg(test)]
    async fn inject_connection_request(
        &self,
        public_key: &str,
        message: Option<String>,
    ) -> Result<String, String> {
        validate_public_key(public_key)?;
        let mut state = self.state.lock().await;
        let id = new_id();
        state.connection_requests.push(ConnectionRequestRecord {
            id: id.clone(),
            public_key: public_key.into(),
            incoming: true,
            message,
            created_at: unix_millis(),
        });
        self.persist(&state)?;
        Ok(id)
    }
}

impl Handler for CenteralService {
    async fn handle(&self, app_id: &str, request: Request) -> Response {
        match request {
            Request::Ping => Response::Pong,
            Request::GetIdentity => {
                let state = self.state.lock().await;
                Response::Identity {
                    public_key: state.local_public_key.clone(),
                    connection_policy: state.connection_policy,
                }
            }
            Request::RegisterApp(registration) => {
                let display_name = registration.display_name.trim();
                if display_name.is_empty()
                    || display_name.len() > MAX_DISPLAY_NAME_BYTES
                    || registration.protocols.len() > MAX_APP_PROTOCOLS
                    || registration
                        .protocols
                        .iter()
                        .any(|id| !validate_protocol(id))
                {
                    return rejected("app_registration", "invalid app name or protocol list");
                }
                let mut protocols = registration.protocols;
                protocols.sort();
                protocols.dedup();
                let mut state = self.state.lock().await;
                let app = AppRecord {
                    id: app_id.into(),
                    display_name: display_name.into(),
                    protocols,
                };
                if state.apps.iter().any(|existing| existing == &app) {
                    return Response::App(app);
                }
                if !state.apps.iter().any(|existing| existing.id == app_id)
                    && state.apps.len() >= MAX_ACCOUNT_APPS
                {
                    return rejected("app_limit", "application registration limit reached");
                }
                let existing_index = state.apps.iter().position(|item| item.id == app_id);
                let previous_app = existing_index.map(|index| state.apps[index].clone());
                let previous_app_len = state.apps.len();
                let revision_mask = AccountStateSyncChangeMask {
                    apps: true,
                    ..Default::default()
                };
                let mut previous_revisions =
                    AccountRevisionRollback::snapshot(&state, revision_mask);
                if let Some(index) = existing_index {
                    state.apps[index] = app.clone();
                } else {
                    state.apps.push(app.clone());
                }
                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut previous_revisions,
                    revision_mask,
                )
                .and_then(|_| self.persist(&state))
                {
                    if let (Some(index), Some(previous)) = (existing_index, previous_app) {
                        state.apps[index] = previous;
                    } else if existing_index.is_none() {
                        state.apps.truncate(previous_app_len);
                    }
                    previous_revisions.restore(&mut state);
                    return rejected("storage", &error);
                }
                drop(previous_revisions);
                drop(previous_app);
                drop(state);
                self.broadcast_current_account_state().await;
                Response::App(app)
            }
            Request::UnregisterApp => {
                let mut state = self.state.lock().await;
                let Some(app_index) = state.apps.iter().position(|app| app.id == app_id) else {
                    return rejected("not_found", "application registration does not exist");
                };
                let removed_resource_keys = state
                    .resources
                    .iter()
                    .filter(|resource| resource.key.app_id == app_id)
                    .map(|resource| resource.key.clone())
                    .collect::<Vec<_>>();
                if !pending_resource_deletions_within_limit(
                    &state.pending_resource_deletions,
                    &removed_resource_keys,
                ) {
                    return rejected(
                        "resource_deletion_limit",
                        "too many resource deletions are awaiting storage cleanup",
                    );
                }

                let mut group_rollbacks: Vec<GroupResourceRemovalRollback> = Vec::new();
                let mut changed_group_ids = Vec::new();
                for group_index in 0..state.groups.len() {
                    let removed_count = state.groups[group_index]
                        .resources
                        .iter()
                        .filter(|resource| resource.app_id == app_id)
                        .count();
                    if removed_count == 0 {
                        continue;
                    }
                    let group_id = state.groups[group_index].id.clone();
                    let revisions = GroupRevisionMetadata::snapshot(&state, &group_id);
                    let mut removed = Vec::with_capacity(removed_count);
                    for index in (0..state.groups[group_index].resources.len()).rev() {
                        if state.groups[group_index].resources[index].app_id != app_id {
                            continue;
                        }
                        let resource = state.groups[group_index].resources.remove(index);
                        removed.push((index, resource));
                    }
                    removed.reverse();
                    let rollback = GroupResourceRemovalRollback {
                        group_index,
                        resources: removed,
                        revisions,
                    };
                    if let Err(error) = Self::touch_group_revision(&mut state, &group_id) {
                        rollback.restore(&mut state);
                        for previous in group_rollbacks.into_iter().rev() {
                            previous.restore(&mut state);
                        }
                        return rejected("state_exhausted", &error);
                    }
                    changed_group_ids.push(group_id);
                    group_rollbacks.push(rollback);
                }

                let removes_resources = state
                    .resources
                    .iter()
                    .any(|resource| resource.key.app_id == app_id);
                let account_revision_mask = AccountStateSyncChangeMask {
                    apps: true,
                    resources: removes_resources,
                    resource_owners: removes_resources,
                    tunnels: state
                        .tunnels
                        .iter()
                        .any(|tunnel| tunnel.owner_app == app_id),
                    ..Default::default()
                };
                let mut account_revisions =
                    AccountRevisionRollback::snapshot(&state, account_revision_mask);
                let removed_app = state.apps.remove(app_index);
                let resource_count = state
                    .resources
                    .iter()
                    .filter(|resource| resource.key.app_id == app_id)
                    .count();
                let mut resource_rollbacks = Vec::with_capacity(resource_count);
                for index in (0..state.resources.len()).rev() {
                    if state.resources[index].key.app_id != app_id {
                        continue;
                    }
                    let resource = state.resources.remove(index);
                    let owner = state
                        .resource_owners
                        .remove(&resource_entity_id(&resource.key));
                    resource_rollbacks.push(RemovedAppResourceRollback {
                        index,
                        resource,
                        owner,
                    });
                }
                resource_rollbacks.reverse();

                let tunnel_count = state
                    .tunnels
                    .iter()
                    .filter(|tunnel| tunnel.owner_app == app_id)
                    .count();
                let mut tunnel_rollbacks = Vec::with_capacity(tunnel_count);
                for index in (0..state.tunnels.len()).rev() {
                    if state.tunnels[index].owner_app != app_id {
                        continue;
                    }
                    tunnel_rollbacks.push(RemovedTunnelRollback {
                        index,
                        tunnel: state.tunnels.remove(index),
                    });
                }
                tunnel_rollbacks.reverse();

                let mut side_effects = AccountStateSideEffectsRollback {
                    sessions: SessionMutationRollback::default(),
                    removed_resources: Vec::with_capacity(removed_resource_keys.len()),
                    pending_resource_deletions_len: state.pending_resource_deletions.len(),
                };
                let removed_sessions = Self::close_all_sessions_for_app(
                    &mut state,
                    app_id,
                    &mut side_effects.sessions,
                );
                let events = state.events.remove(app_id);
                let event_total_bytes = state.event_total_bytes;
                let event_bytes = state.event_bytes.remove(app_id);
                if let Some(bytes) = event_bytes {
                    state.event_total_bytes = state.event_total_bytes.saturating_sub(bytes);
                }
                for key in &removed_resource_keys {
                    let storage = storage_id(key);
                    side_effects
                        .removed_resources
                        .push(RemovedResourceStateRollback {
                            tombstones: state.file_tombstones.remove(&storage),
                            revisions: state.file_revisions.remove(&storage),
                            kv_sequence: state.kv_revision_sequences.remove(&storage),
                            storage,
                        });
                }
                extend_pending_resource_deletions(
                    &mut state.pending_resource_deletions,
                    &removed_resource_keys,
                );

                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut account_revisions,
                    account_revision_mask,
                )
                .and_then(|_| self.persist(&state))
                {
                    UnregisterAppRollback {
                        app_index,
                        app: removed_app,
                        resources: resource_rollbacks,
                        groups: group_rollbacks,
                        tunnels: tunnel_rollbacks,
                        events,
                        event_bytes,
                        event_total_bytes,
                        side_effects,
                        revisions: account_revisions,
                    }
                    .restore(&mut state);
                    return rejected("storage", &error);
                }

                // Do not retain rollback payloads across the async cleanup/broadcast phase.
                drop(removed_app);
                drop(resource_rollbacks);
                drop(group_rollbacks);
                drop(tunnel_rollbacks);
                drop(events);
                drop(side_effects);
                drop(account_revisions);
                drop(state);

                {
                    let mut forwards = self.local_forwards.lock().await;
                    forwards.retain(|_, task| {
                        if task.app_id == app_id {
                            task.abort.abort();
                            false
                        } else {
                            true
                        }
                    });
                }
                for group_id in changed_group_ids {
                    self.broadcast_group(&group_id).await;
                }
                self.teardown_closed_tunnel_sessions(removed_sessions).await;
                for key in removed_resource_keys {
                    if let Err(error) = self.finish_resource_deletion(&key).await {
                        tracing::warn!(%error, app_id = %key.app_id, resource_id = %key.resource_id, "resource deletion queued for retry");
                    }
                }
                self.broadcast_current_account_state().await;
                Response::Applied
            }
            Request::RegisterResource(registration) => {
                self.register_resource(app_id, registration).await
            }
            Request::ListResources => {
                let state = self.state.lock().await;
                match bounded_list_response(
                    state
                        .resources
                        .iter()
                        .filter(|resource| resource.key.app_id == app_id),
                    "resource list",
                ) {
                    Ok(resources) => Response::Resources(resources),
                    Err(response) => response,
                }
            }

            Request::GetConnectionPolicy => {
                Response::ConnectionPolicy(self.state.lock().await.connection_policy)
            }
            Request::SetConnectionPolicy { policy } => {
                let mut state = self.state.lock().await;
                if state.connection_policy == policy {
                    return Response::Applied;
                }
                let previous_policy = state.connection_policy;
                let revision_mask = AccountStateSyncChangeMask {
                    connection_policy: true,
                    ..Default::default()
                };
                let mut revision_rollback =
                    AccountRevisionRollback::snapshot(&state, revision_mask);
                state.connection_policy = policy;
                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut revision_rollback,
                    revision_mask,
                )
                .and_then(|_| self.persist(&state))
                {
                    state.connection_policy = previous_policy;
                    revision_rollback.restore(&mut state);
                    return rejected("storage", &error);
                }
                drop(revision_rollback);
                drop(state);
                self.broadcast_current_account_state().await;
                Response::Applied
            }
            Request::ListPeople => {
                let state = self.state.lock().await;
                match bounded_list_response(state.people.iter(), "people list") {
                    Ok(people) => Response::People(people),
                    Err(response) => response,
                }
            }
            Request::ListConnectionRequests => {
                let state = self.state.lock().await;
                match bounded_list_response(
                    state.connection_requests.iter(),
                    "connection request list",
                ) {
                    Ok(requests) => Response::ConnectionRequests(requests),
                    Err(response) => response,
                }
            }
            Request::Connect {
                public_key,
                message,
            } => {
                if message
                    .as_ref()
                    .is_some_and(|message| message.len() > MAX_CONNECTION_MESSAGE_BYTES)
                {
                    return rejected(
                        "connection_message",
                        "connection request message exceeds 4096 bytes",
                    );
                }
                if let Err(error) = validate_public_key(&public_key) {
                    return rejected("public_key", &error);
                }
                let peer = match decode_public_key(&public_key) {
                    Ok(peer) => peer,
                    Err(error) => return rejected("public_key", &error),
                };
                let mut request_message = message.clone();
                let mut state = self.state.lock().await;
                if public_key == state.local_public_key {
                    return rejected("public_key", "cannot connect the account to itself");
                }
                if state.people.iter().any(|person| {
                    person.public_key == public_key && person.status == ConnectionStatus::Connected
                }) {
                    return Response::Applied;
                }
                let incoming = state
                    .connection_requests
                    .iter()
                    .any(|item| item.public_key == public_key && item.incoming);
                let outgoing = state
                    .connection_requests
                    .iter()
                    .position(|item| item.public_key == public_key && !item.incoming);
                let mut removed_requests = None;
                let mut appended_request_len = None;
                let previous_people_len = state.people.len();
                let mut previous_person = None;
                let mut previous_decision = None;
                let mut event_rollback = None;
                let mut revision_rollback = None;
                let mut revision_mask = AccountStateSyncChangeMask::default();
                let mutually_accepted = if incoming {
                    if !person_capacity_available(&state.people, &public_key) {
                        return rejected("people_limit", "connected-account limit reached");
                    }
                    if !connection_decision_capacity_available(
                        &state.pending_connection_decisions,
                        &public_key,
                    ) {
                        return rejected(
                            "connection_decisions",
                            "pending connection-decision limit reached",
                        );
                    }
                    removed_requests = Some(snapshot_connection_requests_for(
                        &state.connection_requests,
                        &public_key,
                    ));
                    previous_person = snapshot_person(&state.people, &public_key);
                    previous_decision =
                        state.pending_connection_decisions.get(&public_key).copied();
                    revision_mask = AccountStateSyncChangeMask {
                        people: true,
                        connection_requests: true,
                        pending_connection_decisions: true,
                        ..Default::default()
                    };
                    revision_rollback =
                        Some(AccountRevisionRollback::snapshot(&state, revision_mask));
                    state
                        .connection_requests
                        .retain(|request| request.public_key != public_key);
                    let account =
                        upsert_person(&mut state.people, &public_key, ConnectionStatus::Connected);
                    event_rollback = Some(push_event_with_rollback(
                        &mut state,
                        app_id,
                        Event::ConnectionChanged(account),
                    ));
                    state
                        .pending_connection_decisions
                        .insert(public_key.clone(), true);
                    true
                } else if let Some(index) = outgoing {
                    request_message = state.connection_requests[index].message.clone();
                    false
                } else {
                    if state.connection_requests.len() >= MAX_PENDING_CONNECTION_REQUESTS {
                        return rejected(
                            "connection_requests",
                            "pending connection request limit reached",
                        );
                    }
                    appended_request_len = Some(state.connection_requests.len());
                    revision_mask = AccountStateSyncChangeMask {
                        connection_requests: true,
                        ..Default::default()
                    };
                    revision_rollback =
                        Some(AccountRevisionRollback::snapshot(&state, revision_mask));
                    state.connection_requests.push(ConnectionRequestRecord {
                        id: new_id(),
                        public_key: public_key.clone(),
                        incoming: false,
                        message: message.clone(),
                        created_at: unix_millis(),
                    });
                    false
                };
                let state_changed = removed_requests.is_some() || appended_request_len.is_some();
                if state_changed
                    && let Some(previous) = revision_rollback.as_mut()
                    && let Err(error) =
                        prepare_account_state_revision_scoped(&mut state, previous, revision_mask)
                            .and_then(|_| self.persist(&state))
                {
                    if let Some(removed_requests) = removed_requests {
                        restore_connection_requests(
                            &mut state.connection_requests,
                            removed_requests,
                        );
                    }
                    if let Some(previous_len) = appended_request_len {
                        state.connection_requests.truncate(previous_len);
                    }
                    if mutually_accepted {
                        restore_person(&mut state.people, previous_people_len, previous_person);
                        restore_pending_connection_decision(
                            &mut state.pending_connection_decisions,
                            &public_key,
                            previous_decision,
                        );
                    }
                    if let Some(revision_rollback) = revision_rollback {
                        revision_rollback.restore(&mut state);
                    }
                    if let Some(event_rollback) = event_rollback {
                        restore_app_event_push(&mut state, event_rollback);
                    }
                    return rejected("storage", &error);
                }
                drop(revision_rollback);
                drop(event_rollback);
                drop(removed_requests);
                drop(previous_person);
                drop(state);
                if state_changed {
                    self.broadcast_current_account_state().await;
                }
                if let Some(network) = &self.network {
                    if let Err(error) = network.connect_account(peer).await {
                        return rejected("network", &error);
                    }
                    if network.is_connected(&peer) {
                        self.handle_peer_connected(peer).await;
                    }
                }
                if mutually_accepted {
                    self.send_pending_connection_decision_to_account(&public_key)
                        .await;
                } else {
                    let _ = self
                        .send_single_account_frame(
                            peer,
                            PeerFrame::ConnectionRequest {
                                message: request_message,
                            },
                        )
                        .await;
                }
                Response::Applied
            }
            Request::RespondToConnection { request_id, accept } => {
                let mut state = self.state.lock().await;
                let Some(index) = state
                    .connection_requests
                    .iter()
                    .position(|item| item.id == request_id && item.incoming)
                else {
                    return rejected("not_found", "incoming connection request does not exist");
                };
                let request_public_key = state.connection_requests[index].public_key.clone();
                if accept && !person_capacity_available(&state.people, &request_public_key) {
                    return rejected("people_limit", "connected-account limit reached");
                }
                if !connection_decision_capacity_available(
                    &state.pending_connection_decisions,
                    &request_public_key,
                ) {
                    return rejected(
                        "connection_decisions",
                        "pending connection-decision limit reached",
                    );
                }
                let previous_people_len = state.people.len();
                let previous_person = accept
                    .then(|| snapshot_person(&state.people, &request_public_key))
                    .flatten();
                let previous_decision = state
                    .pending_connection_decisions
                    .get(&request_public_key)
                    .copied();
                let revision_mask = AccountStateSyncChangeMask {
                    people: accept,
                    connection_requests: true,
                    pending_connection_decisions: true,
                    ..Default::default()
                };
                let mut revision_rollback =
                    AccountRevisionRollback::snapshot(&state, revision_mask);
                let request = state.connection_requests.remove(index);
                let event_rollback = if accept {
                    let account = upsert_person(
                        &mut state.people,
                        &request.public_key,
                        ConnectionStatus::Connected,
                    );
                    Some(push_event_with_rollback(
                        &mut state,
                        app_id,
                        Event::ConnectionChanged(account),
                    ))
                } else {
                    None
                };
                state
                    .pending_connection_decisions
                    .insert(request.public_key.clone(), accept);
                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut revision_rollback,
                    revision_mask,
                )
                .and_then(|_| self.persist(&state))
                {
                    let restore_index = index.min(state.connection_requests.len());
                    state.connection_requests.insert(restore_index, request);
                    if accept {
                        restore_person(&mut state.people, previous_people_len, previous_person);
                    }
                    restore_pending_connection_decision(
                        &mut state.pending_connection_decisions,
                        &request_public_key,
                        previous_decision,
                    );
                    revision_rollback.restore(&mut state);
                    if let Some(event_rollback) = event_rollback {
                        restore_app_event_push(&mut state, event_rollback);
                    }
                    return rejected("storage", &error);
                }
                let peer = match decode_public_key(&request.public_key) {
                    Ok(peer) => peer,
                    Err(error) => {
                        return rejected(
                            "storage",
                            &format!("invalid persisted request key: {error}"),
                        );
                    }
                };
                drop(revision_rollback);
                drop(event_rollback);
                drop(previous_person);
                drop(state);
                self.broadcast_current_account_state().await;
                self.send_pending_connection_decision_to_account(&request.public_key)
                    .await;
                let pending = self
                    .state
                    .lock()
                    .await
                    .pending_connection_decisions
                    .contains_key(&request.public_key);
                if pending {
                    return Response::Applied;
                }
                if accept {
                    for transport in self.resolve_single_account_transports(peer) {
                        self.sync_peer(transport).await;
                    }
                }
                Response::Applied
            }
            Request::Disconnect { public_key } => {
                if let Err(error) = validate_public_key(&public_key) {
                    return rejected("public_key", &error);
                }
                let mut state = self.state.lock().await;
                if public_key == state.local_public_key {
                    return rejected("public_key", "cannot disconnect the account from itself");
                }
                if state.pending_disconnects.contains_key(&public_key) {
                    drop(state);
                    self.send_pending_disconnect_to_account(&public_key).await;
                    return Response::Applied;
                }
                if state.pending_disconnects.len() >= MAX_PENDING_CONNECTION_REQUESTS {
                    return rejected(
                        "disconnect_limit",
                        "pending account-disconnect limit reached",
                    );
                }
                let mut rollback = snapshot_account_disconnect(&state, &public_key, true);
                let closed = Self::remove_account_connection(
                    &mut state,
                    &public_key,
                    Some(&mut rollback.sessions),
                );
                state
                    .pending_disconnects
                    .insert(public_key.clone(), new_id());
                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut rollback.revisions,
                    rollback.revision_mask,
                )
                .and_then(|_| self.persist(&state))
                {
                    restore_account_disconnect(&mut state, &public_key, rollback);
                    return rejected("storage", &error);
                }
                drop(rollback);
                drop(state);
                self.notify_account_route_closures(&public_key, closed)
                    .await;
                self.broadcast_current_account_state().await;
                self.send_pending_disconnect_to_account(&public_key).await;
                Response::Applied
            }

            Request::ListDevices => {
                let state = self.state.lock().await;
                match bounded_list_response(state.devices.iter(), "device list") {
                    Ok(devices) => Response::Devices(devices),
                    Err(response) => response,
                }
            }
            Request::CreateDeviceInvite { expires_in_ms } => {
                if expires_in_ms == 0 {
                    return rejected("invite_expiry", "invite lifetime must be greater than zero");
                }
                let now = unix_millis();
                let Some(expires_at) =
                    now.checked_add(expires_in_ms.min(MAX_DEVICE_INVITE_LIFETIME_MS))
                else {
                    return rejected("invite_expiry", "invite expiry overflowed the clock range");
                };
                let mut state = self.state.lock().await;
                if state
                    .device_invites
                    .iter()
                    .filter(|invite| invite.expires_at > now)
                    .count()
                    >= MAX_ACTIVE_DEVICE_INVITES
                {
                    return rejected("device_invite_limit", "active device-invite limit reached");
                }
                let Some(network) = self.network.clone() else {
                    return rejected("network", "peer network is unavailable");
                };
                let previous_invites = state.device_invites.clone();
                state
                    .device_invites
                    .retain(|invite| invite.expires_at > now);
                let mut invite = DeviceInvite {
                    account_public_key: state.local_public_key.clone(),
                    device_public_key: state.current_device_id.clone(),
                    code: format_device_invite_code(),
                    expires_at,
                    endpoints: Vec::new(),
                };
                let code_hash = hash_device_invite(&invite.code);
                state.device_invites.push(StoredDeviceInvite {
                    code_hash: code_hash.clone(),
                    expires_at: invite.expires_at,
                    code: invite.code.clone(),
                });
                if let Err(error) = self.persist(&state) {
                    state.device_invites = previous_invites;
                    return rejected("storage", &error);
                }
                drop(state);
                if let Err(error) = network.announce_pairing_code(&invite.code).await {
                    let mut state = self.state.lock().await;
                    let rollback_invites = state.device_invites.clone();
                    state
                        .device_invites
                        .retain(|stored| stored.code_hash != code_hash);
                    if let Err(storage_error) = self.persist(&state) {
                        state.device_invites = rollback_invites;
                        return rejected(
                            "storage",
                            &format!(
                                "pairing announcement failed ({error}) and invite rollback failed: {storage_error}"
                            ),
                        );
                    }
                    return rejected("network", &error);
                }
                self.schedule_pairing_invite_expiry(code_hash, invite.expires_at);
                invite.endpoints = network.local_endpoints().await;
                Response::DeviceInvite(invite)
            }
            Request::RespondToDevicePairing { request_id, accept } => {
                let now = unix_millis();
                let (request, peer, frame) = {
                    let mut state = self.state.lock().await;
                    let Some(index) = state
                        .device_pairing_requests
                        .iter()
                        .position(|request| request.id == request_id && request.expires_at > now)
                    else {
                        return rejected(
                            "not_found",
                            "device pairing request does not exist or expired",
                        );
                    };
                    let request = state.device_pairing_requests[index].clone();
                    let peer = match decode_public_key(&request.id) {
                        Ok(peer) => peer,
                        Err(error) => return rejected("device", &error),
                    };
                    let frame = if accept {
                        if !state.device_invites.iter().any(|invite| {
                            invite.expires_at > now && invite.code_hash == request.code_hash
                        }) {
                            return rejected(
                                "device_invite",
                                "device invite expired before approval",
                            );
                        }
                        if state
                            .devices
                            .iter()
                            .any(|device| device.id == request.id && device.revoked)
                        {
                            return rejected(
                                "device_revoked",
                                "revoked transport identity must pair with a new device identity",
                            );
                        }
                        let Some(seed) = self.pairing_seed else {
                            return rejected("identity", "account seed is unavailable");
                        };
                        if pairing_code_reserved_for_other(
                            &state.pending_pairing_commits,
                            &request.id,
                            &request.code_hash,
                        ) {
                            return rejected(
                                "device_invite_reserved",
                                "device invite is already reserved by another pairing",
                            );
                        }
                        let adding_device =
                            !state.devices.iter().any(|device| device.id == request.id);
                        if adding_device && state.devices.len() >= MAX_ACCOUNT_DEVICES {
                            return rejected("device_limit", "linked-device limit reached");
                        }
                        let previous_requests = state.device_pairing_requests.clone();
                        let previous_devices = adding_device.then(|| state.devices.clone());
                        let previous_commits = state.pending_pairing_commits.clone();
                        let mut event_rollback = None;
                        state.device_pairing_requests.retain(|pending| {
                            pending.expires_at > now
                                && (pending.code_hash != request.code_hash
                                    || pending.id == request.id)
                        });
                        if adding_device {
                            let device = DeviceRecord {
                                id: request.id.clone(),
                                name: request.device_name.clone(),
                                platform: request.platform.clone(),
                                added_at: now,
                                last_seen_at: now,
                                current: false,
                                revoked: false,
                            };
                            state.devices.push(device.clone());
                            event_rollback = Some(broadcast_event_with_rollback(
                                &mut state,
                                Event::DeviceChanged(device),
                            ));
                        }
                        state
                            .pending_pairing_commits
                            .insert(request.id.clone(), request.code_hash.clone());
                        // Persist enrollment before disclosing the account seed. In signed-account
                        // mode enrollment alone is not trusted: the device must subsequently prove
                        // possession of the account key with AccountHello. Keeping the invite and
                        // request pending until delivery succeeds makes a transient send failure
                        // safely retryable.
                        if let Err(error) = self.persist(&state) {
                            state.device_pairing_requests = previous_requests;
                            if let Some(previous_devices) = previous_devices {
                                state.devices = previous_devices;
                            }
                            state.pending_pairing_commits = previous_commits;
                            if let Some(event_rollback) = event_rollback {
                                restore_broadcast_events(&mut state, event_rollback);
                            }
                            return rejected("storage", &error);
                        }
                        PeerFrame::DevicePairApproved {
                            seed: seed.to_vec(),
                            devices: state.devices.clone(),
                        }
                    } else {
                        PeerFrame::DevicePairDenied {
                            reason: "An account device declined the request".into(),
                        }
                    };
                    (request, peer, frame)
                };

                let Some(network) = &self.network else {
                    return rejected("network", "peer network is not running");
                };
                let bytes = match encode_peer_frame(&frame) {
                    Ok(bytes) => bytes,
                    Err(error) => return rejected("protocol", &error),
                };
                if let Err(error) = network.send(peer, bytes).await {
                    return rejected("network", &error);
                }

                let mut state = self.state.lock().await;
                let previous_requests = state.device_pairing_requests.clone();
                state
                    .device_pairing_requests
                    .retain(|pending| pending.id != request.id);
                if let Err(error) = self.persist(&state) {
                    state.device_pairing_requests = previous_requests;
                    return rejected(
                        "storage",
                        &format!(
                            "pairing response was delivered but response state could not be persisted: {error}"
                        ),
                    );
                }
                drop(state);
                if accept {
                    // Enrollment is intentionally not finalized here. The invite remains
                    // reserved until the joining device confirms that its account seed and
                    // transport identity are durable. A later signed AccountHello is also
                    // accepted as an implicit acknowledgement if this frame is lost.
                    self.broadcast_devices().await;
                }
                Response::Applied
            }
            Request::RenameDevice { device_id, name } => {
                if name.trim().is_empty() {
                    return rejected("device_name", "device name cannot be empty");
                }
                if name.trim().len() > MAX_DEVICE_NAME_BYTES {
                    return rejected("device_name", "device name exceeds 256 bytes");
                }
                let mut state = self.state.lock().await;
                let Some(index) = state
                    .devices
                    .iter()
                    .position(|device| device.id == device_id && !device.revoked)
                else {
                    return rejected("not_found", "active device does not exist");
                };
                let name = name.trim();
                if state.devices[index].name == name {
                    return Response::Applied;
                }
                let previous_devices = state.devices.clone();
                state.devices[index].name = name.into();
                state.devices[index].last_seen_at =
                    unix_millis().max(state.devices[index].last_seen_at.saturating_add(1));
                let changed = state.devices[index].clone();
                let event_rollback =
                    broadcast_event_with_rollback(&mut state, Event::DeviceChanged(changed));
                if let Err(error) = self.persist(&state) {
                    state.devices = previous_devices;
                    restore_broadcast_events(&mut state, event_rollback);
                    return rejected("storage", &error);
                }
                drop(state);
                self.broadcast_devices().await;
                Response::Applied
            }
            Request::RevokeDevice { device_id } => {
                let mut state = self.state.lock().await;
                if device_id == state.current_device_id {
                    return rejected("current_device", "the current device cannot revoke itself");
                }
                let Some(index) = state
                    .devices
                    .iter()
                    .position(|device| device.id == device_id && !device.revoked)
                else {
                    return rejected("not_found", "active device does not exist");
                };
                let previous_device = state.devices[index].clone();
                let reserved_code_hash = state.pending_pairing_commits.get(&device_id).cloned();
                let pairing_rollback = reserved_code_hash.as_ref().map(|_| {
                    (
                        state.device_invites.clone(),
                        state.device_pairing_requests.clone(),
                        state.pending_pairing_commits.clone(),
                    )
                });
                let consumed_pairing_code = reserved_code_hash.as_ref().and_then(|code_hash| {
                    state
                        .device_invites
                        .iter()
                        .find(|invite| &invite.code_hash == code_hash)
                        .map(|invite| invite.code.clone())
                        .filter(|code| !code.is_empty())
                });
                if let Some(code_hash) = &reserved_code_hash {
                    // An approved device may already possess the account seed even when its
                    // final acknowledgement was lost. Revocation therefore consumes the
                    // single-use capability instead of making it reusable.
                    state
                        .pending_pairing_commits
                        .retain(|_, pending_hash| pending_hash != code_hash);
                    state
                        .device_pairing_requests
                        .retain(|request| &request.code_hash != code_hash);
                    state
                        .device_invites
                        .retain(|invite| &invite.code_hash != code_hash);
                }
                let mut route_rollback = SessionMutationRollback::default();
                state.devices[index].revoked = true;
                let changed = state.devices[index].clone();
                let closed_sessions =
                    Self::close_device_routes(&mut state, &device_id, Some(&mut route_rollback));
                let event_rollback =
                    broadcast_event_with_rollback(&mut state, Event::DeviceChanged(changed));
                if let Err(error) = self.persist(&state) {
                    restore_broadcast_events(&mut state, event_rollback);
                    route_rollback.restore(&mut state);
                    state.devices[index] = previous_device;
                    if let Some((invites, requests, commits)) = pairing_rollback {
                        state.device_invites = invites;
                        state.device_pairing_requests = requests;
                        state.pending_pairing_commits = commits;
                    }
                    return rejected("storage", &error);
                }
                drop(state);
                if let (Some(network), Some(code)) = (&self.network, consumed_pairing_code)
                    && let Err(error) = network.unannounce_pairing_code(&code).await
                {
                    tracing::debug!(%error, "failed to stop revoked pairing-code announcement");
                }
                self.teardown_closed_tunnel_sessions(closed_sessions).await;
                if let Ok(peer) = decode_public_key(&device_id) {
                    self.peer_accounts
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&peer);
                    if let Some(network) = &self.network {
                        network.disconnect(peer);
                    }
                }
                self.broadcast_devices().await;
                Response::Applied
            }

            Request::ListGroups => {
                let state = self.state.lock().await;
                match bounded_list_response(state.groups.iter(), "group list") {
                    Ok(groups) => Response::Groups(groups),
                    Err(response) => response,
                }
            }
            Request::CreateGroup { name } => self.create_group(app_id, name).await,
            Request::DeleteGroup { group_id } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                let target = Target::Group {
                    group_id: group_id.clone(),
                };
                let mut rollback = GroupRemovalRollback::snapshot(&state, &group_id, &target);
                let removed = state.groups.remove(index);
                if let Err(error) = Self::tombstone_group(&mut state, &group_id) {
                    state.groups.insert(index, removed);
                    rollback.revisions.restore(&mut state, &group_id);
                    return rejected("state_exhausted", &error);
                }
                let mut closed_tunnel_sessions = Self::close_group_authorized_tunnel_sessions(
                    &mut state,
                    &group_id,
                    Some(&mut rollback.sessions),
                );
                for tunnel in &mut state.tunnels {
                    tunnel.allowed.retain(|allowed| allowed != &target);
                }
                let removed_session_ids = Self::close_group_target_sessions(
                    &mut state,
                    &group_id,
                    &mut rollback.sessions,
                );
                closed_tunnel_sessions.extend(removed_session_ids);
                closed_tunnel_sessions.sort();
                closed_tunnel_sessions.dedup();
                let event_rollback = push_event_with_rollback(
                    &mut state,
                    app_id,
                    Event::GroupRemoved {
                        group_id: group_id.clone(),
                    },
                );
                if let Err(error) = rollback
                    .prepare_account_revision(&mut state)
                    .and_then(|_| self.persist(&state))
                {
                    restore_app_event_push(&mut state, event_rollback);
                    rollback.restore(&mut state, &group_id, &target, Some((index, removed)));
                    return rejected("storage", &error);
                }
                drop(rollback);
                drop(event_rollback);
                drop(state);
                self.teardown_closed_tunnel_sessions(closed_tunnel_sessions)
                    .await;
                self.broadcast_group_delete(&removed).await;
                self.broadcast_current_account_state().await;
                Response::Applied
            }
            Request::AddGroupMember {
                group_id,
                public_key,
                role,
            } => {
                if let Err(error) = validate_public_key(&public_key) {
                    return rejected("public_key", &error);
                }
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                if public_key == state.local_public_key && role != GroupRole::Admin {
                    return rejected(
                        "permission_denied",
                        "the local group admin cannot be demoted",
                    );
                }
                let existing_member = state.groups[index]
                    .members
                    .iter()
                    .position(|member| member.public_key == public_key);
                if existing_member.is_some_and(|member_index| {
                    state.groups[index].members[member_index].role == role
                }) {
                    return Response::Applied;
                }
                if existing_member.is_none()
                    && state.groups[index].members.len() >= MAX_GROUP_MEMBERS
                {
                    return rejected("group_limit", "group member limit reached");
                }
                let revision_rollback = GroupRevisionMetadata::snapshot(&state, &group_id);
                let member_rollback = if let Some(member_index) = existing_member {
                    let previous = state.groups[index].members[member_index].role;
                    state.groups[index].members[member_index].role = role;
                    GroupMemberMutationRollback::Role {
                        index: member_index,
                        previous,
                    }
                } else {
                    let member_index = state.groups[index].members.len();
                    state.groups[index]
                        .members
                        .push(GroupMember { public_key, role });
                    GroupMemberMutationRollback::Added {
                        index: member_index,
                    }
                };
                if let Err(error) = Self::touch_group_revision(&mut state, &group_id) {
                    member_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("state_exhausted", &error);
                }
                let event_group = state.groups[index].clone();
                let event_rollback =
                    push_event_with_rollback(&mut state, app_id, Event::GroupChanged(event_group));
                if let Err(error) = self.persist(&state) {
                    restore_app_event_push(&mut state, event_rollback);
                    member_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("storage", &error);
                }
                drop(member_rollback);
                drop(revision_rollback);
                drop(event_rollback);
                drop(state);
                self.broadcast_group(&group_id).await;
                Response::Applied
            }
            Request::RemoveGroupMember {
                group_id,
                public_key,
            } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                if public_key == state.local_public_key {
                    return rejected("permission_denied", "cannot remove the local group admin");
                }
                let Some(member_index) = state.groups[index]
                    .members
                    .iter()
                    .position(|member| member.public_key == public_key)
                else {
                    return rejected("not_found", "group member does not exist");
                };
                let revision_rollback = GroupRevisionMetadata::snapshot(&state, &group_id);
                let mut session_rollback = SessionMutationRollback::default();
                let member_rollback = GroupMemberMutationRollback::Removed {
                    index: member_index,
                    member: state.groups[index].members.remove(member_index),
                };
                let closed_routes = Self::close_group_member_routes(
                    &mut state,
                    &group_id,
                    &public_key,
                    Some(&mut session_rollback),
                );
                let closed_tunnel_sessions = Self::close_group_authorized_tunnel_sessions(
                    &mut state,
                    &group_id,
                    Some(&mut session_rollback),
                );
                if let Err(error) = Self::touch_group_revision(&mut state, &group_id) {
                    session_rollback.restore(&mut state);
                    member_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("state_exhausted", &error);
                }
                let event_group = state.groups[index].clone();
                let event_rollback =
                    push_event_with_rollback(&mut state, app_id, Event::GroupChanged(event_group));
                if let Err(error) = self.persist(&state) {
                    restore_app_event_push(&mut state, event_rollback);
                    session_rollback.restore(&mut state);
                    member_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("storage", &error);
                }
                drop(member_rollback);
                drop(session_rollback);
                drop(revision_rollback);
                drop(event_rollback);
                drop(state);
                self.notify_account_route_closures(&public_key, closed_routes)
                    .await;
                self.teardown_closed_tunnel_sessions(closed_tunnel_sessions)
                    .await;
                self.broadcast_group(&group_id).await;
                Response::Applied
            }
            Request::SetGroupRole {
                group_id,
                public_key,
                role,
            } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                if public_key == state.local_public_key && role != GroupRole::Admin {
                    return rejected(
                        "permission_denied",
                        "the local group admin cannot be demoted",
                    );
                }
                let Some(member_index) = state.groups[index]
                    .members
                    .iter()
                    .position(|member| member.public_key == public_key)
                else {
                    return rejected("not_found", "group member does not exist");
                };
                if state.groups[index].members[member_index].role == role {
                    return Response::Applied;
                }
                let revision_rollback = GroupRevisionMetadata::snapshot(&state, &group_id);
                let member_rollback = GroupMemberMutationRollback::Role {
                    index: member_index,
                    previous: state.groups[index].members[member_index].role,
                };
                state.groups[index].members[member_index].role = role;
                if let Err(error) = Self::touch_group_revision(&mut state, &group_id) {
                    member_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("state_exhausted", &error);
                }
                let event_group = state.groups[index].clone();
                let event_rollback =
                    push_event_with_rollback(&mut state, app_id, Event::GroupChanged(event_group));
                if let Err(error) = self.persist(&state) {
                    restore_app_event_push(&mut state, event_rollback);
                    member_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("storage", &error);
                }
                drop(member_rollback);
                drop(revision_rollback);
                drop(event_rollback);
                drop(state);
                self.broadcast_group(&group_id).await;
                Response::Applied
            }
            Request::ShareResource {
                group_id,
                resource_id,
            } => {
                let mut state = self.state.lock().await;
                let key = ResourceKey {
                    app_id: app_id.into(),
                    resource_id,
                };
                if !state.resources.iter().any(|item| item.key == key) {
                    return rejected("not_found", "application resource does not exist");
                }
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                if state.groups[index].resources.contains(&key) {
                    return Response::Applied;
                }
                if state.groups[index].resources.len() >= MAX_GROUP_RESOURCES {
                    return rejected("group_limit", "group resource limit reached");
                }
                let revision_rollback = GroupRevisionMetadata::snapshot(&state, &group_id);
                let resource_index = state.groups[index].resources.len();
                state.groups[index].resources.push(key);
                let resource_rollback = GroupResourceMutationRollback::Added {
                    index: resource_index,
                };
                if let Err(error) = Self::touch_group_revision(&mut state, &group_id) {
                    resource_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("state_exhausted", &error);
                }
                let event_group = state.groups[index].clone();
                let event_rollback =
                    push_event_with_rollback(&mut state, app_id, Event::GroupChanged(event_group));
                if let Err(error) = self.persist(&state) {
                    restore_app_event_push(&mut state, event_rollback);
                    resource_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("storage", &error);
                }
                drop(resource_rollback);
                drop(revision_rollback);
                drop(event_rollback);
                drop(state);
                self.broadcast_group(&group_id).await;
                Response::Applied
            }
            Request::UnshareResource {
                group_id,
                resource_id,
            } => {
                let mut state = self.state.lock().await;
                let index = match Self::ensure_group_admin(&state, &group_id) {
                    Ok(index) => index,
                    Err(response) => return *response,
                };
                let key = ResourceKey {
                    app_id: app_id.into(),
                    resource_id,
                };
                let Some(resource_index) = state.groups[index]
                    .resources
                    .iter()
                    .position(|resource| resource == &key)
                else {
                    return Response::Applied;
                };
                let revision_rollback = GroupRevisionMetadata::snapshot(&state, &group_id);
                let resource_rollback = GroupResourceMutationRollback::Removed {
                    index: resource_index,
                    resource: state.groups[index].resources.remove(resource_index),
                };
                if let Err(error) = Self::touch_group_revision(&mut state, &group_id) {
                    resource_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("state_exhausted", &error);
                }
                let event_group = state.groups[index].clone();
                let event_rollback =
                    push_event_with_rollback(&mut state, app_id, Event::GroupChanged(event_group));
                if let Err(error) = self.persist(&state) {
                    restore_app_event_push(&mut state, event_rollback);
                    resource_rollback.restore(&mut state.groups[index]);
                    revision_rollback.restore(&mut state, &group_id);
                    return rejected("storage", &error);
                }
                drop(resource_rollback);
                drop(revision_rollback);
                drop(event_rollback);
                drop(state);
                self.broadcast_group(&group_id).await;
                Response::Applied
            }

            Request::KvPut {
                resource_id,
                key,
                value,
            } => {
                if key.is_empty() || key.len() > MAX_KV_KEY_BYTES {
                    return rejected("key", "key must contain between 1 and 4096 bytes");
                }
                if value.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES {
                    return rejected(
                        "payload_too_large",
                        "value exceeds 3 MiB application IPC limit",
                    );
                }
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                if let Err(response) = self.ensure_resource_write(&resource).await {
                    return *response;
                }
                let block =
                    match encode_kv_operation(&self.state, &resource.key, key, Some(value)).await {
                        Ok(block) => block,
                        Err(error) => return rejected("storage", &error),
                    };
                match self.append_local_core_mutation(&resource, block).await {
                    Ok(_) => Response::Applied,
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::KvGet { resource_id, key } => {
                if key.is_empty() || key.len() > MAX_KV_KEY_BYTES {
                    return rejected("key", "key must contain between 1 and 4096 bytes");
                }
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                match self.materialize_kv_resource(&resource, &key).await {
                    Ok(value) => {
                        if value
                            .as_ref()
                            .is_some_and(|bytes| bytes.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES)
                        {
                            rejected(
                                "payload_too_large",
                                "value exceeds 3 MiB application IPC read limit",
                            )
                        } else {
                            Response::Value(value)
                        }
                    }
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::KvGetRange {
                resource_id,
                key,
                offset,
                length,
            } => {
                if key.is_empty() || key.len() > MAX_KV_KEY_BYTES {
                    return rejected("key", "key must contain between 1 and 4096 bytes");
                }
                if length > centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES
                    || offset.checked_add(u64::from(length)).is_none()
                {
                    return rejected(
                        "range",
                        "value ranges must fit u64 and contain at most 32768 bytes",
                    );
                }
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                match self.materialize_kv_resource(&resource, &key).await {
                    Ok(Some(value)) if offset <= value.len() as u64 => {
                        let start = offset as usize;
                        let end = start.saturating_add(length as usize).min(value.len());
                        Response::Value(Some(value[start..end].to_vec()))
                    }
                    Ok(Some(_)) => {
                        rejected("range", "value range starts past the end of the value")
                    }
                    Ok(None) => Response::Value(None),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::KvGetSnapshotRange {
                resource_id,
                key,
                offset,
                length,
                expected_hash,
            } => {
                if key.is_empty() || key.len() > MAX_KV_KEY_BYTES {
                    return rejected("key", "key must contain between 1 and 4096 bytes");
                }
                if length > centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES
                    || offset.checked_add(u64::from(length)).is_none()
                {
                    return rejected(
                        "range",
                        "value ranges must fit u64 and contain at most 32768 bytes",
                    );
                }
                if expected_hash.as_ref().is_some_and(|hash| {
                    hash.len() != 64
                        || !hash
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                }) {
                    return rejected("snapshot", "expected hash must be lowercase SHA256 hex");
                }
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                match self.materialize_kv_resource(&resource, &key).await {
                    Ok(Some(value)) => {
                        // Identity and bytes must come from the same materialized value.
                        let content_hash = hex::encode(Sha256::digest(&value));
                        if expected_hash
                            .as_ref()
                            .is_some_and(|expected| expected != &content_hash)
                        {
                            return rejected(
                                "snapshot_changed",
                                "value changed during snapshot read",
                            );
                        }
                        if offset > value.len() as u64 {
                            return rejected(
                                "range",
                                "value range starts past the end of the value",
                            );
                        }
                        let start = offset as usize;
                        let end = start.saturating_add(length as usize).min(value.len());
                        Response::ValueRange(centeral_sdk::ValueRange {
                            value: Some(value[start..end].to_vec()),
                            content_hash: Some(content_hash),
                            total_size: value.len() as u64,
                        })
                    }
                    Ok(None) if expected_hash.is_some() => {
                        rejected("snapshot_changed", "value disappeared during snapshot read")
                    }
                    Ok(None) => Response::ValueRange(centeral_sdk::ValueRange {
                        value: None,
                        content_hash: None,
                        total_size: 0,
                    }),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::KvDelete { resource_id, key } => {
                if key.is_empty() || key.len() > MAX_KV_KEY_BYTES {
                    return rejected("key", "key must contain between 1 and 4096 bytes");
                }
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::KeyValue])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                if let Err(response) = self.ensure_resource_write(&resource).await {
                    return *response;
                }
                let block = match encode_kv_operation(&self.state, &resource.key, key, None).await {
                    Ok(block) => block,
                    Err(error) => return rejected("storage", &error),
                };
                match self.append_local_core_mutation(&resource, block).await {
                    Ok(_) => Response::Applied,
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::LogAppend { resource_id, block } => {
                if block.len() > MAX_LOCAL_BINARY_PAYLOAD_BYTES {
                    return rejected(
                        "payload_too_large",
                        "log block exceeds 3 MiB application IPC limit",
                    );
                }
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::AppendOnlyLog])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                if let Err(response) = self.ensure_resource_write(&resource).await {
                    return *response;
                }
                match self.append_local_core_mutation(&resource, block).await {
                    Ok(_) => Response::Applied,
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::LogRead {
                resource_id,
                start,
                limit,
            } => {
                let resource = match self
                    .owned_resource(app_id, &resource_id, &[ResourceKind::AppendOnlyLog])
                    .await
                {
                    Ok(resource) => resource,
                    Err(response) => return *response,
                };
                match self.read_log_range(&resource, start, limit).await {
                    Ok(blocks) => Response::Blocks(blocks),
                    Err(error) => rejected("storage", &error),
                }
            }
            Request::FilePut {
                resource_id,
                path,
                bytes,
            } => {
                self.file_operation(
                    app_id,
                    resource_id,
                    FileOperation::Put(path, Arc::new(bytes)),
                )
                .await
            }
            Request::FileGet { resource_id, path } => {
                self.file_operation(app_id, resource_id, FileOperation::Get(path))
                    .await
            }
            Request::FileGetRange {
                resource_id,
                path,
                offset,
                length,
            } => {
                self.file_operation(
                    app_id,
                    resource_id,
                    FileOperation::GetRange(path, offset, length),
                )
                .await
            }
            Request::FileList {
                resource_id,
                prefix,
            } => self.file_list(app_id, resource_id, prefix).await,
            Request::FileDelete { resource_id, path } => {
                self.file_operation(app_id, resource_id, FileOperation::Delete(path))
                    .await
            }

            Request::SendMessage {
                target,
                protocol,
                payload,
            } => {
                if payload.len() > MAX_MESSAGE_PAYLOAD_BYTES {
                    return rejected("payload_too_large", "message payload exceeds 3 MiB");
                }
                if !validate_protocol(&protocol) {
                    return rejected("protocol", "invalid application protocol id");
                }
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                let peers = self.resolve_target_transports(&state, &target);
                let local_delivery = Self::target_includes_local(&state, &target);
                if local_delivery {
                    // Encode the remote copy before moving the only payload buffer into the
                    // durable local event. Keep the result, including an encoding failure,
                    // until after local persistence so local-first delivery semantics stay
                    // unchanged without cloning a multi-MiB payload.
                    let encoded = (!peers.is_empty()).then(|| {
                        serialize_with_limit(
                            &MessageFrameRef {
                                frame: "message",
                                app_id,
                                target: &target,
                                protocol: &protocol,
                                payload: &payload,
                            },
                            crate::net::MAX_PEER_FRAME_SIZE,
                        )
                        .map(Arc::<[u8]>::from)
                        .map_err(|_| "peer frame exceeds maximum size".to_string())
                    });
                    let from = state.local_public_key.clone();
                    let rollback = push_event_with_rollback(
                        &mut state,
                        app_id,
                        Event::Message {
                            from,
                            target,
                            protocol,
                            payload,
                        },
                    );
                    if let Err(error) = self.persist(&state) {
                        restore_app_event_push(&mut state, rollback);
                        return rejected("storage", &error);
                    }
                    drop(state);
                    let Some(encoded) = encoded else {
                        return Response::Applied;
                    };
                    let bytes = match encoded {
                        Ok(bytes) => bytes,
                        Err(error) => return rejected("network", &error),
                    };
                    return match self.send_transport_bytes(peers, bytes).await {
                        Ok(()) => Response::Applied,
                        Err(error) => rejected("network", &error),
                    };
                }
                drop(state);
                let (bytes, _serialization_permit) = match self
                    .serialize_peer_value(
                        &MessageFrameRef {
                            frame: "message",
                            app_id,
                            target: &target,
                            protocol: &protocol,
                            payload: &payload,
                        },
                        "peer frame exceeds maximum size",
                    )
                    .await
                {
                    Ok(encoded) => encoded,
                    Err(error) => return rejected("network", &error),
                };
                match self.send_transport_bytes(peers, bytes).await {
                    Ok(()) => Response::Applied,
                    Err(error) => rejected("network", &error),
                }
            }
            Request::OpenSession {
                target,
                protocol,
                transport,
                metadata,
            } => {
                if !validate_protocol(&protocol) {
                    return rejected("protocol", "invalid application protocol id");
                }
                if !session_metadata_within_limits(&metadata) {
                    return rejected("metadata", "session metadata exceeds provider limits");
                }
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                let peers = self.resolve_target_transports(&state, &target);
                let routes = Self::target_session_routes(&state, &target);
                let Some(capacity_rollback) = Self::ensure_session_capacity(&mut state) else {
                    return rejected("session_limit", "durable session limit reached");
                };
                let session = SessionRecord {
                    id: new_id(),
                    owner_app: app_id.into(),
                    target,
                    protocol,
                    transport,
                    status: SessionStatus::Requested,
                    metadata,
                    created_at: unix_millis(),
                };
                let previous_routes = state.session_routes.get(&session.id).cloned();
                state.sessions.push(session.clone());
                state.session_routes.insert(session.id.clone(), routes);
                let event_rollback = push_event_with_rollback(
                    &mut state,
                    app_id,
                    Event::SessionChanged(session.clone()),
                );
                if let Err(error) = self.persist(&state) {
                    restore_new_session(
                        &mut state,
                        NewSessionRollback {
                            session_id: session.id.clone(),
                            previous_routes,
                            capacity: capacity_rollback,
                            event: event_rollback,
                        },
                    );
                    return rejected("storage", &error);
                }
                drop(previous_routes);
                drop(capacity_rollback);
                drop(event_rollback);
                drop(state);
                if let Err(error) = self
                    .send_transport_frame(
                        peers,
                        PeerFrame::SessionRequest {
                            app_id: app_id.into(),
                            session: session.clone(),
                        },
                    )
                    .await
                {
                    tracing::debug!(%error, session_id = %session.id, "session request queued for reconnect replay");
                }
                Response::Session(session)
            }
            Request::AcceptSession { session_id } => {
                self.change_session(app_id, &session_id, SessionStatus::Open)
                    .await
            }
            Request::RejectSession { session_id } => {
                self.change_session(app_id, &session_id, SessionStatus::Rejected)
                    .await
            }
            Request::SessionWrite {
                session_id,
                payload,
            } => {
                self.send_session_payload(app_id, session_id, payload, false)
                    .await
            }
            Request::SessionSendDatagram {
                session_id,
                payload,
            } => {
                if payload.len() > MAX_DATAGRAM {
                    return rejected("datagram_size", "datagram exceeds 65535 bytes");
                }
                self.send_session_payload(app_id, session_id, payload, true)
                    .await
            }
            Request::CloseSession { session_id } => {
                self.change_session(app_id, &session_id, SessionStatus::Closed)
                    .await
            }
            Request::RegisterTunnel(registration) => {
                if !validate_resource_id(&registration.id)
                    || registration.display_name.trim().is_empty()
                    || registration.display_name.trim().len() > MAX_DISPLAY_NAME_BYTES
                    || registration.host.trim().is_empty()
                    || registration.host.len() > MAX_TUNNEL_HOST_BYTES
                    || registration.port == 0
                {
                    return rejected(
                        "tunnel",
                        "tunnel id, display name, host, and non-zero port are required",
                    );
                }
                let mut state = self.state.lock().await;
                let mut tunnel = TunnelRecord {
                    owner_app: app_id.into(),
                    id: registration.id,
                    display_name: registration.display_name.trim().into(),
                    transport: registration.transport,
                    host: registration.host.trim().into(),
                    port: registration.port,
                    allowed: Vec::new(),
                };
                let existing_index = state
                    .tunnels
                    .iter()
                    .position(|item| item.owner_app == app_id && item.id == tunnel.id);
                if let Some(index) = existing_index {
                    tunnel.allowed.clone_from(&state.tunnels[index].allowed);
                    if state.tunnels[index] == tunnel {
                        return Response::Tunnel(tunnel);
                    }
                } else if state.tunnels.len() >= MAX_ACCOUNT_TUNNELS {
                    return rejected("tunnel_limit", "tunnel registration limit reached");
                }
                let mut rollback = TunnelMutationRollback::upsert(&state, existing_index);
                let force_close = existing_index.is_some_and(|index| {
                    let existing = &state.tunnels[index];
                    existing.transport != tunnel.transport
                        || existing.host != tunnel.host
                        || existing.port != tunnel.port
                });
                if let Some(index) = existing_index {
                    state.tunnels[index] = tunnel.clone();
                } else {
                    state.tunnels.push(tunnel.clone());
                }
                let closed = Self::close_invalid_tunnel_sessions(
                    &mut state,
                    app_id,
                    &tunnel.id,
                    force_close,
                    Some(&mut rollback.sessions),
                );
                rollback.sessions.events.push(push_event_with_rollback(
                    &mut state,
                    app_id,
                    Event::TunnelChanged(tunnel.clone()),
                ));
                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut rollback.revisions,
                    TunnelMutationRollback::revision_mask(),
                )
                .and_then(|_| self.persist(&state))
                {
                    rollback.restore(&mut state);
                    return rejected("storage", &error);
                }
                drop(rollback);
                drop(state);
                self.teardown_closed_tunnel_sessions(closed).await;
                self.broadcast_current_account_state().await;
                Response::Tunnel(tunnel)
            }
            Request::ListTunnels => {
                let state = self.state.lock().await;
                match bounded_list_response(
                    state
                        .tunnels
                        .iter()
                        .filter(|tunnel| tunnel.owner_app == app_id),
                    "tunnel list",
                ) {
                    Ok(tunnels) => Response::Tunnels(tunnels),
                    Err(response) => response,
                }
            }
            Request::SetTunnelAccess {
                tunnel_id,
                target,
                allowed,
            } => {
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                let Some(index) = state
                    .tunnels
                    .iter()
                    .position(|item| item.owner_app == app_id && item.id == tunnel_id)
                else {
                    return rejected("not_found", "application tunnel does not exist");
                };
                if !target.requires_explicit_permission() {
                    return Response::Applied;
                }
                let currently_allowed = state.tunnels[index].allowed.contains(&target);
                if currently_allowed == allowed {
                    return Response::Applied;
                }
                if allowed && state.tunnels[index].allowed.len() >= MAX_TUNNEL_ACL_TARGETS {
                    return rejected("tunnel_limit", "tunnel access-list limit reached");
                }
                let mut rollback = TunnelMutationRollback::upsert(&state, Some(index));
                if allowed {
                    state.tunnels[index].allowed.push(target);
                } else {
                    state.tunnels[index].allowed.retain(|item| item != &target);
                }
                let tunnel = state.tunnels[index].clone();
                let closed = Self::close_invalid_tunnel_sessions(
                    &mut state,
                    app_id,
                    &tunnel_id,
                    false,
                    Some(&mut rollback.sessions),
                );
                rollback.sessions.events.push(push_event_with_rollback(
                    &mut state,
                    app_id,
                    Event::TunnelChanged(tunnel),
                ));
                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut rollback.revisions,
                    TunnelMutationRollback::revision_mask(),
                )
                .and_then(|_| self.persist(&state))
                {
                    rollback.restore(&mut state);
                    return rejected("storage", &error);
                }
                drop(rollback);
                drop(state);
                self.teardown_closed_tunnel_sessions(closed).await;
                self.broadcast_current_account_state().await;
                Response::Applied
            }
            Request::RemoveTunnel { tunnel_id } => {
                let mut state = self.state.lock().await;
                let Some(index) = state
                    .tunnels
                    .iter()
                    .position(|item| item.owner_app == app_id && item.id == tunnel_id)
                else {
                    return rejected("not_found", "application tunnel does not exist");
                };
                let mut rollback = TunnelMutationRollback::remove(&state, index);
                state.tunnels.remove(index);
                let closed = Self::close_invalid_tunnel_sessions(
                    &mut state,
                    app_id,
                    &tunnel_id,
                    true,
                    Some(&mut rollback.sessions),
                );
                if let Err(error) = prepare_account_state_revision_scoped(
                    &mut state,
                    &mut rollback.revisions,
                    TunnelMutationRollback::revision_mask(),
                )
                .and_then(|_| self.persist(&state))
                {
                    rollback.restore(&mut state);
                    return rejected("storage", &error);
                }
                drop(rollback);
                drop(state);
                self.teardown_closed_tunnel_sessions(closed).await;
                self.broadcast_current_account_state().await;
                Response::Applied
            }
            Request::OpenTunnel {
                target,
                tunnel_id,
                transport,
            } => {
                if !validate_resource_id(&tunnel_id) {
                    return rejected("tunnel", "invalid remote tunnel id");
                }
                let mut state = self.state.lock().await;
                if let Err(response) = Self::validate_target(&state, &target) {
                    return *response;
                }
                let peers = self.resolve_target_transports(&state, &target);
                let routes = Self::target_session_routes(&state, &target);
                let Some(capacity_rollback) = Self::ensure_session_capacity(&mut state) else {
                    return rejected("session_limit", "durable session limit reached");
                };
                let session = SessionRecord {
                    id: new_id(),
                    owner_app: app_id.into(),
                    target,
                    protocol: match transport {
                        TunnelTransport::Tcp => "centeral.tunnel.tcp",
                        TunnelTransport::Udp => "centeral.tunnel.udp",
                    }
                    .into(),
                    transport: match transport {
                        TunnelTransport::Tcp => SessionTransport::ReliableStream,
                        TunnelTransport::Udp => SessionTransport::Datagram,
                    },
                    status: SessionStatus::Requested,
                    metadata: BTreeMap::from([("tunnel_id".into(), tunnel_id)]),
                    created_at: unix_millis(),
                };
                let previous_routes = state.session_routes.get(&session.id).cloned();
                state.sessions.push(session.clone());
                state.session_routes.insert(session.id.clone(), routes);
                let event_rollback = push_event_with_rollback(
                    &mut state,
                    app_id,
                    Event::SessionChanged(session.clone()),
                );
                if let Err(error) = self.persist(&state) {
                    restore_new_session(
                        &mut state,
                        NewSessionRollback {
                            session_id: session.id.clone(),
                            previous_routes,
                            capacity: capacity_rollback,
                            event: event_rollback,
                        },
                    );
                    return rejected("storage", &error);
                }
                drop(previous_routes);
                drop(capacity_rollback);
                drop(event_rollback);
                drop(state);
                if let Err(error) = self
                    .send_transport_frame(
                        peers,
                        PeerFrame::SessionRequest {
                            app_id: app_id.into(),
                            session: session.clone(),
                        },
                    )
                    .await
                {
                    tracing::debug!(%error, session_id = %session.id, "tunnel request queued for reconnect replay");
                }
                Response::Session(session)
            }
            Request::OpenLocalTcpForward { target, tunnel_id } => {
                self.open_local_tcp_forward(app_id, target, tunnel_id).await
            }
            Request::CloseLocalForward { forward_id } => {
                self.close_local_forward(app_id, &forward_id).await
            }

            Request::PollEvents {
                after_sequence,
                limit,
            } => {
                let state = self.state.lock().await;
                Response::Events(events_after(&state, app_id, after_sequence, limit))
            }
            Request::WaitEvents {
                after_sequence,
                limit,
                timeout_ms,
            } => {
                let deadline = tokio::time::Instant::now()
                    + std::time::Duration::from_millis(timeout_ms.min(30_000));
                let app_notify = self.app_event_notifier(app_id);
                loop {
                    // Register both waiters before checking the queue so an event that
                    // lands between the check and await cannot be missed. Persistent
                    // control-plane changes use the global notifier; transient session
                    // payloads wake only their owning app.
                    let global_notified = self.event_notify.notified();
                    let app_notified = app_notify.notified();
                    tokio::pin!(global_notified);
                    tokio::pin!(app_notified);
                    global_notified.as_mut().enable();
                    app_notified.as_mut().enable();
                    let events = {
                        let state = self.state.lock().await;
                        events_after(&state, app_id, after_sequence, limit)
                    };
                    if !events.is_empty() || tokio::time::Instant::now() >= deadline {
                        break Response::Events(events);
                    }
                    let notified = async {
                        tokio::select! {
                            _ = global_notified => {},
                            _ = app_notified => {},
                        }
                    };
                    if tokio::time::timeout_at(deadline, notified).await.is_err() {
                        break Response::Events(Vec::new());
                    }
                }
            }
            Request::Notify(notification) => {
                if notification.title.trim().is_empty()
                    || notification.title.len() > MAX_NOTIFICATION_TITLE_BYTES
                    || notification.body.len() > MAX_NOTIFICATION_BODY_BYTES
                    || notification
                        .tag
                        .as_ref()
                        .is_some_and(|tag| tag.len() > MAX_NOTIFICATION_TAG_BYTES)
                {
                    return rejected(
                        "notification",
                        "notification fields are invalid or too large",
                    );
                }
                let delivered = show_system_notification(app_id, notification.clone()).await;
                if !delivered {
                    return Response::Applied;
                }
                let mut state = self.state.lock().await;
                let rollback = push_event_with_rollback(
                    &mut state,
                    app_id,
                    Event::NotificationDelivered {
                        tag: notification.tag,
                    },
                );
                match self.persist(&state) {
                    Ok(()) => Response::Applied,
                    Err(error) => {
                        restore_app_event_push(&mut state, rollback);
                        rejected("storage", &error)
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct ServiceRuntime {
    port: u16,
    tasks: Arc<Vec<tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for ServiceRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServiceRuntime")
            .field("port", &self.port)
            .finish()
    }
}

impl ServiceRuntime {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for ServiceRuntime {
    fn drop(&mut self) {
        if Arc::strong_count(&self.tasks) == 1 {
            for task in self.tasks.iter() {
                task.abort();
            }
        }
    }
}

#[cfg(feature = "local-account")]
pub async fn start(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
) -> Result<ServiceRuntime, String> {
    let keypair = crate::account::load_keypair()?;
    let public_key = keypair.as_ref().map(crate::account::public_key_hex);
    let seed = keypair.map(|keypair| {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&keypair.secret_key[..32]);
        seed
    });
    start_with_pairing_identity_at(
        base_path,
        network,
        public_key,
        seed,
        centeral_sdk::default_endpoint_path(),
    )
    .await
}

pub async fn start_with_identity(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
    public_key: Option<String>,
) -> Result<ServiceRuntime, String> {
    start_with_identity_at(
        base_path,
        network,
        public_key,
        centeral_sdk::default_endpoint_path(),
    )
    .await
}

pub async fn start_with_identity_at(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
    public_key: Option<String>,
    endpoint_path: impl AsRef<Path>,
) -> Result<ServiceRuntime, String> {
    start_with_pairing_identity_at(base_path, network, public_key, None, endpoint_path).await
}

pub async fn start_with_pairing_identity_at(
    base_path: PathBuf,
    network: Option<Arc<crate::net::Swarm>>,
    public_key: Option<String>,
    pairing_seed: Option<[u8; 32]>,
    endpoint_path: impl AsRef<Path>,
) -> Result<ServiceRuntime, String> {
    let state_key = pairing_seed.as_ref().map(derive_state_key);
    let mut service = CenteralService::open_with_state_key(base_path, state_key)?;
    service.recover_file_mutation_intents().await?;
    if let Some(network) = network {
        service = service.with_network(network.clone());
        service
            .set_current_device_identity(hex::encode(network.local_public_key()))
            .await?;
    }
    if let Some(public_key) = public_key {
        service.set_local_public_key(public_key).await?;
    }
    service = service.with_pairing_seed(pairing_seed);
    service.restore_device_invites().await;
    service.cleanup_pending_resource_deletions().await;

    // Do not spawn long-lived peer work until IPC binding is known to have
    // succeeded. Dropping a JoinHandle detaches its task, so spawning before a
    // fallible bind would leak a peer-event loop whenever startup failed.
    let peer_service = service.network.is_some().then(|| service.clone());
    let server = Server::bind(endpoint_path.as_ref().to_path_buf(), service)
        .await
        .map_err(|error| error.to_string())?;
    let port = server.port().map_err(|error| error.to_string())?;
    let mut tasks = Vec::new();
    if let Some(peer_service) = peer_service {
        tasks.push(tokio::spawn(peer_service.run_peer_events()));
    }
    tasks.push(tokio::spawn(async move {
        if let Err(error) = server.run().await {
            tracing::error!("Centeral IPC server stopped: {error}");
        }
    }));
    Ok(ServiceRuntime {
        port,
        tasks: Arc::new(tasks),
    })
}

#[cfg(feature = "local-account")]
pub fn load_ui_snapshot(base_path: &Path) -> UiSnapshot {
    let state_key = crate::account::load_keypair()
        .ok()
        .flatten()
        .map(|keypair| {
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&keypair.secret_key[..32]);
            derive_state_key(&seed)
        });
    snapshot_from_state(load_state(base_path, state_key.as_ref()).unwrap_or_default())
}

/// Loads the encrypted management snapshot for embedders whose account seed
/// is stored outside the desktop account module (notably Android app-private
/// storage).
pub fn load_ui_snapshot_with_seed(base_path: &Path, account_seed: &[u8; 32]) -> UiSnapshot {
    let state_key = derive_state_key(account_seed);
    snapshot_from_state(load_state(base_path, Some(&state_key)).unwrap_or_default())
}

fn snapshot_from_state(state: ServiceState) -> UiSnapshot {
    UiSnapshot {
        local_public_key: state.local_public_key,
        connection_policy: state.connection_policy,
        apps: state.apps,
        resources: state.resources,
        people: state.people,
        connection_requests: state.connection_requests,
        groups: state.groups,
        tunnels: state.tunnels,
        devices: state.devices,
        device_pairing_requests: state
            .device_pairing_requests
            .into_iter()
            .filter(|request| request.expires_at > unix_millis())
            .map(|request| request.public())
            .collect(),
    }
}

#[derive(Debug)]
struct ParsedPairingInvite {
    account_key: Option<[u8; 32]>,
    device_key: Option<[u8; 32]>,
    code: String,
    endpoints: Vec<String>,
}

pub struct PendingDevicePairing {
    account_seed: [u8; 32],
    device_seed: [u8; 32],
    devices: Vec<DeviceRecord>,
    pairing_peer: [u8; 32],
    swarm: Arc<crate::net::Swarm>,
}

impl PendingDevicePairing {
    pub fn account_seed(&self) -> [u8; 32] {
        self.account_seed
    }

    pub fn account_keypair(&self) -> peeroxide::KeyPair {
        peeroxide::KeyPair::from_seed(self.account_seed)
    }

    pub fn device_seed(&self) -> [u8; 32] {
        self.device_seed
    }

    pub fn device_id(&self) -> String {
        hex::encode(peeroxide::KeyPair::from_seed(self.device_seed).public_key)
    }

    pub fn devices(&self) -> &[DeviceRecord] {
        &self.devices
    }

    pub async fn commit(&self) -> Result<(), String> {
        self.swarm
            .send(
                self.pairing_peer,
                encode_peer_frame(&PeerFrame::DevicePairCommitted)?,
            )
            .await
    }
}

fn normalize_pairing_code(code: &str) -> Result<String, String> {
    let code = code.trim().to_ascii_uppercase();
    let Some(rest) = code.strip_prefix("CNT-") else {
        return Err("invite contains an invalid Centeral pairing code".into());
    };
    let mut groups = rest.split('-');
    if !(0..5).all(|_| {
        groups.next().is_some_and(|group| {
            group.len() == 4 && group.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    }) || groups.next().is_some()
    {
        return Err("invite contains an invalid Centeral pairing code".into());
    }
    Ok(code)
}

fn parse_pairing_invite(payload: &str) -> Result<ParsedPairingInvite, String> {
    if payload.len() > MAX_PAIRING_INVITE_PAYLOAD_BYTES {
        return Err("pairing invite exceeds 64 KiB".into());
    }
    let payload = payload.trim();
    if payload.is_empty() {
        return Err("pairing code or invite is required".into());
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) {
        if value
            .get("type")
            .and_then(|value| value.as_str())
            .is_some_and(|value| value != "centeral_device_invite")
        {
            return Err("this is not a Centeral device invite".into());
        }
        let decode_key = |field: &str| -> Result<Option<[u8; 32]>, String> {
            value
                .get(field)
                .and_then(|value| value.as_str())
                .map(|encoded| {
                    hex::decode(encoded)
                        .map_err(|error| format!("invalid {field}: {error}"))?
                        .try_into()
                        .map_err(|_| format!("invalid {field}: expected 32 bytes"))
                })
                .transpose()
        };
        let code = normalize_pairing_code(
            value
                .get("code")
                .and_then(|value| value.as_str())
                .ok_or_else(|| "invite is missing its code".to_string())?,
        )?;
        if let Some(expires_at) = value.get("expires_at") {
            let expires_at = expires_at
                .as_u64()
                .ok_or_else(|| "invite contains an invalid expiration time".to_string())?;
            if expires_at <= unix_millis() {
                return Err("device invite has expired".into());
            }
        }
        let endpoints = value
            .get("endpoints")
            .and_then(|value| value.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        if endpoints.len() > MAX_PAIRING_INVITE_ENDPOINTS {
            return Err("pairing invite contains too many endpoint hints".into());
        }
        let endpoints = endpoints
            .iter()
            .map(|value| {
                let endpoint = value
                    .as_str()
                    .ok_or_else(|| "pairing invite contains a non-string endpoint".to_string())?;
                if endpoint.is_empty() || endpoint.len() > MAX_PAIRING_INVITE_ENDPOINT_BYTES {
                    return Err("pairing invite contains an invalid endpoint hint".into());
                }
                endpoint
                    .parse::<std::net::SocketAddr>()
                    .map_err(|error| format!("invalid invite endpoint {endpoint:?}: {error}"))?;
                Ok(endpoint.to_owned())
            })
            .collect::<Result<Vec<_>, String>>()?;
        return Ok(ParsedPairingInvite {
            account_key: decode_key("account_public_key")?,
            device_key: decode_key("device_public_key")?,
            code,
            endpoints,
        });
    }

    let code = normalize_pairing_code(
        payload
            .strip_prefix("centeral://device/")
            .unwrap_or(payload),
    )
    .map_err(|_| "enter a Centeral pairing code or invite JSON".to_string())?;
    Ok(ParsedPairingInvite {
        account_key: None,
        device_key: None,
        code,
        endpoints: Vec::new(),
    })
}

/// Joins this installation to an existing account using the encrypted network
/// pairing rendezvous. This intentionally does not use local IPC: the invite is
/// owned by a remote device, while the joining installation has no authenticated
/// local account yet.
#[cfg(feature = "local-account")]
pub async fn join_device_over_network(
    payload: &str,
    device_name: &str,
    platform: &str,
    data_root: &Path,
) -> Result<peeroxide::KeyPair, String> {
    if crate::account::load_keypair()?.is_some() {
        return Err("log out before joining another account".into());
    }
    let pairing = request_device_pairing(payload, device_name, platform).await?;
    let seed = pairing.account_seed();
    let keypair = pairing.account_keypair();
    let public_key = hex::encode(keypair.public_key);
    let base_path = data_root.join("accounts").join(&public_key);
    crate::account::store_device_identity(&base_path, pairing.device_seed())?;
    // Persist the account credential before importing auxiliary registry state.
    // If the registry import fails, the exact enrolled transport identity and
    // account key remain durable and startup can recover instead of losing the
    // one-time pairing secret.
    crate::account::restore_from_seed_hex(&hex::encode(seed))?;
    import_paired_devices(
        &base_path,
        &seed,
        pairing.device_id(),
        device_name.trim().to_string(),
        platform.trim().to_string(),
        pairing.devices().to_vec(),
    )?;

    // The inviter only consumes the single-use invite after this acknowledgement.
    // If the ack is lost, the first signed AccountHello after service startup also
    // finalizes the pending pairing, so durable local success is never stranded.
    let _ = pairing.commit().await;
    Ok(keypair)
}

/// Runs the remote approval half of device pairing without mutating local
/// account storage. Embedders with their own credential store can persist the
/// returned enrollment and call [`PendingDevicePairing::commit`] afterwards.
pub async fn request_device_pairing(
    payload: &str,
    device_name: &str,
    platform: &str,
) -> Result<PendingDevicePairing, String> {
    let invite = parse_pairing_invite(payload)?;
    let device_name = device_name.trim();
    let platform = platform.trim();
    if device_name.is_empty() {
        return Err("device name cannot be empty".into());
    }
    if device_name.len() > MAX_DEVICE_NAME_BYTES {
        return Err("device name exceeds 256 bytes".into());
    }
    if platform.is_empty() {
        return Err("device platform cannot be empty".into());
    }
    if platform.len() > MAX_DEVICE_PLATFORM_BYTES {
        return Err("device platform exceeds 128 bytes".into());
    }

    let mut temporary_seed = [0u8; 32];
    rand::rng().fill_bytes(&mut temporary_seed);
    let temporary = peeroxide::KeyPair::from_seed(temporary_seed);
    let swarm = crate::net::start(temporary).await?;

    if let Some(device_key) = invite.device_key {
        let connect = async {
            if invite.endpoints.is_empty() {
                swarm.connect_peer(device_key).await
            } else {
                swarm.connect_peer_at(device_key, &invite.endpoints).await
            }
        };
        // Hinted endpoints are opportunistic. Stale LAN hints must not prevent
        // the rendezvous code from finding the inviter through the DHT.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(4), connect).await;
    }
    swarm.connect_pairing_code(&invite.code).await?;

    let (seed, devices, pairing_peer) = tokio::time::timeout(std::time::Duration::from_secs(10 * 60), async {
        let mut pairing_peer = None;
        loop {
            match swarm.receive().await {
                Some(crate::net::NetworkEvent::Connected { peer }) => {
                    if invite.device_key.is_some_and(|expected| peer != expected) {
                        continue;
                    }
                    pairing_peer = Some(peer);
                    let frame = PeerFrame::DevicePairRequest {
                        code: invite.code.clone(),
                        device_name: device_name.to_string(),
                        platform: platform.to_string(),
                    };
                    swarm.send(peer, encode_peer_frame(&frame)?).await?;
                }
                Some(crate::net::NetworkEvent::Frame { peer, bytes, .. })
                    if pairing_peer == Some(peer) =>
                {
                    if bytes.len() > crate::net::MAX_PEER_FRAME_SIZE {
                        return Err("pairing peer frame exceeds maximum size".into());
                    }
                    match serde_json::from_slice::<PeerFrame>(&bytes) {
                        Ok(PeerFrame::DevicePairApproved { seed, devices }) => {
                            if !valid_device_records(&devices) {
                                return Err(
                                    "paired device list is malformed or exceeds provider limits".into(),
                                );
                            }
                            let seed: [u8; 32] = seed
                                .try_into()
                                .map_err(|_| "received account seed is invalid".to_string())?;
                            if let Some(expected) = invite.account_key
                                && peeroxide::KeyPair::from_seed(seed).public_key != expected
                            {
                                return Err("paired device returned the wrong account identity".into());
                            }
                            return Ok((seed, devices, peer));
                        }
                        Ok(PeerFrame::DevicePairDenied { reason }) => return Err(reason),
                        _ => {}
                    }
                }
                Some(_) => {}
                None => return Err("pairing connection closed".into()),
            }
        }
    })
    .await
    .map_err(|_| "device approval timed out".to_string())??;

    Ok(PendingDevicePairing {
        account_seed: seed,
        device_seed: temporary_seed,
        devices,
        pairing_peer,
        swarm,
    })
}

pub fn import_paired_devices(
    base_path: &Path,
    account_seed: &[u8; 32],
    current_device_id: String,
    device_name: String,
    platform: String,
    mut devices: Vec<DeviceRecord>,
) -> Result<(), String> {
    validate_public_key(&current_device_id)?;
    let device_name = device_name.trim();
    if device_name.is_empty() || device_name.len() > MAX_DEVICE_NAME_BYTES {
        return Err("device name is empty or exceeds provider limits".into());
    }
    let platform = platform.trim();
    if platform.is_empty() || platform.len() > MAX_DEVICE_PLATFORM_BYTES {
        return Err("device platform is empty or exceeds provider limits".into());
    }
    if !valid_device_records(&devices) {
        return Err("paired device list is malformed or exceeds provider limits".into());
    }
    if devices
        .iter()
        .find(|device| device.id == current_device_id)
        .is_some_and(|device| device.revoked)
    {
        return Err("paired current device is revoked".into());
    }
    if !devices.iter().any(|device| device.id == current_device_id)
        && devices.len() >= MAX_ACCOUNT_DEVICES
    {
        return Err("paired device list has no capacity for the current device".into());
    }

    let key = derive_state_key(account_seed);
    let mut state = load_state(base_path, Some(&key))?;
    let now = unix_millis();
    if let Some(device) = devices
        .iter_mut()
        .find(|device| device.id == current_device_id)
    {
        device.current = true;
        device.last_seen_at = now;
    } else {
        devices.push(DeviceRecord {
            id: current_device_id.clone(),
            name: device_name.to_string(),
            platform: platform.to_string(),
            added_at: now,
            last_seen_at: now,
            current: true,
            revoked: false,
        });
    }
    for device in &mut devices {
        device.current = device.id == current_device_id;
    }
    state.current_device_id = current_device_id;
    state.devices = devices;
    persist_state(base_path, &state, Some(&key))
}

enum TunnelEntryRollback {
    Inserted {
        index: usize,
    },
    Replaced {
        index: usize,
        previous: TunnelRecord,
    },
    Removed {
        index: usize,
        previous: TunnelRecord,
    },
}

struct TunnelMutationRollback {
    entry: TunnelEntryRollback,
    sessions: SessionMutationRollback,
    revisions: AccountRevisionRollback,
}

impl TunnelMutationRollback {
    fn revision_mask() -> AccountStateSyncChangeMask {
        AccountStateSyncChangeMask {
            tunnels: true,
            ..Default::default()
        }
    }

    fn upsert(state: &ServiceState, existing_index: Option<usize>) -> Self {
        let entry = match existing_index {
            Some(index) => TunnelEntryRollback::Replaced {
                index,
                previous: state.tunnels[index].clone(),
            },
            None => TunnelEntryRollback::Inserted {
                index: state.tunnels.len(),
            },
        };
        Self {
            entry,
            sessions: SessionMutationRollback::default(),
            revisions: AccountRevisionRollback::snapshot(state, Self::revision_mask()),
        }
    }

    fn remove(state: &ServiceState, index: usize) -> Self {
        Self {
            entry: TunnelEntryRollback::Removed {
                index,
                previous: state.tunnels[index].clone(),
            },
            sessions: SessionMutationRollback::default(),
            revisions: AccountRevisionRollback::snapshot(state, Self::revision_mask()),
        }
    }

    fn restore(self, state: &mut ServiceState) {
        self.sessions.restore(state);
        match self.entry {
            TunnelEntryRollback::Inserted { index } => {
                if index < state.tunnels.len() {
                    state.tunnels.remove(index);
                }
            }
            TunnelEntryRollback::Replaced { index, previous } => {
                if index < state.tunnels.len() {
                    state.tunnels[index] = previous;
                } else {
                    state.tunnels.push(previous);
                }
            }
            TunnelEntryRollback::Removed { index, previous } => {
                state
                    .tunnels
                    .insert(index.min(state.tunnels.len()), previous);
            }
        }
        self.revisions.restore(state);
    }
}

struct AccountDisconnectRollback {
    people: Vec<(usize, AccountRecord)>,
    connection_requests: Vec<(usize, ConnectionRequestRecord)>,
    pending_connection_decision: Option<bool>,
    pending_disconnect: Option<String>,
    sessions: SessionMutationRollback,
    revisions: AccountRevisionRollback,
    revision_mask: AccountStateSyncChangeMask,
}

fn snapshot_account_disconnect(
    state: &ServiceState,
    account_public_key: &str,
    include_pending_disconnect: bool,
) -> AccountDisconnectRollback {
    let revision_mask = AccountStateSyncChangeMask {
        people: true,
        connection_requests: true,
        pending_connection_decisions: true,
        pending_disconnects: include_pending_disconnect,
        ..Default::default()
    };
    AccountDisconnectRollback {
        people: state
            .people
            .iter()
            .enumerate()
            .filter(|(_, account)| account.public_key == account_public_key)
            .map(|(index, account)| (index, account.clone()))
            .collect(),
        connection_requests: state
            .connection_requests
            .iter()
            .enumerate()
            .filter(|(_, request)| request.public_key == account_public_key)
            .map(|(index, request)| (index, request.clone()))
            .collect(),
        pending_connection_decision: state
            .pending_connection_decisions
            .get(account_public_key)
            .copied(),
        pending_disconnect: state.pending_disconnects.get(account_public_key).cloned(),
        sessions: SessionMutationRollback::default(),
        revisions: AccountRevisionRollback::snapshot(state, revision_mask),
        revision_mask,
    }
}

fn restore_account_disconnect(
    state: &mut ServiceState,
    account_public_key: &str,
    rollback: AccountDisconnectRollback,
) {
    rollback.sessions.restore(state);
    for (index, account) in rollback.people {
        state.people.insert(index.min(state.people.len()), account);
    }
    for (index, request) in rollback.connection_requests {
        state
            .connection_requests
            .insert(index.min(state.connection_requests.len()), request);
    }
    match rollback.pending_connection_decision {
        Some(decision) => {
            state
                .pending_connection_decisions
                .insert(account_public_key.to_string(), decision);
        }
        None => {
            state
                .pending_connection_decisions
                .remove(account_public_key);
        }
    }
    match rollback.pending_disconnect {
        Some(disconnect) => {
            state
                .pending_disconnects
                .insert(account_public_key.to_string(), disconnect);
        }
        None => {
            state.pending_disconnects.remove(account_public_key);
        }
    }
    rollback.revisions.restore(state);
}

#[derive(Default)]
struct SessionCapacityRollback {
    removed: Vec<RemovedSessionRollback>,
}

struct RemovedSessionRollback {
    index: usize,
    session: SessionRecord,
    routes: Option<Vec<SessionRoute>>,
}

struct NewSessionRollback {
    session_id: String,
    previous_routes: Option<Vec<SessionRoute>>,
    capacity: SessionCapacityRollback,
    event: AppEventPushRollback,
}

struct ExistingSessionRollback {
    session: SessionRecord,
    routes: Option<Vec<SessionRoute>>,
}

struct SessionStatusRollback {
    status: SessionStatus,
    route_statuses: Option<Vec<SessionStatus>>,
}

struct RouteOnlyRollback {
    routes: Option<Vec<SessionRoute>>,
}

enum SessionRouteTarget {
    Session(usize),
    Orphan(String),
}

#[derive(Default)]
struct SessionMutationRollback {
    sessions: HashMap<String, SessionStatusRollback>,
    routes_without_sessions: HashMap<String, RouteOnlyRollback>,
    events: Vec<AppEventPushRollback>,
}

impl SessionMutationRollback {
    fn snapshot_index(&mut self, state: &ServiceState, index: usize) {
        let session = &state.sessions[index];
        if self.sessions.contains_key(&session.id)
            || self.routes_without_sessions.contains_key(&session.id)
        {
            return;
        }
        self.sessions.insert(
            session.id.clone(),
            SessionStatusRollback {
                status: session.status,
                route_statuses: state
                    .session_routes
                    .get(&session.id)
                    .map(|routes| routes.iter().map(|route| route.status).collect()),
            },
        );
    }

    fn snapshot(&mut self, state: &ServiceState, session_id: &str) {
        if self.sessions.contains_key(session_id)
            || self.routes_without_sessions.contains_key(session_id)
        {
            return;
        }
        if let Some(index) = state
            .sessions
            .iter()
            .position(|session| session.id == session_id)
        {
            self.snapshot_index(state, index);
        } else {
            self.routes_without_sessions.insert(
                session_id.to_string(),
                RouteOnlyRollback {
                    // Orphan routes have no SessionRecord carrying stable identity.
                    // Preserve them exactly; the common session-backed path below
                    // snapshots only compact status values.
                    routes: state.session_routes.get(session_id).cloned(),
                },
            );
        }
    }

    fn restore(self, state: &mut ServiceState) {
        for event in self.events.into_iter().rev() {
            restore_app_event_push(state, event);
        }
        for (session_id, rollback) in self.sessions {
            if let Some(session) = state
                .sessions
                .iter_mut()
                .find(|session| session.id == session_id)
            {
                session.status = rollback.status;
            }
            restore_session_route_statuses(state, &session_id, rollback.route_statuses);
        }
        for (session_id, rollback) in self.routes_without_sessions {
            match rollback.routes {
                Some(routes) => {
                    state.session_routes.insert(session_id, routes);
                }
                None => {
                    state.session_routes.remove(&session_id);
                }
            }
        }
    }
}

fn restore_session_route_statuses(
    state: &mut ServiceState,
    session_id: &str,
    previous: Option<Vec<SessionStatus>>,
) {
    match previous {
        Some(statuses) => {
            let Some(routes) = state.session_routes.get_mut(session_id) else {
                return;
            };
            debug_assert_eq!(routes.len(), statuses.len());
            for (route, status) in routes.iter_mut().zip(statuses) {
                route.status = status;
            }
        }
        None => {
            state.session_routes.remove(session_id);
        }
    }
}

fn snapshot_existing_session_state(
    state: &ServiceState,
    app_id: &str,
    session_id: &str,
) -> Option<ExistingSessionRollback> {
    let session = state
        .sessions
        .iter()
        .find(|session| session.id == session_id && session.owner_app == app_id)?
        .clone();
    Some(ExistingSessionRollback {
        session,
        routes: state.session_routes.get(session_id).cloned(),
    })
}

fn restore_existing_session_state(state: &mut ServiceState, rollback: ExistingSessionRollback) {
    let session_id = rollback.session.id.clone();
    if let Some(existing) = state
        .sessions
        .iter_mut()
        .find(|session| session.id == session_id)
    {
        *existing = rollback.session;
    } else {
        state.sessions.push(rollback.session);
    }
    match rollback.routes {
        Some(routes) => {
            state.session_routes.insert(session_id, routes);
        }
        None => {
            state.session_routes.remove(&session_id);
        }
    }
}

fn restore_session_capacity(state: &mut ServiceState, rollback: SessionCapacityRollback) {
    for removed in rollback.removed.into_iter().rev() {
        let session_id = removed.session.id.clone();
        state.sessions.insert(removed.index, removed.session);
        match removed.routes {
            Some(routes) => {
                state.session_routes.insert(session_id, routes);
            }
            None => {
                state.session_routes.remove(&session_id);
            }
        }
    }
}

fn restore_new_session(state: &mut ServiceState, rollback: NewSessionRollback) {
    if let Some(index) = state
        .sessions
        .iter()
        .position(|session| session.id == rollback.session_id)
    {
        state.sessions.remove(index);
    }
    match rollback.previous_routes {
        Some(routes) => {
            state.session_routes.insert(rollback.session_id, routes);
        }
        None => {
            state.session_routes.remove(&rollback.session_id);
        }
    }
    restore_session_capacity(state, rollback.capacity);
    restore_app_event_push(state, rollback.event);
}

struct BroadcastQueueRollback {
    app_id: String,
    existed: bool,
    evicted: Vec<StoredEventRecord>,
    previous_bytes: Option<usize>,
}

struct AppEventPushRollback {
    app_id: String,
    next_event_sequence: u64,
    previous_total_bytes: usize,
    existed: bool,
    added: bool,
    evicted: Vec<StoredEventRecord>,
    previous_bytes: Option<usize>,
}

fn push_event_with_rollback(
    state: &mut ServiceState,
    app_id: &str,
    event: Event,
) -> AppEventPushRollback {
    let next_event_sequence = state.next_event_sequence;
    let previous_total_bytes = state.event_total_bytes;
    let existed = state.events.contains_key(app_id);
    let previous_bytes = state.event_bytes.get(app_id).copied();
    let event_encoded_bytes = serialized_event_size(&event);
    let Some(record) = next_event_record(state, Arc::new(event), event_encoded_bytes) else {
        return AppEventPushRollback {
            app_id: app_id.to_string(),
            next_event_sequence,
            previous_total_bytes,
            existed,
            added: false,
            evicted: Vec::new(),
            previous_bytes,
        };
    };
    let mut evicted = Vec::new();
    let added = enqueue_event_record_inner(state, app_id, record, Some(&mut evicted));
    AppEventPushRollback {
        app_id: app_id.to_string(),
        next_event_sequence,
        previous_total_bytes,
        existed,
        added,
        evicted,
        previous_bytes,
    }
}

fn restore_app_event_push(state: &mut ServiceState, rollback: AppEventPushRollback) {
    state.next_event_sequence = rollback.next_event_sequence;
    state.event_total_bytes = rollback.previous_total_bytes;
    let remove_empty_queue = if rollback.added {
        if let Some(events) = state.events.get_mut(&rollback.app_id) {
            let _ = events.pop_back();
            for record in rollback.evicted.into_iter().rev() {
                events.push_front(record);
            }
            !rollback.existed && events.is_empty()
        } else {
            false
        }
    } else {
        false
    };
    if remove_empty_queue {
        state.events.remove(&rollback.app_id);
    }
    match rollback.previous_bytes {
        Some(bytes) if bytes != 0 => {
            state.event_bytes.insert(rollback.app_id, bytes);
        }
        _ => {
            state.event_bytes.remove(&rollback.app_id);
        }
    }
}

struct BroadcastEventRollback {
    next_event_sequence: u64,
    previous_total_bytes: usize,
    queues: Vec<BroadcastQueueRollback>,
}

fn broadcast_event_with_rollback(state: &mut ServiceState, event: Event) -> BroadcastEventRollback {
    let rollback_sequence = state.next_event_sequence;
    let previous_total_bytes = state.event_total_bytes;
    let mut queues = Vec::with_capacity(state.apps.len());
    let event_encoded_bytes = serialized_event_size(&event);
    let event = Arc::new(event);
    for index in 0..state.apps.len() {
        let app_id = state.apps[index].id.clone();
        let existed = state.events.contains_key(&app_id);
        let previous_bytes = state.event_bytes.get(&app_id).copied();
        let Some(record) = next_event_record(state, Arc::clone(&event), event_encoded_bytes) else {
            continue;
        };
        let mut evicted = Vec::new();
        if !enqueue_event_record_inner(state, &app_id, record, Some(&mut evicted)) {
            continue;
        }
        queues.push(BroadcastQueueRollback {
            app_id,
            existed,
            evicted,
            previous_bytes,
        });
    }
    BroadcastEventRollback {
        next_event_sequence: rollback_sequence,
        previous_total_bytes,
        queues,
    }
}

fn restore_broadcast_events(state: &mut ServiceState, rollback: BroadcastEventRollback) {
    state.next_event_sequence = rollback.next_event_sequence;
    state.event_total_bytes = rollback.previous_total_bytes;
    for queue in rollback.queues.into_iter().rev() {
        if let Some(events) = state.events.get_mut(&queue.app_id) {
            let _ = events.pop_back();
            for record in queue.evicted.into_iter().rev() {
                events.push_front(record);
            }
            if !queue.existed && events.is_empty() {
                state.events.remove(&queue.app_id);
            }
        }
        match queue.previous_bytes {
            Some(bytes) if bytes != 0 => {
                state.event_bytes.insert(queue.app_id, bytes);
            }
            _ => {
                state.event_bytes.remove(&queue.app_id);
            }
        }
    }
}

fn is_transient_session_event(event: &Event) -> bool {
    matches!(
        event,
        Event::SessionData { .. } | Event::SessionDatagram { .. }
    )
}

struct DurableEventQueue<'a>(&'a VecDeque<StoredEventRecord>);

impl Serialize for DurableEventQueue<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let durable_count = self
            .0
            .iter()
            .filter(|record| !is_transient_session_event(&record.event))
            .count();
        let mut sequence = serializer.serialize_seq(Some(durable_count))?;
        for record in self
            .0
            .iter()
            .filter(|record| !is_transient_session_event(&record.event))
        {
            sequence.serialize_element(record)?;
        }
        sequence.end()
    }
}

fn serialize_events_without_session_payloads<S>(
    events: &HashMap<String, VecDeque<StoredEventRecord>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    // Stream the durable subset directly into serde. Building a BTreeMap of
    // Vec<&EventRecord> here used to duplicate one pointer per retained event
    // during every registry write, which is unnecessary for queues that can
    // collectively approach the registry byte ceiling.
    // Keep the old deterministic app-id ordering with only one pointer per
    // non-empty app queue. The expensive part was the per-event pointer vectors.
    let mut app_ids = events
        .iter()
        .filter(|(_, records)| {
            records
                .iter()
                .any(|record| !is_transient_session_event(&record.event))
        })
        .map(|(app_id, _)| app_id)
        .collect::<Vec<_>>();
    app_ids.sort_unstable();
    let mut map = serializer.serialize_map(Some(app_ids.len()))?;
    for app_id in app_ids {
        if let Some(records) = events.get(app_id) {
            map.serialize_entry(app_id, &DurableEventQueue(records))?;
        }
    }
    map.end()
}

fn serialized_event_size(event: &Event) -> usize {
    serialized_size_with_limit(event, MAX_EVENT_BYTES_PER_APP.saturating_add(1))
        .unwrap_or(MAX_EVENT_BYTES_PER_APP.saturating_add(1))
}

fn decimal_u64_bytes(mut value: u64) -> usize {
    let mut digits = 1usize;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn event_record_bytes(record: &StoredEventRecord) -> usize {
    // serde_json emits EventRecord exactly as
    // {"sequence":N,"created_at":N,"event":<event>}. Cache the potentially
    // large event traversal once and account for only the changing integer fields here.
    36usize
        .saturating_add(decimal_u64_bytes(record.sequence))
        .saturating_add(decimal_u64_bytes(record.created_at))
        .saturating_add(record.event_encoded_bytes)
}

fn sanitize_persisted_events(state: &mut ServiceState) -> bool {
    let allowed_apps = state
        .apps
        .iter()
        .map(|app| app.id.as_str())
        .collect::<HashSet<_>>();
    let mut dirty = false;
    state.events.retain(|app_id, events| {
        if !allowed_apps.contains(app_id.as_str()) {
            dirty = true;
            return false;
        }

        let previous_len = events.len();
        events.retain(|record| {
            !is_transient_session_event(&record.event)
                && event_record_bytes(record) <= MAX_EVENT_BYTES_PER_APP
        });
        dirty |= events.len() != previous_len;

        let mut payload_bytes = events.iter().fold(0usize, |total, record| {
            total.saturating_add(event_record_bytes(record))
        });
        while events.len() > MAX_EVENTS_PER_APP || payload_bytes > MAX_EVENT_BYTES_PER_APP {
            let Some(removed) = events.pop_front() else {
                break;
            };
            payload_bytes = payload_bytes.saturating_sub(event_record_bytes(&removed));
            dirty = true;
        }
        if events.is_empty() {
            dirty = true;
            false
        } else {
            true
        }
    });
    rebuild_event_bytes(state);
    dirty
}

fn rebuild_event_bytes(state: &mut ServiceState) {
    let mut event_bytes = HashMap::with_capacity(state.events.len());
    let mut event_total_bytes = 0usize;
    for (app_id, events) in &state.events {
        let bytes = events.iter().fold(0usize, |total, record| {
            total.saturating_add(event_record_bytes(record))
        });
        if bytes != 0 {
            event_total_bytes = event_total_bytes.saturating_add(bytes);
            event_bytes.insert(app_id.clone(), bytes);
        }
    }
    state.event_bytes = event_bytes;
    state.event_total_bytes = event_total_bytes;
}

fn next_event_record(
    state: &mut ServiceState,
    event: Arc<Event>,
    event_encoded_bytes: usize,
) -> Option<StoredEventRecord> {
    let Some(next_sequence) = state.next_event_sequence.checked_add(1) else {
        tracing::error!("event sequence exhausted; refusing to emit duplicate event id");
        return None;
    };
    state.next_event_sequence = next_sequence;
    Some(StoredEventRecord {
        sequence: next_sequence,
        created_at: unix_millis(),
        event,
        event_encoded_bytes,
    })
}

fn enqueue_event_record_inner(
    state: &mut ServiceState,
    app_id: &str,
    record: StoredEventRecord,
    mut evicted: Option<&mut Vec<StoredEventRecord>>,
) -> bool {
    let record_bytes = event_record_bytes(&record);
    // A single event that cannot ever fit must not evict the existing queue.
    if record_bytes > MAX_EVENT_BYTES_PER_APP {
        tracing::warn!(
            app_id,
            record_bytes,
            "dropping event that exceeds the per-app queue byte budget"
        );
        return false;
    }

    let previous_bytes = state.event_bytes.get(app_id).copied().unwrap_or(0);
    let previous_len = state.events.get(app_id).map_or(0, VecDeque::len);
    let projected_app_bytes = previous_bytes.saturating_add(record_bytes);
    let projected_total_bytes = state.event_total_bytes.saturating_add(record_bytes);
    let required_eviction_bytes = projected_app_bytes
        .saturating_sub(MAX_EVENT_BYTES_PER_APP)
        .max(projected_total_bytes.saturating_sub(MAX_EVENT_BYTES_TOTAL));
    let required_eviction_count = previous_len
        .saturating_add(1)
        .saturating_sub(MAX_EVENTS_PER_APP);

    // Decide the complete eviction prefix before mutating anything. In particular,
    // if the service-wide budget is dominated by other apps and even dropping this
    // app's whole previous queue cannot make room, reject the new event atomically.
    // The old loop would empty the queue and finally evict the just-added record too.
    let mut eviction_count = 0usize;
    let mut eviction_bytes = 0usize;
    if required_eviction_count != 0 || required_eviction_bytes != 0 {
        for existing in state.events.get(app_id).into_iter().flatten() {
            if eviction_count >= required_eviction_count
                && eviction_bytes >= required_eviction_bytes
            {
                break;
            }
            eviction_count += 1;
            eviction_bytes = eviction_bytes.saturating_add(event_record_bytes(existing));
        }
        if eviction_count < required_eviction_count || eviction_bytes < required_eviction_bytes {
            return false;
        }
    }

    let key = app_id.to_string();
    let events = state.events.entry(key.clone()).or_default();
    events.push_back(record);
    for _ in 0..eviction_count {
        let Some(removed) = events.pop_front() else {
            break;
        };
        if let Some(evicted) = evicted.as_deref_mut() {
            // Rollback callers take ownership of records that genuinely left the
            // previous queue, avoiding a second payload copy.
            evicted.push(removed);
        }
    }

    let current_bytes = projected_app_bytes.saturating_sub(eviction_bytes);
    if current_bytes == 0 {
        state.event_bytes.remove(&key);
    } else {
        state.event_bytes.insert(key, current_bytes);
    }
    state.event_total_bytes = projected_total_bytes.saturating_sub(eviction_bytes);
    true
}

fn enqueue_event_record(state: &mut ServiceState, app_id: &str, record: StoredEventRecord) -> bool {
    enqueue_event_record_inner(state, app_id, record, None)
}

fn push_event(state: &mut ServiceState, app_id: &str, event: Event) {
    let event_encoded_bytes = serialized_event_size(&event);
    let Some(record) = next_event_record(state, Arc::new(event), event_encoded_bytes) else {
        return;
    };
    let _ = enqueue_event_record(state, app_id, record);
}

fn broadcast_event(state: &mut ServiceState, event: Event) {
    let event_encoded_bytes = serialized_event_size(&event);
    let event = Arc::new(event);
    for index in 0..state.apps.len() {
        let app_id = state.apps[index].id.clone();
        let Some(record) = next_event_record(state, Arc::clone(&event), event_encoded_bytes) else {
            return;
        };
        let _ = enqueue_event_record(state, &app_id, record);
    }
}

fn events_after(
    state: &ServiceState,
    app_id: &str,
    after_sequence: u64,
    limit: u32,
) -> Vec<EventRecord> {
    let mut events = Vec::new();
    let mut encoded_bytes = 0usize;
    for event in state
        .events
        .get(app_id)
        .into_iter()
        .flatten()
        .filter(|event| event.sequence > after_sequence)
        .take(limit.min(MAX_EVENT_POLL) as usize)
    {
        let event_bytes = serialized_size_with_limit(event, MAX_EVENT_RESPONSE_BYTES)
            .unwrap_or(MAX_EVENT_RESPONSE_BYTES);
        if !events.is_empty()
            && encoded_bytes.saturating_add(event_bytes) > MAX_EVENT_RESPONSE_BYTES
        {
            break;
        }
        encoded_bytes = encoded_bytes.saturating_add(event_bytes);
        events.push(event.to_event_record());
        if encoded_bytes >= MAX_EVENT_RESPONSE_BYTES {
            break;
        }
    }
    events
}

#[expect(
    clippy::result_large_err,
    reason = "Response is the protocol-native size-limit rejection value"
)]
fn bounded_list_response<'a, T>(
    items: impl Iterator<Item = &'a T>,
    label: &str,
) -> Result<Vec<T>, Response>
where
    T: Clone + Serialize + 'a,
{
    let mut result = Vec::new();
    let mut encoded_bytes = 2usize; // JSON array brackets.
    for item in items {
        let separator = usize::from(!result.is_empty());
        let remaining = MAX_LIST_RESPONSE_BYTES
            .checked_sub(encoded_bytes.saturating_add(separator))
            .ok_or_else(|| {
                rejected(
                    "response_limit",
                    &format!("{label} response exceeds IPC list budget"),
                )
            })?;
        let item_bytes = serialized_size_with_limit(item, remaining).map_err(|_| {
            rejected(
                "response_limit",
                &format!("{label} response exceeds IPC list budget"),
            )
        })?;
        encoded_bytes += separator + item_bytes;
        result.push(item.clone());
    }
    Ok(result)
}

fn person_capacity_available(people: &[AccountRecord], public_key: &str) -> bool {
    people.iter().any(|person| person.public_key == public_key) || people.len() < MAX_ACCOUNT_PEOPLE
}

fn connection_decision_capacity_available(
    decisions: &BTreeMap<String, bool>,
    public_key: &str,
) -> bool {
    decisions.contains_key(public_key) || decisions.len() < MAX_PENDING_CONNECTION_REQUESTS
}

fn snapshot_connection_requests_for(
    requests: &[ConnectionRequestRecord],
    public_key: &str,
) -> Vec<(usize, ConnectionRequestRecord)> {
    requests
        .iter()
        .enumerate()
        .filter(|(_, request)| request.public_key == public_key)
        .map(|(index, request)| (index, request.clone()))
        .collect()
}

fn restore_connection_requests(
    requests: &mut Vec<ConnectionRequestRecord>,
    removed: Vec<(usize, ConnectionRequestRecord)>,
) {
    for (index, request) in removed {
        requests.insert(index.min(requests.len()), request);
    }
}

fn snapshot_person(people: &[AccountRecord], public_key: &str) -> Option<(usize, AccountRecord)> {
    people
        .iter()
        .position(|person| person.public_key == public_key)
        .map(|index| (index, people[index].clone()))
}

fn restore_person(
    people: &mut Vec<AccountRecord>,
    previous_len: usize,
    previous: Option<(usize, AccountRecord)>,
) {
    if let Some((index, person)) = previous {
        if index < people.len() {
            people[index] = person;
        } else {
            people.insert(index.min(people.len()), person);
        }
    } else {
        people.truncate(previous_len);
    }
}

fn restore_pending_connection_decision(
    decisions: &mut BTreeMap<String, bool>,
    public_key: &str,
    previous: Option<bool>,
) {
    match previous {
        Some(value) => {
            decisions.insert(public_key.to_string(), value);
        }
        None => {
            decisions.remove(public_key);
        }
    }
}

fn upsert_person(
    people: &mut Vec<AccountRecord>,
    public_key: &str,
    status: ConnectionStatus,
) -> AccountRecord {
    if let Some(account) = people
        .iter_mut()
        .find(|account| account.public_key == public_key)
    {
        account.status = status;
        account.connected_at = (status == ConnectionStatus::Connected).then(unix_millis);
        return account.clone();
    }
    let account = AccountRecord {
        public_key: public_key.into(),
        display_name: None,
        status,
        connected_at: (status == ConnectionStatus::Connected).then(unix_millis),
    };
    people.push(account.clone());
    account
}

fn validate_public_key(value: &str) -> Result<(), String> {
    if value.len() != 64 {
        return Err("public key must contain exactly 32 bytes".into());
    }
    let mut bytes = [0_u8; 32];
    hex::decode_to_slice(value, &mut bytes)
        .map_err(|error| format!("public key must be hex: {error}"))
}

fn decode_public_key(value: &str) -> Result<[u8; 32], String> {
    if value.len() != 64 {
        return Err("public key must contain exactly 32 bytes".into());
    }
    let mut bytes = [0_u8; 32];
    hex::decode_to_slice(value, &mut bytes)
        .map_err(|error| format!("invalid public key: {error}"))?;
    Ok(bytes)
}

fn storage_id_bytes(key: &ResourceKey) -> [u8; 32] {
    let mut hash = Blake2b512::new();
    hash.update((key.app_id.len() as u64).to_be_bytes());
    hash.update(key.app_id.as_bytes());
    hash.update((key.resource_id.len() as u64).to_be_bytes());
    hash.update(key.resource_id.as_bytes());
    let digest = hash.finalize();
    let mut storage_id = [0_u8; 32];
    storage_id.copy_from_slice(&digest[..32]);
    storage_id
}

fn storage_id(key: &ResourceKey) -> String {
    hex::encode(storage_id_bytes(key))
}

fn stable_mutation_id_parts(key: &ResourceKey, index: u64, payload_parts: &[&[u8]]) -> String {
    let mut hash = Blake2b512::new();
    hash.update(storage_id(key));
    hash.update(index.to_be_bytes());
    for payload in payload_parts {
        hash.update(payload);
    }
    hex::encode(&hash.finalize()[..32])
}

fn stable_mutation_id(key: &ResourceKey, index: u64, payload: &[u8]) -> String {
    stable_mutation_id_parts(key, index, &[payload])
}

const CORE_ENTRY_MAGIC: &[u8; 6] = b"CTOP1\0";

fn encode_core_entry(mutation_id: &str, payload: &[u8]) -> Result<Vec<u8>, String> {
    let id = mutation_id.as_bytes();
    let id_len = u16::try_from(id.len()).map_err(|_| "core mutation id is too long".to_string())?;
    let mut out = Vec::with_capacity(CORE_ENTRY_MAGIC.len() + 2 + id.len() + payload.len());
    out.extend_from_slice(CORE_ENTRY_MAGIC);
    out.extend_from_slice(&id_len.to_be_bytes());
    out.extend_from_slice(id);
    out.extend_from_slice(payload);
    Ok(out)
}

fn core_entry_header<'a>(key: &ResourceKey, stored: &'a [u8]) -> Option<(&'a str, usize)> {
    if stored.len() < CORE_ENTRY_MAGIC.len() + 2 || !stored.starts_with(CORE_ENTRY_MAGIC) {
        return None;
    }
    let offset = CORE_ENTRY_MAGIC.len();
    let id_len = u16::from_be_bytes([stored[offset], stored[offset + 1]]) as usize;
    let id_start = offset + 2;
    let id_end = id_start.checked_add(id_len)?;
    if id_end > stored.len() {
        return None;
    }
    let id = std::str::from_utf8(&stored[id_start..id_end]).ok()?;
    valid_resource_mutation_id(id, &storage_id(key)).then_some((id, id_end))
}

fn decode_core_entry_id_ref<'a>(key: &ResourceKey, index: u64, stored: &'a [u8]) -> Cow<'a, str> {
    core_entry_header(key, stored)
        .map(|(id, _)| Cow::Borrowed(id))
        .unwrap_or_else(|| Cow::Owned(stable_mutation_id(key, index, stored)))
}

fn decode_core_entry_ref<'a>(
    key: &ResourceKey,
    index: u64,
    stored: &'a [u8],
) -> (Cow<'a, str>, &'a [u8]) {
    if let Some((id, payload_start)) = core_entry_header(key, stored) {
        return (Cow::Borrowed(id), &stored[payload_start..]);
    }
    (Cow::Owned(stable_mutation_id(key, index, stored)), stored)
}

fn decode_core_entry_owned(
    key: &ResourceKey,
    index: u64,
    mut stored: Vec<u8>,
) -> (String, Vec<u8>) {
    if let Some((id, payload_start)) = core_entry_header(key, &stored) {
        let id = id.to_string();
        let payload_len = stored.len() - payload_start;
        stored.copy_within(payload_start.., 0);
        stored.truncate(payload_len);
        return (id, stored);
    }
    (stable_mutation_id(key, index, &stored), stored)
}

fn account_entity_section_may_change<I>(
    section_revision: &str,
    current_section_revision: &str,
    incoming_revisions: &BTreeMap<String, String>,
    incoming_tombstones: &BTreeMap<String, String>,
    local_revisions: &BTreeMap<String, String>,
    local_tombstones: &BTreeMap<String, String>,
    incoming_ids: I,
) -> bool
where
    I: IntoIterator<Item = String>,
{
    if (!section_revision.is_empty()
        && revision_is_newer(section_revision, current_section_revision))
        || incoming_revisions.iter().any(|(id, revision)| {
            revision_is_newer(
                revision,
                local_revisions.get(id).map(String::as_str).unwrap_or(""),
            ) && revision_is_newer(
                revision,
                local_tombstones.get(id).map(String::as_str).unwrap_or(""),
            )
        })
        || incoming_tombstones.iter().any(|(id, revision)| {
            revision_is_newer(
                revision,
                local_revisions.get(id).map(String::as_str).unwrap_or(""),
            ) && revision_is_newer(
                revision,
                local_tombstones.get(id).map(String::as_str).unwrap_or(""),
            )
        })
    {
        return true;
    }
    if section_revision.is_empty() {
        return false;
    }
    incoming_ids.into_iter().any(|id| {
        !incoming_revisions.contains_key(&id)
            && revision_is_newer(
                section_revision,
                local_revisions.get(&id).map(String::as_str).unwrap_or(""),
            )
            && revision_is_newer(
                section_revision,
                local_tombstones.get(&id).map(String::as_str).unwrap_or(""),
            )
    })
}

fn account_sync_revision_wins(
    revision: &str,
    id: &str,
    local_revisions: &BTreeMap<String, String>,
    local_tombstones: &BTreeMap<String, String>,
) -> bool {
    !revision.is_empty()
        && revision_is_newer(
            revision,
            local_revisions.get(id).map(String::as_str).unwrap_or(""),
        )
        && revision_is_newer(
            revision,
            local_tombstones.get(id).map(String::as_str).unwrap_or(""),
        )
}

#[allow(clippy::too_many_arguments)]
fn account_sync_touched_vec_entities<T, F>(
    changed: bool,
    local: &[T],
    incoming: &[T],
    incoming_revisions: &BTreeMap<String, String>,
    incoming_tombstones: &BTreeMap<String, String>,
    local_revisions: &BTreeMap<String, String>,
    local_tombstones: &BTreeMap<String, String>,
    section_revision: &str,
    key: F,
) -> BTreeSet<String>
where
    F: for<'a> Fn(&'a T) -> Cow<'a, str>,
{
    if !changed {
        return BTreeSet::new();
    }
    let explicit_metadata = !incoming_revisions.is_empty() || !incoming_tombstones.is_empty();
    if !explicit_metadata {
        // Legacy frames are whole-section snapshots. Keep conservative rollback
        // coverage because they may imply deletion of any local entity.
        return local
            .iter()
            .map(|item| key(item).into_owned())
            .chain(incoming.iter().map(|item| key(item).into_owned()))
            .collect();
    }

    let mut ids = BTreeSet::new();
    for item in incoming {
        let id = key(item);
        let revision = incoming_revisions
            .get(id.as_ref())
            .map(String::as_str)
            .unwrap_or(section_revision);
        if account_sync_revision_wins(revision, id.as_ref(), local_revisions, local_tombstones) {
            ids.insert(id.into_owned());
        }
    }
    for (id, revision) in incoming_tombstones {
        if account_sync_revision_wins(revision, id, local_revisions, local_tombstones) {
            ids.insert(id.clone());
        }
    }
    ids
}

#[allow(clippy::too_many_arguments)]
fn account_sync_touched_map_entities<V>(
    changed: bool,
    local: &BTreeMap<String, V>,
    incoming: &BTreeMap<String, V>,
    incoming_revisions: &BTreeMap<String, String>,
    incoming_tombstones: &BTreeMap<String, String>,
    local_revisions: &BTreeMap<String, String>,
    local_tombstones: &BTreeMap<String, String>,
    section_revision: &str,
) -> BTreeSet<String> {
    if !changed {
        return BTreeSet::new();
    }
    let explicit_metadata = !incoming_revisions.is_empty() || !incoming_tombstones.is_empty();
    if !explicit_metadata {
        return local
            .keys()
            .cloned()
            .chain(incoming.keys().cloned())
            .collect();
    }

    let mut ids = BTreeSet::new();
    for id in incoming.keys() {
        let revision = incoming_revisions
            .get(id)
            .map(String::as_str)
            .unwrap_or(section_revision);
        if account_sync_revision_wins(revision, id, local_revisions, local_tombstones) {
            ids.insert(id.clone());
        }
    }
    for (id, revision) in incoming_tombstones {
        if account_sync_revision_wins(revision, id, local_revisions, local_tombstones) {
            ids.insert(id.clone());
        }
    }
    ids
}

#[allow(clippy::too_many_arguments)]
fn account_state_sync_touched_entities(
    state: &ServiceState,
    mask: AccountStateSyncChangeMask,
    effective: &AccountStateRevisions,
    entities: &AccountEntityRevisions,
    apps: &[AppRecord],
    resources: &[ResourceRecord],
    resource_owners: &BTreeMap<String, String>,
    people: &[AccountRecord],
    connection_requests: &[ConnectionRequestRecord],
    pending_connection_decisions: &BTreeMap<String, bool>,
    pending_disconnects: &BTreeMap<String, String>,
    tunnels: &[TunnelRecord],
) -> AccountSyncTouchedEntities {
    let apps = account_sync_touched_vec_entities(
        mask.apps,
        &state.apps,
        apps,
        &entities.apps,
        &entities.app_tombstones,
        &state.account_entity_revisions.apps,
        &state.account_entity_revisions.app_tombstones,
        &effective.apps,
        |item| Cow::Borrowed(item.id.as_str()),
    );
    let resources = account_sync_touched_vec_entities(
        mask.resources,
        &state.resources,
        resources,
        &entities.resources,
        &entities.resource_tombstones,
        &state.account_entity_revisions.resources,
        &state.account_entity_revisions.resource_tombstones,
        &effective.resources,
        |item| Cow::Owned(resource_entity_id(&item.key)),
    );
    let resource_owners = if mask.resource_owners {
        let local_live_resources = borrowed_resource_entities(&state.resources);
        state
            .resource_owners
            .keys()
            .filter(|entity_id| {
                !resource_entity_is_live(entity_id, &local_live_resources)
                    || resources.contains(*entity_id)
            })
            .cloned()
            .chain(
                resource_owners
                    .keys()
                    .filter(|entity_id| !state.resource_owners.contains_key(*entity_id))
                    .cloned(),
            )
            .collect()
    } else {
        BTreeSet::new()
    };
    let people = account_sync_touched_vec_entities(
        mask.people,
        &state.people,
        people,
        &entities.people,
        &entities.people_tombstones,
        &state.account_entity_revisions.people,
        &state.account_entity_revisions.people_tombstones,
        &effective.people,
        |item| Cow::Borrowed(item.public_key.as_str()),
    );
    let connection_requests = account_sync_touched_vec_entities(
        mask.connection_requests,
        &state.connection_requests,
        connection_requests,
        &entities.connection_requests,
        &entities.connection_request_tombstones,
        &state.account_entity_revisions.connection_requests,
        &state.account_entity_revisions.connection_request_tombstones,
        &effective.connection_requests,
        |item| Cow::Owned(connection_request_entity_id(item)),
    );
    let pending_connection_decisions = account_sync_touched_map_entities(
        mask.pending_connection_decisions,
        &state.pending_connection_decisions,
        pending_connection_decisions,
        &entities.pending_connection_decisions,
        &entities.pending_connection_decision_tombstones,
        &state.account_entity_revisions.pending_connection_decisions,
        &state
            .account_entity_revisions
            .pending_connection_decision_tombstones,
        &effective.pending_connection_decisions,
    );
    let pending_disconnects = account_sync_touched_map_entities(
        mask.pending_disconnects,
        &state.pending_disconnects,
        pending_disconnects,
        &entities.pending_disconnects,
        &entities.pending_disconnect_tombstones,
        &state.account_entity_revisions.pending_disconnects,
        &state.account_entity_revisions.pending_disconnect_tombstones,
        &effective.pending_disconnects,
    );
    let tunnels = account_sync_touched_vec_entities(
        mask.tunnels,
        &state.tunnels,
        tunnels,
        &entities.tunnels,
        &entities.tunnel_tombstones,
        &state.account_entity_revisions.tunnels,
        &state.account_entity_revisions.tunnel_tombstones,
        &effective.tunnels,
        |item| Cow::Owned(tunnel_entity_id(item)),
    );

    AccountSyncTouchedEntities {
        apps,
        resources,
        resource_owners,
        people,
        connection_requests,
        pending_connection_decisions,
        pending_disconnects,
        tunnels,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "parameters intentionally mirror the account-state sync sections for allocation-free comparison"
)]
fn account_state_sync_change_mask(
    state: &ServiceState,
    effective: &AccountStateRevisions,
    entities: &AccountEntityRevisions,
    apps: &[AppRecord],
    resources: &[ResourceRecord],
    resource_owners: &BTreeMap<String, String>,
    people: &[AccountRecord],
    connection_requests: &[ConnectionRequestRecord],
    pending_connection_decisions: &BTreeMap<String, bool>,
    pending_disconnects: &BTreeMap<String, String>,
    tunnels: &[TunnelRecord],
) -> AccountStateSyncChangeMask {
    let local_sections = &state.account_state_revisions;
    let local_entities = &state.account_entity_revisions;
    let apps = account_entity_section_may_change(
        &effective.apps,
        &local_sections.apps,
        &entities.apps,
        &entities.app_tombstones,
        &local_entities.apps,
        &local_entities.app_tombstones,
        apps.iter().map(|item| item.id.clone()),
    );
    let resources = account_entity_section_may_change(
        &effective.resources,
        &local_sections.resources,
        &entities.resources,
        &entities.resource_tombstones,
        &local_entities.resources,
        &local_entities.resource_tombstones,
        resources.iter().map(|item| resource_entity_id(&item.key)),
    );
    let people = account_entity_section_may_change(
        &effective.people,
        &local_sections.people,
        &entities.people,
        &entities.people_tombstones,
        &local_entities.people,
        &local_entities.people_tombstones,
        people.iter().map(|item| item.public_key.clone()),
    );
    let connection_requests = account_entity_section_may_change(
        &effective.connection_requests,
        &local_sections.connection_requests,
        &entities.connection_requests,
        &entities.connection_request_tombstones,
        &local_entities.connection_requests,
        &local_entities.connection_request_tombstones,
        connection_requests.iter().map(connection_request_entity_id),
    );
    let pending_connection_decisions = account_entity_section_may_change(
        &effective.pending_connection_decisions,
        &local_sections.pending_connection_decisions,
        &entities.pending_connection_decisions,
        &entities.pending_connection_decision_tombstones,
        &local_entities.pending_connection_decisions,
        &local_entities.pending_connection_decision_tombstones,
        pending_connection_decisions.keys().cloned(),
    );
    let pending_disconnects = account_entity_section_may_change(
        &effective.pending_disconnects,
        &local_sections.pending_disconnects,
        &entities.pending_disconnects,
        &entities.pending_disconnect_tombstones,
        &local_entities.pending_disconnects,
        &local_entities.pending_disconnect_tombstones,
        pending_disconnects.keys().cloned(),
    );
    let tunnels = account_entity_section_may_change(
        &effective.tunnels,
        &local_sections.tunnels,
        &entities.tunnels,
        &entities.tunnel_tombstones,
        &local_entities.tunnels,
        &local_entities.tunnel_tombstones,
        tunnels.iter().map(tunnel_entity_id),
    );

    let live_resources = borrowed_resource_entities(&state.resources);
    let resource_owners_may_change = resources
        || state
            .resource_owners
            .keys()
            .any(|entity_id| !resource_entity_is_live(entity_id, &live_resources))
        || resource_owners.iter().any(|(entity_id, owner)| {
            resource_entity_is_live(entity_id, &live_resources)
                && validate_public_key(owner).is_ok()
                && !state.resource_owners.contains_key(entity_id)
        });

    AccountStateSyncChangeMask {
        connection_policy: !effective.connection_policy.is_empty()
            && revision_is_newer(
                &effective.connection_policy,
                &local_sections.connection_policy,
            ),
        apps,
        resources,
        resource_owners: resource_owners_may_change,
        people,
        connection_requests,
        pending_connection_decisions,
        pending_disconnects,
        tunnels,
    }
}

impl AccountStateRevisions {
    fn all_revisions(&self) -> impl Iterator<Item = &str> {
        [
            self.connection_policy.as_str(),
            self.apps.as_str(),
            self.resources.as_str(),
            self.people.as_str(),
            self.connection_requests.as_str(),
            self.pending_connection_decisions.as_str(),
            self.pending_disconnects.as_str(),
            self.tunnels.as_str(),
        ]
        .into_iter()
        .filter(|revision| !revision.is_empty())
    }

    fn with_legacy_fallback(mut self, legacy: &str) -> Self {
        if legacy.is_empty() {
            return self;
        }
        for revision in [
            &mut self.connection_policy,
            &mut self.apps,
            &mut self.resources,
            &mut self.people,
            &mut self.connection_requests,
            &mut self.pending_connection_decisions,
            &mut self.pending_disconnects,
            &mut self.tunnels,
        ] {
            if revision.is_empty() {
                *revision = legacy.to_string();
            }
        }
        self
    }
}

impl AccountEntityRevisions {
    fn all_revisions(&self) -> impl Iterator<Item = &str> {
        self.apps
            .values()
            .chain(self.app_tombstones.values())
            .chain(self.resources.values())
            .chain(self.resource_tombstones.values())
            .chain(self.people.values())
            .chain(self.people_tombstones.values())
            .chain(self.connection_requests.values())
            .chain(self.connection_request_tombstones.values())
            .chain(self.pending_connection_decisions.values())
            .chain(self.pending_connection_decision_tombstones.values())
            .chain(self.pending_disconnects.values())
            .chain(self.pending_disconnect_tombstones.values())
            .chain(self.tunnels.values())
            .chain(self.tunnel_tombstones.values())
            .map(String::as_str)
            .filter(|revision| !revision.is_empty())
    }
}

fn resource_entity_id(key: &ResourceKey) -> String {
    format!("{}:{}{}", key.app_id.len(), key.app_id, key.resource_id)
}

fn resource_entity_parts(entity_id: &str) -> Option<(&str, &str)> {
    let (app_len, rest) = entity_id.split_once(':')?;
    if app_len.is_empty()
        || (app_len.len() > 1 && app_len.starts_with('0'))
        || !app_len.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let app_len = app_len.parse::<usize>().ok()?;
    if app_len > rest.len() || !rest.is_char_boundary(app_len) {
        return None;
    }
    Some((&rest[..app_len], &rest[app_len..]))
}

fn borrowed_resource_entities(resources: &[ResourceRecord]) -> HashSet<(&str, &str)> {
    resources
        .iter()
        .map(|resource| {
            (
                resource.key.app_id.as_str(),
                resource.key.resource_id.as_str(),
            )
        })
        .collect()
}

fn resource_entity_is_live(entity_id: &str, resources: &HashSet<(&str, &str)>) -> bool {
    resource_entity_parts(entity_id).is_some_and(|parts| resources.contains(&parts))
}

fn connection_request_entity_id(request: &ConnectionRequestRecord) -> String {
    format!(
        "{}:{}",
        if request.incoming { "in" } else { "out" },
        request.public_key
    )
}

fn tunnel_entity_id(tunnel: &TunnelRecord) -> String {
    format!(
        "{}:{}{}",
        tunnel.owner_app.len(),
        tunnel.owner_app,
        tunnel.id
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "generic merge inputs keep revision and tombstone maps borrowed instead of packaging or cloning them"
)]
fn merge_account_entities<T, F>(
    local: &mut Vec<T>,
    incoming: Vec<T>,
    local_revisions: &mut BTreeMap<String, String>,
    local_tombstones: &mut BTreeMap<String, String>,
    incoming_revisions: &BTreeMap<String, String>,
    incoming_tombstones: &BTreeMap<String, String>,
    section_revision: &str,
    current_section_revision: &str,
    key: F,
) -> bool
where
    T: PartialEq,
    F: for<'a> Fn(&'a T) -> Cow<'a, str>,
{
    let explicit_metadata = !incoming_revisions.is_empty() || !incoming_tombstones.is_empty();
    if !explicit_metadata && !revision_is_newer(section_revision, current_section_revision) {
        return false;
    }
    let mut changed = false;
    // Modern entity-aware merges preserve the relative order of pre-existing
    // records. That lets persistence-failure rollback restore an old noncanonical
    // vector from touched records plus their original indices, without retaining a
    // second full ID-order vector. Canonical vectors stay canonical because new
    // entities are inserted at their sorted position.
    let local_was_sorted = explicit_metadata
        && local.windows(2).all(|pair| {
            let left = key(&pair[0]);
            let right = key(&pair[1]);
            left.as_ref() <= right.as_ref()
        });
    // Legacy snapshots need membership for implied deletions. Keep the keys in one
    // sorted vector instead of a node-allocating tree. Modern entity-aware frames
    // stream incoming values and allocate no full active-key index here.
    let incoming_keys = (!explicit_metadata).then(|| {
        let mut keys = incoming
            .iter()
            .map(|item| key(item).into_owned())
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys
    });

    for item in incoming {
        let id = key(&item);
        let revision = incoming_revisions
            .get(id.as_ref())
            .map(String::as_str)
            .unwrap_or(section_revision);
        if revision.is_empty() {
            continue;
        }
        let current_revision = local_revisions
            .get(id.as_ref())
            .map(String::as_str)
            .unwrap_or("");
        let tombstone_revision = local_tombstones
            .get(id.as_ref())
            .map(String::as_str)
            .unwrap_or("");
        if !revision_is_newer(revision, current_revision)
            || !revision_is_newer(revision, tombstone_revision)
        {
            continue;
        }
        // Accepted entities need an owned revision-map key anyway. Take ownership
        // once here so the incoming record can move into the local vector.
        let id = id.into_owned();
        if local_was_sorted {
            match local.binary_search_by(|current| key(current).as_ref().cmp(id.as_str())) {
                Ok(index) if local[index] != item => local[index] = item,
                Err(index) => local.insert(index, item),
                _ => {}
            }
        } else {
            match local
                .iter_mut()
                .find(|current| key(current).as_ref() == id.as_str())
            {
                Some(current) if *current != item => *current = item,
                None => local.push(item),
                _ => {}
            }
        }
        local_tombstones.remove(&id);
        local_revisions.insert(id, revision.to_string());
        changed = true;
    }

    let accepted_tombstones = incoming_tombstones
        .iter()
        .filter(|(id, revision)| {
            let current_revision = local_revisions.get(*id).map(String::as_str).unwrap_or("");
            let tombstone_revision = local_tombstones.get(*id).map(String::as_str).unwrap_or("");
            revision_is_newer(revision, current_revision)
                && revision_is_newer(revision, tombstone_revision)
        })
        .collect::<Vec<_>>();
    if !accepted_tombstones.is_empty() {
        // incoming_tombstones is a BTreeMap, so accepted entries stay sorted.
        // Binary-search that borrowed list rather than allocating another removal set.
        local.retain(|item| {
            let id = key(item);
            accepted_tombstones
                .binary_search_by(|(candidate, _)| candidate.as_str().cmp(id.as_ref()))
                .is_err()
        });
        for (id, revision) in accepted_tombstones {
            local_revisions.remove(id);
            local_tombstones.insert(id.clone(), revision.clone());
        }
        changed = true;
    }

    if let Some(incoming_keys) = incoming_keys.as_ref()
        && !section_revision.is_empty()
    {
        let stale_ids = local
            .iter()
            .map(&key)
            .filter(|id| {
                incoming_keys
                    .binary_search_by(|candidate| candidate.as_str().cmp(id.as_ref()))
                    .is_err()
            })
            .filter(|id| {
                let current = local_revisions
                    .get(id.as_ref())
                    .map(String::as_str)
                    .unwrap_or("");
                revision_is_newer(section_revision, current)
            })
            .map(Cow::into_owned)
            .collect::<Vec<_>>();
        if !stale_ids.is_empty() {
            let mut stale_ids = stale_ids;
            stale_ids.sort_unstable();
            local.retain(|item| {
                let id = key(item);
                stale_ids
                    .binary_search_by(|candidate| candidate.as_str().cmp(id.as_ref()))
                    .is_err()
            });
            for id in stale_ids {
                local_revisions.remove(&id);
                local_tombstones.insert(id, section_revision.to_string());
            }
            changed = true;
        }
    }

    if !explicit_metadata {
        local.sort_by(|left, right| key(left).as_ref().cmp(key(right).as_ref()));
    }
    changed
}

#[expect(
    clippy::too_many_arguments,
    reason = "generic map merge keeps revision and tombstone maps borrowed instead of packaging or cloning them"
)]
fn merge_account_map_entities<V>(
    local: &mut BTreeMap<String, V>,
    incoming: BTreeMap<String, V>,
    local_revisions: &mut BTreeMap<String, String>,
    local_tombstones: &mut BTreeMap<String, String>,
    incoming_revisions: &BTreeMap<String, String>,
    incoming_tombstones: &BTreeMap<String, String>,
    section_revision: &str,
    current_section_revision: &str,
) -> bool
where
    V: PartialEq,
{
    let explicit_metadata = !incoming_revisions.is_empty() || !incoming_tombstones.is_empty();
    if !explicit_metadata && !revision_is_newer(section_revision, current_section_revision) {
        return false;
    }
    // Legacy whole-section frames can test membership against the owned incoming
    // map before it is consumed. Retain only IDs that are actually deleted.
    let stale_ids = if !explicit_metadata && !section_revision.is_empty() {
        local
            .keys()
            .filter(|id| !incoming.contains_key(*id))
            .filter(|id| {
                let current = local_revisions.get(*id).map(String::as_str).unwrap_or("");
                revision_is_newer(section_revision, current)
            })
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let mut changed = false;
    for (id, value) in incoming {
        let revision = incoming_revisions
            .get(&id)
            .map(String::as_str)
            .unwrap_or(section_revision);
        if revision.is_empty() {
            continue;
        }
        let current_revision = local_revisions.get(&id).map(String::as_str).unwrap_or("");
        let tombstone_revision = local_tombstones.get(&id).map(String::as_str).unwrap_or("");
        if revision_is_newer(revision, current_revision)
            && revision_is_newer(revision, tombstone_revision)
        {
            local.insert(id.clone(), value);
            changed = true;
            local_revisions.insert(id.clone(), revision.to_string());
            local_tombstones.remove(&id);
        }
    }
    for (id, revision) in incoming_tombstones {
        let current_revision = local_revisions.get(id).map(String::as_str).unwrap_or("");
        let tombstone_revision = local_tombstones.get(id).map(String::as_str).unwrap_or("");
        if revision_is_newer(revision, current_revision)
            && revision_is_newer(revision, tombstone_revision)
        {
            local.remove(id);
            changed = true;
            local_revisions.remove(id);
            local_tombstones.insert(id.clone(), revision.clone());
        }
    }
    for id in stale_ids {
        local.remove(&id);
        local_revisions.remove(&id);
        local_tombstones.insert(id, section_revision.to_string());
        changed = true;
    }
    changed
}

fn resource_state_fingerprint(state: &ServiceState) -> String {
    state_fingerprint(&(&state.resources, &state.resource_owners))
}

fn preflight_resource_account_state(
    state: &mut ServiceState,
    resource: Option<&ResourceRecord>,
    missing_owner: Option<&(String, String)>,
) -> Result<(), String> {
    let revision_mask = AccountStateSyncChangeMask {
        resources: resource.is_some(),
        resource_owners: missing_owner.is_some(),
        ..Default::default()
    };
    if !revision_mask.any() {
        return Ok(());
    }

    // Preflight against the actual account state so unrelated account sections
    // remain borrowed rather than cloned into a projection. Only resource
    // revision metadata is copied for rollback, and the temporary data changes
    // are removed before returning.
    let mut revision_rollback = AccountRevisionRollback::snapshot(state, revision_mask);
    if let Some(resource) = resource {
        debug_assert!(state.resources.iter().all(|item| item.key != resource.key));
        state.resources.push(resource.clone());
    }
    if let Some((entity_id, owner)) = missing_owner {
        debug_assert!(!state.resource_owners.contains_key(entity_id));
        state
            .resource_owners
            .insert(entity_id.clone(), owner.clone());
    }

    let result =
        prepare_account_state_revision_scoped(state, &mut revision_rollback, revision_mask)
            .map(|_| ());

    if let Some((entity_id, _)) = missing_owner {
        state.resource_owners.remove(entity_id);
    }
    if let Some(resource) = resource {
        let removed = state.resources.pop();
        debug_assert!(
            removed
                .as_ref()
                .is_some_and(|item| item.key == resource.key)
        );
    }
    revision_rollback.restore(state);
    result
}

struct Sha256Writer(Sha256);

impl Write for Sha256Writer {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.update(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn state_fingerprint<T: Serialize>(value: &T) -> String {
    let mut writer = Sha256Writer(Sha256::new());
    if serde_json::to_writer(&mut writer, value).is_err() {
        return String::new();
    }
    hex::encode(writer.0.finalize())
}

struct EntityRevisionPlan {
    removed: Vec<String>,
    missing_revisions: Vec<String>,
    changed: Vec<(String, String)>,
}

fn plan_entity_revision_set<'a>(
    current: impl IntoIterator<Item = (Cow<'a, str>, String)>,
    fingerprints: &BTreeMap<String, String>,
    revisions: &BTreeMap<String, String>,
    tombstones: &BTreeMap<String, String>,
) -> Result<EntityRevisionPlan, String> {
    let mut current_ids = HashSet::new();
    let mut missing_revisions = Vec::new();
    let mut changed = Vec::new();
    let mut resurrected = 0_usize;

    for (id, fingerprint) in current {
        let fingerprint_unchanged = fingerprints.get(id.as_ref()) == Some(&fingerprint);
        if fingerprint_unchanged {
            if !revisions.contains_key(id.as_ref()) {
                missing_revisions.push(id.to_string());
            }
        } else {
            if !fingerprints.contains_key(id.as_ref()) && tombstones.contains_key(id.as_ref()) {
                resurrected += 1;
            }
            changed.push((id.to_string(), fingerprint));
        }
        current_ids.insert(id);
    }

    let removed = fingerprints
        .keys()
        .filter(|id| !current_ids.contains(id.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    missing_revisions.sort();
    changed.sort_by(|left, right| left.0.cmp(&right.0));
    let new_tombstones = removed
        .iter()
        .filter(|id| !tombstones.contains_key(*id))
        .count();
    let projected_tombstones = tombstones
        .len()
        .saturating_sub(resurrected)
        .saturating_add(new_tombstones);
    if projected_tombstones > MAX_REPLICATION_TOMBSTONES {
        return Err("account entity tombstone limit reached".into());
    }

    Ok(EntityRevisionPlan {
        removed,
        missing_revisions,
        changed,
    })
}

fn apply_entity_revision_plan(
    state: &mut ServiceState,
    plan: EntityRevisionPlan,
    fingerprints: &mut BTreeMap<String, String>,
    revisions: &mut BTreeMap<String, String>,
    tombstones: &mut BTreeMap<String, String>,
    section_revision: &str,
    mut rollback: Option<&mut AccountEntityMetadataRollback>,
) -> Result<bool, String> {
    let mut changed_any = false;
    for id in plan.removed {
        let revision = next_state_revision(state)?;
        if let Some(rollback) = rollback.as_deref_mut() {
            rollback.snapshot_entry(&id, revisions, tombstones, fingerprints);
        }
        fingerprints.remove(&id);
        revisions.remove(&id);
        tombstones.insert(id, revision);
        changed_any = true;
    }

    for id in plan.missing_revisions {
        let revision = if section_revision.is_empty() {
            next_state_revision(state)?
        } else {
            section_revision.to_string()
        };
        if let Some(rollback) = rollback.as_deref_mut() {
            rollback.snapshot_entry(&id, revisions, tombstones, fingerprints);
        }
        revisions.insert(id, revision);
        changed_any = true;
    }

    for (id, fingerprint) in plan.changed {
        let revision = next_state_revision(state)?;
        if let Some(rollback) = rollback.as_deref_mut() {
            rollback.snapshot_entry(&id, revisions, tombstones, fingerprints);
        }
        revisions.insert(id.clone(), revision);
        tombstones.remove(&id);
        fingerprints.insert(id, fingerprint);
        changed_any = true;
    }
    Ok(changed_any)
}

fn refresh_account_entity_fingerprints_touched(
    state: &mut ServiceState,
    touched: &AccountSyncTouchedEntities,
) {
    {
        let ServiceState {
            apps,
            account_entity_fingerprints,
            ..
        } = state;
        for id in &touched.apps {
            account_entity_fingerprints.apps.remove(id);
        }
        for item in apps
            .iter()
            .filter(|item| touched.apps.contains(item.id.as_str()))
        {
            account_entity_fingerprints
                .apps
                .insert(item.id.clone(), state_fingerprint(item));
        }
    }

    {
        let ServiceState {
            resources,
            account_entity_fingerprints,
            ..
        } = state;
        for id in &touched.resources {
            account_entity_fingerprints.resources.remove(id);
        }
        for item in resources.iter() {
            let id = resource_entity_id(&item.key);
            if touched.resources.contains(&id) {
                account_entity_fingerprints
                    .resources
                    .insert(id, state_fingerprint(item));
            }
        }
    }

    {
        let ServiceState {
            people,
            account_entity_fingerprints,
            ..
        } = state;
        for id in &touched.people {
            account_entity_fingerprints.people.remove(id);
        }
        for item in people
            .iter()
            .filter(|item| touched.people.contains(item.public_key.as_str()))
        {
            account_entity_fingerprints
                .people
                .insert(item.public_key.clone(), state_fingerprint(item));
        }
    }

    {
        let ServiceState {
            connection_requests,
            account_entity_fingerprints,
            ..
        } = state;
        for id in &touched.connection_requests {
            account_entity_fingerprints.connection_requests.remove(id);
        }
        for item in connection_requests.iter() {
            let id = connection_request_entity_id(item);
            if touched.connection_requests.contains(&id) {
                account_entity_fingerprints
                    .connection_requests
                    .insert(id, state_fingerprint(item));
            }
        }
    }

    for id in &touched.pending_connection_decisions {
        match state.pending_connection_decisions.get(id) {
            Some(value) => {
                state
                    .account_entity_fingerprints
                    .pending_connection_decisions
                    .insert(id.clone(), state_fingerprint(value));
            }
            None => {
                state
                    .account_entity_fingerprints
                    .pending_connection_decisions
                    .remove(id);
            }
        }
    }

    for id in &touched.pending_disconnects {
        match state.pending_disconnects.get(id) {
            Some(value) => {
                state
                    .account_entity_fingerprints
                    .pending_disconnects
                    .insert(id.clone(), state_fingerprint(value));
            }
            None => {
                state
                    .account_entity_fingerprints
                    .pending_disconnects
                    .remove(id);
            }
        }
    }

    {
        let ServiceState {
            tunnels,
            account_entity_fingerprints,
            ..
        } = state;
        for id in &touched.tunnels {
            account_entity_fingerprints.tunnels.remove(id);
        }
        for item in tunnels.iter() {
            let id = tunnel_entity_id(item);
            if touched.tunnels.contains(&id) {
                account_entity_fingerprints
                    .tunnels
                    .insert(id, state_fingerprint(item));
            }
        }
    }
}

#[cfg(test)]
fn refresh_account_entity_fingerprints(state: &mut ServiceState) {
    refresh_account_entity_fingerprints_scoped(
        state,
        AccountStateSyncChangeMask {
            apps: true,
            resources: true,
            people: true,
            connection_requests: true,
            pending_connection_decisions: true,
            pending_disconnects: true,
            tunnels: true,
            ..Default::default()
        },
    );
}

#[cfg(test)]
fn refresh_account_entity_fingerprints_scoped(
    state: &mut ServiceState,
    mask: AccountStateSyncChangeMask,
) {
    if mask.apps {
        state.account_entity_fingerprints.apps = state
            .apps
            .iter()
            .map(|item| (item.id.clone(), state_fingerprint(item)))
            .collect();
    }
    if mask.resources {
        state.account_entity_fingerprints.resources = state
            .resources
            .iter()
            .map(|item| (resource_entity_id(&item.key), state_fingerprint(item)))
            .collect();
    }
    if mask.people {
        state.account_entity_fingerprints.people = state
            .people
            .iter()
            .map(|item| (item.public_key.clone(), state_fingerprint(item)))
            .collect();
    }
    if mask.connection_requests {
        state.account_entity_fingerprints.connection_requests = state
            .connection_requests
            .iter()
            .map(|item| (connection_request_entity_id(item), state_fingerprint(item)))
            .collect();
    }
    if mask.pending_connection_decisions {
        state
            .account_entity_fingerprints
            .pending_connection_decisions = state
            .pending_connection_decisions
            .iter()
            .map(|(id, value)| (id.clone(), state_fingerprint(value)))
            .collect();
    }
    if mask.pending_disconnects {
        state.account_entity_fingerprints.pending_disconnects = state
            .pending_disconnects
            .iter()
            .map(|(id, value)| (id.clone(), state_fingerprint(value)))
            .collect();
    }
    if mask.tunnels {
        state.account_entity_fingerprints.tunnels = state
            .tunnels
            .iter()
            .map(|item| (tunnel_entity_id(item), state_fingerprint(item)))
            .collect();
    }
}

fn refresh_account_entity_revisions(state: &mut ServiceState) -> Result<bool, String> {
    refresh_account_entity_revisions_scoped(
        state,
        AccountStateSyncChangeMask {
            apps: true,
            resources: true,
            people: true,
            connection_requests: true,
            pending_connection_decisions: true,
            pending_disconnects: true,
            tunnels: true,
            ..Default::default()
        },
        None,
    )
}

fn refresh_account_state_revisions(state: &mut ServiceState) -> Result<bool, String> {
    let mut changed = false;
    macro_rules! refresh {
        ($field:ident) => {{
            let fingerprint = state_fingerprint(&state.$field);
            if fingerprint != state.account_state_fingerprints.$field {
                let revision = next_state_revision(state)?;
                state.account_state_revisions.$field = revision;
                state.account_state_fingerprints.$field = fingerprint;
                changed = true;
            }
        }};
    }
    refresh!(connection_policy);
    refresh!(apps);
    let resources_fingerprint = resource_state_fingerprint(state);
    if resources_fingerprint != state.account_state_fingerprints.resources {
        let revision = next_state_revision(state)?;
        state.account_state_revisions.resources = revision;
        state.account_state_fingerprints.resources = resources_fingerprint;
        changed = true;
    }
    refresh!(people);
    refresh!(connection_requests);
    refresh!(pending_connection_decisions);
    refresh!(pending_disconnects);
    refresh!(tunnels);
    Ok(changed)
}

fn refresh_account_state_revisions_scoped(
    state: &mut ServiceState,
    mask: AccountStateSyncChangeMask,
) -> Result<bool, String> {
    let mut changed = false;
    macro_rules! refresh {
        ($enabled:expr, $field:ident) => {
            if $enabled {
                let fingerprint = state_fingerprint(&state.$field);
                if fingerprint != state.account_state_fingerprints.$field {
                    let revision = next_state_revision(state)?;
                    state.account_state_revisions.$field = revision;
                    state.account_state_fingerprints.$field = fingerprint;
                    changed = true;
                }
            }
        };
    }

    refresh!(mask.connection_policy, connection_policy);
    refresh!(mask.apps, apps);
    if mask.resource_revision_changed() {
        let fingerprint = resource_state_fingerprint(state);
        if fingerprint != state.account_state_fingerprints.resources {
            let revision = next_state_revision(state)?;
            state.account_state_revisions.resources = revision;
            state.account_state_fingerprints.resources = fingerprint;
            changed = true;
        }
    }
    refresh!(mask.people, people);
    refresh!(mask.connection_requests, connection_requests);
    refresh!(
        mask.pending_connection_decisions,
        pending_connection_decisions
    );
    refresh!(mask.pending_disconnects, pending_disconnects);
    refresh!(mask.tunnels, tunnels);
    Ok(changed)
}

fn refresh_account_entity_revisions_scoped(
    state: &mut ServiceState,
    mask: AccountStateSyncChangeMask,
    mut rollback: Option<&mut AccountRevisionRollback>,
) -> Result<bool, String> {
    let mut changed = false;
    macro_rules! refresh_section {
        ($enabled:expr, $current:expr, $fingerprints:ident, $revisions:ident, $tombstones:ident, $section:ident, $rollback:ident) => {
            if $enabled {
                let mut fingerprints =
                    std::mem::take(&mut state.account_entity_fingerprints.$fingerprints);
                let mut revisions = std::mem::take(&mut state.account_entity_revisions.$revisions);
                let mut tombstones =
                    std::mem::take(&mut state.account_entity_revisions.$tombstones);
                let section = state.account_state_revisions.$section.clone();
                let plan =
                    plan_entity_revision_set($current, &fingerprints, &revisions, &tombstones);
                let entity_rollback = rollback
                    .as_deref_mut()
                    .map(|rollback| &mut rollback.$rollback);
                let result = plan.and_then(|plan| {
                    apply_entity_revision_plan(
                        state,
                        plan,
                        &mut fingerprints,
                        &mut revisions,
                        &mut tombstones,
                        &section,
                        entity_rollback,
                    )
                });
                state.account_entity_fingerprints.$fingerprints = fingerprints;
                state.account_entity_revisions.$revisions = revisions;
                state.account_entity_revisions.$tombstones = tombstones;
                changed |= result?;
            }
        };
    }

    refresh_section!(
        mask.apps,
        state
            .apps
            .iter()
            .map(|item| (Cow::Borrowed(item.id.as_str()), state_fingerprint(item))),
        apps,
        apps,
        app_tombstones,
        apps,
        apps
    );
    refresh_section!(
        mask.resources,
        state.resources.iter().map(|item| {
            (
                Cow::Owned(resource_entity_id(&item.key)),
                state_fingerprint(item),
            )
        }),
        resources,
        resources,
        resource_tombstones,
        resources,
        resources
    );
    refresh_section!(
        mask.people,
        state.people.iter().map(|item| {
            (
                Cow::Borrowed(item.public_key.as_str()),
                state_fingerprint(item),
            )
        }),
        people,
        people,
        people_tombstones,
        people,
        people
    );
    refresh_section!(
        mask.connection_requests,
        state.connection_requests.iter().map(|item| {
            (
                Cow::Owned(connection_request_entity_id(item)),
                state_fingerprint(item),
            )
        }),
        connection_requests,
        connection_requests,
        connection_request_tombstones,
        connection_requests,
        connection_requests
    );
    refresh_section!(
        mask.pending_connection_decisions,
        state
            .pending_connection_decisions
            .iter()
            .map(|(id, value)| { (Cow::Borrowed(id.as_str()), state_fingerprint(value)) }),
        pending_connection_decisions,
        pending_connection_decisions,
        pending_connection_decision_tombstones,
        pending_connection_decisions,
        pending_connection_decisions
    );
    refresh_section!(
        mask.pending_disconnects,
        state
            .pending_disconnects
            .iter()
            .map(|(id, value)| { (Cow::Borrowed(id.as_str()), state_fingerprint(value)) }),
        pending_disconnects,
        pending_disconnects,
        pending_disconnect_tombstones,
        pending_disconnects,
        pending_disconnects
    );
    refresh_section!(
        mask.tunnels,
        state
            .tunnels
            .iter()
            .map(|item| { (Cow::Owned(tunnel_entity_id(item)), state_fingerprint(item)) }),
        tunnels,
        tunnels,
        tunnel_tombstones,
        tunnels,
        tunnels
    );
    Ok(changed)
}

fn finish_account_state_revision(state: &mut ServiceState, changed: bool) -> Result<bool, String> {
    if !changed {
        ensure_account_state_frame_encodable(state)?;
        return Ok(false);
    }
    state.account_state_revision = next_state_revision(state)?;
    ensure_account_state_frame_encodable(state)?;
    Ok(true)
}

fn prepare_account_state_revision_in_place(state: &mut ServiceState) -> Result<bool, String> {
    let state_changed = refresh_account_state_revisions(state)?;
    let entity_changed = refresh_account_entity_revisions(state)?;
    finish_account_state_revision(state, state_changed || entity_changed)
}

fn prepare_account_state_revision_scoped(
    state: &mut ServiceState,
    previous: &mut AccountRevisionRollback,
    mask: AccountStateSyncChangeMask,
) -> Result<bool, String> {
    let result = (|| {
        let state_changed = refresh_account_state_revisions_scoped(state, mask)?;
        let entity_changed = refresh_account_entity_revisions_scoped(state, mask, Some(previous))?;
        finish_account_state_revision(state, state_changed || entity_changed)
    })();
    if let Err(error) = result {
        previous.restore_from(state);
        return Err(error);
    }
    result
}

fn ensure_account_state_frame_encodable(state: &ServiceState) -> Result<(), String> {
    serialized_size_with_limit(
        &AccountStateFrameRef::from_state(state),
        crate::net::MAX_PEER_FRAME_SIZE,
    )
    .map(|_| ())
    .map_err(|_| "account replication state exceeds the 16 MiB peer-frame limit".to_string())
}

fn next_group_revision(state: &mut ServiceState, group_id: &str) -> Result<String, String> {
    let previous = state
        .group_revision_sequences
        .get(group_id)
        .copied()
        .unwrap_or(0);
    let sequence = previous
        .checked_add(1)
        .ok_or_else(|| "group revision sequence exhausted".to_string())?;
    state
        .group_revision_sequences
        .insert(group_id.to_string(), sequence);
    let writer = if validate_public_key(&state.current_device_id).is_ok() {
        state.current_device_id.clone()
    } else {
        state.local_public_key.clone()
    };
    Ok(format!(
        "{:016x}{}{}",
        sequence,
        writer,
        hex::encode(rand::random::<[u8; 8]>())
    ))
}

fn advance_group_revision_clock(state: &mut ServiceState, group_id: &str, revision: &str) {
    if let Some(sequence) = mutation_sequence(revision) {
        let clock = state
            .group_revision_sequences
            .entry(group_id.to_string())
            .or_default();
        *clock = (*clock).max(sequence);
    }
}

fn next_state_revision(state: &mut ServiceState) -> Result<String, String> {
    state.next_mutation_sequence = state
        .next_mutation_sequence
        .checked_add(1)
        .ok_or_else(|| "state revision sequence exhausted".to_string())?;
    let writer = if validate_public_key(&state.current_device_id).is_ok() {
        state.current_device_id.clone()
    } else {
        state.local_public_key.clone()
    };
    Ok(format!(
        "{:016x}{}{}",
        state.next_mutation_sequence,
        writer,
        hex::encode(rand::random::<[u8; 8]>())
    ))
}

fn advance_revision_clock(state: &mut ServiceState, revision: &str) {
    if let Some(sequence) = mutation_sequence(revision) {
        state.next_mutation_sequence = state.next_mutation_sequence.max(sequence);
    }
}

fn revision_is_newer(incoming: &str, current: &str) -> bool {
    if incoming.is_empty() {
        return current.is_empty();
    }
    if current.is_empty() {
        return true;
    }
    mutation_is_newer(incoming, current)
}

fn mutation_sequence(id: &str) -> Option<u64> {
    let bytes = id.as_bytes();
    if !matches!(bytes.len(), 96 | 160) || !bytes.iter().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    std::str::from_utf8(&bytes[..16])
        .ok()
        .and_then(|prefix| u64::from_str_radix(prefix, 16).ok())
}

fn mutation_is_newer(incoming: &str, current: &str) -> bool {
    match (mutation_sequence(incoming), mutation_sequence(current)) {
        (Some(_), Some(_)) => incoming > current,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => incoming > current,
    }
}

fn allocate_resource_mutation_id(
    state: &mut ServiceState,
    resource: &ResourceKey,
) -> Result<String, String> {
    let resource_storage_id = storage_id(resource);
    let next_sequence = state
        .resource_mutation_sequences
        .get(&resource_storage_id)
        .copied()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| "resource mutation sequence exhausted".to_string())?;
    state
        .resource_mutation_sequences
        .insert(resource_storage_id.clone(), next_sequence);
    let writer = if validate_public_key(&state.current_device_id).is_ok() {
        state.current_device_id.clone()
    } else {
        state.local_public_key.clone()
    };
    Ok(format!(
        "{:016x}{}{}{}",
        next_sequence,
        writer,
        resource_storage_id,
        hex::encode(rand::random::<[u8; 8]>())
    ))
}

fn advance_resource_mutation_clock(
    state: &mut ServiceState,
    resource_storage_id: &str,
    mutation_id: &str,
) {
    if let Some(sequence) = mutation_sequence(mutation_id) {
        let clock = state
            .resource_mutation_sequences
            .entry(resource_storage_id.to_string())
            .or_default();
        *clock = (*clock).max(sequence);
    }
}

#[cfg(test)]
fn remember_resource_mutation(
    state: &mut ServiceState,
    resource_storage_id: &str,
    mutation_id: &str,
) {
    advance_resource_mutation_clock(state, resource_storage_id, mutation_id);
}

fn session_metadata_within_limits(metadata: &BTreeMap<String, String>) -> bool {
    if metadata.len() > MAX_SESSION_METADATA_ENTRIES {
        return false;
    }
    let mut total = 0usize;
    for (key, value) in metadata {
        if key.len() > MAX_SESSION_METADATA_KEY_BYTES
            || value.len() > MAX_SESSION_METADATA_VALUE_BYTES
        {
            return false;
        }
        let Some(next) = total
            .checked_add(key.len())
            .and_then(|size| size.checked_add(value.len()))
        else {
            return false;
        };
        total = next;
        if total > MAX_SESSION_METADATA_BYTES {
            return false;
        }
    }
    true
}

fn valid_session_record_shape(app_id: &str, session: &SessionRecord) -> bool {
    session.owner_app == app_id
        && validate_app_id(app_id)
        && !session.id.is_empty()
        && session.id.len() <= MAX_SESSION_ID_BYTES
        && validate_protocol(&session.protocol)
        && valid_target_shape(&session.target)
        && session_metadata_within_limits(&session.metadata)
}

fn valid_app_record_shape(app: &AppRecord) -> bool {
    validate_app_id(&app.id)
        && !app.display_name.trim().is_empty()
        && app.display_name.len() <= MAX_DISPLAY_NAME_BYTES
        && app.protocols.len() <= MAX_APP_PROTOCOLS
        && app
            .protocols
            .iter()
            .all(|protocol| validate_protocol(protocol))
}

fn valid_device_record_shape(device: &DeviceRecord) -> bool {
    validate_public_key(&device.id).is_ok()
        && !device.name.trim().is_empty()
        && device.name.len() <= MAX_DEVICE_NAME_BYTES
        && !device.platform.trim().is_empty()
        && device.platform.len() <= MAX_DEVICE_PLATFORM_BYTES
}

fn valid_device_records(devices: &[DeviceRecord]) -> bool {
    if devices.len() > MAX_ACCOUNT_DEVICES
        || devices
            .iter()
            .any(|device| !valid_device_record_shape(device))
    {
        return false;
    }
    let mut ids = HashSet::with_capacity(devices.len());
    devices.iter().all(|device| ids.insert(device.id.as_str()))
}

fn valid_device_pairing_request(request: &StoredDevicePairingRequest) -> bool {
    validate_public_key(&request.id).is_ok()
        && !request.device_name.trim().is_empty()
        && request.device_name.len() <= MAX_DEVICE_NAME_BYTES
        && !request.platform.trim().is_empty()
        && request.platform.len() <= MAX_DEVICE_PLATFORM_BYTES
        && request.requested_at <= request.expires_at
        && request.code_hash.len() == 64
        && request
            .code_hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
}

fn valid_account_record_shape(account: &AccountRecord) -> bool {
    validate_public_key(&account.public_key).is_ok()
        && account
            .display_name
            .as_ref()
            .is_none_or(|name| name.len() <= MAX_DISPLAY_NAME_BYTES)
}

fn valid_connection_request_record_shape(request: &ConnectionRequestRecord) -> bool {
    !request.id.is_empty()
        && request.id.len() <= 256
        && validate_public_key(&request.public_key).is_ok()
        && request
            .message
            .as_ref()
            .is_none_or(|message| message.len() <= MAX_CONNECTION_MESSAGE_BYTES)
}

fn valid_target_shape(target: &Target) -> bool {
    match target {
        Target::Account { public_key } => validate_public_key(public_key).is_ok(),
        Target::Group { group_id } => !group_id.is_empty() && group_id.len() <= 1024,
        Target::Device { device_id } => validate_public_key(device_id).is_ok(),
    }
}

fn valid_tunnel_record_shape(tunnel: &TunnelRecord) -> bool {
    validate_app_id(&tunnel.owner_app)
        && validate_resource_id(&tunnel.id)
        && !tunnel.display_name.trim().is_empty()
        && tunnel.display_name.len() <= MAX_DISPLAY_NAME_BYTES
        && !tunnel.host.trim().is_empty()
        && tunnel.host.len() <= MAX_TUNNEL_HOST_BYTES
        && tunnel.port != 0
        && tunnel.allowed.len() <= MAX_TUNNEL_ACL_TARGETS
        && tunnel.allowed.iter().all(valid_target_shape)
}

#[expect(
    clippy::too_many_arguments,
    reason = "the limit check streams borrowed active IDs and revision maps without building an intermediate state object"
)]
fn tombstone_union_within_limit<'a, L, I>(
    local_tombstones: &'a BTreeMap<String, String>,
    incoming_tombstones: &'a BTreeMap<String, String>,
    local_active: L,
    incoming_active: I,
    local_revisions: &BTreeMap<String, String>,
    incoming_revisions: &BTreeMap<String, String>,
    section_revision: &str,
    current_section_revision: &str,
) -> bool
where
    L: IntoIterator<Item = Cow<'a, str>>,
    I: IntoIterator<Item = Cow<'a, str>>,
{
    let explicit_metadata = !incoming_revisions.is_empty() || !incoming_tombstones.is_empty();
    if !explicit_metadata && !revision_is_newer(section_revision, current_section_revision) {
        return true;
    }
    // Borrow existing tombstone IDs. Incoming active IDs are streamed directly for
    // modern entity-aware frames; only legacy whole-section snapshots need to retain
    // their active membership while finding implied deletions.
    let mut projected = local_tombstones
        .keys()
        .map(|id| Cow::Borrowed(id.as_str()))
        .collect::<HashSet<_>>();

    if explicit_metadata {
        for id in incoming_active {
            let id = id.as_ref();
            let revision = incoming_revisions
                .get(id)
                .map(String::as_str)
                .unwrap_or(section_revision);
            if revision.is_empty() {
                continue;
            }
            let current_revision = local_revisions.get(id).map(String::as_str).unwrap_or("");
            let tombstone_revision = local_tombstones.get(id).map(String::as_str).unwrap_or("");
            if revision_is_newer(revision, current_revision)
                && revision_is_newer(revision, tombstone_revision)
            {
                projected.remove(id);
            }
        }
    } else {
        let incoming_active = incoming_active.into_iter().collect::<HashSet<_>>();
        for id in &incoming_active {
            let id = id.as_ref();
            if section_revision.is_empty() {
                continue;
            }
            let current_revision = local_revisions.get(id).map(String::as_str).unwrap_or("");
            let tombstone_revision = local_tombstones.get(id).map(String::as_str).unwrap_or("");
            if revision_is_newer(section_revision, current_revision)
                && revision_is_newer(section_revision, tombstone_revision)
            {
                projected.remove(id);
            }
        }
        if !section_revision.is_empty() {
            for id in local_active {
                if incoming_active.contains(id.as_ref()) {
                    continue;
                }
                let current_revision = local_revisions
                    .get(id.as_ref())
                    .map(String::as_str)
                    .unwrap_or("");
                if revision_is_newer(section_revision, current_revision) {
                    projected.insert(id);
                }
            }
        }
    }

    for (id, revision) in incoming_tombstones {
        let current_revision = local_revisions.get(id).map(String::as_str).unwrap_or("");
        let tombstone_revision = local_tombstones.get(id).map(String::as_str).unwrap_or("");
        if revision_is_newer(revision, current_revision)
            && revision_is_newer(revision, tombstone_revision)
        {
            projected.insert(Cow::Borrowed(id.as_str()));
        }
    }

    projected.len() <= MAX_REPLICATION_TOMBSTONES
}

#[allow(clippy::too_many_arguments)]
fn account_tombstone_merge_within_limits(
    state: &ServiceState,
    incoming: &AccountEntityRevisions,
    effective: &AccountStateRevisions,
    apps: &[AppRecord],
    resources: &[ResourceRecord],
    people: &[AccountRecord],
    connection_requests: &[ConnectionRequestRecord],
    pending_connection_decisions: &BTreeMap<String, bool>,
    pending_disconnects: &BTreeMap<String, String>,
    tunnels: &[TunnelRecord],
) -> bool {
    let local = &state.account_entity_revisions;

    macro_rules! check_section {
        (
            $local_tombstones:expr,
            $incoming_tombstones:expr,
            $local_active:expr,
            $incoming_active:expr,
            $local_revisions:expr,
            $incoming_revisions:expr,
            $section_revision:expr,
            $current_section_revision:expr
        ) => {{
            let explicit_metadata =
                !$incoming_revisions.is_empty() || !$incoming_tombstones.is_empty();
            if (explicit_metadata
                || revision_is_newer($section_revision, $current_section_revision))
                && !tombstone_union_within_limit(
                    $local_tombstones,
                    $incoming_tombstones,
                    $local_active,
                    $incoming_active,
                    $local_revisions,
                    $incoming_revisions,
                    $section_revision,
                    $current_section_revision,
                )
            {
                return false;
            }
        }};
    }

    check_section!(
        &local.app_tombstones,
        &incoming.app_tombstones,
        state
            .apps
            .iter()
            .map(|item| Cow::Borrowed(item.id.as_str())),
        apps.iter().map(|item| Cow::Borrowed(item.id.as_str())),
        &local.apps,
        &incoming.apps,
        &effective.apps,
        &state.account_state_revisions.apps
    );
    check_section!(
        &local.resource_tombstones,
        &incoming.resource_tombstones,
        state
            .resources
            .iter()
            .map(|item| Cow::Owned(resource_entity_id(&item.key))),
        resources
            .iter()
            .map(|item| Cow::Owned(resource_entity_id(&item.key))),
        &local.resources,
        &incoming.resources,
        &effective.resources,
        &state.account_state_revisions.resources
    );
    check_section!(
        &local.people_tombstones,
        &incoming.people_tombstones,
        state
            .people
            .iter()
            .map(|item| Cow::Borrowed(item.public_key.as_str())),
        people
            .iter()
            .map(|item| Cow::Borrowed(item.public_key.as_str())),
        &local.people,
        &incoming.people,
        &effective.people,
        &state.account_state_revisions.people
    );
    check_section!(
        &local.connection_request_tombstones,
        &incoming.connection_request_tombstones,
        state
            .connection_requests
            .iter()
            .map(|item| Cow::Owned(connection_request_entity_id(item))),
        connection_requests
            .iter()
            .map(|item| Cow::Owned(connection_request_entity_id(item))),
        &local.connection_requests,
        &incoming.connection_requests,
        &effective.connection_requests,
        &state.account_state_revisions.connection_requests
    );
    check_section!(
        &local.pending_connection_decision_tombstones,
        &incoming.pending_connection_decision_tombstones,
        state
            .pending_connection_decisions
            .keys()
            .map(|id| Cow::Borrowed(id.as_str())),
        pending_connection_decisions
            .keys()
            .map(|id| Cow::Borrowed(id.as_str())),
        &local.pending_connection_decisions,
        &incoming.pending_connection_decisions,
        &effective.pending_connection_decisions,
        &state.account_state_revisions.pending_connection_decisions
    );
    check_section!(
        &local.pending_disconnect_tombstones,
        &incoming.pending_disconnect_tombstones,
        state
            .pending_disconnects
            .keys()
            .map(|id| Cow::Borrowed(id.as_str())),
        pending_disconnects
            .keys()
            .map(|id| Cow::Borrowed(id.as_str())),
        &local.pending_disconnects,
        &incoming.pending_disconnects,
        &effective.pending_disconnects,
        &state.account_state_revisions.pending_disconnects
    );
    check_section!(
        &local.tunnel_tombstones,
        &incoming.tunnel_tombstones,
        state
            .tunnels
            .iter()
            .map(|item| Cow::Owned(tunnel_entity_id(item))),
        tunnels
            .iter()
            .map(|item| Cow::Owned(tunnel_entity_id(item))),
        &local.tunnels,
        &incoming.tunnels,
        &effective.tunnels,
        &state.account_state_revisions.tunnels
    );
    true
}

fn revision_map_within_limits(revisions: &BTreeMap<String, String>, max_entries: usize) -> bool {
    revisions.len() <= max_entries
        && revisions.iter().all(|(entity, revision)| {
            !entity.is_empty() && entity.len() <= 4096 && revision.len() <= MAX_REVISION_BYTES
        })
}

fn valid_account_revision_shape(
    legacy_revision: &str,
    revisions: &AccountStateRevisions,
    entities: &AccountEntityRevisions,
) -> bool {
    if legacy_revision.len() > MAX_REVISION_BYTES
        || [
            &revisions.connection_policy,
            &revisions.apps,
            &revisions.resources,
            &revisions.people,
            &revisions.connection_requests,
            &revisions.pending_connection_decisions,
            &revisions.pending_disconnects,
            &revisions.tunnels,
        ]
        .into_iter()
        .any(|revision| revision.len() > MAX_REVISION_BYTES)
    {
        return false;
    }
    revision_map_within_limits(&entities.apps, MAX_ACCOUNT_APPS)
        && revision_map_within_limits(&entities.app_tombstones, MAX_REPLICATION_TOMBSTONES)
        && revision_map_within_limits(&entities.resources, MAX_ACCOUNT_RESOURCES)
        && revision_map_within_limits(&entities.resource_tombstones, MAX_REPLICATION_TOMBSTONES)
        && revision_map_within_limits(&entities.people, MAX_ACCOUNT_PEOPLE)
        && revision_map_within_limits(&entities.people_tombstones, MAX_REPLICATION_TOMBSTONES)
        && revision_map_within_limits(
            &entities.connection_requests,
            MAX_PENDING_CONNECTION_REQUESTS,
        )
        && revision_map_within_limits(
            &entities.connection_request_tombstones,
            MAX_REPLICATION_TOMBSTONES,
        )
        && revision_map_within_limits(
            &entities.pending_connection_decisions,
            MAX_PENDING_CONNECTION_REQUESTS,
        )
        && revision_map_within_limits(
            &entities.pending_connection_decision_tombstones,
            MAX_REPLICATION_TOMBSTONES,
        )
        && revision_map_within_limits(
            &entities.pending_disconnects,
            MAX_PENDING_CONNECTION_REQUESTS,
        )
        && revision_map_within_limits(
            &entities.pending_disconnect_tombstones,
            MAX_REPLICATION_TOMBSTONES,
        )
        && revision_map_within_limits(&entities.tunnels, MAX_ACCOUNT_TUNNELS)
        && revision_map_within_limits(&entities.tunnel_tombstones, MAX_REPLICATION_TOMBSTONES)
}

#[allow(clippy::too_many_arguments)]
fn valid_account_state_shape(
    apps: &[AppRecord],
    resources: &[ResourceRecord],
    resource_owners: &BTreeMap<String, String>,
    people: &[AccountRecord],
    connection_requests: &[ConnectionRequestRecord],
    pending_connection_decisions: &BTreeMap<String, bool>,
    pending_disconnects: &BTreeMap<String, String>,
    tunnels: &[TunnelRecord],
) -> bool {
    if apps.len() > MAX_ACCOUNT_APPS
        || resources.len() > MAX_ACCOUNT_RESOURCES
        || resource_owners.len() > MAX_ACCOUNT_RESOURCES
        || people.len() > MAX_ACCOUNT_PEOPLE
        || connection_requests.len() > MAX_PENDING_CONNECTION_REQUESTS
        || pending_connection_decisions.len() > MAX_PENDING_CONNECTION_REQUESTS
        || pending_disconnects.len() > MAX_PENDING_CONNECTION_REQUESTS
        || tunnels.len() > MAX_ACCOUNT_TUNNELS
    {
        return false;
    }

    // Validate one section at a time so uniqueness indexes do not accumulate
    // across the whole account during every persisted-state or sync preflight.
    {
        let mut ids = HashSet::with_capacity(apps.len());
        if apps
            .iter()
            .any(|app| !valid_app_record_shape(app) || !ids.insert(app.id.as_str()))
        {
            return false;
        }
    }
    {
        let mut keys = HashSet::with_capacity(resources.len());
        if resources
            .iter()
            .any(|resource| !valid_resource_record_shape(resource) || !keys.insert(&resource.key))
        {
            return false;
        }
    }
    {
        let mut ids = HashSet::with_capacity(people.len());
        if people.iter().any(|account| {
            !valid_account_record_shape(account) || !ids.insert(account.public_key.as_str())
        }) {
            return false;
        }
    }
    {
        let mut ids = HashSet::with_capacity(connection_requests.len());
        if connection_requests.iter().any(|request| {
            !valid_connection_request_record_shape(request)
                || !ids.insert((request.incoming, request.public_key.as_str()))
        }) {
            return false;
        }
    }
    if !pending_connection_decisions
        .keys()
        .all(|key| validate_public_key(key).is_ok())
        || !pending_disconnects.iter().all(|(key, token)| {
            validate_public_key(key).is_ok() && !token.is_empty() && token.len() <= 256
        })
    {
        return false;
    }

    let resource_entities = borrowed_resource_entities(resources);
    if !resource_owners.iter().all(|(entity, owner)| {
        resource_entity_is_live(entity, &resource_entities) && validate_public_key(owner).is_ok()
    }) {
        return false;
    }
    drop(resource_entities);

    let mut tunnel_ids = HashSet::with_capacity(tunnels.len());
    !tunnels.iter().any(|tunnel| {
        !valid_tunnel_record_shape(tunnel)
            || !tunnel_ids.insert((tunnel.owner_app.as_str(), tunnel.id.as_str()))
    })
}

fn valid_fingerprint_map(map: &BTreeMap<String, String>, max_entries: usize) -> bool {
    map.len() <= max_entries
        && map.iter().all(|(entity, fingerprint)| {
            !entity.is_empty()
                && entity.len() <= 4096
                && fingerprint.len() <= 64
                && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn allowed_storage_id(storage_id: &str, allowed_storage_ids: &HashSet<[u8; 32]>) -> bool {
    if storage_id.len() != 64 {
        return false;
    }
    let mut decoded = [0_u8; 32];
    hex::decode_to_slice(storage_id, &mut decoded).is_ok() && allowed_storage_ids.contains(&decoded)
}

fn valid_file_revision_state(
    revisions: &BTreeMap<String, BTreeMap<String, String>>,
    tombstones: &BTreeMap<String, BTreeSet<String>>,
    allowed_storage_ids: &HashSet<[u8; 32]>,
) -> bool {
    let max_scoped_resources = MAX_ACCOUNT_RESOURCES + MAX_PENDING_RESOURCE_DELETIONS;
    if revisions.len() > max_scoped_resources || tombstones.len() > max_scoped_resources {
        return false;
    }
    revisions.iter().all(|(storage_id, paths)| {
        allowed_storage_id(storage_id, allowed_storage_ids)
            && paths.len() <= MAX_RESOURCE_FILE_PATHS
            && paths.iter().all(|(path, revision)| {
                path.len() <= MAX_RESOURCE_PATH_BYTES
                    && valid_resource_mutation_id(revision, storage_id)
            })
    }) && tombstones.iter().all(|(storage_id, paths)| {
        allowed_storage_id(storage_id, allowed_storage_ids)
            && paths.len() <= MAX_RESOURCE_FILE_PATHS
            && paths
                .iter()
                .all(|path| path.len() <= MAX_RESOURCE_PATH_BYTES)
    })
}

fn valid_session_route_shape(route: &SessionRoute) -> bool {
    validate_public_key(&route.account_public_key).is_ok()
        && route
            .device_id
            .as_ref()
            .is_none_or(|device_id| validate_public_key(device_id).is_ok())
}

fn valid_persisted_state_shape(state: &ServiceState) -> bool {
    if !valid_account_state_shape(
        &state.apps,
        &state.resources,
        &state.resource_owners,
        &state.people,
        &state.connection_requests,
        &state.pending_connection_decisions,
        &state.pending_disconnects,
        &state.tunnels,
    ) || !valid_account_revision_shape(
        &state.account_state_revision,
        &state.account_state_revisions,
        &state.account_entity_revisions,
    ) || state.groups.len() > MAX_ACCOUNT_GROUPS
        || state.sessions.len() > MAX_DURABLE_SESSIONS
        || state.session_routes.len() > MAX_DURABLE_SESSIONS
        || state.device_invites.len() > MAX_ACTIVE_DEVICE_INVITES
        || state.device_pairing_requests.len() > MAX_PENDING_DEVICE_PAIRING_REQUESTS
        || state.pending_pairing_commits.len() > MAX_PENDING_DEVICE_PAIRING_REQUESTS
        || !pending_resource_deletions_within_limit(&state.pending_resource_deletions, &[])
    {
        return false;
    }

    let mut group_ids = HashSet::with_capacity(state.groups.len());
    if state
        .groups
        .iter()
        .any(|group| !valid_group_record_shape(group) || !group_ids.insert(group.id.as_str()))
    {
        return false;
    }
    drop(group_ids);

    let mut session_ids = HashSet::with_capacity(state.sessions.len());
    if state.sessions.iter().any(|session| {
        !valid_session_record_shape(&session.owner_app, session)
            || !session_ids.insert(session.id.as_str())
    }) {
        return false;
    }
    if state.session_routes.iter().any(|(session_id, routes)| {
        !session_ids.contains(session_id.as_str())
            || session_id.is_empty()
            || session_id.len() > MAX_SESSION_ID_BYTES
            || routes.len() > MAX_SESSION_ROUTES
            || routes.iter().any(|route| !valid_session_route_shape(route))
    }) {
        return false;
    }
    drop(session_ids);

    let mut deletion_keys = HashSet::with_capacity(state.pending_resource_deletions.len());
    if state.pending_resource_deletions.iter().any(|key| {
        !validate_app_id(&key.app_id)
            || !validate_resource_id(&key.resource_id)
            || !deletion_keys.insert(key)
    }) {
        return false;
    }
    drop(deletion_keys);

    if !state
        .device_pairing_requests
        .iter()
        .all(valid_device_pairing_request)
        || !state
            .pending_pairing_commits
            .iter()
            .all(|(device_id, code_hash)| {
                validate_public_key(device_id).is_ok()
                    && code_hash.len() == 64
                    && code_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        || state.group_revisions.len() > MAX_ACCOUNT_GROUPS
        || state.group_tombstones.len() > MAX_REPLICATION_TOMBSTONES
        || state.group_revision_sequences.len() > MAX_ACCOUNT_GROUPS + MAX_REPLICATION_TOMBSTONES
        || state.group_revisions.iter().any(|(group_id, revision)| {
            group_id.is_empty() || group_id.len() > 1024 || revision.len() > MAX_REVISION_BYTES
        })
        || state.group_tombstones.iter().any(|(group_id, revision)| {
            group_id.is_empty() || group_id.len() > 1024 || revision.len() > MAX_REVISION_BYTES
        })
        || state
            .group_revision_sequences
            .keys()
            .any(|group_id| group_id.is_empty() || group_id.len() > 1024)
        || !valid_fingerprint_map(&state.account_entity_fingerprints.apps, MAX_ACCOUNT_APPS)
        || !valid_fingerprint_map(
            &state.account_entity_fingerprints.resources,
            MAX_ACCOUNT_RESOURCES,
        )
        || !valid_fingerprint_map(
            &state.account_entity_fingerprints.people,
            MAX_ACCOUNT_PEOPLE,
        )
        || !valid_fingerprint_map(
            &state.account_entity_fingerprints.connection_requests,
            MAX_PENDING_CONNECTION_REQUESTS,
        )
        || !valid_fingerprint_map(
            &state
                .account_entity_fingerprints
                .pending_connection_decisions,
            MAX_PENDING_CONNECTION_REQUESTS,
        )
        || !valid_fingerprint_map(
            &state.account_entity_fingerprints.pending_disconnects,
            MAX_PENDING_CONNECTION_REQUESTS,
        )
        || !valid_fingerprint_map(
            &state.account_entity_fingerprints.tunnels,
            MAX_ACCOUNT_TUNNELS,
        )
        || [
            &state.account_state_fingerprints.connection_policy,
            &state.account_state_fingerprints.apps,
            &state.account_state_fingerprints.resources,
            &state.account_state_fingerprints.people,
            &state.account_state_fingerprints.connection_requests,
            &state
                .account_state_fingerprints
                .pending_connection_decisions,
            &state.account_state_fingerprints.pending_disconnects,
            &state.account_state_fingerprints.tunnels,
        ]
        .into_iter()
        .any(|fingerprint| fingerprint.len() > 64)
    {
        return false;
    }

    let allowed_storage_ids = state
        .resources
        .iter()
        .map(|resource| storage_id_bytes(&resource.key))
        .chain(
            state
                .pending_resource_deletions
                .iter()
                .map(storage_id_bytes),
        )
        .collect::<HashSet<_>>();
    let max_scoped_resources = MAX_ACCOUNT_RESOURCES + MAX_PENDING_RESOURCE_DELETIONS;
    let valid_clock_map = |map: &BTreeMap<String, u64>| {
        map.len() <= max_scoped_resources
            && map
                .keys()
                .all(|storage_id| allowed_storage_id(storage_id, &allowed_storage_ids))
    };
    valid_clock_map(&state.resource_mutation_sequences)
        && valid_clock_map(&state.kv_revision_sequences)
        && valid_file_revision_state(
            &state.file_revisions,
            &state.file_tombstones,
            &allowed_storage_ids,
        )
}

fn valid_group_record_shape(group: &GroupRecord) -> bool {
    if group.id.is_empty()
        || group.id.len() > 1024
        || group.name.trim().is_empty()
        || group.name.len() > MAX_DISPLAY_NAME_BYTES
        || group.members.is_empty()
        || group.members.len() > MAX_GROUP_MEMBERS
        || group.resources.len() > MAX_GROUP_RESOURCES
    {
        return false;
    }
    let mut members = HashSet::with_capacity(group.members.len());
    if group.members.iter().any(|member| {
        validate_public_key(&member.public_key).is_err() || !members.insert(&member.public_key)
    }) {
        return false;
    }
    drop(members);
    let mut resources = HashSet::with_capacity(group.resources.len());
    !group.resources.iter().any(|key| {
        !validate_app_id(&key.app_id)
            || !validate_resource_id(&key.resource_id)
            || !resources.insert(key)
    })
}

fn extend_pending_resource_deletions(existing: &mut Vec<ResourceKey>, additions: &[ResourceKey]) {
    const LINEAR_APPEND_THRESHOLD: usize = 8;
    if additions.len() <= LINEAR_APPEND_THRESHOLD {
        for key in additions {
            if !existing.contains(key) {
                existing.push(key.clone());
            }
        }
        return;
    }

    // Large cascades used to call Vec::contains for every removed resource,
    // producing O(existing × additions) scans. Borrow the existing/addition keys
    // while selecting the genuinely new entries, then clone only those entries.
    let to_add = {
        let mut seen = existing.iter().collect::<HashSet<_>>();
        additions
            .iter()
            .filter(|&key| seen.insert(key))
            .cloned()
            .collect::<Vec<_>>()
    };
    existing.extend(to_add);
}

fn pending_resource_deletions_within_limit(
    existing: &[ResourceKey],
    additions: &[ResourceKey],
) -> bool {
    if existing.len() > MAX_PENDING_RESOURCE_DELETIONS {
        return false;
    }
    let mut unique = existing.iter().collect::<HashSet<_>>();
    for key in additions {
        unique.insert(key);
        if unique.len() > MAX_PENDING_RESOURCE_DELETIONS {
            return false;
        }
    }
    true
}

fn resource_metadata_within_limits(metadata: &BTreeMap<String, String>) -> bool {
    if metadata.len() > MAX_RESOURCE_METADATA_ENTRIES {
        return false;
    }
    let mut total = 0usize;
    for (key, value) in metadata {
        if key.len() > MAX_RESOURCE_METADATA_KEY_BYTES
            || value.len() > MAX_RESOURCE_METADATA_VALUE_BYTES
        {
            return false;
        }
        let Some(next) = total
            .checked_add(key.len())
            .and_then(|total| total.checked_add(value.len()))
        else {
            return false;
        };
        total = next;
        if total > MAX_RESOURCE_METADATA_BYTES {
            return false;
        }
    }
    true
}

fn valid_resource_record_shape(resource: &ResourceRecord) -> bool {
    validate_app_id(&resource.key.app_id)
        && validate_resource_id(&resource.key.resource_id)
        && !resource.display_name.trim().is_empty()
        && resource.display_name.len() <= MAX_DISPLAY_NAME_BYTES
        && validate_public_key(&resource.public_key).is_ok()
        && resource_metadata_within_limits(&resource.metadata)
}

fn valid_resource_mutation_id(id: &str, resource_storage_id: &str) -> bool {
    let bytes = id.as_bytes();
    if !bytes.iter().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    match bytes.len() {
        64 => true,
        160 => resource_storage_id_from_mutation_id(id) == Some(resource_storage_id),
        _ => false,
    }
}

fn resource_storage_id_from_mutation_id(id: &str) -> Option<&str> {
    // Current generated resource ids are: sequence(16) + writer(64) +
    // storage-id(64) + nonce(16). Stable legacy ids are 64-byte hashes and do
    // not carry a clock. Parse bytes explicitly because remotely supplied ids
    // are UTF-8 strings and arbitrary byte offsets must never panic.
    let bytes = id.as_bytes();
    if bytes.len() != 160 || !bytes.iter().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    std::str::from_utf8(&bytes[80..144]).ok()
}

#[cfg(test)]
fn content_digest(bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(bytes);
    hex::encode(hash.finalize())
}

fn file_mutation_intent_dir(base_path: &Path) -> PathBuf {
    base_path.join("service").join("file-mutations")
}

fn file_mutation_intent_path_key(resource: &ResourceKey, path: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"centeral/file-mutation-intent-path/v1\0");
    hash.update(storage_id(resource).as_bytes());
    hash.update([0]);
    hash.update(path.as_bytes());
    hex::encode(hash.finalize())
}

fn file_mutation_bootstrap_guard_matches(
    state: &ServiceState,
    intent: &FileMutationIntent,
) -> bool {
    match intent.bootstrap_guard.as_ref() {
        Some(FileMutationBootstrapGuard::Account {
            resource_tombstone_revision,
        }) => {
            state
                .account_entity_revisions
                .resource_tombstones
                .get(&resource_entity_id(&intent.resource.key))
                .map(String::as_str)
                .unwrap_or("")
                == resource_tombstone_revision
        }
        Some(FileMutationBootstrapGuard::Group { group_id, revision }) => {
            state.groups.iter().any(|group| {
                group.id == *group_id && group.resources.contains(&intent.resource.key)
            }) && state
                .group_revisions
                .get(group_id)
                .map(String::as_str)
                .unwrap_or("")
                == revision
        }
        None => false,
    }
}

fn valid_file_mutation_intent(intent: &FileMutationIntent) -> bool {
    if !valid_resource_record_shape(&intent.resource)
        || !matches!(
            intent.resource.kind,
            ResourceKind::Hyperdrive | ResourceKind::BlobStore
        )
        || intent.path.len() > MAX_RESOURCE_PATH_BYTES
        || !valid_resource_mutation_id(&intent.mutation_id, &storage_id(&intent.resource.key))
        || intent
            .owner_to_insert
            .as_ref()
            .is_some_and(|owner| validate_public_key(owner).is_err())
    {
        return false;
    }
    if intent
        .bootstrap_guard
        .as_ref()
        .is_some_and(|guard| match guard {
            FileMutationBootstrapGuard::Account {
                resource_tombstone_revision,
            } => resource_tombstone_revision.len() > MAX_REVISION_BYTES,
            FileMutationBootstrapGuard::Group { group_id, revision } => {
                group_id.len() > 1024 || revision.len() > MAX_REVISION_BYTES
            }
        })
    {
        return false;
    }
    match &intent.operation {
        FileMutationIntentOperation::Put {
            content_sha256,
            size,
        } => {
            *size <= MAX_LOCAL_BINARY_PAYLOAD_BYTES as u64
                && content_sha256.len() == 64
                && content_sha256
                    .as_bytes()
                    .iter()
                    .all(|byte| byte.is_ascii_hexdigit())
        }
        FileMutationIntentOperation::Delete => true,
    }
}

fn encode_file_mutation_intent(
    intent: &FileMutationIntent,
    key: Option<&[u8; 32]>,
) -> Result<Vec<u8>, String> {
    const NONCE_BYTES: usize = 24;
    const TAG_BYTES: usize = 16;
    if let Some(key) = key {
        let mut nonce = [0u8; NONCE_BYTES];
        rand::rng().fill_bytes(&mut nonce);
        let mut prefix = Vec::with_capacity(FILE_MUTATION_INTENT_MAGIC.len() + NONCE_BYTES);
        prefix.extend_from_slice(FILE_MUTATION_INTENT_MAGIC);
        prefix.extend_from_slice(&nonce);
        let mut bytes = serialize_with_prefix_limit(
            intent,
            &prefix,
            MAX_FILE_MUTATION_INTENT_BYTES.saturating_sub(TAG_BYTES),
        )?;
        bytes
            .try_reserve_exact(TAG_BYTES)
            .map_err(|error| format!("reserve file-mutation intent tag: {error}"))?;
        let cipher = XChaCha20Poly1305::new(key.into());
        let tag = xchacha_encrypt_detached(
            &cipher,
            &nonce,
            FILE_MUTATION_INTENT_AAD,
            &mut bytes[prefix.len()..],
        )
        .map_err(|_| "encrypt file-mutation intent".to_string())?;
        bytes.extend_from_slice(tag.as_slice());
        Ok(bytes)
    } else {
        serialize_with_limit(intent, MAX_FILE_MUTATION_INTENT_BYTES)
    }
}

fn decode_file_mutation_intent(
    mut bytes: Vec<u8>,
    key: Option<&[u8; 32]>,
) -> Result<FileMutationIntent, String> {
    const NONCE_BYTES: usize = 24;
    const TAG_BYTES: usize = 16;
    if bytes.starts_with(FILE_MUTATION_INTENT_MAGIC) {
        let key = key.ok_or_else(|| "file-mutation intent is locked".to_string())?;
        let header_bytes = FILE_MUTATION_INTENT_MAGIC.len() + NONCE_BYTES;
        if bytes.len() < header_bytes + TAG_BYTES {
            return Err("encrypted file-mutation intent is truncated".into());
        }
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(&bytes[FILE_MUTATION_INTENT_MAGIC.len()..header_bytes]);
        let ciphertext_end = bytes.len() - TAG_BYTES;
        let mut tag = [0u8; TAG_BYTES];
        tag.copy_from_slice(&bytes[ciphertext_end..]);
        let cipher = XChaCha20Poly1305::new(key.into());
        xchacha_decrypt_detached(
            &cipher,
            &nonce,
            FILE_MUTATION_INTENT_AAD,
            &mut bytes[header_bytes..ciphertext_end],
            &tag,
        )
        .map_err(|_| "decrypt file-mutation intent: invalid account key".to_string())?;
        let intent = serde_json::from_slice(&bytes[header_bytes..ciphertext_end])
            .map_err(|error| format!("decode file-mutation intent: {error}"))?;
        return Ok(intent);
    }
    if key.is_some() {
        return Err("file-mutation intent is not authenticated for this account".into());
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("decode file-mutation intent: {error}"))
}

fn sync_directory(path: &Path, context: &str) -> Result<(), String> {
    #[cfg(not(unix))]
    let _ = (path, context);
    #[cfg(unix)]
    {
        std::fs::File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("sync {context}: {error}"))?;
    }
    Ok(())
}

#[cfg(unix)]
fn missing_directory_chain(path: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.exists() {
        missing.push(current.to_path_buf());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        current = parent;
    }
    missing
}

#[cfg(unix)]
fn sync_created_directory_entries(missing: &[PathBuf], context: &str) -> Result<(), String> {
    for directory in missing.iter().rev() {
        let parent = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        sync_directory(parent, context)?;
    }
    Ok(())
}

fn sync_file_mutation_intent_directory(path: &Path) -> Result<(), String> {
    sync_directory(path, "file-mutation intent directory")
}

fn persist_file_mutation_intent(
    base_path: &Path,
    key: Option<&[u8; 32]>,
    intent: &FileMutationIntent,
) -> Result<FileMutationIntentHandle, String> {
    if !valid_file_mutation_intent(intent) {
        return Err("file-mutation intent is malformed".into());
    }
    let directory = file_mutation_intent_dir(base_path);
    #[cfg(unix)]
    let missing_directories = missing_directory_chain(&directory);
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("create file-mutation intent directory: {error}"))?;
    #[cfg(unix)]
    sync_created_directory_entries(
        &missing_directories,
        "file-mutation intent parent directory",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
    }
    let path_key = file_mutation_intent_path_key(&intent.resource.key, &intent.path);
    let mut intent_count = 0usize;
    for entry in std::fs::read_dir(&directory)
        .map_err(|error| format!("read file-mutation intent directory: {error}"))?
    {
        let entry = entry.map_err(|error| format!("read file-mutation intent entry: {error}"))?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            return Err("file-mutation intent directory contains a non-UTF-8 entry".into());
        };
        if file_name.ends_with(".intent") {
            intent_count = intent_count.saturating_add(1);
            if file_name.starts_with(&path_key) {
                return Err("a file mutation for this resource path is already pending".into());
            }
        }
    }
    if intent_count >= MAX_FILE_MUTATION_INTENTS {
        return Err("file-mutation intent limit reached".into());
    }

    let bytes = encode_file_mutation_intent(intent, key)?;
    if bytes.len() > MAX_FILE_MUTATION_INTENT_BYTES {
        return Err("file-mutation intent exceeds size limit".into());
    }
    let mutation_fingerprint = hex::encode(Sha256::digest(intent.mutation_id.as_bytes()));
    let final_path = directory.join(format!(
        "{}-{}.intent",
        path_key,
        &mutation_fingerprint[..16]
    ));
    if final_path.exists() {
        return Err("file-mutation intent path already exists".into());
    }
    let temporary = directory.join(format!(
        ".{}-{}-{:032x}.tmp",
        path_key,
        std::process::id(),
        rand::random::<u128>()
    ));
    let mut temporary_created = false;
    let mut final_created = false;
    let result = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("create file-mutation intent temporary: {error}"))?;
        temporary_created = true;
        file.write_all(&bytes)
            .map_err(|error| format!("write file-mutation intent: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync file-mutation intent: {error}"))?;
        drop(file);
        if final_path.exists() {
            return Err("file-mutation intent path already exists".into());
        }
        std::fs::rename(&temporary, &final_path)
            .map_err(|error| format!("commit file-mutation intent: {error}"))?;
        temporary_created = false;
        final_created = true;
        sync_file_mutation_intent_directory(&directory)?;
        Ok(())
    })();
    if temporary_created {
        let _ = std::fs::remove_file(&temporary);
    }
    if result.is_err() && final_created && std::fs::remove_file(&final_path).is_ok() {
        let _ = sync_file_mutation_intent_directory(&directory);
    }
    result?;
    Ok(FileMutationIntentHandle { path: final_path })
}

fn clear_file_mutation_intent(handle: &FileMutationIntentHandle) -> Result<(), String> {
    let directory = handle
        .path
        .parent()
        .ok_or_else(|| "file-mutation intent has no parent directory".to_string())?;
    match std::fs::remove_file(&handle.path) {
        Ok(()) => sync_file_mutation_intent_directory(directory)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("remove file-mutation intent: {error}")),
    }
    Ok(())
}

fn file_mutation_intent_filename_path_key(file_name: &str) -> Option<&str> {
    let stem = file_name.strip_suffix(".intent")?;
    let (path_key, mutation_fingerprint) = stem.split_once('-')?;
    if path_key.len() != 64
        || mutation_fingerprint.len() != 16
        || !path_key.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !mutation_fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(path_key)
}

fn visit_file_mutation_intent_paths(
    base_path: &Path,
    mut visit: impl FnMut(PathBuf, &str),
) -> Result<(), String> {
    let directory = file_mutation_intent_dir(base_path);
    if !directory.exists() {
        return Ok(());
    }
    let mut intent_count = 0usize;
    let mut seen_path_keys = HashSet::<[u8; 32]>::new();
    let mut removed_temporary = false;
    for entry in std::fs::read_dir(&directory)
        .map_err(|error| format!("read file-mutation intent directory: {error}"))?
    {
        let entry = entry.map_err(|error| format!("read file-mutation intent entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("inspect file-mutation intent entry: {error}"))?;
        if !file_type.is_file() {
            return Err("file-mutation intent directory contains a non-file entry".into());
        }
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            return Err("file-mutation intent directory contains a non-UTF-8 entry".into());
        };
        if file_name.starts_with('.') && file_name.ends_with(".tmp") {
            std::fs::remove_file(entry.path())
                .map_err(|error| format!("remove abandoned file-mutation temporary: {error}"))?;
            removed_temporary = true;
            continue;
        }
        let Some(path_key) = file_mutation_intent_filename_path_key(file_name) else {
            return Err("file-mutation intent directory contains an unknown entry".into());
        };
        if intent_count >= MAX_FILE_MUTATION_INTENTS {
            return Err("file-mutation intent directory exceeds provider limit".into());
        }
        intent_count += 1;
        let mut decoded_path_key = [0_u8; 32];
        // filename validation above already guarantees 64 ASCII hex digits.
        hex::decode_to_slice(path_key, &mut decoded_path_key)
            .map_err(|_| "file-mutation intent path key is malformed".to_string())?;
        if !seen_path_keys.insert(decoded_path_key) {
            return Err("duplicate file-mutation intent for one resource path".into());
        }
        visit(entry.path(), path_key);
    }
    if removed_temporary && let Err(error) = sync_file_mutation_intent_directory(&directory) {
        tracing::warn!(%error, "failed to sync cleanup of abandoned file-mutation temporaries");
    }
    Ok(())
}

fn list_file_mutation_intent_paths(base_path: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    visit_file_mutation_intent_paths(base_path, |path, _| paths.push(path))?;
    paths.sort_unstable();
    Ok(paths)
}

fn load_file_mutation_intent(
    path: PathBuf,
    key: Option<&[u8; 32]>,
) -> Result<(FileMutationIntentHandle, FileMutationIntent), String> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "file-mutation intent path has an invalid filename".to_string())?;
    let filename_path_key = file_mutation_intent_filename_path_key(file_name)
        .ok_or_else(|| "file-mutation intent path has an invalid filename".to_string())?;
    let file = std::fs::File::open(&path)
        .map_err(|error| format!("open file-mutation intent: {error}"))?;
    let file_len = file
        .metadata()
        .map_err(|error| format!("inspect file-mutation intent: {error}"))?
        .len();
    if file_len > MAX_FILE_MUTATION_INTENT_BYTES as u64 {
        return Err("file-mutation intent exceeds size limit".into());
    }
    let mut bytes = Vec::with_capacity(file_len as usize);
    file.take(MAX_FILE_MUTATION_INTENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read file-mutation intent: {error}"))?;
    if bytes.len() > MAX_FILE_MUTATION_INTENT_BYTES {
        return Err("file-mutation intent exceeds size limit".into());
    }
    let intent = decode_file_mutation_intent(bytes, key)?;
    if !valid_file_mutation_intent(&intent) {
        return Err("file-mutation intent is malformed".into());
    }
    let path_key = file_mutation_intent_path_key(&intent.resource.key, &intent.path);
    if filename_path_key != path_key {
        return Err("file-mutation intent filename does not match its resource path".into());
    }
    Ok((FileMutationIntentHandle { path }, intent))
}

#[cfg(test)]
fn load_file_mutation_intents(
    base_path: &Path,
    key: Option<&[u8; 32]>,
) -> Result<Vec<(FileMutationIntentHandle, FileMutationIntent)>, String> {
    list_file_mutation_intent_paths(base_path)?
        .into_iter()
        .map(|path| load_file_mutation_intent(path, key))
        .collect()
}

fn load_file_mutation_intent_for_path(
    base_path: &Path,
    key: Option<&[u8; 32]>,
    resource: &ResourceKey,
    target_path: &str,
) -> Result<Option<(FileMutationIntentHandle, FileMutationIntent)>, String> {
    let target_path_key = file_mutation_intent_path_key(resource, target_path);
    let mut candidate = None;
    visit_file_mutation_intent_paths(base_path, |path, path_key| {
        if path_key == target_path_key {
            candidate = Some(path);
        }
    })?;
    let Some(path) = candidate else {
        return Ok(None);
    };
    let (handle, intent) = load_file_mutation_intent(path, key)?;
    if intent.resource.key != *resource || intent.path != target_path {
        return Err("file-mutation intent does not match its resource path".into());
    }
    Ok(Some((handle, intent)))
}

fn state_path(base_path: &Path) -> PathBuf {
    base_path.join("service").join("registry.json")
}

fn sync_service_state_directory(base_path: &Path) -> Result<(), String> {
    sync_directory(&base_path.join("service"), "service data directory")
}

fn load_state(base_path: &Path, key: Option<&[u8; 32]>) -> Result<ServiceState, String> {
    let path = state_path(base_path);
    #[cfg(windows)]
    if !path.exists() {
        let backup = path.with_extension("json.bak");
        if backup.is_file() {
            std::fs::rename(&backup, &path)
                .map_err(|error| format!("recover service registry: {error}"))?;
        }
    }
    if !path.exists() {
        return Ok(ServiceState::default());
    }
    let mut file =
        std::fs::File::open(&path).map_err(|error| format!("open service registry: {error}"))?;
    let file_len = file
        .metadata()
        .map_err(|error| format!("inspect service registry: {error}"))?
        .len();
    if file_len > MAX_SERVICE_REGISTRY_BYTES as u64 {
        return Err(format!(
            "service registry exceeds {} byte limit",
            MAX_SERVICE_REGISTRY_BYTES
        ));
    }

    let mut prefix = [0_u8; 6];
    let mut prefix_len = 0usize;
    while prefix_len < prefix.len() {
        let read = file
            .read(&mut prefix[prefix_len..])
            .map_err(|error| format!("read service registry header: {error}"))?;
        if read == 0 {
            break;
        }
        prefix_len += read;
    }
    if prefix_len == prefix.len() && &prefix == ENCRYPTED_REGISTRY_V2_MAGIC {
        let key = key.ok_or_else(|| "service registry is locked".to_string())?;
        let mut nonce_prefix = [0_u8; ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES];
        file.read_exact(&mut nonce_prefix).map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                "encrypted service registry is truncated".to_string()
            } else {
                format!("read service registry header: {error}")
            }
        })?;
        let reader = EncryptedRegistryV2Reader::new(file, key, nonce_prefix);
        return serde_json::from_reader(reader)
            .map_err(|error| format!("decode service registry: {error}"));
    }
    if prefix_len == prefix.len() && &prefix == b"CTRAL1" {
        let key = key.ok_or_else(|| "service registry is locked".to_string())?;
        const HEADER_BYTES: usize = 6 + 24;
        const TAG_BYTES: usize = 16;
        let mut bytes = Vec::with_capacity(file_len as usize);
        bytes.extend_from_slice(&prefix);
        file.take(MAX_SERVICE_REGISTRY_BYTES as u64 + 1 - prefix.len() as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("read service registry: {error}"))?;
        if bytes.len() > MAX_SERVICE_REGISTRY_BYTES {
            return Err(format!(
                "service registry exceeds {} byte limit",
                MAX_SERVICE_REGISTRY_BYTES
            ));
        }
        if bytes.len() < HEADER_BYTES + TAG_BYTES {
            return Err("encrypted service registry is truncated".into());
        }
        let mut nonce = [0u8; 24];
        nonce.copy_from_slice(&bytes[6..HEADER_BYTES]);
        let plaintext_end = bytes.len() - TAG_BYTES;
        let mut tag = [0u8; TAG_BYTES];
        tag.copy_from_slice(&bytes[plaintext_end..]);
        let cipher = XChaCha20Poly1305::new(key.into());
        xchacha_decrypt_detached(
            &cipher,
            &nonce,
            b"",
            &mut bytes[HEADER_BYTES..plaintext_end],
            &tag,
        )
        .map_err(|_| "decrypt service registry: invalid account key".to_string())?;
        return serde_json::from_slice(&bytes[HEADER_BYTES..plaintext_end])
            .map_err(|error| format!("decode service registry: {error}"));
    }
    if key.is_some() {
        return Err("service registry is not authenticated for this account".into());
    }

    // Plaintext registries are used before account enrollment and by tests/tools.
    // Stream them directly into serde instead of materializing a second copy of a
    // registry that may approach the 512 MiB persisted-state ceiling.
    let prefix_reader = std::io::Cursor::new(&prefix[..prefix_len]);
    let remaining_limit = (MAX_SERVICE_REGISTRY_BYTES + 1).saturating_sub(prefix_len) as u64;
    serde_json::from_reader(prefix_reader.chain(file.take(remaining_limit)))
        .map_err(|error| format!("decode service registry: {error}"))
}

fn persist_state(
    base_path: &Path,
    state: &ServiceState,
    key: Option<&[u8; 32]>,
) -> Result<(), String> {
    let path = state_path(base_path);
    let parent = path
        .parent()
        .ok_or_else(|| "service registry has no parent".to_string())?;
    #[cfg(unix)]
    let missing_directories = missing_directory_chain(parent);
    std::fs::create_dir_all(parent).map_err(|error| format!("create service data: {error}"))?;
    #[cfg(unix)]
    sync_created_directory_entries(&missing_directories, "service data parent directory")?;
    let temporary = parent.join(format!(
        ".registry-{}-{:032x}.tmp",
        std::process::id(),
        rand::random::<u128>()
    ));
    let mut temporary_created = false;
    let write_result = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("create registry temporary file: {error}"))?;
        temporary_created = true;
        if let Some(key) = key {
            let mut writer =
                EncryptedRegistryV2Writer::new(&mut file, key, MAX_SERVICE_REGISTRY_BYTES)
                    .map_err(|error| format!("initialize encrypted registry: {error}"))?;
            serde_json::to_writer(&mut writer, state).map_err(|error| {
                format!(
                    "encode encrypted registry within {} byte limit: {error}",
                    MAX_SERVICE_REGISTRY_BYTES
                )
            })?;
            writer
                .finish()
                .map_err(|error| format!("finalize encrypted registry: {error}"))?;
        } else {
            let mut writer = SizeLimitedIoWriter::new(&mut file, MAX_SERVICE_REGISTRY_BYTES);
            serde_json::to_writer(&mut writer, state).map_err(|error| {
                format!(
                    "encode registry within {} byte limit: {error}",
                    MAX_SERVICE_REGISTRY_BYTES
                )
            })?;
            writer
                .flush()
                .map_err(|error| format!("write registry: {error}"))?;
        }
        file.sync_all()
            .map_err(|error| format!("sync registry: {error}"))?;
        drop(file);

        #[cfg(windows)]
        {
            let backup = path.with_extension("json.bak");
            // Unlike the Unix atomic replacement, the Windows backup dance
            // can rename a directory out of the way. Never move an unexpected
            // filesystem object or overwrite its location with a registry.
            for candidate in [&path, &backup] {
                match std::fs::symlink_metadata(candidate) {
                    Ok(metadata) if !metadata.is_file() => {
                        return Err("registry or backup is not a regular file".into());
                    }
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("inspect registry before replacement: {error}"));
                    }
                    _ => {}
                }
            }
            if backup.exists() {
                if path.exists() {
                    // Both files can only remain after the new registry was
                    // committed and backup cleanup failed. The live registry
                    // is authoritative in that case.
                    std::fs::remove_file(&backup)
                        .map_err(|error| format!("remove stale registry backup: {error}"))?;
                } else {
                    // Preserve the previous committed registry across a crash
                    // between backup and replacement. Never delete the only
                    // recoverable copy merely to make room for this write.
                    std::fs::rename(&backup, &path)
                        .map_err(|error| format!("recover registry backup: {error}"))?;
                }
            }
            if path.exists() {
                std::fs::rename(&path, &backup)
                    .map_err(|error| format!("backup registry: {error}"))?;
            }
            if let Err(error) = std::fs::rename(&temporary, &path) {
                if backup.exists() && !path.exists() {
                    let _ = std::fs::rename(&backup, &path);
                }
                return Err(format!("commit registry: {error}"));
            }
            if backup.exists()
                && let Err(error) = std::fs::remove_file(&backup)
            {
                // The replacement registry is already committed. Treat backup cleanup as a
                // post-commit warning; returning Err here would make callers restore old
                // in-memory state even though the new file is authoritative on disk.
                tracing::warn!(%error, "failed to remove committed registry backup");
            }
        }
        #[cfg(not(windows))]
        std::fs::rename(&temporary, &path).map_err(|error| format!("commit registry: {error}"))?;

        if let Err(error) = sync_service_state_directory(base_path) {
            // rename(2) has already made the new registry authoritative. Directory fsync
            // failure reduces crash-durability but must not be reported as an uncommitted
            // transaction, otherwise memory and disk intentionally diverge. File-mutation
            // transactions explicitly retry this durability barrier before clearing intents.
            tracing::warn!(%error, "failed to sync service data directory after registry commit");
        }
        Ok(())
    })();
    if write_result.is_err() && temporary_created {
        let _ = std::fs::remove_file(&temporary);
    }
    write_result
}

fn derive_state_key(seed: &[u8; 32]) -> [u8; 32] {
    let mut hash = Blake2b512::new();
    hash.update(b"centeral/state-at-rest/v1");
    hash.update(seed);
    let digest = hash.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest[..32]);
    key
}

async fn encode_kv_operation(
    state: &Arc<Mutex<ServiceState>>,
    resource: &ResourceKey,
    key: String,
    value: Option<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let mut state = state.lock().await;
    let writer_id = if state.current_device_id.is_empty() {
        state.local_public_key.clone()
    } else {
        state.current_device_id.clone()
    };
    let writer = decode_public_key(&writer_id)?;
    let storage = storage_id(resource);
    let legacy_floor = state.next_mutation_sequence;
    let counter = state
        .kv_revision_sequences
        .entry(storage)
        .or_insert(legacy_floor);
    *counter = counter
        .checked_add(1)
        .ok_or_else(|| "kv mutation sequence exhausted".to_string())?;
    let revision = centeral_core::kv::Revision {
        counter: *counter,
        writer,
    };
    let operation = match value {
        Some(value) => centeral_core::kv::KvOp::put(key, value, revision),
        None => centeral_core::kv::KvOp::delete(key, revision),
    }
    .map_err(|error| error.to_string())?;
    operation.encode().map_err(|error| error.to_string())
}

fn encode_peer_frame(frame: &PeerFrame) -> Result<Vec<u8>, String> {
    serialize_with_limit(frame, crate::net::MAX_PEER_FRAME_SIZE)
        .map_err(|_| "peer frame exceeds maximum size".to_string())
}

async fn send_network_value(
    network: &Option<Arc<crate::net::Swarm>>,
    peer: [u8; 32],
    frame: &impl Serialize,
) -> Result<(), String> {
    let network = network
        .as_ref()
        .ok_or_else(|| "network is not running".to_string())?;
    let bytes = serialize_with_limit(frame, crate::net::MAX_PEER_FRAME_SIZE)
        .map_err(|_| "peer frame exceeds maximum size".to_string())?;
    network.send(peer, bytes).await
}

async fn send_network_frame(
    network: &Option<Arc<crate::net::Swarm>>,
    peer: [u8; 32],
    frame: &PeerFrame,
) -> Result<(), String> {
    send_network_value(network, peer, frame).await
}

#[cfg(not(target_os = "android"))]
async fn show_system_notification(app_id: &str, notification: NotificationRequest) -> bool {
    let app_id = app_id.to_string();
    tokio::task::spawn_blocking(move || {
        let mut system_notification = notify_rust::Notification::new();
        system_notification
            .appname(&app_id)
            .summary(&notification.title)
            .body(&notification.body);
        #[cfg(any(all(unix, not(target_os = "macos")), target_os = "windows"))]
        {
            let urgency = match notification.urgency {
                centeral_sdk::protocol::NotificationUrgency::Low => notify_rust::Urgency::Low,
                centeral_sdk::protocol::NotificationUrgency::Normal => notify_rust::Urgency::Normal,
                centeral_sdk::protocol::NotificationUrgency::Critical => {
                    notify_rust::Urgency::Critical
                }
            };
            system_notification.urgency(urgency);
        }
        system_notification.show().is_ok()
    })
    .await
    .unwrap_or(false)
}

#[cfg(target_os = "android")]
type AndroidNotifier = dyn Fn(&str, &NotificationRequest) -> bool + Send + Sync;

#[cfg(target_os = "android")]
static ANDROID_NOTIFIER: std::sync::OnceLock<Arc<AndroidNotifier>> = std::sync::OnceLock::new();

#[cfg(target_os = "android")]
pub fn set_android_notification_handler(
    handler: impl Fn(&str, &NotificationRequest) -> bool + Send + Sync + 'static,
) {
    let _ = ANDROID_NOTIFIER.set(Arc::new(handler));
}

#[cfg(target_os = "android")]
async fn show_system_notification(app_id: &str, notification: NotificationRequest) -> bool {
    ANDROID_NOTIFIER
        .get()
        .is_some_and(|handler| handler(app_id, &notification))
}

fn new_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

fn new_device_id() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

fn format_device_invite_code() -> String {
    let bytes = rand::random::<[u8; 10]>();
    let encoded = hex::encode_upper(bytes);
    format!(
        "CNT-{}-{}-{}-{}-{}",
        &encoded[0..4],
        &encoded[4..8],
        &encoded[8..12],
        &encoded[12..16],
        &encoded[16..20]
    )
}

fn pairing_code_reserved_for_other(
    reservations: &BTreeMap<String, String>,
    device_id: &str,
    code_hash: &str,
) -> bool {
    if reservations
        .get(device_id)
        .is_some_and(|pending_hash| pending_hash == code_hash)
    {
        return false;
    }
    reservations
        .values()
        .any(|pending_hash| pending_hash == code_hash)
}

fn hash_device_invite(code: &str) -> String {
    let mut hash = Blake2b512::new();
    hash.update(b"centeral device invite");
    hash.update(code.as_bytes());
    hex::encode(&hash.finalize()[..32])
}

fn local_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| format!("Centeral on {}", std::env::consts::OS))
}

fn rejected(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn fallback_name(value: &str, fallback: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{AppRegistration, ResourceRegistration, SessionTransport};

    fn test_account_revision(sequence: u64, writer_byte: u8) -> String {
        format!(
            "{:016x}{}{}",
            sequence,
            hex::encode([writer_byte; 32]),
            hex::encode([writer_byte; 8])
        )
    }

    fn resource(id: &str, kind: ResourceKind) -> ResourceRegistration {
        ResourceRegistration {
            id: id.into(),
            display_name: id.into(),
            kind,
            metadata: BTreeMap::new(),
        }
    }

    fn block_service_persistence(base_path: &Path) -> PathBuf {
        let service_path = base_path.join("service");
        let backup_path = base_path.join("service.rollback-test");
        std::fs::rename(&service_path, &backup_path).unwrap();
        std::fs::write(&service_path, b"not a directory").unwrap();
        backup_path
    }

    fn restore_service_persistence(base_path: &Path, backup_path: PathBuf) {
        std::fs::remove_file(base_path.join("service")).unwrap();
        std::fs::rename(backup_path, base_path.join("service")).unwrap();
    }

    #[test]
    fn list_response_budget_rejects_before_cloning_unbounded_state() {
        let small = vec!["ok".to_string(), "still-ok".to_string()];
        assert_eq!(
            bounded_list_response(small.iter(), "test list").unwrap(),
            small
        );

        let oversized = ["x".repeat(MAX_LIST_RESPONSE_BYTES)];
        assert!(matches!(
            bounded_list_response(oversized.iter(), "test list"),
            Err(Response::Error { code, .. }) if code == "response_limit"
        ));
    }

    #[test]
    fn tunnel_target_rollback_restores_duplicate_acl_positions() {
        let target = Target::Group {
            group_id: "group".into(),
        };
        let other = Target::Account {
            public_key: "11".repeat(32),
        };
        let mut state = ServiceState::default();
        state.tunnels.push(TunnelRecord {
            owner_app: "app".into(),
            id: "tunnel".into(),
            display_name: "Tunnel".into(),
            transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(),
            port: 1,
            allowed: vec![target.clone(), other.clone(), target.clone(), other.clone()],
        });

        let rollback = TunnelTargetRollback::snapshot(&state, &target);
        assert_eq!(rollback.entries, vec![(0, 0), (0, 2)]);
        state.tunnels[0].allowed.retain(|item| item != &target);
        rollback.restore(&mut state, &target);

        assert_eq!(
            state.tunnels[0].allowed,
            vec![target.clone(), other.clone(), target, other]
        );
    }

    #[test]
    fn resource_owner_changes_advance_resource_fingerprint() {
        let mut state = ServiceState::default();
        let before = resource_state_fingerprint(&state);
        state
            .resource_owners
            .insert("resource".into(), "aa".repeat(32));
        assert_ne!(resource_state_fingerprint(&state), before);
    }

    #[test]
    fn resource_account_preflight_restores_exact_state() {
        let mut state = ServiceState {
            local_public_key: "11".repeat(32),
            current_device_id: "22".repeat(32),
            next_mutation_sequence: 17,
            ..ServiceState::default()
        };
        state.apps.push(AppRecord {
            id: "app".into(),
            display_name: "App".into(),
            protocols: vec!["test".into()],
        });
        state
            .account_entity_revisions
            .apps
            .insert("app".into(), test_account_revision(15, 1));
        state
            .account_entity_fingerprints
            .apps
            .insert("app".into(), "aa".repeat(32));
        state.groups.push(GroupRecord {
            id: "unrelated-group".into(),
            name: "Unrelated".into(),
            members: Vec::new(),
            resources: Vec::new(),
            created_at: 1,
        });
        state
            .legacy_mutation_clocks
            .insert_id("unrelated-mutation")
            .unwrap();
        state.event_bytes.insert("app".into(), 4096);
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "app".into(),
                resource_id: "resource".into(),
            },
            display_name: "Resource".into(),
            kind: ResourceKind::KeyValue,
            public_key: "44".repeat(32),
            metadata: BTreeMap::new(),
        };
        let owner = (
            resource_entity_id(&resource.key),
            state.local_public_key.clone(),
        );
        let before = serde_json::to_value(&state).unwrap();
        let before_event_bytes = state.event_bytes.clone();

        preflight_resource_account_state(&mut state, Some(&resource), Some(&owner)).unwrap();

        assert_eq!(serde_json::to_value(&state).unwrap(), before);
        assert_eq!(state.event_bytes, before_event_bytes);
    }

    #[test]
    fn borrowed_account_state_size_matches_real_peer_frame() {
        let mut state = ServiceState {
            account_state_revision: "01".repeat(48),
            ..ServiceState::default()
        };
        state.apps.push(AppRecord {
            id: "app".into(),
            display_name: "App".into(),
            protocols: vec!["test".into()],
        });
        let owned = PeerFrame::AccountStateSync {
            revision: state.account_state_revision.clone(),
            revisions: state.account_state_revisions.clone(),
            entities: state.account_entity_revisions.clone(),
            connection_policy: state.connection_policy,
            apps: state.apps.clone(),
            resources: state.resources.clone(),
            resource_owners: state.resource_owners.clone(),
            people: state.people.clone(),
            connection_requests: state.connection_requests.clone(),
            pending_connection_decisions: state.pending_connection_decisions.clone(),
            pending_disconnects: state.pending_disconnects.clone(),
            tunnels: state.tunnels.clone(),
        };
        let encoded = CenteralService::encode_account_state_frame(&state).unwrap();
        assert_eq!(encode_peer_frame(&owned).unwrap(), encoded);
        assert_eq!(
            serialized_size_with_limit(&AccountStateFrameRef::from_state(&state), usize::MAX)
                .unwrap(),
            encoded.len()
        );
    }

    #[test]
    fn borrowed_group_sync_matches_real_peer_frame() {
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: "resource".into(),
        };
        let resource = ResourceRecord {
            key: key.clone(),
            display_name: "Resource".into(),
            kind: ResourceKind::KeyValue,
            public_key: "44".repeat(32),
            metadata: BTreeMap::from([("large".into(), "value".repeat(64))]),
        };
        let group = GroupRecord {
            id: "group".into(),
            name: "Group".into(),
            members: vec![GroupMember {
                public_key: "11".repeat(32),
                role: GroupRole::Admin,
            }],
            resources: vec![key.clone()],
            created_at: 1,
        };
        let owner_key = resource_entity_id(&key);
        let owner = "22".repeat(32);
        let mut state = ServiceState::default();
        state.resources.push(resource.clone());
        state.groups.push(group.clone());
        state
            .resource_owners
            .insert(owner_key.clone(), owner.clone());
        state
            .group_revisions
            .insert(group.id.clone(), "revision".into());

        let owned = PeerFrame::GroupSync {
            group: group.clone(),
            revision: "revision".into(),
            resources: vec![resource],
            resource_owners: BTreeMap::from([(owner_key, owner)]),
        };
        assert_eq!(
            CenteralService::encode_group_sync_frame(&state, &group).unwrap(),
            encode_peer_frame(&owned).unwrap()
        );
    }

    #[test]
    fn borrowed_payload_frames_match_owned_peer_frames() {
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "app".into(),
                resource_id: "resource".into(),
            },
            display_name: "Resource".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: "44".repeat(32),
            metadata: BTreeMap::new(),
        };
        let kind = ResourceMutationChunkKind::FilePut {
            path: "folder/file".into(),
        };
        let payload = b"borrowed payload".to_vec();
        let mutation = ResourceMutation::FilePut {
            path: "folder/file".into(),
            bytes: payload.clone(),
        };
        let owned_message = PeerFrame::Message {
            app_id: "app".into(),
            target: Target::Account {
                public_key: "33".repeat(32),
            },
            protocol: "chat".into(),
            payload: payload.clone(),
        };
        let message_target = Target::Account {
            public_key: "33".repeat(32),
        };
        let borrowed_message = MessageFrameRef {
            frame: "message",
            app_id: "app",
            target: &message_target,
            protocol: "chat",
            payload: &payload,
        };
        assert_eq!(
            serialize_with_limit(&borrowed_message, crate::net::MAX_PEER_FRAME_SIZE).unwrap(),
            encode_peer_frame(&owned_message).unwrap()
        );

        let owned_mutation = PeerFrame::ResourceMutation {
            group_id: "group".into(),
            resource: resource.clone(),
            mutation_id: "mutation".into(),
            mutation: mutation.clone(),
        };
        let borrowed_mutation = ResourceMutationFrameRef {
            frame: "resource_mutation",
            group_id: "group",
            resource: &resource,
            mutation_id: "mutation",
            mutation: ResourceMutationRef::from(&mutation),
        };
        assert_eq!(
            serialize_with_limit(&borrowed_mutation, crate::net::MAX_PEER_FRAME_SIZE).unwrap(),
            encode_peer_frame(&owned_mutation).unwrap()
        );

        let owned_chunk = PeerFrame::ResourceMutationChunk {
            group_id: "group".into(),
            resource: resource.clone(),
            mutation_id: "mutation".into(),
            kind: kind.clone(),
            index: 2,
            total: 5,
            bytes: payload.clone(),
        };
        let borrowed_chunk = ResourceMutationChunkFrameRef {
            frame: "resource_mutation_chunk",
            group_id: "group",
            resource: &resource,
            mutation_id: "mutation",
            kind: &kind,
            index: 2,
            total: 5,
            bytes: &payload,
        };
        assert_eq!(
            serialize_with_limit(&borrowed_chunk, crate::net::MAX_PEER_FRAME_SIZE).unwrap(),
            encode_peer_frame(&owned_chunk).unwrap()
        );

        let owned_session = PeerFrame::SessionPayload {
            app_id: "app".into(),
            session_id: "session".into(),
            payload: payload.clone(),
            datagram: false,
        };
        let borrowed_session = SessionPayloadFrameRef {
            frame: "session_payload",
            app_id: "app",
            session_id: "session",
            payload: &payload,
            datagram: false,
        };
        assert_eq!(
            serialize_with_limit(&borrowed_session, crate::net::MAX_PEER_FRAME_SIZE).unwrap(),
            encode_peer_frame(&owned_session).unwrap()
        );
    }

    #[test]
    fn account_revision_rejects_state_that_cannot_fit_peer_frame() {
        let mut state = ServiceState::default();
        state.apps.push(AppRecord {
            id: "app".into(),
            display_name: "x".repeat(crate::net::MAX_PEER_FRAME_SIZE + 1),
            protocols: Vec::new(),
        });
        assert!(prepare_account_state_revision_in_place(&mut state).is_err());
    }

    #[tokio::test]
    async fn peer_serialization_accounts_for_encryption_overhead() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let empty = PeerFrame::DevicePairDenied {
            reason: String::new(),
        };
        let overhead = serialized_size_with_limit(&empty, usize::MAX).unwrap();
        let mut reason = "x".repeat(crate::net::MAX_PEER_FRAME_SIZE - overhead);
        let exact = PeerFrame::DevicePairDenied {
            reason: reason.clone(),
        };
        assert_eq!(
            encode_peer_frame(&exact).unwrap().len(),
            crate::net::MAX_PEER_FRAME_SIZE
        );
        reason.push('x');
        let oversized = PeerFrame::DevicePairDenied { reason };
        assert!(encode_peer_frame(&oversized).is_err());
        assert!(
            service
                .serialize_peer_value(&oversized, "too large")
                .await
                .is_err()
        );
    }

    #[test]
    fn resource_mutation_clock_is_isolated_from_account_revision_clock() {
        let mut state = ServiceState {
            next_mutation_sequence: 7,
            ..ServiceState::default()
        };
        let revision = format!(
            "{:016x}{}{}{}",
            0xff_u64,
            "aa".repeat(32),
            "bb".repeat(32),
            "cc".repeat(8)
        );
        remember_resource_mutation(&mut state, "resource", &revision);
        assert_eq!(state.next_mutation_sequence, 7);
        assert_eq!(
            state.resource_mutation_sequences.get("resource"),
            Some(&0xff)
        );
    }

    #[test]
    fn legacy_mutation_clocks_compress_history_per_resource() {
        let first_storage = "aa".repeat(32);
        let second_storage = "bb".repeat(32);
        let ids = serde_json::json!([
            format!(
                "{:016x}{}{}{}",
                3_u64,
                "11".repeat(32),
                first_storage,
                "22".repeat(8)
            ),
            format!(
                "{:016x}{}{}{}",
                9_u64,
                "33".repeat(32),
                first_storage,
                "44".repeat(8)
            ),
            format!(
                "{:016x}{}{}{}",
                4_u64,
                "55".repeat(32),
                first_storage,
                "66".repeat(8)
            ),
            format!(
                "{:016x}{}{}{}",
                7_u64,
                "77".repeat(32),
                second_storage,
                "88".repeat(8)
            ),
            "99".repeat(32),
            "not-a-mutation-id",
        ]);

        let clocks: LegacyMutationClocks = serde_json::from_value(ids).unwrap();
        assert_eq!(clocks.0.len(), 2);
        assert_eq!(clocks.0.get(&first_storage), Some(&9));
        assert_eq!(clocks.0.get(&second_storage), Some(&7));
    }

    #[test]
    fn service_state_never_repersists_legacy_seen_mutations() {
        let storage = "aa".repeat(32);
        let mutation_id = format!(
            "{:016x}{}{}{}",
            5_u64,
            "11".repeat(32),
            storage,
            "22".repeat(8)
        );
        let mut value = serde_json::to_value(ServiceState::default()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("seen_mutations".into(), serde_json::json!([mutation_id]));

        let state: ServiceState = serde_json::from_value(value).unwrap();
        assert_eq!(state.legacy_mutation_clocks.0.get(&storage), Some(&5));
        let serialized = serde_json::to_value(&state).unwrap();
        assert!(serialized.get("seen_mutations").is_none());
    }

    fn test_file_resource_record(public_key: &str) -> ResourceRecord {
        ResourceRecord {
            key: ResourceKey {
                app_id: "app".into(),
                resource_id: "drive".into(),
            },
            display_name: "Drive".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: public_key.into(),
            metadata: BTreeMap::new(),
        }
    }

    fn test_file_mutation_id(resource: &ResourceRecord, sequence: u64) -> String {
        format!(
            "{:016x}{}{}{}",
            sequence,
            "11".repeat(32),
            storage_id(&resource.key),
            "22".repeat(8)
        )
    }

    fn test_file_intent(resource: ResourceRecord, sequence: u64) -> FileMutationIntent {
        let mutation_id = test_file_mutation_id(&resource, sequence);
        FileMutationIntent {
            resource,
            path: "notes/today.txt".into(),
            mutation_id,
            operation: FileMutationIntentOperation::Put {
                content_sha256: hex::encode(Sha256::digest(b"hello")),
                size: 5,
            },
            owner_to_insert: None,
            resource_was_present: true,
            bootstrap_guard: None,
            emit_resource_event: false,
        }
    }

    #[test]
    fn file_mutation_intent_round_trips_and_authenticates() {
        let intent = test_file_intent(test_file_resource_record(&"33".repeat(32)), 1);
        assert!(valid_file_mutation_intent(&intent));

        let plaintext = encode_file_mutation_intent(&intent, None).unwrap();
        let decoded = decode_file_mutation_intent(plaintext.clone(), None).unwrap();
        assert_eq!(decoded.path, intent.path);
        assert_eq!(decoded.mutation_id, intent.mutation_id);
        assert!(decode_file_mutation_intent(plaintext, Some(&[7; 32])).is_err());

        let key = [9u8; 32];
        let encrypted = encode_file_mutation_intent(&intent, Some(&key)).unwrap();
        assert!(encrypted.starts_with(FILE_MUTATION_INTENT_MAGIC));
        assert!(
            !encrypted
                .windows(intent.path.len())
                .any(|window| window == intent.path.as_bytes())
        );
        let decoded = decode_file_mutation_intent(encrypted.clone(), Some(&key)).unwrap();
        assert_eq!(decoded.path, intent.path);
        assert_eq!(decoded.mutation_id, intent.mutation_id);
        assert!(decode_file_mutation_intent(encrypted.clone(), Some(&[8; 32])).is_err());

        let mut tampered = encrypted;
        *tampered.last_mut().unwrap() ^= 1;
        assert!(decode_file_mutation_intent(tampered, Some(&key)).is_err());
    }

    #[test]
    fn file_mutation_intent_is_single_pending_record_per_resource_path() {
        let temp = tempfile::tempdir().unwrap();
        let resource = test_file_resource_record(&"33".repeat(32));
        let first = test_file_intent(resource.clone(), 1);
        let handle = persist_file_mutation_intent(temp.path(), None, &first).unwrap();
        assert_eq!(
            load_file_mutation_intents(temp.path(), None).unwrap().len(),
            1
        );

        let second = test_file_intent(resource, 2);
        assert!(persist_file_mutation_intent(temp.path(), None, &second).is_err());
        clear_file_mutation_intent(&handle).unwrap();
        let second_handle = persist_file_mutation_intent(temp.path(), None, &second).unwrap();
        clear_file_mutation_intent(&second_handle).unwrap();
        assert!(
            load_file_mutation_intents(temp.path(), None)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn file_mutation_intent_admission_is_atomic_at_global_limit() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let directory = file_mutation_intent_dir(temp.path());
        std::fs::create_dir_all(&directory).unwrap();
        for index in 0..MAX_FILE_MUTATION_INTENTS - 1 {
            std::fs::write(directory.join(format!("seed-{index:04}.intent")), b"x").unwrap();
        }

        let resource = test_file_resource_record(&"33".repeat(32));
        let mut first = test_file_intent(resource.clone(), 1);
        first.path = "first.txt".into();
        let mut second = test_file_intent(resource, 2);
        second.path = "second.txt".into();
        let barrier = Arc::new(tokio::sync::Barrier::new(3));

        let first_service = service.clone();
        let first_barrier = barrier.clone();
        let first_task = tokio::spawn(async move {
            first_barrier.wait().await;
            first_service.write_file_mutation_intent(&first).await
        });
        let second_service = service.clone();
        let second_barrier = barrier.clone();
        let second_task = tokio::spawn(async move {
            second_barrier.wait().await;
            second_service.write_file_mutation_intent(&second).await
        });
        barrier.wait().await;

        let first_result = first_task.await.unwrap();
        let second_result = second_task.await.unwrap();
        assert_ne!(first_result.is_ok(), second_result.is_ok());
        let count = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".intent"))
            })
            .count();
        assert_eq!(count, MAX_FILE_MUTATION_INTENTS);
    }

    #[tokio::test]
    async fn stale_bootstrap_file_intent_removes_orphan_backend() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: "orphan".into(),
        };
        let backend_path = service.resource_path(&key);
        let public_key = service
            .backends
            .create(backend_path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap();
        std::fs::create_dir_all(&backend_path).unwrap();
        std::fs::write(backend_path.join("orphan-marker"), b"orphan").unwrap();

        let resource = ResourceRecord {
            key,
            display_name: "Orphan".into(),
            kind: ResourceKind::Hyperdrive,
            public_key,
            metadata: BTreeMap::new(),
        };
        let mut intent = test_file_intent(resource.clone(), 3);
        intent.resource_was_present = false;
        intent.bootstrap_guard = Some(FileMutationBootstrapGuard::Account {
            resource_tombstone_revision: "stale-resource-tombstone".into(),
        });
        persist_file_mutation_intent(temp.path(), None, &intent).unwrap();

        service.recover_file_mutation_intents().await.unwrap();
        assert!(!backend_path.exists());
        assert!(
            load_file_mutation_intents(temp.path(), None)
                .unwrap()
                .is_empty()
        );
        assert!(
            !service
                .state
                .lock()
                .await
                .resources
                .iter()
                .any(|item| item.key == resource.key)
        );
    }

    #[tokio::test]
    async fn stale_bootstrap_intent_cannot_delete_backend_needed_by_valid_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: "multi-intent".into(),
        };
        let backend_path = service.resource_path(&key);
        let public_key = service
            .backends
            .create(backend_path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap();
        let resource = ResourceRecord {
            key,
            display_name: "Drive".into(),
            kind: ResourceKind::Hyperdrive,
            public_key,
            metadata: BTreeMap::new(),
        };

        let first_path = "first.txt".to_string();
        let second_path = "second.txt".to_string();
        let (stale_path, valid_path) = if file_mutation_intent_path_key(&resource.key, &first_path)
            < file_mutation_intent_path_key(&resource.key, &second_path)
        {
            (first_path, second_path)
        } else {
            (second_path, first_path)
        };
        service
            .backends
            .file(
                backend_path.clone(),
                FileOperation::Put(valid_path.clone(), Arc::new(b"hello".to_vec())),
            )
            .await
            .unwrap();

        let mut stale = test_file_intent(resource.clone(), 3);
        stale.path = stale_path;
        stale.resource_was_present = false;
        stale.bootstrap_guard = Some(FileMutationBootstrapGuard::Account {
            resource_tombstone_revision: "stale".into(),
        });
        let mut valid = test_file_intent(resource.clone(), 4);
        valid.path = valid_path.clone();
        valid.resource_was_present = false;
        valid.bootstrap_guard = Some(FileMutationBootstrapGuard::Account {
            resource_tombstone_revision: String::new(),
        });
        persist_file_mutation_intent(temp.path(), None, &stale).unwrap();
        persist_file_mutation_intent(temp.path(), None, &valid).unwrap();

        service.recover_file_mutation_intents().await.unwrap();
        assert!(
            service
                .state
                .lock()
                .await
                .resources
                .iter()
                .any(|item| item.key == resource.key)
        );
        assert!(backend_path.exists());
        match service
            .backends
            .file(backend_path, FileOperation::Get(valid_path))
            .await
            .unwrap()
        {
            FileResult::Value(Some(bytes)) => assert_eq!(bytes, b"hello"),
            _ => panic!("valid sibling intent lost its backend"),
        }
        assert!(
            load_file_mutation_intents(temp.path(), None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn file_mutation_bootstrap_guard_prevents_stale_resurrection() {
        let resource = test_file_resource_record(&"33".repeat(32));
        let mut state = ServiceState::default();
        let mut intent = test_file_intent(resource.clone(), 1);
        intent.resource_was_present = false;
        intent.bootstrap_guard = Some(FileMutationBootstrapGuard::Account {
            resource_tombstone_revision: String::new(),
        });
        assert!(file_mutation_bootstrap_guard_matches(&state, &intent));
        // Unrelated account changes must not invalidate a crash-applied resource
        // bootstrap. Only a tombstone for this resource generation does.
        state.account_state_revision = "unrelated-change".into();
        assert!(file_mutation_bootstrap_guard_matches(&state, &intent));
        state
            .account_entity_revisions
            .resource_tombstones
            .insert(resource_entity_id(&resource.key), "deleted".into());
        assert!(!file_mutation_bootstrap_guard_matches(&state, &intent));
        state.account_entity_revisions.resource_tombstones.clear();

        state.groups.push(GroupRecord {
            id: "group".into(),
            name: "Group".into(),
            members: Vec::new(),
            resources: vec![resource.key.clone()],
            created_at: 1,
        });
        state.group_revisions.insert("group".into(), "g1".into());
        intent.bootstrap_guard = Some(FileMutationBootstrapGuard::Group {
            group_id: "group".into(),
            revision: "g1".into(),
        });
        assert!(file_mutation_bootstrap_guard_matches(&state, &intent));
        state.group_revisions.insert("group".into(), "g2".into());
        assert!(!file_mutation_bootstrap_guard_matches(&state, &intent));
    }

    #[tokio::test]
    async fn committed_file_intent_reconciles_without_restart() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: "drive".into(),
        };
        let public_key = service
            .backends
            .create(service.resource_path(&key), ResourceKind::Hyperdrive)
            .await
            .unwrap();
        let resource = test_file_resource_record(&public_key);
        {
            let mut state = service.state.lock().await;
            state.resources.push(resource.clone());
            let owner = state.local_public_key.clone();
            state
                .resource_owners
                .insert(resource_entity_id(&resource.key), owner);
            prepare_account_state_revision_in_place(&mut state).unwrap();
            service.persist(&state).unwrap();
        }

        let intent = test_file_intent(resource.clone(), 7);
        let mutation_id = intent.mutation_id.clone();
        persist_file_mutation_intent(temp.path(), None, &intent).unwrap();
        {
            let mut state = service.state.lock().await;
            let storage = storage_id(&resource.key);
            advance_resource_mutation_clock(&mut state, &storage, &mutation_id);
            state
                .file_revisions
                .entry(storage)
                .or_default()
                .insert(intent.path.clone(), mutation_id.clone());
        }

        service
            .reconcile_committed_file_mutation_intent(&resource, &intent.path)
            .await
            .unwrap();
        assert!(
            load_file_mutation_intents(temp.path(), None)
                .unwrap()
                .is_empty()
        );
        let persisted = load_state(temp.path(), None).unwrap();
        assert_eq!(
            persisted
                .file_revisions
                .get(&storage_id(&resource.key))
                .and_then(|paths| paths.get(&intent.path)),
            Some(&mutation_id)
        );

        let mut next = test_file_intent(resource, 8);
        next.path = intent.path;
        let handle = service.write_file_mutation_intent(&next).await.unwrap();
        clear_file_mutation_intent(&handle).unwrap();
    }

    #[tokio::test]
    async fn startup_recovery_finishes_applied_file_mutation_intent() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: "drive".into(),
        };
        let backend_path = service.resource_path(&key);
        let public_key = service
            .backends
            .create(backend_path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap();
        let resource = test_file_resource_record(&public_key);
        {
            let mut state = service.state.lock().await;
            state.resources.push(resource.clone());
            let owner = state.local_public_key.clone();
            state
                .resource_owners
                .insert(resource_entity_id(&resource.key), owner);
            prepare_account_state_revision_in_place(&mut state).unwrap();
            service.persist(&state).unwrap();
        }
        let intent = test_file_intent(resource.clone(), 7);
        let mutation_id = intent.mutation_id.clone();
        let handle = persist_file_mutation_intent(temp.path(), None, &intent).unwrap();
        service
            .backends
            .file(
                backend_path.clone(),
                FileOperation::Put(intent.path.clone(), Arc::new(b"hello".to_vec())),
            )
            .await
            .unwrap();
        assert!(handle.path.exists());
        service.backends.close(backend_path.clone()).await.unwrap();
        drop(service);

        let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
        reopened.recover_file_mutation_intents().await.unwrap();
        let storage = storage_id(&resource.key);
        {
            let state = reopened.state.lock().await;
            assert_eq!(
                state
                    .file_revisions
                    .get(&storage)
                    .and_then(|paths| paths.get(&intent.path)),
                Some(&mutation_id)
            );
            assert!(
                !state
                    .file_tombstones
                    .get(&storage)
                    .is_some_and(|paths| paths.contains(&intent.path))
            );
            assert_eq!(state.resource_mutation_sequences.get(&storage), Some(&7));
        }
        assert!(
            load_file_mutation_intents(temp.path(), None)
                .unwrap()
                .is_empty()
        );
        match reopened
            .backends
            .file(backend_path, FileOperation::Get(intent.path))
            .await
            .unwrap()
        {
            FileResult::Value(Some(bytes)) => assert_eq!(bytes, b"hello"),
            _ => panic!("recovered file was not readable"),
        }
    }

    #[tokio::test]
    async fn startup_recovery_discards_unapplied_file_mutation_intent() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: "drive".into(),
        };
        let backend_path = service.resource_path(&key);
        let public_key = service
            .backends
            .create(backend_path.clone(), ResourceKind::Hyperdrive)
            .await
            .unwrap();
        let resource = test_file_resource_record(&public_key);
        {
            let mut state = service.state.lock().await;
            state.resources.push(resource.clone());
            let owner = state.local_public_key.clone();
            state
                .resource_owners
                .insert(resource_entity_id(&resource.key), owner);
            prepare_account_state_revision_in_place(&mut state).unwrap();
            service.persist(&state).unwrap();
        }
        let intent = test_file_intent(resource.clone(), 8);
        persist_file_mutation_intent(temp.path(), None, &intent).unwrap();
        service.backends.close(backend_path).await.unwrap();
        drop(service);

        let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
        reopened.recover_file_mutation_intents().await.unwrap();
        let storage = storage_id(&resource.key);
        let state = reopened.state.lock().await;
        assert!(
            state
                .file_revisions
                .get(&storage)
                .is_none_or(|paths| !paths.contains_key(&intent.path))
        );
        drop(state);
        assert!(
            load_file_mutation_intents(temp.path(), None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn startup_migrates_persisted_core_dedupe_into_resource_clock() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: "log".into(),
        };
        let storage = storage_id(&key);
        let mutation_id = format!(
            "{:016x}{}{}{}",
            0x2a_u64,
            "11".repeat(32),
            storage,
            "22".repeat(8)
        );
        let registry = {
            let mut state = service.state.blocking_lock();
            state.resource_mutation_sequences.clear();
            let mut value = serde_json::to_value(&*state).unwrap();
            value
                .as_object_mut()
                .unwrap()
                .insert("seen_mutations".into(), serde_json::json!([mutation_id]));
            serde_json::to_vec(&value).unwrap()
        };
        drop(service);
        let path = state_path(temp.path());
        std::fs::write(&path, registry).unwrap();

        let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let state = reopened.state.blocking_lock();
        assert!(state.legacy_mutation_clocks.is_empty());
        assert_eq!(state.resource_mutation_sequences.get(&storage), Some(&0x2a));
    }

    #[tokio::test]
    async fn kv_revision_clock_is_scoped_per_resource() {
        let state = Arc::new(Mutex::new(ServiceState {
            local_public_key: hex::encode([1u8; 32]),
            current_device_id: hex::encode([2u8; 32]),
            next_mutation_sequence: 7,
            ..ServiceState::default()
        }));
        let first = ResourceKey {
            app_id: "app".into(),
            resource_id: "first".into(),
        };
        let second = ResourceKey {
            app_id: "app".into(),
            resource_id: "second".into(),
        };

        let first_a = centeral_core::kv::KvOp::decode(
            &encode_kv_operation(&state, &first, "k".into(), Some(vec![1]))
                .await
                .unwrap(),
        )
        .unwrap();
        let first_b = centeral_core::kv::KvOp::decode(
            &encode_kv_operation(&state, &first, "k".into(), Some(vec![2]))
                .await
                .unwrap(),
        )
        .unwrap();
        let second_a = centeral_core::kv::KvOp::decode(
            &encode_kv_operation(&state, &second, "k".into(), Some(vec![3]))
                .await
                .unwrap(),
        )
        .unwrap();

        let state = state.lock().await;
        assert_eq!(state.next_mutation_sequence, 7);
        assert_eq!(first_a.revision.counter, 8);
        assert_eq!(first_b.revision.counter, 9);
        assert_eq!(second_a.revision.counter, 8);
    }

    #[test]
    fn explicit_entity_metadata_does_not_reserve_tombstones_for_live_entities() {
        let local_tombstones = (0..MAX_REPLICATION_TOMBSTONES - 1)
            .map(|index| (format!("dead-{index}"), "1".to_string()))
            .collect::<BTreeMap<_, _>>();
        let local_active = ["live-a".to_string(), "live-b".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>();
        let incoming_active = local_active.clone();
        let local_revisions = local_active
            .iter()
            .map(|id| (id.clone(), "1".to_string()))
            .collect::<BTreeMap<_, _>>();
        let incoming_revisions = [("live-a".to_string(), "2".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>();

        assert!(tombstone_union_within_limit(
            &local_tombstones,
            &BTreeMap::new(),
            local_active.iter().map(|id| Cow::Borrowed(id.as_str())),
            incoming_active.iter().map(|id| Cow::Borrowed(id.as_str())),
            &local_revisions,
            &incoming_revisions,
            "2",
            "",
        ));
    }

    #[test]
    fn legacy_snapshot_reserves_only_actual_implied_deletions() {
        let local_tombstones = (0..MAX_REPLICATION_TOMBSTONES - 1)
            .map(|index| (format!("dead-{index}"), "1".to_string()))
            .collect::<BTreeMap<_, _>>();
        let local_active = ["keep".to_string(), "delete".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>();
        let incoming_active = ["keep".to_string()].into_iter().collect::<BTreeSet<_>>();
        let local_revisions = local_active
            .iter()
            .map(|id| (id.clone(), "1".to_string()))
            .collect::<BTreeMap<_, _>>();

        assert!(tombstone_union_within_limit(
            &local_tombstones,
            &BTreeMap::new(),
            local_active.iter().map(|id| Cow::Borrowed(id.as_str())),
            incoming_active.iter().map(|id| Cow::Borrowed(id.as_str())),
            &local_revisions,
            &BTreeMap::new(),
            "2",
            "1",
        ));

        let mut two_missing = local_active.clone();
        two_missing.insert("delete-2".to_string());
        let mut revisions = local_revisions;
        revisions.insert("delete-2".into(), "1".into());
        assert!(!tombstone_union_within_limit(
            &local_tombstones,
            &BTreeMap::new(),
            two_missing.iter().map(|id| Cow::Borrowed(id.as_str())),
            incoming_active.iter().map(|id| Cow::Borrowed(id.as_str())),
            &revisions,
            &BTreeMap::new(),
            "2",
            "1",
        ));
    }

    #[test]
    fn account_state_shape_rejects_duplicate_entities_and_orphan_owners() {
        let app = AppRecord {
            id: "app".into(),
            display_name: "App".into(),
            protocols: Vec::new(),
        };
        assert!(!valid_account_state_shape(
            &[app.clone(), app],
            &[],
            &BTreeMap::new(),
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        ));

        let owners = [("missing-resource".to_string(), hex::encode([4u8; 32]))]
            .into_iter()
            .collect();
        assert!(!valid_account_state_shape(
            &[],
            &[],
            &owners,
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        ));
    }

    #[test]
    fn resource_entity_ids_parse_canonically_for_owner_membership() {
        let key = ResourceKey {
            app_id: "files.app".into(),
            resource_id: "documents".into(),
        };
        let entity_id = resource_entity_id(&key);
        assert_eq!(
            resource_entity_parts(&entity_id),
            Some((key.app_id.as_str(), key.resource_id.as_str()))
        );
        assert_eq!(resource_entity_parts("2:édocs"), Some(("é", "docs")));
        assert!(resource_entity_parts("1:édocs").is_none());
        assert!(resource_entity_parts("09:files.appdocuments").is_none());
        assert!(resource_entity_parts("x:files.appdocuments").is_none());

        let resource = ResourceRecord {
            key: key.clone(),
            display_name: "Documents".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: hex::encode([7_u8; 32]),
            metadata: BTreeMap::new(),
        };
        let owner = hex::encode([8_u8; 32]);
        assert!(valid_account_state_shape(
            &[],
            std::slice::from_ref(&resource),
            &BTreeMap::from([(entity_id, owner.clone())]),
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        ));
        assert!(!valid_account_state_shape(
            &[],
            &[resource],
            &BTreeMap::from([("09:files.appdocuments".into(), owner)]),
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        ));
    }

    #[test]
    fn resource_mutation_kind_must_match_registered_backend() {
        assert!(CenteralService::resource_mutation_kind_matches(
            ResourceKind::AppendOnlyLog,
            &ResourceMutation::CoreBlock { block: Vec::new() },
        ));
        assert!(!CenteralService::resource_mutation_kind_matches(
            ResourceKind::Hyperdrive,
            &ResourceMutation::CoreBlock { block: Vec::new() },
        ));
        assert!(CenteralService::resource_chunk_kind_matches(
            ResourceKind::Hyperdrive,
            &ResourceMutationChunkKind::FilePut {
                path: "file".into()
            },
        ));
        assert!(!CenteralService::resource_chunk_kind_matches(
            ResourceKind::AppendOnlyLog,
            &ResourceMutationChunkKind::FilePut {
                path: "file".into()
            },
        ));
    }

    #[test]
    fn device_record_shape_rejects_oversized_or_invalid_identity() {
        let mut device = DeviceRecord {
            id: hex::encode([7u8; 32]),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        };
        assert!(valid_device_record_shape(&device));
        device.name = "x".repeat(MAX_DEVICE_NAME_BYTES + 1);
        assert!(!valid_device_record_shape(&device));
        device.name = "Phone".into();
        device.id = "not-a-public-key".into();
        assert!(!valid_device_record_shape(&device));
    }

    #[test]
    fn replicated_record_shapes_bound_untrimmed_text_fields() {
        let padding = " ".repeat(MAX_DISPLAY_NAME_BYTES + 1);
        let app = AppRecord {
            id: "app".into(),
            display_name: format!("{padding}App"),
            protocols: Vec::new(),
        };
        assert!(!valid_app_record_shape(&app));

        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "app".into(),
                resource_id: "resource".into(),
            },
            display_name: format!("{padding}Resource"),
            kind: ResourceKind::Hyperdrive,
            public_key: hex::encode([8u8; 32]),
            metadata: BTreeMap::new(),
        };
        assert!(!valid_resource_record_shape(&resource));

        let mut device = DeviceRecord {
            id: hex::encode([9u8; 32]),
            name: format!("{}Phone", " ".repeat(MAX_DEVICE_NAME_BYTES + 1)),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        };
        assert!(!valid_device_record_shape(&device));
        device.name = "Phone".into();
        device.platform = format!("{}android", " ".repeat(MAX_DEVICE_PLATFORM_BYTES + 1));
        assert!(!valid_device_record_shape(&device));

        let tunnel = TunnelRecord {
            owner_app: "app".into(),
            id: "tunnel".into(),
            display_name: "Tunnel".into(),
            transport: TunnelTransport::Tcp,
            host: format!("{}localhost", " ".repeat(MAX_TUNNEL_HOST_BYTES + 1)),
            port: 1,
            allowed: Vec::new(),
        };
        assert!(!valid_tunnel_record_shape(&tunnel));
    }

    #[test]
    fn tombstone_preflight_allows_resurrection_and_replacement_at_cap() {
        let mut local_tombstones = (0..MAX_REPLICATION_TOMBSTONES)
            .map(|index| (format!("dead-{index}"), "1".to_string()))
            .collect::<BTreeMap<_, _>>();
        local_tombstones.insert("resurrect".into(), "1".into());
        local_tombstones.remove("dead-0");
        let local_active = ["replace".to_string()].into_iter().collect::<BTreeSet<_>>();
        let incoming_active = ["resurrect".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>();
        let local_revisions = [("replace".to_string(), "1".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let incoming_revisions = [("resurrect".to_string(), "2".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let incoming_tombstones = [("replace".to_string(), "2".to_string())]
            .into_iter()
            .collect::<BTreeMap<_, _>>();

        assert!(tombstone_union_within_limit(
            &local_tombstones,
            &incoming_tombstones,
            local_active.iter().map(|id| Cow::Borrowed(id.as_str())),
            incoming_active.iter().map(|id| Cow::Borrowed(id.as_str())),
            &local_revisions,
            &incoming_revisions,
            "2",
            "",
        ));
    }

    #[test]
    fn malformed_revision_prefix_cannot_advance_ordering_clock() {
        assert_eq!(
            mutation_sequence(&format!("ffffffffffffffff{}", "a".repeat(65))),
            None
        );
        assert_eq!(mutation_sequence(&"f".repeat(96)), Some(u64::MAX));
        assert_eq!(mutation_sequence(&"f".repeat(160)), Some(u64::MAX));
    }

    #[test]
    fn resource_mutation_id_parser_rejects_non_ascii_without_panicking() {
        let id = format!("{}é{}", "a".repeat(79), "b".repeat(79));
        assert!(resource_storage_id_from_mutation_id(&id).is_none());
    }

    #[test]
    fn group_revision_clock_is_isolated_from_account_revision_clock() {
        let mut state = ServiceState {
            next_mutation_sequence: 11,
            ..ServiceState::default()
        };
        let revision = format!("{:016x}{}{}", 0x100_u64, "bb".repeat(32), "cc".repeat(8));
        advance_group_revision_clock(&mut state, "group", &revision);
        assert_eq!(state.next_mutation_sequence, 11);
        assert_eq!(state.group_revision_sequences.get("group"), Some(&0x100));
    }

    #[test]
    fn persisted_event_repair_enforces_registered_apps_and_queue_limits() {
        let mut state = ServiceState::default();
        state.apps.push(AppRecord {
            id: "events.app".into(),
            display_name: "Events".into(),
            protocols: Vec::new(),
        });
        let events = state.events.entry("events.app".into()).or_default();
        for sequence in 0..=MAX_EVENTS_PER_APP as u64 {
            events.push_back(
                EventRecord {
                    sequence,
                    created_at: sequence,
                    event: Event::NotificationDelivered { tag: None },
                }
                .into(),
            );
        }
        events.push_back(
            EventRecord {
                sequence: 99_999,
                created_at: 0,
                event: Event::Message {
                    from: hex::encode([1u8; 32]),
                    target: Target::device(hex::encode([2u8; 32])),
                    protocol: "events.test".into(),
                    payload: vec![0; MAX_EVENT_BYTES_PER_APP + 1],
                },
            }
            .into(),
        );
        state.events.insert(
            "removed.app".into(),
            VecDeque::from([EventRecord {
                sequence: 1,
                created_at: 1,
                event: Event::NotificationDelivered { tag: None },
            }
            .into()]),
        );

        assert!(sanitize_persisted_events(&mut state));
        assert!(!state.events.contains_key("removed.app"));
        let events = state.events.get("events.app").unwrap();
        assert!(
            !events.is_empty(),
            "oversized tail must not erase valid persisted history"
        );
        assert!(events.iter().all(|record| record.sequence != 99_999));
        assert!(events.len() <= MAX_EVENTS_PER_APP);
        let payload_bytes = events.iter().fold(0usize, |total, record| {
            total.saturating_add(event_record_bytes(record))
        });
        assert!(payload_bytes <= MAX_EVENT_BYTES_PER_APP);
        assert_eq!(
            state.event_bytes.get("events.app").copied().unwrap_or(0),
            payload_bytes
        );
        assert_eq!(state.event_total_bytes, payload_bytes);
    }

    #[test]
    fn stored_event_record_preserves_sdk_wire_shape_and_cached_size() {
        for (sequence, created_at) in [(0, 0), (9, 99), (10, 100), (u64::MAX, u64::MAX)] {
            let sdk = EventRecord {
                sequence,
                created_at,
                event: Event::NotificationDelivered {
                    tag: Some("wire/\"escaped\"/🗓".into()),
                },
            };
            let stored = StoredEventRecord::from(sdk.clone());
            let encoded = serde_json::to_vec(&stored).unwrap();
            assert_eq!(encoded, serde_json::to_vec(&sdk).unwrap());
            assert_eq!(event_record_bytes(&stored), encoded.len());
            let decoded: StoredEventRecord = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded.to_event_record(), sdk);
            assert_eq!(event_record_bytes(&decoded), encoded.len());
        }
    }

    #[test]
    fn broadcast_event_queues_share_immutable_payload() {
        let mut state = ServiceState::default();
        for id in ["one", "two", "three"] {
            state.apps.push(AppRecord {
                id: id.into(),
                display_name: id.into(),
                protocols: Vec::new(),
            });
        }
        broadcast_event(
            &mut state,
            Event::GroupChanged(GroupRecord {
                id: "group".into(),
                name: "Shared".into(),
                members: vec![GroupMember {
                    public_key: "11".repeat(32),
                    role: GroupRole::Member,
                }],
                resources: Vec::new(),
                created_at: 1,
            }),
        );

        let one = &state.events["one"][0];
        let two = &state.events["two"][0];
        let three = &state.events["three"][0];
        assert!(Arc::ptr_eq(&one.event, &two.event));
        assert!(Arc::ptr_eq(&one.event, &three.event));
        assert_eq!(one.sequence + 1, two.sequence);
        assert_eq!(two.sequence + 1, three.sequence);
    }

    #[test]
    fn oversized_live_event_does_not_evict_existing_queue() {
        let mut state = ServiceState::default();
        push_event(
            &mut state,
            "events.app",
            Event::NotificationDelivered {
                tag: Some("keep".into()),
            },
        );
        let before = state.events.get("events.app").cloned().unwrap();
        let before_bytes = state.event_bytes.get("events.app").copied();
        let before_total_bytes = state.event_total_bytes;
        push_event(
            &mut state,
            "events.app",
            Event::Message {
                from: hex::encode([1u8; 32]),
                target: Target::device(hex::encode([2u8; 32])),
                protocol: "events.test".into(),
                payload: vec![0; MAX_EVENT_BYTES_PER_APP + 1],
            },
        );
        assert_eq!(state.events.get("events.app"), Some(&before));
        assert_eq!(state.event_bytes.get("events.app").copied(), before_bytes);
        assert_eq!(state.event_total_bytes, before_total_bytes);
    }

    #[test]
    fn structured_events_count_toward_queue_byte_budget() {
        let mut state = ServiceState::default();
        let event = Event::GroupChanged(GroupRecord {
            id: "group".into(),
            name: "Group".into(),
            members: (0..1_024)
                .map(|index| GroupMember {
                    public_key: format!("{index:064x}"),
                    role: GroupRole::Member,
                })
                .collect(),
            resources: Vec::new(),
            created_at: 1,
        });
        for _ in 0..MAX_EVENTS_PER_APP {
            push_event(&mut state, "events.app", event.clone());
        }

        let events = state.events.get("events.app").unwrap();
        assert!(events.len() < MAX_EVENTS_PER_APP);
        let bytes = events.iter().fold(0usize, |total, record| {
            total.saturating_add(event_record_bytes(record))
        });
        assert!(bytes <= MAX_EVENT_BYTES_PER_APP);
        assert_eq!(state.event_bytes.get("events.app"), Some(&bytes));
        assert_eq!(state.event_total_bytes, bytes);
    }

    #[test]
    fn aggregate_event_budget_rejects_new_queue_atomically() {
        let mut state = ServiceState {
            event_total_bytes: MAX_EVENT_BYTES_TOTAL,
            ..ServiceState::default()
        };
        push_event(
            &mut state,
            "events.app",
            Event::NotificationDelivered {
                tag: Some("new".into()),
            },
        );

        assert_eq!(state.event_total_bytes, MAX_EVENT_BYTES_TOTAL);
        assert_eq!(state.event_bytes.get("events.app"), None);
        assert!(!state.events.contains_key("events.app"));
    }

    #[test]
    fn aggregate_event_rejection_preserves_existing_queue_and_rollback_state() {
        let mut state = ServiceState::default();
        push_event(
            &mut state,
            "producer.app",
            Event::NotificationDelivered {
                tag: Some("old".into()),
            },
        );
        let previous_events = state.events.get("producer.app").cloned().unwrap();
        let previous_bytes = state.event_bytes.get("producer.app").copied().unwrap();
        let previous_sequence = state.next_event_sequence;

        // Model the rest of the service consuming the aggregate budget. The
        // producer's own old queue is too small to create enough room for a new
        // record, so enqueue must leave it untouched rather than draining it.
        state.event_total_bytes = MAX_EVENT_BYTES_TOTAL;
        let rollback = push_event_with_rollback(
            &mut state,
            "producer.app",
            Event::Message {
                from: hex::encode([1u8; 32]),
                target: Target::device(hex::encode([2u8; 32])),
                protocol: "events.test".into(),
                payload: vec![0; 4 * 1024],
            },
        );
        assert!(!rollback.added);
        assert!(rollback.evicted.is_empty());
        assert_eq!(state.events.get("producer.app").unwrap(), &previous_events);
        assert_eq!(state.event_bytes.get("producer.app"), Some(&previous_bytes));
        assert_eq!(state.event_total_bytes, MAX_EVENT_BYTES_TOTAL);

        restore_app_event_push(&mut state, rollback);
        assert_eq!(state.events.get("producer.app").unwrap(), &previous_events);
        assert_eq!(state.event_bytes.get("producer.app"), Some(&previous_bytes));
        assert_eq!(state.next_event_sequence, previous_sequence);
    }

    #[test]
    fn single_event_rollback_restores_evicted_queue_prefix() {
        let mut state = ServiceState::default();
        for index in 0..MAX_EVENTS_PER_APP {
            push_event(
                &mut state,
                "events.app",
                Event::NotificationDelivered {
                    tag: Some(index.to_string()),
                },
            );
        }
        let previous_sequence = state.next_event_sequence;
        let previous_events = state.events.get("events.app").cloned().unwrap();
        let previous_bytes = state.event_bytes.get("events.app").copied();
        let previous_total_bytes = state.event_total_bytes;

        let rollback = push_event_with_rollback(
            &mut state,
            "events.app",
            Event::NotificationDelivered {
                tag: Some("new".into()),
            },
        );
        assert_eq!(state.events["events.app"].len(), MAX_EVENTS_PER_APP);
        assert_ne!(state.events["events.app"], previous_events);

        restore_app_event_push(&mut state, rollback);
        assert_eq!(state.next_event_sequence, previous_sequence);
        assert_eq!(state.events["events.app"], previous_events);
        assert_eq!(state.event_bytes.get("events.app").copied(), previous_bytes);
        assert_eq!(state.event_total_bytes, previous_total_bytes);
    }

    #[test]
    fn persisted_events_exclude_transient_session_payloads() {
        let mut state = ServiceState::default();
        push_event(
            &mut state,
            "app",
            Event::SessionData {
                session_id: "session".into(),
                payload: vec![1, 2, 3],
            },
        );
        push_event(
            &mut state,
            "app",
            Event::SessionChanged(SessionRecord {
                id: "session".into(),
                owner_app: "app".into(),
                target: Target::Account {
                    public_key: "11".repeat(32),
                },
                protocol: "app.test".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::new(),
                created_at: 1,
            }),
        );
        let encoded = serde_json::to_value(&state).unwrap();
        let events = encoded["events"]["app"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"]["type"], "session_changed");
    }

    fn test_session(id: String, status: SessionStatus, created_at: u64) -> SessionRecord {
        SessionRecord {
            id,
            owner_app: "app".into(),
            target: Target::Account {
                public_key: "11".repeat(32),
            },
            protocol: "app.echo".into(),
            transport: SessionTransport::ReliableStream,
            status,
            metadata: BTreeMap::new(),
            created_at,
        }
    }

    #[test]
    fn session_capacity_prunes_oldest_terminal_history() {
        let mut state = ServiceState {
            sessions: (0..MAX_DURABLE_SESSIONS)
                .map(|index| {
                    let status = if index == 3 {
                        SessionStatus::Closed
                    } else {
                        SessionStatus::Open
                    };
                    test_session(format!("session-{index}"), status, index as u64)
                })
                .collect(),
            ..ServiceState::default()
        };
        state.session_routes.insert("session-3".into(), Vec::new());

        assert!(CenteralService::ensure_session_capacity(&mut state).is_some());
        assert_eq!(state.sessions.len(), MAX_DURABLE_SESSIONS - 1);
        assert!(
            !state
                .sessions
                .iter()
                .any(|session| session.id == "session-3")
        );
        assert!(!state.session_routes.contains_key("session-3"));
    }

    #[test]
    fn new_session_rollback_restores_capacity_eviction_and_event_queue() {
        let mut state = ServiceState {
            sessions: (0..MAX_DURABLE_SESSIONS)
                .map(|index| {
                    let status = if index == 3 {
                        SessionStatus::Closed
                    } else {
                        SessionStatus::Open
                    };
                    test_session(format!("session-{index}"), status, index as u64)
                })
                .collect(),
            ..ServiceState::default()
        };
        let removed_routes = vec![SessionRoute {
            account_public_key: "22".repeat(32),
            device_id: None,
            initiated_by_local: false,
            status: SessionStatus::Closed,
        }];
        state
            .session_routes
            .insert("session-3".into(), removed_routes.clone());
        push_event(
            &mut state,
            "test.app",
            Event::NotificationDelivered {
                tag: Some("old".into()),
            },
        );
        let previous_sequence = state.next_event_sequence;
        let previous_events = state.events.get("test.app").cloned();
        let previous_new_routes = vec![SessionRoute {
            account_public_key: "33".repeat(32),
            device_id: None,
            initiated_by_local: true,
            status: SessionStatus::Requested,
        }];
        state
            .session_routes
            .insert("new-session".into(), previous_new_routes.clone());

        let capacity = CenteralService::ensure_session_capacity(&mut state).unwrap();
        let session = test_session("new-session".into(), SessionStatus::Requested, u64::MAX);
        let previous_routes = state.session_routes.get(&session.id).cloned();
        state.sessions.push(session.clone());
        state.session_routes.insert(session.id.clone(), Vec::new());
        let event = push_event_with_rollback(
            &mut state,
            "test.app",
            Event::SessionChanged(session.clone()),
        );

        restore_new_session(
            &mut state,
            NewSessionRollback {
                session_id: session.id,
                previous_routes,
                capacity,
                event,
            },
        );

        assert_eq!(state.sessions.len(), MAX_DURABLE_SESSIONS);
        assert_eq!(state.sessions[3].id, "session-3");
        assert_eq!(state.session_routes["session-3"], removed_routes);
        assert_eq!(state.session_routes["new-session"], previous_new_routes);
        assert_eq!(state.next_event_sequence, previous_sequence);
        assert_eq!(state.events.get("test.app").cloned(), previous_events);
    }

    #[test]
    fn session_mutation_rollback_restores_exact_prior_state() {
        let mut state = ServiceState::default();
        let original_session = test_session("rollback-session".into(), SessionStatus::Requested, 7);
        let original_routes = vec![SessionRoute {
            account_public_key: "22".repeat(32),
            device_id: Some("33".repeat(32)),
            initiated_by_local: true,
            status: SessionStatus::Requested,
        }];
        state.sessions.push(original_session.clone());
        state
            .session_routes
            .insert(original_session.id.clone(), original_routes.clone());
        push_event(
            &mut state,
            "app",
            Event::NotificationDelivered {
                tag: Some("before".into()),
            },
        );
        let original_events = state.events.get("app").cloned();
        let original_event_bytes = state.event_bytes.get("app").copied();
        let original_sequence = state.next_event_sequence;

        let mut rollback = SessionMutationRollback::default();
        rollback.snapshot(&state, &original_session.id);
        state.sessions[0].status = SessionStatus::Open;
        state.session_routes.get_mut(&original_session.id).unwrap()[0].status = SessionStatus::Open;
        let changed = state.sessions[0].clone();
        rollback.events.push(push_event_with_rollback(
            &mut state,
            "app",
            Event::SessionChanged(changed),
        ));

        // Snapshotting the same session more than once must still unwind to the
        // state before the first mutation, not merely to the previous mutation.
        rollback.snapshot(&state, &original_session.id);
        state.sessions[0].status = SessionStatus::Closed;
        state.session_routes.get_mut(&original_session.id).unwrap()[0].status =
            SessionStatus::Closed;
        let changed = state.sessions[0].clone();
        rollback.events.push(push_event_with_rollback(
            &mut state,
            "app",
            Event::SessionChanged(changed),
        ));

        let orphan_id = "orphan-route".to_string();
        let orphan_routes = vec![SessionRoute {
            account_public_key: "44".repeat(32),
            device_id: None,
            initiated_by_local: false,
            status: SessionStatus::Open,
        }];
        state
            .session_routes
            .insert(orphan_id.clone(), orphan_routes.clone());
        rollback.snapshot(&state, &orphan_id);
        state.session_routes.remove(&orphan_id);

        rollback.restore(&mut state);

        assert_eq!(state.sessions[0], original_session);
        assert_eq!(state.session_routes[&original_session.id], original_routes);
        assert_eq!(state.session_routes[&orphan_id], orphan_routes);
        assert_eq!(state.events.get("app").cloned(), original_events);
        assert_eq!(state.event_bytes.get("app").copied(), original_event_bytes);
        assert_eq!(state.next_event_sequence, original_sequence);
    }

    #[test]
    fn account_route_closure_keeps_orphan_route_rollback_semantics() {
        let account = "55".repeat(32);
        let mut state = ServiceState::default();
        state.sessions.push(SessionRecord {
            id: "live-route".into(),
            owner_app: "app".into(),
            target: Target::Account {
                public_key: account.clone(),
            },
            protocol: "test".into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Open,
            metadata: BTreeMap::new(),
            created_at: 1,
        });
        state.session_routes.insert(
            "live-route".into(),
            vec![SessionRoute {
                account_public_key: account.clone(),
                device_id: None,
                initiated_by_local: true,
                status: SessionStatus::Open,
            }],
        );
        state.session_routes.insert(
            "orphan-route".into(),
            vec![SessionRoute {
                account_public_key: account,
                device_id: None,
                initiated_by_local: true,
                status: SessionStatus::Open,
            }],
        );
        let before = serde_json::to_value(&state).unwrap();
        let before_event_bytes = state.event_bytes.clone();

        let mut rollback = SessionMutationRollback::default();
        let closed = CenteralService::close_account_routes(
            &mut state,
            &"55".repeat(32),
            Some(&mut rollback),
        );

        assert_eq!(closed.len(), 1);
        assert_eq!(state.sessions[0].status, SessionStatus::Closed);
        assert_eq!(
            state.session_routes["live-route"][0].status,
            SessionStatus::Closed
        );
        assert_eq!(
            state.session_routes["orphan-route"][0].status,
            SessionStatus::Closed
        );

        rollback.restore(&mut state);
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
        assert_eq!(state.event_bytes, before_event_bytes);
    }

    #[test]
    fn session_route_capacity_rejects_only_new_routes() {
        let mut state = ServiceState::default();
        let routes = (0..MAX_SESSION_ROUTES)
            .map(|index| SessionRoute {
                account_public_key: format!("{index:064x}"),
                device_id: None,
                initiated_by_local: false,
                status: SessionStatus::Requested,
            })
            .collect::<Vec<_>>();
        let duplicate = routes[0].clone();
        state.session_routes.insert("session".into(), routes);
        assert!(CenteralService::session_route_capacity_available(
            &state, "session", &duplicate,
        ));
        let new_route = SessionRoute {
            account_public_key: "ff".repeat(32),
            device_id: None,
            initiated_by_local: false,
            status: SessionStatus::Requested,
        };
        assert!(!CenteralService::session_route_capacity_available(
            &state, "session", &new_route,
        ));
    }

    #[test]
    fn terminal_session_ids_cannot_be_reused() {
        let base = SessionRecord {
            id: "session-1".into(),
            owner_app: "app".into(),
            target: Target::Account {
                public_key: "11".repeat(32),
            },
            protocol: "app.echo".into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Requested,
            metadata: BTreeMap::from([("key".into(), "value".into())]),
            created_at: 42,
        };
        assert!(CenteralService::same_live_session_request(&base, &base));

        let mut open = base.clone();
        open.status = SessionStatus::Open;
        assert!(CenteralService::same_live_session_request(&open, &base));

        for terminal in [SessionStatus::Rejected, SessionStatus::Closed] {
            let mut existing = base.clone();
            existing.status = terminal;
            assert!(!CenteralService::same_live_session_request(
                &existing, &base
            ));
        }

        let mut changed = base.clone();
        changed.metadata.insert("key".into(), "changed".into());
        assert!(!CenteralService::same_live_session_request(&base, &changed));
    }

    #[tokio::test]
    async fn connection_decision_ack_requires_durable_or_already_applied_state() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [6_u8; 32];
        let account = "21".repeat(32);
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, account.clone());

        assert!(!service.handle_connection_decision(peer, true).await);
        assert!(service.handle_connection_decision(peer, false).await);

        {
            let mut state = service.state.lock().await;
            state.connection_requests.push(ConnectionRequestRecord {
                id: "outgoing".into(),
                public_key: account.clone(),
                incoming: false,
                message: None,
                created_at: 1,
            });
            service.persist(&state).unwrap();
        }
        assert!(service.handle_connection_decision(peer, true).await);
        assert!(service.handle_connection_decision(peer, true).await);
        assert!(service.state.lock().await.people.iter().any(|person| {
            person.public_key == account && person.status == ConnectionStatus::Connected
        }));
    }

    #[tokio::test]
    async fn linked_device_cannot_create_connection_request_for_own_account() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [7_u8; 32];
        let local_account = service.state.lock().await.local_public_key.clone();
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, local_account.clone());

        service
            .handle_connection_request(peer, Some("self request".into()))
            .await;

        assert!(
            !service
                .state
                .lock()
                .await
                .connection_requests
                .iter()
                .any(|request| { request.public_key == local_account })
        );
    }

    #[tokio::test]
    async fn connection_decision_is_retained_until_matching_ack() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [7_u8; 32];
        let account = "22".repeat(32);
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, account.clone());
        {
            let mut state = service.state.lock().await;
            state
                .pending_connection_decisions
                .insert(account.clone(), true);
            service.persist(&state).unwrap();
        }

        service.handle_connection_decision_ack(peer, false).await;
        assert_eq!(
            service
                .state
                .lock()
                .await
                .pending_connection_decisions
                .get(&account),
            Some(&true)
        );

        service.handle_connection_decision_ack(peer, true).await;
        assert!(
            !service
                .state
                .lock()
                .await
                .pending_connection_decisions
                .contains_key(&account)
        );
        let reloaded = load_state(temp.path(), None).unwrap();
        assert!(!reloaded.pending_connection_decisions.contains_key(&account));
    }

    #[tokio::test]
    async fn disconnect_is_retained_until_matching_ack() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [8_u8; 32];
        let account = "33".repeat(32);
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, account.clone());
        {
            let mut state = service.state.lock().await;
            state
                .pending_disconnects
                .insert(account.clone(), "disconnect-1".into());
            service.persist(&state).unwrap();
        }

        service.handle_disconnect_ack(peer, "wrong").await;
        assert_eq!(
            service
                .state
                .lock()
                .await
                .pending_disconnects
                .get(&account)
                .map(String::as_str),
            Some("disconnect-1")
        );

        service.handle_disconnect_ack(peer, "disconnect-1").await;
        assert!(
            !service
                .state
                .lock()
                .await
                .pending_disconnects
                .contains_key(&account)
        );
        assert!(
            !load_state(temp.path(), None)
                .unwrap()
                .pending_disconnects
                .contains_key(&account)
        );
    }

    #[tokio::test]
    async fn repeated_disconnect_keeps_the_same_durable_token_and_rejects_self() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let account = "44".repeat(32);

        assert_eq!(
            service
                .handle(
                    "app",
                    Request::Disconnect {
                        public_key: account.clone(),
                    },
                )
                .await,
            Response::Applied
        );
        let first = service
            .state
            .lock()
            .await
            .pending_disconnects
            .get(&account)
            .cloned()
            .unwrap();

        assert_eq!(
            service
                .handle(
                    "app",
                    Request::Disconnect {
                        public_key: account.clone(),
                    },
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service.state.lock().await.pending_disconnects.get(&account),
            Some(&first)
        );

        let local = service.state.lock().await.local_public_key.clone();
        assert!(matches!(
            service
                .handle("app", Request::Disconnect { public_key: local })
                .await,
            Response::Error { .. }
        ));
    }

    #[tokio::test]
    async fn remote_disconnect_retains_account_mapping_until_local_disconnect_ack() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [8_u8; 32];
        let account = "88".repeat(32);
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, account.clone());
        {
            let mut state = service.state.lock().await;
            upsert_person(&mut state.people, &account, ConnectionStatus::Connected);
            state
                .pending_disconnects
                .insert(account.clone(), "local-disconnect".into());
            service.persist(&state).unwrap();
        }

        assert!(service.handle_account_disconnect(peer).await);
        assert_eq!(
            service.peer_accounts.read().unwrap().get(&peer),
            Some(&account)
        );
        assert_eq!(
            service
                .state
                .lock()
                .await
                .pending_disconnects
                .get(&account)
                .map(String::as_str),
            Some("local-disconnect")
        );
    }

    #[tokio::test]
    async fn linked_device_cannot_apply_account_disconnect_protocol_to_own_account() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [9_u8; 32];
        let local_account = service.state.lock().await.local_public_key.clone();
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, local_account.clone());
        {
            let mut state = service.state.lock().await;
            state
                .pending_connection_decisions
                .insert(local_account.clone(), true);
            state
                .pending_disconnects
                .insert(local_account.clone(), "own-disconnect".into());
            service.persist(&state).unwrap();
        }

        service
            .handle_peer_frame(
                peer,
                PeerFrame::Disconnect {
                    id: "remote-disconnect".into(),
                },
            )
            .await;
        service
            .handle_peer_frame(
                peer,
                PeerFrame::DisconnectAck {
                    id: "own-disconnect".into(),
                },
            )
            .await;

        let state = service.state.lock().await;
        assert_eq!(
            state.pending_connection_decisions.get(&local_account),
            Some(&true)
        );
        assert_eq!(
            state
                .pending_disconnects
                .get(&local_account)
                .map(String::as_str),
            Some("own-disconnect")
        );
    }

    #[tokio::test]
    async fn explicit_mutual_connect_uses_durable_decision_state() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let account = "33".repeat(32);
        service
            .inject_connection_request(&account, Some("hello".into()))
            .await
            .unwrap();

        assert_eq!(
            service
                .handle(
                    "app",
                    Request::Connect {
                        public_key: account.clone(),
                        message: Some("mutual".into()),
                    },
                )
                .await,
            Response::Applied
        );

        let state = service.state.lock().await;
        assert!(
            state
                .connection_requests
                .iter()
                .all(|request| request.public_key != account)
        );
        assert_eq!(
            state.pending_connection_decisions.get(&account),
            Some(&true)
        );
        assert!(state.people.iter().any(|person| {
            person.public_key == account && person.status == ConnectionStatus::Connected
        }));
    }

    #[tokio::test]
    async fn removing_group_member_closes_group_authorized_tunnel() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let member = "44".repeat(32);
        {
            let mut state = service.state.lock().await;
            let local = state.local_public_key.clone();
            state.groups.push(GroupRecord {
                id: "group".into(),
                name: "Group".into(),
                members: vec![
                    GroupMember {
                        public_key: local.clone(),
                        role: GroupRole::Admin,
                    },
                    GroupMember {
                        public_key: member.clone(),
                        role: GroupRole::Member,
                    },
                ],
                resources: Vec::new(),
                created_at: 1,
            });
            state.tunnels.push(TunnelRecord {
                owner_app: "tunnel.app".into(),
                id: "ssh".into(),
                display_name: "SSH".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 22,
                allowed: vec![Target::Group {
                    group_id: "group".into(),
                }],
            });
            state.sessions.push(SessionRecord {
                id: "incoming-tunnel".into(),
                owner_app: "tunnel.app".into(),
                target: Target::Account { public_key: local },
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::from([("tunnel_id".into(), "ssh".into())]),
                created_at: 1,
            });
            state.session_routes.insert(
                "incoming-tunnel".into(),
                vec![SessionRoute {
                    account_public_key: member.clone(),
                    device_id: Some("55".repeat(32)),
                    initiated_by_local: false,
                    status: SessionStatus::Open,
                }],
            );
            service.persist(&state).unwrap();
        }

        assert_eq!(
            service
                .handle(
                    "admin.app",
                    Request::RemoveGroupMember {
                        group_id: "group".into(),
                        public_key: member,
                    },
                )
                .await,
            Response::Applied
        );
        let state = service.state.lock().await;
        assert_eq!(
            state
                .sessions
                .iter()
                .find(|session| session.id == "incoming-tunnel")
                .unwrap()
                .status,
            SessionStatus::Closed
        );
    }

    #[tokio::test]
    async fn replicated_group_member_removal_closes_group_authorized_tunnel() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [9_u8; 32];
        let sender = "66".repeat(32);
        let removed_member = "77".repeat(32);
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, sender.clone());
        let incoming_group = {
            let mut state = service.state.lock().await;
            let local = state.local_public_key.clone();
            let group = GroupRecord {
                id: "group".into(),
                name: "Group".into(),
                members: vec![
                    GroupMember {
                        public_key: local.clone(),
                        role: GroupRole::Admin,
                    },
                    GroupMember {
                        public_key: sender.clone(),
                        role: GroupRole::Admin,
                    },
                    GroupMember {
                        public_key: removed_member.clone(),
                        role: GroupRole::Member,
                    },
                ],
                resources: Vec::new(),
                created_at: 1,
            };
            state.groups.push(group.clone());
            state.tunnels.push(TunnelRecord {
                owner_app: "tunnel.app".into(),
                id: "ssh".into(),
                display_name: "SSH".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 22,
                allowed: vec![Target::Group {
                    group_id: "group".into(),
                }],
            });
            state.sessions.push(SessionRecord {
                id: "incoming-tunnel".into(),
                owner_app: "tunnel.app".into(),
                target: Target::Account { public_key: local },
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::from([("tunnel_id".into(), "ssh".into())]),
                created_at: 1,
            });
            state.session_routes.insert(
                "incoming-tunnel".into(),
                vec![SessionRoute {
                    account_public_key: removed_member.clone(),
                    device_id: Some("88".repeat(32)),
                    initiated_by_local: false,
                    status: SessionStatus::Open,
                }],
            );
            service.persist(&state).unwrap();
            let mut incoming = group;
            incoming
                .members
                .retain(|member| member.public_key != removed_member);
            incoming
        };

        service
            .apply_group_sync(peer, incoming_group, "1", Vec::new(), BTreeMap::new())
            .await;

        let state = service.state.lock().await;
        assert_eq!(
            state
                .sessions
                .iter()
                .find(|session| session.id == "incoming-tunnel")
                .unwrap()
                .status,
            SessionStatus::Closed
        );
    }

    #[tokio::test]
    async fn replicated_group_delete_closes_group_authorized_tunnel() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [10_u8; 32];
        let sender = "99".repeat(32);
        let member = "aa".repeat(32);
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, sender.clone());
        {
            let mut state = service.state.lock().await;
            let local = state.local_public_key.clone();
            state.groups.push(GroupRecord {
                id: "group".into(),
                name: "Group".into(),
                members: vec![
                    GroupMember {
                        public_key: local.clone(),
                        role: GroupRole::Admin,
                    },
                    GroupMember {
                        public_key: sender,
                        role: GroupRole::Admin,
                    },
                    GroupMember {
                        public_key: member.clone(),
                        role: GroupRole::Member,
                    },
                ],
                resources: Vec::new(),
                created_at: 1,
            });
            state.tunnels.push(TunnelRecord {
                owner_app: "tunnel.app".into(),
                id: "ssh".into(),
                display_name: "SSH".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 22,
                allowed: vec![Target::Group {
                    group_id: "group".into(),
                }],
            });
            state.sessions.push(SessionRecord {
                id: "incoming-tunnel".into(),
                owner_app: "tunnel.app".into(),
                target: Target::Account { public_key: local },
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::from([("tunnel_id".into(), "ssh".into())]),
                created_at: 1,
            });
            state.session_routes.insert(
                "incoming-tunnel".into(),
                vec![SessionRoute {
                    account_public_key: member,
                    device_id: Some("bb".repeat(32)),
                    initiated_by_local: false,
                    status: SessionStatus::Open,
                }],
            );
            service.persist(&state).unwrap();
        }

        service.apply_group_delete(peer, "group", "1").await;

        let state = service.state.lock().await;
        assert_eq!(
            state
                .sessions
                .iter()
                .find(|session| session.id == "incoming-tunnel")
                .unwrap()
                .status,
            SessionStatus::Closed
        );
        assert!(state.tunnels[0].allowed.is_empty());
        assert!(!state.account_state_revisions.tunnels.is_empty());
    }

    #[tokio::test]
    async fn replicated_absent_group_tombstone_scrubs_stale_tunnel_acl() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [11_u8; 32];
        let peer_id = hex::encode(peer);
        {
            let mut state = service.state.lock().await;
            let local = state.local_public_key.clone();
            state.devices.push(DeviceRecord {
                id: peer_id.clone(),
                name: "Linked".into(),
                platform: "test".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state.tunnels.push(TunnelRecord {
                owner_app: "tunnel.app".into(),
                id: "ssh".into(),
                display_name: "SSH".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 22,
                allowed: vec![Target::Group {
                    group_id: "gone".into(),
                }],
            });
            state.sessions.push(SessionRecord {
                id: "incoming-tunnel".into(),
                owner_app: "tunnel.app".into(),
                target: Target::Account {
                    public_key: local.clone(),
                },
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::from([("tunnel_id".into(), "ssh".into())]),
                created_at: 1,
            });
            state.session_routes.insert(
                "incoming-tunnel".into(),
                vec![SessionRoute {
                    account_public_key: "cc".repeat(32),
                    device_id: Some("dd".repeat(32)),
                    initiated_by_local: false,
                    status: SessionStatus::Open,
                }],
            );
            state.sessions.push(SessionRecord {
                id: "stale-group-session".into(),
                owner_app: "group.app".into(),
                target: Target::Group {
                    group_id: "gone".into(),
                },
                protocol: "group.echo".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::new(),
                created_at: 2,
            });
            state.session_routes.insert(
                "stale-group-session".into(),
                vec![SessionRoute {
                    account_public_key: "cc".repeat(32),
                    device_id: None,
                    initiated_by_local: true,
                    status: SessionStatus::Open,
                }],
            );
            service.persist(&state).unwrap();
        }
        let local_account = service.state.lock().await.local_public_key.clone();
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, local_account);

        service.apply_group_delete(peer, "gone", "1").await;

        let state = service.state.lock().await;
        assert!(state.tunnels[0].allowed.is_empty());
        assert_eq!(
            state
                .sessions
                .iter()
                .find(|session| session.id == "incoming-tunnel")
                .unwrap()
                .status,
            SessionStatus::Closed
        );
        assert_eq!(
            state
                .sessions
                .iter()
                .find(|session| session.id == "stale-group-session")
                .unwrap()
                .status,
            SessionStatus::Closed
        );
        assert_eq!(state.group_tombstones.get("gone"), Some(&"1".to_string()));
    }

    async fn reliable_tunnel_fixture() -> (
        tempfile::TempDir,
        CenteralService,
        [u8; 32],
        tokio::sync::mpsc::Receiver<Vec<u8>>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [7_u8; 32];
        let peer_id = hex::encode(peer);
        let local_account = service.state.lock().await.local_public_key.clone();
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, local_account.clone());
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: peer_id.clone(),
                name: "Peer".into(),
                platform: "test".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state.sessions.push(SessionRecord {
                id: "open-tunnel".into(),
                owner_app: "app".into(),
                target: Target::Device {
                    device_id: peer_id.clone(),
                },
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::new(),
                created_at: 1,
            });
            state.session_routes.insert(
                "open-tunnel".into(),
                vec![SessionRoute {
                    account_public_key: local_account,
                    device_id: Some(peer_id),
                    initiated_by_local: true,
                    status: SessionStatus::Open,
                }],
            );
        }

        let (input_tx, input_rx) = tokio::sync::mpsc::channel(2);
        service.tunnel_inputs.lock().await.insert(
            "open-tunnel".into(),
            TunnelInput {
                datagram: false,
                sender: input_tx,
            },
        );

        (temp, service, peer, input_rx)
    }

    #[tokio::test]
    async fn reliable_tunnel_bursts_wait_for_queue_space() {
        let (_temp, service, peer, mut input_rx) = reliable_tunnel_fixture().await;
        let sender = service.tunnel_inputs.lock().await["open-tunnel"]
            .sender
            .clone();
        sender.send(vec![1]).await.unwrap();
        sender.send(vec![2]).await.unwrap();
        let delivery = service.handle_peer_frame(
            peer,
            PeerFrame::SessionPayload {
                app_id: "app".into(),
                session_id: "open-tunnel".into(),
                payload: vec![3],
                datagram: false,
            },
        );
        tokio::pin!(delivery);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut delivery)
                .await
                .is_err(),
            "a transiently full reliable queue must backpressure, not close the session"
        );
        assert_eq!(input_rx.recv().await.unwrap(), vec![1]);
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut delivery)
            .await
            .unwrap();
        assert_eq!(input_rx.recv().await.unwrap(), vec![2]);
        assert_eq!(input_rx.recv().await.unwrap(), vec![3]);
        assert_eq!(
            service.state.lock().await.sessions[0].status,
            SessionStatus::Open
        );
        assert!(
            service
                .tunnel_inputs
                .lock()
                .await
                .contains_key("open-tunnel")
        );
    }

    #[tokio::test]
    async fn reliable_tunnel_payloads_are_capped_to_socket_chunk_size() {
        let (_temp, service, peer, mut input_rx) = reliable_tunnel_fixture().await;
        service
            .handle_peer_frame(
                peer,
                PeerFrame::SessionPayload {
                    app_id: "app".into(),
                    session_id: "open-tunnel".into(),
                    payload: vec![0; MAX_TUNNEL_STREAM_CHUNK + 1],
                    datagram: false,
                },
            )
            .await;
        assert!(input_rx.try_recv().is_err());

        service
            .handle_peer_frame(
                peer,
                PeerFrame::SessionPayload {
                    app_id: "app".into(),
                    session_id: "open-tunnel".into(),
                    payload: vec![1; MAX_TUNNEL_STREAM_CHUNK],
                    datagram: false,
                },
            )
            .await;
        assert_eq!(
            input_rx.recv().await.unwrap().len(),
            MAX_TUNNEL_STREAM_CHUNK
        );
    }

    #[test]
    fn account_session_routes_accept_direct_and_bound_transports() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let account = peeroxide::KeyPair::from_seed([81; 32]).public_key;
        let route = SessionRoute {
            account_public_key: hex::encode(account),
            device_id: None,
            initiated_by_local: true,
            status: SessionStatus::Requested,
        };
        assert!(service.route_matches_peer(&route, account));

        let device = peeroxide::KeyPair::from_seed([82; 32]).public_key;
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(device, route.account_public_key.clone());
        assert!(service.route_matches_peer(&route, device));

        let unrelated = peeroxide::KeyPair::from_seed([83; 32]).public_key;
        assert!(!service.route_matches_peer(&route, unrelated));
    }

    #[tokio::test]
    async fn terminal_routes_cannot_drive_live_tunnels() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [8_u8; 32];
        let peer_id = hex::encode(peer);
        let local_account = service.state.lock().await.local_public_key.clone();
        service
            .peer_accounts
            .write()
            .unwrap()
            .insert(peer, local_account);
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: peer_id.clone(),
                name: "Peer".into(),
                platform: "test".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state.sessions.push(SessionRecord {
                id: "closed-tunnel".into(),
                owner_app: "app".into(),
                target: Target::Device {
                    device_id: peer_id.clone(),
                },
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Closed,
                metadata: BTreeMap::new(),
                created_at: 1,
            });
            let local_public_key = state.local_public_key.clone();
            state.session_routes.insert(
                "closed-tunnel".into(),
                vec![SessionRoute {
                    account_public_key: local_public_key,
                    device_id: Some(peer_id),
                    initiated_by_local: true,
                    status: SessionStatus::Closed,
                }],
            );
        }

        let (input_tx, mut input_rx) = tokio::sync::mpsc::channel(1);
        service.tunnel_inputs.lock().await.insert(
            "closed-tunnel".into(),
            TunnelInput {
                datagram: false,
                sender: input_tx,
            },
        );
        let (status_tx, mut status_rx) = watch::channel(SessionStatus::Requested);
        service
            .tunnel_status
            .lock()
            .await
            .insert("closed-tunnel".into(), status_tx);

        service
            .handle_peer_frame(
                peer,
                PeerFrame::SessionPayload {
                    app_id: "app".into(),
                    session_id: "closed-tunnel".into(),
                    payload: b"stale".to_vec(),
                    datagram: false,
                },
            )
            .await;
        assert!(input_rx.try_recv().is_err());

        service
            .handle_peer_frame(
                peer,
                PeerFrame::SessionState {
                    app_id: "app".into(),
                    session_id: "closed-tunnel".into(),
                    status: SessionStatus::Open,
                },
            )
            .await;
        assert!(!status_rx.has_changed().unwrap());
        assert_eq!(*status_rx.borrow_and_update(), SessionStatus::Requested);
    }

    #[tokio::test]
    async fn empty_kv_keys_are_rejected_before_revision_allocation() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();

        let response = service
            .handle(
                "app",
                Request::KvPut {
                    resource_id: "settings".into(),
                    key: String::new(),
                    value: b"value".to_vec(),
                },
            )
            .await;

        assert!(matches!(response, Response::Error { code, .. } if code == "key"));
        assert!(service.state.lock().await.kv_revision_sequences.is_empty());
    }

    #[tokio::test]
    async fn repeated_kv_get_scans_only_new_history_for_the_same_key() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service
                .handle(
                    "app",
                    Request::RegisterResource(resource("settings", ResourceKind::KeyValue)),
                )
                .await,
            Response::Resource(_)
        ));
        assert_eq!(
            service
                .handle(
                    "app",
                    Request::KvPut {
                        resource_id: "settings".into(),
                        key: "theme".into(),
                        value: b"one".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        let resource = service
            .owned_resource("app", "settings", &[ResourceKind::KeyValue])
            .await
            .unwrap();
        assert_eq!(
            service
                .materialize_kv_resource(&resource, "theme")
                .await
                .unwrap(),
            Some(b"one".to_vec())
        );
        let storage = storage_id(&resource.key);
        {
            let indexes = service.kv_read_indexes.lock().await;
            let index = &indexes[&storage];
            assert_eq!(index.scanned_length, 1);
            assert_eq!(
                index.latest.as_ref().map(|(_, physical)| *physical),
                Some(0)
            );
        }

        assert_eq!(
            service
                .handle(
                    "app",
                    Request::KvPut {
                        resource_id: "settings".into(),
                        key: "theme".into(),
                        value: b"two".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service
                .materialize_kv_resource(&resource, "theme")
                .await
                .unwrap(),
            Some(b"two".to_vec())
        );
        let indexes = service.kv_read_indexes.lock().await;
        let index = &indexes[&storage];
        assert_eq!(index.scanned_length, 2);
        assert_eq!(
            index.latest.as_ref().map(|(_, physical)| *physical),
            Some(1)
        );
    }

    #[tokio::test]
    async fn arbitrary_app_ids_are_isolated_and_never_used_as_paths() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let first_app = "Calendar App / ../../ 日本語";
        let second_app = "com.another.calendar";
        let first = service
            .handle(
                first_app,
                Request::RegisterResource(resource("../config", ResourceKind::KeyValue)),
            )
            .await;
        let second = service
            .handle(
                second_app,
                Request::RegisterResource(resource("../config", ResourceKind::KeyValue)),
            )
            .await;
        let (Response::Resource(first), Response::Resource(second)) = (first, second) else {
            panic!("resource registration failed");
        };
        assert_ne!(first.key, second.key);
        assert_ne!(
            service.resource_path(&first.key),
            service.resource_path(&second.key)
        );
        assert!(service.resource_path(&first.key).starts_with(temp.path()));
    }

    #[tokio::test]
    async fn failed_resource_registration_removes_new_backend_storage() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let registration = resource("orphan", ResourceKind::KeyValue);
        let key = ResourceKey {
            app_id: "app".into(),
            resource_id: registration.id.clone(),
        };
        let resource_path = service.resource_path(&key);

        let registry = state_path(temp.path());
        std::fs::remove_file(&registry).unwrap();
        std::fs::create_dir(&registry).unwrap();

        let response = service
            .handle("app", Request::RegisterResource(registration))
            .await;
        assert!(matches!(response, Response::Error { ref code, .. } if code == "storage"));
        assert!(
            registry.is_dir(),
            "failed replacement must preserve the unexpected directory"
        );
        assert!(!registry.with_extension("json.bak").exists());
        assert!(!resource_path.exists());
        assert!(
            !service
                .state
                .lock()
                .await
                .resources
                .iter()
                .any(|resource| resource.key == key)
        );
    }

    #[tokio::test]
    async fn group_roles_and_app_owned_shares_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service
            .handle(
                "calendar.app",
                Request::RegisterResource(resource("events", ResourceKind::KeyValue)),
            )
            .await;
        let Response::Group(group) = service
            .handle(
                "calendar.app",
                Request::CreateGroup {
                    name: "Family".into(),
                },
            )
            .await
        else {
            panic!("group creation failed");
        };
        let local_public_key = service.state.lock().await.local_public_key.clone();
        let member = [7u8, 8u8]
            .into_iter()
            .map(|byte| hex::encode([byte; 32]))
            .find(|candidate| candidate != &local_public_key)
            .unwrap();
        assert_eq!(
            service
                .handle(
                    "calendar.app",
                    Request::AddGroupMember {
                        group_id: group.id.clone(),
                        public_key: member,
                        role: GroupRole::Spectator,
                    },
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service
                .handle(
                    "calendar.app",
                    Request::ShareResource {
                        group_id: group.id.clone(),
                        resource_id: "events".into(),
                    },
                )
                .await,
            Response::Applied
        );
        let Response::Groups(groups) = service.handle("calendar.app", Request::ListGroups).await
        else {
            panic!("group listing failed");
        };
        assert_eq!(groups[0].members[1].role, GroupRole::Spectator);
        assert_eq!(groups[0].resources[0].resource_id, "events");
    }

    #[tokio::test]
    async fn destructive_management_removes_owned_state_and_group_references() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let app_id = "com.example.files";
        assert!(matches!(
            service
                .handle(
                    app_id,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Files".into(),
                        protocols: Vec::new(),
                    }),
                )
                .await,
            Response::App(_)
        ));
        let Response::Resource(resource) = service
            .handle(
                app_id,
                Request::RegisterResource(resource("photos", ResourceKind::Hyperdrive)),
            )
            .await
        else {
            panic!("resource registration failed");
        };
        let Response::Group(group) = service
            .handle(
                app_id,
                Request::CreateGroup {
                    name: "Family".into(),
                },
            )
            .await
        else {
            panic!("group creation failed");
        };
        assert_eq!(
            service
                .handle(
                    app_id,
                    Request::ShareResource {
                        group_id: group.id.clone(),
                        resource_id: resource.key.resource_id.clone(),
                    },
                )
                .await,
            Response::Applied
        );
        assert!(matches!(
            service
                .handle(
                    app_id,
                    Request::RegisterTunnel(centeral_sdk::protocol::TunnelRegistration {
                        id: "share".into(),
                        display_name: "File sharing".into(),
                        transport: TunnelTransport::Tcp,
                        host: "127.0.0.1".into(),
                        port: 9000,
                    }),
                )
                .await,
            Response::Tunnel(_)
        ));

        assert_eq!(
            service.handle(app_id, Request::UnregisterApp).await,
            Response::Applied
        );
        let state = service.state.lock().await;
        assert!(state.apps.iter().all(|app| app.id != app_id));
        assert!(state.resources.iter().all(|item| item.key.app_id != app_id));
        assert!(state.tunnels.iter().all(|item| item.owner_app != app_id));
        assert!(state.groups[0].resources.is_empty());
        drop(state);

        assert_eq!(
            service
                .handle(
                    "com.centeral.ui",
                    Request::DeleteGroup { group_id: group.id },
                )
                .await,
            Response::Applied
        );
        assert!(service.state.lock().await.groups.is_empty());
    }

    #[tokio::test]
    async fn unregister_app_persist_failure_restores_exact_touched_state() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let app_id = "rollback.app";
        let resource_key = ResourceKey {
            app_id: app_id.into(),
            resource_id: "drive".into(),
        };
        let unrelated_key = ResourceKey {
            app_id: "other.app".into(),
            resource_id: "keep".into(),
        };
        {
            let mut state = service.state.lock().await;
            let local = state.local_public_key.clone();
            state.apps.push(AppRecord {
                id: app_id.into(),
                display_name: "Rollback".into(),
                protocols: vec!["rollback.echo".into()],
            });
            state.resources.push(ResourceRecord {
                key: resource_key.clone(),
                display_name: "Drive".into(),
                kind: ResourceKind::Hyperdrive,
                public_key: "33".repeat(32),
                metadata: BTreeMap::new(),
            });
            state
                .resource_owners
                .insert(resource_entity_id(&resource_key), local.clone());
            state.groups.push(GroupRecord {
                id: "rollback-group".into(),
                name: "Rollback Group".into(),
                members: vec![GroupMember {
                    public_key: local.clone(),
                    role: GroupRole::Admin,
                }],
                resources: vec![unrelated_key.clone(), resource_key.clone()],
                created_at: 1,
            });
            CenteralService::touch_group_revision(&mut state, "rollback-group").unwrap();
            state.tunnels.push(TunnelRecord {
                owner_app: app_id.into(),
                id: "owned-tunnel".into(),
                display_name: "Owned Tunnel".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 9000,
                allowed: vec![Target::Account {
                    public_key: local.clone(),
                }],
            });
            state.sessions.push(SessionRecord {
                id: "owned-session".into(),
                owner_app: app_id.into(),
                target: Target::Account {
                    public_key: local.clone(),
                },
                protocol: "rollback.echo".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::new(),
                created_at: 1,
            });
            state.session_routes.insert(
                "owned-session".into(),
                vec![SessionRoute {
                    account_public_key: local,
                    device_id: None,
                    initiated_by_local: true,
                    status: SessionStatus::Open,
                }],
            );
            push_event(
                &mut state,
                app_id,
                Event::NotificationDelivered {
                    tag: Some("keep".into()),
                },
            );
            let storage = storage_id(&resource_key);
            state.file_tombstones.insert(
                storage.clone(),
                ["old.txt".to_string()].into_iter().collect(),
            );
            state.file_revisions.insert(
                storage.clone(),
                BTreeMap::from([("old.txt".into(), test_account_revision(5, 7))]),
            );
            state.kv_revision_sequences.insert(storage, 19);
            state.pending_resource_deletions.push(unrelated_key);
            prepare_account_state_revision_in_place(&mut state).unwrap();
            service.persist(&state).unwrap();
        }
        let (before, before_event_bytes) = {
            let state = service.state.lock().await;
            (
                serde_json::to_value(&*state).unwrap(),
                state.event_bytes.clone(),
            )
        };
        let backup_path = block_service_persistence(temp.path());

        let response = service.handle(app_id, Request::UnregisterApp).await;

        restore_service_persistence(temp.path(), backup_path);
        assert!(matches!(
            response,
            Response::Error { code, .. } if code == "storage"
        ));
        let state = service.state.lock().await;
        assert_eq!(serde_json::to_value(&*state).unwrap(), before);
        assert_eq!(state.event_bytes, before_event_bytes);
    }

    #[tokio::test]
    async fn delete_group_persist_failure_restores_exact_touched_state() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let group_id = "rollback-group";
        let target = Target::Group {
            group_id: group_id.into(),
        };
        let member = "44".repeat(32);
        {
            let mut state = service.state.lock().await;
            let local = state.local_public_key.clone();
            state.groups.push(GroupRecord {
                id: group_id.into(),
                name: "Rollback Group".into(),
                members: vec![
                    GroupMember {
                        public_key: local.clone(),
                        role: GroupRole::Admin,
                    },
                    GroupMember {
                        public_key: member.clone(),
                        role: GroupRole::Member,
                    },
                ],
                resources: Vec::new(),
                created_at: 1,
            });
            CenteralService::touch_group_revision(&mut state, group_id).unwrap();
            state.tunnels.push(TunnelRecord {
                owner_app: "tunnel.app".into(),
                id: "ssh".into(),
                display_name: "SSH".into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: 22,
                allowed: vec![
                    Target::Account {
                        public_key: local.clone(),
                    },
                    target.clone(),
                    Target::Device {
                        device_id: "55".repeat(32),
                    },
                    target.clone(),
                ],
            });
            state.sessions.push(SessionRecord {
                id: "group-session".into(),
                owner_app: "group.app".into(),
                target: target.clone(),
                protocol: "group.echo".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::new(),
                created_at: 1,
            });
            state.session_routes.insert(
                "group-session".into(),
                vec![SessionRoute {
                    account_public_key: member.clone(),
                    device_id: None,
                    initiated_by_local: true,
                    status: SessionStatus::Open,
                }],
            );
            state.sessions.push(SessionRecord {
                id: "tunnel-session".into(),
                owner_app: "tunnel.app".into(),
                target: Target::Account {
                    public_key: member.clone(),
                },
                protocol: "centeral.tunnel.tcp".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::from([("tunnel_id".into(), "ssh".into())]),
                created_at: 2,
            });
            state.session_routes.insert(
                "tunnel-session".into(),
                vec![SessionRoute {
                    account_public_key: member,
                    device_id: Some("66".repeat(32)),
                    initiated_by_local: false,
                    status: SessionStatus::Open,
                }],
            );
            push_event(
                &mut state,
                "tunnel.app",
                Event::NotificationDelivered {
                    tag: Some("keep".into()),
                },
            );
            prepare_account_state_revision_in_place(&mut state).unwrap();
            service.persist(&state).unwrap();
        }
        let (before, before_event_bytes) = {
            let state = service.state.lock().await;
            (
                serde_json::to_value(&*state).unwrap(),
                state.event_bytes.clone(),
            )
        };
        let backup_path = block_service_persistence(temp.path());

        let response = service
            .handle(
                "com.centeral.ui",
                Request::DeleteGroup {
                    group_id: group_id.into(),
                },
            )
            .await;

        restore_service_persistence(temp.path(), backup_path);
        assert!(matches!(
            response,
            Response::Error { code, .. } if code == "storage"
        ));
        let state = service.state.lock().await;
        assert_eq!(serde_json::to_value(&*state).unwrap(), before);
        assert_eq!(state.event_bytes, before_event_bytes);
    }

    #[tokio::test]
    async fn local_tcp_forwards_are_loopback_only_single_use_and_closeable() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let device_id = service.state.lock().await.current_device_id.clone();
        let response = service
            .handle(
                "ssh.app",
                Request::OpenLocalTcpForward {
                    target: Target::device(device_id),
                    tunnel_id: "dev-shell".into(),
                },
            )
            .await;
        let Response::LocalForward(forward) = response else {
            panic!("forward was not created: {response:?}");
        };
        assert_eq!(forward.host, "127.0.0.1");
        assert_ne!(forward.port, 0);
        assert_eq!(
            service
                .handle(
                    "ssh.app",
                    Request::CloseLocalForward {
                        forward_id: forward.id,
                    },
                )
                .await,
            Response::Applied
        );
    }

    #[tokio::test]
    async fn mutual_connect_and_open_policy_are_representable() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = hex::encode([9; 32]);
        let request_id = service
            .inject_connection_request(&peer, Some("hello".into()))
            .await
            .unwrap();
        assert_eq!(
            service
                .handle(
                    "chat.app",
                    Request::SetConnectionPolicy {
                        policy: ConnectionPolicy::Mutual,
                    },
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service
                .handle(
                    "chat.app",
                    Request::Connect {
                        public_key: peer.clone(),
                        message: None,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::People(people) = service.handle("chat.app", Request::ListPeople).await else {
            panic!("people listing failed");
        };
        assert_eq!(people[0].status, ConnectionStatus::Connected);
        assert!(
            !service
                .state
                .lock()
                .await
                .connection_requests
                .iter()
                .any(|request| request.id == request_id)
        );
    }

    #[tokio::test]
    async fn encrypted_connection_requests_apply_open_and_mutual_policy() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service.handle_peer_connected([3; 32]).await;
        assert!(service.state.lock().await.connection_requests.is_empty());
        service
            .handle_peer_frame(
                [3; 32],
                PeerFrame::ConnectionRequest {
                    message: Some("hello".into()),
                },
            )
            .await;
        let Response::ConnectionRequests(requests) = service
            .handle("chat.app", Request::ListConnectionRequests)
            .await
        else {
            panic!("connection request listing failed");
        };
        assert_eq!(requests.len(), 1);
        assert!(requests[0].incoming);
        assert_eq!(
            service
                .handle(
                    "chat.app",
                    Request::RespondToConnection {
                        request_id: requests[0].id.clone(),
                        accept: true,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::People(people) = service.handle("chat.app", Request::ListPeople).await else {
            panic!("people listing failed");
        };
        assert_eq!(people[0].status, ConnectionStatus::Connected);

        let restricted = CenteralService::open(temp.path().join("restricted")).unwrap();
        restricted
            .handle(
                "chat.app",
                Request::SetConnectionPolicy {
                    policy: ConnectionPolicy::Mutual,
                },
            )
            .await;
        restricted.handle_peer_connected([4; 32]).await;
        assert!(restricted.state.lock().await.connection_requests.is_empty());
        restricted
            .handle_peer_frame([4; 32], PeerFrame::ConnectionRequest { message: None })
            .await;
        let Response::ConnectionRequests(requests) = restricted
            .handle("chat.app", Request::ListConnectionRequests)
            .await
        else {
            panic!("connection request listing failed");
        };
        assert_eq!(requests.len(), 1);
        assert!(requests[0].incoming);
        assert_eq!(
            restricted
                .handle(
                    "chat.app",
                    Request::Connect {
                        public_key: hex::encode([4; 32]),
                        message: None,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::People(people) = restricted.handle("chat.app", Request::ListPeople).await
        else {
            panic!("people listing failed");
        };
        assert_eq!(people[0].status, ConnectionStatus::Connected);
    }

    #[tokio::test]
    async fn active_device_invites_are_bounded_without_mutating_at_the_limit() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let now = unix_millis();
        {
            let mut state = service.state.lock().await;
            for index in 0..MAX_ACTIVE_DEVICE_INVITES {
                let code = format!("CNT-{index:04X}-AAAA-BBBB-CCCC-DDDD");
                state.device_invites.push(StoredDeviceInvite {
                    code_hash: hash_device_invite(&code),
                    expires_at: now + 60_000,
                    code,
                });
            }
        }

        let before = service.state.lock().await.device_invites.clone();
        let response = service
            .handle(
                "device.app",
                Request::CreateDeviceInvite {
                    expires_in_ms: 60_000,
                },
            )
            .await;
        assert!(matches!(
            response,
            Response::Error { ref code, .. } if code == "device_invite_limit"
        ));
        assert!(service.state.lock().await.device_invites == before);
    }

    #[tokio::test]
    async fn device_invites_require_peer_network_without_mutating_state() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let before = service.state.lock().await.device_invites.clone();
        let response = service
            .handle(
                "device.app",
                Request::CreateDeviceInvite {
                    expires_in_ms: 60_000,
                },
            )
            .await;
        assert!(matches!(
            response,
            Response::Error { ref code, .. } if code == "network"
        ));
        assert!(service.state.lock().await.device_invites == before);
    }

    #[tokio::test]
    async fn pairing_invite_expiry_task_keys_off_hash_not_plaintext() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let code = "CNT-ABCD-1234-5678-9ABC-DEF0".to_string();
        let code_hash = hash_device_invite(&code);
        {
            let mut state = service.state.lock().await;
            state.device_invites.push(StoredDeviceInvite {
                code_hash: code_hash.clone(),
                expires_at: unix_millis(),
                code,
            });
        }

        service.schedule_pairing_invite_expiry(code_hash.clone(), unix_millis());
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if service
                    .state
                    .lock()
                    .await
                    .device_invites
                    .iter()
                    .all(|invite| invite.code_hash != code_hash)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn startup_pairing_cleanup_bounds_validates_and_honors_reservations() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let now = unix_millis();
        let reservation_owner = hex::encode([7_u8; 32]);
        let competing_device = hex::encode([8_u8; 32]);
        let reserved_hash;
        {
            let mut state = service.state.lock().await;
            for index in 0..(MAX_ACTIVE_DEVICE_INVITES + 4) {
                let code = format!("CNT-{index:04X}-AAAA-BBBB-CCCC-DDDD");
                state.device_invites.push(StoredDeviceInvite {
                    code_hash: hash_device_invite(&code),
                    expires_at: now + 60_000 + index as u64,
                    code,
                });
            }
            reserved_hash = state.device_invites.last().unwrap().code_hash.clone();
            state.device_invites.push(StoredDeviceInvite {
                code_hash: "00".repeat(32),
                expires_at: now + 60_000,
                code: "not-a-code".into(),
            });
            state
                .pending_pairing_commits
                .insert(reservation_owner.clone(), reserved_hash.clone());
            state
                .pending_pairing_commits
                .insert(hex::encode([9_u8; 32]), "ab".repeat(32));
            for id in [&reservation_owner, &competing_device] {
                state
                    .device_pairing_requests
                    .push(StoredDevicePairingRequest {
                        id: id.clone(),
                        device_name: "Secondary".into(),
                        platform: "linux".into(),
                        requested_at: now,
                        expires_at: now + 60_000,
                        code_hash: reserved_hash.clone(),
                    });
            }
        }

        service.restore_device_invites().await;
        let state = service.state.lock().await;
        assert_eq!(state.device_invites.len(), MAX_ACTIVE_DEVICE_INVITES);
        assert!(state.device_invites.iter().all(|invite| {
            normalize_pairing_code(&invite.code).is_ok()
                && invite.code_hash == hash_device_invite(&invite.code)
        }));
        assert_eq!(
            state.pending_pairing_commits.get(&reservation_owner),
            Some(&reserved_hash)
        );
        assert_eq!(state.pending_pairing_commits.len(), 1);
        assert!(state.device_pairing_requests.iter().any(|request| {
            request.id == reservation_owner && request.code_hash == reserved_hash
        }));
        assert!(!state.device_pairing_requests.iter().any(|request| {
            request.id == competing_device && request.code_hash == reserved_hash
        }));
    }

    #[tokio::test]
    async fn pairing_accept_rejects_a_capability_reserved_by_another_device() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf())
            .unwrap()
            .with_pairing_seed(Some([19_u8; 32]));
        let now = unix_millis();
        let code = "CNT-AAAA-BBBB-CCCC-DDDD-EEEE".to_string();
        let code_hash = hash_device_invite(&code);
        let owner = hex::encode([20_u8; 32]);
        let competitor = hex::encode([21_u8; 32]);
        {
            let mut state = service.state.lock().await;
            state.device_invites.push(StoredDeviceInvite {
                code_hash: code_hash.clone(),
                expires_at: now + 60_000,
                code,
            });
            state
                .pending_pairing_commits
                .insert(owner, code_hash.clone());
            state
                .device_pairing_requests
                .push(StoredDevicePairingRequest {
                    id: competitor.clone(),
                    device_name: "Competitor".into(),
                    platform: "linux".into(),
                    requested_at: now,
                    expires_at: now + 60_000,
                    code_hash,
                });
        }

        let before = service.state.lock().await.clone();
        let response = service
            .handle(
                "mgmt",
                Request::RespondToDevicePairing {
                    request_id: competitor,
                    accept: true,
                },
            )
            .await;
        assert!(matches!(
            response,
            Response::Error { ref code, .. } if code == "device_invite_reserved"
        ));
        let after = service.state.lock().await.clone();
        assert!(after.device_invites == before.device_invites);
        assert!(after.device_pairing_requests == before.device_pairing_requests);
        assert_eq!(
            after.pending_pairing_commits,
            before.pending_pairing_commits
        );
        assert_eq!(after.devices, before.devices);
    }

    #[tokio::test]
    async fn revoking_unfinalized_device_consumes_its_pairing_capability() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let now = unix_millis();
        let device_id = hex::encode([22_u8; 32]);
        let legacy_competitor = hex::encode([23_u8; 32]);
        let code = "CNT-BBBB-CCCC-DDDD-EEEE-FFFF".to_string();
        let code_hash = hash_device_invite(&code);
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: device_id.clone(),
                name: "Unfinalized".into(),
                platform: "linux".into(),
                added_at: now,
                last_seen_at: now,
                current: false,
                revoked: false,
            });
            state.device_invites.push(StoredDeviceInvite {
                code_hash: code_hash.clone(),
                expires_at: now + 60_000,
                code,
            });
            state
                .pending_pairing_commits
                .insert(device_id.clone(), code_hash.clone());
            // Simulate a duplicate reservation written by an older buggy build.
            state
                .pending_pairing_commits
                .insert(legacy_competitor.clone(), code_hash.clone());
            for id in [&device_id, &legacy_competitor] {
                state
                    .device_pairing_requests
                    .push(StoredDevicePairingRequest {
                        id: id.clone(),
                        device_name: "Pending".into(),
                        platform: "linux".into(),
                        requested_at: now,
                        expires_at: now + 60_000,
                        code_hash: code_hash.clone(),
                    });
            }
            service.persist(&state).unwrap();
        }

        assert_eq!(
            service
                .handle(
                    "mgmt",
                    Request::RevokeDevice {
                        device_id: device_id.clone(),
                    },
                )
                .await,
            Response::Applied
        );
        let state = service.state.lock().await;
        assert!(
            state
                .devices
                .iter()
                .find(|device| device.id == device_id)
                .is_some_and(|device| device.revoked)
        );
        assert!(
            !state
                .device_invites
                .iter()
                .any(|invite| invite.code_hash == code_hash)
        );
        assert!(
            !state
                .device_pairing_requests
                .iter()
                .any(|request| request.code_hash == code_hash)
        );
        assert!(
            !state
                .pending_pairing_commits
                .values()
                .any(|pending_hash| pending_hash == &code_hash)
        );
    }

    #[test]
    fn pairing_reservation_allows_only_the_existing_owner_to_retry() {
        let owner = hex::encode([3_u8; 32]);
        let other = hex::encode([4_u8; 32]);
        let code_hash = "cd".repeat(32);
        let mut reservations = BTreeMap::new();
        assert!(!pairing_code_reserved_for_other(
            &reservations,
            &owner,
            &code_hash,
        ));
        reservations.insert(owner.clone(), code_hash.clone());
        assert!(!pairing_code_reserved_for_other(
            &reservations,
            &owner,
            &code_hash,
        ));
        assert!(pairing_code_reserved_for_other(
            &reservations,
            &other,
            &code_hash,
        ));
    }

    #[test]
    fn pairing_invite_parser_accepts_code_and_json() {
        let code = parse_pairing_invite("CNT-AAAA-BBBB-CCCC-DDDD-EEEE").unwrap();
        assert_eq!(code.code, "CNT-AAAA-BBBB-CCCC-DDDD-EEEE");
        assert!(code.account_key.is_none());
        let payload = DeviceInvite {
            account_public_key: hex::encode([1u8; 32]),
            device_public_key: hex::encode([2u8; 32]),
            code: "CNT-DDDD-EEEE-FFFF-0000-1111".into(),
            expires_at: unix_millis() + 60_000,
            endpoints: vec!["127.0.0.1:1234".into()],
        }
        .pairing_payload()
        .unwrap();
        let parsed = parse_pairing_invite(&payload).unwrap();
        assert_eq!(parsed.account_key, Some([1u8; 32]));
        assert_eq!(parsed.device_key, Some([2u8; 32]));
        assert_eq!(parsed.code, "CNT-DDDD-EEEE-FFFF-0000-1111");
        assert_eq!(parsed.endpoints, vec!["127.0.0.1:1234"]);
    }

    #[test]
    fn pairing_invite_parser_rejects_malformed_codes_and_endpoint_abuse() {
        assert!(parse_pairing_invite("CNT-AAAA-BBBB-CCCC").is_err());
        assert!(parse_pairing_invite("CNT-AAAA-BBBB-CCCC-DDDD-GGGG").is_err());

        let too_many_endpoints = serde_json::json!({
            "type": "centeral_device_invite",
            "code": "CNT-AAAA-BBBB-CCCC-DDDD-EEEE",
            "endpoints": (0..=MAX_PAIRING_INVITE_ENDPOINTS)
                .map(|index| format!("127.0.0.1:{}", 10_000 + index))
                .collect::<Vec<_>>()
        })
        .to_string();
        assert!(parse_pairing_invite(&too_many_endpoints).is_err());

        let invalid_endpoint = serde_json::json!({
            "type": "centeral_device_invite",
            "code": "CNT-AAAA-BBBB-CCCC-DDDD-EEEE",
            "endpoints": ["not-a-socket"]
        })
        .to_string();
        assert!(parse_pairing_invite(&invalid_endpoint).is_err());

        let oversized = "x".repeat(MAX_PAIRING_INVITE_PAYLOAD_BYTES + 1);
        assert!(parse_pairing_invite(&oversized).is_err());
    }

    #[test]
    fn pairing_invite_parser_rejects_wrong_type_and_bad_keys() {
        assert!(parse_pairing_invite(r#"{"type":"other","code":"CNT-A"}"#).is_err());
        assert!(
            parse_pairing_invite(
                r#"{"type":"centeral_device_invite","code":"CNT-A","device_public_key":"00"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn pairing_invite_parser_rejects_expired_or_malformed_expiration() {
        let expired = serde_json::json!({
            "type": "centeral_device_invite",
            "code": "CNT-AAAA-BBBB-CCCC-DDDD-EEEE",
            "expires_at": unix_millis().saturating_sub(1),
        })
        .to_string();
        assert_eq!(
            parse_pairing_invite(&expired).unwrap_err(),
            "device invite has expired"
        );

        let malformed = serde_json::json!({
            "type": "centeral_device_invite",
            "code": "CNT-AAAA-BBBB-CCCC-DDDD-EEEE",
            "expires_at": "later",
        })
        .to_string();
        assert_eq!(
            parse_pairing_invite(&malformed).unwrap_err(),
            "invite contains an invalid expiration time"
        );
    }

    #[tokio::test]
    async fn devices_are_visible_addressable_and_independently_revocable() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service
            .handle(
                "device-aware.app",
                Request::RegisterApp(AppRegistration {
                    display_name: "Device aware".into(),
                    protocols: vec!["device.sync".into()],
                }),
            )
            .await;
        let Response::Devices(initial) = service
            .handle("device-aware.app", Request::ListDevices)
            .await
        else {
            panic!("device listing failed");
        };
        assert_eq!(initial.len(), 1);
        assert!(initial[0].current);

        assert!(!service.state.lock().await.local_public_key.is_empty());
        let current_device_id = service.state.lock().await.current_device_id.clone();
        let linked_id = [7u8, 8u8]
            .into_iter()
            .map(|byte| hex::encode([byte; 32]))
            .find(|candidate| candidate != &current_device_id)
            .unwrap();
        let linked = DeviceRecord {
            id: linked_id,
            name: "Travel laptop".into(),
            platform: "linux".into(),
            added_at: unix_millis(),
            last_seen_at: unix_millis(),
            current: false,
            revoked: false,
        };
        {
            let mut state = service.state.lock().await;
            state.devices.push(linked.clone());
            service.persist(&state).unwrap();
        }
        assert!(!linked.current);
        // A linked device remains a valid address while offline, but SendMessage
        // is transient and has no durable reconnect queue. Do not claim delivery.
        assert!(matches!(
            service
                .handle(
                    "device-aware.app",
                    Request::SendMessage {
                        target: Target::Device {
                            device_id: linked.id.clone(),
                        },
                        protocol: "device.sync".into(),
                        payload: b"wake".to_vec(),
                    },
                )
                .await,
            Response::Error { code, .. } if code == "network"
        ));
        let Response::Tunnel(tunnel) = service
            .handle(
                "device-aware.app",
                Request::RegisterTunnel(centeral_sdk::protocol::TunnelRegistration {
                    id: "ssh".into(),
                    display_name: "SSH".into(),
                    transport: TunnelTransport::Tcp,
                    host: "127.0.0.1".into(),
                    port: 22,
                }),
            )
            .await
        else {
            panic!("tunnel registration failed");
        };
        assert_eq!(
            service
                .handle(
                    "device-aware.app",
                    Request::SetTunnelAccess {
                        tunnel_id: tunnel.id,
                        target: Target::device(linked.id.clone()),
                        allowed: false,
                    },
                )
                .await,
            Response::Applied
        );
        let Response::Tunnels(tunnels) = service
            .handle("device-aware.app", Request::ListTunnels)
            .await
        else {
            panic!("tunnel listing failed");
        };
        assert!(tunnels[0].allowed.is_empty());
        assert_eq!(
            service
                .handle(
                    "device-aware.app",
                    Request::RevokeDevice {
                        device_id: linked.id.clone(),
                    },
                )
                .await,
            Response::Applied
        );
        assert!(matches!(
            service
                .handle(
                    "device-aware.app",
                    Request::OpenSession {
                        target: Target::Device {
                            device_id: linked.id,
                        },
                        protocol: "device.sync".into(),
                        transport: SessionTransport::ReliableStream,
                        metadata: BTreeMap::new(),
                    },
                )
                .await,
            Response::Error { .. }
        ));
    }

    #[tokio::test]
    async fn generic_streams_and_datagrams_cover_ssh_and_call_transports() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let Response::Group(group) = service
            .handle(
                "communications.app",
                Request::CreateGroup {
                    name: "Team".into(),
                },
            )
            .await
        else {
            panic!("group creation failed");
        };
        for (protocol, transport) in [
            ("ssh", SessionTransport::ReliableStream),
            ("voice.opus", SessionTransport::Datagram),
        ] {
            let Response::Session(session) = service
                .handle(
                    "communications.app",
                    Request::OpenSession {
                        target: Target::Group {
                            group_id: group.id.clone(),
                        },
                        protocol: protocol.into(),
                        transport,
                        metadata: BTreeMap::new(),
                    },
                )
                .await
            else {
                panic!("session opening failed");
            };
            assert_eq!(
                service
                    .handle(
                        "communications.app",
                        Request::AcceptSession {
                            session_id: session.id.clone(),
                        },
                    )
                    .await,
                Response::Applied
            );
            let request = match transport {
                SessionTransport::ReliableStream => Request::SessionWrite {
                    session_id: session.id,
                    payload: b"transport bytes".to_vec(),
                },
                SessionTransport::Datagram => Request::SessionSendDatagram {
                    session_id: session.id,
                    payload: b"packet".to_vec(),
                },
            };
            assert_eq!(
                service.handle("communications.app", request).await,
                Response::Applied
            );
        }
    }

    #[test]
    fn core_entry_decoding_borrows_or_reuses_backend_storage() {
        let key = ResourceKey {
            app_id: "decode.app".into(),
            resource_id: "history".into(),
        };
        let storage = storage_id(&key);
        let mutation_id = format!(
            "{:016x}{}{}{}",
            7_u64,
            "11".repeat(32),
            storage,
            "22".repeat(8)
        );
        let payload = b"payload".to_vec();
        let stored = encode_core_entry(&mutation_id, &payload).unwrap();

        let (borrowed_id, borrowed_payload) = decode_core_entry_ref(&key, 3, &stored);
        assert_eq!(borrowed_id.as_ref(), mutation_id);
        assert_eq!(borrowed_payload, payload);

        let pointer = stored.as_ptr();
        let (owned_id, owned_payload) = decode_core_entry_owned(&key, 3, stored);
        assert_eq!(owned_id, mutation_id);
        assert_eq!(owned_payload, payload);
        assert_eq!(owned_payload.as_ptr(), pointer);
    }

    #[test]
    fn multipart_stable_mutation_id_matches_concatenated_payload() {
        let key = ResourceKey {
            app_id: "decode.app".into(),
            resource_id: "file".into(),
        };
        let left = b"path".as_slice();
        let right = b"contents".as_slice();
        let combined = [left, right].concat();
        assert_eq!(
            stable_mutation_id_parts(&key, 9, &[left, right]),
            stable_mutation_id(&key, 9, &combined)
        );
    }

    #[tokio::test]
    async fn core_replay_lookup_is_exact_without_retaining_history_ids() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service
                .handle(
                    "replay.app",
                    Request::RegisterResource(resource("ordered", ResourceKind::AppendOnlyLog)),
                )
                .await,
            Response::Resource(_)
        ));
        let ordered = service
            .owned_resource("replay.app", "ordered", &[ResourceKind::AppendOnlyLog])
            .await
            .unwrap();
        for mutation_id in ["11".repeat(32), "22".repeat(32), "33".repeat(32)] {
            service
                .backends
                .append(
                    service.resource_path(&ordered.key),
                    encode_core_entry(&mutation_id, mutation_id.as_bytes()).unwrap(),
                )
                .await
                .unwrap();
        }
        service.ensure_core_mutation_index(&ordered).await.unwrap();
        assert!(
            service
                .core_mutation_seen(&ordered, &"22".repeat(32))
                .await
                .unwrap()
        );
        assert!(
            !service
                .core_mutation_seen(&ordered, &"2f".repeat(32))
                .await
                .unwrap()
        );
        {
            let indexes = service.core_mutation_indexes.lock().await;
            let index = &indexes[&storage_id(&ordered.key)];
            assert!(index.physical_ids_sorted);
            assert_eq!(index.physical_length, 3);
        }

        assert!(matches!(
            service
                .handle(
                    "replay.app",
                    Request::RegisterResource(resource("legacy", ResourceKind::AppendOnlyLog)),
                )
                .await,
            Response::Resource(_)
        ));
        let legacy = service
            .owned_resource("replay.app", "legacy", &[ResourceKind::AppendOnlyLog])
            .await
            .unwrap();
        for mutation_id in ["33".repeat(32), "11".repeat(32), "22".repeat(32)] {
            service
                .backends
                .append(
                    service.resource_path(&legacy.key),
                    encode_core_entry(&mutation_id, mutation_id.as_bytes()).unwrap(),
                )
                .await
                .unwrap();
        }
        service.ensure_core_mutation_index(&legacy).await.unwrap();
        assert!(
            service
                .core_mutation_seen(&legacy, &"11".repeat(32))
                .await
                .unwrap()
        );
        assert!(
            !service
                .core_mutation_seen(&legacy, &"44".repeat(32))
                .await
                .unwrap()
        );
        let indexes = service.core_mutation_indexes.lock().await;
        let index = &indexes[&storage_id(&legacy.key)];
        assert!(!index.physical_ids_sorted);
        assert_eq!(index.physical_length, 3);
    }

    #[tokio::test]
    async fn duplicate_core_ids_force_bounded_scan_replay_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service
                .handle(
                    "replay.app",
                    Request::RegisterResource(resource("duplicate", ResourceKind::AppendOnlyLog)),
                )
                .await,
            Response::Resource(_)
        ));
        let resource = service
            .owned_resource("replay.app", "duplicate", &[ResourceKind::AppendOnlyLog])
            .await
            .unwrap();
        let repeated = "55".repeat(32);
        for mutation_id in ["11".repeat(32), repeated.clone(), repeated.clone()] {
            service
                .backends
                .append(
                    service.resource_path(&resource.key),
                    encode_core_entry(&mutation_id, b"payload").unwrap(),
                )
                .await
                .unwrap();
        }
        service.ensure_core_mutation_index(&resource).await.unwrap();
        assert!(
            service
                .core_mutation_seen(&resource, &repeated)
                .await
                .unwrap()
        );
        let indexes = service.core_mutation_indexes.lock().await;
        assert!(!indexes[&storage_id(&resource.key)].physical_ids_sorted);
    }

    #[test]
    fn legacy_log_candidate_window_is_bounded_and_keeps_first_occurrence() {
        let mut candidates = BTreeMap::new();
        for (index, mutation_id) in ["09", "03", "01", "07", "03", "02", "00", "05"]
            .into_iter()
            .enumerate()
        {
            retain_legacy_log_candidate(
                &mut candidates,
                4,
                Cow::Borrowed(mutation_id),
                index as u64,
            );
            assert!(candidates.len() <= 4);
        }
        assert_eq!(
            candidates.into_iter().collect::<Vec<_>>(),
            vec![
                ("00".to_string(), 6),
                ("01".to_string(), 2),
                ("02".to_string(), 5),
                ("03".to_string(), 1),
            ]
        );
    }

    #[tokio::test]
    async fn log_read_preserves_logical_mutation_order_for_out_of_order_history() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service
                .handle(
                    "log.app",
                    Request::RegisterResource(resource("history", ResourceKind::AppendOnlyLog)),
                )
                .await,
            Response::Resource(_)
        ));
        let resource = service
            .owned_resource("log.app", "history", &[ResourceKind::AppendOnlyLog])
            .await
            .unwrap();
        for (mutation_id, payload) in [
            ("22".repeat(32), b"second".as_slice()),
            ("11".repeat(32), b"first".as_slice()),
        ] {
            service
                .backends
                .append(
                    service.resource_path(&resource.key),
                    encode_core_entry(&mutation_id, payload).unwrap(),
                )
                .await
                .unwrap();
        }

        assert_eq!(
            service.read_log_range(&resource, 0, 2).await.unwrap(),
            vec![b"first".to_vec(), b"second".to_vec()]
        );
        let index = service.core_mutation_indexes.lock().await;
        assert!(!index[&storage_id(&resource.key)].physical_ids_sorted);
    }

    #[tokio::test]
    async fn log_read_tracks_ordered_appends_without_rebuilding_history() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service
                .handle(
                    "log.app",
                    Request::RegisterResource(resource("ordered", ResourceKind::AppendOnlyLog)),
                )
                .await,
            Response::Resource(_)
        ));
        let resource = service
            .owned_resource("log.app", "ordered", &[ResourceKind::AppendOnlyLog])
            .await
            .unwrap();

        service.ensure_core_mutation_index(&resource).await.unwrap();
        assert_eq!(
            service
                .append_local_core_mutation(&resource, b"one".to_vec())
                .await
                .unwrap()
                .len(),
            160
        );
        service
            .append_local_core_mutation(&resource, b"two".to_vec())
            .await
            .unwrap();

        assert_eq!(
            service.read_log_range(&resource, 1, 1).await.unwrap(),
            vec![b"two".to_vec()]
        );
        let index = service.core_mutation_indexes.lock().await;
        let index = &index[&storage_id(&resource.key)];
        assert!(index.physical_ids_sorted);
        assert_eq!(index.physical_length, 2);
    }

    #[tokio::test]
    async fn log_read_fast_path_stays_within_indexed_snapshot_length() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        assert!(matches!(
            service
                .handle(
                    "log.app",
                    Request::RegisterResource(resource("snapshot", ResourceKind::AppendOnlyLog)),
                )
                .await,
            Response::Resource(_)
        ));
        let resource = service
            .owned_resource("log.app", "snapshot", &[ResourceKind::AppendOnlyLog])
            .await
            .unwrap();
        service
            .append_local_core_mutation(&resource, b"one".to_vec())
            .await
            .unwrap();
        service.ensure_core_mutation_index(&resource).await.unwrap();

        let unseen_id = "22".repeat(80);
        service
            .backends
            .append(
                service.resource_path(&resource.key),
                encode_core_entry(&unseen_id, b"two").unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            service.read_log_range(&resource, 0, 2).await.unwrap(),
            vec![b"one".to_vec()]
        );
    }

    #[tokio::test]
    async fn append_log_and_hyperdrive_cover_chat_and_folder_sync() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        service
            .handle(
                "collaboration.app",
                Request::RegisterApp(AppRegistration {
                    display_name: "Collaboration".into(),
                    protocols: vec!["chat".into()],
                }),
            )
            .await;
        service
            .handle(
                "collaboration.app",
                Request::RegisterResource(resource("chat", ResourceKind::AppendOnlyLog)),
            )
            .await;
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::LogAppend {
                        resource_id: "chat".into(),
                        block: b"hello".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        service
            .handle(
                "collaboration.app",
                Request::RegisterResource(resource("folder", ResourceKind::Hyperdrive)),
            )
            .await;
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FilePut {
                        resource_id: "folder".into(),
                        path: "/note.txt".into(),
                        bytes: b"persistent".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FileGet {
                        resource_id: "folder".into(),
                        path: "/note.txt".into(),
                    },
                )
                .await,
            Response::Value(Some(b"persistent".to_vec()))
        );
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FileList {
                        resource_id: "folder".into(),
                        prefix: "/".into(),
                    },
                )
                .await,
            Response::Files(vec![FileEntry {
                path: "/note.txt".into(),
                size: 10,
                content_hash: content_digest(b"persistent"),
            }])
        );
        let storage = storage_id(&ResourceKey {
            app_id: "collaboration.app".into(),
            resource_id: "folder".into(),
        });
        let first_revision =
            service.state.lock().await.file_revisions[&storage]["/note.txt"].clone();
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FileDelete {
                        resource_id: "folder".into(),
                        path: "/note.txt".into(),
                    },
                )
                .await,
            Response::Applied
        );
        let delete_revision =
            service.state.lock().await.file_revisions[&storage]["/note.txt"].clone();
        assert_ne!(first_revision, delete_revision);
        assert_eq!(
            service
                .handle(
                    "collaboration.app",
                    Request::FilePut {
                        resource_id: "folder".into(),
                        path: "/note.txt".into(),
                        bytes: b"persistent".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        let restored_revision =
            service.state.lock().await.file_revisions[&storage]["/note.txt"].clone();
        assert_ne!(delete_revision, restored_revision);
    }

    #[tokio::test]
    async fn linked_device_can_replicate_an_unshared_resource() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [71; 32];
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "sync.app".into(),
                resource_id: "private-folder".into(),
            },
            display_name: "Private folder".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: hex::encode([90u8; 32]),
            metadata: BTreeMap::new(),
        };
        service
            .apply_resource_mutation(
                peer,
                "",
                resource,
                &"ab".repeat(32),
                ResourceMutation::FilePut {
                    path: "phone.txt".into(),
                    bytes: b"from phone".to_vec(),
                },
            )
            .await;
        assert_eq!(
            service
                .handle(
                    "sync.app",
                    Request::FileGet {
                        resource_id: "private-folder".into(),
                        path: "phone.txt".into(),
                    },
                )
                .await,
            Response::Value(Some(b"from phone".to_vec()))
        );
    }

    #[tokio::test]
    async fn file_get_ranges_are_bounded_and_share_read_authorization() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().join("data")).unwrap();
        for (id, kind) in [
            ("files", ResourceKind::Hyperdrive),
            ("kv", ResourceKind::KeyValue),
        ] {
            assert!(matches!(
                service
                    .handle("ranges.app", Request::RegisterResource(resource(id, kind)))
                    .await,
                Response::Resource(_)
            ));
        }
        let bytes: Vec<u8> = (0..centeral_sdk::protocol::MAX_FILE_GET_RANGE_BYTES as usize * 2 + 9)
            .map(|index| (index % 256) as u8)
            .collect();
        assert_eq!(
            service
                .handle(
                    "ranges.app",
                    Request::FilePut {
                        resource_id: "files".into(),
                        path: "chunk".into(),
                        bytes: bytes.clone(),
                    }
                )
                .await,
            Response::Applied
        );
        for (offset, length, expected) in [
            (0, 8, bytes[..8].to_vec()),
            (11, 9, bytes[11..20].to_vec()),
            (
                bytes.len() as u64 - 3,
                32,
                bytes[bytes.len() - 3..].to_vec(),
            ),
            (bytes.len() as u64, 32, Vec::new()),
            (1, 0, Vec::new()),
        ] {
            assert_eq!(
                service
                    .handle(
                        "ranges.app",
                        Request::FileGetRange {
                            resource_id: "files".into(),
                            path: "chunk".into(),
                            offset,
                            length,
                        }
                    )
                    .await,
                Response::Value(Some(expected))
            );
        }
        for (offset, length) in [
            (bytes.len() as u64 + 1, 1),
            (u64::MAX, 1),
            (0, centeral_sdk::protocol::MAX_FILE_GET_RANGE_BYTES + 1),
        ] {
            assert!(matches!(
                service
                    .handle(
                        "ranges.app",
                        Request::FileGetRange {
                            resource_id: "files".into(),
                            path: "chunk".into(),
                            offset,
                            length,
                        }
                    )
                    .await,
                Response::Error { .. }
            ));
        }
        assert_eq!(
            service
                .handle(
                    "ranges.app",
                    Request::FileGetRange {
                        resource_id: "files".into(),
                        path: "missing".into(),
                        offset: 0,
                        length: 1,
                    }
                )
                .await,
            Response::Value(None)
        );
        for (app_id, resource_id) in [("other.app", "files"), ("ranges.app", "kv")] {
            let full = service
                .handle(
                    app_id,
                    Request::FileGet {
                        resource_id: resource_id.into(),
                        path: "chunk".into(),
                    },
                )
                .await;
            let range = service
                .handle(
                    app_id,
                    Request::FileGetRange {
                        resource_id: resource_id.into(),
                        path: "chunk".into(),
                        offset: 0,
                        length: 1,
                    },
                )
                .await;
            assert!(matches!(full, Response::Error { .. }));
            assert_eq!(full, range);
        }
        let endpoint = temp.path().join("endpoint.json");
        let server = Server::bind(&endpoint, service).await.unwrap();
        let task = tokio::spawn(server.run());
        let client = centeral_sdk::Client::connect_to("ranges.app", &endpoint)
            .await
            .unwrap();
        let range = client
            .file_get_range(
                "files",
                "chunk",
                1,
                centeral_sdk::protocol::MAX_FILE_GET_RANGE_BYTES,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            range,
            bytes[1..1 + centeral_sdk::protocol::MAX_FILE_GET_RANGE_BYTES as usize]
        );
        assert!(
            serde_json::to_vec(&Response::Value(Some(range)))
                .unwrap()
                .len()
                < 192 * 1024
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn kv_get_ranges_are_bounded_and_share_read_authorization() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().join("data")).unwrap();
        for (id, kind) in [
            ("kv", ResourceKind::KeyValue),
            ("files", ResourceKind::Hyperdrive),
        ] {
            assert!(matches!(
                service
                    .handle("ranges.app", Request::RegisterResource(resource(id, kind)))
                    .await,
                Response::Resource(_)
            ));
        }
        let value = vec![255; 512 * 1024 + 9];
        assert_eq!(
            service
                .handle(
                    "ranges.app",
                    Request::KvPut {
                        resource_id: "kv".into(),
                        key: "legacy-manifest".into(),
                        value: value.clone(),
                    }
                )
                .await,
            Response::Applied
        );
        for (offset, length, expected) in [
            (0, 8, value[..8].to_vec()),
            (100000, 9, value[100000..100009].to_vec()),
            (
                value.len() as u64 - 3,
                32,
                value[value.len() - 3..].to_vec(),
            ),
            (value.len() as u64, 32, Vec::new()),
            (1, 0, Vec::new()),
        ] {
            assert_eq!(
                service
                    .handle(
                        "ranges.app",
                        Request::KvGetRange {
                            resource_id: "kv".into(),
                            key: "legacy-manifest".into(),
                            offset,
                            length,
                        }
                    )
                    .await,
                Response::Value(Some(expected))
            );
        }
        for (offset, length) in [
            (value.len() as u64 + 1, 1),
            (u64::MAX, 1),
            (0, centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES + 1),
        ] {
            assert!(matches!(service.handle("ranges.app", Request::KvGetRange {
                resource_id: "kv".into(), key: "legacy-manifest".into(), offset, length,
            }).await, Response::Error { ref code, .. } if code == "range"));
        }
        assert_eq!(
            service
                .handle(
                    "ranges.app",
                    Request::KvGetRange {
                        resource_id: "kv".into(),
                        key: "missing".into(),
                        offset: 0,
                        length: 1,
                    }
                )
                .await,
            Response::Value(None)
        );
        for (app_id, resource_id, key) in [
            ("other.app", "kv", "legacy-manifest"),
            ("ranges.app", "files", "legacy-manifest"),
            ("ranges.app", "kv", ""),
        ] {
            let full = service
                .handle(
                    app_id,
                    Request::KvGet {
                        resource_id: resource_id.into(),
                        key: key.into(),
                    },
                )
                .await;
            let range = service
                .handle(
                    app_id,
                    Request::KvGetRange {
                        resource_id: resource_id.into(),
                        key: key.into(),
                        offset: 0,
                        length: 1,
                    },
                )
                .await;
            assert!(matches!(full, Response::Error { .. }));
            assert_eq!(full, range);
        }
        let endpoint = temp.path().join("endpoint.json");
        let server = Server::bind(&endpoint, service).await.unwrap();
        let task = tokio::spawn(server.run());
        let client = centeral_sdk::Client::connect_to("ranges.app", &endpoint)
            .await
            .unwrap();
        let range = client
            .kv_get_range(
                "kv",
                "legacy-manifest",
                1,
                centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            range,
            value[1..1 + centeral_sdk::protocol::MAX_KV_GET_RANGE_BYTES as usize]
        );
        assert!(
            serde_json::to_vec(&Response::Value(Some(range)))
                .unwrap()
                .len()
                < 192 * 1024
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn kv_snapshot_ranges_reject_mutation_between_pages() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().join("data")).unwrap();
        for (id, kind) in [
            ("kv", ResourceKind::KeyValue),
            ("files", ResourceKind::Hyperdrive),
        ] {
            assert!(matches!(
                service
                    .handle(
                        "snapshot.app",
                        Request::RegisterResource(resource(id, kind))
                    )
                    .await,
                Response::Resource(_)
            ));
        }
        let request = |offset, length, expected_hash: Option<&str>| Request::KvGetSnapshotRange {
            resource_id: "kv".into(),
            key: "manifest".into(),
            offset,
            length,
            expected_hash: expected_hash.map(str::to_owned),
        };
        assert_eq!(
            service.handle("snapshot.app", request(0, 1, None)).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: None,
                content_hash: None,
                total_size: 0
            })
        );
        let original =
            serde_json::to_vec(&serde_json::json!({"manifest": "a".repeat(70000)})).unwrap();
        let replacement =
            serde_json::to_vec(&serde_json::json!({"manifest": "b".repeat(70000)})).unwrap();
        assert_eq!(original.len(), replacement.len());
        assert_eq!(
            service
                .handle(
                    "snapshot.app",
                    Request::KvPut {
                        resource_id: "kv".into(),
                        key: "manifest".into(),
                        value: original.clone(),
                    }
                )
                .await,
            Response::Applied
        );
        let first = match service
            .handle("snapshot.app", request(0, 32768, None))
            .await
        {
            Response::ValueRange(page) => page,
            response => panic!("expected first snapshot page, got {response:?}"),
        };
        let hash = first.content_hash.as_deref().unwrap();
        assert_eq!(hash, hex::encode(Sha256::digest(&original)));
        assert_eq!(first.total_size, original.len() as u64);
        assert_eq!(first.value.as_deref().unwrap(), &original[..32768]);
        assert!(
            serde_json::to_vec(&Response::ValueRange(first.clone()))
                .unwrap()
                .len()
                < 192 * 1024
        );
        let mut assembled = first.value.clone().unwrap();
        while assembled.len() < original.len() {
            let offset = assembled.len();
            let page = match service
                .handle("snapshot.app", request(offset as u64, 32768, Some(hash)))
                .await
            {
                Response::ValueRange(page) => page,
                response => panic!("expected pinned page, got {response:?}"),
            };
            assert_eq!(page.content_hash, first.content_hash);
            assert_eq!(page.total_size, first.total_size);
            assembled.extend(page.value.unwrap());
        }
        assert_eq!(assembled, original);
        for (offset, length, expected) in [
            (10000, 9, original[10000..10009].to_vec()),
            (
                original.len() as u64 - 2,
                32,
                original[original.len() - 2..].to_vec(),
            ),
            (original.len() as u64, 32, Vec::new()),
            (1, 0, Vec::new()),
        ] {
            assert_eq!(
                service
                    .handle("snapshot.app", request(offset, length, Some(hash)))
                    .await,
                Response::ValueRange(centeral_sdk::ValueRange {
                    value: Some(expected),
                    content_hash: first.content_hash.clone(),
                    total_size: first.total_size,
                })
            );
        }
        for (offset, length) in [(original.len() as u64 + 1, 1), (u64::MAX, 1), (0, 32769)] {
            assert!(
                matches!(service.handle("snapshot.app", request(offset, length, Some(hash))).await,
                Response::Error { ref code, .. } if code == "range")
            );
        }
        for invalid in [String::new(), "A".repeat(64), "g".repeat(64)] {
            assert!(
                matches!(service.handle("snapshot.app", request(0, 1, Some(&invalid))).await,
                Response::Error { ref code, .. } if code == "snapshot")
            );
        }
        for (app_id, resource_id, key) in [
            ("other.app", "kv", "manifest"),
            ("snapshot.app", "files", "manifest"),
            ("snapshot.app", "kv", ""),
        ] {
            let full = service
                .handle(
                    app_id,
                    Request::KvGet {
                        resource_id: resource_id.into(),
                        key: key.into(),
                    },
                )
                .await;
            let range = service
                .handle(
                    app_id,
                    Request::KvGetSnapshotRange {
                        resource_id: resource_id.into(),
                        key: key.into(),
                        offset: 0,
                        length: 1,
                        expected_hash: None,
                    },
                )
                .await;
            assert!(matches!(full, Response::Error { .. }));
            assert_eq!(full, range);
        }
        assert_eq!(
            service
                .handle(
                    "snapshot.app",
                    Request::KvPut {
                        resource_id: "kv".into(),
                        key: "manifest".into(),
                        value: replacement.clone(),
                    }
                )
                .await,
            Response::Applied
        );
        assert!(
            matches!(service.handle("snapshot.app", request(32768, 32768, Some(hash))).await,
            Response::Error { ref code, .. } if code == "snapshot_changed")
        );
        let endpoint = temp.path().join("endpoint.json");
        let server = Server::bind(&endpoint, service).await.unwrap();
        let task = tokio::spawn(server.run());
        let client = centeral_sdk::Client::connect_to("snapshot.app", &endpoint)
            .await
            .unwrap();
        let new_first = client
            .kv_get_snapshot_range("kv", "manifest", 0, 32768, None)
            .await
            .unwrap();
        assert_eq!(
            new_first.content_hash,
            Some(hex::encode(Sha256::digest(&replacement)))
        );
        assert_eq!(new_first.value.as_deref().unwrap(), &replacement[..32768]);
        assert!(
            matches!(client.kv_get_snapshot_range("kv", "manifest", 32768, 32768, Some(hash)).await,
            Err(centeral_sdk::Error::Rejected { ref code, .. }) if code == "snapshot_changed")
        );
        client.kv_delete("kv", "manifest").await.unwrap();
        assert!(
            matches!(client.kv_get_snapshot_range("kv", "manifest", 32768, 32768, new_first.content_hash.as_deref()).await,
            Err(centeral_sdk::Error::Rejected { ref code, .. }) if code == "snapshot_changed")
        );
        assert_eq!(
            client
                .kv_get_snapshot_range("kv", "manifest", 0, 1, None)
                .await
                .unwrap(),
            centeral_sdk::ValueRange {
                value: None,
                content_hash: None,
                total_size: 0
            }
        );
        client.kv_put("kv", "manifest", Vec::new()).await.unwrap();
        assert_eq!(
            client
                .kv_get_snapshot_range("kv", "manifest", 0, 1, None)
                .await
                .unwrap(),
            centeral_sdk::ValueRange {
                value: Some(Vec::new()),
                content_hash: Some(hex::encode(Sha256::digest([]))),
                total_size: 0
            }
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn replicated_kv_revision_advances_durable_local_clock() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [73; 32];
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "sync.app".into(),
                resource_id: "shared-kv".into(),
            },
            display_name: "Shared KV".into(),
            kind: ResourceKind::KeyValue,
            public_key: hex::encode([91u8; 32]),
            metadata: BTreeMap::new(),
        };
        let storage = storage_id(&resource.key);
        let mutation_id = format!(
            "{:016x}{}{}{}",
            1_u64,
            hex::encode(peer),
            storage,
            "00".repeat(8)
        );
        let remote_counter = 500_u64;
        let block = centeral_core::kv::KvOp::put(
            "key",
            b"remote".to_vec(),
            centeral_core::kv::Revision {
                counter: remote_counter,
                writer: peer,
            },
        )
        .unwrap()
        .encode()
        .unwrap();

        service
            .apply_resource_mutation(
                peer,
                "",
                resource.clone(),
                &mutation_id,
                ResourceMutation::CoreBlock { block },
            )
            .await;
        assert_eq!(
            service
                .state
                .lock()
                .await
                .kv_revision_sequences
                .get(&storage),
            Some(&remote_counter)
        );
        drop(service);

        let reopened = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let local = encode_kv_operation(
            &reopened.state,
            &resource.key,
            "key".into(),
            Some(b"local".to_vec()),
        )
        .await
        .unwrap();
        let local = centeral_core::kv::KvOp::decode(&local).unwrap();
        assert_eq!(local.revision.counter, remote_counter + 1);
    }

    #[tokio::test]
    async fn duplicate_core_replay_repairs_missing_durable_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [75; 32];
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "sync.app".into(),
                resource_id: "recovered-kv".into(),
            },
            display_name: "Recovered KV".into(),
            kind: ResourceKind::KeyValue,
            public_key: hex::encode([92u8; 32]),
            metadata: BTreeMap::new(),
        };
        let storage = storage_id(&resource.key);
        let mutation_id = format!(
            "{:016x}{}{}{}",
            9_u64,
            hex::encode(peer),
            storage,
            "00".repeat(8)
        );
        let remote_counter = 700_u64;
        let block = centeral_core::kv::KvOp::put(
            "key",
            b"already durable".to_vec(),
            centeral_core::kv::Revision {
                counter: remote_counter,
                writer: peer,
            },
        )
        .unwrap()
        .encode()
        .unwrap();
        let backend_path = service.resource_path(&resource.key);
        service
            .backends
            .create(backend_path.clone(), ResourceKind::KeyValue)
            .await
            .unwrap();
        service
            .backends
            .append(
                backend_path,
                encode_core_entry(&mutation_id, &block).unwrap(),
            )
            .await
            .unwrap();

        service
            .apply_resource_mutation(
                peer,
                "",
                resource.clone(),
                &mutation_id,
                ResourceMutation::CoreBlock { block },
            )
            .await;

        let state = service.state.lock().await;
        assert!(state.resources.iter().any(|item| item == &resource));
        assert_eq!(state.resource_mutation_sequences.get(&storage), Some(&9));
        assert_eq!(
            state.kv_revision_sequences.get(&storage),
            Some(&remote_counter)
        );
    }

    #[tokio::test]
    async fn replicated_resource_mutations_obey_application_payload_limits() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [74; 32];
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        let resource = ResourceRecord {
            key: ResourceKey {
                app_id: "sync.app".into(),
                resource_id: "oversized-kv".into(),
            },
            display_name: "Oversized KV".into(),
            kind: ResourceKind::KeyValue,
            public_key: hex::encode([93u8; 32]),
            metadata: BTreeMap::new(),
        };
        let storage = storage_id(&resource.key);
        let mutation_id = format!(
            "{:016x}{}{}{}",
            1_u64,
            hex::encode(peer),
            storage,
            "00".repeat(8)
        );
        let block = centeral_core::kv::KvOp::put(
            "key",
            vec![0; MAX_LOCAL_BINARY_PAYLOAD_BYTES + 1],
            centeral_core::kv::Revision {
                counter: 1,
                writer: peer,
            },
        )
        .unwrap()
        .encode()
        .unwrap();
        assert!(block.len() <= MAX_RESOURCE_MUTATION_BYTES);

        service
            .apply_resource_mutation(
                peer,
                "",
                resource.clone(),
                &mutation_id,
                ResourceMutation::CoreBlock { block },
            )
            .await;

        let state = service.state.lock().await;
        assert!(!state.resources.iter().any(|item| item.key == resource.key));
        assert!(!state.kv_revision_sequences.contains_key(&storage));
    }

    #[tokio::test]
    async fn pending_resource_deletion_blocks_replicated_resurrection() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = [72; 32];
        let key = ResourceKey {
            app_id: "sync.app".into(),
            resource_id: "deleted-folder".into(),
        };
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        service
            .state
            .lock()
            .await
            .pending_resource_deletions
            .push(key.clone());
        let resource = ResourceRecord {
            key: key.clone(),
            display_name: "Deleted folder".into(),
            kind: ResourceKind::Hyperdrive,
            public_key: hex::encode([94u8; 32]),
            metadata: BTreeMap::new(),
        };

        service
            .apply_resource_mutation(
                peer,
                "",
                resource,
                &"ab".repeat(32),
                ResourceMutation::FilePut {
                    path: "phone.txt".into(),
                    bytes: b"from phone".to_vec(),
                },
            )
            .await;

        let state = service.state.lock().await;
        assert!(!state.resources.iter().any(|resource| resource.key == key));
        assert!(state.pending_resource_deletions.contains(&key));
        drop(state);
        assert!(!service.resource_path(&key).exists());
    }

    #[tokio::test]
    async fn public_sdk_composes_resources_groups_sessions_tunnels_and_events() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = temp.path().join("endpoint.json");
        let service = CenteralService::open(temp.path().join("data")).unwrap();
        let server = Server::bind(&endpoint, service).await.unwrap();
        let task = tokio::spawn(server.run());

        let client = centeral_sdk::Client::connect_to("Any app id / 日本語", &endpoint)
            .await
            .unwrap();
        client
            .register_app(
                "Everything app",
                vec!["chat".into(), "remote.desktop".into()],
            )
            .await
            .unwrap();
        client
            .register_resource(
                "calendar/config",
                "Calendar",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        let devices = client.devices().await.unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].current);
        assert!(matches!(
            client
                .create_device_invite(std::time::Duration::from_secs(60))
                .await,
            Err(centeral_sdk::Error::Rejected { ref code, .. }) if code == "network"
        ));
        let group = client.create_group("Friends").await.unwrap();
        client
            .share_resource(&group.id, "calendar/config")
            .await
            .unwrap();

        let session = client
            .open_session(
                Target::Group {
                    group_id: group.id.clone(),
                },
                "voice.opus",
                SessionTransport::Datagram,
                BTreeMap::new(),
            )
            .await
            .unwrap();
        client.accept_session(&session.id).await.unwrap();
        client
            .session_send_datagram(&session.id, b"audio packet".to_vec())
            .await
            .unwrap();

        client
            .register_tunnel(
                "ssh/devbox",
                "Development SSH",
                TunnelTransport::Tcp,
                "127.0.0.1",
                22,
            )
            .await
            .unwrap();
        client
            .set_tunnel_access("ssh/devbox", Target::Group { group_id: group.id }, true)
            .await
            .unwrap();
        assert_eq!(client.tunnels().await.unwrap().len(), 1);

        let event_client = client.event_client().await.unwrap();
        let events = event_client
            .wait_events(0, 100, std::time::Duration::from_millis(50))
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event.event, Event::SessionDatagram { .. }))
        );
        task.abort();
    }

    #[tokio::test]
    async fn event_wait_is_woken_without_polling() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let waiter = service.clone();
        let task = tokio::spawn(async move {
            waiter
                .handle(
                    "events.app",
                    Request::WaitEvents {
                        after_sequence: 0,
                        limit: 10,
                        timeout_ms: 5_000,
                    },
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        service
            .handle(
                "events.app",
                Request::RegisterResource(resource("notes", ResourceKind::KeyValue)),
            )
            .await;
        let response = tokio::time::timeout(std::time::Duration::from_millis(500), task)
            .await
            .expect("event waiter was not notified")
            .unwrap();
        assert!(matches!(response, Response::Events(events) if !events.is_empty()));
    }

    #[test]
    fn startup_rejects_revoked_current_device_in_registry() {
        let temp = tempfile::tempdir().unwrap();
        let current = hex::encode([33_u8; 32]);
        let state = ServiceState {
            local_public_key: hex::encode([34_u8; 32]),
            current_device_id: current.clone(),
            devices: vec![DeviceRecord {
                id: current,
                name: "Revoked phone".into(),
                platform: "android".into(),
                added_at: 1,
                last_seen_at: 1,
                current: true,
                revoked: true,
            }],
            ..ServiceState::default()
        };
        persist_state(temp.path(), &state, None).unwrap();
        let error = CenteralService::open(temp.path().to_path_buf())
            .err()
            .expect("startup must fail");
        assert!(error.contains("current device is revoked"));
    }

    #[test]
    fn startup_rejects_over_limit_persisted_account_state() {
        let temp = tempfile::tempdir().unwrap();
        let apps = (0..=MAX_ACCOUNT_APPS)
            .map(|index| AppRecord {
                id: format!("app.{index}"),
                display_name: "App".into(),
                protocols: Vec::new(),
            })
            .collect();
        let state = ServiceState {
            apps,
            ..ServiceState::default()
        };
        persist_state(temp.path(), &state, None).unwrap();
        let error = CenteralService::open(temp.path().to_path_buf())
            .err()
            .expect("startup must fail");
        assert!(error.contains("service registry is malformed"));
    }

    #[test]
    fn startup_rejects_orphaned_resource_clock_state() {
        let temp = tempfile::tempdir().unwrap();
        let mut state = ServiceState::default();
        state
            .resource_mutation_sequences
            .insert(hex::encode([9_u8; 32]), 7);
        persist_state(temp.path(), &state, None).unwrap();
        let error = CenteralService::open(temp.path().to_path_buf())
            .err()
            .expect("startup must fail");
        assert!(error.contains("service registry is malformed"));
    }

    #[test]
    fn startup_rejects_duplicate_persisted_devices() {
        let temp = tempfile::tempdir().unwrap();
        let current = hex::encode([35_u8; 32]);
        let device = DeviceRecord {
            id: current.clone(),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: true,
            revoked: false,
        };
        let state = ServiceState {
            local_public_key: hex::encode([36_u8; 32]),
            current_device_id: current,
            devices: vec![device.clone(), device],
            ..ServiceState::default()
        };
        persist_state(temp.path(), &state, None).unwrap();
        let error = CenteralService::open(temp.path().to_path_buf())
            .err()
            .expect("startup must fail");
        assert!(error.contains("device registry is malformed"));
    }

    #[tokio::test]
    async fn production_registry_is_encrypted_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let seed = [77; 32];
        let state_key = derive_state_key(&seed);
        let service =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(state_key))
                .unwrap();
        service
            .set_local_public_key(hex::encode(peeroxide::KeyPair::from_seed(seed).public_key))
            .await
            .unwrap();
        service
            .handle(
                "private.app",
                Request::RegisterResource(resource("private", ResourceKind::KeyValue)),
            )
            .await;
        service
            .handle(
                "private.app",
                Request::KvPut {
                    resource_id: "private".into(),
                    key: "token".into(),
                    value: b"plaintext-secret".to_vec(),
                },
            )
            .await;
        let registry = std::fs::read(state_path(temp.path())).unwrap();
        assert!(registry.starts_with(ENCRYPTED_REGISTRY_V2_MAGIC));
        assert!(!registry.windows(11).any(|window| window == b"private.app"));
        assert!(
            !registry
                .windows(16)
                .any(|window| window == b"plaintext-secret")
        );
        let state = load_state(temp.path(), Some(&state_key)).unwrap();
        assert_eq!(state.resources.len(), 1);
    }

    #[test]
    fn legacy_ctral1_registry_remains_readable() {
        let temp = tempfile::tempdir().unwrap();
        let state_key = derive_state_key(&[88; 32]);
        let state = ServiceState {
            local_public_key: hex::encode([89_u8; 32]),
            ..ServiceState::default()
        };
        const HEADER_BYTES: usize = 6 + 24;
        const TAG_BYTES: usize = 16;
        let nonce = [7_u8; 24];
        let mut prefix = [0_u8; HEADER_BYTES];
        prefix[..6].copy_from_slice(b"CTRAL1");
        prefix[6..].copy_from_slice(&nonce);
        let mut bytes =
            serialize_with_prefix_limit(&state, &prefix, MAX_SERVICE_REGISTRY_BYTES - TAG_BYTES)
                .unwrap();
        let cipher = XChaCha20Poly1305::new((&state_key).into());
        let tag =
            xchacha_encrypt_detached(&cipher, &nonce, b"", &mut bytes[HEADER_BYTES..]).unwrap();
        bytes.extend_from_slice(tag.as_slice());
        let path = state_path(temp.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();

        let loaded = load_state(temp.path(), Some(&state_key)).unwrap();
        assert_eq!(loaded.local_public_key, state.local_public_key);
    }

    #[test]
    fn chunked_registry_rejects_tampering_truncation_and_trailing_data() {
        let temp = tempfile::tempdir().unwrap();
        let state_key = derive_state_key(&[90; 32]);
        let state = ServiceState {
            local_public_key: hex::encode([91_u8; 32]),
            ..ServiceState::default()
        };
        persist_state(temp.path(), &state, Some(&state_key)).unwrap();
        let path = state_path(temp.path());
        let original = std::fs::read(&path).unwrap();
        assert!(original.starts_with(ENCRYPTED_REGISTRY_V2_MAGIC));
        assert!(load_state(temp.path(), Some(&derive_state_key(&[93; 32]))).is_err());

        let mut tampered = original.clone();
        let first_ciphertext = ENCRYPTED_REGISTRY_V2_MAGIC.len()
            + ENCRYPTED_REGISTRY_V2_NONCE_PREFIX_BYTES
            + 4
            + ENCRYPTED_REGISTRY_V2_TAG_BYTES;
        tampered[first_ciphertext] ^= 0x80;
        std::fs::write(&path, tampered).unwrap();
        assert!(load_state(temp.path(), Some(&state_key)).is_err());

        std::fs::write(&path, &original[..original.len() - 1]).unwrap();
        assert!(load_state(temp.path(), Some(&state_key)).is_err());

        let mut trailing = original;
        trailing.push(0);
        std::fs::write(&path, trailing).unwrap();
        assert!(load_state(temp.path(), Some(&state_key)).is_err());
    }

    #[test]
    fn chunked_registry_round_trips_multiple_chunks() {
        let temp = tempfile::tempdir().unwrap();
        let state_key = derive_state_key(&[92; 32]);
        let state = ServiceState {
            account_state_revision: "x".repeat(ENCRYPTED_REGISTRY_V2_CHUNK_BYTES * 2 + 17),
            ..ServiceState::default()
        };
        persist_state(temp.path(), &state, Some(&state_key)).unwrap();
        let loaded = load_state(temp.path(), Some(&state_key)).unwrap();
        assert_eq!(loaded.account_state_revision, state.account_state_revision);
    }

    #[test]
    fn oversized_service_registry_is_rejected_before_reading() {
        let temp = tempfile::tempdir().unwrap();
        let path = state_path(temp.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_SERVICE_REGISTRY_BYTES as u64 + 1).unwrap();
        let error = load_state(temp.path(), None).err().expect("load must fail");
        assert!(error.contains("service registry exceeds"));
    }

    #[test]
    fn keyed_registry_rejects_plaintext_downgrade() {
        let temp = tempfile::tempdir().unwrap();
        let path = state_path(temp.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&ServiceState::default()).unwrap()).unwrap();
        let error = load_state(temp.path(), Some(&derive_state_key(&[91; 32])))
            .err()
            .expect("load must fail");
        assert!(error.contains("not authenticated"));
    }

    #[tokio::test]
    async fn revoked_transport_cannot_become_current_device() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let revoked = hex::encode([55_u8; 32]);
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: revoked.clone(),
                name: "Revoked".into(),
                platform: "linux".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: true,
            });
        }
        assert!(service.set_current_device_identity(revoked).await.is_err());
    }

    #[test]
    fn equal_clock_device_metadata_converges_deterministically() {
        let id = hex::encode([7_u8; 32]);
        let mut left = DeviceRecord {
            id: id.clone(),
            name: "Alpha".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 100,
            current: false,
            revoked: false,
        };
        let mut right = DeviceRecord {
            id,
            name: "Zulu".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 100,
            current: false,
            revoked: false,
        };
        let left_input = left.clone();
        let right_input = right.clone();
        CenteralService::merge_device_record(&mut left, right_input);
        CenteralService::merge_device_record(&mut right, left_input);
        assert_eq!(left.name, "Zulu");
        assert_eq!(right.name, "Zulu");
    }

    #[test]
    fn paired_device_import_rejects_duplicate_and_revoked_current_records() {
        let temp = tempfile::tempdir().unwrap();
        let current_id = hex::encode([7u8; 32]);
        let current = DeviceRecord {
            id: current_id.clone(),
            name: "Laptop".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        };
        assert!(
            import_paired_devices(
                temp.path(),
                &[9u8; 32],
                current_id.clone(),
                "Laptop".into(),
                "linux".into(),
                vec![current.clone(), current.clone()],
            )
            .is_err()
        );

        let mut revoked = current;
        revoked.revoked = true;
        assert!(
            import_paired_devices(
                temp.path(),
                &[9u8; 32],
                current_id,
                "Laptop".into(),
                "linux".into(),
                vec![revoked],
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn stale_device_revocation_does_not_roll_back_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let sender = peeroxide::KeyPair::from_seed([40; 32]).public_key;
        let target = peeroxide::KeyPair::from_seed([41; 32]).public_key;
        let target_id = hex::encode(target);
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: hex::encode(sender),
                name: "Phone".into(),
                platform: "android".into(),
                added_at: 1,
                last_seen_at: 10,
                current: false,
                revoked: false,
            });
            state.devices.push(DeviceRecord {
                id: target_id.clone(),
                name: "New name".into(),
                platform: "linux".into(),
                added_at: 2,
                last_seen_at: 20,
                current: false,
                revoked: false,
            });
            service.persist(&state).unwrap();
        }

        service
            .apply_device_sync(
                sender,
                vec![DeviceRecord {
                    id: target_id.clone(),
                    name: "Old name".into(),
                    platform: "old-platform".into(),
                    added_at: 2,
                    last_seen_at: 5,
                    current: false,
                    revoked: true,
                }],
            )
            .await;

        let state = service.state.lock().await;
        let target = state
            .devices
            .iter()
            .find(|device| device.id == target_id)
            .unwrap();
        assert!(target.revoked);
        assert_eq!(target.name, "New name");
        assert_eq!(target.platform, "linux");
        assert_eq!(target.last_seen_at, 20);
    }

    #[test]
    fn account_state_sync_change_mask_is_section_scoped() {
        let app = AppRecord {
            id: "same.app".into(),
            display_name: "Same".into(),
            protocols: Vec::new(),
        };
        let person = AccountRecord {
            public_key: hex::encode([9_u8; 32]),
            display_name: Some("Remote".into()),
            status: ConnectionStatus::Connected,
            connected_at: Some(1),
        };
        let apps_revision = test_account_revision(10, 1);
        let people_revision = test_account_revision(10, 2);
        let people_update = test_account_revision(11, 3);
        let mut state = ServiceState::default();
        state.account_state_revisions.apps = apps_revision.clone();
        state.account_state_revisions.people = people_revision.clone();
        state
            .account_entity_revisions
            .apps
            .insert(app.id.clone(), apps_revision.clone());
        state
            .account_entity_revisions
            .people
            .insert(person.public_key.clone(), people_revision.clone());

        let mut entities = AccountEntityRevisions::default();
        entities.apps.insert(app.id.clone(), apps_revision.clone());
        entities
            .people
            .insert(person.public_key.clone(), people_update);
        let mask = account_state_sync_change_mask(
            &state,
            &AccountStateRevisions {
                apps: apps_revision,
                people: people_revision,
                ..AccountStateRevisions::default()
            },
            &entities,
            &[app],
            &[],
            &BTreeMap::new(),
            &[person],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        );

        assert!(!mask.apps);
        assert!(mask.people);
        assert!(!mask.resources);
        assert!(!mask.resource_owners);
        assert!(!mask.tunnels);
    }

    #[test]
    fn account_revision_rollback_records_only_changed_entity_metadata() {
        let mut state = ServiceState {
            local_public_key: hex::encode([1_u8; 32]),
            current_device_id: hex::encode([2_u8; 32]),
            ..ServiceState::default()
        };
        state.apps.push(AppRecord {
            id: "app".into(),
            display_name: "Before".into(),
            protocols: Vec::new(),
        });
        prepare_account_state_revision_in_place(&mut state).unwrap();

        let app_revision_before = state.account_entity_revisions.apps["app"].clone();
        let app_fingerprint_before = state.account_entity_fingerprints.apps["app"].clone();
        state
            .account_entity_revisions
            .resources
            .insert("resource".into(), "resource-before".into());
        state
            .account_entity_fingerprints
            .resources
            .insert("resource".into(), "resource-fingerprint-before".into());

        state.apps[0].display_name = "After".into();
        let mask = AccountStateSyncChangeMask {
            apps: true,
            ..AccountStateSyncChangeMask::default()
        };
        let mut rollback = AccountRevisionRollback::snapshot(&state, mask);
        prepare_account_state_revision_scoped(&mut state, &mut rollback, mask).unwrap();

        assert_eq!(rollback.apps.entries.len(), 1);
        assert_eq!(rollback.apps.entries[0].id, "app");
        assert!(rollback.resources.entries.is_empty());
        assert_ne!(
            state.account_entity_revisions.apps["app"],
            app_revision_before
        );

        state
            .account_entity_revisions
            .resources
            .insert("resource".into(), "resource-after".into());
        state
            .account_entity_fingerprints
            .resources
            .insert("resource".into(), "resource-fingerprint-after".into());
        rollback.restore(&mut state);

        assert_eq!(
            state.account_entity_revisions.apps["app"],
            app_revision_before
        );
        assert_eq!(
            state.account_entity_fingerprints.apps["app"],
            app_fingerprint_before
        );
        assert_eq!(
            state.account_entity_revisions.resources["resource"],
            "resource-after"
        );
        assert_eq!(
            state.account_entity_fingerprints.resources["resource"],
            "resource-fingerprint-after"
        );
    }

    #[test]
    fn account_state_sync_touched_entities_only_tracks_winning_modern_records() {
        let stable_revision = test_account_revision(10, 1);
        let newer_revision = test_account_revision(11, 2);
        let stable = AppRecord {
            id: "stable.app".into(),
            display_name: "Stable".into(),
            protocols: Vec::new(),
        };
        let changed = AppRecord {
            id: "changed.app".into(),
            display_name: "Changed".into(),
            protocols: Vec::new(),
        };
        let deleted = AppRecord {
            id: "deleted.app".into(),
            display_name: "Deleted".into(),
            protocols: Vec::new(),
        };
        let mut state = ServiceState {
            apps: vec![stable.clone(), changed.clone(), deleted.clone()],
            ..ServiceState::default()
        };
        for app in [&stable, &changed, &deleted] {
            state
                .account_entity_revisions
                .apps
                .insert(app.id.clone(), stable_revision.clone());
        }
        let mut entities = AccountEntityRevisions::default();
        entities
            .apps
            .insert(stable.id.clone(), stable_revision.clone());
        entities
            .apps
            .insert(changed.id.clone(), newer_revision.clone());
        entities
            .app_tombstones
            .insert(deleted.id.clone(), newer_revision.clone());
        let effective = AccountStateRevisions {
            apps: newer_revision,
            ..AccountStateRevisions::default()
        };

        let touched = account_state_sync_touched_entities(
            &state,
            AccountStateSyncChangeMask {
                apps: true,
                ..AccountStateSyncChangeMask::default()
            },
            &effective,
            &entities,
            &[stable, changed],
            &[],
            &BTreeMap::new(),
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        );

        assert_eq!(
            touched.apps,
            BTreeSet::from(["changed.app".to_string(), "deleted.app".to_string()])
        );
    }

    #[test]
    fn account_state_sync_owner_rollback_excludes_unchanged_existing_owners() {
        let stable_revision = test_account_revision(10, 1);
        let newer_revision = test_account_revision(11, 2);
        let make_resource = |id: &str, key_byte: u8| ResourceRecord {
            key: ResourceKey {
                app_id: "files.app".into(),
                resource_id: id.into(),
            },
            display_name: id.into(),
            kind: ResourceKind::Hyperdrive,
            public_key: hex::encode([key_byte; 32]),
            metadata: BTreeMap::new(),
        };
        let stable = make_resource("stable", 1);
        let deleted = make_resource("deleted", 2);
        let inserted = make_resource("inserted", 3);
        let stable_id = resource_entity_id(&stable.key);
        let deleted_id = resource_entity_id(&deleted.key);
        let inserted_id = resource_entity_id(&inserted.key);
        let owner = hex::encode([9_u8; 32]);
        let mut state = ServiceState {
            resources: vec![stable.clone(), deleted.clone()],
            resource_owners: BTreeMap::from([
                (stable_id.clone(), owner.clone()),
                (deleted_id.clone(), owner.clone()),
            ]),
            ..ServiceState::default()
        };
        state
            .account_entity_revisions
            .resources
            .insert(stable_id.clone(), stable_revision.clone());
        state
            .account_entity_revisions
            .resources
            .insert(deleted_id.clone(), stable_revision.clone());
        let mut entities = AccountEntityRevisions::default();
        entities
            .resources
            .insert(stable_id.clone(), stable_revision.clone());
        entities
            .resources
            .insert(inserted_id.clone(), newer_revision.clone());
        entities
            .resource_tombstones
            .insert(deleted_id.clone(), newer_revision.clone());
        let effective = AccountStateRevisions {
            resources: newer_revision,
            ..AccountStateRevisions::default()
        };
        let incoming_owners = BTreeMap::from([
            (stable_id.clone(), owner.clone()),
            (inserted_id.clone(), owner),
        ]);

        let touched = account_state_sync_touched_entities(
            &state,
            AccountStateSyncChangeMask {
                resources: true,
                resource_owners: true,
                ..AccountStateSyncChangeMask::default()
            },
            &effective,
            &entities,
            [].as_slice(),
            &[stable, inserted],
            &incoming_owners,
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        );

        assert_eq!(
            touched.resources,
            BTreeSet::from([deleted_id.clone(), inserted_id.clone()])
        );
        assert_eq!(
            touched.resource_owners,
            BTreeSet::from([deleted_id, inserted_id])
        );
        assert!(!touched.resource_owners.contains(&stable_id));
    }

    #[test]
    fn account_state_sync_delta_rollback_restores_exact_vector_order() {
        let app = |id: &str, display_name: &str| AppRecord {
            id: id.into(),
            display_name: display_name.into(),
            protocols: Vec::new(),
        };
        let before = vec![app("b", "B"), app("a", "A"), app("c", "C")];
        let mut local = before.clone();
        let touched = BTreeSet::from(["a".to_string(), "d".to_string()]);
        let rollback = AccountVecSectionRollback::snapshot(&local, &touched, true, |item| {
            Cow::Borrowed(item.id.as_str())
        });

        local = vec![app("a", "A2"), app("b", "B"), app("c", "C"), app("d", "D")];
        rollback.restore(&mut local, |item| Cow::Borrowed(item.id.as_str()));

        assert_eq!(local, before);
    }

    #[test]
    fn account_state_sync_delta_rollback_preserves_noncanonical_untouched_order() {
        let app = |id: &str, display_name: &str| AppRecord {
            id: id.into(),
            display_name: display_name.into(),
            protocols: Vec::new(),
        };
        let before = vec![app("c", "C"), app("b", "B"), app("a", "A")];
        let mut local = before.clone();
        let touched = BTreeSet::from(["a".to_string(), "d".to_string()]);
        let rollback = AccountVecSectionRollback::snapshot(&local, &touched, true, |item| {
            Cow::Borrowed(item.id.as_str())
        });
        let old_revision = test_account_revision(1, 1);
        let new_revision = test_account_revision(2, 1);
        let mut local_revisions = BTreeMap::from([
            ("a".to_string(), old_revision.clone()),
            ("b".to_string(), old_revision.clone()),
            ("c".to_string(), old_revision.clone()),
        ]);
        let mut local_tombstones = BTreeMap::new();
        let incoming_revisions = BTreeMap::from([
            ("a".to_string(), new_revision.clone()),
            ("d".to_string(), new_revision.clone()),
        ]);

        assert!(merge_account_entities(
            &mut local,
            vec![app("a", "A2"), app("d", "D")],
            &mut local_revisions,
            &mut local_tombstones,
            &incoming_revisions,
            &BTreeMap::new(),
            &new_revision,
            &old_revision,
            |item| Cow::Borrowed(item.id.as_str()),
        ));
        assert_eq!(
            local
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "b", "a", "d"]
        );

        rollback.restore(&mut local, |item| Cow::Borrowed(item.id.as_str()));
        assert_eq!(local, before);
    }

    #[test]
    fn modern_account_merge_keeps_canonical_vector_sorted() {
        let app = |id: &str, display_name: &str| AppRecord {
            id: id.into(),
            display_name: display_name.into(),
            protocols: Vec::new(),
        };
        let old_revision = test_account_revision(1, 1);
        let new_revision = test_account_revision(2, 1);
        let mut local = vec![app("a", "A"), app("c", "C")];
        let mut local_revisions = BTreeMap::from([
            ("a".to_string(), old_revision.clone()),
            ("c".to_string(), old_revision.clone()),
        ]);
        let mut local_tombstones = BTreeMap::new();
        let incoming_revisions = BTreeMap::from([
            ("b".to_string(), new_revision.clone()),
            ("c".to_string(), new_revision.clone()),
        ]);

        assert!(merge_account_entities(
            &mut local,
            vec![app("c", "C2"), app("b", "B")],
            &mut local_revisions,
            &mut local_tombstones,
            &incoming_revisions,
            &BTreeMap::new(),
            &new_revision,
            &old_revision,
            |item| Cow::Borrowed(item.id.as_str()),
        ));

        assert_eq!(
            local
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert_eq!(local[2].display_name, "C2");
    }

    #[tokio::test]
    async fn account_state_sync_persist_failure_restores_delta_and_side_effects() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = peeroxide::KeyPair::from_seed([57; 32]).public_key;
        let remove_app = AppRecord {
            id: "remove.app".into(),
            display_name: "Remove".into(),
            protocols: vec!["sync.test".into()],
        };
        let keep_app = AppRecord {
            id: "keep.app".into(),
            display_name: "Keep".into(),
            protocols: vec!["sync.test".into()],
        };
        let (keep_revision, incoming_revision, connection_policy) = {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: hex::encode(peer),
                name: "Phone".into(),
                platform: "android".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state.apps = vec![remove_app.clone(), keep_app.clone()];
            let local_public_key = state.local_public_key.clone();
            state.sessions.push(SessionRecord {
                id: "remove-session".into(),
                owner_app: remove_app.id.clone(),
                target: Target::Account {
                    public_key: local_public_key,
                },
                protocol: "sync.test".into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::new(),
                created_at: 1,
            });
            prepare_account_state_revision_in_place(&mut state).unwrap();
            let keep_revision = state
                .account_entity_revisions
                .apps
                .get(&keep_app.id)
                .unwrap()
                .clone();
            let incoming_revision =
                test_account_revision(state.next_mutation_sequence.saturating_add(100), 57);
            let connection_policy = state.connection_policy;
            service.persist(&state).unwrap();
            (keep_revision, incoming_revision, connection_policy)
        };
        let (before, before_event_bytes) = {
            let state = service.state.lock().await;
            (
                serde_json::to_value(&*state).unwrap(),
                state.event_bytes.clone(),
            )
        };
        let backup_path = block_service_persistence(temp.path());
        let mut entities = AccountEntityRevisions::default();
        entities.apps.insert(keep_app.id.clone(), keep_revision);
        entities
            .app_tombstones
            .insert(remove_app.id.clone(), incoming_revision.clone());

        service
            .apply_account_state_sync(
                peer,
                "",
                AccountStateRevisions {
                    apps: incoming_revision,
                    ..AccountStateRevisions::default()
                },
                entities,
                connection_policy,
                vec![keep_app],
                Vec::new(),
                BTreeMap::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                Vec::new(),
            )
            .await;

        restore_service_persistence(temp.path(), backup_path);
        let state = service.state.lock().await;
        assert_eq!(serde_json::to_value(&*state).unwrap(), before);
        assert_eq!(state.event_bytes, before_event_bytes);
    }

    #[test]
    fn touched_account_fingerprint_refresh_preserves_unrelated_entries() {
        let changed = AppRecord {
            id: "changed.app".into(),
            display_name: "Changed".into(),
            protocols: Vec::new(),
        };
        let mut state = ServiceState {
            apps: vec![
                changed.clone(),
                AppRecord {
                    id: "untouched.app".into(),
                    display_name: "Untouched".into(),
                    protocols: Vec::new(),
                },
            ],
            ..ServiceState::default()
        };
        state.account_entity_fingerprints.apps = BTreeMap::from([
            ("changed.app".into(), "stale".into()),
            ("deleted.app".into(), "stale-deleted".into()),
            ("untouched.app".into(), "keep".into()),
        ]);
        let touched = AccountSyncTouchedEntities {
            apps: BTreeSet::from(["changed.app".to_string(), "deleted.app".to_string()]),
            ..AccountSyncTouchedEntities::default()
        };

        refresh_account_entity_fingerprints_touched(&mut state, &touched);

        let changed_fingerprint = state_fingerprint(&changed);
        assert_eq!(
            state
                .account_entity_fingerprints
                .apps
                .get("changed.app")
                .map(String::as_str),
            Some(changed_fingerprint.as_str())
        );
        assert!(
            !state
                .account_entity_fingerprints
                .apps
                .contains_key("deleted.app")
        );
        assert_eq!(
            state
                .account_entity_fingerprints
                .apps
                .get("untouched.app")
                .map(String::as_str),
            Some("keep")
        );
    }

    #[test]
    fn scoped_account_fingerprint_refresh_preserves_unrelated_maps() {
        let mut state = ServiceState::default();
        state.apps.push(AppRecord {
            id: "app".into(),
            display_name: "App".into(),
            protocols: Vec::new(),
        });
        state
            .account_entity_fingerprints
            .resources
            .insert("resource".into(), "keep".into());

        refresh_account_entity_fingerprints_scoped(
            &mut state,
            AccountStateSyncChangeMask {
                apps: true,
                ..AccountStateSyncChangeMask::default()
            },
        );

        assert_eq!(
            state
                .account_entity_fingerprints
                .apps
                .get("app")
                .map(String::as_str),
            Some(state_fingerprint(&state.apps[0]).as_str())
        );
        assert_eq!(
            state
                .account_entity_fingerprints
                .resources
                .get("resource")
                .map(String::as_str),
            Some("keep")
        );
    }

    #[test]
    fn account_state_sync_change_mask_covers_section_revision_fallback() {
        let app = AppRecord {
            id: "fallback.app".into(),
            display_name: "Fallback".into(),
            protocols: Vec::new(),
        };
        let local_entity_revision = test_account_revision(5, 1);
        let section_revision = test_account_revision(10, 2);
        let mut state = ServiceState::default();
        state.account_state_revisions.apps = section_revision.clone();
        state
            .account_entity_revisions
            .apps
            .insert(app.id.clone(), local_entity_revision);
        let mut entities = AccountEntityRevisions::default();
        // Explicit metadata for another entity keeps this out of legacy whole-section
        // mode. The app still falls back to the section revision because it has no
        // per-entity revision in the incoming frame.
        entities
            .app_tombstones
            .insert("other.app".into(), test_account_revision(1, 3));

        let mask = account_state_sync_change_mask(
            &state,
            &AccountStateRevisions {
                apps: section_revision,
                ..AccountStateRevisions::default()
            },
            &entities,
            &[app],
            &[],
            &BTreeMap::new(),
            &[],
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        );

        assert!(mask.apps);
    }

    #[tokio::test]
    async fn own_device_sync_includes_apps_resources_people_and_tunnels() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = peeroxide::KeyPair::from_seed([42; 32]).public_key;
        service.state.lock().await.devices.push(DeviceRecord {
            id: hex::encode(peer),
            name: "Phone".into(),
            platform: "android".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        });
        let app = AppRecord {
            id: "ssh.app".into(),
            display_name: "SSH".into(),
            protocols: vec!["ssh".into()],
        };
        let tunnel = TunnelRecord {
            owner_app: app.id.clone(),
            id: "dev-shell".into(),
            display_name: "Dev shell".into(),
            transport: TunnelTransport::Tcp,
            host: "127.0.0.1".into(),
            port: 22,
            allowed: Vec::new(),
        };
        let remote_revision = {
            let state = service.state.lock().await;
            test_account_revision(state.next_mutation_sequence.saturating_add(1), 42)
        };
        service
            .apply_account_state_sync(
                peer,
                &remote_revision,
                AccountStateRevisions::default(),
                AccountEntityRevisions::default(),
                ConnectionPolicy::Mutual,
                vec![app],
                Vec::new(),
                BTreeMap::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                vec![tunnel],
            )
            .await;
        let state = service.state.lock().await;
        assert_eq!(state.connection_policy, ConnectionPolicy::Mutual);
        assert_eq!(state.apps[0].id, "ssh.app");
        assert_eq!(state.tunnels[0].id, "dev-shell");
    }

    #[tokio::test]
    async fn account_state_sync_merges_sections_independently() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = peeroxide::KeyPair::from_seed([43; 32]).public_key;
        let local_app = AppRecord {
            id: "local.app".into(),
            display_name: "Local".into(),
            protocols: vec!["local".into()],
        };
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: hex::encode(peer),
                name: "Phone".into(),
                platform: "android".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state.apps = vec![local_app.clone()];
            state.account_state_revisions.apps = test_account_revision(9, 9);
            state.account_state_fingerprints.apps = state_fingerprint(&state.apps);
        }
        let remote_person = AccountRecord {
            public_key: hex::encode([9_u8; 32]),
            display_name: Some("Remote".into()),
            status: ConnectionStatus::Connected,
            connected_at: Some(1),
        };
        service
            .apply_account_state_sync(
                peer,
                "",
                AccountStateRevisions {
                    apps: test_account_revision(8, 8),
                    people: test_account_revision(10, 10),
                    ..AccountStateRevisions::default()
                },
                AccountEntityRevisions::default(),
                ConnectionPolicy::Open,
                vec![AppRecord {
                    id: "remote.app".into(),
                    display_name: "Remote".into(),
                    protocols: Vec::new(),
                }],
                Vec::new(),
                BTreeMap::new(),
                vec![remote_person.clone()],
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                Vec::new(),
            )
            .await;
        let state = service.state.lock().await;
        assert_eq!(state.apps, vec![local_app]);
        assert_eq!(state.people, vec![remote_person]);
    }

    #[tokio::test]
    async fn account_state_sync_preserves_concurrent_entity_insertions() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = peeroxide::KeyPair::from_seed([44; 32]).public_key;
        let local = AppRecord {
            id: "local.app".into(),
            display_name: "Local".into(),
            protocols: vec!["local".into()],
        };
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: hex::encode(peer),
                name: "Phone".into(),
                platform: "android".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state.apps.push(local.clone());
            state
                .account_entity_revisions
                .apps
                .insert(local.id.clone(), test_account_revision(9, 9));
            refresh_account_entity_fingerprints(&mut state);
        }
        let remote = AppRecord {
            id: "remote.app".into(),
            display_name: "Remote".into(),
            protocols: vec!["remote".into()],
        };
        let remote_revision = test_account_revision(10, 10);
        let mut entities = AccountEntityRevisions::default();
        entities
            .apps
            .insert(remote.id.clone(), remote_revision.clone());
        service
            .apply_account_state_sync(
                peer,
                "",
                AccountStateRevisions {
                    apps: remote_revision.clone(),
                    ..AccountStateRevisions::default()
                },
                entities,
                ConnectionPolicy::Open,
                vec![remote.clone()],
                Vec::new(),
                BTreeMap::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                Vec::new(),
            )
            .await;
        let state = service.state.lock().await;
        assert!(state.apps.contains(&local));
        assert!(state.apps.contains(&remote));
    }

    #[tokio::test]
    async fn account_state_sync_deduplicates_same_connection_request_across_devices() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = peeroxide::KeyPair::from_seed([46; 32]).public_key;
        let local_public_key = service.state.lock().await.local_public_key.clone();
        let account = [7u8, 8u8]
            .into_iter()
            .map(|byte| hex::encode([byte; 32]))
            .find(|candidate| candidate != &local_public_key)
            .unwrap();
        let local_request = ConnectionRequestRecord {
            id: "local-id".into(),
            public_key: account.clone(),
            incoming: true,
            message: Some("old".into()),
            created_at: 1,
        };
        let semantic_id = connection_request_entity_id(&local_request);
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: hex::encode(peer),
                name: "Phone".into(),
                platform: "android".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state.connection_requests.push(local_request);
            state
                .account_entity_revisions
                .connection_requests
                .insert(semantic_id.clone(), test_account_revision(9, 9));
            refresh_account_entity_fingerprints(&mut state);
        }
        let remote_request = ConnectionRequestRecord {
            id: "remote-id".into(),
            public_key: account,
            incoming: true,
            message: Some("new".into()),
            created_at: 2,
        };
        let remote_revision = test_account_revision(10, 10);
        let mut entities = AccountEntityRevisions::default();
        entities
            .connection_requests
            .insert(semantic_id, remote_revision.clone());
        service
            .apply_account_state_sync(
                peer,
                "",
                AccountStateRevisions {
                    connection_requests: remote_revision.clone(),
                    ..AccountStateRevisions::default()
                },
                entities,
                ConnectionPolicy::Open,
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                Vec::new(),
                vec![remote_request.clone()],
                BTreeMap::new(),
                BTreeMap::new(),
                Vec::new(),
            )
            .await;
        let state = service.state.lock().await;
        assert_eq!(state.connection_requests, vec![remote_request]);
    }

    #[tokio::test]
    async fn account_state_entity_tombstone_blocks_stale_resurrection() {
        let temp = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
        let peer = peeroxide::KeyPair::from_seed([45; 32]).public_key;
        let app = AppRecord {
            id: "deleted.app".into(),
            display_name: "Deleted".into(),
            protocols: Vec::new(),
        };
        let delete_revision = test_account_revision(11, 11);
        {
            let mut state = service.state.lock().await;
            state.devices.push(DeviceRecord {
                id: hex::encode(peer),
                name: "Phone".into(),
                platform: "android".into(),
                added_at: 1,
                last_seen_at: 1,
                current: false,
                revoked: false,
            });
            state
                .account_entity_revisions
                .app_tombstones
                .insert(app.id.clone(), delete_revision.clone());
        }
        let stale_revision = test_account_revision(10, 10);
        let mut entities = AccountEntityRevisions::default();
        entities.apps.insert(app.id.clone(), stale_revision.clone());
        service
            .apply_account_state_sync(
                peer,
                "",
                AccountStateRevisions {
                    apps: stale_revision,
                    ..AccountStateRevisions::default()
                },
                entities,
                ConnectionPolicy::Open,
                vec![app.clone()],
                Vec::new(),
                BTreeMap::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                Vec::new(),
            )
            .await;
        let state = service.state.lock().await;
        assert!(!state.apps.contains(&app));
        assert_eq!(
            state
                .account_entity_revisions
                .app_tombstones
                .get(&app.id)
                .map(String::as_str),
            Some(delete_revision.as_str())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn two_real_peers_replicate_kv_and_relay_tcp() {
        let first_temp = tempfile::tempdir().unwrap();
        let second_temp = tempfile::tempdir().unwrap();
        let first_key = peeroxide::KeyPair::from_seed(rand::random());
        let second_key = peeroxide::KeyPair::from_seed(rand::random());
        let first_public = hex::encode(first_key.public_key);
        let second_public = hex::encode(second_key.public_key);
        let first_swarm = crate::net::start(first_key).await.unwrap();
        let second_swarm = crate::net::start(second_key).await.unwrap();
        let first = CenteralService::open(first_temp.path().to_path_buf())
            .unwrap()
            .with_network(first_swarm.clone());
        let second = CenteralService::open(second_temp.path().to_path_buf())
            .unwrap()
            .with_network(second_swarm.clone());
        first
            .set_local_public_key(first_public.clone())
            .await
            .unwrap();
        second
            .set_local_public_key(second_public.clone())
            .await
            .unwrap();
        tokio::spawn(first.clone().run_peer_events());
        tokio::spawn(second.clone().run_peer_events());

        // Have both live swarms seek each other so this integration test does
        // not depend on which public bootstrap node observes an announcement
        // first. Connection policy is still exercised by the service frames.
        second_swarm
            .connect_account(decode_public_key(&first_public).unwrap())
            .await
            .unwrap();

        first
            .handle(
                "sync.app",
                Request::Connect {
                    public_key: second_public.clone(),
                    message: Some("integration test".into()),
                },
            )
            .await;
        let second_peer = decode_public_key(&second_public).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !first_swarm.connected_keys().contains(&second_peer) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        // The network test above verifies the peeroxide Connected event. Calling
        // the service hook here makes this larger test deterministic if that
        // one-shot event raced the service task startup.
        first.handle_peer_connected(second_peer).await;
        let request_id = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                if let Some(request) = second.state.lock().await.connection_requests.first() {
                    break request.id.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            second
                .handle(
                    "sync.app",
                    Request::RespondToConnection {
                        request_id,
                        accept: true,
                    },
                )
                .await,
            Response::Applied
        );

        let group = match first
            .handle(
                "sync.app",
                Request::CreateGroup {
                    name: "Sync".into(),
                },
            )
            .await
        {
            Response::Group(group) => group,
            response => panic!("create group: {response:?}"),
        };
        first
            .handle(
                "sync.app",
                Request::AddGroupMember {
                    group_id: group.id.clone(),
                    public_key: second_public.clone(),
                    role: GroupRole::Member,
                },
            )
            .await;
        first
            .handle(
                "sync.app",
                Request::RegisterResource(resource("calendar", ResourceKind::KeyValue)),
            )
            .await;
        first
            .handle(
                "sync.app",
                Request::ShareResource {
                    group_id: group.id,
                    resource_id: "calendar".into(),
                },
            )
            .await;
        first
            .handle(
                "sync.app",
                Request::KvPut {
                    resource_id: "calendar".into(),
                    key: "event".into(),
                    value: b"lunch".to_vec(),
                },
            )
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if second
                    .handle(
                        "sync.app",
                        Request::KvGet {
                            resource_id: "calendar".into(),
                            key: "event".into(),
                        },
                    )
                    .await
                    == Response::Value(Some(b"lunch".to_vec()))
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = echo.accept().await.unwrap();
            let mut bytes = [0; 4];
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            socket.read_exact(&mut bytes).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
        });
        second
            .handle(
                "sync.app",
                Request::RegisterTunnel(centeral_sdk::protocol::TunnelRegistration {
                    id: "echo".into(),
                    display_name: "Echo".into(),
                    transport: TunnelTransport::Tcp,
                    host: "127.0.0.1".into(),
                    port: echo_port,
                }),
            )
            .await;
        second
            .handle(
                "sync.app",
                Request::SetTunnelAccess {
                    tunnel_id: "echo".into(),
                    target: Target::Account {
                        public_key: first_public,
                    },
                    allowed: true,
                },
            )
            .await;
        let session = match first
            .handle(
                "sync.app",
                Request::OpenTunnel {
                    target: Target::Account {
                        public_key: second_public,
                    },
                    tunnel_id: "echo".into(),
                    transport: TunnelTransport::Tcp,
                },
            )
            .await
        {
            Response::Session(session) => session,
            response => panic!("open tunnel: {response:?}"),
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if first
                    .state
                    .lock()
                    .await
                    .sessions
                    .iter()
                    .any(|item| item.id == session.id && item.status == SessionStatus::Open)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            first
                .handle(
                    "sync.app",
                    Request::SessionWrite {
                        session_id: session.id.clone(),
                        payload: b"ping".to_vec(),
                    },
                )
                .await,
            Response::Applied
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let events = first
                    .state
                    .lock()
                    .await
                    .events
                    .get("sync.app")
                    .cloned()
                    .unwrap_or_default();
                if events.iter().any(|event| {
                    matches!(
                        event.event.as_ref(),
                        Event::SessionData { session_id, payload }
                            if session_id == &session.id && payload == b"ping"
                    )
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn two_real_peers_pair_device_with_explicit_approval() {
        let first_temp = tempfile::tempdir().unwrap();
        let first_seed = [42u8; 32];
        let first_key = peeroxide::KeyPair::from_seed(first_seed);
        let first_peer = first_key.public_key;
        let first_public = hex::encode(first_peer);
        let first_swarm = crate::net::start(first_key).await.unwrap();
        let first = CenteralService::open_with_state_key(
            first_temp.path().to_path_buf(),
            Some(derive_state_key(&first_seed)),
        )
        .unwrap()
        .with_network(first_swarm.clone())
        .with_pairing_seed(Some(first_seed));
        first
            .set_local_public_key(first_public.clone())
            .await
            .unwrap();
        tokio::spawn(first.clone().run_peer_events());

        let Response::DeviceInvite(invite) = first
            .handle(
                "mgmt",
                Request::CreateDeviceInvite {
                    expires_in_ms: 60_000,
                },
            )
            .await
        else {
            panic!("failed to create device invite");
        };

        let second_seed: [u8; 32] = rand::random();
        let second_key = peeroxide::KeyPair::from_seed(second_seed);
        let second_public = hex::encode(second_key.public_key);
        let second_swarm = crate::net::start(second_key).await.unwrap();

        second_swarm
            .connect_pairing_code(&invite.code)
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if second_swarm.connected_keys().contains(&first_peer) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let req_frame = serde_json::to_vec(&PeerFrame::DevicePairRequest {
            code: invite.code,
            device_name: "Test Secondary".into(),
            platform: "linux".into(),
        })
        .unwrap();
        second_swarm.send(first_peer, req_frame).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let requests = first.state.lock().await.device_pairing_requests.clone();
                if requests.iter().any(|r| r.id == second_public) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        let res = first
            .handle(
                "mgmt",
                Request::RespondToDevicePairing {
                    request_id: second_public.clone(),
                    accept: true,
                },
            )
            .await;
        assert_eq!(res, Response::Applied);

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(crate::net::NetworkEvent::Frame { peer, bytes, .. }) =
                    second_swarm.receive().await
                    && peer == first_peer
                    && let Ok(PeerFrame::DevicePairApproved { seed, devices }) =
                        serde_json::from_slice(&bytes)
                {
                    assert_eq!(seed, first_seed.to_vec());
                    assert!(devices.iter().any(|d| d.id == second_public));
                    break;
                }
            }
        })
        .await
        .unwrap();
    }
}
#[test]
fn peer_account_binding_is_immutable_and_bounded() {
    let account = "11".repeat(32);
    let other = "22".repeat(32);
    let mut mappings = HashMap::new();
    let peer = [1_u8; 32];

    assert!(bind_peer_account(
        &mut mappings,
        peer,
        &account,
        false,
        false
    ));
    assert!(bind_peer_account(
        &mut mappings,
        peer,
        &account,
        false,
        false
    ));
    assert!(!bind_peer_account(
        &mut mappings,
        peer,
        &other,
        false,
        false
    ));
    assert_eq!(mappings.get(&peer), Some(&account));

    for index in 2..=MAX_REMOTE_ACCOUNT_TRANSPORTS {
        let mut transport = [0_u8; 32];
        transport[..8].copy_from_slice(&(index as u64).to_be_bytes());
        assert!(bind_peer_account(
            &mut mappings,
            transport,
            &account,
            false,
            false,
        ));
    }
    assert!(!bind_peer_account(
        &mut mappings,
        [0xff; 32],
        &account,
        false,
        false,
    ));
}

#[test]
fn unknown_same_account_transport_requires_enrollment() {
    let account = "33".repeat(32);
    let peer = [3_u8; 32];
    let mut mappings = HashMap::new();
    assert!(!bind_peer_account(
        &mut mappings,
        peer,
        &account,
        true,
        false
    ));
    assert!(mappings.is_empty());
    assert!(bind_peer_account(&mut mappings, peer, &account, true, true));
}

#[test]
fn account_device_proofs_bind_the_transport_key_to_the_account() {
    let account_seed = [41; 32];
    let account = SigningKey::from_bytes(&account_seed);
    assert_eq!(
        peeroxide::KeyPair::from_seed(account_seed).public_key,
        account.verifying_key().to_bytes()
    );
    let device = [23; 32];
    let account_id = hex::encode(account.verifying_key().to_bytes());
    let device_id = hex::encode(device);
    let signature = account.sign(&account_hello_bytes(
        &account_id,
        &device_id,
        "Workstation",
        "linux",
    ));
    assert!(verify_account_hello(
        device,
        &account_id,
        &device_id,
        "Workstation",
        "linux",
        &hex::encode(signature.to_bytes())
    ));
    assert!(!verify_account_hello(
        [24; 32],
        &account_id,
        &device_id,
        "Workstation",
        "linux",
        &hex::encode(signature.to_bytes())
    ));

    let oversized_name = "x".repeat(MAX_DEVICE_NAME_BYTES + 1);
    let oversized_signature = account.sign(&account_hello_bytes(
        &account_id,
        &device_id,
        &oversized_name,
        "linux",
    ));
    assert!(!verify_account_hello(
        device,
        &account_id,
        &device_id,
        &oversized_name,
        "linux",
        &hex::encode(oversized_signature.to_bytes())
    ));
}

#[tokio::test]
async fn signed_unknown_same_account_transport_is_not_auto_enrolled() {
    let temp = tempfile::tempdir().unwrap();
    let account_seed = [51; 32];
    let account = SigningKey::from_bytes(&account_seed);
    let account_id = hex::encode(account.verifying_key().to_bytes());
    let service = CenteralService::open_with_state_key(
        temp.path().to_path_buf(),
        Some(derive_state_key(&account_seed)),
    )
    .unwrap()
    .with_pairing_seed(Some(account_seed));
    service
        .set_local_public_key(account_id.clone())
        .await
        .unwrap();

    let device = peeroxide::KeyPair::from_seed([52; 32]);
    let device_id = hex::encode(device.public_key);
    let device_name = "Unenrolled laptop";
    let platform = "linux";
    let signature = account.sign(&account_hello_bytes(
        &account_id,
        &device_id,
        device_name,
        platform,
    ));

    service
        .handle_peer_frame(
            device.public_key,
            PeerFrame::AccountHello {
                account_public_key: account_id.clone(),
                device_id: device_id.clone(),
                device_name: device_name.into(),
                platform: platform.into(),
                signature: hex::encode(signature.to_bytes()),
            },
        )
        .await;

    let state = service.state.lock().await;
    assert!(!state.devices.iter().any(|entry| entry.id == device_id));
    drop(state);
    assert_eq!(
        service.peer_account_id(device.public_key),
        hex::encode(device.public_key)
    );
}
