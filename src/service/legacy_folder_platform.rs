//! INACTIVE typed legacy host bridge candidate. Not registered in service.rs,
//! JNI, IPC, a public SDK, or a platform permission. Actual platform review,
//! retained root reservation and I/O/output join proofs must be wired first.
//! This module does not construct authority from JSON, an app registration,
//! generic live-folder grants or account auto-enrollment.
use super::legacy_folder_policy::{
    EffectRequest, HostObservation, HostReview, ItemBinding, Operation, OwnerStamp, RootBinding,
    RouteObservation, admit_host,
};
use super::legacy_folder_reservations::{self, DebtPhase, NamespaceFence, RootDebt, SessionDebt};
use super::*;
use centeral_sdk::{live_folder::valid_id, protocol::SessionPeerRecord};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Mutex as SyncMutex,
};

const APP: &str = "dev.itsmesamey.mysync";
const PROTOCOL: &str = "mysync.files.v1";
const REQUEST_LIMIT: usize = 4096; // only four small read-only legacy commands
const REPLY_LIMIT: usize = 600_000; // existing legacy frame limit
const RANGE_LIMIT: u32 = 262_144; // existing legacy read block maximum
const QUEUE_LIMIT: usize = 4; // bounded concurrent request buffering, not session lifetime
const VERSION_LIMIT: usize = 128; // close original session on exhausted version retention
const SESSION_LIMIT: usize = legacy_folder_reservations::SESSION_LIMIT; // owner resource policy; no product file-size limit
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Roots,
    List {
        id: String,
    },
    Stat {
        id: String,
    },
    Read {
        id: String,
        offset: u64,
        length: u32,
    },
}
impl Command {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let value: Self =
            serde_json::from_slice(bytes).map_err(|_| "unsupported legacy request")?;
        if let Some(id) = value.handle()
            && !valid_id(id)
        {
            return Err("invalid opaque legacy item");
        }
        if let Self::Read { offset, length, .. } = value {
            if !(1..=RANGE_LIMIT).contains(&length)
                || offset
                    .checked_add(u64::from(length))
                    .is_none_or(|end| end > i64::MAX as u64)
            {
                return Err("invalid legacy range");
            }
        }
        Ok(value)
    }
    fn handle(&self) -> Option<&str> {
        match self {
            Self::Roots => None,
            Self::List { id } | Self::Stat { id } | Self::Read { id, .. } => Some(id),
        }
    }
    fn operation(&self) -> Operation {
        match self {
            Self::Roots => Operation::Discover,
            Self::List { .. } => Operation::List,
            Self::Stat { .. } => Operation::Stat,
            Self::Read { .. } => Operation::Read,
        }
    }
}
fn caps() -> BTreeSet<Operation> {
    BTreeSet::from([
        Operation::Discover,
        Operation::List,
        Operation::Stat,
        Operation::Read,
    ])
}
#[derive(Clone, PartialEq, Eq)]
struct Frame {
    command: Command,
    digest: String,
}
#[derive(Default)]
struct Framing {
    bytes: Vec<u8>,
    ready: VecDeque<Frame>,
}
impl Framing {
    // Incrementally consume fragments and multiple coalesced commands.
    // At most four complete bounded requests plus one incomplete frame;
    // malformed input or overload poisons that original session.
    fn push(&mut self, mut input: &[u8]) -> Result<()> {
        while !input.is_empty() {
            if self.bytes.len() < 4 {
                let n = (4 - self.bytes.len()).min(input.len());
                self.bytes.extend_from_slice(&input[..n]);
                input = &input[n..];
                if self.bytes.len() < 4 {
                    return Ok(());
                }
            }
            let length =
                u32::from_be_bytes(*self.bytes.first_chunk::<4>().ok_or("legacy header")?) as usize;
            if !(1..=REQUEST_LIMIT).contains(&length) {
                return Err("legacy request exceeds read-only limit");
            }
            let n = (4 + length - self.bytes.len()).min(input.len());
            self.bytes.extend_from_slice(&input[..n]);
            input = &input[n..];
            if self.bytes.len() != 4 + length {
                return Ok(());
            }
            if self.ready.len() >= QUEUE_LIMIT {
                return Err("legacy request queue is full");
            }
            let payload = &self.bytes[4..];
            self.ready.push_back(Frame {
                command: Command::parse(payload)?,
                digest: hex::encode(Sha256::digest(payload)),
            });
            self.bytes.clear();
        }
        Ok(())
    }
}

/// A single explicit Android platform-root approval. Private fields, no
/// Clone/serde, and intentionally NO constructor in this inactive slice.
/// Future trusted review consumes the exact original prepared review, actual
/// SAF reservation, owner generation and applied durable policy; generic
/// Binder/SDK or packet fields can never manufacture this token.
pub(super) struct ApprovedPlatformRoot {
    review: HostReview,
    pairing_epoch: String,
    platform: PlatformObservation,
}
/// Original platform owner observations have private fields and no
/// constructor pending actual JNI/SAF review. Not serializable authority.
/// A real platform lease must re-observe before metadata/effect and after
/// external join; stop admission via registry lock on lifecycle change.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct PlatformObservation {
    root: RootBinding,
    owner_nonce: String,
    account_generation: u64,
    provider_generation: String,
    applied_export_revision: u64,
    backend_allowed: BTreeSet<Operation>,
}
struct Owner {
    approval: ApprovedPlatformRoot,
    retired: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct SessionStamp {
    id: String,
    created_at: u64,
    peer: [u8; 32],
    generation: u64,
    owner_epoch: String,
}
#[derive(Clone, PartialEq, Eq)]
struct WorkStamp {
    session: SessionStamp,
    sequence: u64,
    frame: Frame,
}
enum Phase {
    Prepared,
    IoActive,
    OutputActive,
}
struct Active {
    stamp: WorkStamp,
    phase: Phase,
}
struct Session {
    original: SessionStamp,
    framing: Framing,
    next: u64,
    active: Option<Active>,
    retired: bool,
    // Committed native reservation never delivered to the platform. Not
    // an issued offer; retain original debt until exact cleanup.
    unpublished: bool,
    versions: BTreeMap<String, Version>,
}
#[derive(Default)]
struct Inner {
    // Suppression stays after explicit activation/revocation, even when no
    // root remains. No generic event fallback from a retired typed owner.
    configured: bool,
    // Provider stop is permanent on this original registry. User root
    // withdrawal may later permit a fresh review after exact closure;
    // Provider retirement never permits another installation.
    provider_stopping: bool,
    owner: Option<Owner>,
    sessions: BTreeMap<String, Session>,
    offers: VecDeque<SessionTicket>,
}
#[derive(Default)]
pub(super) struct LegacyHostFacade {
    inner: SyncMutex<Inner>,
    wake: tokio::sync::Notify,
    #[cfg(test)]
    fail_post_commit_barrier: std::sync::atomic::AtomicBool,
}

fn stamp(service: &CenteralService, native: &ServiceState, epoch: &str) -> Option<OwnerStamp> {
    let registration = service
        .app_registration_binding(native, APP)
        .ok()
        .flatten()?;
    let generation = native
        .session_write_generation
        .as_ref()?
        .current_for(&service.provider_write_generation)?;
    Some(OwnerStamp {
        account: native.local_public_key.clone(),
        local_device: native.current_device_id.clone(),
        registration,
        session_generation: generation.into(),
        owner_epoch: epoch.into(),
    })
}
fn cap_bits(ops: &BTreeSet<Operation>) -> u8 {
    ops.iter().fold(0, |bits, op| {
        bits | match op {
            Operation::Discover => 1,
            Operation::List => 2,
            Operation::Stat => 4,
            Operation::Read => 8,
            _ => 0,
        }
    })
}
fn root_debt(owner: &Owner) -> RootDebt {
    let a = &owner.approval;
    let r = &a.review;
    RootDebt {
        account: r.owner.account.clone(),
        local_device: r.owner.local_device.clone(),
        peer_device: r.peer_device.clone(),
        registration: r.owner.registration.clone(),
        native_generation: r.owner.session_generation.clone(),
        owner_epoch: r.owner.owner_epoch.clone(),
        pairing_epoch: a.pairing_epoch.clone(),
        root_handle: r.root.opaque_root.clone(),
        root_identity: r.root.root_identity.clone(),
        root_revision: r.root.root_revision,
        review_revision: r.revision,
        platform_owner_nonce: a.platform.owner_nonce.clone(),
        platform_account_generation: a.platform.account_generation,
        platform_provider_generation: a.platform.provider_generation.clone(),
        reviewed_caps: cap_bits(&r.allowed),
        backend_caps: cap_bits(&a.platform.backend_allowed),
        phase: DebtPhase::Live,
    }
}
fn session_debt(owner: &Owner, original: &SessionStamp) -> SessionDebt {
    SessionDebt {
        id: original.id.clone(),
        created_at: original.created_at,
        owner_epoch: original.owner_epoch.clone(),
        review_revision: owner.approval.review.revision,
        peer_device: hex::encode(original.peer),
        peer_generation: original.generation,
        phase: DebtPhase::Live,
    }
}
fn durable_owner_matches(native: &ServiceState, owner: &Owner) -> bool {
    let a = &owner.approval;
    let r = &a.review;
    native.legacy_host_root.as_ref().is_some_and(|debt| {
        debt.phase == DebtPhase::Live
            && debt.account == r.owner.account
            && debt.local_device == r.owner.local_device
            && debt.peer_device == r.peer_device
            && debt.registration == r.owner.registration
            && debt.native_generation == r.owner.session_generation
            && debt.owner_epoch == r.owner.owner_epoch
            && debt.pairing_epoch == a.pairing_epoch
            && debt.root_handle == r.root.opaque_root
            && debt.root_identity == r.root.root_identity
            && debt.root_revision == r.root.root_revision
            && debt.review_revision == r.revision
            && debt.platform_owner_nonce == a.platform.owner_nonce
            && debt.platform_account_generation == a.platform.account_generation
            && debt.platform_provider_generation == a.platform.provider_generation
            && debt.reviewed_caps == cap_bits(&r.allowed)
            && debt.backend_caps == cap_bits(&a.platform.backend_allowed)
    })
}
fn durable_session_matches(native: &ServiceState, owner: &Owner, original: &SessionStamp) -> bool {
    native
        .legacy_host_sessions
        .get(&original.id)
        .is_some_and(|m| {
            m.phase == DebtPhase::Live
                && m.id == original.id
                && m.created_at == original.created_at
                && m.owner_epoch == original.owner_epoch
                && m.review_revision == owner.approval.review.revision
                && m.peer_device == owner.approval.review.peer_device
                && m.peer_generation == original.generation
        })
}
fn owner_binding_current(service: &CenteralService, native: &ServiceState, owner: &Owner) -> bool {
    let approval = &owner.approval;
    !owner.retired
        && !approval.review.revoked
        && approval.platform.account_generation > 0
        && (approval.platform.owner_nonce.len() == 32 || approval.platform.owner_nonce.len() == 64)
        && approval
            .platform
            .owner_nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && digest_hex(&approval.platform.provider_generation)
        && approval.platform.root == approval.review.root
        && approval.platform.applied_export_revision == approval.review.revision
        && approval
            .review
            .allowed
            .is_subset(&approval.platform.backend_allowed)
        && valid_pairing_generation(&approval.pairing_epoch)
        && approval.pairing_epoch == native.pairing_owner_generation
        && stamp(service, native, &approval.review.owner.owner_epoch).as_ref()
            == Some(&approval.review.owner)
}
fn owner_current(service: &CenteralService, native: &ServiceState, owner: &Owner) -> bool {
    owner_binding_current(service, native, owner)
        && durable_owner_matches(&native, owner)
        && native.legacy_host_namespaces.contains(
            &owner.approval.review.owner.account,
            &owner.approval.review.owner.local_device,
        )
}
fn route(
    service: &CenteralService,
    native: &ServiceState,
    owner: &Owner,
    original: &SessionStamp,
) -> Option<RouteObservation> {
    if !owner_current(service, native, owner)
        || !durable_session_matches(&native, owner, original)
        || original.owner_epoch != owner.approval.review.owner.owner_epoch
        || owner.approval.review.peer_device != hex::encode(original.peer)
    {
        return None;
    }
    let session = native.sessions.iter().find(|s| s.id == original.id)?;
    if session.created_at != original.created_at
        || session.owner_app != APP
        || session.protocol != PROTOCOL
        || session.transport != SessionTransport::ReliableStream
        || session.status != SessionStatus::Open
        || !matches!(&session.target, Target::Device{device_id} if device_id==&native.current_device_id)
    {
        return None;
    }
    let context = service.current_session_write_context(native, APP, &session.id)?;
    let [stored] = native.session_routes.get(&original.id)?.as_slice() else {
        return None;
    };
    let transport = service.own_device_route(native, original.peer)?;
    let peer_device = hex::encode(original.peer);
    if transport.generation != original.generation
        || context.peer_transport_generation != original.generation
        || transport.account != context.expected_account
        || stored.account_public_key != owner.approval.review.owner.account
        || stored.device_id.as_deref() != Some(peer_device.as_str())
        || stored.initiated_by_local
        || stored.status != SessionStatus::Open
    {
        return None;
    }
    Some(RouteObservation {
        owner: stamp(service, native, &original.owner_epoch)?,
        owner_active: true,
        peer_linked_nonrevoked: true,
        session: session.clone(),
        peer: SessionPeerRecord {
            session_id: original.id.clone(),
            account_public_key: stored.account_public_key.clone(),
            device_id: peer_device,
            initiated_by_local: false,
        },
        context,
    })
}
fn observed(
    service: &CenteralService,
    native: &ServiceState,
    owner: &Owner,
    original: &SessionStamp,
) -> Option<HostObservation> {
    Some(HostObservation {
        route: route(service, native, owner, original)?,
        retained_root: owner.approval.review.root.clone(),
        applied_export_revision: owner.approval.platform.applied_export_revision,
        backend_allowed: owner.approval.platform.backend_allowed.clone(),
    })
}

pub(super) enum RequestDisposition {
    Pass,
    Consumed,
    CloseOriginal,
}
/// Exact original persisted inbound session claim, not a raw caller ID.
/// Only native ingress returns an Offer; platform retains it until cleanup.
pub(super) struct SessionTicket {
    original: SessionStamp,
}
pub(super) struct PreparedWork {
    original: WorkStamp,
    expected_version: Option<Version>,
}
impl PreparedWork {
    pub(super) fn command(&self) -> &Command {
        &self.original.frame.command
    }
    pub(super) fn version(&self) -> Option<&Version> {
        self.expected_version.as_ref()
    }
}
pub(super) struct AdmittedIo {
    original: WorkStamp,
    observation: HostObservation,
    request: EffectRequest,
    expected_version: Option<Version>,
}
/// Only the retained platform operation owner may create this after its
/// actual worker AND cancellation/descriptor close join. No creator is
/// exposed pending Android JNI proof; a JSON reply cannot be this receipt.
/// Original session closure receipts are nonclone and private, created only
/// once native session cleanup AND the actual platform resolver/IO/output
/// owners have joined. No constructor until the real JNI owner is wired.
pub(super) struct JoinedSession {
    original: SessionStamp,
    platform: PlatformObservation,
    active_work_joined: Option<WorkStamp>,
}
/// Root closure must additionally prove retained platform root reservation
/// and worker/descriptor owners joined. Native unpublish alone is not proof.
pub(super) struct JoinedRoot {
    original_owner: OwnerStamp,
    platform: PlatformObservation,
}
pub(super) struct JoinedIo {
    original: AdmittedIo,
    /// Re-observed original platform owner/root/caps after actual IO close
    /// join and before native output. A stale observation withholds reply.
    platform_after_join: PlatformObservation,
    outcome: Option<ReadOnlyOutput>, // None: original joined without output
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Version {
    item_identity: String,
    size: u64,
    sha256: String,
}
pub(super) struct Entry {
    binding: ItemBinding,
    name: String,
    mime: String,
    size: Option<u64>,
    modified: Option<u64>,
}
enum ReadOnlyOutput {
    RootsOrList(Vec<Entry>),
    Stat(Entry),
    Read {
        offset: u64,
        data: Vec<u8>,
        version: Version,
        chunk_sha256: String,
        eof: bool,
    },
}
fn valid_name(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.len() <= 255
        && !s.contains(['/', '\\'])
        && !s.chars().any(char::is_control)
}
fn valid_mime(s: &str) -> bool {
    s.len() <= 255
        && s.split_once('/')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('/'))
        && s.bytes().all(|b| b.is_ascii_graphic())
}
fn digest_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
impl Entry {
    fn wire(self, root: &RootBinding) -> Result<serde_json::Value> {
        if self.binding.root != *root
            || self.size.is_some_and(|size| size > i64::MAX as u64)
            || self.modified.is_some_and(|time| time > i64::MAX as u64)
            || !valid_id(&self.binding.handle)
            || !digest_hex(&self.binding.identity)
            || !self.binding.allowed.is_subset(&caps())
            || !valid_name(&self.name)
            || !valid_mime(&self.mime)
            || self.binding.directory != (self.mime == "vnd.android.document/directory")
            || (self.binding.handle == root.opaque_root)
                != (self.binding.identity == root.root_identity)
            || (self.binding.handle == root.opaque_root && !self.binding.directory)
        {
            return Err("invalid platform legacy item");
        }
        let mut row = serde_json::json!({
            "id": self.binding.handle, "name":self.name, "mime":self.mime,
            "writable":false, "delete":false, "rename":false, "move":false, "trash":false
        });
        if let Some(size) = self.size {
            row["size"] = size.into();
        }
        if let Some(modified) = self.modified {
            row["modified"] = modified.into();
        }
        Ok(row)
    }
}

impl LegacyHostFacade {
    fn commit_reservation(
        &self,
        service: &CenteralService,
        native: &ServiceState,
    ) -> legacy_folder_reservations::Publication {
        legacy_folder_reservations::commit_reservation(service, native, |path| {
            #[cfg(test)]
            if self
                .fail_post_commit_barrier
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err("owned test injected post-commit directory barrier failure".into());
            }
            sync_service_state_directory(path)
        })
    }
    pub(super) fn install(
        &self,
        service: &CenteralService,
        native: &mut ServiceState,
        approval: ApprovedPlatformRoot,
    ) -> Result<()> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        if service.state_key.is_none()
            || state.provider_stopping
            || state.owner.is_some()
            || !state.sessions.is_empty()
            || native.legacy_host_root.is_some()
            || !native.legacy_host_sessions.is_empty()
            || native.sessions.iter().any(|session| {
                session.owner_app == APP
                    && session.protocol == PROTOCOL
                    && matches!(
                        session.status,
                        SessionStatus::Requested | SessionStatus::Open
                    )
                    && matches!(&session.target,Target::Device{device_id} if device_id==&native.current_device_id)
                    && native.session_routes.get(&session.id).is_some_and(|routes|routes.iter().any(|r|
                        !r.initiated_by_local&&r.account_public_key==native.local_public_key))
            })
            || approval.review.revoked
            || approval.review.revision == 0
            || approval.review.allowed.is_empty()
            || !approval.review.allowed.is_subset(&caps())
            || !approval.platform.backend_allowed.is_subset(&caps())
            || approval.review.root.host_device != native.current_device_id
            || approval.review.root.root_revision == 0
            || !valid_id(&approval.review.root.opaque_root)
            || !digest_hex(&approval.review.root.root_identity)
        {
            return Err("original legacy review not available");
        }
        let peer =
            decode_public_key(&approval.review.peer_device).map_err(|_| "legacy peer identity")?;
        let mut candidate = Owner {
            approval,
            retired: false,
        };
        if !owner_binding_current(service, native, &candidate)
            || service.own_device_route(native, peer).is_none()
        {
            return Err("legacy reviewed owner changed");
        }
        let debt = root_debt(&candidate);
        let previous_namespaces = native.legacy_host_namespaces.clone();
        native
            .legacy_host_namespaces
            .insert(NamespaceFence {
                account: debt.account.clone(),
                local_device: debt.local_device.clone(),
            })
            .map_err(|_| "legacy namespace registration refused")?;
        native.legacy_host_root = Some(debt);
        use legacy_folder_reservations::Publication;
        match self.commit_reservation(service, native) {
            Publication::Uncommitted => {
                native.legacy_host_root = None;
                native.legacy_host_namespaces = previous_namespaces;
                return Err("legacy root debt persistence failed");
            }
            Publication::CommittedUnconfirmed => {
                // Native rename committed; retain exact original platform
                // ownership and debt. No typed root admission or rollback.
                candidate.retired = true;
                state.configured = true;
                state.owner = Some(candidate);
                self.wake.notify_waiters();
                return Err("legacy root debt committed but durability unconfirmed");
            }
            Publication::Durable => {}
        }
        state.configured = true;
        state.owner = Some(candidate);
        Ok(())
    }

    /// Exact native state transition, no SessionChanged generic event.
    /// This may close an already-retired original even if peer disappeared,
    /// but never open it after retirement/replacement.
    fn transition_locked(
        &self,
        service: &CenteralService,
        native: &mut ServiceState,
        ticket: &SessionTicket,
        status: SessionStatus,
        peer_close: bool,
    ) -> Result<()> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let owner = state.owner.as_ref().ok_or("legacy owner absent")?;
        let entry = state
            .sessions
            .get(&ticket.original.id)
            .ok_or("legacy session absent")?;
        if entry.original != ticket.original
            || !durable_owner_matches(&native, owner)
            || !durable_session_matches(&native, owner, &ticket.original)
        {
            return Err("legacy session changed");
        }
        let id = &ticket.original.id;
        let index = native
            .sessions
            .iter()
            .position(|s| {
                s.id == *id
                    && s.owner_app == APP
                    && s.protocol == PROTOCOL
                    && s.created_at == ticket.original.created_at
            })
            .ok_or("legacy native session missing")?;
        let current = native.sessions[index].status;
        let [stored] = native
            .session_routes
            .get(id)
            .map(Vec::as_slice)
            .ok_or("legacy native route absent")?
        else {
            return Err("legacy native route ambiguous");
        };
        if stored.initiated_by_local
            || stored.device_id.as_deref() != Some(owner.approval.review.peer_device.as_str())
            || stored.account_public_key != owner.approval.review.owner.account
            || stored.status != current
            || !CenteralService::valid_session_transition(current, status)
        {
            return Err("legacy native transition changed");
        }
        if status == SessionStatus::Open {
            if peer_close
                || entry.retired
                || current != SessionStatus::Requested
                || !owner_current(service, native, owner)
                || service
                    .own_device_route(native, ticket.original.peer)
                    .is_none_or(|r| r.generation != ticket.original.generation)
            {
                return Err("legacy open authority retired");
            }
        } else if !matches!(status, SessionStatus::Closed | SessionStatus::Rejected) {
            return Err("legacy invalid status");
        }
        if current != status {
            native.sessions[index].status = status;
            native.session_routes.get_mut(id).unwrap()[0].status = status;
            if service.persist(native).is_err() {
                native.sessions[index].status = current;
                native.session_routes.get_mut(id).unwrap()[0].status = current;
                return Err("legacy native state persistence failed");
            }
        }
        if status != SessionStatus::Open {
            let entry = state.sessions.get_mut(id).unwrap();
            entry.retired = true;
            entry.framing = Framing::default();
            self.wake.notify_one();
        }
        Ok(())
    }

    /// Malformed/overflow payload closes only the exact original sender's
    /// typed session. A forged or replaced transport cannot close a peer's
    /// unrelated reviewed active route.
    pub(super) async fn close_bad_frame(
        &self,
        service: &CenteralService,
        peer: [u8; 32],
        id: &str,
    ) {
        let ticket = {
            let Ok(state) = self.inner.lock() else { return };
            let Some(entry) = state.sessions.get(id) else {
                return;
            };
            if !entry.retired
                || peer != entry.original.peer
                || service.peer_event_generation != Some((peer, entry.original.generation))
            {
                return;
            }
            SessionTicket {
                original: entry.original.clone(),
            }
        };
        {
            let mut native = service.state.lock().await;
            if self
                .transition_locked(service, &mut native, &ticket, SessionStatus::Closed, false)
                .is_err()
            {
                return;
            }
        }
        let _ = self
            .send_state(service, &ticket, SessionStatus::Closed)
            .await;
    }

    /// Actual remote close/reject event, checked against original persisted
    /// typed session and consumed event generation. Never lets remote open
    /// this host-owned session, nor routes typed state into generic events.
    pub(super) fn peer_state(
        &self,
        service: &CenteralService,
        native: &mut ServiceState,
        app: &str,
        id: &str,
        peer: [u8; 32],
        status: SessionStatus,
    ) -> bool {
        if !self.blocks_generic(native, app, id) {
            return false;
        }
        let ticket = {
            let Ok(state) = self.inner.lock() else {
                return true;
            };
            let Some(entry) = state.sessions.get(id) else {
                return true;
            };
            if peer != entry.original.peer
                || service.peer_event_generation != Some((peer, entry.original.generation))
                || !matches!(status, SessionStatus::Closed | SessionStatus::Rejected)
            {
                return true;
            }
            SessionTicket {
                original: entry.original.clone(),
            }
        };
        let _ = self.transition_locked(service, native, &ticket, status, true);
        true
    }

    async fn send_state(
        &self,
        service: &CenteralService,
        ticket: &SessionTicket,
        status: SessionStatus,
    ) -> Result<()> {
        let frame = PeerFrame::SessionState {
            app_id: APP.into(),
            session_id: ticket.original.id.clone(),
            status,
        };
        let (bytes, _serialized) = service
            .serialize_peer_value(&frame, "legacy state frame too large")
            .await
            .map_err(|_| "legacy state framing")?;
        let reservation = service
            .network
            .as_ref()
            .ok_or("legacy network absent")?
            .reserve_shared(
                ticket.original.peer,
                Some(ticket.original.generation),
                bytes,
            )
            .await
            .map_err(|_| "legacy state queue changed")?;
        let pending = {
            let native = service.state.lock().await;
            let state = self.inner.lock().map_err(|_| "legacy owner lock")?;
            let owner = state.owner.as_ref().ok_or("legacy owner absent")?;
            let entry = state
                .sessions
                .get(&ticket.original.id)
                .ok_or("legacy session absent")?;
            if entry.original != ticket.original
                || !durable_owner_matches(&native, owner)
                || !durable_session_matches(&native, owner, &ticket.original)
                || !native.sessions.iter().any(|s| {
                    s.id == ticket.original.id
                        && s.created_at == ticket.original.created_at
                        && s.owner_app == APP
                        && s.protocol == PROTOCOL
                        && s.status == status
                        && matches!(&s.target,Target::Device{device_id} if device_id==&native.current_device_id)
                })
                || !matches!(native.session_routes.get(&ticket.original.id).map(Vec::as_slice),
                    Some([stored]) if !stored.initiated_by_local && stored.status==status
                    && stored.account_public_key==owner.approval.review.owner.account
                    && stored.device_id.as_deref()==Some(owner.approval.review.peer_device.as_str()))
                || service
                    .own_device_route(&native, ticket.original.peer)
                    .is_none_or(|r| r.generation != ticket.original.generation)
                || (status == SessionStatus::Open
                    && (entry.retired || !owner_current(service, &native, owner)))
            {
                return Err("legacy state owner retired");
            }
            reservation
                .commit()
                .map_err(|_| "legacy state queue changed")?
        };
        pending
            .wait()
            .await
            .map_err(|_| "legacy state send uncertain")
    }

    /// Same registry used by actual service request/data/state ingress and
    /// generic operation/replay guards. Once activated, root retirement does
    /// not reopen the generic fallback.
    pub(super) fn configured_for(&self, app: &str, protocol: &str) -> bool {
        app == APP && protocol == PROTOCOL && self.inner.lock().map_or(true, |s| s.configured)
    }
    pub(super) fn blocks_generic(&self, native: &ServiceState, app: &str, id: &str) -> bool {
        legacy_folder_reservations::blocks(native, app, id)
    }

    /// Owned typed SessionRequest persistence. Service calls only after its
    /// actual app/protocol/incoming target verification, with ServiceState
    /// held. The original review guard spans native row/route persistence
    /// and typed offer registration. No generic SessionRequested is created.
    /// Rejected or malformed input has no persisted session or I/O owner.
    pub(super) fn persist_offer(
        &self,
        service: &CenteralService,
        native: &mut ServiceState,
        peer: [u8; 32],
        admitted_account: &str,
        session: &SessionRecord,
    ) -> RequestDisposition {
        if session.owner_app != APP || session.protocol != PROTOCOL {
            return RequestDisposition::Pass;
        }
        let Ok(mut state) = self.inner.lock() else {
            return RequestDisposition::CloseOriginal;
        };
        if !state.configured {
            return RequestDisposition::Pass;
        }
        let Some(owner) = state.owner.as_ref() else {
            return RequestDisposition::CloseOriginal;
        };
        let Some(transport) = service.own_device_route(native, peer) else {
            return RequestDisposition::CloseOriginal;
        };
        if !owner_current(service, native, owner)
            || owner.approval.review.peer_device != hex::encode(peer)
            || transport.account != admitted_account
            || transport.account != owner.approval.review.owner.account
            || session.status != SessionStatus::Requested
            || session.transport != SessionTransport::ReliableStream
            || !matches!(&session.target,Target::Device{device_id} if device_id==&native.current_device_id)
            || service.peer_event_generation != Some((peer, transport.generation))
        {
            return RequestDisposition::CloseOriginal;
        }
        let original = SessionStamp {
            id: session.id.clone(),
            created_at: session.created_at,
            peer,
            generation: transport.generation,
            owner_epoch: owner.approval.review.owner.owner_epoch.clone(),
        };
        if let Some(entry) = state.sessions.get(&session.id) {
            // Exact same still-requested session replay is not a new review,
            // offer or effect. Reject reused IDs or a replacement generation.
            return if !entry.retired
                && entry.original == original
                && native
                    .sessions
                    .iter()
                    .any(|s| CenteralService::same_live_session_request(s, session))
            {
                RequestDisposition::Consumed
            } else {
                RequestDisposition::CloseOriginal
            };
        }
        if state.sessions.len() >= SESSION_LIMIT
            || native.sessions.iter().any(|s| s.id == session.id)
            || native.session_routes.contains_key(&session.id)
            || native.legacy_host_sessions.contains(&session.id)
            || !legacy_folder_reservations::blocks_request(native, APP, session, admitted_account)
        {
            return RequestDisposition::CloseOriginal;
        }
        let route = SessionRoute {
            controlled: None,
            account_public_key: admitted_account.into(),
            device_id: Some(hex::encode(peer)),
            initiated_by_local: false,
            status: SessionStatus::Requested,
        };
        if !CenteralService::session_route_capacity_available(native, &session.id, &route) {
            return RequestDisposition::CloseOriginal;
        }
        let Some(capacity) = CenteralService::ensure_session_capacity(native) else {
            return RequestDisposition::CloseOriginal;
        };
        let marker = session_debt(owner, &original);
        if native.legacy_host_sessions.insert(marker).is_err() {
            restore_session_capacity(native, capacity);
            return RequestDisposition::CloseOriginal;
        }
        native.sessions.push(session.clone());
        native
            .session_routes
            .insert(session.id.clone(), vec![route]);
        use legacy_folder_reservations::Publication;
        let publication = self.commit_reservation(service, native);
        if publication == Publication::Uncommitted {
            native.sessions.retain(|s| s.id != session.id);
            native.session_routes.remove(&session.id);
            native.legacy_host_sessions.remove(&session.id);
            restore_session_capacity(native, capacity);
            return RequestDisposition::CloseOriginal;
        }
        let unpublished = publication == Publication::CommittedUnconfirmed;
        state.sessions.insert(
            session.id.clone(),
            Session {
                original: original.clone(),
                framing: Framing::default(),
                next: 0,
                active: None,
                retired: unpublished,
                unpublished,
                versions: BTreeMap::new(),
            },
        );
        if unpublished {
            // No offer or worker ever issued. Native committed marker/row
            // remain until original explicit retirement/reconciliation;
            // same-generation rejection is handled by ingress, not replay.
            self.wake.notify_waiters();
            return RequestDisposition::CloseOriginal;
        }
        state.offers.push_back(SessionTicket { original });
        self.wake.notify_one();
        RequestDisposition::Consumed
    }

    /// Exact typed offer retrieval. Wake by native ingress or retirement;
    /// not a generic Event::SessionRequested replay or raw app endpoint.
    fn take_offer(&self) -> Result<Option<SessionTicket>> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        Ok(state.offers.pop_front())
    }

    /// Called under existing native ServiceState after native session/peer
    /// validation. Source peer/generation must be the actual event clone.
    pub(super) fn receive(
        &self,
        service: &CenteralService,
        native: &ServiceState,
        session: &SessionRecord,
        peer: [u8; 32],
        bytes: &[u8],
        datagram: bool,
    ) -> RequestDisposition {
        if session.owner_app != APP || session.protocol != PROTOCOL {
            return RequestDisposition::Pass;
        }
        let Ok(mut state) = self.inner.lock() else {
            return RequestDisposition::CloseOriginal;
        };
        if !state.configured {
            return RequestDisposition::Pass;
        }
        let Some(entry) = state.sessions.get(&session.id) else {
            return RequestDisposition::CloseOriginal;
        };
        let valid = !datagram
            && !entry.retired
            && peer == entry.original.peer
            && service.peer_event_generation == Some((peer, entry.original.generation))
            && state
                .owner
                .as_ref()
                .is_some_and(|owner| observed(service, native, owner, &entry.original).is_some());
        let entry = state
            .sessions
            .get_mut(&session.id)
            .expect("checked legacy session");
        if !valid || entry.framing.push(bytes).is_err() {
            entry.retired = true;
            entry.framing = Framing::default();
            self.wake.notify_one();
            return RequestDisposition::CloseOriginal;
        }
        self.wake.notify_one();
        RequestDisposition::Consumed
    }

    /// Original platform worker takes one framed command. Registry retains
    /// its exact stamp before dispatch; no IO authority is in PreparedWork.
    pub(super) fn take(
        &self,
        service: &CenteralService,
        native: &ServiceState,
        ticket: &SessionTicket,
    ) -> Result<Option<PreparedWork>> {
        let id = &ticket.original.id;
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let entry = state.sessions.get(id).ok_or("unknown legacy session")?;
        if entry.original != ticket.original
            || entry.retired
            || !state
                .owner
                .as_ref()
                .is_some_and(|owner| observed(service, native, owner, &entry.original).is_some())
        {
            return Err("legacy session retired");
        }
        let allowed = state.owner.as_ref().is_some_and(|owner| {
            entry.framing.ready.front().is_none_or(|frame| {
                owner
                    .approval
                    .review
                    .allowed
                    .contains(&frame.command.operation())
            })
        });
        let entry = state.sessions.get_mut(id).ok_or("unknown legacy session")?;
        if !allowed {
            entry.retired = true;
            entry.framing = Framing::default();
            return Err("legacy operation not reviewed");
        }
        if entry.active.is_some() {
            return Ok(None);
        }
        let Some(frame) = entry.framing.ready.pop_front() else {
            return Ok(None);
        };
        entry.next = entry
            .next
            .checked_add(1)
            .ok_or("legacy sequence exhausted")?;
        let expected_version = frame
            .command
            .handle()
            .and_then(|id| entry.versions.get(id).cloned());
        if matches!(frame.command, Command::Read { .. })
            && expected_version.is_none()
            && entry.versions.len() >= VERSION_LIMIT
        {
            entry.retired = true;
            return Err("legacy version retention exhausted; close original session");
        }
        let original = WorkStamp {
            session: entry.original.clone(),
            sequence: entry.next,
            frame,
        };
        entry.active = Some(Active {
            stamp: original.clone(),
            phase: Phase::Prepared,
        });
        Ok(Some(PreparedWork {
            original,
            expected_version,
        }))
    }

    /// Check the original active prepared metadata-resolution ticket before
    /// every actual platform lookup. This admits ONLY bounded opaque item
    /// resolution, no descriptor read or result output. Actual resolver must
    /// retain its worker and cancellation joins and call this through its
    /// dedicated lease fence; no generic SAF path API. Revoked Prepared
    /// remains retained until original platform resolution has truly joined.
    pub(super) fn require_resolution_current(
        &self,
        service: &CenteralService,
        native: &ServiceState,
        work: &PreparedWork,
        platform: &PlatformObservation,
    ) -> Result<()> {
        let state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let owner = state.owner.as_ref().ok_or("legacy owner absent")?;
        let entry = state
            .sessions
            .get(&work.original.session.id)
            .ok_or("legacy session absent")?;
        if entry.retired
            || &owner.approval.platform != platform
            || !owner
                .approval
                .review
                .allowed
                .contains(&work.original.frame.command.operation())
            || entry
                .active
                .as_ref()
                .is_none_or(|a| a.stamp != work.original || !matches!(a.phase, Phase::Prepared))
            || observed(service, native, owner, &entry.original).is_none()
        {
            return Err("legacy resolution retired");
        }
        Ok(())
    }

    /// Exact platform-resolved ItemBinding, never a caller-supplied path or
    /// metadata proof. Call with the real original root/operation owner and
    /// ServiceState locked at dispatch. Registry enters IO_ACTIVE once before
    /// handing out nonclone typed receipt. External worker owner must retain it.
    pub(super) fn admit_io(
        &self,
        service: &CenteralService,
        native: &ServiceState,
        work: PreparedWork,
        platform: &PlatformObservation,
        item: ItemBinding,
    ) -> Result<AdmittedIo> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let owner = state.owner.as_ref().ok_or("legacy owner absent")?;
        let entry = state
            .sessions
            .get(&work.original.session.id)
            .ok_or("legacy session absent")?;
        let active = entry.active.as_ref().ok_or("legacy work absent")?;
        if entry.retired
            || &owner.approval.platform != platform
            || active.stamp != work.original
            || !matches!(active.phase, Phase::Prepared)
            || work
                .original
                .frame
                .command
                .handle()
                .unwrap_or(&owner.approval.review.root.opaque_root)
                != item.handle
        {
            return Err("legacy work changed");
        }
        let current =
            observed(service, native, owner, &entry.original).ok_or("legacy route changed")?;
        let request = EffectRequest {
            root: owner.approval.review.root.clone(),
            operation: work.original.frame.command.operation(),
            item,
            destination_parent: None,
            frame_digest: work.original.frame.digest.clone(),
        };
        let permit = admit_host(&owner.approval.review, &current, &request)
            .map_err(|_| "legacy effect refused")?;
        // Existing typed policy does exact once-only final admission.
        permit
            .before_host_effect(&owner.approval.review, &current, &request, || ())
            .map_err(|_| "legacy effect changed")?;
        state
            .sessions
            .get_mut(&work.original.session.id)
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .phase = Phase::IoActive;
        Ok(AdmittedIo {
            original: work.original,
            observation: current,
            request,
            expected_version: work.expected_version,
        })
    }

    /// Platform copy/read fence: check only, never create a new permit or
    /// re-enter IO. Actual SAF grant/item checks remain in the retained
    /// adapter lease and checked descriptor owner. Any mismatch stops this
    /// exact worker; no reply based on cached authorization.
    pub(super) fn require_io_current(
        &self,
        service: &CenteralService,
        native: &ServiceState,
        io: &AdmittedIo,
        platform: &PlatformObservation,
    ) -> Result<()> {
        let state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let owner = state.owner.as_ref().ok_or("legacy owner absent")?;
        let entry = state
            .sessions
            .get(&io.original.session.id)
            .ok_or("legacy session absent")?;
        if entry.retired
            || &owner.approval.platform != platform
            || entry
                .active
                .as_ref()
                .is_none_or(|a| a.stamp != io.original || !matches!(a.phase, Phase::IoActive))
            || observed(service, native, owner, &entry.original).as_ref() != Some(&io.observation)
        {
            return Err("legacy original IO retired");
        }
        Ok(())
    }

    fn validate_output(
        io: &AdmittedIo,
        outcome: ReadOnlyOutput,
    ) -> Result<(Vec<u8>, Option<Version>)> {
        let root = &io.request.root;
        let (value, version) = match (&io.original.frame.command, outcome) {
            (Command::Roots, ReadOnlyOutput::RootsOrList(rows)) => {
                if rows.len() != 1 || rows[0].binding.handle != root.opaque_root {
                    return Err("legacy root changed");
                }
                (
                    serde_json::Value::Array(
                        rows.into_iter()
                            .map(|e| e.wire(root))
                            .collect::<Result<Vec<_>>>()?,
                    ),
                    None,
                )
            }
            (Command::List { id }, ReadOnlyOutput::RootsOrList(rows)) => {
                let mut seen = BTreeSet::new();
                if rows.len() > 1024
                    || rows.iter().any(|e| {
                        e.binding.handle == *id
                            || e.binding.handle == root.opaque_root
                            || !seen.insert(e.binding.handle.clone())
                    })
                {
                    return Err("invalid legacy children");
                }
                (
                    serde_json::Value::Array(
                        rows.into_iter()
                            .map(|e| e.wire(root))
                            .collect::<Result<Vec<_>>>()?,
                    ),
                    None,
                )
            }
            (Command::Stat { id }, ReadOnlyOutput::Stat(entry)) => {
                if entry.binding.handle != *id || entry.binding != io.request.item {
                    return Err("legacy stat item changed");
                }
                (entry.wire(root)?, None)
            }
            (
                Command::Read { offset, length, .. },
                ReadOnlyOutput::Read {
                    offset: actual,
                    data,
                    version,
                    chunk_sha256,
                    eof,
                },
            ) => {
                if actual != *offset
                    || data.len() > *length as usize
                    || !digest_hex(&version.sha256)
                    || version.size > i64::MAX as u64
                    || version.item_identity != io.request.item.identity
                    || io
                        .expected_version
                        .as_ref()
                        .is_some_and(|expected| expected != &version)
                    || actual > version.size
                    || data.len() as u64 != u64::from(*length).min(version.size - actual)
                    || eof != (actual + data.len() as u64 == version.size)
                    || chunk_sha256 != hex::encode(Sha256::digest(&data))
                {
                    return Err("legacy read version or range changed");
                }
                (serde_json::json!({"hex":hex::encode(&data)}), Some(version))
            }
            _ => return Err("legacy result shape changed"),
        };
        let raw = serde_json::to_vec(&value).map_err(|_| "legacy reply serialization")?;
        if raw.len() > REPLY_LIMIT {
            return Err("legacy reply over limit");
        }
        let mut frame = (raw.len() as u32).to_be_bytes().to_vec();
        frame.extend(raw);
        Ok((frame, version))
    }

    /// The original retained platform and output worker owners MUST join.
    /// This async function must itself run inside a retained output task
    /// whose real JoinHandle is registered before start. Cancellation leaves
    /// OUTPUT_ACTIVE and cannot authorize retry or release. No production
    /// registration until lifecycle integration provides that join receipt.
    pub(super) async fn finish(&self, service: &CenteralService, joined: JoinedIo) -> Result<()> {
        let io = joined.original;
        let id = io.original.session.id.clone();
        let encoded = joined
            .outcome
            .map(|out| Self::validate_output(&io, out))
            .transpose();
        {
            let native = service.state.lock().await;
            let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
            let entry = state.sessions.get(&id).ok_or("legacy session absent")?;
            if entry
                .active
                .as_ref()
                .is_none_or(|v| v.stamp != io.original || !matches!(v.phase, Phase::IoActive))
            {
                return Err("legacy IO owner changed");
            }
            let valid = !entry.retired
                && state.owner.as_ref().is_some_and(|owner| {
                    owner.approval.platform == joined.platform_after_join
                        && observed(service, &native, owner, &entry.original).as_ref()
                            == Some(&io.observation)
                });
            let entry = state.sessions.get_mut(&id).unwrap();
            if !valid || !matches!(encoded, Ok(Some(_))) {
                // JoinedIo closes exact external IO admission; no output.
                entry.retired = true;
                entry.active = None;
                entry.framing = Framing::default();
                return Err("legacy IO retired or invalid output");
            }
            entry.active.as_mut().unwrap().phase = Phase::OutputActive;
        }
        let (frame, version) = encoded?.ok_or("legacy reply absent")?;
        let result = async {
            for fragment in frame.chunks(MAX_TUNNEL_STREAM_CHUNK) {
                let (bytes, _serialized) = service
                    .serialize_peer_value(
                        &SessionPayloadFrameRef {
                            frame: "session_payload",
                            app_id: APP,
                            session_id: &id,
                            payload: fragment,
                            datagram: false,
                        },
                        "legacy reply too large",
                    )
                    .await
                    .map_err(|_| "legacy reply serialization")?;
                let reservation = service
                    .network
                    .as_ref()
                    .ok_or("legacy network absent")?
                    .reserve_shared(
                        io.original.session.peer,
                        Some(io.original.session.generation),
                        bytes,
                    )
                    .await
                    .map_err(|_| "legacy queue reservation changed")?;
                let pending = {
                    let native = service.state.lock().await;
                    let state = self.inner.lock().map_err(|_| "legacy owner lock")?;
                    let entry = state.sessions.get(&id).ok_or("legacy session absent")?;
                    if entry.retired
                        || entry.active.as_ref().is_none_or(|v| {
                            v.stamp != io.original || !matches!(v.phase, Phase::OutputActive)
                        })
                        || !state.owner.as_ref().is_some_and(|owner| {
                            observed(service, &native, owner, &entry.original).as_ref()
                                == Some(&io.observation)
                        })
                    {
                        return Err("legacy reply owner retired");
                    }
                    reservation
                        .commit()
                        .map_err(|_| "legacy reply queue changed")?
                };
                pending.wait().await.map_err(|_| "legacy reply uncertain")?;
            }
            Ok(())
        }
        .await;
        let native = service.state.lock().await;
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let current = state.sessions.get(&id).is_some_and(|entry| {
            !entry.retired
                && state.owner.as_ref().is_some_and(|owner| {
                    observed(service, &native, owner, &entry.original).as_ref()
                        == Some(&io.observation)
                })
        });
        let entry = state.sessions.get_mut(&id).ok_or("legacy session absent")?;
        if entry
            .active
            .as_ref()
            .is_none_or(|v| v.stamp != io.original || !matches!(v.phase, Phase::OutputActive))
        {
            return Err("legacy output owner changed");
        }
        entry.active = None;
        if result.is_err() || !current {
            entry.retired = true;
            entry.framing = Framing::default();
            return Err("legacy output failed or retired; close original session");
        }
        if let Some(version) = version {
            entry.versions.insert(io.request.item.handle, version);
        }
        Ok(())
    }

    /// Close one exact original session, not an arbitrary caller string.
    /// Keep active resolver/IO/reply slots until actual join receipts.
    pub(super) fn retire_session(&self, ticket: &SessionTicket) -> Result<()> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let entry = state
            .sessions
            .get_mut(&ticket.original.id)
            .ok_or("legacy session absent")?;
        if entry.original != ticket.original {
            return Err("legacy session changed");
        }
        entry.retired = true;
        entry.framing = Framing::default();
        Ok(())
    }

    /// Close admission first under the SAME lock as reply commits. Keep
    /// original active slots and root owner; never assert platform join.
    pub(super) fn retire(&self) -> Result<()> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        Self::retire_locked(&mut state);
        self.wake.notify_waiters();
        Ok(())
    }
    pub(super) fn retire_provider(&self) -> Result<()> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        state.provider_stopping = true;
        Self::retire_locked(&mut state);
        self.wake.notify_waiters();
        Ok(())
    }
    fn retire_locked(state: &mut Inner) {
        if let Some(owner) = state.owner.as_mut() {
            owner.retired = true;
        }
        for session in state.sessions.values_mut() {
            session.retired = true;
            session.framing = Framing::default();
            // Prepared may still own an actual metadata-resolution worker.
            // Keep it until exact platform join evidence; no guessed release.
        }
    }
    /// Close only exact matching retained session after real native and
    /// external owner cleanup. A reused ID or guessed "closed" status is
    /// insufficient: caller must hold original nonclone JoinedSession.
    pub(super) fn settle_session(
        &self,
        service: &CenteralService,
        native: &mut ServiceState,
        proof: JoinedSession,
    ) -> Result<()> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let owner = state.owner.as_ref().ok_or("legacy owner absent")?;
        let entry = state
            .sessions
            .get(&proof.original.id)
            .ok_or("legacy session absent")?;
        let closed_native = match native.sessions.iter().find(|s| s.id == proof.original.id) {
            Some(s) => {
                s.created_at == proof.original.created_at
                    && s.owner_app == APP
                    && s.protocol == PROTOCOL
                    && matches!(s.status, SessionStatus::Closed | SessionStatus::Rejected)
                    && native.session_routes.get(&s.id).is_none_or(|routes| {
                        routes.iter().all(|r| {
                            matches!(r.status, SessionStatus::Closed | SessionStatus::Rejected)
                        })
                    })
            }
            None => !native.session_routes.contains_key(&proof.original.id),
        };
        if entry.original != proof.original
            || !entry.retired
            || !closed_native
            || owner.approval.platform != proof.platform
            || entry.active.as_ref().map(|a| &a.stamp) != proof.active_work_joined.as_ref()
            || !durable_owner_matches(&native, owner)
            || !durable_session_matches(&native, owner, &proof.original)
        {
            return Err("original legacy session closure changed");
        }
        let index = native
            .sessions
            .iter()
            .position(|s| s.id == proof.original.id);
        let marker = native
            .legacy_host_sessions
            .remove(&proof.original.id)
            .ok_or("legacy native marker absent")?;
        let removed = index.map(|i| RemovedSessionRollback {
            index: i,
            session: native.sessions.remove(i),
            routes: native.session_routes.remove(&proof.original.id),
        });
        if service.persist(native).is_err() {
            native
                .legacy_host_sessions
                .insert(marker)
                .map_err(|_| "legacy marker rollback")?;
            if let Some(removed) = removed {
                restore_session_capacity(
                    native,
                    SessionCapacityRollback {
                        removed: vec![removed],
                    },
                );
            }
            return Err("legacy session closure persistence failed");
        }
        state.sessions.remove(&proof.original.id);
        state
            .offers
            .retain(|offer| offer.original != proof.original);
        Ok(())
    }
    /// Provider retirement must retain actual task/root owners on debt;
    /// a stop request alone is never successful shutdown.
    pub(super) fn require_settled(&self) -> Result<()> {
        let state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        if state.sessions.values().any(|entry| entry.unpublished) {
            return Err("original unpublished legacy session debt still retained");
        }
        if state.owner.is_some() || !state.sessions.is_empty() || !state.offers.is_empty() {
            return Err("original legacy folder platform/session owners still retained");
        }
        Ok(())
    }

    /// A new review can replace the old only after exact joined root and
    /// all session owners settled. Suppression remains configured after stop.
    pub(super) fn settle_root(
        &self,
        service: &CenteralService,
        native: &mut ServiceState,
        proof: JoinedRoot,
    ) -> Result<()> {
        let mut state = self.inner.lock().map_err(|_| "legacy owner lock")?;
        let owner = state.owner.as_ref().ok_or("legacy owner absent")?;
        if !owner.retired
            || !state.sessions.is_empty()
            || owner.approval.review.owner != proof.original_owner
            || owner.approval.platform != proof.platform
            || !native.legacy_host_sessions.is_empty()
            || !durable_owner_matches(&native, owner)
        {
            return Err("original legacy root closure changed");
        }
        let debt = native
            .legacy_host_root
            .take()
            .ok_or("legacy root debt absent")?;
        if service.persist(native).is_err() {
            native.legacy_host_root = Some(debt);
            return Err("legacy root closure persistence failed");
        }
        state.owner = None;
        Ok(())
    }
}

/// Retained actual native Provider controller, separate from generic IPC.
pub(super) struct LegacyHostController {
    runtime: ServiceRuntime,
    service: CenteralService,
    facade: Arc<LegacyHostFacade>,
}
pub(super) struct PreparedRootReview {
    original: Arc<LegacyHostFacade>,
    approval: ApprovedPlatformRoot,
}
/// Actual same-package Android user-reviewed reservation receipt. No
/// constructor pending explicit platform review/JNI implementation.
pub(super) struct PlatformConsent {
    owner_epoch: String,
    platform: PlatformObservation,
}
impl ServiceRuntime {
    pub(super) fn legacy_host_controller(&self) -> Result<LegacyHostController> {
        if self.retirement.status() != RetirementStatus::Active {
            return Err("original legacy Provider retiring");
        }
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or("legacy Provider absent")?
            .clone();
        let facade = service
            .legacy_host
            .get_or_init(|| Arc::new(LegacyHostFacade::default()))
            .clone();
        Ok(LegacyHostController {
            runtime: self.clone(),
            service,
            facade,
        })
    }
}
impl LegacyHostController {
    fn original(&self) -> Result<()> {
        if self
            .service
            .legacy_host
            .get()
            .is_none_or(|f| !Arc::ptr_eq(f, &self.facade))
        {
            return Err("original legacy Provider changed");
        }
        Ok(())
    }
    fn active(&self) -> Result<()> {
        self.original()?;
        if self.runtime.retirement.status() != RetirementStatus::Active {
            return Err("original legacy Provider retired");
        }
        Ok(())
    }
    /// Peer and read-only caps are choices in the actual local review UI.
    /// PlatformObservation has no constructor until the original retained
    /// root reservation and Android provider generation are captured.
    pub(super) async fn prepare_review(
        &self,
        platform: PlatformObservation,
        peer: [u8; 32],
        allowed: BTreeSet<Operation>,
    ) -> Result<PreparedRootReview> {
        self.active()?;
        let native = self.service.state.lock().await;
        let route = self
            .service
            .own_device_route(&native, peer)
            .ok_or("reviewed linked device unavailable")?;
        let epoch = hex::encode(rand::random::<[u8; 16]>());
        let owner = stamp(&self.service, &native, &epoch)
            .ok_or("legacy application binding unavailable")?;
        if route.account != owner.account
            || platform.root.host_device != owner.local_device
            || allowed.is_empty()
            || !allowed.is_subset(&caps())
            || !allowed.is_subset(&platform.backend_allowed)
        {
            return Err("legacy review target differs");
        }
        let review = HostReview {
            owner,
            peer_device: hex::encode(peer),
            root: platform.root.clone(),
            revision: platform.applied_export_revision,
            revoked: false,
            allowed,
        };
        Ok(PreparedRootReview {
            original: self.facade.clone(),
            approval: ApprovedPlatformRoot {
                review,
                pairing_epoch: native.pairing_owner_generation.clone(),
                platform,
            },
        })
    }
    pub(super) async fn approve(
        &self,
        prepared: PreparedRootReview,
        consent: PlatformConsent,
    ) -> Result<()> {
        self.active()?;
        if !Arc::ptr_eq(&prepared.original, &self.facade)
            || consent.owner_epoch != prepared.approval.review.owner.owner_epoch
            || consent.platform != prepared.approval.platform
        {
            return Err("legacy review changed");
        }
        let mut native = self.service.state.lock().await;
        self.active()?;
        self.facade
            .install(&self.service, &mut native, prepared.approval)
    }
    pub(super) async fn wait_offer(&self, wait_ms: u64) -> Result<Option<SessionTicket>> {
        self.active()?;
        if wait_ms > 30_000 {
            return Err("legacy wait over limit");
        }
        let wake = self.facade.wake.notified();
        if let Some(ticket) = self.facade.take_offer()? {
            return Ok(Some(ticket));
        }
        let _ = tokio::time::timeout(std::time::Duration::from_millis(wait_ms), wake).await;
        self.active()?;
        self.facade.take_offer()
    }
    /// Original platform controller accepts/rejects/closes its private ticket,
    /// not a user-controlled session ID. Send only on original generation.
    /// A lost reply is uncertainty, never generic replay/retry. Caller must
    /// retain actual transition owner and close if uncertain.
    pub(super) async fn transition(
        &self,
        ticket: &SessionTicket,
        status: SessionStatus,
    ) -> Result<()> {
        self.original()?;
        if status == SessionStatus::Open {
            self.active()?;
        }
        {
            let mut native = self.service.state.lock().await;
            self.original()?;
            if status == SessionStatus::Open {
                self.active()?;
            }
            self.facade
                .transition_locked(&self.service, &mut native, ticket, status, false)?;
        }
        if let Err(error) = self.facade.send_state(&self.service, ticket, status).await {
            let _ = self.facade.retire_session(ticket);
            return Err(error);
        }
        Ok(())
    }
    pub(super) fn retire(&self) -> Result<()> {
        self.original()?;
        self.facade.retire()
    }
    pub(super) fn take_retired_offer(&self) -> Result<Option<SessionTicket>> {
        self.original()?;
        let mut state = self.facade.inner.lock().map_err(|_| "legacy owner lock")?;
        if state.owner.as_ref().is_some_and(|owner| !owner.retired) {
            return Err("legacy owner still active");
        }
        Ok(state.offers.pop_front())
    }
    pub(super) async fn settle_session(&self, proof: JoinedSession) -> Result<()> {
        self.original()?;
        let mut native = self.service.state.lock().await;
        self.facade
            .settle_session(&self.service, &mut native, proof)
    }
    pub(super) async fn settle_root(&self, proof: JoinedRoot) -> Result<()> {
        self.original()?;
        let mut native = self.service.state.lock().await;
        self.facade.settle_root(&self.service, &mut native, proof)
    }
    // Real platform worker/descriptor/join methods use exact facade PreparedWork,
    // AdmittedIo, JoinedIo and settled closure proofs, not generic IPC. JNI
    // creation of those private receipts is intentionally not yet supplied.
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(raw: &[u8]) -> Vec<u8> {
        let mut f = (raw.len() as u32).to_be_bytes().to_vec();
        f.extend(raw);
        f
    }
    #[test]
    fn partial_and_coalesced_commands_keep_exact_bound_sequence() {
        let mut slot = Framing::default();
        let a = frame(br#"{"op":"read","id":"one","offset":3,"length":5}"#);
        let b = frame(br#"{"op":"stat","id":"one"}"#);
        slot.push(&a[..2]).unwrap();
        assert!(slot.ready.is_empty());
        let mut next = a[2..].to_vec();
        next.extend(b);
        slot.push(&next).unwrap();
        assert_eq!(slot.ready.len(), 2);
        assert!(matches!(
            slot.ready.pop_front().unwrap().command,
            Command::Read {
                offset: 3,
                length: 5,
                ..
            }
        ));
        assert!(matches!(
            slot.ready.pop_front().unwrap().command,
            Command::Stat { .. }
        ));
    }
    #[test]
    fn bounded_queue_not_one_frame_session_ceiling() {
        let request = frame(br#"{"op":"roots"}"#);
        let mut slot = Framing::default();
        for _ in 0..128 {
            slot.push(&request).unwrap();
            assert!(matches!(
                slot.ready.pop_front().unwrap().command,
                Command::Roots
            ));
        }
        for _ in 0..QUEUE_LIMIT {
            slot.push(&request).unwrap();
        }
        assert!(slot.push(&request).is_err());
    }
    #[test]
    fn reject_raw_paths_mutations_unknown_fields_and_excessive_ranges() {
        for raw in [
            br#"{"op":"read","id":"../a","offset":0,"length":1}"#.as_slice(),
            br#"{"op":"read","id":"one","offset":0,"length":262145}"#,
            br#"{"op":"read","id":"one","offset":0,"length":1,"root":"fake"}"#,
            br#"{"op":"write","id":"one","offset":0,"hex":"aa"}"#,
            br#"{"op":"delete","id":"one"}"#,
        ] {
            assert!(Command::parse(raw).is_err());
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod integration_tests {
    //! Actual encrypted native service hook qualification with owned synthetic
    //! Linux descriptor fixture. No Android permission/SAF/JNI proof claimed.
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::Client;
    use std::{
        fs::File,
        io::Write,
        os::unix::fs::{DirBuilderExt, FileExt, MetadataExt},
        time::Duration,
    };

    fn fail(_: impl std::fmt::Debug) -> String {
        "owned typed legacy integration error".into()
    }
    #[track_caller]
    fn check(ok: bool) -> std::result::Result<(), String> {
        if ok {
            Ok(())
        } else {
            Err(format!(
                "owned typed legacy invariant at line {}",
                std::panic::Location::caller().line()
            ))
        }
    }
    fn id(fd: &File) -> std::result::Result<String, String> {
        let m = fd.metadata().map_err(fail)?;
        Ok(hex::encode(Sha256::digest(
            format!("{}:{}:{}", m.dev(), m.ino(), m.is_dir()).as_bytes(),
        )))
    }
    /// Owned synthetic descriptor check; version bytes are actual FD
    /// observations, never provided by the test expectation.
    fn actual_read_output(
        held: File,
        identity: String,
        offset: u64,
        length: usize,
    ) -> std::result::Result<ReadOnlyOutput, String> {
        let initial = held.metadata().map_err(fail)?;
        check(initial.is_file() && id(&held)? == identity && initial.len() <= 1_048_576)?;
        let stable = |m: &std::fs::Metadata| {
            m.dev() == initial.dev()
                && m.ino() == initial.ino()
                && m.len() == initial.len()
                && m.mtime() == initial.mtime()
                && m.mtime_nsec() == initial.mtime_nsec()
                && m.ctime() == initial.ctime()
                && m.ctime_nsec() == initial.ctime_nsec()
        };
        let mut before = vec![0; initial.len() as usize];
        held.read_exact_at(&mut before, 0).map_err(fail)?;
        let mut data = vec![0; length];
        held.read_exact_at(&mut data, offset).map_err(fail)?;
        let mut after = vec![0; initial.len() as usize];
        held.read_exact_at(&mut after, 0).map_err(fail)?;
        check(
            before == after && stable(&held.metadata().map_err(fail)?) && id(&held)? == identity,
        )?;
        let sha256 = hex::encode(Sha256::digest(&before));
        let chunk_sha256 = hex::encode(Sha256::digest(&data));
        Ok(ReadOnlyOutput::Read {
            offset,
            data,
            version: Version {
                item_identity: identity,
                size: initial.len(),
                sha256,
            },
            chunk_sha256,
            eof: offset + length as u64 == initial.len(),
        })
    }
    fn wire(raw: &[u8]) -> Vec<u8> {
        let mut out = (raw.len() as u32).to_be_bytes().to_vec();
        out.extend(raw);
        out
    }
    async fn reply(
        client: &Client,
        session: &str,
        cursor: &mut u64,
    ) -> std::result::Result<serde_json::Value, String> {
        let mut bytes = Vec::new();
        loop {
            for row in client
                .wait_events(*cursor, 128, Duration::from_millis(250))
                .await
                .map_err(fail)?
            {
                check(row.sequence > *cursor)?;
                *cursor = row.sequence;
                if let Event::SessionData {
                    session_id,
                    payload,
                } = row.event
                    && session_id == session
                {
                    bytes.extend(payload);
                    check(bytes.len() <= REPLY_LIMIT + 4)?;
                    if let Some(header) = bytes.first_chunk::<4>() {
                        let n = u32::from_be_bytes(*header) as usize;
                        check(n > 0 && n <= REPLY_LIMIT && bytes.len() <= n + 4)?;
                        if bytes.len() == n + 4 {
                            return serde_json::from_slice(&bytes[4..]).map_err(fail);
                        }
                    }
                }
            }
        }
    }
    async fn no_generic(client: &Client) -> std::result::Result<(), String> {
        let mut cursor = 0;
        for _ in 0..64 {
            let rows = client.poll_events(cursor, 128).await.map_err(fail)?;
            if rows.is_empty() {
                return Ok(());
            }
            for row in rows {
                check(
                    row.sequence > cursor
                        && !matches!(
                            row.event,
                            Event::SessionRequested(_)
                                | Event::SessionChanged(_)
                                | Event::SessionData { .. }
                                | Event::SessionDatagram { .. }
                        ),
                )?;
                cursor = row.sequence;
            }
        }
        Err("owned legacy generic event scan exhausted".into())
    }
    async fn get_work(
        facade: &LegacyHostFacade,
        service: &CenteralService,
        ticket: &SessionTicket,
    ) -> std::result::Result<PreparedWork, String> {
        loop {
            let native = service.state.lock().await;
            if let Some(work) = facade.take(service, &native, ticket).map_err(fail)? {
                return Ok(work);
            }
            drop(native);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PublicationFailure {
        None,
        Root,
        Offer,
    }
    async fn exercise(
        pair: &mut OwnedMeshPair,
        facade: &Arc<LegacyHostFacade>,
        dir: &std::path::Path,
        fault: PublicationFailure,
    ) -> std::result::Result<(), String> {
        pair.setup().await?;
        eprintln!("phase paired setup complete");
        let service = pair.service(0)?;
        let local = pair.pair().side(0)?;
        let remote_side = pair.pair().side(1)?;
        let peer = decode_public_key(&remote_side.device_id)?;
        let host = pair.pair().client(0, APP).await?;
        let remote = pair
            .pair()
            .client(1, APP)
            .await?
            .pin_provider_generation()
            .await
            .map_err(fail)?;
        // One account-owned AppRecord revision, await exact replication
        // before selecting review. No duplicate local registration race.
        host.register_app("owned typed legacy service", vec![PROTOCOL.into()])
            .await
            .map_err(fail)?;
        let registered = {
            let native = service.state.lock().await;
            service
                .app_registration_binding(&native, APP)
                .map_err(fail)?
                .ok_or("owned registration absent")?
        };
        loop {
            let current = {
                let native = service.state.lock().await;
                service
                    .app_registration_binding(&native, APP)
                    .map_err(fail)?
            };
            check(current.as_ref() == Some(&registered))?;
            if let Some(r) = remote.app_registration_binding().await.map_err(fail)?
                && r.account_public_key == registered.account_public_key
                && r.app == registered.app
                && r.registration_revision == registered.registration_revision
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(fail)?;
        let original = (0..140_000usize)
            .map(|i| ((i * 17 + 11) % 251) as u8)
            .collect::<Vec<_>>();
        {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dir.join("fixture.bin"))
                .map_err(fail)?;
            file.write_all(&original).map_err(fail)?;
        }
        let root_fd = File::open(dir).map_err(fail)?;
        let item_fd = File::open(dir.join("fixture.bin")).map_err(fail)?;
        let root = RootBinding {
            host_device: local.device_id.clone(),
            opaque_root: "owned-root".into(),
            root_identity: id(&root_fd)?,
            root_revision: 1,
        };
        let directory = ItemBinding {
            root: root.clone(),
            handle: root.opaque_root.clone(),
            identity: root.root_identity.clone(),
            directory: true,
            allowed: BTreeSet::from([Operation::Discover, Operation::List, Operation::Stat]),
        };
        let item = ItemBinding {
            root: root.clone(),
            handle: "owned-item".into(),
            identity: id(&item_fd)?,
            directory: false,
            allowed: BTreeSet::from([Operation::Stat, Operation::Read]),
        };
        eprintln!("phase descriptor and registration ready");
        let (owner, platform) = {
            let mut native = service.state.lock().await;
            let owner = stamp(&service, &native, &hex::encode(rand::random::<[u8; 16]>()))
                .ok_or("owned review absent")?;
            let platform = PlatformObservation {
                root: root.clone(),
                owner_nonce: hex::encode(rand::random::<[u8; 16]>()),
                account_generation: 1,
                provider_generation: "1".repeat(64),
                applied_export_revision: 1,
                backend_allowed: caps(),
            };
            let approval = ApprovedPlatformRoot {
                review: HostReview {
                    owner: owner.clone(),
                    peer_device: hex::encode(peer),
                    root: root.clone(),
                    revision: 1,
                    revoked: false,
                    allowed: caps(),
                },
                pairing_epoch: native.pairing_owner_generation.clone(),
                platform: platform.clone(),
            };
            // This explicit owned descriptor fixture is test-only platform
            // approval. Actual production ApprovedPlatformRoot requires
            // original Android root/review/consent, private and unavailable.
            service
                .legacy_host
                .set(facade.clone())
                .map_err(|_| "owned legacy registry already installed")?;
            if fault == PublicationFailure::Root {
                facade
                    .fail_post_commit_barrier
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let installed = facade.install(&service, &mut native, approval);
            if fault == PublicationFailure::Root {
                check(installed.is_err())?;
                let state = facade.inner.lock().map_err(fail)?;
                check(
                    state
                        .owner
                        .as_ref()
                        .is_some_and(|o| o.retired && !owner_current(&service, &native, o)),
                )?;
                check(
                    state.offers.is_empty()
                        && state.sessions.is_empty()
                        && native.legacy_host_root.is_some(),
                )?;
            } else {
                installed.map_err(fail)?;
            }
            (owner, platform)
        };
        if fault == PublicationFailure::Root {
            no_generic(&host).await?;
            drop(item_fd);
            drop(root_fd);
            let mut native = service.state.lock().await;
            facade
                .settle_root(
                    &service,
                    &mut native,
                    JoinedRoot {
                        original_owner: owner,
                        platform,
                    },
                )
                .map_err(fail)?;
            facade.require_settled().map_err(fail)?;
            return Ok(());
        }
        if fault == PublicationFailure::Offer {
            facade
                .fail_post_commit_barrier
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        eprintln!("phase durable root installed");
        let session = remote
            .open_session(
                Target::Device {
                    device_id: local.device_id.clone(),
                },
                PROTOCOL,
                SessionTransport::ReliableStream,
                BTreeMap::new(),
            )
            .await
            .map_err(fail)?;
        if fault == PublicationFailure::Offer {
            loop {
                if remote
                    .current_session(&session.id)
                    .await
                    .map_err(fail)?
                    .is_some_and(|s| s.status == SessionStatus::Rejected)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            check(facade.take_offer().map_err(fail)?.is_none())?;
            let original = {
                let state = facade.inner.lock().map_err(fail)?;
                let item = state
                    .sessions
                    .get(&session.id)
                    .ok_or("unpublished debt absent")?;
                check(
                    item.unpublished
                        && item.retired
                        && item.active.is_none()
                        && state.offers.is_empty(),
                )?;
                item.original.clone()
            };
            no_generic(&host).await?;
            // Test-only original native fixture observation: no externally
            // issued session owner or resolver/IO task ever existed. Actual
            // native terminal transition then exact synthetic join; do not
            // expose a production closure constructor or effect ticket.
            {
                let mut native = service.state.lock().await;
                check(native.legacy_host_sessions.contains(&session.id))?;
                let ticket = SessionTicket {
                    original: original.clone(),
                };
                facade
                    .transition_locked(
                        &service,
                        &mut native,
                        &ticket,
                        SessionStatus::Rejected,
                        false,
                    )
                    .map_err(fail)?;
                facade
                    .settle_session(
                        &service,
                        &mut native,
                        JoinedSession {
                            original,
                            platform: platform.clone(),
                            active_work_joined: None,
                        },
                    )
                    .map_err(fail)?;
            }
            facade.retire().map_err(fail)?;
            drop(item_fd);
            drop(root_fd);
            {
                let mut native = service.state.lock().await;
                facade
                    .settle_root(
                        &service,
                        &mut native,
                        JoinedRoot {
                            original_owner: owner,
                            platform,
                        },
                    )
                    .map_err(fail)?;
            }
            facade.require_settled().map_err(fail)?;
            return Ok(());
        }
        let ticket = loop {
            if let Some(ticket) = facade.take_offer().map_err(fail)? {
                break ticket;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        eprintln!("phase actual offer received");
        check(ticket.original.id == session.id)?;
        check(
            host.current_session(&session.id)
                .await
                .map_err(fail)?
                .is_none(),
        )?;
        check(host.accept_session(&session.id).await.is_err())?;
        no_generic(&host).await?;
        {
            let mut native = service.state.lock().await;
            facade
                .transition_locked(&service, &mut native, &ticket, SessionStatus::Open, false)
                .map_err(fail)?;
        }
        facade
            .send_state(&service, &ticket, SessionStatus::Open)
            .await
            .map_err(fail)?;
        loop {
            if remote
                .current_session(&session.id)
                .await
                .map_err(fail)?
                .is_some_and(|s| s.status == SessionStatus::Open)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        eprintln!("phase native accepted and peer open");
        let context = remote
            .session_write_context(&session.id)
            .await
            .map_err(fail)?;
        check(
            host.session_write(&session.id, b"untyped-output".to_vec())
                .await
                .is_err(),
        )?;

        // Same original consumer event position for all replies. Polling from
        // zero per command replays previously delivered Roots and is not a
        // genuine Stat/Read receipt.
        let mut reply_cursor = 0;
        for (index, (command, binding)) in [
            (br#"{"op":"roots"}"#.as_slice(), directory.clone()),
            (
                br#"{"op":"list","id":"owned-root"}"#.as_slice(),
                directory.clone(),
            ),
            (
                br#"{"op":"stat","id":"owned-item"}"#.as_slice(),
                item.clone(),
            ),
            (
                br#"{"op":"read","id":"owned-item","offset":5,"length":131072}"#.as_slice(),
                item.clone(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            remote
                .session_write_if_current(context.clone(), wire(command))
                .await
                .map_err(fail)?;
            let work = get_work(facade, &service, &ticket).await?;
            check(
                work.original.session == ticket.original
                    && work.original.sequence == index as u64 + 1
                    && work.original.frame.digest == hex::encode(Sha256::digest(command))
                    && work.command() == &Command::parse(command).map_err(fail)?,
            )?;
            let kind = work.command().operation();
            let io = {
                let native = service.state.lock().await;
                facade
                    .require_resolution_current(&service, &native, &work, &platform)
                    .map_err(fail)?;
                check(id(&root_fd)? == root.root_identity && id(&item_fd)? == item.identity)?;
                let names = std::fs::read_dir(dir)
                    .map_err(fail)?
                    .map(|e| e.map(|entry| entry.file_name()))
                    .collect::<std::io::Result<Vec<_>>>()
                    .map_err(fail)?;
                check(names.len() == 1 && names[0] == "fixture.bin")?;
                facade
                    .admit_io(&service, &native, work, &platform, binding)
                    .map_err(fail)?
            };
            // Actual local descriptor worker; this fixture has no Android
            // SAF ownership claim. Retain and join the exact real worker,
            // with immutable source bytes and descriptor identity verified.
            let held = item_fd.try_clone().map_err(fail)?;
            let version = item.identity.clone();
            let full_size = held.metadata().map_err(fail)?.len();
            let root_item = directory.clone();
            let child_item = item.clone();
            let outcome =
                std::thread::spawn(move || -> std::result::Result<ReadOnlyOutput, String> {
                    let result = match kind {
                        Operation::Discover => ReadOnlyOutput::RootsOrList(vec![Entry {
                            binding: root_item,
                            name: "Owned root".into(),
                            mime: "vnd.android.document/directory".into(),
                            size: None,
                            modified: None,
                        }]),
                        Operation::List => ReadOnlyOutput::RootsOrList(vec![Entry {
                            binding: child_item,
                            name: "fixture.bin".into(),
                            mime: "application/octet-stream".into(),
                            size: Some(full_size),
                            modified: None,
                        }]),
                        Operation::Stat => ReadOnlyOutput::Stat(Entry {
                            binding: child_item,
                            name: "fixture.bin".into(),
                            mime: "application/octet-stream".into(),
                            size: Some(full_size),
                            modified: None,
                        }),
                        Operation::Read => return actual_read_output(held, version, 5, 131_072),
                        _ => return Err("unexpected fixture operation".into()),
                    };
                    drop(held);
                    Ok(result)
                })
                .join()
                .map_err(fail)??;
            // Await original native output inline in this owned coordinator.
            // On outer cancellation the actual registry keeps OutputActive
            // and cleanup fails closed. This fixture never spawns a detached
            // output task; production retained output task required separately.
            facade
                .finish(
                    &service,
                    JoinedIo {
                        original: io,
                        platform_after_join: platform.clone(),
                        outcome: Some(outcome),
                    },
                )
                .await
                .map_err(fail)?;
            let actual = reply(&remote, &session.id, &mut reply_cursor).await?;
            if kind == Operation::Read {
                check(actual["hex"].as_str() == Some(hex::encode(&original[5..131_077]).as_str()))?;
            } else if kind == Operation::Stat {
                check(actual["id"] == "owned-item" && actual["writable"] == false)?;
            } else {
                check(actual.as_array().is_some_and(|rows| {
                    rows.len() == 1
                        && rows[0]["writable"] == false
                        && rows[0]["id"]
                            == if kind == Operation::Discover {
                                "owned-root"
                            } else {
                                "owned-item"
                            }
                }))?;
            }
            no_generic(&host).await?;
        }
        // A different actually auto-enrolled same-account peer must be
        // rejected at the typed persisted-request boundary, even before IO.
        eprintln!("phase original read commands completed");
        let third = pair.add_auto_enrolled_folder_test_peer().await?;
        check(third != peer)?;
        let newcomer = pair
            .pair()
            .client(2, APP)
            .await?
            .pin_provider_generation()
            .await
            .map_err(fail)?;
        loop {
            let current = {
                let native = service.state.lock().await;
                service
                    .app_registration_binding(&native, APP)
                    .map_err(fail)?
            };
            check(current.as_ref() == Some(&registered))?;
            if let Some(r) = newcomer.app_registration_binding().await.map_err(fail)?
                && r.account_public_key == registered.account_public_key
                && r.app == registered.app
                && r.registration_revision == registered.registration_revision
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let foreign = newcomer
            .open_session(
                Target::Device {
                    device_id: local.device_id.clone(),
                },
                PROTOCOL,
                SessionTransport::ReliableStream,
                BTreeMap::new(),
            )
            .await
            .map_err(fail)?;
        loop {
            if newcomer
                .current_session(&foreign.id)
                .await
                .map_err(fail)?
                .is_some_and(|s| s.status == SessionStatus::Rejected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        {
            let native = service.state.lock().await;
            check(!native.sessions.iter().any(|s| s.id == foreign.id))?;
            let state = facade.inner.lock().map_err(fail)?;
            check(
                state.offers.is_empty()
                    && state
                        .owner
                        .as_ref()
                        .is_some_and(|o| owner_current(&service, &native, o)),
            )?;
        }
        no_generic(&host).await?;
        // Original reviewed ticket is still valid; then explicit retire,
        // close exact session and consume genuine synthetic owner joins.
        {
            let native = service.state.lock().await;
            let state = facade.inner.lock().map_err(fail)?;
            check(
                state
                    .owner
                    .as_ref()
                    .is_some_and(|o| route(&service, &native, o, &ticket.original).is_some()),
            )?;
        }
        remote
            .session_write_if_current(
                context.clone(),
                wire(br#"{"op":"read","id":"owned-item","offset":8,"length":11}"#),
            )
            .await
            .map_err(fail)?;
        let work = get_work(facade, &service, &ticket).await?;
        let expected_read = br#"{"op":"read","id":"owned-item","offset":8,"length":11}"#;
        check(
            work.original.session == ticket.original
                && work.original.sequence == 5
                && work.original.frame.digest == hex::encode(Sha256::digest(expected_read))
                && work.command() == &Command::parse(expected_read).map_err(fail)?
                && work.version().is_some(),
        )?;
        let io = {
            let native = service.state.lock().await;
            facade
                .require_resolution_current(&service, &native, &work, &platform)
                .map_err(fail)?;
            facade
                .admit_io(&service, &native, work, &platform, item.clone())
                .map_err(fail)?
        };
        let held = item_fd.try_clone().map_err(fail)?;
        let identity = item.identity.clone();
        let output = std::thread::spawn(move || actual_read_output(held, identity, 8, 11))
            .join()
            .map_err(fail)??;
        facade
            .finish(
                &service,
                JoinedIo {
                    original: io,
                    platform_after_join: platform.clone(),
                    outcome: Some(output),
                },
            )
            .await
            .map_err(fail)?;
        check(
            reply(&remote, &session.id, &mut reply_cursor).await?["hex"].as_str()
                == Some(hex::encode(&original[8..19]).as_str()),
        )?;
        eprintln!("phase third denied, original read again complete");
        facade.retire().map_err(fail)?;
        // A real incoming payload after revoke must close original typed
        // session without dispatching IO or falling back to raw events.
        remote
            .session_write_if_current(
                context.clone(),
                wire(br#"{"op":"read","id":"owned-item","offset":0,"length":1}"#),
            )
            .await
            .map_err(fail)?;
        loop {
            if remote
                .current_session(&session.id)
                .await
                .map_err(fail)?
                .is_some_and(|s| s.status == SessionStatus::Closed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        {
            let state = facade.inner.lock().map_err(fail)?;
            let entry = state
                .sessions
                .get(&session.id)
                .ok_or("retired exact session absent")?;
            check(entry.retired && entry.active.is_none() && entry.framing.ready.is_empty())?;
        }
        eprintln!("phase typed closure peer response observed");
        // Typed closure already reached the remote peer despite generic
        // event suppression; native retained debt and original facade owner
        // stay until exact join settlement.
        no_generic(&host).await?;
        {
            let mut native = service.state.lock().await;
            check(native.legacy_host_sessions.contains(&session.id))?;
            facade
                .settle_session(
                    &service,
                    &mut native,
                    JoinedSession {
                        original: ticket.original,
                        platform: platform.clone(),
                        active_work_joined: None,
                    },
                )
                .map_err(fail)?;
        }
        eprintln!("phase session debt settled");
        check(std::fs::read(dir.join("fixture.bin")).map_err(fail)? == original)?;
        drop(item_fd);
        drop(root_fd);
        {
            let mut native = service.state.lock().await;
            facade
                .settle_root(
                    &service,
                    &mut native,
                    JoinedRoot {
                        original_owner: owner,
                        platform,
                    },
                )
                .map_err(fail)?;
        }
        facade.require_settled().map_err(fail)?;
        no_generic(&host).await?;
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "actual encrypted typed legacy service with owned synthetic Linux descriptors; not Android proof"]
    async fn actual_typed_legacy_host_service_read_only_no_generic_fallback() {
        run_fixture(PublicationFailure::None).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "actual paired synthetic encrypted native publication failure qualification"]
    async fn actual_legacy_host_post_commit_root_offer_failure_retains_debt() {
        run_fixture(PublicationFailure::Root).await;
        run_fixture(PublicationFailure::Offer).await;
    }
    async fn run_fixture(fault: PublicationFailure) {
        let mut pair = OwnedMeshPair::new().expect("owned paired fixture");
        let facade = Arc::new(LegacyHostFacade::default());
        let dir = pair.pair().root().join("owned-typed-legacy-service");
        let result = {
            let future = exercise(&mut pair, &facade, &dir, fault);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(r) => r,
                    Err(_) => std::task::Poll::Ready(Err("owned typed fixture panic".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(180), guarded).await
        };
        // If unresolved registry ownership remains, do not recursively remove
        // files or pretend it settled: retain owned debt and fail the test.
        let settled = facade.require_settled().is_ok();
        if !settled || !matches!(&result, Ok(Ok(()))) {
            match &result {
                Ok(Err(e)) if e.starts_with("owned typed legacy invariant at line ") => {
                    eprintln!("{e}")
                }
                Ok(Err(_)) => eprintln!("owned typed operation error (redacted)"),
                Err(_) => eprintln!("owned typed operation timeout"),
                _ => {}
            }
            if let Ok(registry) = facade.inner.lock() {
                eprintln!(
                    "facade owner={} retired={} sessions={} unpublished={} retired_sessions={} active={} offers={}",
                    registry.owner.is_some(),
                    registry.owner.as_ref().is_some_and(|o| o.retired),
                    registry.sessions.len(),
                    registry.sessions.values().filter(|s| s.unpublished).count(),
                    registry.sessions.values().filter(|s| s.retired).count(),
                    registry
                        .sessions
                        .values()
                        .filter(|s| s.active.is_some())
                        .count(),
                    registry.offers.len()
                );
            }
            if let Ok(service) = pair.service(0) {
                let native = service.state.lock().await;
                eprintln!(
                    "native root_debt={} marker_count={} requested={} open={} terminal={}",
                    native.legacy_host_root.is_some(),
                    native
                        .sessions
                        .iter()
                        .filter(|s| native.legacy_host_sessions.contains(&s.id))
                        .count(),
                    native
                        .sessions
                        .iter()
                        .filter(|s| native.legacy_host_sessions.contains(&s.id)
                            && s.status == SessionStatus::Requested)
                        .count(),
                    native
                        .sessions
                        .iter()
                        .filter(|s| native.legacy_host_sessions.contains(&s.id)
                            && s.status == SessionStatus::Open)
                        .count(),
                    native
                        .sessions
                        .iter()
                        .filter(|s| native.legacy_host_sessions.contains(&s.id)
                            && matches!(s.status, SessionStatus::Closed | SessionStatus::Rejected))
                        .count()
                );
            }
        }
        let _ = facade.retire();
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned paired cleanup incomplete"
        );
        assert!(settled, "owned typed registry closure unproven");
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned typed native integration failed"
        );
        std::fs::remove_file(dir.join("fixture.bin")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
