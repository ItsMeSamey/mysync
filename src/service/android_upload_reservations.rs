//! Durable Android upload namespace isolation. These records are cleanup debt,
//! never a platform grant or restartable authority. No production constructor
//! or host dispatch is enabled in this prerequisite.
use super::*;
use centeral_sdk::{app_unregister::AppRegistrationBinding, live_folder_upload as upload};
use serde::de::{self, Visitor};
use std::fmt;
const APP: &str = "centeral.shared-folders";
const MYFM_PACKAGE: &str = "dev.myfm";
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
struct Root {
    key: NamespaceKey,
    registration: AppRegistrationBinding,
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
            && self
                .registration
                .app
                .protocols
                .iter()
                .any(|protocol| protocol == centeral_sdk::live_folder::PROTOCOL)
            && text(&self.registration.registration_revision)
            && self.resource.app_id == self.key.app
            && centeral_sdk::live_folder::valid_id(&self.resource.resource_id)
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
        }
        fn roots<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<Root>, D::Error> {
            bounded::<D, Root, ROOTS>(d)
        }
        fn sessions<'de, D: Deserializer<'de>>(
            d: D,
        ) -> std::result::Result<Vec<SessionDebt>, D::Error> {
            bounded::<D, SessionDebt, SESSIONS>(d)
        }
        let raw = Raw::deserialize(d)?;
        let result = Self {
            roots: raw.roots,
            sessions: raw.sessions,
        };
        if !result.valid() {
            return Err(de::Error::custom("Invalid Android upload reservation"));
        }
        Ok(result)
    }
}
impl Reservations {
    pub(super) fn is_empty(&self) -> bool {
        self.roots.is_empty() && self.sessions.is_empty()
    }
    fn valid(&self) -> bool {
        let mut keys = BTreeSet::new();
        let mut ids = BTreeSet::new();
        self.roots.len() <= ROOTS
            && self.sessions.len() <= SESSIONS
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
    fn contains(&self, id: &str) -> bool {
        self.sessions.iter().any(|s| s.id == id)
    }
}
pub(super) fn requires_guarded_format(state: &ServiceState) -> bool {
    !state.android_upload_reservations.is_empty()
}
/// Exact configured export/protocol/root target only. The sender's metadata is
/// used to select a *denial*, never a grant. Other exports/apps/protocol and
/// outgoing sessions are unaffected, including generic external clients.
pub(super) fn blocks_request(state: &ServiceState, app: &str, session: &SessionRecord) -> bool {
    state.android_upload_reservations.contains(&session.id)
        || (app == APP
            && state
                .android_upload_reservations
                .roots
                .iter()
                .any(|root| root.key.matches(state, session)))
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
        if !blocks_request(&state, app, session) {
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
        }
    }
    let mut dirty = false;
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
            "Direct ordinary adapter accepted reserved upload offer",
        )?;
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
