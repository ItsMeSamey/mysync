//! Durable Android upload namespace isolation. These records are cleanup debt,
//! never a platform grant or restartable authority. No production constructor
//! or host dispatch is enabled in this prerequisite.
use super::android_upload_drafts::{DraftPhase, DraftRecord, MAX_DRAFTS};
use super::*;
use centeral_sdk::{app_unregister::AppRegistrationBinding, live_folder_upload as upload};
use serde::de::{self, Visitor};
use std::fmt;
const APP: &str = "centeral.shared-folders";
const MYFM_PACKAGE: &str = "app.itsmesamey.myfm";
const MYFM_SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
const ROOTS: usize = centeral_sdk::live_folder::MAX_EXPORTS;
const SESSIONS: usize = MAX_DURABLE_SESSIONS;
fn hex(value: &str, n: usize) -> bool {
    value.len() == n
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamespaceKey {
    account: String,
    device: String,
    app: String,
    export: String,
    revision: u64,
    protocol: String,
}
impl NamespaceKey {
    fn valid(&self) -> bool {
        hex(&self.account, 64)
            && hex(&self.device, 64)
            && self.app == APP
            && centeral_sdk::live_folder::valid_id(&self.export)
            && self.revision > 0
            && self.protocol == upload::PROTOCOL
    }
    fn matches(&self, state: &ServiceState, session: &SessionRecord) -> bool {
        self.account == state.local_public_key
            && self.device == state.current_device_id
            && self.matches_record(session)
    }
    fn matches_record(&self, session: &SessionRecord) -> bool {
        session.owner_app == self.app
            && session.protocol == self.protocol
            && session.transport == SessionTransport::ReliableStream
            && session.metadata.get("centeral.live_folder.export_id") == Some(&self.export)
            && session.metadata.get("centeral.live_folder.export_revision")
                == Some(&self.revision.to_string())
            && match &session.target {
                Target::Device { device_id } => device_id == &self.device,
                Target::AccountDevice {
                    public_key,
                    device_id,
                } => public_key == &self.account && device_id == &self.device,
                _ => false,
            }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Live,
    ColdRetired,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerIdentity {
    added_at: u64,
    pairing_epoch: String,
}
impl PeerIdentity {
    fn current(&self, state: &ServiceState, peer: &str) -> bool {
        self.added_at > 0
            && hex(&self.pairing_epoch, 32)
            && state.pairing_owner_generation == self.pairing_epoch
            && state.devices.iter().any(|row| {
                row.id == peer && row.added_at == self.added_at && !row.current && !row.revoked
            })
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    key: NamespaceKey,
    registration: AppRegistrationBinding,
    /// Present only on the distinct real upload-only review path. None is the
    /// earlier dormant qualification record, never a production grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    draft_nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    peer_identity: Option<PeerIdentity>,
    resource: ResourceKey,
    public_key: String,
    policy_revision: u64,
    root_identity: String,
    grant: String,
    peer_device: String,
    profile: upload::UploadProfile,
    service_instance: String,
    android_generation: String,
    platform_owner_nonce: String,
    account_generation: u64,
    package: String,
    uid: u32,
    signer: String,
    install_epoch: String,
    phase: Phase,
}
impl Root {
    fn valid(&self) -> bool {
        self.key.valid()
            && self.registration.account_public_key == self.key.account
            && self.registration.provider_instance == self.service_instance
            && self.registration.validate_for(APP).is_ok()
            && self.registration.app.id == self.key.app
            && self
                .registration
                .app
                .protocols
                .iter()
                .any(|protocol| protocol == &self.key.protocol)
            && match &self.draft_nonce {
                Some(draft) => {
                    hex(draft, 64)
                        && hex(&self.grant, 64)
                        && draft != &self.grant
                        && draft != &self.root_identity
                        && self.grant != self.root_identity
                        && self.resource.resource_id
                            == format!("account-only-v1:android-upload:{draft}")
                        && self.peer_identity.as_ref().is_some_and(|identity| {
                            identity.added_at > 0 && hex(&identity.pairing_epoch, 32)
                        })
                        && hex(&self.install_epoch, 64)
                }
                // Backward-compatible inactive fixture debt only. The real
                // constructor below never accepts this older seam shape.
                None => {
                    self.peer_identity.is_none()
                        && self
                            .registration
                            .app
                            .protocols
                            .iter()
                            .any(|protocol| protocol == centeral_sdk::live_folder::PROTOCOL)
                }
            }
            && text(&self.registration.registration_revision)
            && self.resource.app_id == self.key.app
            && centeral_sdk::protocol::validate_resource_id(&self.resource.resource_id)
            && hex(&self.public_key, 64)
            && self.policy_revision > 0
            && hex(&self.root_identity, 64)
            && text(&self.grant)
            && hex(&self.peer_device, 64)
            && self.peer_device != self.key.device
            && matches!(self.profile, upload::UploadProfile::StreamV2 { .. })
            && self.profile.validate().is_ok()
            && hex(&self.service_instance, 32)
            && hex(&self.android_generation, 64)
            && hex(&self.platform_owner_nonce, 64)
            && self.account_generation > 0
            && self.package == MYFM_PACKAGE
            && self.uid > 0
            && self.signer == MYFM_SIGNER
            && text(&self.install_epoch)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionDebt {
    id: String,
    root: NamespaceKey,
    peer_device: String,
    created_at: u64,
    generation: u64,
    request_fingerprint: String,
    attempt: String,
    lease: Option<String>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "managed_peer_reports::is_false")]
    settled: bool,
    #[serde(default, skip_serializing_if = "managed_peer_reports::is_false")]
    recovery_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ack_digest: Option<String>,
}
impl SessionDebt {
    fn valid(&self, root: &Root) -> bool {
        centeral_sdk::live_folder::valid_id(&self.id)
            && self.root == root.key
            && self.peer_device == root.peer_device
            && self.created_at > 0
            && self.generation > 0
            && hex(&self.request_fingerprint, 64)
            && hex(&self.attempt, 64)
            && self.lease.as_ref().is_none_or(|lease| hex(lease, 64))
            && (!self.settled || self.phase == Phase::ColdRetired)
            && (!self.recovery_required || (self.settled && self.ack_digest.is_some()))
            && self
                .ack_digest
                .as_ref()
                .is_none_or(|digest| self.phase == Phase::ColdRetired && hex(digest, 64))
    }
    fn native_matches(&self, state: &ServiceState, row: &SessionRecord) -> bool {
        self.root.matches_record(row)&&row.id==self.id&&row.created_at==self.created_at&&request_fingerprint(row).is_some_and(|actual|actual==self.request_fingerprint)&&state.session_routes.get(&row.id).is_some_and(|routes|matches!(routes.as_slice(),[route] if !route.initiated_by_local&&route.account_public_key==self.root.account&&route.device_id.as_deref()==Some(self.peer_device.as_str())))
    }
}
fn request_fingerprint(row: &SessionRecord) -> Option<String> {
    serde_json::to_vec(&(
        "centeral-android-upload-request-v1",
        &row.id,
        &row.owner_app,
        &row.target,
        &row.protocol,
        &row.transport,
        &row.metadata,
        row.created_at,
    ))
    .ok()
    .map(|bytes| hex::encode(Sha256::digest(bytes)))
}
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct Reservations {
    roots: Vec<Root>,
    sessions: Vec<SessionDebt>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    drafts: Vec<DraftRecord>,
    // Permanent denial-only downgrade fence after any actual typed outgoing
    // Open. Old strict V4 decoder rejects this non-default field; no crypto
    // change and no authority reconstructed from it.
    #[serde(skip_serializing_if = "managed_peer_reports::is_false")]
    outgoing_fence: bool,
}
fn bounded<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(
    d: D,
) -> std::result::Result<Vec<T>, D::Error> {
    struct V<T, const N: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for V<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("bounded Android upload debt list")
        }
        fn visit_seq<A: de::SeqAccess<'de>>(
            self,
            mut a: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(value) = a.next_element()? {
                if out.len() >= N {
                    return Err(de::Error::custom("Android upload reservation capacity"));
                }
                out.push(value);
            }
            Ok(out)
        }
    }
    d.deserialize_seq(V::<T, N>(std::marker::PhantomData))
}
impl<'de> Deserialize<'de> for Reservations {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(deserialize_with = "roots")]
            roots: Vec<Root>,
            #[serde(deserialize_with = "sessions")]
            sessions: Vec<SessionDebt>,
            #[serde(default, deserialize_with = "drafts")]
            drafts: Vec<DraftRecord>,
            #[serde(default)]
            outgoing_fence: bool,
        }
        fn roots<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<Root>, D::Error> {
            bounded::<D, Root, ROOTS>(d)
        }
        fn sessions<'de, D: Deserializer<'de>>(
            d: D,
        ) -> std::result::Result<Vec<SessionDebt>, D::Error> {
            bounded::<D, SessionDebt, SESSIONS>(d)
        }
        fn drafts<'de, D: Deserializer<'de>>(
            d: D,
        ) -> std::result::Result<Vec<DraftRecord>, D::Error> {
            bounded::<D, DraftRecord, MAX_DRAFTS>(d)
        }
        let raw = Raw::deserialize(d)?;
        let result = Self {
            roots: raw.roots,
            sessions: raw.sessions,
            drafts: raw.drafts,
            outgoing_fence: raw.outgoing_fence,
        };
        if !result.valid() {
            return Err(de::Error::custom("Invalid Android upload reservation"));
        }
        Ok(result)
    }
}
impl Reservations {
    pub(super) fn is_empty(&self) -> bool {
        self.roots.is_empty()
            && self.sessions.is_empty()
            && self.drafts.is_empty()
            && !self.outgoing_fence
    }
    fn valid(&self) -> bool {
        let mut keys = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut drafts = BTreeSet::new();
        let mut exports = BTreeSet::new();
        self.roots.len() <= ROOTS
            && self.sessions.len() <= SESSIONS
            && self.drafts.len() <= MAX_DRAFTS
            && self.drafts.iter().all(|draft| {
                draft.valid()
                    && drafts.insert(&draft.draft)
                    && exports.insert((&draft.account, &draft.device, &draft.export))
            })
            && self.roots.iter().all(|r| r.valid() && keys.insert(&r.key))
            && self.sessions.iter().all(|s| {
                ids.insert(s.id.as_str())
                    && self
                        .roots
                        .iter()
                        .find(|r| r.key == s.root)
                        .is_some_and(|root| s.valid(root))
            })
    }
    pub(super) fn draft(&self, id: &str) -> Option<&DraftRecord> {
        self.drafts.iter().find(|r| r.draft == id)
    }
    pub(super) fn draft_mut(&mut self, id: &str) -> Option<&mut DraftRecord> {
        self.drafts.iter_mut().find(|r| r.draft == id)
    }
    pub(super) fn draft_has_live_root(&self, id: &str) -> bool {
        self.roots
            .iter()
            .any(|root| root.draft_nonce.as_deref() == Some(id) && root.phase == Phase::Live)
    }
    pub(super) fn draft_count(&self) -> usize {
        self.drafts.len()
    }
    pub(super) fn insert_draft(&mut self, value: DraftRecord) -> std::result::Result<(), String> {
        if self.drafts.len() >= MAX_DRAFTS
            || self.draft(&value.draft).is_some()
            || !value.valid()
            || self.drafts.iter().any(|v| {
                v.account == value.account && v.device == value.device && v.export == value.export
            })
            || self.roots.iter().any(|root| {
                root.resource == value.resource
                    || (root.key.account == value.account
                        && root.key.device == value.device
                        && root.key.app == value.resource.app_id
                        && root.key.export == value.export)
            })
        {
            return Err("Original Android upload draft reservation unavailable".into());
        }
        self.drafts.push(value);
        Ok(())
    }
    fn contains(&self, id: &str) -> bool {
        self.sessions.iter().any(|s| s.id == id)
    }
}
pub(super) fn reserve_outgoing_format(state: &mut ServiceState) -> bool {
    let before = state.android_upload_reservations.outgoing_fence;
    state.android_upload_reservations.outgoing_fence = true;
    before
}
pub(super) fn restore_uncommitted_outgoing_format(state: &mut ServiceState, before: bool) {
    state.android_upload_reservations.outgoing_fence = before;
}
pub(super) fn requires_guarded_format(state: &ServiceState) -> bool {
    !state.android_upload_reservations.is_empty()
}
/// Exact configured export/protocol/root target only. The sender's metadata is
/// used to select a *denial*, never a grant. Other exports/apps/protocol and
/// outgoing sessions are unaffected, including generic external clients.
pub(super) fn blocks_request(state: &ServiceState, app: &str, session: &SessionRecord) -> bool {
    state.android_upload_reservations.contains(&session.id)
        || state
            .android_upload_reservations
            .drafts
            .iter()
            .any(|draft| draft.blocks_session(state, app, session))
        || (app == APP
            && state
                .android_upload_reservations
                .roots
                .iter()
                .any(|root| root.key.matches(state, session)))
}
/// Exact existing dedicated Requested replay is consumed without another
/// FGS observation. A replacement generation or changed record is denied.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) fn dedicated_request_replay(
    service: &CenteralService,
    state: &ServiceState,
    peer: [u8; 32],
    incoming: &SessionRecord,
) -> Option<bool> {
    let marker = state
        .android_upload_reservations
        .sessions
        .iter()
        .find(|m| m.id == incoming.id)?;
    Some(
        marker.phase == Phase::Live
            && marker.peer_device == hex::encode(peer)
            && service.peer_event_generation == Some((peer, marker.generation))
            && service.own_device_route(state, peer).is_some_and(|r| {
                r.account == marker.root.account && r.generation == marker.generation
            })
            && state.android_upload_reservations.roots.iter().any(|root| {
                root.key == marker.root && root.phase == Phase::Live && root.draft_nonce.is_some()
            })
            && state.sessions.iter().any(|row| {
                marker.native_matches(state, row)
                    && CenteralService::same_live_session_request(row, incoming)
            }),
    )
}
pub(super) fn blocks(state: &ServiceState, app: &str, id: &str) -> bool {
    if state.android_upload_reservations.contains(id) {
        return true;
    }
    app == APP
        && state.sessions.iter().find(|s| s.id == id).is_some_and(|s| {
            matches!(s.status, SessionStatus::Requested | SessionStatus::Open)
                && state
                    .session_routes
                    .get(id)
                    .is_some_and(|routes| routes.iter().any(|route| !route.initiated_by_local))
                && blocks_request(state, app, s)
        })
}
pub(super) fn is_reserved_event(event: &Event, markers: &Reservations) -> bool {
    match event {
        Event::SessionRequested(s) | Event::SessionChanged(s) => markers.contains(&s.id),
        Event::SessionData { session_id, .. } | Event::SessionDatagram { session_id, .. } => {
            markers.contains(session_id)
        }
        _ => false,
    }
}
pub(super) async fn reject_reserved_request(
    service: &CenteralService,
    peer: [u8; 32],
    app: &str,
    session: &SessionRecord,
) {
    let Some((actual, generation)) = service.peer_event_generation else {
        return;
    };
    if actual != peer {
        return;
    }
    let frame = PeerFrame::SessionState {
        app_id: app.into(),
        session_id: session.id.clone(),
        status: SessionStatus::Rejected,
    };
    let Ok((bytes, _serialized)) = service
        .serialize_peer_value(&frame, "Android upload reserved rejection")
        .await
    else {
        return;
    };
    let Some(network) = service.network.as_ref() else {
        return;
    };
    let Ok(reservation) = network.reserve_shared(peer, Some(generation), bytes).await else {
        return;
    };
    let pending = {
        let state = service.state.lock().await;
        if !blocks_request(&state, app, session)
            && !(app == APP
                && session.owner_app == APP
                && session.protocol == upload::PROTOCOL
                && centeral_sdk::android_upload_only::is_dedicated_metadata(&session.metadata)
                && service
                    .own_device_route(&state, peer)
                    .is_some_and(|route| route.generation == generation))
        {
            return;
        }
        let Ok(pending) = reservation.commit() else {
            return;
        };
        pending
    };
    let _ = pending.wait().await;
}
/// No root or broker lease can be resurrected on cold start. Validate debt
/// against actual stored rows *before* modifying; close exact marker rows and
/// suppress only their generic events, retaining all markers indefinitely
/// until a separately proven original broker closure is reconciled.
pub(super) fn recover_cold(state: &mut ServiceState) -> std::result::Result<bool, String> {
    let registry = &state.android_upload_reservations;
    if !registry.valid() {
        return Err("Invalid Android upload reservation".into());
    }
    for marker in &registry.sessions {
        if let Some(row) = state.sessions.iter().find(|row| row.id == marker.id) {
            if !marker.native_matches(state, row) {
                return Err("Android upload marker identity mismatch".into());
            }
        } else if state.session_routes.contains_key(&marker.id) {
            return Err("Android upload marker orphan route".into());
        }
    }
    // Dedicated outgoing rows cannot regain volatile authority after a
    // provider restart. Keep durable operation receipt/status and permanent
    // downgrade fence; only exact original nonterminal rows close locally.
    let mut outgoing = Vec::new();
    for row in &state.sessions {
        if !centeral_sdk::android_upload_only::is_dedicated_metadata(&row.metadata)
            || registry.contains(&row.id)
        {
            continue;
        }
        let live = matches!(row.status, SessionStatus::Requested | SessionStatus::Open);
        if !registry.outgoing_fence
            || row.owner_app != APP
            || row.protocol != upload::PROTOCOL
            || row
                .metadata
                .get(centeral_sdk::android_upload_only::OUTGOING_MARKER)
                .map(String::as_str)
                != Some(centeral_sdk::android_upload_only::OUTGOING_MARKER_VALUE)
            || !state.session_routes.get(&row.id).is_some_and(
                |routes| matches!(routes.as_slice(),[route] if route.initiated_by_local),
            )
            || (live
                && !state.session_operations.get(APP).is_some_and(|namespaces| {
                    namespaces
                        .values()
                        .any(|namespace| namespace.sessions.values().any(|id| id == &row.id))
                }))
        {
            return Err("Invalid original typed outgoing upload debt".into());
        }
        if live {
            outgoing.push(row.id.clone());
        }
    }
    let mut dirty = false;
    for id in outgoing {
        let (_, event) = CenteralService::update_session(state, APP, &id, SessionStatus::Closed)
            .map_err(|_| "Original typed outgoing cold close unavailable")?;
        let _ = event;
        dirty = true;
    }
    for draft in &mut state.android_upload_reservations.drafts {
        if draft.phase != DraftPhase::ColdRetired {
            draft.phase = DraftPhase::ColdRetired;
            dirty = true;
        }
    }
    for root in &mut state.android_upload_reservations.roots {
        if root.phase != Phase::ColdRetired {
            root.phase = Phase::ColdRetired;
            dirty = true;
        }
    }
    for marker in &mut state.android_upload_reservations.sessions {
        if marker.phase != Phase::ColdRetired {
            marker.phase = Phase::ColdRetired;
            dirty = true;
        }
        if let Some(row) = state.sessions.iter_mut().find(|row| row.id == marker.id) {
            if !matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected) {
                row.status = SessionStatus::Closed;
                dirty = true;
                if let Some(routes) = state.session_routes.get_mut(&marker.id) {
                    for route in routes {
                        route.status = SessionStatus::Closed;
                    }
                }
            }
        }
    }
    let markers = &state.android_upload_reservations;
    for events in state.events.values_mut() {
        let before = events.len();
        events.retain(|row| !is_reserved_event(&row.event, markers));
        dirty |= events.len() != before;
    }
    Ok(dirty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::AppRegistration;
    fn row(
        id: &str,
        root: &NamespaceKey,
        export: &str,
        target: Target,
        status: SessionStatus,
    ) -> SessionRecord {
        SessionRecord {
            id: id.into(),
            owner_app: root.app.clone(),
            target,
            protocol: root.protocol.clone(),
            transport: SessionTransport::ReliableStream,
            status,
            metadata: BTreeMap::from([
                ("centeral.live_folder.export_id".into(), export.into()),
                (
                    "centeral.live_folder.export_revision".into(),
                    root.revision.to_string(),
                ),
            ]),
            created_at: unix_millis(),
        }
    }
    fn route(account: &str, peer: &str, outgoing: bool, status: SessionStatus) -> SessionRoute {
        SessionRoute {
            controlled: None,
            account_public_key: account.into(),
            device_id: Some(peer.into()),
            initiated_by_local: outgoing,
            status,
        }
    }
    fn error(response: Response, expected: &str) -> bool {
        matches!(response,Response::Error{code,..} if code==expected)
    }
    #[tokio::test]
    async fn actual_android_upload_v4_and_cold_scope_deny_generic_preserve_unrelated() {
        let temp = tempfile::tempdir().unwrap();
        let key = [0x68; 32];
        let original =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        let account = hex::encode(
            SigningKey::from_bytes(&[0x69; 32])
                .verifying_key()
                .to_bytes(),
        );
        original
            .set_local_public_key(account.clone())
            .await
            .unwrap();
        assert!(matches!(
            original
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned Android upload V4".into(),
                        protocols: vec![
                            centeral_sdk::live_folder::PROTOCOL.into(),
                            upload::PROTOCOL.into()
                        ]
                    })
                )
                .await,
            Response::App(_)
        ));
        let path = state_path(temp.path());
        let unfenced = std::fs::read(&path).unwrap();
        assert!(unfenced.starts_with(ENCRYPTED_REGISTRY_V2_MAGIC));
        let (state, typed, other, outgoing, legacy_only) = {
            let mut native = original.state.lock().await;
            let device = native.current_device_id.clone();
            let peer = hex::encode(
                SigningKey::from_bytes(&[0x70; 32])
                    .verifying_key()
                    .to_bytes(),
            );
            let registration = original
                .app_registration_binding(&native, APP)
                .unwrap()
                .unwrap();
            // Actual legacy-only V3 selection must remain backward compatible.
            native
                .legacy_host_namespaces
                .insert(legacy_folder_reservations::NamespaceFence {
                    account: account.clone(),
                    local_device: device.clone(),
                })
                .unwrap();
            persist_state(temp.path(), &native, Some(&key)).unwrap();
            let legacy_only = std::fs::read(&path).unwrap();
            assert!(legacy_only.starts_with(SCOPED_REGISTRY_MAGIC));
            let scope = NamespaceKey {
                account: account.clone(),
                device: device.clone(),
                app: APP.into(),
                export: "owned-upload-root".into(),
                revision: 1,
                protocol: upload::PROTOCOL.into(),
            };
            let root = Root {
                key: scope.clone(),
                registration,
                draft_nonce: None,
                peer_identity: None,
                resource: ResourceKey {
                    app_id: APP.into(),
                    resource_id: "owned-synthetic-resource".into(),
                },
                public_key: "f".repeat(64),
                policy_revision: 1,
                root_identity: "a".repeat(64),
                grant: "owned-synthetic-grant".into(),
                peer_device: peer.clone(),
                profile: upload::UploadProfile::streaming(),
                service_instance: original.persistent_forward_instance.clone(),
                android_generation: "b".repeat(64),
                platform_owner_nonce: "c".repeat(64),
                account_generation: 1,
                package: MYFM_PACKAGE.into(),
                uid: 1234,
                signer: MYFM_SIGNER.into(),
                install_epoch: "owned-install".into(),
                phase: Phase::Live,
            };
            assert!(root.valid());
            let typed = row(
                "owned-upload-typed",
                &scope,
                &scope.export,
                Target::Device {
                    device_id: device.clone(),
                },
                SessionStatus::Open,
            );
            let other = row(
                "owned-upload-other",
                &scope,
                "unrelated-export",
                Target::Device {
                    device_id: device.clone(),
                },
                SessionStatus::Requested,
            );
            let outgoing = row(
                "owned-upload-outgoing",
                &scope,
                &scope.export,
                Target::Device {
                    device_id: peer.clone(),
                },
                SessionStatus::Requested,
            );
            let marker = SessionDebt {
                id: typed.id.clone(),
                root: scope.clone(),
                peer_device: peer.clone(),
                created_at: typed.created_at,
                generation: 1,
                request_fingerprint: request_fingerprint(&typed).unwrap(),
                attempt: "d".repeat(64),
                lease: Some("e".repeat(64)),
                phase: Phase::Live,
                settled: false,
                recovery_required: false,
                ack_digest: None,
            };
            for item in [&typed, &other, &outgoing] {
                native.sessions.push(item.clone());
            }
            native.session_routes.insert(
                typed.id.clone(),
                vec![route(&account, &peer, false, SessionStatus::Open)],
            );
            native.session_routes.insert(
                other.id.clone(),
                vec![route(&account, &peer, false, SessionStatus::Requested)],
            );
            native.session_routes.insert(
                outgoing.id.clone(),
                vec![route(&account, &peer, true, SessionStatus::Requested)],
            );
            // Old persisted generic events can exist before migration. Cold recovery
            // scrubs exact reserved marker events, unrelated ones remain.
            push_event(&mut native, APP, Event::SessionRequested(other.clone()));
            push_event(&mut native, APP, Event::SessionChanged(typed.clone()));
            native.android_upload_reservations = Reservations {
                drafts: vec![],
                outgoing_fence: false,
                roots: vec![root],
                sessions: vec![marker],
            };
            assert!(native.android_upload_reservations.valid());
            assert!(blocks(&native, APP, &typed.id));
            assert!(!blocks(&native, APP, &other.id));
            assert!(!blocks(&native, APP, &outgoing.id));
            let before = native.next_event_sequence;
            push_event(
                &mut native,
                APP,
                Event::SessionData {
                    session_id: typed.id.clone(),
                    payload: vec![1],
                },
            );
            assert_eq!(native.next_event_sequence, before);
            assert!(persist_state(temp.path(), &native, None).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), legacy_only);
            persist_state(temp.path(), &native, Some(&key)).unwrap();
            (native.clone(), typed, other, outgoing, legacy_only)
        };
        drop(original);
        let v4 = std::fs::read(&path).unwrap();
        assert!(v4.starts_with(ANDROID_UPLOAD_REGISTRY_MAGIC));
        assert!(CenteralService::open(temp.path().to_path_buf()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), v4);
        if let Some(output) = std::env::var_os("CENTERAL_ANDROID_UPLOAD_OWNED_FIXTURE_OUT") {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output)
                .unwrap();
            file.write_all(&v4).unwrap();
            file.sync_all().unwrap();
        }
        let reopened =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        {
            let native = reopened.state.lock().await;
            assert_eq!(
                native.android_upload_reservations.roots[0].phase,
                Phase::ColdRetired
            );
            assert_eq!(
                native.android_upload_reservations.sessions[0].phase,
                Phase::ColdRetired
            );
            assert!(
                native
                    .sessions
                    .iter()
                    .any(|s| s.id == typed.id && s.status == SessionStatus::Closed)
            );
            assert!(native.sessions.iter().any(|s| s == &other));
            assert!(native.sessions.iter().any(|s| s == &outgoing));
            assert!(
                native.events[APP]
                    .iter()
                    .any(|r| matches!(&*r.event,Event::SessionRequested(s) if s.id==other.id))
            );
            assert!(
                !native.events[APP]
                    .iter()
                    .any(|r| is_reserved_event(&r.event, &native.android_upload_reservations))
            );
        }
        assert!(error(
            reopened
                .handle(
                    APP,
                    Request::GetSession {
                        session_id: typed.id.clone()
                    }
                )
                .await,
            "not_found"
        ));
        assert!(error(
            reopened
                .handle(
                    APP,
                    Request::GetSessionPeer {
                        session_id: typed.id.clone()
                    }
                )
                .await,
            "not_found"
        ));
        assert!(error(
            reopened
                .handle(
                    APP,
                    Request::AcceptSession {
                        session_id: typed.id.clone()
                    }
                )
                .await,
            "android_upload_owner"
        ));
        assert!(error(
            reopened
                .handle(
                    APP,
                    Request::GetSessionWriteContext {
                        session_id: typed.id.clone()
                    }
                )
                .await,
            "android_upload_owner"
        ));
        assert!(matches!(
            reopened
                .handle(
                    APP,
                    Request::GetSession {
                        session_id: other.id.clone()
                    }
                )
                .await,
            Response::Session(_)
        ));
        drop(reopened);
        // Correct authentic but older codec containing upload marker is refused,
        // including V3 with ordinary legacy markers present. Relabel is also
        // cryptographically rejected in both directions.
        let raw = serde_json::to_vec(&state).unwrap();
        let mut cases = vec![(raw.clone(), None)];
        for format in [RegistryFormat::V2, RegistryFormat::ScopedV3] {
            let mut writer = EncryptedRegistryV2Writer::new_with_format(
                Vec::new(),
                &key,
                MAX_SERVICE_REGISTRY_BYTES,
                format,
            )
            .unwrap();
            writer.write_all(&raw).unwrap();
            cases.push((writer.finish().unwrap(), Some(key)));
        }
        // Even an authentic V4 envelope cannot become a blanket format bump
        // without its required exact upload fence/debt.
        let mut no_upload = state.clone();
        no_upload.android_upload_reservations = Reservations::default();
        let mut unsupported = EncryptedRegistryV2Writer::new_with_format(
            Vec::new(),
            &key,
            MAX_SERVICE_REGISTRY_BYTES,
            RegistryFormat::AndroidUploadV4,
        )
        .unwrap();
        serde_json::to_writer(&mut unsupported, &no_upload).unwrap();
        cases.push((unsupported.finish().unwrap(), Some(key)));
        let nonce = [0x71; 24];
        let mut v1 = b"CTRAL1".to_vec();
        v1.extend_from_slice(&nonce);
        v1.extend_from_slice(&raw);
        let cipher = XChaCha20Poly1305::new((&key).into());
        let tag = xchacha_encrypt_detached(&cipher, &nonce, b"", &mut v1[30..]).unwrap();
        v1.extend_from_slice(tag.as_slice());
        cases.push((v1, Some(key)));
        for (source, magic) in [
            (&v4, SCOPED_REGISTRY_MAGIC),
            (&v4, ENCRYPTED_REGISTRY_V2_MAGIC),
            (&legacy_only, ANDROID_UPLOAD_REGISTRY_MAGIC),
            (&unfenced, ANDROID_UPLOAD_REGISTRY_MAGIC),
        ] {
            let mut bad = source.clone();
            bad[..6].copy_from_slice(magic);
            cases.push((bad, Some(key)));
        }
        for (bytes, k) in cases {
            std::fs::write(&path, &bytes).unwrap();
            assert!(CenteralService::open_with_state_key(temp.path().to_path_buf(), k).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        std::fs::write(&path, &legacy_only).unwrap();
        let legacy =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        assert!(
            legacy
                .state
                .lock()
                .await
                .android_upload_reservations
                .is_empty()
        );
        drop(legacy);
        std::fs::write(&path, &unfenced).unwrap();
        let old =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        assert!(
            old.state
                .lock()
                .await
                .android_upload_reservations
                .is_empty()
        );
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
mod paired_tests {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use std::{future::Future, time::Duration};
    fn fail(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    fn require(ok: bool, msg: &str) -> std::result::Result<(), String> {
        if ok { Ok(()) } else { Err(msg.into()) }
    }
    async fn exercise(pair: &mut OwnedMeshPair) -> std::result::Result<(), String> {
        pair.setup().await?;
        let service = pair.service(0)?;
        let local = pair.pair().side(0)?;
        let remote = pair.pair().side(1)?;
        let host = pair.pair().client(0, APP).await?;
        let visitor = pair.pair().client(1, APP).await?;
        require(
            local.account_id == remote.account_id,
            "Owned fixture not same-account",
        )?;
        host.register_app(
            "Owned Android upload fence",
            vec![
                centeral_sdk::live_folder::PROTOCOL.into(),
                upload::PROTOCOL.into(),
            ],
        )
        .await
        .map_err(fail)?;
        let registration = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, APP)
                .map_err(|_| "Owned native registration unavailable")?
                .ok_or("Owned registration unavailable")?
        };
        loop {
            let current = {
                let state = service.state.lock().await;
                service
                    .app_registration_binding(&state, APP)
                    .map_err(|_| "Owned native registration unavailable")?
            };
            require(
                current.as_ref() == Some(&registration),
                "Original registration changed",
            )?;
            if let Some(binding) = visitor.app_registration_binding().await.map_err(fail)? {
                if binding.account_public_key == registration.account_public_key
                    && binding.app == registration.app
                    && binding.registration_revision == registration.registration_revision
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let scope = NamespaceKey {
            account: local.account_id.clone(),
            device: local.device_id.clone(),
            app: APP.into(),
            export: "owned-upload-fenced".into(),
            revision: 1,
            protocol: upload::PROTOCOL.into(),
        };
        let metadata = |export: &str| {
            std::result::Result::<BTreeMap<String, String>, String>::Ok({
                let mut m = BTreeMap::from([
                    ("centeral.live_folder.export_id".into(), export.into()),
                    (
                        "centeral.live_folder.export_revision".into(),
                        scope.revision.to_string(),
                    ),
                ]);
                upload::UploadProfile::streaming()
                    .bind_metadata(&mut m)
                    .map_err(fail)?;
                m
            })
        };
        // Actual native folder review for direct ordinary adapter controls.
        // This grants no Android platform authority or file effect.
        let resource = host
            .register_resource(
                "owned-native-root",
                "Owned native scope",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await
            .map_err(fail)?;
        let approved = super::super::folder_read::ApprovedExport {
            id: scope.export.clone(),
            revision: scope.revision,
            account: scope.account.clone(),
            device: scope.device.clone(),
            app: APP.into(),
            resource: resource.key.clone(),
            public_key: resource.public_key.clone(),
            root_identity: "a".repeat(64),
        };
        service.approve_folder_export(approved.clone()).await?;
        use centeral_sdk::live_folder_policy::*;
        let rights = FolderRights {
            read: true,
            write: true,
        };
        let reviewed = host
            .preview_folder_policy(FolderPolicyPreviewRequest {
                target: FolderPolicyTarget {
                    provider_instance: service.persistent_forward_instance.clone(),
                    export_id: scope.export.clone(),
                    export_revision: scope.revision,
                },
                policy: FolderPolicy {
                    version: 1,
                    ceiling: rights,
                    grants: vec![FolderGrant {
                        principal: FolderPrincipal::Account {
                            account: scope.account.clone(),
                        },
                        rights,
                    }],
                },
            })
            .await
            .map_err(fail)?
            .update;
        host.update_folder_policy(reviewed).await.map_err(fail)?;
        let pending = visitor
            .open_session(
                Target::Device {
                    device_id: scope.device.clone(),
                },
                upload::PROTOCOL,
                SessionTransport::ReliableStream,
                metadata(&scope.export)?,
            )
            .await
            .map_err(fail)?;
        let (requested, original_generation) = loop {
            let state = service.state.lock().await;
            if let Some(row) = state
                .sessions
                .iter()
                .find(|row| row.id == pending.id && row.status == SessionStatus::Requested)
            {
                let peer = decode_public_key(&remote.device_id)?;
                let generation = service
                    .network
                    .as_ref()
                    .and_then(|n| n.connection_generation(&peer))
                    .ok_or("Actual requested generation absent")?;
                break (row.clone(), generation);
            }
            drop(state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        // Owned synthetic durable namespace only, not a real platform review
        // or grant; exact root remains inactive, all scoped attempts denied.
        {
            let mut state = service.state.lock().await;
            let root = Root {
                key: scope.clone(),
                registration,
                draft_nonce: None,
                peer_identity: None,
                resource: approved.resource.clone(),
                public_key: approved.public_key.clone(),
                policy_revision: 1,
                root_identity: "a".repeat(64),
                grant: "owned-synthetic-grant".into(),
                peer_device: remote.device_id.clone(),
                profile: upload::UploadProfile::streaming(),
                service_instance: service.persistent_forward_instance.clone(),
                android_generation: "b".repeat(64),
                platform_owner_nonce: "c".repeat(64),
                account_generation: 1,
                package: MYFM_PACKAGE.into(),
                uid: 1234,
                signer: MYFM_SIGNER.into(),
                install_epoch: "owned-install".into(),
                phase: Phase::Live,
            };
            require(root.valid(), "Owned root scope invalid")?;
            state.android_upload_reservations = Reservations {
                drafts: vec![],
                outgoing_fence: false,
                roots: vec![root],
                sessions: vec![SessionDebt {
                    id: requested.id.clone(),
                    root: scope.clone(),
                    peer_device: remote.device_id.clone(),
                    created_at: requested.created_at,
                    generation: original_generation,
                    request_fingerprint: request_fingerprint(&requested)
                        .ok_or("Original request fingerprint unavailable")?,
                    attempt: "d".repeat(64),
                    lease: None,
                    phase: Phase::Live,
                    settled: false,
                    recovery_required: false,
                    ack_digest: None,
                }],
            };
            // Synthetic native owned migration fixture only: explicitly
            // scrub the pre-existing ordinary marker event before persistence.
            if let Some(events) = state.events.get_mut(APP) {
                events.retain(|record|!matches!(&*record.event,Event::SessionRequested(row)|Event::SessionChanged(row) if row.id==requested.id));
            }
            rebuild_event_bytes(&mut state);
            service.persist(&state)?;
        }
        require(
            matches!(service.accept_folder_session(&approved,&requested).await,Err(error) if error=="Typed Android upload host requires original broker admission"),
            "Direct ordinary adapter did not return exact reserved admission denial",
        )?;
        {
            let state = service.state.lock().await;
            require(
                !service.folder_reads.test_has_original_claim(&requested.id)
                    && state.sessions.iter().any(|row|row.id==requested.id&&row.status==SessionStatus::Requested)
                    && !state.events.get(APP).is_some_and(|events| events.iter().any(|record|matches!(&*record.event,Event::SessionRequested(row)|Event::SessionChanged(row) if row.id==requested.id))),
                "Ordinary adapter denial changed original host claim/event",
            )?;
        }
        require(
            matches!(service.reject_folder_session(&approved,&requested).await,Err(error) if error=="Typed Android upload host requires original broker rejection"),
            "Direct ordinary adapter rejected reserved owner route",
        )?;
        require(
            host.current_session(&requested.id)
                .await
                .map_err(fail)?
                .is_none(),
            "Reserved marker exposed ordinary getter",
        )?;
        require(
            host.accept_session(&requested.id).await.is_err(),
            "Reserved marker exposed generic accept",
        )?;
        let mut cursor = visitor
            .poll_events(0, 512)
            .await
            .map_err(fail)?
            .last()
            .map_or(0, |r| r.sequence);
        let blocked = visitor
            .open_session(
                Target::Device {
                    device_id: local.device_id.clone(),
                },
                upload::PROTOCOL,
                SessionTransport::ReliableStream,
                metadata(&scope.export)?,
            )
            .await
            .map_err(fail)?;
        loop {
            let mut denied = false;
            for event in visitor
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await
                .map_err(fail)?
            {
                cursor = cursor.max(event.sequence);
                if let Event::SessionChanged(row) = &event.event {
                    if row.id == blocked.id {
                        require(
                            row.status != SessionStatus::Open,
                            "Inactive Android scope exposed Open",
                        )?;
                        denied |= row.status == SessionStatus::Rejected;
                    }
                }
            }
            if denied {
                break;
            }
        }
        require(
            host.current_session(&blocked.id)
                .await
                .map_err(fail)?
                .is_none(),
            "Fenced offer exposed generic getter",
        )?;
        {
            let state = service.state.lock().await;
            require(
                !state.sessions.iter().any(|row| row.id == blocked.id),
                "Fenced offer persisted generic row",
            )?;
            require(!state.events.get(APP).is_some_and(|events|events.iter().any(|record|matches!(&*record.event,Event::SessionRequested(row)|Event::SessionChanged(row) if row.id==blocked.id))),"Fenced offer exposed generic event")?;
        }
        let unrelated = visitor
            .open_session(
                Target::Device {
                    device_id: local.device_id.clone(),
                },
                upload::PROTOCOL,
                SessionTransport::ReliableStream,
                metadata("owned-upload-other")?,
            )
            .await
            .map_err(fail)?;
        loop {
            if let Some(row) = host.current_session(&unrelated.id).await.map_err(fail)? {
                require(
                    row.status == SessionStatus::Requested,
                    "Unrelated generic request changed",
                )?;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let state = service.state.lock().await;
            require(
                !blocks(&state, APP, &unrelated.id),
                "Unrelated export was denied",
            )?;
            require(state.events.get(APP).is_some_and(|events|events.iter().any(|record|matches!(&*record.event,Event::SessionRequested(row) if row.id==unrelated.id))),"Unrelated generic event lost")?;
        }
        host.accept_session(&unrelated.id).await.map_err(fail)?;
        host.close_session(&unrelated.id).await.map_err(fail)?;
        // Read protocol for the very same export remains an unrelated direct
        // native adapter route, and its actual requested claim opens normally.
        let read = visitor
            .open_session(
                Target::Device {
                    device_id: scope.device.clone(),
                },
                centeral_sdk::live_folder::PROTOCOL,
                SessionTransport::ReliableStream,
                BTreeMap::from([
                    (
                        "centeral.live_folder.export_id".into(),
                        scope.export.clone(),
                    ),
                    (
                        "centeral.live_folder.export_revision".into(),
                        scope.revision.to_string(),
                    ),
                ]),
            )
            .await
            .map_err(fail)?;
        let read_requested = loop {
            if let Some(row) = host.current_session(&read.id).await.map_err(fail)? {
                if row.status == SessionStatus::Requested {
                    break row;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        service
            .accept_folder_session(&approved, &read_requested)
            .await?;
        service
            .close_folder_adapter_session(&approved, &read.id)
            .await?;
        service
            .stop_and_join_folder_export(APP, &approved.id, approved.revision)
            .await?;
        Ok(())
    }
    #[tokio::test]
    #[ignore = "owned actual encrypted Android namespace rejection; no platform activation"]
    async fn actual_inactive_android_upload_namespace_denies_exact_offer_only() {
        let mut pair = OwnedMeshPair::new().expect("owned fixture");
        let result = {
            let f = exercise(&mut pair);
            tokio::pin!(f);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.as_mut().poll(cx)))
                {
                    Ok(value) => value,
                    Err(_) => {
                        std::task::Poll::Ready(Err("owned namespace fixture panicked".into()))
                    }
                }
            });
            tokio::time::timeout(Duration::from_secs(150), guarded).await
        };
        let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))),
            "owned namespace cleanup failed: {:?}",
            pair.owned_remaining()
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned namespace failed: {result:?}"
        );
    }
}

/// Private exact original upload-only root installation input from consumed
/// native durable draft receipt and trusted MyFM review. Never deserialized.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct RootInstallInput {
    pub(super) draft: String,
    pub(super) scope: centeral_sdk::android_upload_only::ReviewRequest,
    pub(super) grant: String,
    pub(super) root_identity: String,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
#[derive(Debug)]
pub(super) enum RootPublicationError {
    Denied,
    Uncommitted,
    CommittedUnconfirmed,
}
/// Produced only after actual native V4 persistence and directory barrier.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct RootInstallReceipt {
    original: Root,
    retirement_confirmed: std::sync::atomic::AtomicBool,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl RootInstallReceipt {
    pub(super) fn policy_revision(&self) -> u64 {
        self.original.policy_revision
    }
    pub(super) fn current(&self, state: &ServiceState) -> bool {
        self.original.phase == Phase::Live
            && state.local_public_key == self.original.key.account
            && state.current_device_id == self.original.key.device
            && self
                .original
                .peer_identity
                .as_ref()
                .is_some_and(|p| p.current(state, &self.original.peer_device))
            && state
                .android_upload_reservations
                .roots
                .iter()
                .any(|root| root == &self.original)
    }
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl RootInstallReceipt {
    pub(super) fn retire_session_original(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        ticket: &RequestedUploadTicket,
        actual_lease: Option<&str>,
        ack_digest: Option<&str>,
    ) -> std::result::Result<(), RootPublicationError> {
        use legacy_folder_reservations::{Publication, commit_reservation};
        let marker = state
            .android_upload_reservations
            .sessions
            .iter_mut()
            .find(|marker| marker.id == ticket.original.id)
            .ok_or(RootPublicationError::Denied)?;
        let mut expected = ticket.original.clone();
        expected.phase = marker.phase;
        expected.lease = marker.lease.clone();
        expected.settled = marker.settled;
        expected.recovery_required = marker.recovery_required;
        expected.ack_digest = marker.ack_digest.clone();
        if marker != &expected
            || marker.root != self.original.key
            || marker
                .lease
                .as_deref()
                .is_some_and(|lease| Some(lease) != actual_lease)
            || actual_lease.is_some_and(|lease| {
                !hex(lease, 64)
                    || lease == ticket.original.attempt
                    || lease == self.original.grant
                    || lease == self.original.root_identity
            })
        {
            return Err(RootPublicationError::Denied);
        }
        if ack_digest.is_some_and(|digest| !hex(digest, 64))
            || marker
                .ack_digest
                .as_deref()
                .is_some_and(|digest| Some(digest) != ack_digest)
        {
            return Err(RootPublicationError::Denied);
        }
        marker.phase = Phase::ColdRetired;
        if let Some(digest) = ack_digest {
            marker.ack_digest = Some(digest.into());
        }
        if let Some(lease) = actual_lease {
            marker.lease = Some(lease.into());
        }
        if state.sessions.iter().any(|row| {
            row.id == ticket.original.id
                && matches!(row.status, SessionStatus::Requested | SessionStatus::Open)
        }) {
            CenteralService::update_session(
                state,
                &self.original.key.app,
                &ticket.original.id,
                SessionStatus::Closed,
            )
            .map_err(|_| RootPublicationError::Denied)?;
        }
        match commit_reservation(service, state, sync_service_state_directory) {
            Publication::Durable => Ok(()),
            Publication::Uncommitted => Err(RootPublicationError::Uncommitted),
            Publication::CommittedUnconfirmed => Err(RootPublicationError::CommittedUnconfirmed),
        }
    }
    pub(super) fn settlement_for_attempt(
        &self,
        state: &ServiceState,
        attempt: &str,
    ) -> Option<super::android_upload_only::SessionSettlementReceipt> {
        let mut matches = state
            .android_upload_reservations
            .sessions
            .iter()
            .filter(|marker| {
                marker.root == self.original.key
                    && marker.attempt == attempt
                    && marker.settled
                    && marker.phase == Phase::ColdRetired
            });
        let marker = matches.next()?;
        if matches.next().is_some()
            || state.sessions.iter().any(|row| {
                row.id == marker.id
                    && !matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected)
            })
        {
            return None;
        }
        Some(super::android_upload_only::SessionSettlementReceipt {
            attempt: marker.attempt.clone(),
            session: marker.id.clone(),
            grant: self.original.grant.clone(),
            root_identity: self.original.root_identity.clone(),
            lease: marker.lease.clone(),
            ack_digest: marker.ack_digest.clone(),
            recovery_required: marker.recovery_required,
            native_workers_joined: true,
        })
    }
    pub(super) fn retirement_confirmed(&self) -> bool {
        self.retirement_confirmed
            .load(std::sync::atomic::Ordering::Acquire)
    }
    pub(super) fn no_retained_sessions(&self, state: &ServiceState) -> bool {
        state
            .android_upload_reservations
            .sessions
            .iter()
            .filter(|marker| marker.root == self.original.key)
            .all(|marker| marker.settled)
    }
    /// Actual original native/local broker ACK only; retained marker remains
    /// denial and exact historical recovery evidence, never reactivation.
    pub(super) fn retired_session_route_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        ticket: &RequestedUploadTicket,
    ) -> bool {
        let Some(marker) = state
            .android_upload_reservations
            .sessions
            .iter()
            .find(|marker| marker.id == ticket.original.id)
        else {
            return false;
        };
        let mut expected = ticket.original.clone();
        expected.phase = Phase::ColdRetired;
        expected.lease = marker.lease.clone();
        expected.settled = marker.settled;
        expected.recovery_required = marker.recovery_required;
        expected.ack_digest = marker.ack_digest.clone();
        marker == &expected
            && marker.root == self.original.key
            && state.sessions.iter().any(|row| {
                marker.native_matches(state, row)
                    && matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected)
            })
            && ticket.peer().ok().is_some_and(|peer| {
                service.own_device_route(state, peer).is_some_and(|route| {
                    route.account == self.original.key.account
                        && route.generation == ticket.original.generation
                })
            })
    }
    pub(super) fn settle_session_original(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        ticket: &RequestedUploadTicket,
        lease: Option<&str>,
        recovery_required: bool,
        ack_digest: Option<&str>,
    ) -> std::result::Result<(), RootPublicationError> {
        use legacy_folder_reservations::{Publication, commit_reservation};
        let marker = state
            .android_upload_reservations
            .sessions
            .iter_mut()
            .find(|marker| marker.id == ticket.original.id)
            .ok_or(RootPublicationError::Denied)?;
        let mut expected = ticket.original.clone();
        expected.phase = Phase::ColdRetired;
        expected.lease = marker.lease.clone();
        expected.settled = marker.settled;
        expected.recovery_required = marker.recovery_required;
        expected.ack_digest = marker.ack_digest.clone();
        if marker != &expected
            || marker.root != self.original.key
            || marker.lease.as_deref() != lease
            || marker.ack_digest.as_deref() != ack_digest
            || state.sessions.iter().any(|row| {
                row.id == marker.id
                    && !matches!(row.status, SessionStatus::Closed | SessionStatus::Rejected)
            })
            || (marker.settled && marker.recovery_required != recovery_required)
        {
            return Err(RootPublicationError::Denied);
        }
        let before = (marker.settled, marker.recovery_required);
        marker.settled = true;
        marker.recovery_required = recovery_required;
        let publication = commit_reservation(service, state, sync_service_state_directory);
        if !matches!(publication, Publication::Durable) {
            // Never claim runtime closure after an unconfirmed barrier.
            // Exact actual broker ACK remains retained by original actor.
            if let Some(marker) = state
                .android_upload_reservations
                .sessions
                .iter_mut()
                .find(|marker| marker.id == ticket.original.id)
            {
                marker.settled = before.0;
                marker.recovery_required = before.1;
            }
        }
        match publication {
            Publication::Durable => Ok(()),
            Publication::Uncommitted => Err(RootPublicationError::Uncommitted),
            Publication::CommittedUnconfirmed => Err(RootPublicationError::CommittedUnconfirmed),
        }
    }
    /// Exact original root retirement: no reopen or debt deletion. Close native
    /// admission before calling; actual in-flight broker joins remain separate.
    pub(super) fn retire(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
    ) -> std::result::Result<(), RootPublicationError> {
        use legacy_folder_reservations::{Publication, commit_reservation};
        let root = state
            .android_upload_reservations
            .roots
            .iter_mut()
            .find(|root| root.key == self.original.key)
            .ok_or(RootPublicationError::Denied)?;
        let mut expected = self.original.clone();
        expected.phase = root.phase;
        if root != &expected {
            return Err(RootPublicationError::Denied);
        }
        // Only a previous actual Durable barrier permits no-write idempotent
        // retirement; an uncertain earlier metadata commit is not closure.
        if self
            .retirement_confirmed
            .load(std::sync::atomic::Ordering::Acquire)
            && root.phase == Phase::ColdRetired
            && state
                .android_upload_reservations
                .sessions
                .iter()
                .filter(|m| m.root == self.original.key)
                .all(|m| m.phase == Phase::ColdRetired)
        {
            return Ok(());
        }
        root.phase = Phase::ColdRetired;
        for marker in &mut state.android_upload_reservations.sessions {
            if marker.root == self.original.key {
                marker.phase = Phase::ColdRetired;
            }
        }
        match commit_reservation(service, state, sync_service_state_directory) {
            Publication::Durable => {
                self.retirement_confirmed
                    .store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            }
            Publication::Uncommitted => Err(RootPublicationError::Uncommitted),
            Publication::CommittedUnconfirmed => Err(RootPublicationError::CommittedUnconfirmed),
        }
    }
}
/// Real private root install transaction, no read approval, no generic
/// capability. The prior actual durable draft remains original debt; Root
/// Live can become discoverable only when the original owner registers.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) fn install_reviewed_root(
    service: &CenteralService,
    state: &mut ServiceState,
    draft: &super::android_upload_drafts::NativeDraftReceipt,
    input: RootInstallInput,
) -> std::result::Result<RootInstallReceipt, RootPublicationError> {
    install_reviewed_root_with_barrier(service, state, draft, input, sync_service_state_directory)
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) fn install_reviewed_root_with_barrier(
    service: &CenteralService,
    state: &mut ServiceState,
    draft: &super::android_upload_drafts::NativeDraftReceipt,
    input: RootInstallInput,
    barrier: impl FnOnce(&std::path::Path) -> std::result::Result<(), String>,
) -> std::result::Result<RootInstallReceipt, RootPublicationError> {
    use legacy_folder_reservations::{Publication, commit_reservation};
    let record = &draft.record;
    let scope = &input.scope;
    if !draft.current(service, state)
        || scope.validate().is_err()
        || input.draft != record.draft
        || scope.account != record.account
        || scope.device != record.device
        || scope.peer_account != record.account
        || scope.peer_device != record.peer_device
        || scope.app != record.resource.app_id
        || scope.resource != record.resource.resource_id
        || Some(&scope.public_key) != record.public_key.as_ref()
        || scope.export != record.export
        || scope.revision != record.revision
        || scope.profile != record.profile
        || !hex(&input.grant, 64)
        || !hex(&input.root_identity, 64)
        || input.grant == input.root_identity
        || input.grant == input.draft
        || input.root_identity == input.draft
    {
        return Err(RootPublicationError::Denied);
    }
    let entity = resource_entity_id(&record.resource);
    // Dedicated resource must be metadata only and never advertised as a read
    // descriptor or inherited legacy upload offer. Existing unrelated resources
    // and old read/Linux owner behavior are not changed.
    if state.folder_advertisements.contains_key(&entity)
        || state.folder_upload_offers.contains_key(&entity)
        || state.folder_upload_alternates.contains_key(&entity)
    {
        return Err(RootPublicationError::Denied);
    }
    let root = Root {
        key: NamespaceKey {
            account: scope.account.clone(),
            device: scope.device.clone(),
            app: scope.app.clone(),
            export: scope.export.clone(),
            revision: scope.revision,
            protocol: upload::PROTOCOL.into(),
        },
        registration: record.registration.clone(),
        draft_nonce: Some(input.draft),
        peer_identity: Some(PeerIdentity {
            added_at: record.peer_added_at,
            pairing_epoch: record.pairing_epoch.clone(),
        }),
        resource: record.resource.clone(),
        public_key: scope.public_key.clone(),
        policy_revision: record.revision,
        root_identity: input.root_identity,
        grant: input.grant,
        peer_device: scope.peer_device.clone(),
        profile: scope.profile,
        service_instance: record.service_instance.clone(),
        android_generation: record.android_generation.clone(),
        platform_owner_nonce: record.fgs_nonce.clone(),
        account_generation: record.account_generation,
        package: record.package.clone(),
        uid: record.uid,
        signer: record.signer.clone(),
        install_epoch: record.install_epoch.clone(),
        phase: Phase::Live,
    };
    if !root.valid()
        || !root
            .peer_identity
            .as_ref()
            .is_some_and(|p| p.current(state, &root.peer_device))
        || state.android_upload_reservations.roots.len() >= ROOTS
        || state
            .android_upload_reservations
            .roots
            .iter()
            .any(|existing| {
                existing.key == root.key
                    || existing.draft_nonce == root.draft_nonce
                    || existing.grant == root.grant
                    || existing.root_identity == root.root_identity
            })
        || state.sessions.iter().any(|row| {
            root.key.matches(state, row)
                && matches!(row.status, SessionStatus::Requested | SessionStatus::Open)
        })
    {
        return Err(RootPublicationError::Denied);
    }
    state.android_upload_reservations.roots.push(root.clone());
    match commit_reservation(service, state, barrier) {
        Publication::Durable => Ok(RootInstallReceipt {
            original: root,
            retirement_confirmed: std::sync::atomic::AtomicBool::new(false),
        }),
        Publication::Uncommitted => {
            state.android_upload_reservations.roots.pop();
            Err(RootPublicationError::Uncommitted)
        }
        Publication::CommittedUnconfirmed => {
            if let Some(saved) = state.android_upload_reservations.roots.last_mut() {
                saved.phase = Phase::ColdRetired;
            }
            Err(RootPublicationError::CommittedUnconfirmed)
        }
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
pub(super) fn test_install_with_failed_directory_barrier(
    service: &CenteralService,
    state: &mut ServiceState,
    draft: &super::android_upload_drafts::NativeDraftReceipt,
    input: RootInstallInput,
) -> std::result::Result<RootInstallReceipt, RootPublicationError> {
    install_reviewed_root_with_barrier(service, state, draft, input, |_| {
        Err("Owned synthetic post-commit directory barrier failure".into())
    })
}
/// Exact original native inbound request and persisted marker. Never a raw
/// app/session ID permit, serializable DTO or replacement transport authority.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct RequestedUploadTicket {
    original: SessionDebt,
    record: SessionRecord,
    open_dispatched: bool,
    joined_lease: Option<String>,
    lease_published: bool,
    last_journal_revision: u64,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl RequestedUploadTicket {
    pub(super) fn open_dispatched(&self) -> bool {
        self.open_dispatched
    }
    pub(super) fn joined_lease(&self) -> Option<&str> {
        self.joined_lease.as_deref()
    }
    pub(super) fn created_at(&self) -> u64 {
        self.original.created_at
    }
    pub(super) fn lease(&self) -> Option<&str> {
        self.original.lease.as_deref()
    }
    pub(super) fn journal_revision(&self) -> u64 {
        self.last_journal_revision
    }

    pub(super) fn session_id(&self) -> &str {
        &self.original.id
    }
    pub(super) fn attempt(&self) -> &str {
        &self.original.attempt
    }
    pub(super) fn generation(&self) -> u64 {
        self.original.generation
    }
    pub(super) fn peer(&self) -> std::result::Result<[u8; 32], String> {
        decode_public_key(&self.original.peer_device)
    }
}
/// Private actual joined original MyFM lease/journal proof. Only trusted FGS
/// owner with retained worker result and verified original durable journal may
/// create it. No generic/API constructor is installed by this prerequisite.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct DurableBrokerLease {
    session: String,
    attempt: String,
    grant: String,
    root_identity: String,
    lease: String,
    journal: super::folder_upload_android_journal::VerifiedJournalFrame,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct VerifiedPendingOpen {
    session: String,
    attempt: String,
    journal: super::folder_upload_android_journal::VerifiedJournalFrame,
}
/// Actual original joined signed MyFM worker result. Only private in-process
/// original FGS adapter constructs this after retaining real Binder result;
/// no serde or raw API constructor. Exact ticket correlation is mandatory.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct JoinedBrokerLease {
    pub(super) session: String,
    pub(super) attempt: String,
    pub(super) lease: String,
    pub(super) grant: String,
    pub(super) root_identity: String,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
type DedicatedBrokerBinding = super::folder_read::upload::android_broker::BrokerBinding;
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct OwnedJournalExpectation {
    attempt: String,
    grant: String,
    root_identity: String,
    service_instance: String,
    android_provider_generation: String,
    account: String,
    account_generation: u64,
    fgs_owner_nonce: String,
    uid: u32,
    install_epoch: String,
    binding: Vec<u8>,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl OwnedJournalExpectation {
    pub(super) fn verify(
        &self,
        journal: &super::folder_upload_android_root::OriginalMobileJournalRoot,
        frame: super::folder_upload_android_journal::ExpectedFrame<'_>,
        revision: u64,
        digest: [u8; 32],
    ) -> std::result::Result<
        super::folder_upload_android_journal::VerifiedJournalFrame,
        RootPublicationError,
    > {
        let header = super::folder_upload_android_journal::ExpectedJournalHeader {
            attempt: &self.attempt,
            grant: &self.grant,
            root_identity: &self.root_identity,
            service_instance: &self.service_instance,
            android_provider_generation: &self.android_provider_generation,
            account: &self.account,
            account_generation: self.account_generation,
            fgs_owner_nonce: &self.fgs_owner_nonce,
            uid: self.uid,
            install_epoch: &self.install_epoch,
            native_binding_bytes: &self.binding,
        };
        journal
            .verify_frame(|fd| {
                super::folder_upload_android_journal::verify(fd, &header, frame, revision, digest)
            })
            .map_err(|_| RootPublicationError::Denied)
    }
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct PendingOpenSeed {
    header: OwnedJournalExpectation,
    session: String,
    attempt: String,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl PendingOpenSeed {
    pub(super) fn verify(
        self,
        journal: &super::folder_upload_android_root::OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> std::result::Result<VerifiedPendingOpen, RootPublicationError> {
        let proof = self.header.verify(
            journal,
            super::folder_upload_android_journal::ExpectedFrame::OpenPending,
            revision,
            digest,
        )?;
        Ok(VerifiedPendingOpen {
            session: self.session,
            attempt: self.attempt,
            journal: proof,
        })
    }
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct JoinedLeaseSeed {
    header: OwnedJournalExpectation,
    session: String,
    attempt: String,
    grant: String,
    root_identity: String,
    lease: String,
    body: [u8; 64],
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl JoinedLeaseSeed {
    pub(super) fn verify(
        self,
        journal: &super::folder_upload_android_root::OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> std::result::Result<DurableBrokerLease, RootPublicationError> {
        let proof = self.header.verify(
            journal,
            super::folder_upload_android_journal::ExpectedFrame::OpenJoined(&self.body),
            revision,
            digest,
        )?;
        Ok(DurableBrokerLease {
            session: self.session,
            attempt: self.attempt,
            grant: self.grant,
            root_identity: self.root_identity,
            lease: self.lease,
            journal: proof,
        })
    }
}

#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl RootInstallReceipt {
    /// Called from actual authenticated peer event before any generic insertion.
    /// The private ActualRequest already checked exact upload-only owner/profile.
    /// No read FolderPolicy/claim, resource read permission or generic fallback.
    pub(super) fn persist_requested(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        actual: super::android_upload_only::ActualRequest,
    ) -> std::result::Result<RequestedUploadTicket, RootPublicationError> {
        use legacy_folder_reservations::{Publication, commit_reservation};
        let row = actual.record;
        let peer = actual.peer;
        let generation = actual.generation;
        if !self.current(state)
            || actual.policy_revision != self.original.policy_revision
            || self.original.peer_device != hex::encode(peer)
            || service.peer_event_generation != Some((peer, generation))
            || service.own_device_route(state, peer).is_none_or(|r| {
                r.account != self.original.key.account || r.generation != generation
            })
            || !self.original.key.matches(state, &row)
            || row.status != SessionStatus::Requested
            || state.sessions.iter().any(|s| s.id == row.id)
            || state.session_routes.contains_key(&row.id)
            || state.android_upload_reservations.contains(&row.id)
            || state.android_upload_reservations.sessions.len() >= SESSIONS
        {
            return Err(RootPublicationError::Denied);
        }
        let route = SessionRoute {
            controlled: None,
            account_public_key: self.original.key.account.clone(),
            device_id: Some(hex::encode(peer)),
            initiated_by_local: false,
            status: SessionStatus::Requested,
        };
        if !CenteralService::session_route_capacity_available(state, &row.id, &route) {
            return Err(RootPublicationError::Denied);
        }
        let marker = SessionDebt {
            id: row.id.clone(),
            root: self.original.key.clone(),
            peer_device: hex::encode(peer),
            created_at: row.created_at,
            generation,
            request_fingerprint: request_fingerprint(&row).ok_or(RootPublicationError::Denied)?,
            attempt: hex::encode(rand::random::<[u8; 32]>()),
            lease: None,
            phase: Phase::Live,
            settled: false,
            recovery_required: false,
            ack_digest: None,
        };
        if marker.attempt == self.original.grant
            || marker.attempt == self.original.root_identity
            || self.original.draft_nonce.as_ref() == Some(&marker.attempt)
        {
            return Err(RootPublicationError::Denied);
        }
        let capacity =
            CenteralService::ensure_session_capacity(state).ok_or(RootPublicationError::Denied)?;
        state.sessions.push(row.clone());
        state.session_routes.insert(row.id.clone(), vec![route]);
        state
            .android_upload_reservations
            .sessions
            .push(marker.clone());
        match commit_reservation(service, state, sync_service_state_directory) {
            Publication::Durable => Ok(RequestedUploadTicket {
                original: marker,
                record: row,
                open_dispatched: false,
                joined_lease: None,
                lease_published: false,
                last_journal_revision: 0,
            }),
            Publication::Uncommitted => {
                state.sessions.retain(|s| s.id != row.id);
                state.session_routes.remove(&row.id);
                state
                    .android_upload_reservations
                    .sessions
                    .retain(|s| s.id != row.id);
                restore_session_capacity(state, capacity);
                Err(RootPublicationError::Uncommitted)
            }
            Publication::CommittedUnconfirmed => {
                if let Some(saved) = state
                    .android_upload_reservations
                    .sessions
                    .iter_mut()
                    .find(|m| m.id == row.id)
                {
                    saved.phase = Phase::ColdRetired;
                }
                Err(RootPublicationError::CommittedUnconfirmed)
            }
        }
    }
    pub(super) fn open_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        ticket: &RequestedUploadTicket,
    ) -> bool {
        self.current(state)
            && ticket.lease_published
            && ticket.original.lease.is_some()
            && ticket.original.phase == Phase::Live
            && state
                .android_upload_reservations
                .sessions
                .iter()
                .any(|marker| marker == &ticket.original)
            && state.sessions.iter().any(|row| {
                row.status == SessionStatus::Open
                    && CenteralService::same_session_identity(row, &ticket.record)
                    && ticket.original.native_matches(state, row)
            })
            && state.session_routes.get(&ticket.original.id).is_some_and(
                |routes| matches!(routes.as_slice(),[route] if route.status==SessionStatus::Open),
            )
            && ticket.peer().ok().is_some_and(|peer| {
                service.own_device_route(state, peer).is_some_and(|route| {
                    route.account == self.original.key.account
                        && route.generation == ticket.original.generation
                })
            })
    }
    pub(super) fn requested_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        ticket: &RequestedUploadTicket,
    ) -> bool {
        let original = &ticket.original;
        self.current(state)&&original.root==self.original.key&&original.phase==Phase::Live&&state.android_upload_reservations.sessions.iter().any(|m|m==original)&&state.sessions.iter().any(|row|row.status==SessionStatus::Requested&&CenteralService::same_session_identity(row,&ticket.record)&&original.native_matches(state,row))&&state.session_routes.get(&original.id).is_some_and(|routes|matches!(routes.as_slice(),[route] if route.status==SessionStatus::Requested))&&ticket.peer().ok().is_some_and(|peer|service.own_device_route(state,peer).is_some_and(|route|route.account==self.original.key.account&&route.generation==original.generation))
    }
    /// Actual acquired original lease retained in the native ticket even if
    /// publication fails, so caller may only reconcile/retire it (never reopen).
    /// The typed FGS must first independently verify/force its own original
    /// journal and retain the external joined result, then supply this proof.
    pub(super) fn persist_acquired_lease(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        ticket: &mut RequestedUploadTicket,
        proof: DurableBrokerLease,
    ) -> std::result::Result<(), RootPublicationError> {
        use legacy_folder_reservations::{Publication, commit_reservation};
        if !self.requested_current(service, state, ticket)
            || !ticket.open_dispatched
            || ticket.lease_published
            || ticket.original.lease.is_some()
            || ticket.joined_lease.as_deref() != Some(proof.lease.as_str())
            || proof.session != ticket.original.id
            || proof.attempt != ticket.original.attempt
            || proof.grant != self.original.grant
            || proof.root_identity != self.original.root_identity
            || !hex(&proof.lease, 64)
            || proof.lease == proof.attempt
            || proof.lease == proof.grant
            || proof.lease == proof.root_identity
            || self.original.draft_nonce.as_ref() == Some(&proof.lease)
            || proof.journal.revision() <= ticket.last_journal_revision
        {
            return Err(RootPublicationError::Denied);
        }
        let saved = state
            .android_upload_reservations
            .sessions
            .iter_mut()
            .find(|m| m.id == ticket.original.id)
            .ok_or(RootPublicationError::Denied)?;
        saved.lease = Some(proof.lease.clone());
        ticket.original.lease = Some(proof.lease);
        ticket.last_journal_revision = proof.journal.revision();
        match commit_reservation(service, state, sync_service_state_directory) {
            Publication::Durable => {
                ticket.lease_published = true;
                Ok(())
            }
            Publication::Uncommitted => Err(RootPublicationError::Uncommitted),
            Publication::CommittedUnconfirmed => {
                if let Some(saved) = state
                    .android_upload_reservations
                    .sessions
                    .iter_mut()
                    .find(|m| m.id == ticket.original.id)
                {
                    saved.phase = Phase::ColdRetired;
                }
                Err(RootPublicationError::CommittedUnconfirmed)
            }
        }
    }
}

#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl RootInstallReceipt {
    pub(super) fn binding(
        &self,
        ticket: &RequestedUploadTicket,
    ) -> std::result::Result<DedicatedBrokerBinding, RootPublicationError> {
        if ticket.original.root != self.original.key
            || ticket.original.peer_device != self.original.peer_device
        {
            return Err(RootPublicationError::Denied);
        };
        Ok(DedicatedBrokerBinding {
            provider: self.original.service_instance.clone(),
            account: self.original.key.account.clone(),
            device: self.original.key.device.clone(),
            app: self.original.key.app.clone(),
            resource: self.original.resource.resource_id.clone(),
            public_key: self.original.public_key.clone(),
            export: self.original.key.export.clone(),
            revision: self.original.key.revision,
            root_identity: self.original.root_identity.clone(),
            session: ticket.original.id.clone(),
            peer_account: self.original.key.account.clone(),
            peer_device: self.original.peer_device.clone(),
            profile: self.original.profile,
            registration_revision: self.original.registration.registration_revision.clone(),
            protocol: upload::PROTOCOL.into(),
        })
    }
    pub(super) fn binding_bytes(
        &self,
        ticket: &RequestedUploadTicket,
    ) -> std::result::Result<Vec<u8>, RootPublicationError> {
        serde_json::to_vec(&self.binding(ticket)?).map_err(|_| RootPublicationError::Denied)
    }
    pub(super) fn expected_header<'a>(
        &'a self,
        ticket: &'a RequestedUploadTicket,
        binding: &'a [u8],
    ) -> super::folder_upload_android_journal::ExpectedJournalHeader<'a> {
        super::folder_upload_android_journal::ExpectedJournalHeader {
            attempt: &ticket.original.attempt,
            grant: &self.original.grant,
            root_identity: &self.original.root_identity,
            service_instance: &self.original.service_instance,
            android_provider_generation: &self.original.android_generation,
            account: &self.original.key.account,
            account_generation: self.original.account_generation,
            fgs_owner_nonce: &self.original.platform_owner_nonce,
            uid: self.original.uid,
            install_epoch: &self.original.install_epoch,
            native_binding_bytes: binding,
        }
    }
    pub(super) fn owned_journal_expectation(
        &self,
        ticket: &RequestedUploadTicket,
    ) -> std::result::Result<OwnedJournalExpectation, RootPublicationError> {
        let binding = self.binding_bytes(ticket)?;
        let h = self.expected_header(ticket, &binding);
        Ok(OwnedJournalExpectation {
            attempt: h.attempt.into(),
            grant: h.grant.into(),
            root_identity: h.root_identity.into(),
            service_instance: h.service_instance.into(),
            android_provider_generation: h.android_provider_generation.into(),
            account: h.account.into(),
            account_generation: h.account_generation,
            fgs_owner_nonce: h.fgs_owner_nonce.into(),
            uid: h.uid,
            install_epoch: h.install_epoch.into(),
            binding,
        })
    }
    pub(super) fn pending_open_seed(
        &self,
        ticket: &RequestedUploadTicket,
    ) -> std::result::Result<PendingOpenSeed, RootPublicationError> {
        if ticket.open_dispatched || ticket.original.lease.is_some() {
            return Err(RootPublicationError::Denied);
        }
        Ok(PendingOpenSeed {
            header: self.owned_journal_expectation(ticket)?,
            session: ticket.original.id.clone(),
            attempt: ticket.original.attempt.clone(),
        })
    }
    pub(super) fn joined_lease_seed(
        &self,
        ticket: &RequestedUploadTicket,
    ) -> std::result::Result<JoinedLeaseSeed, RootPublicationError> {
        let lease = ticket
            .joined_lease
            .as_ref()
            .ok_or(RootPublicationError::Denied)?;
        if !ticket.open_dispatched || ticket.original.lease.is_some() {
            return Err(RootPublicationError::Denied);
        }
        let bytes = hex::decode(lease).map_err(|_| RootPublicationError::Denied)?;
        if bytes.len() != 32 {
            return Err(RootPublicationError::Denied);
        }
        let mut body = [0u8; 64];
        body[..32].copy_from_slice(&bytes);
        body[32..].copy_from_slice(&self.joined_open_digest(ticket)?);
        Ok(JoinedLeaseSeed {
            header: self.owned_journal_expectation(ticket)?,
            session: ticket.original.id.clone(),
            attempt: ticket.original.attempt.clone(),
            grant: self.original.grant.clone(),
            root_identity: self.original.root_identity.clone(),
            lease: lease.clone(),
            body,
        })
    }
    /// Actual verifier runs on original retained CE descriptor outside service
    /// state lock, exact native serialized binding and original opening nonce.
    pub(super) fn verify_open_pending(
        &self,
        ticket: &RequestedUploadTicket,
        journal: &super::folder_upload_android_root::OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> std::result::Result<VerifiedPendingOpen, RootPublicationError> {
        self.pending_open_seed(ticket)?
            .verify(journal, revision, digest)
    }
    /// State/root/peer generation rechecked after actual journal verification.
    pub(super) fn admit_open(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        ticket: &mut RequestedUploadTicket,
        proof: VerifiedPendingOpen,
    ) -> std::result::Result<(), RootPublicationError> {
        if !self.requested_current(service, state, ticket)
            || ticket.open_dispatched
            || proof.session != ticket.original.id
            || proof.attempt != ticket.original.attempt
            || proof.journal.revision() <= ticket.last_journal_revision
        {
            return Err(RootPublicationError::Denied);
        }
        ticket.open_dispatched = true;
        ticket.last_journal_revision = proof.journal.revision();
        Ok(())
    }
    /// Actual original joined external result retained even if later journal
    /// fsync/verification fails. No replacement open or guessed absence.
    pub(super) fn note_joined_lease(
        &self,
        ticket: &mut RequestedUploadTicket,
        joined: JoinedBrokerLease,
    ) -> std::result::Result<[u8; 32], RootPublicationError> {
        if !ticket.open_dispatched
            || ticket.joined_lease.is_some()
            || ticket.original.lease.is_some()
            || joined.session != ticket.original.id
            || joined.attempt != ticket.original.attempt
            || joined.grant != self.original.grant
            || joined.root_identity != self.original.root_identity
            || !hex(&joined.lease, 64)
            || joined.lease == joined.attempt
            || joined.lease == joined.grant
            || joined.lease == joined.root_identity
            || self.original.draft_nonce.as_ref() == Some(&joined.lease)
        {
            return Err(RootPublicationError::Denied);
        }
        ticket.joined_lease = Some(joined.lease);
        self.joined_open_digest(ticket)
    }
    fn joined_open_digest(
        &self,
        ticket: &RequestedUploadTicket,
    ) -> std::result::Result<[u8; 32], RootPublicationError> {
        let lease = ticket
            .joined_lease
            .as_ref()
            .ok_or(RootPublicationError::Denied)?;
        let binding = self.binding_bytes(ticket)?;
        let mut hash = Sha256::new();
        hash.update(b"centeral-myfm-original-upload-open-v1");
        for fact in [
            binding.as_slice(),
            ticket.original.attempt.as_bytes(),
            self.original.grant.as_bytes(),
            lease.as_bytes(),
        ] {
            hash.update((fact.len() as u64).to_be_bytes());
            hash.update(fact);
        }
        Ok(hash.finalize().into())
    }

    pub(super) fn verify_joined_lease(
        &self,
        ticket: &RequestedUploadTicket,
        journal: &super::folder_upload_android_root::OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> std::result::Result<DurableBrokerLease, RootPublicationError> {
        self.joined_lease_seed(ticket)?
            .verify(journal, revision, digest)
    }
}

#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl RootInstallReceipt {
    /// Dedicated upload-only native Open. No FolderRead registry or read policy.
    /// Original lease must already be actually durable; reserve exact original
    /// queue generation before state/owner lock, then persist original row and
    /// commit under the same gates. No external Binder IO or await under locks.
    pub(super) async fn reserve_accept_original<G>(
        &self,
        service: &CenteralService,
        ticket: &RequestedUploadTicket,
        before_open: impl FnOnce(&ServiceState) -> std::result::Result<G, RootPublicationError>,
        still_current: impl FnOnce(&ServiceState) -> bool,
    ) -> std::result::Result<
        Arc<tokio::sync::Mutex<crate::net::retained_frame::RetainedPeerFrame>>,
        RootPublicationError,
    > {
        use legacy_folder_reservations::{Publication, commit_reservation};
        if !ticket.lease_published || ticket.original.lease.is_none() || !ticket.open_dispatched {
            return Err(RootPublicationError::Denied);
        }
        let peer = ticket.peer().map_err(|_| RootPublicationError::Denied)?;
        let network = service
            .network
            .as_ref()
            .ok_or(RootPublicationError::Denied)?;
        let frame = PeerFrame::SessionState {
            app_id: self.original.key.app.clone(),
            session_id: ticket.original.id.clone(),
            status: SessionStatus::Open,
        };
        let (bytes, _permit) = service
            .serialize_peer_value(&frame, "Original Android upload Open exceeds frame")
            .await
            .map_err(|_| RootPublicationError::Denied)?;
        let reservation = network
            .reserve_shared(peer, Some(ticket.original.generation), bytes)
            .await
            .map_err(|_| RootPublicationError::Denied)?;
        let pending = {
            let mut state = service.state.lock().await;
            let _owner_guard = before_open(&state)?;
            if !self.requested_current(service, &state, ticket) || !ticket.lease_published {
                return Err(RootPublicationError::Denied);
            }
            let rollback = snapshot_existing_session_state(
                &state,
                &self.original.key.app,
                &ticket.original.id,
            )
            .ok_or(RootPublicationError::Denied)?;
            let (_, event) = CenteralService::update_session(
                &mut state,
                &self.original.key.app,
                &ticket.original.id,
                SessionStatus::Open,
            )
            .map_err(|_| RootPublicationError::Denied)?;
            match commit_reservation(service, &state, sync_service_state_directory) {
                Publication::Durable => {}
                Publication::Uncommitted => {
                    restore_existing_session_state(&mut state, rollback);
                    if let Some(event) = event {
                        restore_app_event_push(&mut state, event);
                    }
                    return Err(RootPublicationError::Uncommitted);
                }
                Publication::CommittedUnconfirmed => {
                    if let Some(marker) = state
                        .android_upload_reservations
                        .sessions
                        .iter_mut()
                        .find(|m| m.id == ticket.original.id)
                    {
                        marker.phase = Phase::ColdRetired;
                    }
                    return Err(RootPublicationError::CommittedUnconfirmed);
                }
            }
            if !still_current(&state) {
                // Open was persisted but never sent. Retain exact debt and
                // fail closed rather than rolling back a committed registry.
                if let Some(marker) = state
                    .android_upload_reservations
                    .sessions
                    .iter_mut()
                    .find(|marker| marker.id == ticket.original.id)
                {
                    marker.phase = Phase::ColdRetired;
                }
                let _ = commit_reservation(service, &state, sync_service_state_directory);
                return Err(RootPublicationError::CommittedUnconfirmed);
            }
            reservation
                .commit()
                .map_err(|_| RootPublicationError::CommittedUnconfirmed)?
                .retain()
        };
        Ok(Arc::new(tokio::sync::Mutex::new(pending)))
    }
}

#[cfg(test)]
pub(super) fn test_root_exists(state: &ServiceState, draft: &str) -> bool {
    state
        .android_upload_reservations
        .roots
        .iter()
        .any(|root| root.draft_nonce.as_deref() == Some(draft))
}
#[cfg(test)]
pub(super) fn test_root_cold_retired(state: &ServiceState, draft: &str) -> bool {
    state
        .android_upload_reservations
        .roots
        .iter()
        .any(|root| root.draft_nonce.as_deref() == Some(draft) && root.phase == Phase::ColdRetired)
}

// Owned test-only construction from actual synthetic broker and native review.
// No production constructor, raw entry or Android grant. All mutations use the
// same real guarded registry commit and directory publication barrier.
#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
pub(in crate::service) mod e2e_test {
    use super::*;
    use legacy_folder_reservations::{Publication, commit_reservation};
    pub(in crate::service) fn install(
        service: &CenteralService,
        state: &mut ServiceState,
        approved: &super::super::folder_read::ApprovedExport,
        registration: AppRegistrationBinding,
        peer: String,
        grant: String,
        profile: upload::UploadProfile,
        android_generation: String,
        fgs_nonce: String,
        install_epoch: String,
    ) -> std::result::Result<(), String> {
        let root = Root {
            key: NamespaceKey {
                account: approved.account.clone(),
                device: approved.device.clone(),
                app: approved.app.clone(),
                export: approved.id.clone(),
                revision: approved.revision,
                protocol: upload::PROTOCOL.into(),
            },
            registration,
            resource: approved.resource.clone(),
            public_key: approved.public_key.clone(),
            policy_revision: 1,
            root_identity: approved.root_identity.clone(),
            grant,
            peer_device: peer,
            profile,
            service_instance: service.persistent_forward_instance.clone(),
            android_generation,
            platform_owner_nonce: fgs_nonce,
            account_generation: 1,
            package: MYFM_PACKAGE.into(),
            uid: 1234,
            signer: MYFM_SIGNER.into(),
            install_epoch,
            draft_nonce: None,
            peer_identity: None,
            phase: Phase::Live,
        };
        if !root.valid()
            || !hex(&root.grant, 64)
            || root.grant == root.root_identity
            || !state.android_upload_reservations.is_empty()
            || state.sessions.iter().any(|row| {
                root.key.matches(state, row)
                    && matches!(row.status, SessionStatus::Requested | SessionStatus::Open)
            })
        {
            return Err("Owned test root scope unavailable".into());
        }
        state.android_upload_reservations.roots.push(root);
        match commit_reservation(service, state, sync_service_state_directory) {
            Publication::Durable => Ok(()),
            Publication::Uncommitted => {
                state.android_upload_reservations.roots.clear();
                Err("Owned root reservation uncommitted".into())
            }
            Publication::CommittedUnconfirmed => {
                state.android_upload_reservations.roots[0].phase = Phase::ColdRetired;
                Err("Owned root publication uncertain".into())
            }
        }
    }
    pub(in crate::service) fn persist_offer(
        service: &CenteralService,
        state: &mut ServiceState,
        peer: [u8; 32],
        admitted_account: &str,
        row: &SessionRecord,
    ) -> std::result::Result<String, String> {
        let root = state
            .android_upload_reservations
            .roots
            .iter()
            .find(|root| root.key.matches(state, row))
            .ok_or("Owned root absent")?;
        let generation = service
            .own_device_route(state, peer)
            .filter(|r| {
                r.account == admitted_account
                    && service.peer_event_generation == Some((peer, r.generation))
            })
            .ok_or("Actual original peer route absent")?
            .generation;
        if root.phase != Phase::Live
            || root.peer_device != hex::encode(peer)
            || root.key.account != admitted_account
            || row.status != SessionStatus::Requested
            || state.sessions.iter().any(|s| s.id == row.id)
            || state.session_routes.contains_key(&row.id)
            || state.android_upload_reservations.contains(&row.id)
            || state.android_upload_reservations.sessions.len() >= SESSIONS
            || service
                .app_registration_binding(state, APP)
                .ok()
                .flatten()
                .as_ref()
                != Some(&root.registration)
        {
            return Err("Owned original upload offer denied".into());
        }
        let route = SessionRoute {
            controlled: None,
            account_public_key: admitted_account.into(),
            device_id: Some(hex::encode(peer)),
            initiated_by_local: false,
            status: SessionStatus::Requested,
        };
        if !CenteralService::session_route_capacity_available(state, &row.id, &route) {
            return Err("Owned route capacity unavailable".into());
        }
        let attempt = hex::encode(rand::random::<[u8; 32]>());
        let marker = SessionDebt {
            id: row.id.clone(),
            root: root.key.clone(),
            peer_device: hex::encode(peer),
            created_at: row.created_at,
            generation,
            request_fingerprint: request_fingerprint(row)
                .ok_or("Original request fingerprint absent")?,
            attempt: attempt.clone(),
            lease: None,
            phase: Phase::Live,
            settled: false,
            recovery_required: false,
            ack_digest: None,
        };
        let capacity = CenteralService::ensure_session_capacity(state)
            .ok_or("Owned session capacity unavailable")?;
        state.sessions.push(row.clone());
        state.session_routes.insert(row.id.clone(), vec![route]);
        state.android_upload_reservations.sessions.push(marker);
        match commit_reservation(service, state, sync_service_state_directory) {
            Publication::Durable => Ok(attempt),
            Publication::Uncommitted => {
                state.sessions.retain(|s| s.id != row.id);
                state.session_routes.remove(&row.id);
                state
                    .android_upload_reservations
                    .sessions
                    .retain(|s| s.id != row.id);
                restore_session_capacity(state, capacity);
                Err("Owned offer reservation uncommitted".into())
            }
            Publication::CommittedUnconfirmed => {
                if let Some(marker) = state
                    .android_upload_reservations
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == row.id)
                {
                    marker.phase = Phase::ColdRetired;
                }
                Err("Owned offer publication uncertain".into())
            }
        }
    }
    pub(in crate::service) fn marker_attempt(
        state: &ServiceState,
        session: &str,
        attempt: &str,
    ) -> bool {
        state.android_upload_reservations.sessions.iter().any(|s| {
            s.id == session && s.attempt == attempt && s.phase == Phase::Live && s.lease.is_none()
        })
    }
    pub(in crate::service) fn lease_current(
        state: &ServiceState,
        session: &str,
        attempt: &str,
        lease: &str,
    ) -> bool {
        state.android_upload_reservations.sessions.iter().any(|s| {
            s.id == session
                && s.attempt == attempt
                && s.phase == Phase::Live
                && s.lease.as_deref() == Some(lease)
        })
    }
    pub(in crate::service) fn persist_lease(
        service: &CenteralService,
        state: &mut ServiceState,
        session: &str,
        attempt: &str,
        lease: &str,
    ) -> std::result::Result<(), String> {
        if !hex(lease, 64) || lease == attempt || !marker_attempt(state, session, attempt) {
            return Err("Original owned broker lease changed".into());
        }
        let marker = state
            .android_upload_reservations
            .sessions
            .iter_mut()
            .find(|s| s.id == session)
            .unwrap();
        marker.lease = Some(lease.into());
        match commit_reservation(service, state, sync_service_state_directory) {
            Publication::Durable => Ok(()),
            Publication::Uncommitted => {
                Err("Actual acquired broker lease remains unpublished".into())
            }
            Publication::CommittedUnconfirmed => {
                Err("Actual acquired broker lease publication uncertain".into())
            }
        }
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
mod outgoing_storage_tests {
    use super::*;
    use centeral_sdk::protocol::{AppRegistration,SessionOperationId};
    #[tokio::test]
    async fn actual_outgoing_v4_original_status_and_no_replay_cold() {
        let fixture = tempfile::tempdir().unwrap();
        let key = [0x42u8; 32];
        let service =
            CenteralService::open_with_state_key(fixture.path().to_path_buf(), Some(key)).unwrap();
        let account = hex::encode(
            SigningKey::from_bytes(&[0x43; 32])
                .verifying_key()
                .to_bytes(),
        );
        service.set_local_public_key(account.clone()).await.unwrap();
        assert!(matches!(
            service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned outgoing upload fence".into(),
                        protocols: vec![upload::PROTOCOL.into()]
                    })
                )
                .await,
            Response::App(_)
        ));
        let peer = hex::encode(
            SigningKey::from_bytes(&[0x44; 32])
                .verifying_key()
                .to_bytes(),
        );
        let operation = SessionOperationId {
            namespace: "d".repeat(32),
            sequence: 1,
        };
        let (original, other) = {
            let mut state = service.state.lock().await;
            assert!(!requires_guarded_format(&state));
            let mut metadata = BTreeMap::from([
                (
                    "centeral.live_folder.export_id".into(),
                    "owned-upload-root".into(),
                ),
                ("centeral.live_folder.export_revision".into(), "1".into()),
                (
                    centeral_sdk::android_upload_only::OUTGOING_MARKER.into(),
                    centeral_sdk::android_upload_only::OUTGOING_MARKER_VALUE.into(),
                ),
            ]);
            upload::UploadProfile::streaming()
                .bind_metadata(&mut metadata)
                .unwrap();
            let original = SessionRecord {
                id: "owned-outgoing-marker".into(),
                owner_app: APP.into(),
                target: Target::Device {
                    device_id: peer.clone(),
                },
                protocol: upload::PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                metadata,
                created_at: 1,
            };
            let mut other = original.clone();
            other.id = "owned-unrelated-row".into();
            other
                .metadata
                .remove(centeral_sdk::android_upload_only::OUTGOING_MARKER);
            for row in [&original, &other] {
                state.sessions.push(row.clone());
                state.session_routes.insert(
                    row.id.clone(),
                    vec![SessionRoute {
                        controlled: None,
                        account_public_key: account.clone(),
                        device_id: Some(peer.clone()),
                        initiated_by_local: true,
                        status: SessionStatus::Requested,
                    }],
                );
            }
            state
                .session_operations
                .entry(APP.into())
                .or_default()
                .entry(operation.namespace.clone())
                .or_default()
                .sessions
                .insert(operation.sequence, original.id.clone());
            let prior = reserve_outgoing_format(&mut state);
            assert!(!prior);
            restore_uncommitted_outgoing_format(&mut state, prior);
            assert!(!requires_guarded_format(&state));
            reserve_outgoing_format(&mut state);
            assert!(persist_state(fixture.path(), &state, None).is_err());
            persist_state(fixture.path(), &state, Some(&key)).unwrap();
            sync_service_state_directory(fixture.path()).unwrap();
            (original, other)
        };
        let path = state_path(fixture.path());
        let exact = std::fs::read(&path).unwrap();
        assert!(exact.starts_with(ANDROID_UPLOAD_REGISTRY_MAGIC));
        if let Some(out) = std::env::var_os("CENTERAL_OUTGOING_OWNED_FIXTURE_OUT") {
            std::fs::write(out, &exact).unwrap();
        }
        drop(service);
        let reopened =
            CenteralService::open_with_state_key(fixture.path().to_path_buf(), Some(key)).unwrap();
        {
            let state = reopened.state.lock().await;
            assert!(requires_guarded_format(&state));
            assert!(
                state
                    .sessions
                    .iter()
                    .any(|row| row.id == original.id && row.status == SessionStatus::Closed)
            );
            assert!(state.sessions.iter().any(|row| row == &other));
            assert_eq!(
                state
                    .session_operations
                    .get(APP)
                    .unwrap()
                    .get(&operation.namespace)
                    .unwrap()
                    .sessions
                    .get(&operation.sequence),
                Some(&original.id)
            );
        }
        assert!(
            std::fs::read(path)
                .unwrap()
                .starts_with(ANDROID_UPLOAD_REGISTRY_MAGIC)
        );
    }
}
