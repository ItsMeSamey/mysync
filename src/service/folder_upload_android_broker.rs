//! Inactive Android NewFileOnly host authority. MyFM owns the actual local
//! selected directory and independent MIT filesystem/journal implementation;
//! Central keeps only its exact reviewed opaque grant+lease and SDK/network
//! owner. No raw FD/path, generic package permission, auto-grant or Android
//! activation is introduced by this module.
use super::*;
use centeral_sdk::{app_unregister::AppRegistrationBinding, file_transfer::TransferDigest};
use std::collections::BTreeMap;
const MYFM_PACKAGE: &str = "app.itsmesamey.myfm";
const MYFM_SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";

/// Trusted platform-only original selected-root proof. Actual JNI constructor
/// must require exact OS Binder package/UID/current signer/install/user, original
/// MyFM user review and actual selected mount's exclusive hard-link/fsync probe.
/// No public/serde constructor. No confidence from a catalog/status hint alone.
struct GrantedRoot {
    grant: String,
    root_identity: String,
    package: String,
    signer: String,
    uid: u32,
    install_epoch: String,
    account_generation: u64,
    service_instance: String,
    android_provider_generation: String,
    peer_device: String,
    profile: upload::UploadProfile,
}
/// Fresh original platform observation, private and nonserializable. Actual
/// FGS/Binder adapter must capture OS package UID/current cert/install/user and
/// the original account/provider/selected grant+lease immediately before effect
/// and after the worker joins; no caller-supplied path or JSON authority.
struct BrokerObservation {
    package: String,
    signer: String,
    uid: u32,
    install_epoch: String,
    account_generation: u64,
    service_instance: String,
    android_provider_generation: String,
    grant: String,
    root_identity: String,
    lease: Option<String>,
}
impl BrokerObservation {
    fn matches(&self, root: &GrantedRoot, lease: Option<&str>) -> bool {
        self.package == root.package
            && self.signer == root.signer
            && self.uid == root.uid
            && self.install_epoch == root.install_epoch
            && self.account_generation == root.account_generation
            && self.service_instance == root.service_instance
            && self.android_provider_generation == root.android_provider_generation
            && self.grant == root.grant
            && self.root_identity == root.root_identity
            && self.lease.as_deref() == lease
    }
}
/// DTO to the original trusted MyFM Binder operation. Receiving the same JSON
/// from an untrusted caller never creates authority or an original owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::service) struct BrokerBinding {
    pub provider: String,
    pub account: String,
    pub device: String,
    pub app: String,
    pub resource: String,
    pub public_key: String,
    pub export: String,
    pub revision: u64,
    pub root_identity: String,
    pub session: String,
    pub peer_account: String,
    pub peer_device: String,
    pub profile: upload::UploadProfile,
    pub registration_revision: String,
    pub protocol: String,
}
#[derive(Clone, PartialEq, Eq)]
struct SessionStamp {
    binding: BrokerBinding,
    created_at: u64,
    peer: [u8; 32],
    generation: u64,
}
struct PendingOpen {
    stamp: SessionStamp,
    requested: SessionRecord,
    nonce: String,
}
/// Private original journal evidence, issued only after the actual
/// credential-protected FGS record's atomic write/file+directory sync. No
/// serialized caller bool can manufacture this. The native owner does not
/// persist raw commands, credentials or file contents in its registry.
struct JournalFence {
    stamp: SessionStamp,
    grant: String,
    opening_nonce: String,
    android_provider_generation: String,
    account_generation: u64,
    install_epoch: String,
    revision: u64,
}
impl JournalFence {
    fn matches(&self, root: &GrantedRoot, stamp: &SessionStamp, nonce: &str, last: u64) -> bool {
        self.stamp == *stamp
            && self.grant == root.grant
            && digest_hex(nonce)
            && self.opening_nonce == nonce
            && self.android_provider_generation == root.android_provider_generation
            && self.account_generation == root.account_generation
            && self.install_epoch == root.install_epoch
            && self.revision > last
    }
}
struct DurableOpenProof {
    journal: JournalFence,
}
struct AdmittedOpen(PendingOpen);
struct DurableLeaseProof {
    journal: JournalFence,
    lease: String,
}
struct DurableWorkProof {
    journal: JournalFence,
    lease: String,
    request_id: u64,
    command_fingerprint: String,
}
struct DurableReplyProof {
    journal: JournalFence,
    lease: String,
    request_id: u64,
    response_fingerprint: String,
}
/// An actual original broker open worker must produce this only after joined
/// Binder evidence (exact selected grant, native owner, no raw path descriptor).
/// No creator supplied pending actual Android FGS/JNI owner integration.
struct BrokerLeaseProof {
    stamp: SessionStamp,
    nonce: String,
    lease: String,
    original_grant: String,
    install_epoch: String,
    observed_after_join: BrokerObservation,
    durable_lease: Option<DurableLeaseProof>,
}
/// Only the original joined Binder attempt and explicit durable MyFM
/// `not_admitted` receipt can settle a lost open without a lease. Unobserved,
/// pending, or an IPC exception cannot construct this private proof; cold
/// process recovery remains cleanup-only in the persistent platform owner.
struct BrokerNotAdmittedProof {
    stamp: SessionStamp,
    nonce: String,
    grant: String,
    install_epoch: String,
    receipt_fingerprint: String,
    journal: JournalFence,
}
struct Session {
    stamp: SessionStamp,
    lease: Option<String>,
    lease_live: bool,
    opening_nonce: String,
    opening_dispatched: bool,
    journal_revision: u64,
    decoder: upload::Decoder,
    highest: u64,
    active: Option<Active>,
    operations: BTreeMap<u64, Operation>,
    retired: bool,
    retirement: Option<BrokerRetirementProof>,
    not_admitted: Option<BrokerNotAdmittedProof>,
}
struct Operation {
    intent: upload::Intent,
    digest: TransferDigest,
    receipt: upload::Receipt,
}
struct Active {
    request: Arc<upload::Request>,
    expected: Expected,
    dispatched: bool,
    output: bool,
    joined_response: Option<upload::Response>,
    joined_observation: Option<BrokerObservation>,
    pending: Option<Arc<tokio::sync::Mutex<crate::net::retained_frame::RetainedPeerFrame>>>,
}
#[derive(Clone)]
enum Expected {
    Capabilities,
    List,
    Begin {
        intent: upload::Intent,
    },
    Chunk {
        operation: u64,
        intent: upload::Intent,
        digest: TransferDigest,
    },
    Commit {
        operation: u64,
        intent: upload::Intent,
    },
    Inspect {
        operation: u64,
        intent: upload::Intent,
        cancel: bool,
    },
    Forget {
        operation: u64,
    },
}
/// Original actual network event work reservation, consumed once, never a
/// serializable permit. Chunk storage retained by Arc, no extra full copy.
struct Work {
    stamp: SessionStamp,
    lease: String,
    request: Arc<upload::Request>,
}
/// Original Binder worker's real completion/join and exact lease identity.
/// Future JNI must retain actual operation and cancellation owner before effect.
struct AdmittedWork(Work);
impl AdmittedWork {
    /// Actual external broker consumes the native request id independently
    /// of its monotonic local IPC sequence. Chunk bytes remain the original
    /// bounded raw buffer; no unnecessary hex/JSON expansion.
    fn binder_command(&self) -> Result<(u64, Vec<u8>, Option<&[u8]>)> {
        binder_command(&self.0)
    }
}
fn binder_command(work: &Work) -> Result<(u64, Vec<u8>, Option<&[u8]>)> {
    match &work.request.command{
            upload::Command::Chunk{operation,offset,bytes}=>Ok((work.request.id,serde_json::to_vec(&serde_json::json!({"kind":"chunk","operation":operation,"offset":offset,"length":bytes.len()})).map_err(|_|"Original broker command encoding failed")?,Some(bytes))),
            command=>Ok((work.request.id,serde_json::to_vec(command).map_err(|_|"Original broker command encoding failed")?,None)),
        }
}
fn command_fingerprint(work: &Work) -> Result<String> {
    let (id, metadata, raw) = binder_command(work)?;
    let mut h = Sha256::new();
    h.update(b"centeral-myfm-original-upload-command-v1");
    h.update(id.to_be_bytes());
    h.update((metadata.len() as u64).to_be_bytes());
    h.update(metadata);
    let raw = raw.unwrap_or(&[]);
    h.update((raw.len() as u64).to_be_bytes());
    h.update(raw);
    Ok(hex::encode(h.finalize()))
}
struct JoinedReply {
    work: AdmittedWork,
    lease: String,
    response: upload::Response,
    install_epoch: String,
    observed_after_join: BrokerObservation,
}
/// A joined original effect retained before any journal reply publication.
struct PendingReply {
    work: Work,
    response_fingerprint: String,
}
/// Real original local broker retirement observation. No JSON constructor;
/// a durable unresolved recovery record is not full storage cleanup.
struct BrokerRetirementProof {
    stamp: SessionStamp,
    grant: String,
    lease: String,
    install_epoch: String,
    admission_stopped: bool,
    worker_joined: bool,
    staging_retired: bool,
    recovery_required: bool,
    recovery_durable: bool,
    journal: JournalFence,
}
struct Host {
    approved: ApprovedExport,
    registration: AppRegistrationBinding,
    grant: GrantedRoot,
    stopped: watch::Sender<bool>,
    accept_admission: SyncMutex<()>,
    sessions: SyncMutex<BTreeMap<String, Session>>,
}
impl Host {
    fn new(
        approved: ApprovedExport,
        registration: AppRegistrationBinding,
        grant: GrantedRoot,
    ) -> Self {
        let (stopped, _) = watch::channel(false);
        Self {
            approved,
            registration,
            grant,
            stopped,
            accept_admission: SyncMutex::new(()),
            sessions: SyncMutex::new(BTreeMap::new()),
        }
    }
    fn root_current(&self, service: &CenteralService, state: &ServiceState) -> Result<()> {
        let root = &self.grant;
        if *self.stopped.borrow()
            || root.package != MYFM_PACKAGE
            || root.signer != MYFM_SIGNER
            || root.uid == 0
            || root.install_epoch.is_empty()
            || root.account_generation == 0
            || !wire_id(&root.grant)
            || !digest_hex(&root.root_identity)
            || root.root_identity != self.approved.root_identity
            || root.service_instance != service.persistent_forward_instance
            || !digest_hex(&root.android_provider_generation)
            || state.local_public_key != self.approved.account
            || state.current_device_id != self.approved.device
            || service
                .app_registration_binding(state, &self.approved.app)
                .ok()
                .flatten()
                .as_ref()
                != Some(&self.registration)
            || self.registration.account_public_key != self.approved.account
            || root.peer_device == self.approved.device
            || !digest_hex(&root.peer_device)
            || !matches!(root.profile, upload::UploadProfile::StreamV2 { .. })
            || root.profile.validate().is_err()
        {
            return Err("Original reviewed MyFM upload owner changed".into());
        }
        Ok(())
    }
    /// Only after actual user reviewed exact original root/peer/profile and
    /// applied the matching native write policy. No ordinary READ start arm.
    async fn arm(
        &self,
        service: &CenteralService,
        review: &centeral_sdk::live_folder_policy::FolderPolicyUpdate,
    ) -> Result<()> {
        if !review.policy.ceiling.write {
            return Err("Original new-file policy review absent".into());
        }
        let approval = upload::UploadApproval::single(self.grant.profile)
            .map_err(|_| "Invalid original upload profile")?;
        service
            .arm_folder_upload_registry(&self.approved, review, approval, &self.stopped, |state| {
                self.root_current(service, state)
            })
            .await
    }
    fn current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        tables: &Tables,
        session: &str,
    ) -> Result<SessionStamp> {
        self.root_current(service, state)?;
        let claim = original(state, tables, &self.approved, session, true)?;
        let profile = tables
            .exports
            .get(&self.approved.id)
            .and_then(|e| e.uploads)
            .ok_or("Original profile absent")?
            .for_requested(
                &upload::UploadProfile::from_metadata(&claim.session.metadata)
                    .map_err(|_| "Original profile changed")?,
            )
            .map_err(|_| "Original profile changed")?;
        if profile != self.grant.profile
            || claim.peer_account != self.approved.account
            || hex::encode(claim.peer) != self.grant.peer_device
            || service
                .network
                .as_ref()
                .is_none_or(|network| !network.is_current_generation(&claim.peer, claim.generation))
        {
            return Err("Original reviewed upload route changed".into());
        }
        let binding = BrokerBinding {
            provider: self.grant.service_instance.clone(),
            account: self.approved.account.clone(),
            device: self.approved.device.clone(),
            app: self.approved.app.clone(),
            resource: self.approved.resource.resource_id.clone(),
            public_key: self.approved.public_key.clone(),
            export: self.approved.id.clone(),
            revision: self.approved.revision,
            root_identity: self.approved.root_identity.clone(),
            session: session.into(),
            peer_account: claim.peer_account.clone(),
            peer_device: hex::encode(claim.peer),
            profile,
            registration_revision: self.registration.registration_revision.clone(),
            protocol: upload::PROTOCOL.into(),
        };
        Ok(SessionStamp {
            binding,
            created_at: claim.session.created_at,
            peer: claim.peer,
            generation: claim.generation,
        })
    }
    fn requested_stamp(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        tables: &Tables,
        requested: &SessionRecord,
        generation: u64,
    ) -> Result<SessionStamp> {
        self.root_current(service, state)?;
        let (account, peer) = requested_folder_peer(
            state,
            &service.persistent_forward_instance,
            &self.approved,
            requested,
        )?;
        let export = tables
            .exports
            .get(&self.approved.id)
            .ok_or("Original upload export unavailable")?;
        let profile = export
            .uploads
            .ok_or("Original profile absent")?
            .for_requested(
                &upload::UploadProfile::from_metadata(&requested.metadata)
                    .map_err(|_| "Original profile changed")?,
            )
            .map_err(|_| "Original profile changed")?;
        if tables.stopped
            || export.closed
            || export.approved != self.approved
            || tables.sessions.contains_key(&requested.id)
            || requested.protocol != upload::PROTOCOL
            || account != self.approved.account
            || hex::encode(peer) != self.grant.peer_device
            || profile != self.grant.profile
            || service
                .network
                .as_ref()
                .is_none_or(|network| !network.is_current_generation(&peer, generation))
        {
            return Err("Original reviewed requested upload route changed".into());
        }
        Ok(SessionStamp {
            binding: BrokerBinding {
                provider: self.grant.service_instance.clone(),
                account: self.approved.account.clone(),
                device: self.approved.device.clone(),
                app: self.approved.app.clone(),
                resource: self.approved.resource.resource_id.clone(),
                public_key: self.approved.public_key.clone(),
                export: self.approved.id.clone(),
                revision: self.approved.revision,
                root_identity: self.approved.root_identity.clone(),
                session: requested.id.clone(),
                peer_account: account,
                peer_device: hex::encode(peer),
                profile,
                registration_revision: self.registration.registration_revision.clone(),
                protocol: upload::PROTOCOL.into(),
            },
            created_at: requested.created_at,
            peer,
            generation,
        })
    }
    /// Reserve native original before actual user-scope external Binder open.
    /// Failed/late open retains this exact pending owner, no replacement lookup.
    async fn reserve_open(&self, service: &CenteralService, session: &str) -> Result<PendingOpen> {
        self.reserve_open_inner(service, session, None).await
    }
    async fn reserve_open_inner(
        &self,
        service: &CenteralService,
        session: &str,
        original_attempt: Option<String>,
    ) -> Result<PendingOpen> {
        let native = service.state.lock().await;
        service.folder_reads.with_active_admission(|| {
            let tables = service
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            let requested = native
                .sessions
                .iter()
                .find(|record| record.id == session && record.owner_app == self.approved.app)
                .ok_or("Original requested upload absent")?
                .clone();
            let (event_peer, event_generation) = service
                .peer_event_generation
                .ok_or("Actual upload request event absent")?;
            let stamp =
                self.requested_stamp(service, &native, &tables, &requested, event_generation)?;
            if event_peer != stamp.peer {
                return Err("Actual upload request peer changed".into());
            }
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| "Upload owner unavailable")?;
            if sessions.contains_key(session) || sessions.len() >= MAX_DURABLE_SESSIONS {
                return Err("Original upload session already owned".into());
            }
            let nonce = if let Some(attempt) = original_attempt {
                #[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
                if super::super::super::android_upload_reservations::e2e_test::marker_attempt(
                    &native, session, &attempt,
                ) {
                    attempt
                } else {
                    return Err("Original durable test attempt changed".into());
                }
                #[cfg(not(all(test, target_os = "linux", feature = "mesh-core")))]
                {
                    let _ = attempt;
                    return Err("Private test attempt unavailable".into());
                }
            } else {
                hex::encode(rand::random::<[u8; 32]>())
            };
            let decoder = upload::Decoder::for_profile(stamp.binding.profile)
                .map_err(|_| "Invalid original upload decoder")?;
            sessions.insert(
                session.into(),
                Session {
                    stamp: stamp.clone(),
                    lease: None,
                    lease_live: false,
                    opening_nonce: nonce.clone(),
                    opening_dispatched: false,
                    journal_revision: 0,
                    decoder,
                    highest: 0,
                    active: None,
                    operations: BTreeMap::new(),
                    retired: false,
                    retirement: None,
                    not_admitted: None,
                },
            );
            Ok(PendingOpen {
                stamp,
                requested,
                nonce,
            })
        })
    }
    /// One-use external open only after actual durable original pending nonce
    /// evidence. Process death cannot serialize/recreate the Binder anchor;
    /// exact nonce+binding is retained for cleanup-only cold reconciliation.
    async fn admit_open(
        &self,
        service: &CenteralService,
        original: PendingOpen,
        proof: DurableOpenProof,
        observed: &BrokerObservation,
    ) -> Result<AdmittedOpen> {
        if !observed.matches(&self.grant, None) {
            return Err("Original MyFM review observation changed".into());
        }
        let native = service.state.lock().await;
        service.folder_reads.with_active_admission(|| {
            let tables = service
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            let stamp = self.requested_stamp(
                service,
                &native,
                &tables,
                &original.requested,
                original.stamp.generation,
            )?;
            let mut entries = self
                .sessions
                .lock()
                .map_err(|_| "Upload owner unavailable")?;
            let entry = entries
                .get_mut(&original.stamp.binding.session)
                .ok_or("Original pending upload absent")?;
            if entry.stamp != stamp
                || entry.stamp != original.stamp
                || entry.opening_nonce != original.nonce
                || entry.opening_dispatched
                || entry.retired
                || !proof.journal.matches(
                    &self.grant,
                    &stamp,
                    &entry.opening_nonce,
                    entry.journal_revision,
                )
            {
                return Err("Original durable pending open changed".into());
            }
            entry.opening_dispatched = true;
            entry.journal_revision = proof.journal.revision;
            Ok(AdmittedOpen(original))
        })
    }
    async fn joined_open(
        &self,
        service: &CenteralService,
        original: AdmittedOpen,
        proof: BrokerLeaseProof,
    ) -> Result<()> {
        let original = original.0;
        if proof.stamp != original.stamp
            || proof.nonce != original.nonce
            || proof.original_grant != self.grant.grant
            || proof.install_epoch != self.grant.install_epoch
            || !digest_hex(&proof.lease)
        {
            return Err("Original MyFM lease proof changed".into());
        }
        let id = &original.stamp.binding.session;
        // Binder open already entered. Retain its exact joined lease before
        // revalidating native authority, even if grant/provider revoked while
        // external request was pending. No second open or guessed cleanup.
        {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| "Upload owner unavailable")?;
            let entry = sessions
                .get_mut(id)
                .ok_or("Original pending upload absent")?;
            if entry.stamp != original.stamp
                || entry.opening_nonce != original.nonce
                || entry.lease.is_some()
                || !entry.opening_dispatched
            {
                return Err("Original pending lease changed".into());
            }
            entry.lease = Some(proof.lease.clone());
            // Even a failed journal fsync must not discard the actual returned lease.
            let durable = proof
                .durable_lease
                .ok_or("Original acquired broker lease not durably recorded")?;
            if durable.lease != proof.lease
                || !durable.journal.matches(
                    &self.grant,
                    &entry.stamp,
                    &entry.opening_nonce,
                    entry.journal_revision,
                )
            {
                return Err("Original acquired broker lease not durably recorded".into());
            }
            entry.journal_revision = durable.journal.revision;
        }
        if !proof
            .observed_after_join
            .matches(&self.grant, Some(&proof.lease))
        {
            return Err("Original platform observation changed after open".into());
        }
        // Actual lease durable before native Open. The requested stamp and
        // original authenticated route generation are rechecked atomically by
        // the existing native accept transition before claim and wire Open.
        let accept = service
            .accept_folder_session_guarded(
                &self.approved,
                &original.requested,
                Some(original.stamp.generation),
                |native, tables, account, peer, generation| {
                    // Serialize original revoke/death with this synchronous
                    // state persistence and actual reserved Open queue commit.
                    let admission = self
                        .accept_admission
                        .lock()
                        .map_err(|_| "Original upload accept admission unavailable")?;
                    let stamp = self.requested_stamp(
                        service,
                        native,
                        tables,
                        &original.requested,
                        generation,
                    )?;
                    if stamp != original.stamp
                        || stamp.peer != peer
                        || stamp.binding.peer_account != account
                    {
                        return Err("Original requested upload route changed".into());
                    }
                    let mut sessions = self
                        .sessions
                        .lock()
                        .map_err(|_| "Upload owner unavailable")?;
                    let entry = sessions
                        .get_mut(id)
                        .ok_or("Original pending upload absent")?;
                    if entry.stamp != stamp
                        || entry.opening_nonce != original.nonce
                        || entry.lease.as_deref() != Some(proof.lease.as_str())
                        || entry.retired
                        || entry.lease_live
                    {
                        return Err("Original pending upload lease changed".into());
                    }
                    #[cfg(all(test,target_os="linux",feature="mesh-core"))]
                    if super::super::super::android_upload_reservations::blocks(native,&self.approved.app,id)&&!super::super::super::android_upload_reservations::e2e_test::lease_current(native,id,&original.nonce,&proof.lease){return Err("Original durable test broker lease changed".into());}
                    entry.lease_live = true;
                    Ok(admission)
                },
            )
            .await;
        if accept.is_err() {
            // Maybe native Open was durably committed but wire publication
            // failed. Never refresh route or repeat acceptance; exact owner
            // retirement closes original claim/lease and records uncertainty.
            if let Ok(mut sessions) = self.sessions.lock() {
                if let Some(entry) = sessions.get_mut(id) {
                    entry.retired = true;
                    entry.lease_live = false;
                }
            }
        }
        accept
    }
    /// Native peer-event-only frame admission. Actual service must call this
    /// from consumed event generation, before any generic Event fallback.
    /// One original request at a time; malformed/coalesced extra requests
    /// retire this session, no second command or replay.
    async fn offer_frame(
        &self,
        service: &CenteralService,
        session: &str,
        bytes: &[u8],
    ) -> Result<Option<Work>> {
        let native = service.state.lock().await;
        service.folder_reads.with_active_admission(|| {
            let tables = service
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            let stamp = self.current(service, &native, &tables, session)?;
            if service.peer_event_generation != Some((stamp.peer, stamp.generation)) {
                return Err("Actual upload event generation changed".into());
            }
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| "Upload owner unavailable")?;
            let entry = sessions
                .get_mut(session)
                .ok_or("Original upload lease absent")?;
            if entry.stamp != stamp || entry.retired || entry.active.is_some() || !entry.lease_live
            {
                return Err("Original upload work unresolved".into());
            }
            let lease = entry.lease.clone().ok_or("Original broker lease absent")?;
            let requests = entry.decoder.requests(bytes).map_err(|_| {
                entry.retired = true;
                "Invalid original upload frame"
            })?;
            if requests.is_empty() {
                return Ok(None);
            }
            if requests.len() != 1 {
                entry.retired = true;
                return Err("Coalesced upload work exceeds original one-request ownership".into());
            }
            let request = Arc::new(requests.into_iter().next().unwrap());
            if request.id <= entry.highest {
                entry.retired = true;
                return Err("Upload command replay denied".into());
            }
            let expected = expected(entry, &request)?;
            entry.highest = request.id;
            entry.active = Some(Active {
                request: request.clone(),
                expected,
                dispatched: false,
                output: false,
                joined_response: None,
                joined_observation: None,
                pending: None,
            });
            Ok(Some(Work {
                stamp,
                lease,
                request,
            }))
        })
    }
    /// One-use effect admission immediately before dispatching actual Binder
    /// operation. No lock across external IO; MyFM independently verifies
    /// same original selected root/lease/identity and revocation at effect.
    async fn admit_work(
        &self,
        service: &CenteralService,
        work: Work,
        observed_before: &BrokerObservation,
        proof: DurableWorkProof,
    ) -> Result<AdmittedWork> {
        if !observed_before.matches(&self.grant, Some(&work.lease)) {
            return Err("Original MyFM observation changed before effect".into());
        }
        let native = service.state.lock().await;
        service.folder_reads.with_active_admission(|| {
            let tables = service
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Upload registry unavailable")?;
            let stamp = self.current(service, &native, &tables, &work.stamp.binding.session)?;
            let mut entries = self
                .sessions
                .lock()
                .map_err(|_| "Upload owner unavailable")?;
            let entry = entries
                .get_mut(&work.stamp.binding.session)
                .ok_or("Original upload work absent")?;
            if stamp != work.stamp
                || entry.stamp != stamp
                || entry.retired
                || !entry.lease_live
                || entry.lease.as_deref() != Some(work.lease.as_str())
            {
                return Err("Original upload effect owner changed".into());
            }
            if proof.lease != work.lease
                || proof.request_id != work.request.id
                || proof.command_fingerprint != command_fingerprint(&work)?
                || !proof.journal.matches(
                    &self.grant,
                    &stamp,
                    &entry.opening_nonce,
                    entry.journal_revision,
                )
            {
                return Err("Original upload work was not durably recorded".into());
            }
            entry.journal_revision = proof.journal.revision;
            let active = entry.active.as_mut().ok_or("Original upload work absent")?;
            if active.dispatched || active.output || !Arc::ptr_eq(&active.request, &work.request) {
                return Err("Original upload effect replay denied".into());
            }
            active.dispatched = true;
            Ok(AdmittedWork(work))
        })
    }
    /// Original joined external result. Commit receipt is never accepted from
    /// generic JSON or an old lease: private proof is issued only by actual
    /// Binder worker/owner join. Keep output debt until actual queue ACK.
    fn observe_joined_reply(&self, joined: JoinedReply) -> Result<PendingReply> {
        let work = joined.work.0;
        if joined.lease != work.lease
            || joined.install_epoch != self.grant.install_epoch
            || joined.response.id != work.request.id
        {
            return Err("Original upload reply owner changed".into());
        }
        let payload = joined
            .response
            .encode_for(&work.stamp.binding.profile)
            .map_err(|_| "Invalid original upload response")?;
        let response_fingerprint = hex::encode(Sha256::digest(&payload));
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| "Upload owner unavailable")?;
        let entry = sessions
            .get_mut(&work.stamp.binding.session)
            .ok_or("Original upload work absent")?;
        if entry.stamp != work.stamp || entry.lease.as_deref() != Some(work.lease.as_str()) {
            return Err("Original upload lease changed".into());
        }
        let active = entry.active.as_mut().ok_or("Original upload work absent")?;
        if !active.dispatched
            || !Arc::ptr_eq(&active.request, &work.request)
            || active.output
            || active.joined_response.is_some()
        {
            return Err("Original upload reply replay".into());
        }
        // Retain the original joined result even if the journal later fails;
        // no second external mutation may be dispatched, even after revocation.
        active.joined_response = Some(joined.response);
        active.joined_observation = Some(joined.observed_after_join);
        Ok(PendingReply {
            work,
            response_fingerprint,
        })
    }
    async fn complete(
        &self,
        service: &CenteralService,
        pending_reply: PendingReply,
        durable: DurableReplyProof,
    ) -> Result<()> {
        let work = pending_reply.work;
        let session = work.stamp.binding.session.clone();
        let payload = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| "Upload owner unavailable")?;
            let entry = sessions
                .get_mut(&session)
                .ok_or("Original upload work absent")?;
            if entry.stamp != work.stamp || entry.lease.as_deref() != Some(work.lease.as_str()) {
                return Err("Original upload lease changed".into());
            }
            if durable.lease != work.lease
                || durable.request_id != work.request.id
                || durable.response_fingerprint != pending_reply.response_fingerprint
                || !durable.journal.matches(
                    &self.grant,
                    &entry.stamp,
                    &entry.opening_nonce,
                    entry.journal_revision,
                )
            {
                return Err("Original broker reply not durably recorded".into());
            }
            let active = entry.active.as_ref().ok_or("Original upload work absent")?;
            if !active.dispatched || !Arc::ptr_eq(&active.request, &work.request) || active.output {
                return Err("Original upload reply replay".into());
            }
            let response = active
                .joined_response
                .as_ref()
                .ok_or("Original joined result absent")?;
            let payload = response
                .encode_for(&work.stamp.binding.profile)
                .map_err(|_| "Invalid original upload response")?;
            if hex::encode(Sha256::digest(&payload)) != pending_reply.response_fingerprint {
                return Err("Original joined result changed".into());
            }
            let expected = active.expected.clone();
            let reply = response.reply.clone();
            let observed_current = active
                .joined_observation
                .as_ref()
                .is_some_and(|o| o.matches(&self.grant, Some(&work.lease)));
            entry.journal_revision = durable.journal.revision;
            apply_reply(entry, &expected, &reply)?;
            entry.active.as_mut().unwrap().output = true;
            if !observed_current {
                return Err("Original MyFM observation changed after effect".into());
            }
            payload
        };
        let frame = SessionPayloadFrameRef {
            frame: "session_payload",
            app_id: &self.approved.app,
            session_id: &session,
            payload: &payload,
            datagram: false,
        };
        let (bytes, _permit) = service
            .serialize_peer_value(&frame, "Upload response exceeds peer frame")
            .await?;
        let network = service
            .network
            .as_ref()
            .ok_or("Original upload transport absent")?;
        let reservation = network
            .reserve_shared(work.stamp.peer, Some(work.stamp.generation), bytes)
            .await?;
        let pending = {
            let native = service.state.lock().await;
            service.folder_reads.with_active_admission(|| {
                let tables = service
                    .folder_reads
                    .tables
                    .lock()
                    .map_err(|_| "Upload registry unavailable")?;
                let stamp = self.current(service, &native, &tables, &session)?;
                let mut sessions = self
                    .sessions
                    .lock()
                    .map_err(|_| "Upload owner unavailable")?;
                let entry = sessions
                    .get_mut(&session)
                    .ok_or("Original upload session absent")?;
                if stamp != work.stamp
                    || entry.retired
                    || !entry.lease_live
                    || entry.lease.as_deref() != Some(work.lease.as_str())
                    || entry.active.as_ref().is_none_or(|a| {
                        !a.output || a.pending.is_some() || !Arc::ptr_eq(&a.request, &work.request)
                    })
                {
                    return Err("Original upload output owner changed".into());
                }
                let pending = Arc::new(tokio::sync::Mutex::new(reservation.commit()?.retain()));
                entry.active.as_mut().unwrap().pending = Some(pending.clone());
                Ok(pending)
            })?
        };
        // Actual original queue/writer waiter retained in active owner even if
        // this future is cancelled. Success means local ACK, not remote receipt.
        pending.lock().await.settle().await?;
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| "Upload owner unavailable")?;
        let entry = sessions
            .get_mut(&session)
            .ok_or("Original upload session absent")?;
        if entry.active.as_ref().is_none_or(|a| {
            !a.output
                || !Arc::ptr_eq(&a.request, &work.request)
                || a.pending.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &pending))
        }) {
            return Err("Original output settlement changed".into());
        }
        entry.active = None;
        Ok(())
    }
    /// Stop/retirement requires actual original Binder worker join and actual
    /// local queue settlement. Retain exact durable recovery receipt, never
    /// release it as clean closure; external owner persists original binding
    /// before dispatch and must reconcile it after restart.
    async fn settle_retired(&self, proof: BrokerRetirementProof) -> Result<bool> {
        let id = proof.stamp.binding.session.clone();
        if !proof.admission_stopped
            || !proof.worker_joined
            || proof.grant != self.grant.grant
            || proof.install_epoch != self.grant.install_epoch
            || (!proof.staging_retired && !proof.recovery_required)
            || (proof.recovery_required && !proof.recovery_durable)
        {
            return Err("Original broker retirement remains unresolved".into());
        }
        let pending = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| "Upload owner unavailable")?;
            let entry = sessions.get(&id).ok_or("Original upload owner absent")?;
            if !entry.retired
                || entry.stamp != proof.stamp
                || entry.lease.as_deref() != Some(proof.lease.as_str())
                || entry.retirement.is_some()
            {
                return Err("Original broker retirement changed".into());
            }
            entry.active.as_ref().and_then(|a| a.pending.clone())
        };
        if let Some(pending) = pending {
            let _ = pending.lock().await.settle().await;
        }
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| "Upload owner unavailable")?;
        let entry = sessions
            .get_mut(&id)
            .ok_or("Original upload owner absent")?;
        if !entry.retired
            || entry.stamp != proof.stamp
            || entry.lease.as_deref() != Some(proof.lease.as_str())
            || entry.retirement.is_some()
        {
            return Err("Original broker retirement changed".into());
        }
        if !proof.journal.matches(
            &self.grant,
            &entry.stamp,
            &entry.opening_nonce,
            entry.journal_revision,
        ) {
            return Err("Original broker retirement not durably recorded".into());
        }
        entry.journal_revision = proof.journal.revision;
        let clean = proof.staging_retired && !proof.recovery_required;
        entry.retirement = Some(proof);
        entry.lease_live = false;
        // Explicit external close_ack (actual original receipt consumption)
        // remains future integration. No root/record removed here.
        Ok(clean)
    }
    /// Reconcile a joined original lost-open only after the external broker
    /// explicitly records absence of admission and Central persists that
    /// exact receipt. Never infer this from absence of a lease. The original
    /// receipt remains retained for explicit external abandon_ack.
    fn settle_not_admitted(&self, proof: BrokerNotAdmittedProof) -> Result<()> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| "Upload owner unavailable")?;
        let entry = sessions
            .get_mut(&proof.stamp.binding.session)
            .ok_or("Original pending upload absent")?;
        if !entry.retired
            || !entry.opening_dispatched
            || entry.lease.is_some()
            || entry.lease_live
            || entry.active.is_some()
            || entry.retirement.is_some()
            || entry.not_admitted.is_some()
            || entry.stamp != proof.stamp
            || entry.opening_nonce != proof.nonce
            || proof.grant != self.grant.grant
            || proof.install_epoch != self.grant.install_epoch
            || !digest_hex(&proof.receipt_fingerprint)
            || !proof.journal.matches(
                &self.grant,
                &entry.stamp,
                &entry.opening_nonce,
                entry.journal_revision,
            )
        {
            return Err("Original lost-open admission remains unresolved".into());
        }
        entry.journal_revision = proof.journal.revision;
        entry.not_admitted = Some(proof);
        Ok(())
    }
    /// Immediate native stop before asynchronous original broker cancellation
    /// and worker join. An already admitted commit is not relabeled cancelled.
    fn retire(&self) {
        // No external IO or await here. If an Open publication already won
        // admission, retirement follows that exact committed owner; otherwise
        // the later requested-route check fails before publication.
        let _admission = match self.accept_admission.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        self.stopped.send_replace(true);
        if let Ok(mut entries) = self.sessions.lock() {
            for entry in entries.values_mut() {
                entry.retired = true;
                entry.lease_live = false;
            }
        }
    }
}
fn wire_id(value: &str) -> bool {
    centeral_sdk::live_folder::valid_id(value)
}
fn digest_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn expected(entry: &Session, request: &upload::Request) -> Result<Expected> {
    use upload::Command::*;
    Ok(match &request.command {
        Capabilities => Expected::Capabilities,
        List { .. } => Expected::List,
        Begin { intent } => {
            if entry.operations.contains_key(&request.id)
                || entry.operations.len() >= upload::MAX_OPERATIONS
            {
                return Err("Original upload operation unavailable".into());
            }
            Expected::Begin {
                intent: intent.clone(),
            }
        }
        Chunk {
            operation,
            offset,
            bytes,
        } => {
            let op = entry
                .operations
                .get(operation)
                .ok_or("Original upload operation absent")?;
            if op.receipt.phase != upload::Phase::Receiving
                || *offset != op.digest.bytes()
                || offset
                    .checked_add(bytes.len() as u64)
                    .is_none_or(|n| n > op.intent.size)
            {
                return Err("Original upload range changed".into());
            }
            let mut digest = op.digest.clone();
            digest
                .update(bytes)
                .map_err(|_| "Original upload digest length changed")?;
            Expected::Chunk {
                operation: *operation,
                intent: op.intent.clone(),
                digest,
            }
        }
        Commit { operation } => {
            let op = entry
                .operations
                .get(operation)
                .ok_or("Original upload operation absent")?;
            if op.receipt.phase != upload::Phase::Receiving
                || op.digest.bytes() != op.intent.size
                || op.digest.sha256() != op.intent.sha256
            {
                return Err("Original upload content incomplete".into());
            }
            Expected::Commit {
                operation: *operation,
                intent: op.intent.clone(),
            }
        }
        Get { operation } | Cancel { operation } => {
            let op = entry
                .operations
                .get(operation)
                .ok_or("Original upload operation absent")?;
            Expected::Inspect {
                operation: *operation,
                intent: op.intent.clone(),
                cancel: matches!(&request.command, Cancel { .. }),
            }
        }
        Forget { receipt } => {
            let op = entry
                .operations
                .get(&receipt.operation)
                .ok_or("Original upload operation absent")?;
            if op.receipt != *receipt || !receipt.terminal() {
                return Err("Original upload terminal receipt changed".into());
            }
            Expected::Forget {
                operation: receipt.operation,
            }
        }
    })
}

/// Exact original broker receipt correlation. Receiving prefix hash is checked
/// against bytes in the original admitted request, not a caller-supplied digest.
/// Unknown mutation outcome is retained, never treated as retryable failure or
/// success. Stronger actual local publication/journal proof belongs to broker.
fn apply_reply(entry: &mut Session, expected: &Expected, reply: &upload::Reply) -> Result<()> {
    use upload::{Phase, Reply};
    match (expected, reply) {
        (
            Expected::Capabilities,
            Reply::Capabilities {
                max_file_bytes,
                max_chunk_bytes,
                new_file_only,
            },
        ) if *new_file_only
            && *max_file_bytes == entry.stamp.binding.profile.limits().max_file_bytes
            && *max_chunk_bytes == entry.stamp.binding.profile.limits().max_chunk_bytes =>
        {
            Ok(())
        }
        (Expected::List, Reply::Directory { page }) => page
            .validate()
            .map_err(|_| "Invalid original folder page".into()),
        (Expected::Begin { intent }, Reply::State { receipt }) => {
            let digest = TransferDigest::default();
            let id = entry
                .active
                .as_ref()
                .ok_or("Original begin absent")?
                .request
                .id;
            if receipt.operation != id
                || receipt.intent != *intent
                || receipt.bytes != 0
                || receipt.sha256 != digest.sha256()
                || !matches!(
                    receipt.phase,
                    Phase::Receiving | Phase::RecoveryRequired | Phase::Conflict | Phase::Cancelled
                )
            {
                return Err("Original begin receipt changed".into());
            }
            entry.operations.insert(
                id,
                Operation {
                    intent: intent.clone(),
                    digest,
                    receipt: receipt.clone(),
                },
            );
            Ok(())
        }
        (
            Expected::Chunk {
                operation,
                intent,
                digest,
            },
            Reply::State { receipt },
        ) => {
            let op = entry
                .operations
                .get_mut(operation)
                .ok_or("Original chunk absent")?;
            if receipt.operation != *operation
                || receipt.intent != *intent
                || !matches!(
                    receipt.phase,
                    Phase::Receiving | Phase::RecoveryRequired | Phase::Cancelled
                )
            {
                return Err("Original chunk receipt changed".into());
            }
            // Either exact acknowledged new prefix or explicit uncertainty
            // retaining the prior verified prefix; never infer unknown bytes.
            if receipt.bytes == digest.bytes() && receipt.sha256 == digest.sha256() {
                op.digest = digest.clone();
            } else if receipt.phase == Phase::Receiving
                || receipt.bytes != op.digest.bytes()
                || receipt.sha256 != op.digest.sha256()
            {
                return Err("Original chunk prefix changed".into());
            }
            op.receipt = receipt.clone();
            Ok(())
        }
        (Expected::Commit { operation, intent }, Reply::State { receipt }) => {
            let op = entry
                .operations
                .get_mut(operation)
                .ok_or("Original commit absent")?;
            if receipt.operation != *operation
                || receipt.intent != *intent
                || receipt.bytes != op.digest.bytes()
                || receipt.sha256 != op.digest.sha256()
                || !matches!(
                    receipt.phase,
                    Phase::Committed | Phase::Conflict | Phase::Cancelled | Phase::RecoveryRequired
                )
            {
                return Err("Original commit receipt differs".into());
            }
            op.receipt = receipt.clone();
            Ok(())
        }
        (
            Expected::Inspect {
                operation,
                intent,
                cancel,
            },
            Reply::State { receipt },
        ) => {
            let op = entry
                .operations
                .get_mut(operation)
                .ok_or("Original recovery operation absent")?;
            if receipt.operation != *operation
                || receipt.intent != *intent
                || receipt.bytes != op.digest.bytes()
                || receipt.sha256 != op.digest.sha256()
                || (*cancel && receipt.phase == Phase::Receiving)
            {
                return Err("Original recovery receipt differs".into());
            }
            op.receipt = receipt.clone();
            Ok(())
        }
        (Expected::Forget { operation }, Reply::Forgotten { operation: id }) if operation == id => {
            entry.operations.remove(operation);
            Ok(())
        }
        // Any mutation failure without a correlated original receipt means the
        // actual broker state needs retained recovery; no generic fallback.
        _ => Err("Original broker reply does not prove admitted operation".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn binding() -> BrokerBinding {
        BrokerBinding {
            provider: "a".repeat(32),
            account: "b".repeat(64),
            device: "c".repeat(64),
            app: "centeral.shared-folders".into(),
            resource: "owned-resource".into(),
            public_key: "d".repeat(64),
            export: "owned-export".into(),
            revision: 1,
            root_identity: "e".repeat(64),
            session: "owned-session".into(),
            peer_account: "b".repeat(64),
            peer_device: "f".repeat(64),
            profile: upload::UploadProfile::streaming(),
            registration_revision: "owned-registration".into(),
            protocol: upload::PROTOCOL.into(),
        }
    }
    fn session() -> Session {
        let binding = binding();
        Session {
            decoder: upload::Decoder::for_profile(binding.profile).unwrap(),
            stamp: SessionStamp {
                binding,
                created_at: 1,
                peer: [0xff; 32],
                generation: 1,
            },
            lease: Some("8".repeat(64)),
            lease_live: true,
            opening_nonce: "9".repeat(64),
            opening_dispatched: true,
            journal_revision: 1,
            highest: 0,
            active: None,
            operations: BTreeMap::new(),
            retired: false,
            retirement: None,
            not_admitted: None,
        }
    }
    fn enter(entry: &mut Session, id: u64, command: upload::Command) -> Result<Expected> {
        let request = Arc::new(upload::Request { id, command });
        let value = expected(entry, &request)?;
        entry.active = Some(Active {
            request,
            expected: value.clone(),
            dispatched: true,
            output: false,
            joined_response: None,
            joined_observation: None,
            pending: None,
        });
        Ok(value)
    }
    #[test]
    fn exact_upload_receipts_reject_wrong_prefix_intent_and_early_commit() {
        let mut entry = session();
        let data = b"owned chunks";
        let mut digest = TransferDigest::default();
        digest.update(data).unwrap();
        let intent = upload::Intent {
            parent: "root".into(),
            name: "owned.bin".into(),
            size: data.len() as u64,
            sha256: digest.sha256(),
        };
        let begin = enter(
            &mut entry,
            1,
            upload::Command::Begin {
                intent: intent.clone(),
            },
        )
        .unwrap();
        let mut receipt = upload::Receipt {
            operation: 1,
            intent: intent.clone(),
            bytes: 0,
            sha256: TransferDigest::default().sha256(),
            phase: upload::Phase::Receiving,
        };
        apply_reply(
            &mut entry,
            &begin,
            &upload::Reply::State {
                receipt: receipt.clone(),
            },
        )
        .unwrap();
        assert!(enter(&mut entry, 2, upload::Command::Commit { operation: 1 }).is_err());
        assert!(
            enter(
                &mut entry,
                2,
                upload::Command::Chunk {
                    operation: 1,
                    offset: 1,
                    bytes: data.to_vec()
                }
            )
            .is_err()
        );
        let chunk = enter(
            &mut entry,
            2,
            upload::Command::Chunk {
                operation: 1,
                offset: 0,
                bytes: data.to_vec(),
            },
        )
        .unwrap();
        receipt.bytes = data.len() as u64;
        receipt.sha256 = "0".repeat(64);
        assert!(
            apply_reply(
                &mut entry,
                &chunk,
                &upload::Reply::State {
                    receipt: receipt.clone()
                }
            )
            .is_err()
        );
        assert_eq!(entry.operations[&1].digest.bytes(), 0);
        receipt.sha256 = digest.sha256();
        apply_reply(
            &mut entry,
            &chunk,
            &upload::Reply::State {
                receipt: receipt.clone(),
            },
        )
        .unwrap();
        let commit = enter(&mut entry, 3, upload::Command::Commit { operation: 1 }).unwrap();
        receipt.phase = upload::Phase::Committed;
        let mut wrong = receipt.clone();
        wrong.intent.name = "replacement.bin".into();
        assert!(
            apply_reply(
                &mut entry,
                &commit,
                &upload::Reply::State { receipt: wrong }
            )
            .is_err()
        );
        apply_reply(
            &mut entry,
            &commit,
            &upload::Reply::State {
                receipt: receipt.clone(),
            },
        )
        .unwrap();
        assert_eq!(entry.operations[&1].receipt.phase, upload::Phase::Committed);
        let forget = enter(&mut entry, 4, upload::Command::Forget { receipt }).unwrap();
        assert!(
            apply_reply(
                &mut entry,
                &forget,
                &upload::Reply::Forgotten { operation: 2 }
            )
            .is_err()
        );
        apply_reply(
            &mut entry,
            &forget,
            &upload::Reply::Forgotten { operation: 1 },
        )
        .unwrap();
        assert!(entry.operations.is_empty());
    }
    #[test]
    fn broker_observation_lease_and_install_generation_are_exact() {
        let root = GrantedRoot {
            grant: "owned-grant".into(),
            root_identity: "e".repeat(64),
            package: MYFM_PACKAGE.into(),
            signer: MYFM_SIGNER.into(),
            uid: 1234,
            install_epoch: "owned-install".into(),
            account_generation: 1,
            service_instance: "a".repeat(32),
            android_provider_generation: "1".repeat(64),
            peer_device: "f".repeat(64),
            profile: upload::UploadProfile::streaming(),
        };
        let entry = session();
        let mut journal = JournalFence {
            stamp: entry.stamp.clone(),
            grant: root.grant.clone(),
            opening_nonce: entry.opening_nonce.clone(),
            android_provider_generation: root.android_provider_generation.clone(),
            account_generation: root.account_generation,
            install_epoch: root.install_epoch.clone(),
            revision: 2,
        };
        assert!(journal.matches(&root, &entry.stamp, &entry.opening_nonce, 1));
        assert!(!journal.matches(&root, &entry.stamp, &entry.opening_nonce, 2));
        assert!(!journal.matches(&root, &entry.stamp, &"0".repeat(64), 1));
        journal.android_provider_generation = root.service_instance.clone();
        assert!(!journal.matches(&root, &entry.stamp, &entry.opening_nonce, 1));
        journal.android_provider_generation = root.android_provider_generation.clone();
        journal.install_epoch = "different-install".into();
        assert!(!journal.matches(&root, &entry.stamp, &entry.opening_nonce, 1));
        let mut observed = BrokerObservation {
            package: root.package.clone(),
            signer: root.signer.clone(),
            uid: root.uid,
            install_epoch: root.install_epoch.clone(),
            account_generation: root.account_generation,
            service_instance: root.service_instance.clone(),
            android_provider_generation: root.android_provider_generation.clone(),
            grant: root.grant.clone(),
            root_identity: root.root_identity.clone(),
            lease: Some("owned-lease".into()),
        };
        assert!(observed.matches(&root, Some("owned-lease")));
        assert!(!observed.matches(&root, None));
        assert!(!observed.matches(&root, Some("replacement")));
        observed.account_generation += 1;
        assert!(!observed.matches(&root, Some("owned-lease")));
        observed.account_generation -= 1;
        observed.install_epoch = "replacement-install".into();
        assert!(!observed.matches(&root, Some("owned-lease")));
    }
}

// Actual encrypted same-account native transition regression. This intentionally
// qualifies only the requested-route/queue guard, using a synthetic native
// review and a deterministic test admission gate. It does not manufacture an
// Android Binder/journal receipt, invoke the broker, or claim a file effect.
#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
mod paired_requested_tests {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::{Client, live_folder_policy::*};
    use std::{future::Future, time::Duration};
    const APP: &str = "owned.android-upload.requested";
    fn fail(e: impl std::fmt::Display) -> String {
        e.to_string()
    }
    fn require(ok: bool, msg: &str) -> Result<()> {
        if ok { Ok(()) } else { Err(msg.into()) }
    }
    async fn requested(
        service: &CenteralService,
        visitor: &Client,
        approved: &ApprovedExport,
        profile: upload::UploadProfile,
    ) -> Result<(SessionRecord, u64)> {
        let mut metadata = BTreeMap::from([
            ("centeral.live_folder.export_id".into(), approved.id.clone()),
            (
                "centeral.live_folder.export_revision".into(),
                approved.revision.to_string(),
            ),
        ]);
        profile.bind_metadata(&mut metadata).map_err(fail)?;
        let offer = visitor
            .open_session(
                Target::Device {
                    device_id: approved.device.clone(),
                },
                upload::PROTOCOL,
                SessionTransport::ReliableStream,
                metadata,
            )
            .await
            .map_err(fail)?;
        loop {
            let state = service.state.lock().await;
            if let Some(row) = state
                .sessions
                .iter()
                .find(|row| row.id == offer.id && row.status == SessionStatus::Requested)
            {
                let (_, peer) = requested_folder_peer(
                    &state,
                    &service.persistent_forward_instance,
                    approved,
                    row,
                )?;
                let generation = service
                    .network
                    .as_ref()
                    .and_then(|network| network.connection_generation(&peer))
                    .ok_or("Actual original request route absent")?;
                return Ok((row.clone(), generation));
            }
            drop(state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    async fn exercise(pair: &mut OwnedMeshPair) -> Result<()> {
        pair.setup().await?;
        let service = pair.service(0)?;
        let local = pair.pair().side(0)?;
        let remote = pair.pair().side(1)?;
        let host = pair.pair().client(0, APP).await?;
        let visitor = pair.pair().client(1, APP).await?;
        require(
            local.account_id == remote.account_id,
            "Owned pair not same-account",
        )?;
        host.register_app(
            "Owned Android upload requested",
            vec![wire::PROTOCOL.into(), upload::PROTOCOL.into()],
        )
        .await
        .map_err(fail)?;
        let registered = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, APP)
                .map_err(|_| "Original native registration unavailable")?
                .ok_or("Original registration absent")?
        };
        loop {
            let current = {
                let state = service.state.lock().await;
                service
                    .app_registration_binding(&state, APP)
                    .map_err(|_| "Original native registration unavailable")?
            };
            require(
                current.as_ref() == Some(&registered),
                "Original registration changed",
            )?;
            if let Some(seen) = visitor.app_registration_binding().await.map_err(fail)? {
                if seen.account_public_key == registered.account_public_key
                    && seen.app == registered.app
                    && seen.registration_revision == registered.registration_revision
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let resource = host
            .register_resource(
                "owned-upload",
                "Owned synthetic native route only",
                ResourceKind::KeyValue,
                BTreeMap::new(),
            )
            .await
            .map_err(fail)?;
        let approved = ApprovedExport {
            id: "owned-upload-route".into(),
            revision: 1,
            account: local.account_id.clone(),
            device: local.device_id.clone(),
            app: APP.into(),
            resource: resource.key.clone(),
            public_key: resource.public_key.clone(),
            root_identity: "e".repeat(64),
        };
        service.approve_folder_export(approved.clone()).await?;
        let rights = FolderRights {
            read: true,
            write: true,
        };
        let policy = FolderPolicy {
            version: 1,
            ceiling: rights,
            grants: vec![FolderGrant {
                principal: FolderPrincipal::Account {
                    account: local.account_id.clone(),
                },
                rights,
            }],
        };
        let review = host
            .preview_folder_policy(FolderPolicyPreviewRequest {
                target: FolderPolicyTarget {
                    provider_instance: service.persistent_forward_instance.clone(),
                    export_id: approved.id.clone(),
                    export_revision: approved.revision,
                },
                policy,
            })
            .await
            .map_err(fail)?
            .update;
        host.update_folder_policy(review.clone())
            .await
            .map_err(fail)?;
        let profile = upload::UploadProfile::streaming();
        let stopped = watch::channel(false).0;
        service
            .arm_folder_upload_registry(
                &approved,
                &review,
                upload::UploadApproval::single(profile).map_err(fail)?,
                &stopped,
                |_| Ok(()),
            )
            .await?;
        let (first, first_generation) = requested(&service, &visitor, &approved, profile).await?;
        let payload = upload::Request {
            id: 1,
            command: upload::Command::Capabilities,
        }
        .encode_for(&profile)
        .map_err(fail)?;
        require(
            visitor
                .session_write(&first.id, payload.clone())
                .await
                .is_err(),
            "Requester sent before actual Open",
        )?;
        // Simulated native admission missing durable lease, never a fabricated
        // durable proof; verify actual peer and host remain Requested.
        let denied = service
            .accept_folder_session_guarded(
                &approved,
                &first,
                Some(first_generation),
                |_, _, _, _, _| Err::<(), _>("Owned test admission withheld".into()),
            )
            .await;
        require(denied.is_err(), "Denied platform gate exposed Open")?;
        {
            let state = service.state.lock().await;
            require(
                state
                    .sessions
                    .iter()
                    .any(|row| row.id == first.id && row.status == SessionStatus::Requested),
                "Denied gate changed original session",
            )?;
            let tables = service
                .folder_reads
                .tables
                .lock()
                .map_err(|_| "Owned registry unavailable")?;
            require(
                !tables.sessions.contains_key(&first.id),
                "Denied gate created a claim",
            )?;
        }
        require(
            visitor
                .session_write(&first.id, payload.clone())
                .await
                .is_err(),
            "Denied gate permits payload",
        )?;
        service.reject_folder_session(&approved, &first).await?;
        let (stale, old) = requested(&service, &visitor, &approved, profile).await?;
        pair.replace_keyboard_test_transport().await?;
        let peer = decode_public_key(&remote.device_id)?;
        loop {
            if service
                .network
                .as_ref()
                .and_then(|n| n.connection_generation(&peer))
                .is_some_and(|generation| generation != old)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let entered = std::sync::atomic::AtomicBool::new(false);
        let denied = service
            .accept_folder_session_guarded(&approved, &stale, Some(old), |_, _, _, _, _| {
                entered.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;
        require(
            denied.is_err() && !entered.load(std::sync::atomic::Ordering::SeqCst),
            "Stale route reached original gate or exposed Open",
        )?;
        require(
            visitor
                .session_write(&stale.id, payload.clone())
                .await
                .is_err(),
            "Stale route permits payload",
        )?;
        // Close original stale request only through its actual native reject if
        // still Requested; replacement transport cannot adopt that authority.
        if service
            .state
            .lock()
            .await
            .sessions
            .iter()
            .any(|row| row.id == stale.id && row.status == SessionStatus::Requested)
        {
            service.reject_folder_session(&approved, &stale).await?;
        }
        let (fresh, generation) = requested(&service, &visitor, &approved, profile).await?;
        service
            .accept_folder_session_guarded(&approved, &fresh, Some(generation), |_, _, _, _, _| {
                Ok(())
            })
            .await?;
        let mut cursor = 0;
        loop {
            let mut open = false;
            for event in visitor
                .wait_events(cursor, 128, Duration::from_millis(250))
                .await
                .map_err(fail)?
            {
                cursor = cursor.max(event.sequence);
                if matches!(&event.event,Event::SessionChanged(row) if row.id==fresh.id && row.status==SessionStatus::Open)
                {
                    open = true;
                    break;
                }
            }
            if open {
                break;
            }
        }
        // No payload or effect submitted after Open; positive guard demonstrates
        // normal transition survives exact current route. Native claim owned.
        service
            .close_folder_adapter_session(&approved, &fresh.id)
            .await?;
        service
            .stop_and_join_folder_export(APP, &approved.id, approved.revision)
            .await?;
        Ok(())
    }
    #[tokio::test]
    #[ignore = "owned actual same-account requested route and native Open guard; no platform effect"]
    async fn actual_requested_upload_guard_rejects_before_open_and_after_generation_replacement() {
        let mut pair = OwnedMeshPair::new().expect("owned fixture");
        let result = {
            let f = exercise(&mut pair);
            tokio::pin!(f);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.as_mut().poll(cx)))
                {
                    Ok(value) => value,
                    Err(_) => {
                        std::task::Poll::Ready(Err("owned requested fixture panicked".into()))
                    }
                }
            });
            tokio::time::timeout(Duration::from_secs(150), guarded).await
        };
        let cleanup = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))),
            "owned requested cleanup failed: {:?}",
            pair.owned_remaining()
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned requested route failed: {result:?}"
        );
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
#[path = "android_upload_e2e_host.rs"]
pub(in crate::service) mod e2e;

/// Dedicated no-read host reuses the actual upload request/receipt ledger,
/// rolling prefix digests and command fingerprint above. No ApprovedExport
/// or read-policy authority, no duplicate protocol/parser.
pub(in crate::service) struct DedicatedWorkLedger {
    entry: Session,
    sequence: u64,
    previous_output: [u8; 32],
    joined_hashes: Option<([u8; 32], [u8; 32])>,
    joined_raw_seen: Option<[u8; 32]>,
}
pub(in crate::service) struct DedicatedWorkNotice {
    pub request_id: u64,
    pub sequence: u64,
    pub metadata: Vec<u8>,
    pub raw: Vec<u8>,
    pub command_fingerprint: [u8; 32],
    pub previous_output: [u8; 32],
}
impl DedicatedWorkLedger {
    pub(in crate::service) fn from_original(
        binding: BrokerBinding,
        peer: [u8; 32],
        generation: u64,
        created_at: u64,
        attempt: String,
        lease: String,
        journal_revision: u64,
    ) -> Result<Self> {
        if !digest_hex(&attempt)
            || !digest_hex(&lease)
            || attempt == lease
            || generation == 0
            || created_at == 0
            || journal_revision == 0
        {
            return Err("Original dedicated upload lease invalid".into());
        }
        let decoder = upload::Decoder::for_profile(binding.profile)
            .map_err(|_| "Original upload profile invalid")?;
        Ok(Self {
            entry: Session {
                stamp: SessionStamp {
                    binding,
                    created_at,
                    peer,
                    generation,
                },
                lease: Some(lease),
                lease_live: true,
                opening_nonce: attempt,
                opening_dispatched: true,
                journal_revision,
                decoder,
                highest: 0,
                active: None,
                operations: BTreeMap::new(),
                retired: false,
                retirement: None,
                not_admitted: None,
            },
            sequence: 0,
            previous_output: [0; 32],
            joined_hashes: None,
            joined_raw_seen: None,
        })
    }
    pub(in crate::service) fn offer(&mut self, bytes: &[u8]) -> Result<bool> {
        if self.entry.retired || !self.entry.lease_live || self.entry.active.is_some() {
            return Err("Original upload work is not idle".into());
        }
        let frames = self
            .entry
            .decoder
            .requests(bytes)
            .map_err(|_| "Invalid original upload request frame")?;
        if frames.is_empty() {
            return Ok(false);
        }
        if frames.len() != 1 {
            return Err("Original upload request must be sequential".into());
        }
        let request = frames
            .into_iter()
            .next()
            .ok_or("Original upload request absent")?;
        if request.id <= self.entry.highest || request.id > i64::MAX as u64 {
            return Err("Original upload request replay".into());
        }
        request
            .command
            .validate_for(&self.entry.stamp.binding.profile)
            .map_err(|_| "Original upload request rejected")?;
        let expected = expected(&self.entry, &request)?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or("Original upload sequence exhausted")?;
        self.entry.highest = request.id;
        self.entry.active = Some(Active {
            request: Arc::new(request),
            expected,
            dispatched: false,
            output: false,
            joined_response: None,
            joined_observation: None,
            pending: None,
        });
        self.joined_hashes = None;
        self.joined_raw_seen = None;
        Ok(true)
    }
    fn original_work(&self) -> Result<Work> {
        let active = self
            .entry
            .active
            .as_ref()
            .ok_or("Original upload work absent")?;
        Ok(Work {
            stamp: self.entry.stamp.clone(),
            lease: self
                .entry
                .lease
                .clone()
                .ok_or("Original upload lease absent")?,
            request: active.request.clone(),
        })
    }
    pub(in crate::service) fn notice(&self) -> Result<DedicatedWorkNotice> {
        if self.entry.retired
            || self
                .entry
                .active
                .as_ref()
                .is_none_or(|active| active.dispatched || active.output)
        {
            return Err("Original upload work already admitted".into());
        }
        let work = self.original_work()?;
        let (request_id, metadata, raw) = binder_command(&work)?;
        let fingerprint: [u8; 32] = hex::decode(command_fingerprint(&work)?)
            .map_err(|_| "Original upload fingerprint")?
            .try_into()
            .map_err(|_| "Original upload fingerprint")?;
        Ok(DedicatedWorkNotice {
            request_id,
            sequence: self.sequence,
            metadata,
            raw: raw.unwrap_or(&[]).to_vec(),
            command_fingerprint: fingerprint,
            previous_output: self.previous_output,
        })
    }
    /// Exact native expected CUHJ1 WorkPending payload. No caller digest or
    /// second command can construct a proof.
    pub(in crate::service) fn pending_body(&self) -> Result<[u8; 148]> {
        let work = self.original_work()?;
        let (request_id, metadata, raw) = binder_command(&work)?;
        let raw = raw.unwrap_or(&[]);
        let fingerprint =
            hex::decode(command_fingerprint(&work)?).map_err(|_| "Original upload fingerprint")?;
        let mut body = [0u8; 148];
        body[..8].copy_from_slice(&request_id.to_be_bytes());
        body[8..16].copy_from_slice(&self.sequence.to_be_bytes());
        body[16..48].copy_from_slice(&Sha256::digest(metadata));
        body[48..52].copy_from_slice(&(raw.len() as u32).to_be_bytes());
        if !raw.is_empty() {
            body[52..84].copy_from_slice(&Sha256::digest(raw));
        }
        body[84..116].copy_from_slice(&self.previous_output);
        body[116..148].copy_from_slice(&fingerprint);
        Ok(body)
    }
    pub(in crate::service) fn admit(&mut self, revision: u64, expected: [u8; 148]) -> Result<()> {
        if self.entry.retired
            || self.pending_body()? != expected
            || revision <= self.entry.journal_revision
        {
            return Err("Original upload pending journal changed".into());
        }
        let active = self
            .entry
            .active
            .as_mut()
            .ok_or("Original upload work absent")?;
        if active.dispatched || active.output {
            return Err("Original upload effect replay denied".into());
        }
        active.dispatched = true;
        self.entry.journal_revision = revision;
        Ok(())
    }
    /// Actual joined broker result, before any journal/output check. Raw
    /// reply hash is retained alongside normalized SDK response; stale owner
    /// still retains exact original result, never dispatches a second effect.
    pub(in crate::service) fn joined(
        &mut self,
        request_id: u64,
        sequence: u64,
        raw_reply: &[u8],
    ) -> Result<[u8; 80]> {
        if raw_reply.is_empty()
            || raw_reply.len() > upload::MAX_FRAME_BYTES
            || sequence != self.sequence
        {
            return Err("Original upload joined frame changed".into());
        }
        let active = self
            .entry
            .active
            .as_mut()
            .ok_or("Original upload work absent")?;
        if !active.dispatched
            || active.output
            || active.request.id != request_id
            || active.joined_response.is_some()
            || self.joined_raw_seen.is_some()
        {
            return Err("Original upload reply replay denied".into());
        }
        self.joined_raw_seen = Some(Sha256::digest(raw_reply).into());
        let reply: upload::Reply =
            serde_json::from_slice(raw_reply).map_err(|_| "Original broker reply invalid")?;
        let response = upload::Response {
            id: request_id,
            reply,
        };
        let normalized = response
            .encode_for(&self.entry.stamp.binding.profile)
            .map_err(|_| "Original normalized upload response invalid")?;
        let raw_hash: [u8; 32] = Sha256::digest(raw_reply).into();
        let normalized_hash: [u8; 32] = Sha256::digest(&normalized).into();
        active.joined_response = Some(response);
        self.joined_hashes = Some((raw_hash, normalized_hash));
        self.joined_body()
    }
    pub(in crate::service) fn joined_body(&self) -> Result<[u8; 80]> {
        let active = self
            .entry
            .active
            .as_ref()
            .ok_or("Original upload work absent")?;
        let (raw, normalized) = self.joined_hashes.ok_or("Original joined result absent")?;
        let mut body = [0u8; 80];
        body[..8].copy_from_slice(&active.request.id.to_be_bytes());
        body[8..16].copy_from_slice(&self.sequence.to_be_bytes());
        body[16..48].copy_from_slice(&raw);
        body[48..80].copy_from_slice(&normalized);
        Ok(body)
    }
    pub(in crate::service) fn prepare_output(
        &mut self,
        revision: u64,
        expected_body: [u8; 80],
    ) -> Result<Vec<u8>> {
        if self.entry.retired
            || revision <= self.entry.journal_revision
            || self.joined_body()? != expected_body
        {
            return Err("Original joined upload journal changed".into());
        }
        let active = self
            .entry
            .active
            .as_ref()
            .ok_or("Original upload work absent")?;
        if !active.dispatched || active.output {
            return Err("Original upload output replay denied".into());
        }
        let response = active
            .joined_response
            .as_ref()
            .ok_or("Original joined result absent")?;
        let payload = response
            .encode_for(&self.entry.stamp.binding.profile)
            .map_err(|_| "Original normalized output changed")?;
        let expected = active.expected.clone();
        let reply = response.reply.clone();
        apply_reply(&mut self.entry, &expected, &reply)?;
        self.entry.journal_revision = revision;
        self.entry.active.as_mut().unwrap().output = true;
        Ok(payload)
    }
    pub(in crate::service) fn attach_pending(
        &mut self,
        pending: Arc<tokio::sync::Mutex<crate::net::retained_frame::RetainedPeerFrame>>,
    ) -> Result<()> {
        let active = self
            .entry
            .active
            .as_mut()
            .ok_or("Original upload work absent")?;
        if self.entry.retired || !active.output || active.pending.is_some() {
            return Err("Original upload output owner changed".into());
        }
        active.pending = Some(pending);
        Ok(())
    }
    pub(in crate::service) fn settle_output(
        &mut self,
        pending: &Arc<tokio::sync::Mutex<crate::net::retained_frame::RetainedPeerFrame>>,
    ) -> Result<()> {
        if self.entry.active.as_ref().is_none_or(|a| {
            !a.output || a.pending.as_ref().is_none_or(|p| !Arc::ptr_eq(p, pending))
        }) {
            return Err("Original queue settlement changed".into());
        }
        self.previous_output = self.joined_hashes.ok_or("Original output hash absent")?.1;
        self.entry.active = None;
        self.joined_hashes = None;
        self.joined_raw_seen = None;
        Ok(())
    }
    pub(in crate::service) fn retire(&mut self) {
        self.entry.retired = true;
        self.entry.lease_live = false;
    }
    pub(in crate::service) fn pending_output(
        &self,
    ) -> Option<Arc<tokio::sync::Mutex<crate::net::retained_frame::RetainedPeerFrame>>> {
        self.entry.active.as_ref().and_then(|a| a.pending.clone())
    }
    pub(in crate::service) fn journal_revision(&self) -> u64 {
        self.entry.journal_revision
    }
}
