//! TEST-ONLY legacy MyFM ingress fence. The service records an authenticated
//! new durable session request and admits only one complete validated frame
//! through an original synthetic reviewed root owner. No production path,
//! generic IPC grant, Android selector, write effect, or journal.
//! The original marker mode is unchanged. A distinct worker mode admits only
//! actual reads on private reviewed fixture descriptors, outside state lock,
//! and sends a bounded response through original-owner guarded reservation.
//! No production or SAF compatibility claim.
use super::legacy_folder_policy::{
    EffectPermit, EffectRequest, HostObservation, HostReview, ItemBinding, Operation, OwnerStamp,
    RootBinding, RouteObservation, admit_host,
};
use super::*;
use centeral_sdk::protocol::SessionPeerRecord;
use serde::Deserialize;
use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::Mutex as SyncMutex,
    time::{Duration, Instant},
};

#[path = "legacy_folder_read_worker.rs"]
mod worker;

const APP: &str = "dev.itsmesamey.mysync";
const PROTOCOL: &str = "mysync.files.v1";
const FRAME_MAX: usize = 600_000;
const PENDING_MAX: usize = 16;
const SEEN_MAX: usize = 64;
const BLOCK_MAX: u32 = 262_144;
const REQUEST_TIME: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    offered: u64,
    partial: u64,
    discover: u64,
    read: u64,
    write: u64,
    denied: u64,
    worker_queued: u64,
    worker_denied: u64,
    io_entered: u64,
    read_completed: u64,
    read_failed: u64,
    replied: u64,
    reply_denied: u64,
}
fn increment(n: &mut u64) {
    *n = n.saturating_add(1);
}

struct RootFixture {
    _root: File,
    _item: File,
    root_binding: RootBinding,
    directory: ItemBinding,
    item: ItemBinding,
    version: Option<worker::FixtureVersion>,
}
fn identity(file: &File) -> Result<String, String> {
    // Only actual fixture descriptor metadata, no pathname fallback.
    let m = file
        .metadata()
        .map_err(|_| "owned descriptor metadata unavailable")?;
    let identity = format!("{}:{}:{}", m.dev(), m.ino(), m.is_dir());
    Ok(hex::encode(sha2::Sha256::digest(identity.as_bytes())))
}
impl RootFixture {
    fn open_owned(path: &Path, host_device: &str) -> Result<Self, String> {
        Self::open_fixture(path, host_device, false)
    }
    fn open_read_owned(path: &Path, host_device: &str) -> Result<Self, String> {
        Self::open_fixture(path, host_device, true)
    }
    fn open_fixture(path: &Path, host_device: &str, read_only: bool) -> Result<Self, String> {
        use rustix::fs::{Mode, OFlags, open, openat};
        // Fixture creation is outside the service lock. The only pathname is
        // the coordinator-owned private fixture directory (never a peer URI);
        // resolve the sole test item by openat against retained directory FD.
        let root = File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| "owned root open failed")?,
        );
        let item = File::from(
            openat(
                &root,
                "fixture.bin",
                (if read_only {
                    OFlags::RDONLY
                } else {
                    OFlags::RDWR
                }) | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| "owned item open failed")?,
        );
        let m = item
            .metadata()
            .map_err(|_| "owned item metadata unavailable")?;
        if !m.is_file()
            || m.nlink() != 1
            || !root
                .metadata()
                .map_err(|_| "owned root metadata unavailable")?
                .is_dir()
        {
            return Err("owned fixture shape changed".into());
        }
        let root_binding = RootBinding {
            host_device: host_device.into(),
            opaque_root: "root-1".into(),
            root_identity: identity(&root)?,
            root_revision: 1,
        };
        let directory = ItemBinding {
            root: root_binding.clone(),
            handle: root_binding.opaque_root.clone(),
            identity: root_binding.root_identity.clone(),
            directory: true,
            allowed: BTreeSet::from([Operation::Discover]),
        };
        let bound = ItemBinding {
            root: root_binding.clone(),
            handle: "file-1".into(),
            identity: identity(&item)?,
            directory: false,
            // Fixture descriptor caps are explicit; no delete/trash inference,
            // no operation executed. Even a writable FD is not a deletion lease.
            allowed: if read_only {
                BTreeSet::from([Operation::Read])
            } else {
                BTreeSet::from([Operation::Read, Operation::Write])
            },
        };
        let version = if read_only {
            Some(worker::FixtureVersion::capture(&item)?)
        } else {
            None
        };
        Ok(Self {
            _root: root,
            _item: item,
            root_binding,
            directory,
            item: bound,
            version,
        })
    }

    fn resolve(&self, frame: &[u8]) -> Option<(EffectRequest, Option<ReadRange>)> {
        #[derive(Deserialize)]
        #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
        enum Command {
            Roots,
            Read {
                id: String,
                offset: u64,
                length: u32,
            },
            Write {
                id: String,
                offset: u64,
                hex: String,
            },
            Delete {
                id: String,
            },
            Trash {
                id: String,
            },
        }
        // Strict shape validation before the operation enters the typed gate.
        // Only owned fixture ops are accepted by this parser; the production
        // legacy protocol retains its existing independent operation set.
        let item = |id: &str| (id == self.item.handle).then(|| self.item.clone());
        let (operation, bound, range) = match serde_json::from_slice::<Command>(frame).ok()? {
            Command::Roots => (Operation::Discover, self.directory.clone(), None),
            Command::Read { id, offset, length }
                if length > 0
                    && length <= BLOCK_MAX
                    && offset
                        .checked_add(u64::from(length))
                        .is_some_and(|n| n <= i64::MAX as u64) =>
            {
                (
                    Operation::Read,
                    item(&id)?,
                    Some(ReadRange { offset, length }),
                )
            }
            Command::Write { id, offset, hex }
                if !hex.is_empty()
                    && hex.len() % 2 == 0
                    && hex.len() <= (BLOCK_MAX as usize) * 2
                    && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    && offset
                        .checked_add((hex.len() / 2) as u64)
                        .is_some_and(|n| n <= i64::MAX as u64) =>
            {
                (Operation::Write, item(&id)?, None)
            }
            Command::Delete { id } => (Operation::Delete, item(&id)?, None),
            Command::Trash { id } => (Operation::Trash, item(&id)?, None),
            _ => return None,
        };
        Some((
            EffectRequest {
                root: self.root_binding.clone(),
                operation,
                item: bound,
                destination_parent: None,
                frame_digest: hex::encode(sha2::Sha256::digest(frame)),
            },
            range,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Marker,
    ReadWorker,
}
fn mode_caps(mode: Mode) -> BTreeSet<Operation> {
    match mode {
        Mode::Marker => BTreeSet::from([Operation::Discover, Operation::Read, Operation::Write]),
        Mode::ReadWorker => BTreeSet::from([Operation::Read]),
    }
}
#[derive(Clone, Copy)]
struct ReadRange {
    offset: u64,
    length: u32,
}
pub(super) enum PayloadDisposition {
    Pass,
    Consumed,
    Read(ReadPlan),
}
enum FragmentAdmission {
    Partial,
    Marker(Operation),
    Read(ReadPlan),
}
pub(super) struct ReadPlan {
    root: Arc<RootFixture>,
    review: HostReview,
    observation: HostObservation,
    request: EffectRequest,
    permit: EffectPermit,
    peer: [u8; 32],
    range: ReadRange,
}
struct Selection {
    review: HostReview,
    pairing_epoch: String,
    root: Arc<RootFixture>,
    mode: Mode,
}
struct Ticket {
    session_id: String,
    session_created_at: u64,
    owner_epoch: String,
    generation: u64,
    started: Instant,
    bytes: Vec<u8>,
}
#[derive(Default)]
struct State {
    // Once configured this fixture suppresses matching incoming data even
    // after revoke, never falls through to generic stored Event::SessionData.
    configured: bool,
    next_revision: u64,
    owner: Option<Selection>,
    pending: BTreeMap<String, Ticket>,
    seen: BTreeSet<String>,
    counts: Counts,
    worker: Option<worker::Slot>,
    next_worker: u64,
    next_barrier: Option<worker::Barrier>,
}
#[derive(Default)]
pub(super) struct Runtime {
    state: SyncMutex<State>,
}

fn owner_stamp(service: &CenteralService, state: &ServiceState, epoch: &str) -> Option<OwnerStamp> {
    let registration = service
        .app_registration_binding(state, APP)
        .ok()
        .flatten()?;
    let provider_generation = state
        .session_write_generation
        .as_ref()?
        .current_for(&service.provider_write_generation)?;
    Some(OwnerStamp {
        account: state.local_public_key.clone(),
        local_device: state.current_device_id.clone(),
        registration,
        session_generation: provider_generation.into(),
        owner_epoch: epoch.into(),
    })
}
fn selected_current(service: &CenteralService, state: &ServiceState, owner: &Selection) -> bool {
    !owner.review.revoked
        && valid_pairing_generation(&owner.pairing_epoch)
        && owner.pairing_epoch == state.pairing_owner_generation
        && owner_stamp(service, state, &owner.review.owner.owner_epoch).as_ref()
            == Some(&owner.review.owner)
}
fn route_observation(
    service: &CenteralService,
    state: &ServiceState,
    session: &SessionRecord,
    peer: [u8; 32],
    owner: &Selection,
) -> Option<RouteObservation> {
    if !selected_current(service, state, owner) {
        return None;
    }
    let context = service.current_session_write_context(state, APP, &session.id)?;
    let [stored] = state.session_routes.get(&session.id)?.as_slice() else {
        return None;
    };
    let device = hex::encode(peer);
    let route = service.own_device_route(state, peer)?;
    if service.peer_event_generation != Some((peer, context.peer_transport_generation))
        || route.generation != context.peer_transport_generation
        || route.account != context.expected_account
        || stored.device_id.as_deref() != Some(device.as_str())
        || stored.initiated_by_local
        || stored.status != SessionStatus::Open
    {
        return None;
    }
    Some(RouteObservation {
        owner: owner_stamp(service, state, &owner.review.owner.owner_epoch)?,
        owner_active: true,
        peer_linked_nonrevoked: true, // actual own_device_route above checked this
        session: session.clone(),
        peer: SessionPeerRecord {
            session_id: session.id.clone(),
            account_public_key: stored.account_public_key.clone(),
            device_id: device,
            initiated_by_local: false,
        },
        context,
    })
}

impl Runtime {
    // Coordinator-only, test-only selection. Android review and foreground
    // authority are NOT implemented here. Root descriptor acquisition occurred
    // off-lock. Only exact currently linked reviewed peer and app registration.
    async fn select(
        &self,
        service: &CenteralService,
        peer: [u8; 32],
        root: RootFixture,
    ) -> Result<(), String> {
        self.select_mode(service, peer, root, Mode::Marker).await
    }
    async fn select_read_worker(
        &self,
        service: &CenteralService,
        peer: [u8; 32],
        root: RootFixture,
    ) -> Result<(), String> {
        self.select_mode(service, peer, root, Mode::ReadWorker)
            .await
    }
    async fn select_mode(
        &self,
        service: &CenteralService,
        peer: [u8; 32],
        root: RootFixture,
        mode: Mode,
    ) -> Result<(), String> {
        let native = service.state.lock().await;
        let mut state = self.state.lock().map_err(|_| "owned ingress poisoned")?;
        if state.worker.is_some()
            || state.next_barrier.is_some()
            || (mode == Mode::ReadWorker) != root.version.is_some()
        {
            return Err("original worker not retired or root mode mismatch".into());
        }
        let native_route = service
            .own_device_route(&native, peer)
            .ok_or("owned peer unavailable")?;
        let epoch = hex::encode(rand::random::<[u8; 16]>());
        let owner =
            owner_stamp(service, &native, &epoch).ok_or("owned app registration unavailable")?;
        if !valid_pairing_generation(&native.pairing_owner_generation)
            || native_route.account != owner.account
            || root.root_binding.host_device != owner.local_device
            || owner.registration.app.protocols != vec![PROTOCOL.to_owned()]
        {
            return Err("owned review identity changed".into());
        }
        state.next_revision = state
            .next_revision
            .checked_add(1)
            .ok_or("owned revision exhausted")?;
        let allowed = mode_caps(mode);
        let review = HostReview {
            owner,
            peer_device: hex::encode(peer),
            root: root.root_binding.clone(),
            revision: state.next_revision,
            revoked: false,
            allowed,
        };
        state.configured = true;
        state.pending.clear();
        state.seen.clear();
        let original = state.owner.replace(Selection {
            review,
            pairing_epoch: native.pairing_owner_generation.clone(),
            root: Arc::new(root),
            mode,
        });
        drop(state);
        drop(native);
        // Descriptor owner retirement closes outside service/registry locks.
        // Reselection is rejected while any original worker is retained.
        drop(original);
        Ok(())
    }

    fn retire(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|_| "owned ingress poisoned")?;
        if let Some(owner) = state.owner.as_mut() {
            owner.review.revoked = true;
        }
        state.pending.clear();
        // Retain suppression and original descriptor owner until exact worker
        // join and fixture close. A pending undispatched barrier is retired.
        let barrier = state.next_barrier.take();
        drop(state);
        drop(barrier);
        Ok(())
    }
    fn release(&self) -> Result<(), String> {
        let mut state = self.state.lock().map_err(|_| "owned ingress poisoned")?;
        if state.worker.is_some() {
            return Err("original worker not joined".into());
        }
        state.pending.clear();
        let original = state.owner.take();
        let barrier = state.next_barrier.take();
        drop(state);
        drop(barrier);
        drop(original);
        Ok(())
    }
    fn counts(&self) -> Result<Counts, String> {
        Ok(self
            .state
            .lock()
            .map_err(|_| "owned ingress poisoned")?
            .counts)
    }

    /// Called only AFTER actual new inbound session request persistence
    /// succeeded. Generic accept still establishes transport, not folder
    /// authority. Old/replayed session events cannot create an owner ticket.
    pub(super) fn observe_request(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        session: &SessionRecord,
    ) {
        let Ok(mut fixture) = self.state.lock() else {
            return;
        };
        if !fixture.configured || session.owner_app != APP || session.protocol != PROTOCOL {
            return;
        }
        fixture
            .pending
            .retain(|_, v| v.started.elapsed() <= REQUEST_TIME);
        if fixture.pending.len() >= PENDING_MAX
            || fixture.seen.len() >= SEEN_MAX
            || fixture.seen.contains(&session.id)
        {
            return;
        }
        let Some(owner) = fixture.owner.as_ref() else {
            return;
        };
        if !selected_current(service, state, owner)
            || owner.review.peer_device != hex::encode(peer)
            || session.status != SessionStatus::Requested
            || session.transport != SessionTransport::ReliableStream
            || !matches!(&session.target, Target::Device{ device_id } if device_id == &owner.review.owner.local_device)
            || !state.sessions.iter().any(|current| current == session)
        {
            return;
        }
        let Some(route) = service.own_device_route(state, peer) else {
            return;
        };
        if service.peer_event_generation != Some((peer, route.generation))
            || route.account != owner.review.owner.account
        {
            return;
        }
        let Some([stored]) = state.session_routes.get(&session.id).map(Vec::as_slice) else {
            return;
        };
        if stored.account_public_key != route.account
            || stored.device_id.as_deref() != Some(owner.review.peer_device.as_str())
            || stored.initiated_by_local
            || stored.status != SessionStatus::Requested
        {
            return;
        }
        let ticket = Ticket {
            session_id: session.id.clone(),
            session_created_at: session.created_at,
            owner_epoch: owner.review.owner.owner_epoch.clone(),
            generation: route.generation,
            started: Instant::now(),
            bytes: Vec::new(),
        };
        fixture.seen.insert(session.id.clone());
        fixture.pending.insert(session.id.clone(), ticket);
        increment(&mut fixture.counts.offered);
    }

    /// Called only in actual live PeerFrame::SessionPayload ingress after the
    /// pre-existing service checks, with state lock held. True suppresses
    /// generic Event::SessionData fallback for the configured test app.
    pub(super) fn observe_payload(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
        peer: [u8; 32],
        bytes: &[u8],
        datagram: bool,
    ) -> PayloadDisposition {
        if session.owner_app != APP || session.protocol != PROTOCOL {
            return PayloadDisposition::Pass;
        }
        let Ok(mut fixture) = self.state.lock() else {
            return PayloadDisposition::Consumed;
        };
        if !fixture.configured {
            return PayloadDisposition::Pass;
        }
        if datagram {
            increment(&mut fixture.counts.denied);
            return PayloadDisposition::Consumed;
        }
        let admitted = Self::admit_fragment(&mut fixture, service, state, session, peer, bytes);
        match admitted {
            Some(FragmentAdmission::Partial) => increment(&mut fixture.counts.partial),
            Some(FragmentAdmission::Marker(Operation::Discover)) => {
                increment(&mut fixture.counts.discover)
            }
            Some(FragmentAdmission::Marker(Operation::Read)) => increment(&mut fixture.counts.read),
            Some(FragmentAdmission::Marker(Operation::Write)) => {
                increment(&mut fixture.counts.write)
            }
            Some(FragmentAdmission::Read(plan)) => {
                increment(&mut fixture.counts.worker_queued);
                return PayloadDisposition::Read(plan);
            }
            _ => increment(&mut fixture.counts.denied),
        }
        PayloadDisposition::Consumed
    }
    fn admit_fragment(
        fixture: &mut State,
        service: &CenteralService,
        state: &ServiceState,
        session: &SessionRecord,
        peer: [u8; 32],
        bytes: &[u8],
    ) -> Option<FragmentAdmission> {
        // Take first; any refused fragment retires this exact one-shot test
        // ticket. Cannot reacquire by asking for a previously persisted row.
        let mut ticket = fixture.pending.remove(&session.id)?;
        let owner = fixture.owner.as_ref()?;
        let route = route_observation(service, state, session, peer, owner)?;
        if ticket.owner_epoch != owner.review.owner.owner_epoch
            || ticket.session_id != session.id
            || ticket.session_created_at != session.created_at
            || ticket.generation != route.context.peer_transport_generation
            || ticket.started.elapsed() > REQUEST_TIME
            || bytes.is_empty()
            || bytes.len() > FRAME_MAX + 4 - ticket.bytes.len()
        {
            return None;
        }
        ticket.bytes.extend_from_slice(bytes);
        let Some(header) = ticket.bytes.first_chunk::<4>() else {
            fixture.pending.insert(session.id.clone(), ticket);
            return Some(FragmentAdmission::Partial);
        };
        let size = u32::from_be_bytes(*header) as usize;
        if !(1..=FRAME_MAX).contains(&size) || ticket.bytes.len() > size + 4 {
            return None;
        }
        if ticket.bytes.len() < size + 4 {
            fixture.pending.insert(session.id.clone(), ticket);
            return Some(FragmentAdmission::Partial);
        }
        let (request, range) = owner.root.resolve(&ticket.bytes[4..])?;
        let observation = HostObservation {
            route,
            retained_root: owner.root.root_binding.clone(),
            applied_export_revision: owner.review.revision,
            backend_allowed: mode_caps(owner.mode),
        };
        let permit = admit_host(&owner.review, &observation, &request).ok()?;
        if owner.mode == Mode::ReadWorker {
            // Transfer original nonclone permit and retained descriptor owner;
            // actual dispatch occurs only after outer ServiceState lock drops.
            return Some(FragmentAdmission::Read(ReadPlan {
                root: owner.root.clone(),
                review: owner.review.clone(),
                observation,
                request,
                permit,
                peer,
                range: range?,
            }));
        }
        // State+fixture lock still held; re-observe exact live route for final
        // admission, then marker closure ONLY. Even test-owned FD I/O belongs
        // outside these locks with actual worker/retirement ownership.
        let current = HostObservation {
            route: route_observation(service, state, session, peer, owner)?,
            retained_root: owner.root.root_binding.clone(),
            applied_export_revision: owner.review.revision,
            backend_allowed: observation.backend_allowed.clone(),
        };
        permit
            .before_host_effect(&owner.review, &current, &request, || {
                FragmentAdmission::Marker(request.operation)
            })
            .ok()
    }
}

#[cfg(test)]
mod paired_tests {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::Client;
    use std::io::Write;

    fn fail(_: impl std::fmt::Debug) -> String {
        "owned folder ingress operation failed".into()
    }
    fn check(ok: bool) -> Result<(), String> {
        if ok {
            Ok(())
        } else {
            Err("owned folder ingress assertion failed".into())
        }
    }
    async fn wait_counts(
        service: &CenteralService,
        pred: impl Fn(Counts) -> bool,
    ) -> Result<(), String> {
        loop {
            if pred(service.legacy_folder_ingress.counts()?) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    fn frame(raw: &[u8]) -> Vec<u8> {
        let mut data = (raw.len() as u32).to_be_bytes().to_vec();
        data.extend_from_slice(raw);
        data
    }
    async fn fresh_session(
        host: &Client,
        remote: &Client,
        device: &str,
    ) -> Result<SessionWriteContext, String> {
        let session = remote
            .open_session(
                Target::Device {
                    device_id: device.into(),
                },
                PROTOCOL,
                SessionTransport::ReliableStream,
                BTreeMap::new(),
            )
            .await
            .map_err(fail)?;
        eprintln!("owned folder fresh session: opened");
        loop {
            if host.session_peer(&session.id).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        eprintln!("owned folder fresh session: host peer visible");
        host.accept_session(&session.id).await.map_err(fail)?;
        eprintln!("owned folder fresh session: accepted");
        loop {
            if let Some(current) = remote.current_session(&session.id).await.map_err(fail)?
                && current.status == SessionStatus::Open
            {
                eprintln!("owned folder fresh session: remote open");
                return remote
                    .session_write_context(&session.id)
                    .await
                    .map_err(fail);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    async fn assert_no_matching_payload(
        client: &Client,
        matching: impl Fn(&Event) -> bool,
    ) -> Result<(), String> {
        let mut cursor = 0;
        // Finite owned fixture, fail closed instead of silently truncating
        // evidence when additional enrollment/session events exceed one page.
        for _ in 0..64 {
            let rows = client.poll_events(cursor, 128).await.map_err(fail)?;
            if rows.is_empty() {
                return Ok(());
            }
            for row in &rows {
                check(row.sequence > cursor && !matching(&row.event))?;
                cursor = row.sequence;
            }
        }
        Err("owned payload evidence pagination exceeded".into())
    }
    async fn assert_no_generic_payload(host: &Client) -> Result<(), String> {
        assert_no_matching_payload(host, |e| {
            matches!(e, Event::SessionData { .. } | Event::SessionDatagram { .. })
        })
        .await
    }
    async fn send_one(
        service: &CenteralService,
        host: &Client,
        remote: &Client,
        device: &str,
        raw: &[u8],
        counter: impl Fn(Counts) -> u64,
    ) -> Result<(), String> {
        let before = counter(service.legacy_folder_ingress.counts()?);
        let context = fresh_session(host, remote, device).await?;
        remote
            .session_write_if_current(context.clone(), frame(raw))
            .await
            .map_err(fail)?;
        wait_counts(service, |n| counter(n) == before + 1).await?;
        assert_no_generic_payload(host).await?;
        remote
            .close_session(&context.session_id)
            .await
            .map_err(fail)?;
        Ok(())
    }

    // An account-synchronized registration is one durable revision, not
    // two independent approvals of an equal-looking AppRecord. Register
    // once on the actual host, await the pinned remote's matching actual
    // replicated binding while verifying host unchanged, BEFORE selecting
    // a root or creating any session. No post-request reselection.
    async fn register_once_and_converge(
        service: &CenteralService,
        host: &Client,
        remote: &Client,
        title: &str,
    ) -> Result<(), String> {
        host.register_app(title, vec![PROTOCOL.into()])
            .await
            .map_err(fail)?;
        let expected = {
            let native = service.state.lock().await;
            service
                .app_registration_binding(&native, APP)
                .map_err(fail)?
                .ok_or("host registration missing")?
        };
        check(
            expected.app.display_name == title
                && expected.app.protocols == vec![PROTOCOL.to_owned()],
        )?;
        loop {
            let current = {
                let native = service.state.lock().await;
                service
                    .app_registration_binding(&native, APP)
                    .map_err(fail)?
            };
            check(current.as_ref() == Some(&expected))?;
            if let Some(binding) = remote.app_registration_binding().await.map_err(fail)?
                && binding.account_public_key == expected.account_public_key
                && binding.app == expected.app
                && binding.registration_revision == expected.registration_revision
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        eprintln!("owned legacy fixture: single original registration converged");
        Ok(())
    }

    async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
        eprintln!("owned legacy marker: pair setup begin");
        pair.setup().await?;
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
        register_once_and_converge(&service, &host, &remote, "owned folder ingress").await?;
        // New unique private owned directory, one regular fixture item. No
        // product output, account data, external endpoint, or caller pathname.
        eprintln!("owned legacy marker: registrations complete");
        let dir = pair.pair().root().join("owned-legacy-ingress");
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(fail)?;
        {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dir.join("fixture.bin"))
                .map_err(fail)?;
            file.write_all(b"original fixture").map_err(fail)?;
        }
        service
            .legacy_folder_ingress
            .select(
                &service,
                peer,
                RootFixture::open_owned(&dir, &local.device_id)?,
            )
            .await?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"roots"}"#,
            |n| n.discover,
        )
        .await?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"read","id":"file-1","offset":0,"length":4}"#,
            |n| n.read,
        )
        .await?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"write","id":"file-1","offset":0,"hex":"aa"}"#,
            |n| n.write,
        )
        .await?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"delete","id":"file-1"}"#,
            |n| n.denied,
        )
        .await?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"trash","id":"file-1"}"#,
            |n| n.denied,
        )
        .await?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"read","id":"other-root","offset":0,"length":1}"#,
            |n| n.denied,
        )
        .await?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"read","id":"file-1","offset":0,"length":1,"root":"caller-supplied"}"#,
            |n| n.denied,
        )
        .await?;

        // Complete a genuinely fragmented frame only after actual selected
        // owner retires and is replaced, with the old session still open.
        // No re-admission at the same raw app/session endpoint.
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        let bytes = frame(br#"{"op":"write","id":"file-1","offset":0,"hex":"bb"}"#);
        let previous = service.legacy_folder_ingress.counts()?;
        remote
            .session_write_if_current(ctx.clone(), bytes[..3].to_vec())
            .await
            .map_err(fail)?;
        wait_counts(&service, |n| n.partial == previous.partial + 1).await?;
        service.legacy_folder_ingress.retire()?;
        service
            .legacy_folder_ingress
            .select(
                &service,
                peer,
                RootFixture::open_owned(&dir, &local.device_id)?,
            )
            .await?;
        remote
            .session_write_if_current(ctx.clone(), bytes[3..].to_vec())
            .await
            .map_err(fail)?;
        wait_counts(&service, |n| n.denied == previous.denied + 1).await?;
        check(service.legacy_folder_ingress.counts()?.write == previous.write)?;
        assert_no_generic_payload(&host).await?;
        remote.close_session(&ctx.session_id).await.map_err(fail)?;

        // Fresh actual session in new owner succeeds once, duplicate complete
        // frame on the same session does not enter the marker a second time.
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        let bytes = frame(br#"{"op":"read","id":"file-1","offset":0,"length":1}"#);
        let previous = service.legacy_folder_ingress.counts()?;
        remote
            .session_write_if_current(ctx.clone(), bytes.clone())
            .await
            .map_err(fail)?;
        wait_counts(&service, |n| n.read == previous.read + 1).await?;
        remote
            .session_write_if_current(ctx.clone(), bytes)
            .await
            .map_err(fail)?;
        wait_counts(&service, |n| n.denied == previous.denied + 1).await?;
        check(service.legacy_folder_ingress.counts()?.read == previous.read + 1)?;
        assert_no_generic_payload(&host).await?;
        remote.close_session(&ctx.session_id).await.map_err(fail)?;

        // Configure stays true after revoke, so fresh legacy raw sessions
        // cannot bypass typed owner into the generic event queue.
        service.legacy_folder_ingress.retire()?;
        send_one(
            &service,
            &host,
            &remote,
            &local.device_id,
            br#"{"op":"write","id":"file-1","offset":0,"hex":"cc"}"#,
            |n| n.denied,
        )
        .await?;
        let final_counts = service.legacy_folder_ingress.counts()?;
        check(
            final_counts.offered == 9
                && final_counts.discover == 1
                && final_counts.read == 2
                && final_counts.write == 1
                && final_counts.denied == 7
                && final_counts.partial == 1,
        )?;
        assert_no_generic_payload(&host).await?;
        // This is intentionally ONLY an admission-marker slice. The original
        // file remains unchanged even for admitted writes.
        check(std::fs::read(dir.join("fixture.bin")).map_err(fail)? == b"original fixture")?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "owned actual encrypted paired legacy folder ingress; coordinator dispatch only"]
    async fn actual_legacy_folder_ingress_captures_owned_route_and_no_generic_fallback() {
        let mut pair = OwnedMeshPair::new().expect("owned paired fixture");
        let dir = pair.pair().root().join("owned-legacy-ingress");
        let result = {
            let future = exercise(&mut pair);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(r) => r,
                    Err(_) => {
                        std::task::Poll::Ready(Err("owned folder ingress fixture panic".into()))
                    }
                }
            });
            tokio::time::timeout(Duration::from_secs(180), guarded).await
        };
        // Exact owned synthetic names only; no recursive removal. No FS
        // workers in this marker slice, descriptors release before cleanup.
        let release = pair
            .service(0)
            .ok()
            .map(|s| s.legacy_folder_ingress.release());
        let item_removed = std::fs::remove_file(dir.join("fixture.bin")).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        });
        let root_removed = std::fs::remove_dir(&dir).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        });
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned paired cleanup incomplete"
        );
        assert!(
            matches!(release, None | Some(Ok(()))) && item_removed.is_ok() && root_removed.is_ok(),
            "owned descriptor fixture cleanup incomplete"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned legacy folder ingress fixture failed"
        );
    }

    async fn exact_reply(remote: &Client, id: &str, expected: &[u8]) -> Result<(), String> {
        let mut bytes = Vec::new();
        let mut cursor = 0;
        loop {
            for row in remote
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await
                .map_err(fail)?
            {
                cursor = cursor.max(row.sequence);
                if let Event::SessionData {
                    session_id,
                    payload,
                } = row.event
                    && session_id == id
                {
                    bytes.extend(payload);
                    check(bytes.len() <= FRAME_MAX + 4)?;
                    if let Some(header) = bytes.first_chunk::<4>() {
                        let size = u32::from_be_bytes(*header) as usize;
                        check(size > 0 && size <= FRAME_MAX && bytes.len() <= size + 4)?;
                        if bytes.len() == size + 4 {
                            let parsed: serde_json::Value =
                                serde_json::from_slice(&bytes[4..]).map_err(fail)?;
                            return check(
                                parsed == serde_json::json!({"hex":hex::encode(expected)}),
                            );
                        }
                    }
                }
            }
        }
    }
    async fn no_replies(remote: &Client, ids: &[String]) -> Result<(), String> {
        assert_no_matching_payload(remote, |e| {
            matches!(e,
            Event::SessionData { session_id,.. } | Event::SessionDatagram { session_id,.. }
                if ids.contains(session_id))
        })
        .await
    }
    fn retained_root(
        service: &CenteralService,
    ) -> Result<Option<std::sync::Weak<RootFixture>>, String> {
        let state = service.legacy_folder_ingress.state.lock().map_err(fail)?;
        Ok(state.owner.as_ref().map(|o| Arc::downgrade(&o.root)))
    }
    // A genuinely current original grant is a necessary negative-control
    // precondition: a new app registration revision must not explain denial.
    async fn exact_review_current(
        service: &CenteralService,
        peer: [u8; 32],
    ) -> Result<(centeral_sdk::app_unregister::AppRegistrationBinding, u64), String> {
        let native = service.state.lock().await;
        let state = service.legacy_folder_ingress.state.lock().map_err(fail)?;
        let owner = state.owner.as_ref().ok_or("reviewed root owner missing")?;
        if owner.review.peer_device != hex::encode(peer)
            || !selected_current(service, &native, owner)
        {
            return Err("original reviewed owner changed".into());
        }
        let route = service
            .own_device_route(&native, peer)
            .ok_or("original reviewed live route missing")?;
        Ok((owner.review.owner.registration.clone(), route.generation))
    }
    async fn retire_join_release(service: &CenteralService) -> Result<(), String> {
        let original = retained_root(service)?;
        service.legacy_folder_ingress.retire()?;
        service.legacy_folder_ingress.join_read_worker().await?;
        service.legacy_folder_ingress.release()?;
        check(original.is_none_or(|weak| weak.upgrade().is_none()))
    }
    async fn close_if_open(remote: &Client, id: &str) -> Result<(), String> {
        if remote
            .current_session(id)
            .await
            .map_err(fail)?
            .is_some_and(|s| matches!(s.status, SessionStatus::Requested | SessionStatus::Open))
        {
            remote.close_session(id).await.map_err(fail)?;
        }
        Ok(())
    }
    async fn select_worker(
        service: &CenteralService,
        peer: [u8; 32],
        dir: &Path,
        host_device: &str,
    ) -> Result<(), String> {
        retire_join_release(service).await?;
        service
            .legacy_folder_ingress
            .select_read_worker(
                service,
                peer,
                RootFixture::open_read_owned(dir, host_device)?,
            )
            .await
    }
    async fn exercise_read_worker(pair: &mut OwnedMeshPair) -> Result<(), String> {
        eprintln!("owned read worker: begin");
        use worker::BarrierStage;
        const ORIGINAL: &[u8] = b"original worker fixture";
        const READ: &[u8] = br#"{"op":"read","id":"file-1","offset":2,"length":5}"#;
        pair.setup().await?;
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
        register_once_and_converge(&service, &host, &remote, "owned legacy read worker").await?;
        eprintln!("owned read worker: registrations complete");
        let dir = pair.pair().root().join("owned-legacy-read-worker");
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(fail)?;
        {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dir.join("fixture.bin"))
                .map_err(fail)?;
            file.write_all(ORIGINAL).map_err(fail)?;
        }
        select_worker(&service, peer, &dir, &local.device_id).await?;
        let original_review = exact_review_current(&service, peer).await.ok();
        eprintln!("owned read worker: selection complete current={}", original_review.is_some());
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        let after_session = exact_review_current(&service, peer).await.ok();
        eprintln!("owned read worker: fresh session ready current={} same_review={}",after_session.is_some(),original_review.is_some()&&original_review==after_session);
        remote
            .session_write_if_current(ctx.clone(), frame(READ))
            .await
            .map_err(fail)?;
        let after_write = exact_review_current(&service, peer).await.ok();
        eprintln!("owned read worker: write acknowledged current={} same_review={} counters={:?}",after_write.is_some(),original_review.is_some()&&original_review==after_write,service.legacy_folder_ingress.counts());
        exact_reply(&remote, &ctx.session_id, &ORIGINAL[2..7]).await?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let counts = service.legacy_folder_ingress.counts()?;
        check(
            counts.worker_queued == 1
                && counts.io_entered == 1
                && counts.read_completed == 1
                && counts.replied == 1,
        )?;
        close_if_open(&remote, &ctx.session_id).await?;

        eprintln!("owned read worker: first exact reply passed");
        // Worker mode explicitly rejects every write effect, even though
        // previous independent marker mode could record Write admission.
        let mut denied_ids = Vec::new();
        for raw in [
            br#"{"op":"write","id":"file-1","offset":0,"hex":"aa"}"#.as_slice(),
            br#"{"op":"delete","id":"file-1"}"#.as_slice(),
            br#"{"op":"trash","id":"file-1"}"#.as_slice(),
        ] {
            let expected = service.legacy_folder_ingress.counts()?.denied + 1;
            let ctx = fresh_session(&host, &remote, &local.device_id).await?;
            remote
                .session_write_if_current(ctx.clone(), frame(raw))
                .await
                .map_err(fail)?;
            wait_counts(&service, |n| n.denied == expected).await?;
            denied_ids.push(ctx.session_id.clone());
            close_if_open(&remote, &ctx.session_id).await?;
        }
        check(service.legacy_folder_ingress.counts()?.io_entered == 1)?;

        eprintln!("owned read worker: mutation denials passed");
        // Retire exact owner BEFORE actual descriptor-read admission.
        select_worker(&service, peer, &dir, &local.device_id).await?;
        let (ready, go) = service
            .legacy_folder_ingress
            .arm_read_barrier(BarrierStage::BeforeEffect)?;
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(ctx.clone(), frame(READ))
            .await
            .map_err(fail)?;
        ready.await.map_err(fail)?;
        service.legacy_folder_ingress.retire()?;
        go.send(()).map_err(fail)?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let counts = service.legacy_folder_ingress.counts()?;
        check(counts.worker_denied == 1 && counts.io_entered == 1 && counts.replied == 1)?;
        denied_ids.push(ctx.session_id.clone());
        close_if_open(&remote, &ctx.session_id).await?;

        eprintln!("owned read worker: before-effect retirement passed");
        // Actual owned name replacement, with original descriptor still open.
        // Actor compares current named binding and version and refuses. Both
        // synthetic files recovered/cleaned by this coordinator only.
        select_worker(&service, peer, &dir, &local.device_id).await?;
        let (ready, go) = service
            .legacy_folder_ingress
            .arm_read_barrier(BarrierStage::BeforeEffect)?;
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(ctx.clone(), frame(READ))
            .await
            .map_err(fail)?;
        ready.await.map_err(fail)?;
        check(!dir.join("original.bin").exists())?;
        std::fs::rename(dir.join("fixture.bin"), dir.join("original.bin")).map_err(fail)?;
        {
            let mut replacement = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dir.join("fixture.bin"))
                .map_err(fail)?;
            replacement
                .write_all(b"replacement fixture")
                .map_err(fail)?;
        }
        go.send(()).map_err(fail)?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let counts = service.legacy_folder_ingress.counts()?;
        check(counts.io_entered == 2 && counts.read_failed == 1 && counts.replied == 1)?;
        check(std::fs::read(dir.join("original.bin")).map_err(fail)? == ORIGINAL)?;
        check(std::fs::read(dir.join("fixture.bin")).map_err(fail)? == b"replacement fixture")?;
        service.legacy_folder_ingress.retire()?;
        std::fs::remove_file(dir.join("fixture.bin")).map_err(fail)?;
        std::fs::rename(dir.join("original.bin"), dir.join("fixture.bin")).map_err(fail)?;
        denied_ids.push(ctx.session_id.clone());
        close_if_open(&remote, &ctx.session_id).await?;

        eprintln!("owned read worker: name replacement denied");
        // Actual read completed; exact current owner retires AFTER reply
        // reservation but BEFORE generation-bound native queue commit.
        select_worker(&service, peer, &dir, &local.device_id).await?;
        let (ready, go) = service
            .legacy_folder_ingress
            .arm_read_barrier(BarrierStage::BeforeReplyCommit)?;
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(ctx.clone(), frame(READ))
            .await
            .map_err(fail)?;
        ready.await.map_err(fail)?;
        check(service.legacy_folder_ingress.counts()?.read_completed == 2)?;
        service.legacy_folder_ingress.retire()?;
        go.send(()).map_err(fail)?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let counts = service.legacy_folder_ingress.counts()?;
        check(counts.io_entered == 3 && counts.reply_denied == 1 && counts.replied == 1)?;
        denied_ids.push(ctx.session_id.clone());
        close_if_open(&remote, &ctx.session_id).await?;

        eprintln!("owned read worker: stale reply denied");
        // Actual authenticated generation replacement before effect admission:
        // use the existing owned two-swarm replacement helper, not a fake
        // context. Original service clone/held permit cannot retarget.
        select_worker(&service, peer, &dir, &local.device_id).await?;
        let old_gen = {
            let native = service.state.lock().await;
            service
                .own_device_route(&native, peer)
                .ok_or("old owned route missing")?
                .generation
        };
        let (ready, go) = service
            .legacy_folder_ingress
            .arm_read_barrier(BarrierStage::BeforeEffect)?;
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(ctx.clone(), frame(READ))
            .await
            .map_err(fail)?;
        ready.await.map_err(fail)?;
        pair.replace_keyboard_test_transport().await?;
        loop {
            let changed = {
                let native = service.state.lock().await;
                service
                    .own_device_route(&native, peer)
                    .is_some_and(|r| r.generation != old_gen)
            };
            if changed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        go.send(()).map_err(fail)?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let counts = service.legacy_folder_ingress.counts()?;
        check(counts.worker_denied == 2 && counts.io_entered == 3 && counts.replied == 1)?;
        denied_ids.push(ctx.session_id.clone());
        close_if_open(&remote, &ctx.session_id).await?;

        eprintln!("owned read worker: stale generation denied");
        // New separately selected current owner+session on new generation.
        select_worker(&service, peer, &dir, &local.device_id).await?;
        let ctx = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(ctx.clone(), frame(READ))
            .await
            .map_err(fail)?;
        exact_reply(&remote, &ctx.session_id, &ORIGINAL[2..7]).await?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let counts = service.legacy_folder_ingress.counts()?;
        check(
            counts.worker_queued == 6
                && counts.worker_denied == 2
                && counts.io_entered == 4
                && counts.read_failed == 1
                && counts.read_completed == 3
                && counts.reply_denied == 1
                && counts.replied == 2
                && counts.denied == 3
                && counts.write == 0,
        )?;
        no_replies(&remote, &denied_ids).await?;
        assert_no_generic_payload(&host).await?;
        close_if_open(&remote, &ctx.session_id).await?;

        eprintln!("owned read worker: new reviewed generation read passed");
        // A newly auto-enrolled same-account transport is truly linked and
        // can establish this application's generic reliable session, but
        // must not inherit this *different* peer's exact reviewed root.
        let original_review_root = retained_root(&service)?.ok_or("reviewed root missing")?;
        let original_review = exact_review_current(&service, peer).await?;
        let original_registration = &original_review.0;
        let third = pair.add_auto_enrolled_folder_test_peer().await?;
        eprintln!("owned read worker: new encrypted peer ready");
        check(third != peer)?;
        let newcomer = pair
            .pair()
            .client(2, APP)
            .await?
            .pin_provider_generation()
            .await
            .map_err(fail)?;
        // No RegisterApp mutation: a different name creates a synchronized
        // account-wide registration revision and correctly retires the old
        // owner. Instead await the existing exact account-owned app record.
        // Provider-instance identity is intentionally local to its provider;
        // compare the actual replicated app, account and durable revision.
        loop {
            check(exact_review_current(&service, peer).await? == original_review)?;
            if let Some(binding) = newcomer.app_registration_binding().await.map_err(fail)?
                && binding.account_public_key == original_registration.account_public_key
                && binding.app == original_registration.app
                && binding.registration_revision == original_registration.registration_revision
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        eprintln!("owned read worker: original review and replicated registration current");
        let before = service.legacy_folder_ingress.counts()?;
        let foreign = fresh_session(&host, &newcomer, &local.device_id).await?;
        check(exact_review_current(&service, peer).await? == original_review)?;
        newcomer
            .session_write_if_current(foreign.clone(), frame(READ))
            .await
            .map_err(fail)?;
        wait_counts(&service, |n| n.denied == before.denied + 1).await?;
        let after = service.legacy_folder_ingress.counts()?;
        check(exact_review_current(&service, peer).await? == original_review)?;
        check(
            after.offered == before.offered
                && after.worker_queued == before.worker_queued
                && after.io_entered == before.io_entered
                && after.replied == before.replied,
        )?;
        no_replies(&newcomer, &[foreign.session_id.clone()]).await?;
        assert_no_generic_payload(&host).await?;
        close_if_open(&newcomer, &foreign.session_id).await?;
        eprintln!("owned read worker: unrelated peer denied");
        // The reviewed peer can still perform its exact original effect;
        // denial must not be explained by indiscriminate disabling.
        let lawful = fresh_session(&host, &remote, &local.device_id).await?;
        check(exact_review_current(&service, peer).await? == original_review)?;
        remote
            .session_write_if_current(lawful.clone(), frame(READ))
            .await
            .map_err(fail)?;
        exact_reply(&remote, &lawful.session_id, &ORIGINAL[2..7]).await?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let final_counts = service.legacy_folder_ingress.counts()?;
        check(
            final_counts.replied == before.replied + 1
                && final_counts.io_entered == before.io_entered + 1
                && final_counts.write == 0,
        )?;
        close_if_open(&remote, &lawful.session_id).await?;
        check(original_review_root.upgrade().is_some())?;
        eprintln!("owned read worker: original reviewed peer read passed");
        retire_join_release(&service).await?;
        check(original_review_root.upgrade().is_none())?;
        let bytes = std::fs::read(dir.join("fixture.bin")).map_err(fail)?;
        check(bytes == ORIGINAL && sha2::Sha256::digest(&bytes) == sha2::Sha256::digest(ORIGINAL))?;
        Ok(())
    }

    async fn exercise_registration_retirement(pair: &mut OwnedMeshPair) -> Result<(), String> {
        const ORIGINAL: &[u8] = b"owned registration retirement fixture";
        const READ: &[u8] = br#"{"op":"read","id":"file-1","offset":2,"length":5}"#;
        pair.setup().await?;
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
        register_once_and_converge(&service, &host, &remote, "owned original registration").await?;
        let dir = pair
            .pair()
            .root()
            .join("owned-legacy-registration-retirement");
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(fail)?;
        {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dir.join("fixture.bin"))
                .map_err(fail)?;
            file.write_all(ORIGINAL).map_err(fail)?;
        }
        select_worker(&service, peer, &dir, &local.device_id).await?;
        let (original_owner, original_pairing, original_gen) = {
            let native = service.state.lock().await;
            let state = service.legacy_folder_ingress.state.lock().map_err(fail)?;
            let owner = state
                .owner
                .as_ref()
                .ok_or("original reviewed owner missing")?;
            check(selected_current(&service, &native, owner))?;
            let generation = service
                .own_device_route(&native, peer)
                .ok_or("original reviewed route missing")?
                .generation;
            (
                owner.review.owner.clone(),
                owner.pairing_epoch.clone(),
                generation,
            )
        };
        let first = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(first.clone(), frame(READ))
            .await
            .map_err(fail)?;
        exact_reply(&remote, &first.session_id, &ORIGINAL[2..7]).await?;
        service.legacy_folder_ingress.join_read_worker().await?;
        close_if_open(&remote, &first.session_id).await?;

        // Deliberate actual second registration, not an inferred race.
        // This modifies account-wide AppRecord and registration revision.
        // The original reviewed root must be retired, NOT silently refreshed.
        remote
            .register_app("owned changed registration", vec![PROTOCOL.into()])
            .await
            .map_err(fail)?;
        let changed = remote
            .app_registration_binding()
            .await
            .map_err(fail)?
            .ok_or("changed remote registration missing")?;
        check(
            changed.app.display_name == "owned changed registration"
                && changed.app != original_owner.registration.app
                && changed.registration_revision
                    != original_owner.registration.registration_revision,
        )?;
        loop {
            let native = service.state.lock().await;
            let seen = service
                .app_registration_binding(&native, APP)
                .map_err(fail)?;
            if seen.as_ref().is_some_and(|r| {
                r.account_public_key == changed.account_public_key
                    && r.app == changed.app
                    && r.registration_revision == changed.registration_revision
            }) {
                break;
            }
            drop(native);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        {
            let native = service.state.lock().await;
            let state = service.legacy_folder_ingress.state.lock().map_err(fail)?;
            let owner = state.owner.as_ref().ok_or("old reviewed owner missing")?;
            let observed = owner_stamp(&service, &native, &original_owner.owner_epoch)
                .ok_or("current owner stamp absent")?;
            let route = service
                .own_device_route(&native, peer)
                .ok_or("old reviewed peer route missing")?;
            let same_account = observed.account == original_owner.account;
            let same_device = observed.local_device == original_owner.local_device;
            let same_provider_instance = observed.registration.provider_instance
                == original_owner.registration.provider_instance;
            let same_session_generation =
                observed.session_generation == original_owner.session_generation;
            let same_pairing_epoch = native.pairing_owner_generation == original_pairing;
            let same_transport_generation = route.generation == original_gen;
            let same_app_record = observed.registration.app == original_owner.registration.app;
            let same_registration_revision = observed.registration.registration_revision
                == original_owner.registration.registration_revision;
            let current = selected_current(&service, &native, owner);
            eprintln!(
                "owned explicit registration change: account={same_account} device={same_device} provider={same_provider_instance} session_gen={same_session_generation} pairing={same_pairing_epoch} transport_gen={same_transport_generation} app_record={same_app_record} registration_revision={same_registration_revision} selected_current={current}"
            );
            check(
                same_account
                    && same_device
                    && same_provider_instance
                    && same_session_generation
                    && same_pairing_epoch
                    && same_transport_generation
                    && !same_app_record
                    && !same_registration_revision
                    && !current
                    && owner.review.owner == original_owner,
            )?;
        }
        let old_root = retained_root(&service)?.ok_or("old reviewed root absent")?;
        let before = service.legacy_folder_ingress.counts()?;
        let stale = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(stale.clone(), frame(READ))
            .await
            .map_err(fail)?;
        wait_counts(&service, |n| n.denied == before.denied + 1).await?;
        let after = service.legacy_folder_ingress.counts()?;
        check(
            after.offered == before.offered
                && after.worker_queued == before.worker_queued
                && after.io_entered == before.io_entered
                && after.replied == before.replied,
        )?;
        no_replies(&remote, &[stale.session_id.clone()]).await?;
        assert_no_generic_payload(&host).await?;
        close_if_open(&remote, &stale.session_id).await?;

        // Separate explicit review AFTER exact stale operation has been
        // denied and closed, not a reselect to make that request succeed.
        select_worker(&service, peer, &dir, &local.device_id).await?;
        check(old_root.upgrade().is_none())?;
        {
            let native = service.state.lock().await;
            let state = service.legacy_folder_ingress.state.lock().map_err(fail)?;
            let owner = state.owner.as_ref().ok_or("new reviewed owner missing")?;
            check(
                selected_current(&service, &native, owner)
                    && owner.review.owner.owner_epoch != original_owner.owner_epoch
                    && owner.review.owner.registration.app == changed.app
                    && owner.review.owner.registration.registration_revision
                        == changed.registration_revision,
            )?;
        }
        let fresh = fresh_session(&host, &remote, &local.device_id).await?;
        remote
            .session_write_if_current(fresh.clone(), frame(READ))
            .await
            .map_err(fail)?;
        exact_reply(&remote, &fresh.session_id, &ORIGINAL[2..7]).await?;
        service.legacy_folder_ingress.join_read_worker().await?;
        let final_counts = service.legacy_folder_ingress.counts()?;
        check(
            final_counts.replied == 2
                && final_counts.denied == 1
                && final_counts.io_entered == 2
                && final_counts.write == 0,
        )?;
        close_if_open(&remote, &fresh.session_id).await?;
        assert_no_generic_payload(&host).await?;
        retire_join_release(&service).await?;
        check(std::fs::read(dir.join("fixture.bin")).map_err(fail)? == ORIGINAL)?;
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "owned actual paired explicit registration revision retirement; coordinator dispatch only"]
    async fn actual_legacy_registration_revision_change_retires_original_review() {
        let mut pair = OwnedMeshPair::new().expect("owned paired fixture");
        let dir = pair
            .pair()
            .root()
            .join("owned-legacy-registration-retirement");
        let result = {
            let future = exercise_registration_retirement(&mut pair);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(r) => r,
                    Err(_) => {
                        std::task::Poll::Ready(Err("owned registration fixture panic".into()))
                    }
                }
            });
            tokio::time::timeout(Duration::from_secs(180), guarded).await
        };
        let owners = async {
            if let Ok(service) = pair.service(0) {
                retire_join_release(&service).await?;
            }
            std::fs::remove_file(dir.join("fixture.bin"))
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .map_err(fail)?;
            std::fs::remove_dir(&dir)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .map_err(fail)
        };
        let owned = tokio::time::timeout(Duration::from_secs(30), owners).await;
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned registration pair cleanup incomplete"
        );
        assert!(
            matches!(owned, Ok(Ok(()))),
            "owned registration descriptor cleanup incomplete"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned registration revision retirement failed"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "owned actual paired legacy read worker and generation/reply fence; coordinator dispatch only"]
    async fn actual_legacy_descriptor_read_and_guarded_reply_no_write_effect() {
        let mut pair = OwnedMeshPair::new().expect("owned paired fixture");
        let dir = pair.pair().root().join("owned-legacy-read-worker");
        let result = {
            let future = exercise_read_worker(&mut pair);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(r) => r,
                    Err(_) => std::task::Poll::Ready(Err("owned read fixture panic".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(180), guarded).await
        };
        // Retire admission and join the retained actual worker before closing
        // descriptors or removing the exact owned synthetic file names.
        let owners = async {
            if let Ok(service) = pair.service(0) {
                eprintln!(
                    "owned read worker pre-retirement counters: {:?}",
                    service.legacy_folder_ingress.counts()
                );
                retire_join_release(&service).await?;
            }
            for path in [dir.join("fixture.bin"), dir.join("original.bin")] {
                std::fs::remove_file(path)
                    .or_else(|e| {
                        if e.kind() == std::io::ErrorKind::NotFound {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })
                    .map_err(fail)?;
            }
            std::fs::remove_dir(&dir)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
                .map_err(fail)?;
            Ok::<(), String>(())
        };
        let owned = tokio::time::timeout(Duration::from_secs(30), owners).await;
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(owned, Ok(Ok(()))),
            "owned read worker/descriptor cleanup incomplete"
        );
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned paired cleanup incomplete"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned legacy read worker fixture failed"
        );
    }
}
