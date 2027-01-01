//! Source-only internal compatibility admission foundation for mysync.files.v1.
//!
//! This is intentionally not wired to a Provider, Binder, public SDK, or a
//! persistent grant schema. Integration must capture the real, original
//! reviews/identities under the service owner lock, resolve item capabilities
//! against the retained platform root, and hold the actual retirement/effect
//! admission barrier through the effect transition. No caller JSON, generic
//! application scope, old share preference, or URI/path can construct authority.
//! The one-use permit prevents accidental duplicate admission of the SAME held
//! permit, not replay of fresh legacy wire requests or irreversible effects.
use super::local_integration::LocalPackagePrincipal;
use centeral_sdk::{
    app_unregister::AppRegistrationBinding,
    live_folder::valid_id,
    protocol::{
        SessionPeerRecord, SessionRecord, SessionStatus, SessionTransport, SessionWriteContext,
        Target,
    },
};
use std::collections::BTreeSet;

const APP: &str = "dev.itsmesamey.mysync";
const PROTOCOL: &str = "mysync.files.v1";
const LOCAL_SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
const LOCAL_PACKAGE: &str = "app.itsmesamey.myfm";

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    Owner,
    Principal,
    Review,
    Route,
    Root,
    Capability,
    Effect,
    Changed,
}
type Result<T> = std::result::Result<T, Refusal>;

// Each is independently reviewed and advertised. A writable file is not
// necessarily removable, trashable, or movable. Mount/unmount and elevated
// root operations intentionally have no admission path in this first slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Operation {
    Discover,
    List,
    Stat,
    Read,
    CreateFile,
    CreateDirectory,
    Write,
    Truncate,
    Rename,
    Move,
    Delete,
    Trash,
    Restore,
    Digest,
    Thumbnail,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct OwnerStamp {
    pub(super) account: String,
    pub(super) local_device: String,
    pub(super) registration: AppRegistrationBinding,
    /// Actual native session-write comparison generation (32 hex).
    pub(super) session_generation: String,
    /// Actual original foreground/platform owner lifetime identity, not a
    /// packet field or a value accepted from an untrusted caller.
    pub(super) owner_epoch: String,
}
impl OwnerStamp {
    fn valid(&self) -> bool {
        self.registration.validate_for(APP).is_ok()
            && self.registration.app.protocols.len() == 1
            && self.registration.app.protocols[0] == PROTOCOL
            && self.registration.account_public_key == self.account
            && lower_hex(&self.account, 64)
            && lower_hex(&self.local_device, 64)
            && lower_hex(&self.session_generation, 32)
            && (lower_hex(&self.owner_epoch, 32) || lower_hex(&self.owner_epoch, 64))
    }
}

// All fields are observations from current service state, not metadata in
// SessionRequested or an effect frame. Integration must obtain the write
// context through current_session_write_context and check the live route and
// original owner, with the existing service synchronization.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct RouteObservation {
    pub(super) owner: OwnerStamp,
    pub(super) owner_active: bool,
    pub(super) peer_linked_nonrevoked: bool,
    pub(super) session: SessionRecord,
    pub(super) peer: SessionPeerRecord,
    pub(super) context: SessionWriteContext,
}
impl RouteObservation {
    fn check(&self, outgoing: bool, peer_device: &str, revision: Option<u64>) -> Result<()> {
        if !self.owner_active || !self.owner.valid() {
            return Err(Refusal::Owner);
        }
        let s = &self.session;
        let p = &self.peer;
        let c = &self.context;
        let expected_target = if outgoing {
            peer_device
        } else {
            &self.owner.local_device
        };
        if !self.peer_linked_nonrevoked
            || !lower_hex(peer_device, 64)
            || peer_device == self.owner.local_device
            || s.owner_app != APP
            || s.protocol != PROTOCOL
            || s.transport != SessionTransport::ReliableStream
            || s.status != SessionStatus::Open
            || !matches!(&s.target, Target::Device { device_id } if device_id == expected_target)
            || p.session_id != s.id
            || p.account_public_key != self.owner.account
            || p.device_id != peer_device
            || p.initiated_by_local != outgoing
            || c.session_id != s.id
            || c.session_created_at != s.created_at
            || c.expected_account != self.owner.account
            || c.expected_local_device != self.owner.local_device
            || c.expected_peer_device != peer_device
            || c.expected_protocol != PROTOCOL
            || c.expected_initiated_by_local != outgoing
            || c.provider_generation != self.owner.session_generation
            || c.peer_transport_generation == 0
            || c.local_policy_revision != revision
        {
            return Err(Refusal::Route);
        }
        Ok(())
    }
}

// Host-side binding must come from an exact, retained platform root review
// (e.g. SAF tree+provider lease), never name/path text. On a requester its
// matching value must be an authenticated reviewed remote-root observation;
// old wire root names alone cannot produce this binding.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct RootBinding {
    pub(super) host_device: String,
    pub(super) opaque_root: String,
    pub(super) root_identity: String,
    pub(super) root_revision: u64,
}
impl RootBinding {
    fn valid(&self) -> bool {
        lower_hex(&self.host_device, 64)
            && valid_id(&self.opaque_root)
            && lower_hex(&self.root_identity, 64)
            && self.root_revision > 0
    }
}

// Controller-captured actual Binder package identity, before clearCallingIdentity.
// The old first-install and unique-UID checks are retained; generic scope
// admission is not used to construct this observation.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct CallerBinding {
    pub(super) principal: LocalPackagePrincipal,
    pub(super) first_install_millis: u64,
    pub(super) single_package_uid: bool,
    pub(super) no_shared_user: bool,
}
impl CallerBinding {
    fn valid(&self) -> bool {
        self.principal.valid()
            && self.principal.package_name == LOCAL_PACKAGE
            && self.principal.signer_sha256.as_slice() == [LOCAL_SIGNER]
            && self.first_install_millis > 0
            && self.single_package_uid
            && self.no_shared_user
    }
}

// Independent explicit app requester review. The effect scope does not
// substitute for the host's separate export review/permission.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct LocalReview {
    pub(super) caller: CallerBinding,
    pub(super) owner: OwnerStamp,
    /// Original actual Android LocalProviderOwner generation (64 hex); not
    /// the SDK instance/session-write generation domain above.
    pub(super) platform_provider_generation: String,
    pub(super) peer_device: String,
    pub(super) root: RootBinding,
    pub(super) revision: u64,
    pub(super) revoked: bool,
    pub(super) allowed: BTreeSet<Operation>,
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct LocalObservation {
    pub(super) caller: CallerBinding,
    pub(super) platform_provider_generation: String,
    pub(super) applied_policy_revision: u64,
    // Captured authenticated remote export receipt, not legacy display name.
    pub(super) remote_root: RootBinding,
    pub(super) remote_allowed: BTreeSet<Operation>,
    pub(super) route: RouteObservation,
}

// Independent host export review. Inbound peer sessions do not masquerade as
// a local Android MyFM caller. The native trusted export owner is the holder.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct HostReview {
    pub(super) owner: OwnerStamp,
    pub(super) peer_device: String,
    pub(super) root: RootBinding,
    pub(super) revision: u64,
    pub(super) revoked: bool,
    pub(super) allowed: BTreeSet<Operation>,
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct HostObservation {
    pub(super) route: RouteObservation,
    pub(super) retained_root: RootBinding,
    pub(super) applied_export_revision: u64,
    /// Current, individually qualified backend capabilities for this pinned
    /// root, not derived from a generic writable flag.
    pub(super) backend_allowed: BTreeSet<Operation>,
}

// Real backend-resolved item capability, not an ID parsed out of the wire.
// Identity is an opaque observation bound to the actual retained item/root.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ItemBinding {
    pub(super) root: RootBinding,
    pub(super) handle: String,
    pub(super) identity: String,
    pub(super) directory: bool,
    // Actual current per-object backend capabilities, not generic writable.
    pub(super) allowed: BTreeSet<Operation>,
}
impl ItemBinding {
    fn valid_for(&self, root: &RootBinding) -> bool {
        self.root == *root
            && valid_id(&self.handle)
            && lower_hex(&self.identity, 64)
            && if self.handle == root.opaque_root {
                self.identity == root.root_identity && self.directory
            } else {
                self.identity != root.root_identity
            }
    }
    fn is_root(&self) -> bool {
        self.handle == self.root.opaque_root
    }
}
#[derive(Clone, PartialEq, Eq)]
pub(super) struct EffectRequest {
    pub(super) root: RootBinding,
    pub(super) operation: Operation,
    pub(super) item: ItemBinding,
    pub(super) destination_parent: Option<ItemBinding>,
    /// Trusted digest of the actual validated, complete operation frame
    /// including names/MIME/offset/bytes, not supplied as authority by caller.
    /// Kept only for exact held-operation comparison, never logged.
    pub(super) frame_digest: String,
}
impl EffectRequest {
    fn check(&self, root: &RootBinding) -> Result<()> {
        if !root.valid() || self.root != *root || !self.item.valid_for(root) {
            return Err(Refusal::Root);
        }
        if !self.item.allowed.contains(&self.operation) {
            return Err(Refusal::Capability);
        }
        if !lower_hex(&self.frame_digest, 64) {
            return Err(Refusal::Effect);
        }
        use Operation::*;
        // Restore must resolve and pin its original destination from the
        // trusted trash receipt. Move must resolve both source/target parent.
        if matches!(self.operation, Move | Restore) {
            let Some(parent) = &self.destination_parent else {
                return Err(Refusal::Effect);
            };
            if !parent.valid_for(root) || !parent.directory || parent.handle == self.item.handle {
                return Err(Refusal::Root);
            }
            if !parent.allowed.contains(&self.operation) {
                return Err(Refusal::Capability);
            }
        } else if self.destination_parent.is_some() {
            return Err(Refusal::Effect);
        }
        let valid_item = match self.operation {
            Discover => self.item.is_root(),
            List | CreateFile | CreateDirectory => self.item.directory,
            Read | Write | Truncate | Digest | Thumbnail => {
                !self.item.directory && !self.item.is_root()
            }
            Rename | Move | Delete | Trash | Restore => !self.item.is_root(),
            Stat => true,
        };
        if !valid_item {
            return Err(Refusal::Effect);
        }
        Ok(())
    }
}

fn reviewed(
    revision: u64,
    applied: u64,
    revoked: bool,
    allowed: &BTreeSet<Operation>,
    op: Operation,
) -> Result<()> {
    if revision == 0 || revision != applied || revoked {
        return Err(Refusal::Review);
    }
    if !allowed.contains(&op) {
        return Err(Refusal::Capability);
    }
    Ok(())
}
fn check_local(
    review: &LocalReview,
    current: &LocalObservation,
    request: &EffectRequest,
) -> Result<()> {
    if !review.caller.valid() || !current.caller.valid() || review.caller != current.caller {
        return Err(Refusal::Principal);
    }
    if !lower_hex(&review.platform_provider_generation, 64)
        || review.platform_provider_generation != current.platform_provider_generation
        || review.owner != current.route.owner
    {
        return Err(Refusal::Owner);
    }
    reviewed(
        review.revision,
        current.applied_policy_revision,
        review.revoked,
        &review.allowed,
        request.operation,
    )?;
    current
        .route
        .check(true, &review.peer_device, Some(review.revision))?;
    if review.root.host_device != review.peer_device || review.root != current.remote_root {
        return Err(Refusal::Root);
    }
    if !current.remote_allowed.contains(&request.operation) {
        return Err(Refusal::Capability);
    }
    request.check(&review.root)
}
fn check_host(
    review: &HostReview,
    current: &HostObservation,
    request: &EffectRequest,
) -> Result<()> {
    if review.owner != current.route.owner {
        return Err(Refusal::Owner);
    }
    reviewed(
        review.revision,
        current.applied_export_revision,
        review.revoked,
        &review.allowed,
        request.operation,
    )?;
    current.route.check(false, &review.peer_device, None)?;
    if review.root.host_device != review.owner.local_device || review.root != current.retained_root
    {
        return Err(Refusal::Root);
    }
    if !current.backend_allowed.contains(&request.operation) {
        return Err(Refusal::Capability);
    }
    request.check(&review.root)
}

// No Clone/Serialize/Deserialize, no public constructor, and no logging of
// caller/frame data. A failed before-effect check also consumes the permit.
// Actual single-use operation journal/replay semantics are a separate step.
pub(super) struct EffectPermit {
    snapshot: Snapshot,
    request: EffectRequest,
}
enum Snapshot {
    Local(LocalReview, LocalObservation),
    Host(HostReview, HostObservation),
}
pub(super) fn admit_local(
    review: &LocalReview,
    current: &LocalObservation,
    request: &EffectRequest,
) -> Result<EffectPermit> {
    check_local(review, current, request)?;
    Ok(EffectPermit {
        snapshot: Snapshot::Local(review.clone(), current.clone()),
        request: request.clone(),
    })
}
pub(super) fn admit_host(
    review: &HostReview,
    current: &HostObservation,
    request: &EffectRequest,
) -> Result<EffectPermit> {
    check_host(review, current, request)?;
    Ok(EffectPermit {
        snapshot: Snapshot::Host(review.clone(), current.clone()),
        request: request.clone(),
    })
}
impl EffectPermit {
    /// Caller must hold the real original-owner guard through the final
    /// admission transition and actual descriptor-operation dispatch.
    pub(super) fn before_local_effect<T>(
        self,
        review: &LocalReview,
        current: &LocalObservation,
        request: &EffectRequest,
        enter: impl FnOnce() -> T,
    ) -> Result<T> {
        check_local(review, current, request)?;
        if self.request != *request
            || !matches!(self.snapshot, Snapshot::Local(r,c) if r == *review && c == *current)
        {
            return Err(Refusal::Changed);
        }
        Ok(enter())
    }
    pub(super) fn before_host_effect<T>(
        self,
        review: &HostReview,
        current: &HostObservation,
        request: &EffectRequest,
        enter: impl FnOnce() -> T,
    ) -> Result<T> {
        check_host(review, current, request)?;
        if self.request != *request
            || !matches!(self.snapshot, Snapshot::Host(r,c) if r == *review && c == *current)
        {
            return Err(Refusal::Changed);
        }
        Ok(enter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::AppRecord;
    use std::collections::BTreeMap;

    fn h(c: char, n: usize) -> String {
        c.to_string().repeat(n)
    }
    fn owner() -> OwnerStamp {
        OwnerStamp {
            account: h('a', 64),
            local_device: h('b', 64),
            registration: AppRegistrationBinding {
                account_public_key: h('a', 64),
                provider_instance: h('c', 32),
                app: AppRecord {
                    id: APP.into(),
                    display_name: "MySync".into(),
                    protocols: vec![PROTOCOL.into()],
                },
                registration_revision: "registered".into(),
            },
            session_generation: h('d', 32),
            owner_epoch: h('e', 32),
        }
    }
    fn root(host: &str) -> RootBinding {
        RootBinding {
            host_device: host.into(),
            opaque_root: "root-1".into(),
            root_identity: h('f', 64),
            root_revision: 2,
        }
    }
    fn route(outgoing: bool, revision: Option<u64>) -> RouteObservation {
        let owner = owner();
        let peer_device = h('1', 64);
        RouteObservation {
            owner_active: true,
            peer_linked_nonrevoked: true,
            session: SessionRecord {
                id: "session-1".into(),
                owner_app: APP.into(),
                target: Target::Device {
                    device_id: if outgoing {
                        peer_device.clone()
                    } else {
                        owner.local_device.clone()
                    },
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Open,
                metadata: BTreeMap::new(),
                created_at: 100,
            },
            peer: SessionPeerRecord {
                session_id: "session-1".into(),
                account_public_key: owner.account.clone(),
                device_id: peer_device.clone(),
                initiated_by_local: outgoing,
            },
            context: SessionWriteContext {
                provider_generation: owner.session_generation.clone(),
                local_policy_revision: revision,
                expected_account: owner.account.clone(),
                expected_local_device: owner.local_device.clone(),
                session_id: "session-1".into(),
                session_created_at: 100,
                expected_peer_device: peer_device,
                expected_protocol: PROTOCOL.into(),
                expected_initiated_by_local: outgoing,
                peer_transport_generation: 7,
            },
            owner,
        }
    }
    fn effect(root: &RootBinding, op: Operation) -> EffectRequest {
        EffectRequest {
            root: root.clone(),
            operation: op,
            item: ItemBinding {
                root: root.clone(),
                handle: "file-1".into(),
                identity: h('2', 64),
                directory: false,
                allowed: BTreeSet::from([op]),
            },
            destination_parent: None,
            frame_digest: h('3', 64),
        }
    }
    fn host() -> (HostReview, HostObservation) {
        let route = route(false, None);
        let root = root(&route.owner.local_device);
        let allowed = BTreeSet::from([Operation::Discover, Operation::Read, Operation::Write]);
        let review = HostReview {
            owner: route.owner.clone(),
            peer_device: route.peer.device_id.clone(),
            root: root.clone(),
            revision: 3,
            revoked: false,
            allowed: allowed.clone(),
        };
        let now = HostObservation {
            route,
            retained_root: root,
            applied_export_revision: 3,
            backend_allowed: allowed,
        };
        (review, now)
    }
    fn local() -> (LocalReview, LocalObservation) {
        let route = route(true, Some(5));
        let root = root(&route.peer.device_id);
        let allowed = BTreeSet::from([Operation::Read, Operation::Write]);
        let caller = CallerBinding {
            principal: LocalPackagePrincipal {
                package_name: LOCAL_PACKAGE.into(),
                uid: 10123,
                signer_sha256: vec![LOCAL_SIGNER.into()],
            },
            first_install_millis: 123,
            single_package_uid: true,
            no_shared_user: true,
        };
        let review = LocalReview {
            caller: caller.clone(),
            owner: route.owner.clone(),
            platform_provider_generation: h('5', 64),
            peer_device: route.peer.device_id.clone(),
            root: root.clone(),
            revision: 5,
            revoked: false,
            allowed: allowed.clone(),
        };
        let now = LocalObservation {
            caller,
            platform_provider_generation: h('5', 64),
            applied_policy_revision: 5,
            remote_root: root,
            remote_allowed: allowed,
            route,
        };
        (review, now)
    }

    #[test]
    fn host_requires_explicit_operation_and_current_backend_capability() {
        let (review, mut now) = host();
        let req = effect(&review.root, Operation::Write);
        let permit = admit_host(&review, &now, &req)
            .ok()
            .expect("explicit write");
        assert_eq!(
            permit.before_host_effect(&review, &now, &req, || 42),
            Ok(42)
        );
        for op in [
            Operation::Delete,
            Operation::Trash,
            Operation::Truncate,
            Operation::Rename,
            Operation::Digest,
            Operation::Thumbnail,
        ] {
            assert_eq!(
                admit_host(&review, &now, &effect(&review.root, op)).err(),
                Some(Refusal::Capability)
            );
        }
        let mut item_changed = req.clone();
        item_changed.item.allowed.remove(&Operation::Write);
        let permit = admit_host(&review, &now, &req).ok().unwrap();
        assert_eq!(
            permit.before_host_effect(&review, &now, &item_changed, || -> () {
                panic!("item capability lost")
            }),
            Err(Refusal::Capability)
        );
        now.backend_allowed.remove(&Operation::Write);
        assert_eq!(
            admit_host(&review, &now, &req).err(),
            Some(Refusal::Capability)
        );
    }

    #[test]
    fn local_binder_identity_install_and_applied_generation_are_independent() {
        let (review, now) = local();
        let req = effect(&review.root, Operation::Read);
        let permit = admit_local(&review, &now, &req)
            .ok()
            .expect("local reviewed");
        assert_eq!(
            permit.before_local_effect(&review, &now, &req, || true),
            Ok(true)
        );
        for changed in [
            {
                let mut n = now.clone();
                n.caller.single_package_uid = false;
                n
            },
            {
                let mut n = now.clone();
                n.caller.no_shared_user = false;
                n
            },
            {
                let mut n = now.clone();
                n.caller.first_install_millis += 1;
                n
            },
            {
                let mut n = now.clone();
                n.caller.principal.uid += 1;
                n
            },
            {
                let mut n = now.clone();
                n.caller.principal.signer_sha256 = vec![h('6', 64)];
                n
            },
            {
                let mut n = now.clone();
                n.caller.principal.package_name = "other".into();
                n
            },
        ] {
            assert_eq!(
                admit_local(&review, &changed, &req).err(),
                Some(Refusal::Principal)
            );
        }
        let mut changed = now.clone();
        changed.platform_provider_generation = h('6', 64);
        assert_eq!(
            admit_local(&review, &changed, &req).err(),
            Some(Refusal::Owner)
        );
        let mut changed = now.clone();
        changed.applied_policy_revision += 1;
        assert_eq!(
            admit_local(&review, &changed, &req).err(),
            Some(Refusal::Review)
        );
        let mut changed = now.clone();
        changed.route.context.local_policy_revision = None;
        assert_eq!(
            admit_local(&review, &changed, &req).err(),
            Some(Refusal::Route)
        );
        let mut changed = now.clone();
        changed.remote_root.root_revision += 1;
        assert_eq!(
            admit_local(&review, &changed, &req).err(),
            Some(Refusal::Root)
        );
        let mut changed = now.clone();
        changed.remote_allowed.remove(&Operation::Read);
        assert_eq!(
            admit_local(&review, &changed, &req).err(),
            Some(Refusal::Capability)
        );
    }

    #[test]
    fn actual_peer_and_route_must_match_not_frame_or_session_metadata() {
        let (review, now) = host();
        let req = effect(&review.root, Operation::Read);
        for changed in [
            {
                let mut n = now.clone();
                n.route.peer_linked_nonrevoked = false;
                n
            },
            {
                let mut n = now.clone();
                n.route.peer.device_id = h('6', 64);
                n
            },
            {
                let mut n = now.clone();
                n.route.peer.account_public_key = h('6', 64);
                n
            },
            {
                let mut n = now.clone();
                n.route.context.expected_peer_device = h('6', 64);
                n
            },
            {
                let mut n = now.clone();
                n.route.context.session_created_at += 1;
                n
            },
            {
                let mut n = now.clone();
                n.route.context.expected_initiated_by_local = true;
                n
            },
            {
                let mut n = now.clone();
                n.route.session.owner_app = "other".into();
                n
            },
            {
                let mut n = now.clone();
                n.route.session.protocol = "other".into();
                n
            },
            {
                let mut n = now.clone();
                n.route.session.transport = SessionTransport::Datagram;
                n
            },
            {
                let mut n = now.clone();
                n.route.session.status = SessionStatus::Closed;
                n
            },
            {
                let mut n = now.clone();
                n.route.context.local_policy_revision = Some(3);
                n
            },
        ] {
            assert_eq!(
                admit_host(&review, &changed, &req).err(),
                Some(Refusal::Route)
            );
        }
        // Even a new currently valid route cannot consume an old permit.
        let permit = admit_host(&review, &now, &req).ok().unwrap();
        let mut changed = now.clone();
        changed.route.context.peer_transport_generation += 1;
        assert!(admit_host(&review, &changed, &req).is_ok());
        assert_eq!(
            permit.before_host_effect(&review, &changed, &req, || -> () {
                panic!("stale generation dispatched")
            }),
            Err(Refusal::Changed)
        );
    }

    #[test]
    fn root_item_and_destination_are_pinned_and_frame_is_exact() {
        let (mut review, mut now) = host();
        review
            .allowed
            .extend([Operation::Move, Operation::Delete, Operation::Restore]);
        now.backend_allowed
            .extend([Operation::Move, Operation::Delete, Operation::Restore]);
        let mut req = effect(&review.root, Operation::Move);
        let parent = ItemBinding {
            root: review.root.clone(),
            handle: review.root.opaque_root.clone(),
            identity: review.root.root_identity.clone(),
            directory: true,
            allowed: BTreeSet::from([Operation::Move, Operation::Restore, Operation::Delete]),
        };
        assert_eq!(admit_host(&review, &now, &req).err(), Some(Refusal::Effect));
        req.destination_parent = Some(parent.clone());
        let mut denied_parent = req.clone();
        denied_parent
            .destination_parent
            .as_mut()
            .unwrap()
            .allowed
            .remove(&Operation::Move);
        assert_eq!(
            admit_host(&review, &now, &denied_parent).err(),
            Some(Refusal::Capability)
        );
        let permit = admit_host(&review, &now, &req).ok().unwrap();
        let mut changed = req.clone();
        changed.frame_digest = h('7', 64);
        assert_eq!(
            permit.before_host_effect(&review, &now, &changed, || -> () {
                panic!("different name/bytes dispatched")
            }),
            Err(Refusal::Changed)
        );
        let permit = admit_host(&review, &now, &req).ok().unwrap();
        let mut changed = req.clone();
        changed.item.identity = h('7', 64);
        assert_eq!(
            permit.before_host_effect(&review, &now, &changed, || -> () {
                panic!("replacement object dispatched")
            }),
            Err(Refusal::Changed)
        );
        let mut changed = req.clone();
        changed
            .destination_parent
            .as_mut()
            .unwrap()
            .root
            .root_revision += 1;
        assert_eq!(
            admit_host(&review, &now, &changed).err(),
            Some(Refusal::Root)
        );
        let mut delete = effect(&review.root, Operation::Delete);
        delete.item = parent;
        assert_eq!(
            admit_host(&review, &now, &delete).err(),
            Some(Refusal::Effect)
        );
        let mut changed = now.clone();
        changed.retained_root.root_identity = h('8', 64);
        assert_eq!(
            admit_host(&review, &changed, &req).err(),
            Some(Refusal::Root)
        );
    }

    #[test]
    fn revoked_or_retired_owner_never_enters_effect_and_permit_roles_do_not_mix() {
        let (review, now) = host();
        let req = effect(&review.root, Operation::Read);
        let permit = admit_host(&review, &now, &req).ok().unwrap();
        let mut revoked = review.clone();
        revoked.revoked = true;
        assert_eq!(
            permit.before_host_effect(&revoked, &now, &req, || -> () {
                panic!("revoked grant dispatched")
            }),
            Err(Refusal::Review)
        );
        let permit = admit_host(&review, &now, &req).ok().unwrap();
        let mut stopped = now.clone();
        stopped.route.owner_active = false;
        assert_eq!(
            permit.before_host_effect(&review, &stopped, &req, || -> () {
                panic!("retired owner dispatched")
            }),
            Err(Refusal::Owner)
        );
        let permit = admit_host(&review, &now, &req).ok().unwrap();
        let (local_review, local_now) = local();
        let local_req = effect(&local_review.root, Operation::Read);
        assert_eq!(
            permit.before_local_effect(&local_review, &local_now, &local_req, || -> () {
                panic!("wrong role dispatched")
            }),
            Err(Refusal::Changed)
        );
    }
}
