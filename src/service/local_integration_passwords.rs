//! Native-only typed historical MyPass login broker foundation.
//! No external Request, Binder, provisioning or transport entry point here.
//! A future owner-retained service path must use the exact conditional
//! storage admission described in the separate integration plan.
use super::*;
use centeral_core::kv::Revision;
use centeral_sdk::conditional_kv::{KvMutationTarget, MAX_VALUE_BYTES};
use centeral_sdk::protocol::{ACCOUNT_ONLY_RESOURCE_SCOPE_KEY, ACCOUNT_ONLY_RESOURCE_SCOPE_V1};
use std::io::{Read, Write};
use std::sync::Weak;

const PACKAGE: &str = "app.itsmesamey.mypass";
const SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
const WIRE_APP: &str = "org.smallthingz.mypass";
const RESOURCE: &str = "account-only-v1:mypass.logins.v1";
// In an exclusive typed grant this marks reviewed roster membership, not
// a network protocol. Generic bootstrap/dispatch must deny this scope.
const REVIEW_PROTOCOL: &str = "mypass.logins.v1";
const MAX_DEVICES: usize = 128;
const MAX_SNAPSHOT: usize = 32 * 1024 * 1024;

pub(super) fn valid_principal(p: &LocalPackagePrincipal) -> bool {
    p.valid() && p.package_name == PACKAGE && p.signer_sha256.as_slice() == [SIGNER]
}

pub(super) fn scoped(policy: &LocalIntegrationPolicy) -> bool {
    policy
        .scopes
        .contains(&LocalIntegrationScope::PasswordsSync)
        || policy
            .scopes
            .contains(&LocalIntegrationScope::PasswordsLocalResume)
}

/// Apply only at external Android package bootstrap/request/apply boundaries;
/// trusted desktop Client(WIRE_APP) and the verified in-process typed broker
/// retain their historical identity. No installed Android package may claim
/// the desktop wire namespace merely by choosing an equal package name.
pub(super) fn reserved_wire_namespace(package: &str) -> bool {
    package == WIRE_APP
}

/// The dedicated principal must not reach raw .ipc resource/session/bootstrap
/// operations, including the account-private fast path before policy dispatch.
pub(super) fn requires_typed_package(package: &str) -> bool {
    matches!(package, PACKAGE | "dev.mypass") || reserved_wire_namespace(package)
}

pub(super) fn has_review_marker(policy: &LocalIntegrationPolicy) -> bool {
    policy.connection_rules.iter().any(|rule| {
        rule.protocols
            .iter()
            .any(|protocol| protocol == REVIEW_PROTOCOL)
    })
}

fn reviewed_peers(policy: &LocalIntegrationPolicy) -> Option<BTreeSet<String>> {
    let mut peers = BTreeSet::new();
    for rule in &policy.connection_rules {
        let Target::Device { device_id } = &rule.target else {
            return None;
        };
        if !hex(device_id, 64)
            || !rule.allow_outgoing
            || rule.allow_incoming
            || rule.protocols.len() != 1
            || rule.protocols[0] != REVIEW_PROTOCOL
            || !rule.tunnel_ids.is_empty()
            || !peers.insert(device_id.clone())
        {
            return None;
        }
    }
    (peers.len() < MAX_DEVICES).then_some(peers)
}

/// The native package-policy validator must invoke this for either dedicated
/// scope. The two independently reviewed bits may coexist but no generic
/// authority, arbitrary resource, publication, person or group may coexist.
pub(super) fn valid_policy(policy: &LocalIntegrationPolicy) -> bool {
    use LocalIntegrationScope as S;
    if policy.schema_version != 3
        || policy.status != LocalPolicyStatus::Active
        || policy.package_name != PACKAGE
        || policy.signer_sha256.as_slice() != [SIGNER]
        || !scoped(policy)
        || policy
            .scopes
            .iter()
            .any(|s| !matches!(s, S::PasswordsSync | S::PasswordsLocalResume))
        || !policy.publication_rules.is_empty()
        || !policy.sharing_approvals.is_empty()
    {
        return false;
    }
    if policy.scopes.contains(&S::PasswordsSync) {
        matches!(policy.resources.as_slice(), [r]
            if r.resource_id == RESOURCE
                && hex(&r.expected_public_key, 64)
                && r.read && r.write && !r.share)
            && reviewed_peers(policy).is_some()
    } else {
        policy.resources.is_empty() && policy.connection_rules.is_empty()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Roster {
    account: String,
    local: String,
    active: BTreeSet<String>,
}

impl Roster {
    fn new(account: &str, local: &str, devices: &[DeviceRecord]) -> Result<Self, String> {
        let mut seen = BTreeSet::new();
        let mut active = BTreeSet::new();
        let mut current = None;
        if !hex(account, 64) || !hex(local, 64) {
            return Err("invalid passwords account or device".into());
        }
        for d in devices {
            if !hex(&d.id, 64) || !seen.insert(d.id.as_str()) {
                return Err("invalid passwords roster".into());
            }
            if d.current && (d.revoked || current.replace(d.id.as_str()).is_some()) {
                return Err("invalid passwords writer".into());
            }
            if !d.revoked {
                active.insert(d.id.clone());
                if active.len() > MAX_DEVICES {
                    return Err("passwords roster exceeds bound".into());
                }
            }
        }
        if current != Some(local) || !active.contains(local) {
            return Err("passwords local writer unavailable".into());
        }
        Ok(Self {
            account: account.into(),
            local: local.into(),
            active,
        })
    }

    fn reviewed(&self, policy: &LocalIntegrationPolicy) -> bool {
        policy.account_id == self.account
            && reviewed_peers(policy).is_some_and(|reviewed| {
                !reviewed.contains(&self.local)
                    && reviewed.len() + 1 == self.active.len()
                    && reviewed.iter().all(|id| self.active.contains(id))
            })
    }
}

// Only the dedicated typed broker can create this binding. These fields are
// not deserializable from external JSON or reusable as a transport capability.
struct OwnerBinding {
    owner: Weak<Owner>,
    account: String,
    provider_generation: Arc<str>,
    principal: LocalPackagePrincipal,
    revision: u64,
}

impl OwnerBinding {
    fn same(&self, other: &Self) -> bool {
        self.owner.ptr_eq(&other.owner)
            && self.account == other.account
            && self.provider_generation == other.provider_generation
            && self.principal == other.principal
            && self.revision == other.revision
    }
}

// Reuse the original in-process package slot and exact principal/account
// admission used by other typed features. Hold it only for the synchronous
// validation/action; I/O awaits, socket reads and writes must never lock it.
fn with_owner<T>(
    service: &CenteralService,
    account: &str,
    scope: LocalIntegrationScope,
    action: impl FnOnce(OwnerBinding, &LocalIntegrationPolicy) -> Result<T, String>,
) -> Result<T, String> {
    let principal = service
        .local_package_principal
        .as_ref()
        .filter(|p| valid_principal(p))
        .ok_or("passwords package owner unavailable")?;
    let owner = service
        .local_package_owner
        .as_ref()
        .ok_or("passwords owner unavailable")?;
    let grant = active_package_grant(
        service,
        account,
        "passwords cleanup cannot authorize",
        "passwords grant changed",
        |policy| valid_policy(policy) && policy.scopes.contains(&scope),
    )?;
    let revision = grant.revision().ok_or("passwords grant unavailable")?;
    let result = action(
        OwnerBinding {
            owner: Arc::downgrade(owner),
            account: account.to_owned(),
            provider_generation: service.provider_write_generation.clone(),
            principal: principal.clone(),
            revision,
        },
        &owner.policy,
    );
    drop(grant);
    result
}

// Local resume is intentionally separate: this can only validate the local
// reviewed owner. It neither generates nor exports a screen key; the future
// Android lease must independently enforce real secure unlocked interactive
// device state and invalidate on screen/account/owner changes.
pub(super) struct ResumeBinding(OwnerBinding);
impl ResumeBinding {
    pub(super) fn capture(service: &CenteralService, state: &ServiceState) -> Result<Self, String> {
        with_owner(
            service,
            &state.local_public_key,
            LocalIntegrationScope::PasswordsLocalResume,
            |binding, _| Ok(Self(binding)),
        )
    }
    pub(super) fn with_current<T>(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        with_owner(
            service,
            &state.local_public_key,
            LocalIntegrationScope::PasswordsLocalResume,
            |binding, _| {
                if !self.0.same(&binding) {
                    return Err("passwords resume owner changed".into());
                }
                action()
            },
        )
    }
}

fn review_target_locked(
    service: &CenteralService,
    state: &ServiceState,
) -> Result<(Roster, KvMutationTarget), String> {
    let roster = Roster::new(
        &state.local_public_key,
        &state.current_device_id,
        &state.devices,
    )?;
    let mut resources = state
        .resources
        .iter()
        .filter(|r| r.key.app_id == WIRE_APP && r.key.resource_id == RESOURCE);
    let resource = resources
        .next()
        .ok_or("reviewed passwords resource missing")?;
    if resources.next().is_some()
        || state.pending_resource_deletions.contains(&resource.key)
        || resource
            .metadata
            .get(ACCOUNT_ONLY_RESOURCE_SCOPE_KEY)
            .map(String::as_str)
            != Some(ACCOUNT_ONLY_RESOURCE_SCOPE_V1)
    {
        return Err("reviewed passwords resource changed".into());
    }
    let owned = CenteralService::owned_resource_locked(
        state,
        WIRE_APP,
        RESOURCE,
        &[ResourceKind::KeyValue],
    )
    .map_err(|_| "passwords resource not locally owned")?;
    if &owned != resource || CenteralService::ensure_resource_write_locked(state, resource).is_err()
    {
        return Err("passwords resource rights changed".into());
    }
    let registration = service
        .app_registration_binding(state, WIRE_APP)
        .map_err(|_| "passwords registration unavailable")?
        .ok_or("passwords registration missing")?;
    if registration.account_public_key != roster.account {
        return Err("passwords registration account changed".into());
    }
    let target = KvMutationTarget {
        registration,
        resource: resource.clone(),
    };
    target
        .validate_for(WIRE_APP)
        .map_err(|_| "invalid passwords registration or resource")?;
    Ok((roster, target))
}

pub(super) fn validate_policy_review_locked(
    service: &CenteralService,
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
) -> Result<(), String> {
    if !policy
        .scopes
        .contains(&LocalIntegrationScope::PasswordsSync)
    {
        return Ok(());
    }
    if !valid_policy(policy) {
        return Err("invalid passwords review".into());
    }
    let (roster, target) = review_target_locked(service, state)?;
    if !roster.reviewed(policy)
        || target.resource.public_key != policy.resources[0].expected_public_key
    {
        return Err("passwords review changed".into());
    }
    Ok(())
}

/// Trusted internal settings UI only. Existing resource/roster metadata, never
/// storage values, keys, credentials, new registration or generic alias.
pub(super) fn review_metadata_locked(
    service: &CenteralService,
    state: &ServiceState,
) -> Result<serde_json::Value, String> {
    let (roster, target) = review_target_locked(service, state)?;
    let mut devices = state
        .devices
        .iter()
        .filter(|d| d.id != roster.local && roster.active.contains(&d.id))
        .map(|d| serde_json::json!({"id": d.id, "name": d.name, "platform": d.platform}))
        .collect::<Vec<_>>();
    devices.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(serde_json::json!({
        "account": roster.account,
        "local_device": roster.local,
        "resource_key": target.resource.public_key,
        "registration_revision": target.registration.registration_revision,
        "provider_instance": target.registration.provider_instance,
        "devices": devices,
    }))
}

struct Context {
    owner: OwnerBinding,
    roster: Roster,
    target: KvMutationTarget,
}
impl Context {
    fn capture_locked(
        service: &CenteralService,
        state: &ServiceState,
        owner: OwnerBinding,
        policy: &LocalIntegrationPolicy,
        expected: Option<&Self>,
    ) -> Result<Self, String> {
        let (roster, target) = review_target_locked(service, state)?;
        if !roster.reviewed(policy)
            || target.resource.public_key != policy.resources[0].expected_public_key
        {
            return Err("passwords linked devices or resource changed; review required".into());
        }
        let current = Self {
            owner,
            roster,
            target,
        };
        if let Some(expected) = expected {
            if !expected.owner.same(&current.owner)
                || expected.roster != current.roster
                || expected.target != current.target
            {
                return Err("passwords snapshot owner or target changed".into());
            }
        }
        Ok(current)
    }

    fn with_live<T>(
        service: &CenteralService,
        state: &ServiceState,
        expected: Option<&Self>,
        action: impl FnOnce(Self) -> Result<T, String>,
    ) -> Result<T, String> {
        with_owner(
            service,
            &state.local_public_key,
            LocalIntegrationScope::PasswordsSync,
            |owner, policy| {
                action(Self::capture_locked(
                    service, state, owner, policy, expected,
                )?)
            },
        )
    }
}

/// Existing typed permission/roster guard, no new authority and no
/// identity-derived or persisted wake secret. The platform holds this exact
/// subscription only while its verified install and FGS owner remain current.
pub struct PasswordsResourceWake {
    service: CenteralService,
    context: Context,
    subscription: resource_wake::ResourceWakeSubscription,
}
impl PasswordsResourceWake {
    pub(super) fn capture(service: CenteralService, state: &ServiceState) -> Result<Self, String> {
        let context = Context::with_live(&service, state, None, Ok)?;
        let subscription = service.local_integrations.resource_wake
            .subscribe(state, context.target.resource.clone(), true)?;
        Ok(Self { service, context, subscription })
    }
    pub async fn take_current(&self) -> Result<bool, String> {
        let state = self.service.state.lock().await;
        Context::with_live(&self.service, &state, Some(&self.context), |_| {
            Ok(self.subscription.take_current(&state))
        })
    }
}

// No Debug, JSON, copy or retained aggregate buffer of the opaque envelopes.
pub(super) struct SnapshotFrame {
    writer: String,
    value: Vec<u8>,
}
impl SnapshotFrame {
    /// Called by an owned bounded socket worker, never under state/owner locks.
    pub(super) fn write_to(&self, out: &mut impl Write) -> std::io::Result<()> {
        out.write_all(&(self.value.len() as u32).to_be_bytes())?;
        out.write_all(self.writer.as_bytes())?;
        out.write_all(&self.value)
    }
}

// A content hash alone cannot distinguish the same bytes written by a
// replacement writer or a different revision. An actual absent row differs
// from a tombstone; the typed route never recreates a tombstoned writer slot.
#[derive(Clone, PartialEq, Eq)]
enum WriterVersion {
    Absent,
    Present { revision: Revision, hash: String },
}
impl WriterVersion {
    fn has_hash(&self, hash: &str) -> bool {
        matches!(self,Self::Present {hash: previous,..} if previous==hash)
    }
}
struct WriterSnapshot {
    version: WriterVersion,
    value: Option<Vec<u8>>,
}

async fn read_writer_locked(
    service: &CenteralService,
    resource: &ResourceRecord,
    writer: &str,
    backends: &crate::backend::BackendWorker,
) -> Result<WriterSnapshot, String> {
    let Some(operation) = service
        .materialize_kv_entry_with_backend(resource, writer, backends)
        .await
        .map_err(|error| match error {
            KvEntryReadError::Storage(_) => "passwords writer storage unavailable",
            KvEntryReadError::Decode(_) => "invalid passwords writer history",
            KvEntryReadError::Changed => "passwords writer snapshot changed",
        })?
    else {
        return Ok(WriterSnapshot {
            version: WriterVersion::Absent,
            value: None,
        });
    };
    let expected = decode_public_key(writer).map_err(|_| "invalid passwords writer")?;
    if operation.revision.writer != expected {
        return Err("passwords writer slot has a different writer".into());
    }
    let value = operation
        .value
        .ok_or("passwords writer slot is tombstoned; review required")?;
    if value.is_empty() || value.len() > MAX_VALUE_BYTES {
        return Err("passwords writer value exceeds bound".into());
    }
    let hash = hex::encode(Sha256::digest(&value));
    Ok(WriterSnapshot {
        version: WriterVersion::Present {
            revision: operation.revision,
            hash,
        },
        value: Some(value),
    })
}

// Retain the resource incarnation in accepted backend reads even if the
// request future is cancelled. The original State guard remains in the
// typed task for the exact post-read owner check, not in the read worker.
fn read_backend(
    service: &CenteralService,
    lifecycle: &Arc<tokio::sync::OwnedMutexGuard<()>>,
) -> crate::backend::BackendWorker {
    let ownership: crate::backend::CompletionOwnership =
        Arc::new(StdMutex::new(Box::new(lifecycle.clone())));
    service.backends.with_completion_ownership(ownership)
}

#[derive(Default)]
struct Progress {
    seen: BTreeSet<String>,
    total: usize,
    prior_local: Option<WriterVersion>,
}
impl Progress {
    fn next<'a>(&self, roster: &'a Roster) -> Option<&'a str> {
        roster
            .active
            .iter()
            .find(|id| !self.seen.contains(*id))
            .map(String::as_str)
    }
    fn record(
        &mut self,
        roster: &Roster,
        writer: &str,
        snapshot: WriterSnapshot,
    ) -> Result<Option<SnapshotFrame>, String> {
        if self.next(roster) != Some(writer) {
            return Err("unexpected passwords writer".into());
        }
        let bytes = snapshot.value.as_ref().map_or(0, Vec::len);
        let total = self
            .total
            .checked_add(bytes)
            .ok_or("passwords snapshot overflow")?;
        if snapshot
            .value
            .as_ref()
            .is_some_and(|v| v.is_empty() || v.len() > MAX_VALUE_BYTES)
            || total > MAX_SNAPSHOT
            || match (&snapshot.value, &snapshot.version) {
                (Some(v), WriterVersion::Present { revision, hash }) => {
                    decode_public_key(writer).ok() != Some(revision.writer)
                        || !hex(hash, 64)
                        || hex::encode(Sha256::digest(v)) != *hash
                }
                (None, WriterVersion::Absent) => false,
                _ => true,
            }
        {
            return Err("invalid passwords snapshot value".into());
        }
        self.seen.insert(writer.into());
        self.total = total;
        if writer == roster.local {
            self.prior_local = Some(snapshot.version);
        }
        Ok(snapshot.value.map(|value| SnapshotFrame {
            writer: writer.into(),
            value,
        }))
    }

    fn finish(self, roster: &Roster) -> Result<WriterVersion, String> {
        if self.seen != roster.active {
            return Err("passwords snapshot incomplete".into());
        }
        self.prior_local
            .ok_or_else(|| "passwords local writer was not observed".into())
    }
}

pub(super) enum NextSnapshot {
    Complete,
    Missing,
    Frame(SnapshotFrame),
}

pub(super) struct Reading {
    context: Context,
    progress: Progress,
}
impl Reading {
    pub(super) fn start(service: &CenteralService, state: &ServiceState) -> Result<Self, String> {
        Context::with_live(service, state, None, |context| {
            Ok(Self {
                context,
                progress: Progress::default(),
            })
        })
    }
    pub(super) fn header(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<String, String> {
        Context::with_live(service, state, Some(&self.context), |current| {
            Ok(current.roster.local)
        })
    }
    // No caller-provided writer, value, digest or revision enters this path.
    // Derive the next exact route, then pin the resource and State through
    // the native materialized read and the live post-read grant check.
    pub(super) async fn read_next(
        &mut self,
        service: &CenteralService,
    ) -> Result<NextSnapshot, String> {
        let route = {
            let state = service.state.lock().await;
            Context::with_live(service, &state, Some(&self.context), |current| {
                Ok(self
                    .progress
                    .next(&current.roster)
                    .map(|writer| (current.target.resource, writer.to_owned())))
            })?
        };
        let Some((resource, writer)) = route else {
            return Ok(NextSnapshot::Complete);
        };
        let lifecycle = Arc::new(
            service
                .resource_lifecycle_lock(&storage_id(&resource.key))
                .lock_owned()
                .await,
        );
        let state = service.state.lock().await;
        Context::with_live(service, &state, Some(&self.context), |current| {
            if current.target.resource != resource
                || self.progress.next(&current.roster) != Some(writer.as_str())
            {
                return Err("passwords read target changed".into());
            }
            Ok(())
        })?;
        let backends = read_backend(service, &lifecycle);
        let snapshot = read_writer_locked(service, &resource, &writer, &backends).await?;
        drop(backends);
        Context::with_live(service, &state, Some(&self.context), |current| {
            Ok(
                match self.progress.record(&current.roster, &writer, snapshot)? {
                    Some(frame) => NextSnapshot::Frame(frame),
                    None => NextSnapshot::Missing,
                },
            )
        })
    }
    // The future socket owner must call under current State immediately
    // before emitting the terminator, and own cancellation of the write.
    pub(super) fn finish(
        self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> Result<AwaitingCommit, String> {
        Context::with_live(service, state, Some(&self.context), |current| {
            let previous = self.progress.finish(&current.roster)?;
            Ok(AwaitingCommit {
                context: current,
                previous,
            })
        })
    }
}
pub(super) struct AwaitingCommit {
    context: Context,
    previous: WriterVersion,
}

fn read_put(input: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut header = [0; 4];
    input
        .read_exact(&mut header)
        .map_err(|_| "passwords write length unavailable")?;
    let len = u32::from_be_bytes(header) as usize;
    if !(1..=MAX_VALUE_BYTES).contains(&len) {
        return Err("passwords write exceeds bound".into());
    }
    let mut value = vec![0; len];
    input
        .read_exact(&mut value)
        .map_err(|_| "passwords write truncated")?;
    // The legacy Android client keeps the full-duplex socket open while
    // waiting for the ACK. Do not wait for EOF here. The single-use lease
    // is consumed before reading; the worker closes after ACK and never
    // admits a second frame, regardless of any extra bytes.
    Ok(value)
}

impl AwaitingCommit {
    /// Only a bounded worker with a real deadline/retirement path may call this.
    /// Consume the original merge lease even if the socket read fails.
    pub(super) fn read_commit(self, input: &mut impl Read) -> Result<PreparedCommit, String> {
        let value = read_put(input)?;
        let hash = hex::encode(Sha256::digest(&value));
        Ok(PreparedCommit {
            context: self.context,
            previous: self.previous,
            value,
            hash,
        })
    }
}

// Non-cloneable, non-serializable one-shot local slot append. No delete,
// peer writer overwrite, arbitrary alias, external revision or raw Request.
pub(super) struct PreparedCommit {
    context: Context,
    previous: WriterVersion,
    value: Vec<u8>,
    hash: String,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum CommitOutcome {
    Applied,
    Unchanged,
    Rejected(String),
    Unknown,
}
struct Accepted {
    pending: crate::backend::PendingCompletionAppend,
    resource: ResourceRecord,
    mutation_id: String,
    block: Vec<u8>,
    expected: WriterVersion,
    roster: Roster,
    peers: Vec<PeerReplayRequest>,
}
enum Reservation {
    Unchanged,
    Accepted(Accepted),
}
#[cfg(test)]
type ReserveHook =
    Box<dyn FnOnce(&CenteralService) -> Vec<crate::backend::PreparedCompletionAppend> + Send>;

fn restore_sequence(map: &mut BTreeMap<String, u64>, storage: &str, previous: Option<u64>) {
    match previous {
        Some(value) => {
            map.insert(storage.to_owned(), value);
        }
        None => {
            map.remove(storage);
        }
    }
}

impl PreparedCommit {
    /// The original applied owner retains the actual commit task even if the
    /// calling socket or JNI future disappears. Policy retirement joins this
    /// task; a closed old owner cannot admit a successor append.
    pub(super) async fn commit(self, service: &CenteralService) -> CommitOutcome {
        self.commit_owned(
            service,
            #[cfg(test)]
            None,
        )
        .await
    }
    async fn commit_owned(
        self,
        service: &CenteralService,
        #[cfg(test)] hook: Option<ReserveHook>,
    ) -> CommitOutcome {
        let Some(owner) = self.context.owner.owner.upgrade() else {
            return CommitOutcome::Rejected("passwords owner retired".into());
        };
        let slot = match owner.slots.clone().try_acquire_owned() {
            Ok(slot) => slot,
            Err(_) => return CommitOutcome::Rejected("passwords owner backpressure".into()),
        };
        let service = service.clone();
        let task_owner = owner.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        if !owner.tasks.spawn(async move {
            let _slot = slot;
            let mut completion = Completion {
                owner: task_owner,
                finished: false,
            };
            let result = self
                .commit_inner(
                    &service,
                    #[cfg(test)]
                    hook,
                )
                .await;
            completion.finished = true;
            let _ = send.send(result);
        }) {
            return CommitOutcome::Rejected("passwords owner retired".into());
        }
        receive.await.unwrap_or(CommitOutcome::Unknown)
    }

    async fn commit_inner(
        self,
        service: &CenteralService,
        #[cfg(test)] hook: Option<ReserveHook>,
    ) -> CommitOutcome {
        let reject = CommitOutcome::Rejected;
        let target = {
            let state = service.state.lock().await;
            match Context::with_live(service, &state, Some(&self.context), |current| {
                Ok(current.target)
            }) {
                Ok(target) => target,
                Err(e) => return reject(e),
            }
        };
        let resource = target.resource.clone();
        let storage = storage_id(&resource.key);
        let lifecycle = Arc::new(service.resource_lifecycle_lock(&storage).lock_owned().await);
        {
            let state = service.state.lock().await;
            if let Err(e) = Context::with_live(service, &state, Some(&self.context), |_| Ok(())) {
                return reject(e);
            }
        }
        // Existing index/clock recovery precedes final State admission.
        // It can recover metadata from prior durable history, not append.
        if service
            .ensure_core_mutation_index(&resource, false)
            .await
            .is_err()
        {
            return reject("passwords mutation index unavailable".into());
        }
        let state = service.state.clone().lock_owned().await;
        if let Err(e) = Context::with_live(service, &state, Some(&self.context), |_| Ok(())) {
            return reject(e);
        }
        let local = self.context.roster.local.clone();
        let backends = read_backend(service, &lifecycle);
        let observed = match read_writer_locked(service, &resource, &local, &backends).await {
            Ok(snapshot) => snapshot.version,
            Err(e) => return reject(e),
        };
        drop(backends);
        // Never acquire byte/queue capacity before the actual read: Blocks
        // itself needs the entire worker byte budget. Complete any await
        // before the final owner grant and exact nonblocking reservation.
        let mut core_indexes = service.core_mutation_indexes.lock().await;
        let mut kv_indexes = service.kv_read_indexes.lock().await;
        #[cfg(test)]
        let _held_test_capacity = hook.map(|h| h(service));
        let account = state.local_public_key.clone();
        let reservation = with_owner(
            service,
            &account,
            LocalIntegrationScope::PasswordsSync,
            |owner, policy| {
                let current =
                    Context::capture_locked(service, &state, owner, policy, Some(&self.context))?;
                if observed != self.previous {
                    return Err("passwords prior writer or value changed".into());
                }
                if observed.has_hash(&self.hash) {
                    return Ok(Reservation::Unchanged);
                }
                let mut state = state;
                let previous_kv = state.kv_revision_sequences.get(&storage).copied();
                let previous_mutation = state.resource_mutation_sequences.get(&storage).copied();
                // Snapshot only the original reviewed capable peer routes;
                // future own-account replay remains Centeral's existing policy.
                let peers = service
                    .linked_device_peers(&state)
                    .into_iter()
                    .filter(|peer| {
                        current.roster.active.contains(&hex::encode(peer.peer))
                            && service.scope_capable_target(peer)
                    })
                    .collect::<Vec<_>>();
                let mut debt_rollback=None;
                let prepared = (|| {
                    // Recover the observed own-writer floor before allocating.
                    // A retained winner may predate the local sequence index.
                    // Roll this provisional floor back on every rejection.
                    if let WriterVersion::Present { revision, .. } = &observed {
                        let legacy_floor = state.next_mutation_sequence;
                        state
                            .kv_revision_sequences
                            .entry(storage.clone())
                            .and_modify(|counter| *counter = (*counter).max(revision.counter))
                            .or_insert(legacy_floor.max(revision.counter));
                    }
                    let block = encode_kv_operation_locked(
                        &mut state,
                        &resource.key,
                        local.clone(),
                        Some(self.value),
                    )?;
                    if block.len() > MAX_RESOURCE_MUTATION_BYTES {
                        return Err("passwords mutation exceeds replicated bound".into());
                    }
                    let counter = *state
                        .kv_revision_sequences
                        .get(&storage)
                        .ok_or("passwords revision unavailable")?;
                    let writer = decode_public_key(&local)?;
                    let revision = Revision { counter, writer };
                    if matches!(&observed, WriterVersion::Present { revision: prior, .. }
                        if revision.counter <= prior.counter)
                    {
                        return Err("passwords revision did not advance".into());
                    }
                    let mutation_id = allocate_resource_mutation_id(&mut state, &resource.key)?;
                    let stored = encode_core_entry(&mutation_id, &block)?;
                    // Exact bytes and one owned channel slot: no wait, no
                    // backend queue commitment or durable clock before this.
                    let prepared = service.backends.try_prepare_completion_append(
                        service.resource_path(&resource.key),
                        stored,
                    )?;
                    debt_rollback=service.prepare_local_pending_debt_locked(&mut state,&resource,&mutation_id,Some(&peers));
                    service.persist(&state)?;
                    Ok::<_, String>((prepared, block, mutation_id, revision))
                })();
                let (prepared, block, mutation_id, revision) = match prepared {
                    Ok(prepared) => prepared,
                    Err(e) => {
                        if let Some(previous)=debt_rollback{state.resource_recovery_debt=previous;}
                        restore_sequence(&mut state.kv_revision_sequences, &storage, previous_kv);
                        restore_sequence(
                            &mut state.resource_mutation_sequences,
                            &storage,
                            previous_mutation,
                        );
                        return Err(e);
                    }
                };
                core_indexes.remove(&storage);
                kv_indexes.remove(&storage);
                let ownership: crate::backend::CompletionOwnership =
                    Arc::new(StdMutex::new(Box::new((state, lifecycle.clone()))));
                // No await, task spawn or caller-owned raw put between durable
                // reservation and synchronous exact queue commitment. The live
                // original package grant is still held by with_owner here.
                let pending = prepared.commit(ownership);
                Ok(Reservation::Accepted(Accepted {
                    pending,
                    resource: resource.clone(),
                    mutation_id,
                    block,
                    expected: WriterVersion::Present {
                        revision,
                        hash: self.hash,
                    },
                    roster: current.roster,
                    peers,
                }))
            },
        );
        drop(core_indexes);
        drop(kv_indexes);
        let accepted = match reservation {
            Err(e) => return reject(e),
            Ok(Reservation::Unchanged) => return CommitOutcome::Unchanged,
            Ok(Reservation::Accepted(accepted)) => accepted,
        };
        if accepted.pending.wait().await.is_err() {
            // The actor may have appended before failing or losing its reply.
            return CommitOutcome::Unknown;
        }
        // Original resource lifecycle remains held across actual receipt and
        // exact post-append check, independently of caller cancellation.
        {
            let state = service.state.lock().await;
            if state.local_public_key != accepted.roster.account
                || state.current_device_id != accepted.roster.local
                || service
                    .app_registration_binding(&state, WIRE_APP)
                    .ok()
                    .flatten()
                    .as_ref()
                    != Some(&target.registration)
                || CenteralService::ensure_resource_write_locked(&state, &accepted.resource)
                    .is_err()
            {
                return CommitOutcome::Unknown;
            }
            let backends = read_backend(service, &lifecycle);
            let verified = read_writer_locked(service, &accepted.resource, &local, &backends).await;
            if !verified.is_ok_and(|snapshot| snapshot.version == accepted.expected) {
                return CommitOutcome::Unknown;
            }
        }
        // Accepted storage work may finish after a grant revoke. Send only
        // fixed reviewed original routes, each checked by existing native
        // generation/account/resource replication; no new route from policy.
        if !accepted.peers.is_empty() {
            let _ = service
                .send_resource_mutation_frame(
                    &[],
                    &accepted.peers,
                    "",
                    &accepted.resource,
                    &accepted.mutation_id,
                    ResourceMutationRef::CoreBlock {
                        block: &accepted.block,
                    },
                )
                .await;
        }
        CommitOutcome::Applied
    }
}

#[cfg(test)]
#[path = "local_integration_passwords_tests.rs"]
mod tests;
