//! Native durable legacy host reservation fence. Always decoded/serialized,
//! even on builds with no legacy platform facade. These rows are cleanup
//! debt and raw-path exclusion only, NEVER access approval or restartable
//! session authority. No caller JSON/SessionRecord.metadata is authority.
use super::*;
use centeral_sdk::app_unregister::AppRegistrationBinding;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{MapAccess, Visitor},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub(super) const APP: &str = "dev.itsmesamey.mysync";
pub(super) const PROTOCOL: &str = "mysync.files.v1";
const READ_CAPS_MASK: u8 = 0b1111;
pub(super) const SESSION_LIMIT: usize = 16; // same original retained concurrent host bound

/// A migration fence, scoped to this exact account/local device and the fixed
/// legacy HOST app+protocol. Not global across accounts/providers, and not a
/// grant. Retained after root cleanup so same-scope raw host cannot reopen.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NamespaceFence {
    pub(super) account: String,
    pub(super) local_device: String,
}
impl NamespaceFence {
    fn valid(&self) -> bool {
        hex(&self.account, 64) && hex(&self.local_device, 64)
    }
}
#[derive(Clone, Default, Serialize)]
#[serde(transparent)]
pub(super) struct NamespaceFences(BTreeSet<NamespaceFence>);
impl<'de> Deserialize<'de> for NamespaceFences {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = NamespaceFences;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("bounded original legacy host namespace fences")
            }
            fn visit_seq<M: serde::de::SeqAccess<'de>>(
                self,
                mut m: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut out = BTreeSet::new();
                while let Some(value) = m.next_element::<NamespaceFence>()? {
                    if out.len() >= MAX_ACCOUNT_DEVICES || !value.valid() || !out.insert(value) {
                        return Err(serde::de::Error::custom(
                            "invalid or duplicate legacy namespace",
                        ));
                    }
                }
                Ok(NamespaceFences(out))
            }
        }
        d.deserialize_seq(V)
    }
}
impl NamespaceFences {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn contains(&self, account: &str, local_device: &str) -> bool {
        self.0
            .iter()
            .any(|f| f.account == account && f.local_device == local_device)
    }
    pub(super) fn insert(&mut self, fence: NamespaceFence) -> Result<(), String> {
        if !fence.valid() {
            return Err("legacy namespace invalid".into());
        }
        if !self.0.contains(&fence) && self.0.len() >= MAX_ACCOUNT_DEVICES {
            return Err("legacy namespace limit".into());
        }
        self.0.insert(fence);
        Ok(())
    }
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn epoch(s: &str) -> bool {
    hex(s, 32) || hex(s, 64)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DebtPhase {
    Live,
    ColdRetired,
}

/// Immutable original platform/root/native registration identity for
/// cleanup, not grant. Root URI, path, content and credentials never stored.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RootDebt {
    pub(super) account: String,
    pub(super) local_device: String,
    pub(super) peer_device: String,
    pub(super) registration: AppRegistrationBinding,
    pub(super) native_generation: String,
    pub(super) owner_epoch: String,
    pub(super) pairing_epoch: String,
    pub(super) root_handle: String,
    pub(super) root_identity: String,
    pub(super) root_revision: u64,
    pub(super) review_revision: u64,
    pub(super) platform_owner_nonce: String,
    pub(super) platform_account_generation: u64,
    pub(super) platform_provider_generation: String,
    pub(super) reviewed_caps: u8,
    pub(super) backend_caps: u8,
    pub(super) phase: DebtPhase,
}
impl RootDebt {
    pub(super) fn valid(&self) -> bool {
        hex(&self.account, 64)
            && hex(&self.local_device, 64)
            && hex(&self.peer_device, 64)
            && self.local_device != self.peer_device
            && self.registration.validate_for(APP).is_ok()
            && self.registration.account_public_key == self.account
            && self.registration.app.protocols.len() == 1
            && self.registration.app.protocols[0] == PROTOCOL
            && hex(&self.native_generation, 32)
            && epoch(&self.owner_epoch)
            && epoch(&self.pairing_epoch)
            && centeral_sdk::live_folder::valid_id(&self.root_handle)
            && hex(&self.root_identity, 64)
            && self.root_revision > 0
            && self.review_revision > 0
            && epoch(&self.platform_owner_nonce)
            && self.platform_account_generation > 0
            && hex(&self.platform_provider_generation, 64)
            && self.reviewed_caps != 0
            && self.reviewed_caps & !READ_CAPS_MASK == 0
            && self.backend_caps & !READ_CAPS_MASK == 0
            && self.reviewed_caps & !self.backend_caps == 0
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionDebt {
    pub(super) id: String,
    pub(super) created_at: u64,
    pub(super) owner_epoch: String,
    pub(super) review_revision: u64,
    pub(super) peer_device: String,
    pub(super) peer_generation: u64,
    pub(super) phase: DebtPhase,
}
impl SessionDebt {
    fn valid(&self) -> bool {
        centeral_sdk::live_folder::valid_id(&self.id)
            && self.created_at > 0
            && epoch(&self.owner_epoch)
            && self.review_revision > 0
            && hex(&self.peer_device, 64)
            && self.peer_generation > 0
    }
    fn matches_root(&self, root: &RootDebt) -> bool {
        self.owner_epoch == root.owner_epoch
            && self.review_revision == root.review_revision
            && self.peer_device == root.peer_device
            && self.phase == root.phase
    }
    pub(super) fn matches_native(
        &self,
        root: &RootDebt,
        session: &SessionRecord,
        routes: &[SessionRoute],
    ) -> bool {
        let [route] = routes else { return false };
        session.id == self.id
            && session.created_at == self.created_at
            && session.owner_app == APP
            && session.protocol == PROTOCOL
            && session.transport == SessionTransport::ReliableStream
            && matches!(&session.target,Target::Device{device_id} if device_id==&root.local_device)
            && route.controlled.is_none()
            && !route.initiated_by_local
            && route.account_public_key == root.account
            && route.device_id.as_deref() == Some(self.peer_device.as_str())
            && route.status == session.status
    }
}

#[derive(Clone, Default, Serialize)]
#[serde(transparent)]
pub(super) struct SessionDebts(BTreeMap<String, SessionDebt>);
impl<'de> Deserialize<'de> for SessionDebts {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = SessionDebts;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("bounded native legacy session markers")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut m: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut out = BTreeMap::new();
                while let Some((key, value)) = m.next_entry::<String, SessionDebt>()? {
                    if out.len() >= SESSION_LIMIT
                        || key != value.id
                        || !value.valid()
                        || out.insert(key, value).is_some()
                    {
                        return Err(serde::de::Error::custom(
                            "invalid or duplicate legacy reservation",
                        ));
                    }
                }
                Ok(SessionDebts(out))
            }
        }
        d.deserialize_map(V)
    }
}
impl SessionDebts {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub(super) fn contains(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }
    pub(super) fn get(&self, id: &str) -> Option<&SessionDebt> {
        self.0.get(id)
    }
    pub(super) fn insert(&mut self, marker: SessionDebt) -> Result<(), String> {
        if self.0.len() >= SESSION_LIMIT || !marker.valid() || self.contains(&marker.id) {
            return Err("legacy reservation limit or duplicate".into());
        }
        self.0.insert(marker.id.clone(), marker);
        Ok(())
    }
    pub(super) fn remove(&mut self, id: &str) -> Option<SessionDebt> {
        self.0.remove(id)
    }
}

/// persist_state distinguishes a pre-rename failure from a successful
/// rename whose directory fsync subsequently failed (warning + success).
/// Never roll back after a committed rename; do not publish authority until
/// the explicit post-commit durability barrier succeeds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Publication {
    Uncommitted,
    CommittedUnconfirmed,
    Durable,
}
pub(super) fn commit_reservation(
    service: &CenteralService,
    state: &ServiceState,
    barrier: impl FnOnce(&Path) -> Result<(), String>,
) -> Publication {
    if service.persist(state).is_err() {
        return Publication::Uncommitted;
    }
    if barrier(&service.base_path).is_err() {
        return Publication::CommittedUnconfirmed;
    }
    Publication::Durable
}

/// Retained namespace survives exact root/session settlement, so a scoped
/// registry never becomes downgradeable after cleanup. Include malformed
/// orphan debt as scoped too; shape validation separately rejects it.
pub(super) fn requires_guarded_format(state: &ServiceState) -> bool {
    !state.legacy_host_namespaces.is_empty()
        || state.legacy_host_root.is_some()
        || !state.legacy_host_sessions.is_empty()
}

/// Always-on raw exclusion. Exact original session marker blocks even with
/// no registry. The namespace fence applies ONLY to same-account own-device
/// legacy incoming host target, not unrelated outside-account legacy peers,
/// other protocol/app, or outgoing generic client sessions.
fn scoped_host(state: &ServiceState, session: &SessionRecord, admitted_account: &str) -> bool {
    session.owner_app == APP
        && session.protocol == PROTOCOL
        && admitted_account == state.local_public_key
        && matches!(&session.target,Target::Device{device_id} if device_id==&state.current_device_id)
        && state
            .legacy_host_namespaces
            .contains(&state.local_public_key, &state.current_device_id)
}
pub(super) fn blocks(state: &ServiceState, app: &str, id: &str) -> bool {
    if state.legacy_host_sessions.contains(id) {
        return true;
    }
    if app != APP
        || !state
            .legacy_host_namespaces
            .contains(&state.local_public_key, &state.current_device_id)
    {
        return false;
    }
    state
        .sessions
        .iter()
        .find(|s| s.id == id)
        .is_some_and(|session|
        // No active same-scope generic host after explicit migration,
        // but old terminal generic rows and unrelated sessions remain.
        matches!(session.status,SessionStatus::Requested|SessionStatus::Open)
        && state.session_routes.get(id).is_some_and(|routes|routes.iter().any(|r|
            !r.initiated_by_local&&scoped_host(state,session,&r.account_public_key))))
}
pub(super) fn blocks_request(
    state: &ServiceState,
    app: &str,
    session: &SessionRecord,
    admitted_account: &str,
) -> bool {
    state.legacy_host_sessions.contains(&session.id)
        || (app == APP && scoped_host(state, session, admitted_account))
}
/// Cold/revoked/unknown typed request denial with no persisted replacement
/// session. Actual authenticated event generation only, no generic event or
/// reconnect replay. Recheck the durable fence before queue commit.
pub(super) async fn reject_reserved_request(
    service: &CenteralService,
    peer: [u8; 32],
    app: &str,
    session: &SessionRecord,
    admitted_account: &str,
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
        .serialize_peer_value(&frame, "legacy reserved rejection")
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
        let native = service.state.lock().await;
        if !blocks_request(&native, app, session, admitted_account) {
            return;
        }
        let Ok(pending) = reservation.commit() else {
            return;
        };
        pending
    };
    let _ = pending.wait().await;
}

pub(super) fn valid_state(state: &ServiceState) -> bool {
    let Some(root) = state.legacy_host_root.as_ref() else {
        return state.legacy_host_sessions.is_empty();
    };
    if !state
        .legacy_host_namespaces
        .contains(&root.account, &root.local_device)
        || !root.valid()
        || state.legacy_host_sessions.0.len() > SESSION_LIMIT
    {
        return false;
    }
    state.legacy_host_sessions.0.iter().all(|(id, m)| {
        if id != &m.id || !m.valid() || !m.matches_root(root) {
            return false;
        }
        match state.sessions.iter().find(|s| s.id == *id) {
            Some(s) => state
                .session_routes
                .get(id)
                .is_some_and(|routes| m.matches_native(root, s, routes)),
            // Retain orphaned debt (e.g. generic app deletion) but never
            // release marker or allow ID reuse based on absence alone.
            None => !state.session_routes.contains_key(id),
        }
    })
}
pub(super) fn is_reserved_event(event: &Event, markers: &SessionDebts) -> bool {
    match event {
        Event::SessionRequested(s) | Event::SessionChanged(s) => markers.contains(&s.id),
        Event::SessionData { session_id, .. } | Event::SessionDatagram { session_id, .. } => {
            markers.contains(session_id)
        }
        _ => false,
    }
}
/// First operation on actual loaded registry, before provider creation,
/// event sanitation and raw dispatch. Close only exact typed rows; retain
/// durable root/session debt, reserved namespace and no generic events.
/// No automatic root grant recovery, peer reply, cleanup or permission.
pub(super) fn recover_cold(state: &mut ServiceState) -> Result<bool, String> {
    if !valid_state(state) {
        return Err("invalid durable legacy reservation".into());
    }
    let mut dirty = false;
    if let Some(root) = state.legacy_host_root.as_mut() {
        if root.phase != DebtPhase::ColdRetired {
            root.phase = DebtPhase::ColdRetired;
            dirty = true
        }
    }
    for marker in state.legacy_host_sessions.0.values_mut() {
        if marker.phase != DebtPhase::ColdRetired {
            marker.phase = DebtPhase::ColdRetired;
            dirty = true
        }
        if let Some(session) = state.sessions.iter_mut().find(|s| s.id == marker.id) {
            if !matches!(
                session.status,
                SessionStatus::Closed | SessionStatus::Rejected
            ) {
                session.status = SessionStatus::Closed;
                dirty = true;
                if let Some(routes) = state.session_routes.get_mut(&marker.id) {
                    for route in routes {
                        route.status = SessionStatus::Closed
                    }
                }
            }
        }
    }
    let markers = &state.legacy_host_sessions;
    for events in state.events.values_mut() {
        let before = events.len();
        events.retain(|row| !is_reserved_event(&row.event, markers));
        dirty |= events.len() != before;
    }
    Ok(dirty)
}

/// Cold platform cleanup receipt: unavailable at source level until actual
/// original platform registry/SAF grant closure reconciled. A fresh review,
/// process death or absence of native session row is not this proof.
pub(super) struct ColdJoined {
    original: RootDebt,
    sessions: Vec<SessionDebt>,
}
/// Exact native debt cleanup only, consumes actual platform original
/// closure proof; no grant or namespace reopening. Caller must persist
/// transaction and rollback state if persistence fails. This inactive path
/// intentionally has no actual ColdJoined constructor/JNI yet.
pub(super) fn settle_cold(
    service: &CenteralService,
    state: &mut ServiceState,
    proof: ColdJoined,
) -> Result<(), String> {
    let root = state
        .legacy_host_root
        .as_ref()
        .ok_or("legacy cold root absent")?;
    if root != &proof.original
        || root.phase != DebtPhase::ColdRetired
        || proof.sessions.len() != state.legacy_host_sessions.0.len()
        || proof
            .sessions
            .iter()
            .any(|m| state.legacy_host_sessions.get(&m.id) != Some(m))
    {
        return Err("original legacy cold debt differs".into());
    }
    let ids: BTreeSet<_> = proof.sessions.iter().map(|m| m.id.as_str()).collect();
    if ids.len() != proof.sessions.len() {
        return Err("duplicate legacy cold closure".into());
    }
    if !valid_state(state) {
        return Err("invalid legacy cold ownership".into());
    }
    if state.sessions.iter().any(|s| {
        ids.contains(s.id.as_str())
            && !matches!(s.status, SessionStatus::Closed | SessionStatus::Rejected)
    }) {
        return Err("cold native legacy session remains live".into());
    }
    let indices = state
        .sessions
        .iter()
        .enumerate()
        .filter_map(|(index, s)| ids.contains(s.id.as_str()).then_some(index))
        .collect::<Vec<_>>();
    let mut removed = Vec::with_capacity(indices.len());
    for index in indices.into_iter().rev() {
        let session = state.sessions.remove(index);
        let routes = state.session_routes.remove(&session.id);
        removed.push(RemovedSessionRollback {
            index,
            session,
            routes,
        });
    }
    let markers = std::mem::take(&mut state.legacy_host_sessions);
    let original_root = state.legacy_host_root.take();
    if let Err(error) = service.persist(state) {
        state.legacy_host_sessions = markers;
        state.legacy_host_root = original_root;
        restore_session_capacity(state, SessionCapacityRollback { removed });
        return Err(error);
    }
    // namespace reservation deliberately retained.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::AppRegistration;

    fn row(
        id: &str,
        app: &str,
        protocol: &str,
        target: Target,
        status: SessionStatus,
    ) -> SessionRecord {
        SessionRecord {
            id: id.into(),
            owner_app: app.into(),
            target,
            protocol: protocol.into(),
            transport: SessionTransport::ReliableStream,
            status,
            metadata: BTreeMap::new(),
            created_at: unix_millis(),
        }
    }
    fn route(account: String, peer: String, outgoing: bool, status: SessionStatus) -> SessionRoute {
        SessionRoute {
            controlled: None,
            account_public_key: account,
            device_id: Some(peer),
            initiated_by_local: outgoing,
            status,
        }
    }
    fn rejected_code(response: Response, code: &str) -> bool {
        matches!(response,Response::Error{code:actual,..} if actual==code)
    }

    #[tokio::test]
    async fn actual_guarded_registry_format_rejects_legacy_and_relabel_preserves_unrelated() {
        let temp = tempfile::tempdir().unwrap();
        let key = [0x78; 32];
        let original =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        let account = hex::encode(
            SigningKey::from_bytes(&[0x79; 32])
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
                        display_name: "owned guarded format".into(),
                        protocols: vec![PROTOCOL.into()]
                    })
                )
                .await,
            Response::App(_)
        ));
        let path = state_path(temp.path());
        let unfenced = std::fs::read(&path).unwrap();
        assert!(unfenced.starts_with(ENCRYPTED_REGISTRY_V2_MAGIC));
        let state = {
            let mut native = original.state.lock().await;
            let ordinary = serde_json::to_value(&*native).unwrap();
            let device = native.current_device_id.clone();
            native
                .legacy_host_namespaces
                .insert(NamespaceFence {
                    account: account.clone(),
                    local_device: device,
                })
                .unwrap();
            assert!(persist_state(temp.path(), &native, None).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), unfenced);
            assert_eq!(
                commit_reservation(&original, &native, sync_service_state_directory),
                Publication::Durable
            );
            let scoped = std::fs::read(&path).unwrap();
            assert!(scoped.starts_with(SCOPED_REGISTRY_MAGIC));
            let mut value =
                serde_json::to_value(load_state(temp.path(), Some(&key)).unwrap()).unwrap();
            assert!(
                value
                    .as_object_mut()
                    .unwrap()
                    .remove("legacy_host_namespaces")
                    .is_some()
            );
            assert_eq!(value, ordinary);
            native.clone()
        };
        drop(original);
        let scoped = std::fs::read(&path).unwrap();
        let actual =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        assert!(
            actual
                .state
                .lock()
                .await
                .legacy_host_namespaces
                .contains(&account, &state.current_device_id)
        );
        drop(actual);
        // Save exact *synthetic* writer output only if explicitly requested
        // by the paired old-source startup test, never replace another file.
        if let Some(output) = std::env::var_os("CENTERAL_GUARDED_OWNED_FIXTURE_OUT") {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output)
                .unwrap();
            file.write_all(&scoped).unwrap();
            file.sync_all().unwrap();
        }
        // Authenticated header relabel fails both directions, not merely on
        // an unknown magic or by trusting parsed marker fields.
        for (source, magic) in [
            (&scoped, ENCRYPTED_REGISTRY_V2_MAGIC),
            (&unfenced, SCOPED_REGISTRY_MAGIC),
        ] {
            let mut changed = source.to_vec();
            changed[..6].copy_from_slice(magic);
            std::fs::write(&path, &changed).unwrap();
            assert!(
                CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).is_err()
            );
            assert_eq!(std::fs::read(&path).unwrap(), changed);
        }
        // Valid old-format ciphertext containing fenced state must also fail
        // closed (not only invalid ciphertext/altered headers).
        let raw = serde_json::to_vec(&state).unwrap();
        let mut v2 =
            EncryptedRegistryV2Writer::new(Vec::new(), &key, MAX_SERVICE_REGISTRY_BYTES).unwrap();
        v2.write_all(&raw).unwrap();
        let v2 = v2.finish().unwrap();
        let nonce = [0x7a; 24];
        let mut v1 = b"CTRAL1".to_vec();
        v1.extend_from_slice(&nonce);
        v1.extend_from_slice(&raw);
        let cipher = XChaCha20Poly1305::new((&key).into());
        let tag = xchacha_encrypt_detached(&cipher, &nonce, b"", &mut v1[30..]).unwrap();
        v1.extend_from_slice(tag.as_slice());
        for (bytes, k) in [(raw, None), (v1, Some(key)), (v2, Some(key))] {
            std::fs::write(&path, &bytes).unwrap();
            assert!(CenteralService::open_with_state_key(temp.path().to_path_buf(), k).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        std::fs::write(&path, &scoped).unwrap();
        assert!(CenteralService::open(temp.path().to_path_buf()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), scoped);
        // Even authentic guarded ciphertext cannot be used as an unscoped
        // blanket format bump: exact marker presence is mandatory.
        let old_path = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(old_path.path().join("service")).unwrap();
        std::fs::write(state_path(old_path.path()), &unfenced).unwrap();
        let before = load_state(old_path.path(), Some(&key)).unwrap();
        let mut writer = EncryptedRegistryV2Writer::new_with_format(
            Vec::new(),
            &key,
            MAX_SERVICE_REGISTRY_BYTES,
            RegistryFormat::ScopedV3,
        )
        .unwrap();
        serde_json::to_writer(&mut writer, &before).unwrap();
        let unsupported = writer.finish().unwrap();
        std::fs::write(&path, &unsupported).unwrap();
        assert!(
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), unsupported);
        // Existing unfenced actual V2 remains valid and no scope is inferred.
        std::fs::write(&path, &unfenced).unwrap();
        let restored =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        assert!(!requires_guarded_format(&*restored.state.lock().await));
    }

    #[tokio::test]
    async fn actual_reserved_publication_distinguishes_uncommitted_and_post_commit_failure() {
        let temp = tempfile::tempdir().unwrap();
        let key = [0x73; 32];
        let service =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        let account = hex::encode(
            SigningKey::from_bytes(&[0x74; 32])
                .verifying_key()
                .to_bytes(),
        );
        service.set_local_public_key(account.clone()).await.unwrap();
        let mut native = service.state.lock().await;
        let old = native.legacy_host_namespaces.clone();
        let device = native.current_device_id.clone();
        native
            .legacy_host_namespaces
            .insert(NamespaceFence {
                account: account.clone(),
                local_device: device.clone(),
            })
            .unwrap();
        let service_dir = temp.path().join("service");
        let backup = temp.path().join("owned-registry-backup");
        let before = std::fs::read(state_path(temp.path())).unwrap();
        // Actual pre-commit failure on owned synthetic service path; no live
        // provider, root or user data touched. Restore path before assertions.
        std::fs::rename(&service_dir, &backup).unwrap();
        std::fs::write(&service_dir, b"owned fixture persistence blocker").unwrap();
        let pre = commit_reservation(&service, &native, |_| {
            panic!("barrier called before commit")
        });
        std::fs::remove_file(&service_dir).unwrap();
        std::fs::rename(&backup, &service_dir).unwrap();
        assert_eq!(pre, Publication::Uncommitted);
        assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), before);
        native.legacy_host_namespaces = old;
        assert!(!native.legacy_host_namespaces.contains(&account, &device));
        native
            .legacy_host_namespaces
            .insert(NamespaceFence {
                account: account.clone(),
                local_device: device.clone(),
            })
            .unwrap();
        let post = commit_reservation(&service, &native, |_| {
            Err("owned fixture post-commit barrier failure".into())
        });
        assert_eq!(post, Publication::CommittedUnconfirmed);
        // Actual encrypted registry rename committed, not rolled back; no
        // publication authority. Authenticated decode verifies exact fence.
        let committed = std::fs::read(state_path(temp.path())).unwrap();
        assert_ne!(committed, before);
        assert!(committed.starts_with(SCOPED_REGISTRY_MAGIC));
        let loaded = load_state(temp.path(), Some(&key)).unwrap();
        assert!(loaded.legacy_host_namespaces.contains(&account, &device));
        assert!(native.legacy_host_namespaces.contains(&account, &device));
        assert_eq!(
            commit_reservation(&service, &native, sync_service_state_directory),
            Publication::Durable
        );
    }

    /// Actual encrypted native registry persistence and reopen with a fresh
    /// Provider (no retained typed facade). Only synthetic rows; no real
    /// device, Android root, external IO worker or platform authority created.
    #[tokio::test]
    async fn actual_legacy_durable_cold_fence_blocks_raw_and_preserves_other_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let key = [0x6a; 32];
        let account_seed = [0x6e; 32];
        let account = SigningKey::from_bytes(&account_seed);
        let account_id = hex::encode(account.verifying_key().to_bytes());
        let service = CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key))
            .unwrap()
            .with_pairing_seed(Some(account_seed));
        service
            .set_local_public_key(account_id.clone())
            .await
            .unwrap();
        assert!(matches!(
            service
                .handle(
                    APP,
                    Request::RegisterApp(AppRegistration {
                        display_name: "Owned legacy cold fixture".into(),
                        protocols: vec![PROTOCOL.into()]
                    })
                )
                .await,
            Response::App(_)
        ));
        let (original_root, original_marker, typed_row, external_row, outgoing_row, other_row) = {
            let mut state = service.state.lock().await;
            let account = state.local_public_key.clone();
            let device = state.current_device_id.clone();
            let peer = hex::encode(peeroxide::KeyPair::from_seed([0x6b; 32]).public_key);
            let outside = hex::encode(peeroxide::KeyPair::from_seed([0x6c; 32]).public_key);
            let outside_device = hex::encode(peeroxide::KeyPair::from_seed([0x6d; 32]).public_key);
            let (_, _) =
                prepare_exact_owner_epoch(&mut state).expect("owned synthetic pairing epoch");
            let registration = service
                .app_registration_binding(&state, APP)
                .unwrap()
                .unwrap();
            let root = RootDebt {
                account: account.clone(),
                local_device: device.clone(),
                peer_device: peer.clone(),
                registration,
                native_generation: state
                    .session_write_generation
                    .as_ref()
                    .unwrap()
                    .current_for(&service.provider_write_generation)
                    .unwrap()
                    .into(),
                owner_epoch: "a".repeat(32),
                pairing_epoch: state.pairing_owner_generation.clone(),
                root_handle: "owned-root".into(),
                root_identity: "b".repeat(64),
                root_revision: 1,
                review_revision: 7,
                platform_owner_nonce: "c".repeat(32),
                platform_account_generation: 1,
                platform_provider_generation: "d".repeat(64),
                reviewed_caps: READ_CAPS_MASK,
                backend_caps: READ_CAPS_MASK,
                phase: DebtPhase::Live,
            };
            let typed = row(
                "owned-typed-cold",
                APP,
                PROTOCOL,
                Target::Device {
                    device_id: device.clone(),
                },
                SessionStatus::Open,
            );
            let marker = SessionDebt {
                id: typed.id.clone(),
                created_at: typed.created_at,
                owner_epoch: root.owner_epoch.clone(),
                review_revision: root.review_revision,
                peer_device: peer.clone(),
                peer_generation: 5,
                phase: DebtPhase::Live,
            };
            // Outside-account incoming legacy session deliberately not in
            // migrated own-account namespace; outgoing generic client and
            // different protocol also remain unrelated.
            let external = row(
                "owned-external-generic",
                APP,
                PROTOCOL,
                Target::Device {
                    device_id: device.clone(),
                },
                SessionStatus::Requested,
            );
            let outgoing = row(
                "owned-outgoing-generic",
                APP,
                PROTOCOL,
                Target::Device {
                    device_id: peer.clone(),
                },
                SessionStatus::Requested,
            );
            let other = row(
                "owned-other-protocol",
                APP,
                "fixture.other",
                Target::Device {
                    device_id: device.clone(),
                },
                SessionStatus::Requested,
            );
            for s in [&typed, &external, &outgoing, &other] {
                state.sessions.push(s.clone());
            }
            state.session_routes.insert(
                typed.id.clone(),
                vec![route(
                    account.clone(),
                    peer.clone(),
                    false,
                    SessionStatus::Open,
                )],
            );
            state.session_routes.insert(
                external.id.clone(),
                vec![route(
                    outside,
                    outside_device,
                    false,
                    SessionStatus::Requested,
                )],
            );
            state.session_routes.insert(
                outgoing.id.clone(),
                vec![route(
                    account.clone(),
                    peer.clone(),
                    true,
                    SessionStatus::Requested,
                )],
            );
            state.session_routes.insert(
                other.id.clone(),
                vec![route(
                    account.clone(),
                    peer.clone(),
                    false,
                    SessionStatus::Requested,
                )],
            );
            state
                .legacy_host_namespaces
                .insert(NamespaceFence {
                    account,
                    local_device: device,
                })
                .unwrap();
            // Simulated obsolete raw event from before the reservation. Cold
            // open must scrub it, not unrelated generic events.
            push_event(&mut state, APP, Event::SessionRequested(typed.clone()));
            push_event(&mut state, APP, Event::SessionRequested(external.clone()));
            state.legacy_host_root = Some(root.clone());
            state.legacy_host_sessions.insert(marker.clone()).unwrap();
            // Actual common event boundary must reject terminal route cleanup
            // and broadcast while live as well, before sequence or byte use.
            let previous = (state.next_event_sequence, state.event_total_bytes);
            push_event(&mut state, APP, Event::SessionChanged(typed.clone()));
            push_event(
                &mut state,
                APP,
                Event::SessionData {
                    session_id: typed.id.clone(),
                    payload: vec![1, 2, 3],
                },
            );
            let no_event =
                push_event_with_rollback(&mut state, APP, Event::SessionChanged(typed.clone()));
            assert!(!no_event.added);
            restore_app_event_push(&mut state, no_event);
            broadcast_event(&mut state, Event::SessionChanged(typed.clone()));
            assert_eq!(
                previous,
                (state.next_event_sequence, state.event_total_bytes)
            );
            // Real generic device route terminal mutation closes the exact
            // native session but must neither emit typed state nor prevent
            // unrelated outgoing and other-protocol terminal events. Restore
            // the actual transaction rollback to test cold recovery of Open.
            let mut rollback = SessionMutationRollback::default();
            let closed = CenteralService::close_device_routes(
                &mut state,
                &marker.peer_device,
                Some(&mut rollback),
            );
            assert!(closed.iter().any(|(id, _)| id == &typed.id));
            assert!(closed.iter().any(|(id, _)| id == &outgoing.id));
            assert!(closed.iter().any(|(id, _)| id == &other.id));
            assert!(
                state.events[APP]
                    .iter()
                    .any(|r| matches!(&*r.event,Event::SessionChanged(s) if s.id==outgoing.id))
            );
            assert!(
                state.events[APP]
                    .iter()
                    .any(|r| matches!(&*r.event,Event::SessionChanged(s) if s.id==other.id))
            );
            assert!(
                !state.events[APP]
                    .iter()
                    .any(|r| matches!(&*r.event,Event::SessionChanged(s) if s.id==typed.id))
            );
            assert_eq!(state.next_event_sequence, previous.0 + 2);
            rollback.restore(&mut state);
            assert_eq!(
                previous,
                (state.next_event_sequence, state.event_total_bytes)
            );
            assert!(state.sessions.iter().any(|s| s == &typed));
            assert!(valid_state(&state));
            service.persist(&state).unwrap();
            (root, marker, typed, external, outgoing, other)
        };
        drop(service); // process-equivalent loss of provider-local registry
        let reopened = CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key))
            .unwrap()
            .with_pairing_seed(Some(account_seed));
        #[cfg(all(
            feature = "mesh-core",
            any(target_os = "android", all(test, target_os = "linux"))
        ))]
        assert!(reopened.legacy_host.get().is_none());
        {
            let state = reopened.state.lock().await;
            let root = state.legacy_host_root.as_ref().unwrap();
            let marker = state.legacy_host_sessions.get(&typed_row.id).unwrap();
            let mut expected_root = original_root.clone();
            expected_root.phase = DebtPhase::ColdRetired;
            let mut expected_marker = original_marker.clone();
            expected_marker.phase = DebtPhase::ColdRetired;
            assert!(root == &expected_root && marker == &expected_marker);
            assert!(
                state
                    .sessions
                    .iter()
                    .any(|s| s.id == typed_row.id && s.status == SessionStatus::Closed)
            );
            assert!(
                state.session_routes[&typed_row.id]
                    .iter()
                    .all(|r| r.status == SessionStatus::Closed)
            );
            assert!(blocks(&state, APP, &typed_row.id));
            for row in [&external_row, &outgoing_row, &other_row] {
                assert!(state.sessions.iter().any(|s| s == row));
                assert!(!blocks(&state, APP, &row.id));
            }
            let events = state.events.get(APP).unwrap();
            assert!(
                !events
                    .iter()
                    .any(|r| is_reserved_event(&r.event, &state.legacy_host_sessions))
            );
            assert!(
                events.iter().any(
                    |r| matches!(&*r.event,Event::SessionRequested(s) if s.id==external_row.id)
                )
            );
        }
        let id = typed_row.id.clone();
        assert!(rejected_code(
            reopened
                .handle(
                    APP,
                    Request::GetSession {
                        session_id: id.clone()
                    }
                )
                .await,
            "not_found"
        ));
        assert!(rejected_code(
            reopened
                .handle(
                    APP,
                    Request::GetSessionPeer {
                        session_id: id.clone()
                    }
                )
                .await,
            "not_found"
        ));
        assert!(rejected_code(
            reopened
                .handle(
                    APP,
                    Request::GetSessionWriteContext {
                        session_id: id.clone()
                    }
                )
                .await,
            "legacy_folder_owner"
        ));
        assert!(rejected_code(
            reopened
                .handle(
                    APP,
                    Request::AcceptSession {
                        session_id: id.clone()
                    }
                )
                .await,
            "legacy_folder_owner"
        ));
        assert!(rejected_code(
            reopened
                .handle(
                    APP,
                    Request::RejectSession {
                        session_id: id.clone()
                    }
                )
                .await,
            "legacy_folder_owner"
        ));
        assert!(rejected_code(
            reopened
                .handle(
                    APP,
                    Request::CloseSession {
                        session_id: id.clone()
                    }
                )
                .await,
            "legacy_folder_owner"
        ));
        assert!(rejected_code(
            reopened
                .handle(
                    APP,
                    Request::SessionWrite {
                        session_id: id.clone(),
                        payload: vec![1, 2, 3]
                    }
                )
                .await,
            "legacy_folder_owner"
        ));
        for row in [&external_row, &outgoing_row, &other_row] {
            assert!(
                matches!(reopened.handle(APP,Request::GetSession{session_id:row.id.clone()}).await,Response::Session(s) if s==*row)
            );
        }
        // Exact same replay candidate selector used by actual native
        // replay_sessions_for_peer: typed row excluded, unrelated outgoing
        // and other protocols for the same peer not excluded.
        let peer = decode_public_key(&original_root.peer_device).unwrap();
        // Actual signed AccountHello on the new native service, not a test
        // injection of peer_accounts. This proves exact candidate selection
        // with a verified account mapping; no live transport/wire claim.
        let signature = account.sign(&account_hello_bytes(
            &account_id,
            &original_root.peer_device,
            "owned cold peer",
            "linux",
        ));
        reopened
            .handle_peer_frame(
                peer,
                PeerFrame::AccountHello {
                    stream_control_v1: false,
                    tcp_stream_v2: false,
                    tcp_payload_v1: false,
                    tcp_window_v1: false,
                    vpn_packet_v1: false,
                    file_payload_v1: false,
                    mysync_payload_v1: false,
                    account_only_v1: false,
                    owned_operations_v1: false,
                    enrollment_control_v1: false,
                    owned_record_v1: false,
                    late_lan_prepare_v1: false,
                    late_lan_activate_v1: false,
                    late_lan_refresh_v1: false,
                    managed_folder_run_v1: false,
                    completed_folder_view_v1: false,
                    folder_action_report_v1: false,
            android_upload_discovery_v1:false,
        reviewed_read_wake_v1:false,
        resource_inventory_v1:true,
        logical_history_v1:true,
        live_receipt_v1:true,
        resource_compact_v1:false,
                    account_public_key: account_id.clone(),
                    device_id: original_root.peer_device.clone(),
                    device_name: "owned cold peer".into(),
                    platform: "linux".into(),
                    signature: hex::encode(signature.to_bytes()),
                },
            )
            .await;
        assert_eq!(reopened.peer_account_id(peer), account_id);
        let ids = reopened.replay_session_ids_for_peer(peer).await;
        assert!(
            !ids.contains(&typed_row.id)
                && ids.contains(&outgoing_row.id)
                && ids.contains(&other_row.id)
        );

        {
            let mut state = reopened.state.lock().await;
            let root = state.legacy_host_root.clone().unwrap();
            let marker = state.legacy_host_sessions.get(&id).unwrap().clone();
            // Wrong original closure leaves exact root/session debt intact.
            let mut wrong = root.clone();
            wrong.owner_epoch = "e".repeat(32);
            assert!(
                settle_cold(
                    &reopened,
                    &mut state,
                    ColdJoined {
                        original: wrong,
                        sessions: vec![marker.clone()]
                    }
                )
                .is_err()
            );
            assert!(
                state.legacy_host_root.as_ref() == Some(&root)
                    && state.legacy_host_sessions.contains(&id)
            );
            // Synthetic fixture never created external platform/native IO
            // owners; exact fixture owns only this registry. Production
            // closure receipt remains private/unconstructible until real
            // Android reservation and all native/OS joins are proven.
            settle_cold(
                &reopened,
                &mut state,
                ColdJoined {
                    original: root,
                    sessions: vec![marker],
                },
            )
            .unwrap();
            assert!(state.legacy_host_root.is_none() && state.legacy_host_sessions.is_empty());
            assert!(
                state
                    .legacy_host_namespaces
                    .contains(&original_root.account, &original_root.local_device)
            );
            assert!(!state.sessions.iter().any(|s| s.id == id));
        }
        drop(reopened);
        let final_open =
            CenteralService::open_with_state_key(temp.path().to_path_buf(), Some(key)).unwrap();
        let state = final_open.state.lock().await;
        assert!(state.legacy_host_root.is_none() && state.legacy_host_sessions.is_empty());
        let new_request = row(
            "owned-new-incoming",
            APP,
            PROTOCOL,
            Target::Device {
                device_id: original_root.local_device.clone(),
            },
            SessionStatus::Requested,
        );
        assert!(blocks_request(
            &state,
            APP,
            &new_request,
            &original_root.account
        ));
        assert!(!blocks_request(&state, APP, &new_request, &"e".repeat(64)));
        let mut another_account = state.clone();
        another_account.local_public_key = "f".repeat(64);
        assert!(!blocks_request(
            &another_account,
            APP,
            &new_request,
            &another_account.local_public_key
        ));
        for row in [&external_row, &outgoing_row, &other_row] {
            assert!(state.sessions.iter().any(|s| s == row) && !blocks(&state, APP, &row.id));
        }
    }
}
