//! Private actual native upload-only review and root publication. No generic
//! service request, Android JNI entry or direct peer catalog registration yet.
//! Original ResourceCreated draft and trusted signed MyFM root review required.
use super::*;
use super::{
    android_upload_drafts::NativeDraftReceipt,
    android_upload_platform_review::ActualPlatformOwner,
    android_upload_reservations::{
        self, RootInstallInput, RootInstallReceipt, RootPublicationError,
    },
};
use centeral_sdk::{android_upload_only as wire, live_folder_upload as upload};
const MYFM_PACKAGE: &str = "app.itsmesamey.myfm";
const MYFM_SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
fn hex(value: &str, n: usize) -> bool {
    value.len() == n
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
type Result<T> = std::result::Result<T, String>;
/// Exact native ResourceCreated durable receipt, held by original FGS review
/// owner. This API does not accept a caller-supplied resource key or target DTO.
pub(super) struct Draft {
    receipt: NativeDraftReceipt,
    scope: wire::ReviewRequest,
}
impl Draft {
    pub(super) fn from_native_receipt(
        service: &CenteralService,
        state: &ServiceState,
        receipt: NativeDraftReceipt,
    ) -> Result<Self> {
        if !receipt.current(service, state) {
            return Err("Original durable upload draft unavailable".into());
        }
        let record = &receipt.record;
        let scope = wire::ReviewRequest {
            account: record.account.clone(),
            device: record.device.clone(),
            peer_account: record.account.clone(),
            peer_device: record.peer_device.clone(),
            app: record.resource.app_id.clone(),
            resource: record.resource.resource_id.clone(),
            public_key: record
                .public_key
                .clone()
                .ok_or("Original upload metadata key absent")?,
            export: record.export.clone(),
            revision: record.revision,
            profile: record.profile,
        };
        scope
            .validate()
            .map_err(|_| "Original Android upload-only scope invalid")?;
        if record.resource.resource_id != format!("account-only-v1:android-upload:{}", record.draft)
        {
            return Err("Original upload draft resource changed".into());
        }
        Ok(Self { receipt, scope })
    }
    pub(super) fn draft_id(&self) -> &str {
        &self.receipt.record.draft
    }
    /// Only metadata forwarded to separate local MyFM reviewed root UI; no local
    /// grant, root path/identity, persistent read export or file access.
    pub(super) fn review_request(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        owner: &std::sync::Arc<ActualPlatformOwner>,
    ) -> Result<wire::ReviewRequest> {
        if !std::sync::Arc::ptr_eq(owner, &self.receipt.target.owner)
            || !self.receipt.current(service, state)
        {
            return Err("Original upload draft review owner changed".into());
        }
        Ok(self.scope.clone())
    }
    pub(super) fn finalize(
        self,
        service: &CenteralService,
        state: &ServiceState,
        review: MyFmReviewedRoot,
    ) -> std::result::Result<ReviewedRoot, RejectedReview> {
        // Retain actual original review/grant on error for cleanup-only; never
        // recreate/reselect a second draft or assume failed response means no grant.
        if !self.receipt.current(service, state)
            || !std::sync::Arc::ptr_eq(&review.owner, &self.receipt.target.owner)
            || review.draft != self.receipt.record.draft
            || review.scope != self.scope
            || review.package != MYFM_PACKAGE
            || review.signer != MYFM_SIGNER
            || !hex(&review.root_identity, 64)
            || !hex(&review.grant, 64)
            || review.root_identity == review.grant
            || review.grant == review.draft
            || review.root_identity == review.draft
        {
            return Err(RejectedReview {
                draft: self,
                review,
                reason: "Original selected MyFM root review changed".into(),
            });
        }
        Ok(ReviewedRoot {
            draft: self,
            review,
        })
    }
}
/// Actual private signed MyFM observation from retained FGS bridge. No
/// serde/JNI caller DTO constructor; original grant is accepted only from
/// trusted broker review/descriptor capability observation and exact draft.
pub(super) struct MyFmReviewedRoot {
    pub(super) draft: String,
    pub(super) scope: wire::ReviewRequest,
    pub(super) owner: std::sync::Arc<ActualPlatformOwner>,
    pub(super) package: String,
    pub(super) signer: String,
    pub(super) grant: String,
    pub(super) root_identity: String,
}
pub(super) struct RejectedReview {
    pub(super) draft: Draft,
    pub(super) review: MyFmReviewedRoot,
    pub(super) reason: String,
}
/// Fresh actual original broker observation; the owner must independently
/// validate `grant` and root identity through exact signed MyFM, not status
/// hints or arbitrary caller JSON. Root receives no path/URI/raw FD.
pub(super) struct CurrentRootObservation {
    pub(super) owner: std::sync::Arc<ActualPlatformOwner>,
    pub(super) package: String,
    pub(super) signer: String,
    pub(super) grant: String,
    pub(super) root_identity: String,
}
impl CurrentRootObservation {
    fn matches(&self, review: &ReviewedRoot) -> bool {
        std::sync::Arc::ptr_eq(&self.owner, &review.draft.receipt.target.owner)
            && self.package == MYFM_PACKAGE
            && self.signer == MYFM_SIGNER
            && self.grant == review.review.grant
            && self.root_identity == review.review.root_identity
    }
}
pub(super) struct ReviewedRoot {
    draft: Draft,
    review: MyFmReviewedRoot,
}
pub(super) struct UnpublishedRoot {
    pub(super) original: ReviewedRoot,
    pub(super) error: RootPublicationError,
}
/// Actual original durable root publication and retained review ownership.
/// No root is reactivated from persisted debt alone, and this type is never
/// serialized into request/offer metadata or returned as a generic grant.
pub(super) struct ActiveRoot {
    review: ReviewedRoot,
    fence: RootInstallReceipt,
    stopped: std::sync::atomic::AtomicBool,
    admission: std::sync::Mutex<()>,
}
impl ReviewedRoot {
    pub(super) fn original_owner(&self) -> &std::sync::Arc<ActualPlatformOwner> {
        &self.draft.receipt.target.owner
    }
    /// Native exact root insertion, guarded V4 persistence and actual directory
    /// barrier. Actual draft remains ResourceCreated; root live + retained active
    /// owner is publication authority, not an unverified separately stored bool.
    pub(super) fn publish(
        self,
        service: &CenteralService,
        state: &mut ServiceState,
        observed: &CurrentRootObservation,
        barrier: impl FnOnce(&std::path::Path) -> std::result::Result<(), String>,
    ) -> std::result::Result<ActiveRoot, UnpublishedRoot> {
        if !observed.matches(&self) || !self.draft.receipt.current(service, state) {
            return Err(UnpublishedRoot {
                original: self,
                error: RootPublicationError::Denied,
            });
        }
        let input = RootInstallInput {
            draft: self.draft.draft_id().into(),
            scope: self.draft.scope.clone(),
            grant: self.review.grant.clone(),
            root_identity: self.review.root_identity.clone(),
        };
        match android_upload_reservations::install_reviewed_root_with_barrier(
            service,
            state,
            &self.draft.receipt,
            input,
            barrier,
        ) {
            Ok(fence) => Ok(ActiveRoot {
                review: self,
                fence,
                stopped: std::sync::atomic::AtomicBool::new(false),
                admission: std::sync::Mutex::new(()),
            }),
            Err(error) => Err(UnpublishedRoot {
                original: self,
                error,
            }),
        }
    }
}
/// Actual consumed authenticated peer request; no raw caller ID accepted.
/// Each new original request gets one exact live transport generation; no
/// replacement route can inherit an old session, receipt or operation.
pub(super) struct ActualRequest {
    pub(super) record: SessionRecord,
    pub(super) peer: [u8; 32],
    pub(super) generation: u64,
    pub(super) policy_revision: u64,
}
impl ActiveRoot {
    fn active(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        observed: &CurrentRootObservation,
    ) -> Result<()> {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire)
            || !observed.matches(&self.review)
            || !self
                .review
                .draft
                .receipt
                .owner_resource_current(service, state)
            || !self.fence.current(state)
        {
            return Err("Original upload-only platform owner retired".into());
        }
        Ok(())
    }
    /// Native-only candidate selection for a pending observation. It grants
    /// neither an offer nor a session, and never substitutes for actual
    /// original MyFM root observation after the FGS worker obtains it.
    pub(super) fn native_candidate_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
    ) -> bool {
        !self.stopped.load(std::sync::atomic::Ordering::Acquire)
            && self
                .review
                .draft
                .receipt
                .owner_resource_current(service, state)
            && self.fence.current(state)
            && self.actual_peer(service, state, peer).is_ok()
    }
    pub(super) fn original_owner(&self) -> &std::sync::Arc<ActualPlatformOwner> {
        &self.review.draft.receipt.target.owner
    }
    pub(super) fn expectation(&self) -> RootExpectation {
        RootExpectation {
            draft: self.review.draft.draft_id().into(),
            grant: self.review.review.grant.clone(),
            approval: self.review.draft.scope.clone(),
            root_identity: self.review.review.root_identity.clone(),
        }
    }
    pub(super) fn original_draft(&self) -> &str {
        self.review.draft.draft_id()
    }
    pub(super) fn original_scope(&self) -> &wire::ReviewRequest {
        &self.review.draft.scope
    }
    pub(super) fn original_gate(&self) -> std::sync::Arc<std::sync::Mutex<()>> {
        self.review.draft.receipt.target.admission_gate()
    }
    fn actual_peer(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
    ) -> Result<u64> {
        let Some((observed, generation)) = service.peer_event_generation else {
            return Err("Actual upload offer/request transport absent".into());
        };
        if observed != peer
            || peer != self.review.draft.receipt.target.peer
            || service.own_device_route(state, peer).is_none_or(|r| {
                r.account != self.review.draft.scope.account || r.generation != generation
            })
        {
            return Err("Original selected upload peer changed".into());
        }
        Ok(generation)
    }
    /// Direct typed selected-peer query only, no existing read descriptor or
    /// ordinary account advertisement; opaque root identity is post-review
    /// receipt correlation, not the local grant or a filesystem path.
    pub(super) fn offer_for(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        observed: &CurrentRootObservation,
        peer: [u8; 32],
    ) -> Result<wire::Offer> {
        self.active(service, state, observed)?;
        self.actual_peer(service, state, peer)?;
        let offer = wire::Offer {
            version: wire::DISCOVERY_VERSION,
            protocol: upload::PROTOCOL.into(),
            scope: self.review.draft.scope.clone(),
            new_file_only: true,
            root_handle: centeral_sdk::live_folder::ROOT_HANDLE.into(),
            root_identity: self.review.review.root_identity.clone(),
        };
        offer
            .validate()
            .map_err(|_| "Original upload-only offer invalid")?;
        Ok(offer)
    }
    /// Before ordinary generic insertion. Exact record must become a durable
    /// pending original lease request before the product can publish Open.
    pub(super) fn requested(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        observed: &CurrentRootObservation,
        peer: [u8; 32],
        record: &SessionRecord,
    ) -> Result<ActualRequest> {
        self.active(service, state, observed)?;
        let generation = self.actual_peer(service, state, peer)?;
        let scope = &self.review.draft.scope;
        let mut metadata = BTreeMap::from([
            (
                "centeral.live_folder.export_id".into(),
                scope.export.clone(),
            ),
            (
                "centeral.live_folder.export_revision".into(),
                scope.revision.to_string(),
            ),
            (
                wire::OUTGOING_MARKER.into(),
                wire::OUTGOING_MARKER_VALUE.into(),
            ),
        ]);
        scope
            .profile
            .bind_metadata(&mut metadata)
            .map_err(|_| "Original upload-only profile invalid")?;
        if !centeral_sdk::live_folder::valid_id(&record.id)
            || record.created_at == 0
            || record.metadata != metadata
            || record.owner_app != wire::APP
            || record.protocol != upload::PROTOCOL
            || record.status != SessionStatus::Requested
            || record.transport != SessionTransport::ReliableStream
            || !matches!(&record.target,Target::Device{device_id} if device_id==&scope.device)
            || !service.incoming_target_is_current(state, peer, &scope.account, &record.target)
        {
            return Err("Original upload-only request changed".into());
        }
        Ok(ActualRequest {
            record: record.clone(),
            peer,
            generation,
            policy_revision: self.fence.policy_revision(),
        })
    }
    /// Exact original ingress becomes a durably reserved typed ticket before
    /// FGS can receive work. No generic SessionRequested event is emitted.
    pub(super) fn persist_requested(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        observed: &CurrentRootObservation,
        peer: [u8; 32],
        record: &SessionRecord,
    ) -> std::result::Result<android_upload_reservations::RequestedUploadTicket, RootPublicationError>
    {
        let _fgs = self
            .review
            .draft
            .receipt
            .target
            .admission_guard()
            .map_err(|_| RootPublicationError::Denied)?;
        let _admission = self
            .admission
            .lock()
            .map_err(|_| RootPublicationError::Denied)?;
        let actual = self
            .requested(service, state, observed, peer, record)
            .map_err(|_| RootPublicationError::Denied)?;
        self.fence.persist_requested(service, state, actual)
    }
    pub(super) fn native_session_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> bool {
        self.native_candidate_current(service, state, peer)
            && self.fence.open_current(service, state, ticket)
    }
    pub(super) fn retired_session_route_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> bool {
        self.fence
            .retired_session_route_current(service, state, ticket)
    }
    pub(super) fn settle_session_original(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        ticket: &android_upload_reservations::RequestedUploadTicket,
        lease: Option<&str>,
        recovery_required: bool,
        ack_digest: Option<&str>,
    ) -> std::result::Result<(), RootPublicationError> {
        self.fence.settle_session_original(
            service,
            state,
            ticket,
            lease,
            recovery_required,
            ack_digest,
        )
    }
    pub(super) fn retire_session_original(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        ticket: &android_upload_reservations::RequestedUploadTicket,
        lease: Option<&str>,
        ack_digest: Option<&str>,
    ) -> std::result::Result<(), RootPublicationError> {
        self.fence
            .retire_session_original(service, state, ticket, lease, ack_digest)
    }
    pub(super) fn session_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        observed: &CurrentRootObservation,
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> bool {
        self.active(service, state, observed).is_ok()
            && self.fence.open_current(service, state, ticket)
    }
    pub(super) fn typed_binding(
        &self,
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> std::result::Result<
        super::folder_read::upload::android_broker::BrokerBinding,
        RootPublicationError,
    > {
        self.fence.binding(ticket)
    }
    pub(super) fn owned_journal_expectation(
        &self,
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> std::result::Result<
        android_upload_reservations::OwnedJournalExpectation,
        RootPublicationError,
    > {
        self.fence.owned_journal_expectation(ticket)
    }
    pub(super) fn pending_open_seed(
        &self,
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> std::result::Result<android_upload_reservations::PendingOpenSeed, RootPublicationError>
    {
        self.fence.pending_open_seed(ticket)
    }
    pub(super) fn joined_lease_seed(
        &self,
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> std::result::Result<android_upload_reservations::JoinedLeaseSeed, RootPublicationError>
    {
        self.fence.joined_lease_seed(ticket)
    }
    pub(super) fn binding_bytes(
        &self,
        ticket: &android_upload_reservations::RequestedUploadTicket,
    ) -> std::result::Result<Vec<u8>, RootPublicationError> {
        self.fence.binding_bytes(ticket)
    }
    pub(super) fn verify_open_pending(
        &self,
        ticket: &android_upload_reservations::RequestedUploadTicket,
        journal: &super::folder_upload_android_root::OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> std::result::Result<android_upload_reservations::VerifiedPendingOpen, RootPublicationError>
    {
        self.fence
            .verify_open_pending(ticket, journal, revision, digest)
    }
    pub(super) fn admit_open(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        observed: &CurrentRootObservation,
        ticket: &mut android_upload_reservations::RequestedUploadTicket,
        proof: android_upload_reservations::VerifiedPendingOpen,
    ) -> std::result::Result<(), RootPublicationError> {
        let _fgs = self
            .review
            .draft
            .receipt
            .target
            .admission_guard()
            .map_err(|_| RootPublicationError::Denied)?;
        let _admission = self
            .admission
            .lock()
            .map_err(|_| RootPublicationError::Denied)?;
        self.active(service, state, observed)
            .map_err(|_| RootPublicationError::Denied)?;
        self.fence.admit_open(service, state, ticket, proof)
    }
    // The actual joined result is retained even after root/provider revoke;
    // only cleanup can proceed if fresh authority later fails.
    pub(super) fn note_joined_lease(
        &self,
        ticket: &mut android_upload_reservations::RequestedUploadTicket,
        result: android_upload_reservations::JoinedBrokerLease,
    ) -> std::result::Result<[u8; 32], RootPublicationError> {
        self.fence.note_joined_lease(ticket, result)
    }
    pub(super) fn verify_joined_lease(
        &self,
        ticket: &android_upload_reservations::RequestedUploadTicket,
        journal: &super::folder_upload_android_root::OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> std::result::Result<android_upload_reservations::DurableBrokerLease, RootPublicationError>
    {
        self.fence
            .verify_joined_lease(ticket, journal, revision, digest)
    }
    pub(super) fn persist_acquired_lease(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        observed: &CurrentRootObservation,
        ticket: &mut android_upload_reservations::RequestedUploadTicket,
        proof: android_upload_reservations::DurableBrokerLease,
    ) -> std::result::Result<(), RootPublicationError> {
        let _fgs = self
            .review
            .draft
            .receipt
            .target
            .admission_guard()
            .map_err(|_| RootPublicationError::Denied)?;
        let _admission = self
            .admission
            .lock()
            .map_err(|_| RootPublicationError::Denied)?;
        self.active(service, state, observed)
            .map_err(|_| RootPublicationError::Denied)?;
        self.fence
            .persist_acquired_lease(service, state, ticket, proof)
    }
    pub(super) async fn reserve_accept_original(
        &self,
        service: &CenteralService,
        ticket: &android_upload_reservations::RequestedUploadTicket,
        observed: &CurrentRootObservation,
    ) -> std::result::Result<
        std::sync::Arc<tokio::sync::Mutex<crate::net::retained_frame::RetainedPeerFrame>>,
        RootPublicationError,
    > {
        self.fence
            .reserve_accept_original(
                service,
                ticket,
                |state| {
                    let fgs = self
                        .review
                        .draft
                        .receipt
                        .target
                        .admission_guard()
                        .map_err(|_| RootPublicationError::Denied)?;
                    let admission = self
                        .admission
                        .lock()
                        .map_err(|_| RootPublicationError::Denied)?;
                    self.active(service, state, observed)
                        .map_err(|_| RootPublicationError::Denied)?;
                    Ok((fgs, admission))
                },
                |state| self.active(service, state, observed).is_ok(),
            )
            .await
    }
    pub(super) fn retire(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
    ) -> std::result::Result<(), RootPublicationError> {
        let _admission = match self.admission.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.fence.retire(service, state)
    }
}

/// Original FGS observation expectation, never peer wire data or an
/// authority constructor. The actual signed broker must independently
/// supply these facts before offer/session admission.
#[derive(Clone, Serialize, PartialEq, Eq)]
pub(super) struct RootExpectation {
    pub(super) draft: String,
    pub(super) grant: String,
    pub(super) approval: wire::ReviewRequest,
    pub(super) root_identity: String,
}
/// Exact original local/native settlement receipt; actual remote peer delivery
/// is not asserted. Durable recovery debt remains indicated separately.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionSettlementReceipt {
    pub attempt: String,
    pub session: String,
    pub grant: String,
    pub root_identity: String,
    pub lease: Option<String>,
    pub ack_digest: Option<String>,
    pub recovery_required: bool,
    pub native_workers_joined: bool,
}
/// Exact native finalize/status receipt. `published` means actual retained
/// native owner is active after durable root barrier, not remote IO complete.
/// This is a private platform bridge result, not generic resource metadata.
#[derive(Clone, Serialize, PartialEq, Eq)]
pub(super) struct RegistrationReceipt {
    pub(super) draft: String,
    pub(super) grant: String,
    pub(super) root_identity: String,
    pub(super) approval: wire::ReviewRequest,
    pub(super) published: bool,
}
/// Exact original native withdrawal receipt, independent of MyFM local
/// worker and staging settlement. Any retained session debt means the
/// currently incomplete dedicated session actor cannot prove native join.
#[derive(Clone, Serialize, PartialEq, Eq)]
pub(super) struct WithdrawalReceipt {
    pub(super) draft: String,
    pub(super) grant: String,
    pub(super) root_identity: String,
    pub(super) approval: wire::ReviewRequest,
    pub(super) offer_withdrawn: bool,
    pub(super) native_admission_stopped: bool,
    pub(super) native_sessions_joined: bool,
}
/// One retained native provider upload-only owner registry. No global singleton
/// or replacement FGS adoption. Existing typed root marker is durable before
/// insertion; failed/retired owners remain exact cleanup debt, not new review.
pub(super) struct ActiveRootRegistry {
    roots: std::sync::Mutex<BTreeMap<String, std::sync::Arc<ActiveRoot>>>,
}
impl ActiveRootRegistry {
    pub(super) fn new() -> Self {
        Self {
            roots: std::sync::Mutex::new(BTreeMap::new()),
        }
    }
    /// Service state lock held by original private FGS/native controller, then
    /// registry lock. No external Binder IO/await here. `ReviewedRoot` consumed;
    /// failure returns original context for exact cleanup, never recreate.
    pub(super) fn publish(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        reviewed: ReviewedRoot,
        observed: &CurrentRootObservation,
    ) -> std::result::Result<RegistrationReceipt, UnpublishedRoot> {
        self.publish_with_barrier(
            service,
            state,
            reviewed,
            observed,
            sync_service_state_directory,
        )
    }
    pub(super) fn publish_with_barrier(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        reviewed: ReviewedRoot,
        observed: &CurrentRootObservation,
        barrier: impl FnOnce(&std::path::Path) -> std::result::Result<(), String>,
    ) -> std::result::Result<RegistrationReceipt, UnpublishedRoot> {
        let mut roots = match self.roots.lock() {
            Ok(roots) => roots,
            Err(_) => {
                return Err(UnpublishedRoot {
                    original: reviewed,
                    error: RootPublicationError::Denied,
                });
            }
        };
        let draft = reviewed.draft.draft_id().to_owned();
        if roots.len() >= centeral_sdk::live_folder::MAX_EXPORTS || roots.contains_key(&draft) {
            return Err(UnpublishedRoot {
                original: reviewed,
                error: RootPublicationError::Denied,
            });
        }
        let gate = reviewed.draft.receipt.target.admission_gate();
        let _fgs = match gate.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return Err(UnpublishedRoot {
                    original: reviewed,
                    error: RootPublicationError::Denied,
                });
            }
        };
        let root = reviewed.publish(service, state, observed, barrier)?;
        // A stop requested during the durable barrier must never publish a
        // discoverable original owner or return a successful registration.
        if root.active(service, state, observed).is_err() {
            let error = root
                .retire(service, state)
                .err()
                .unwrap_or(RootPublicationError::Denied);
            return Err(UnpublishedRoot {
                original: root.review,
                error,
            });
        }
        let root = std::sync::Arc::new(root);
        let receipt = root.receipt(true);
        roots.insert(draft, root);
        Ok(receipt)
    }
    /// Candidate lookup is restricted to the actual authenticated selected
    /// peer and native original live owner. No external broker call under
    /// this registry/state lock. Caller must independently obtain current
    /// signed MyFM observations before any network publication.
    pub(super) fn peer_candidates(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
    ) -> Result<Vec<std::sync::Arc<ActiveRoot>>> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| "Original upload owner registry unavailable")?;
        Ok(roots
            .values()
            .filter(|root| root.native_candidate_current(service, state, peer))
            .cloned()
            .collect())
    }
    /// Exact original live/retired status only. Repeated finalize must use this
    /// observation, not invoke publish or replay external root/grant review.
    pub(super) fn status(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        draft: &str,
        observed: &CurrentRootObservation,
    ) -> Result<RegistrationReceipt> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| "Original upload owner registry unavailable")?;
        let root = roots
            .get(draft)
            .ok_or("Original upload owner unavailable")?;
        if !observed.matches(&root.review) {
            return Err("Original upload status owner changed".into());
        }
        Ok(root.receipt(root.active(service, state, observed).is_ok()))
    }
    /// Lookup only exact original retained root, never arbitrary app resource or
    /// device-provided path. Actual query/request authority still checked by root.
    pub(super) fn root_for_original(
        &self,
        draft: &str,
        observed: &CurrentRootObservation,
    ) -> Result<std::sync::Arc<ActiveRoot>> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| "Original upload owner registry unavailable")?;
        let root = roots
            .get(draft)
            .ok_or("Original upload owner unavailable")?;
        if !observed.matches(&root.review) {
            return Err("Original upload owner changed".into());
        }
        Ok(root.clone())
    }
    /// Cleanup-only original FGS owner; broker revoke/death may invalidate
    /// fresh grant observation, but cannot prevent exact original retirement.
    pub(super) fn retire_original(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        draft: &str,
        owner: &std::sync::Arc<ActualPlatformOwner>,
    ) -> std::result::Result<WithdrawalReceipt, RootPublicationError> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| RootPublicationError::Denied)?;
        let root = roots.get(draft).ok_or(RootPublicationError::Denied)?;
        if !std::sync::Arc::ptr_eq(owner, &root.review.draft.receipt.target.owner) {
            return Err(RootPublicationError::Denied);
        }
        root.retire(service, state)?;
        let receipt = root.receipt(false);
        Ok(WithdrawalReceipt {
            draft: receipt.draft,
            grant: receipt.grant,
            root_identity: receipt.root_identity,
            approval: receipt.approval,
            offer_withdrawn: true,
            native_admission_stopped: true,
            native_sessions_joined: root.fence.no_retained_sessions(state),
        })
    }
    pub(super) fn session_settlement_status(
        &self,
        state: &ServiceState,
        owner: &std::sync::Arc<ActualPlatformOwner>,
        attempt: &str,
    ) -> Result<Option<SessionSettlementReceipt>> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| "Original upload root registry unavailable")?;
        let mut matches = roots
            .values()
            .filter(|root| std::sync::Arc::ptr_eq(root.original_owner(), owner))
            .filter_map(|root| root.fence.settlement_for_attempt(state, attempt));
        let first = matches.next();
        if matches.next().is_some() {
            return Err("Original upload settlement ambiguous".into());
        }
        Ok(first)
    }
    pub(super) fn withdrawal_status(
        &self,
        state: &ServiceState,
        draft: &str,
        owner: &std::sync::Arc<ActualPlatformOwner>,
        grant: &str,
        root_identity: &str,
        approval: &wire::ReviewRequest,
    ) -> Result<WithdrawalReceipt> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| "Original upload owner registry unavailable")?;
        let root = roots.get(draft).ok_or("Original upload root absent")?;
        let receipt = root.receipt(false);
        if !std::sync::Arc::ptr_eq(owner, root.original_owner())
            || receipt.grant != grant
            || receipt.root_identity != root_identity
            || &receipt.approval != approval
        {
            return Err("Original withdrawal owner changed".into());
        }
        let stopped = root.stopped.load(std::sync::atomic::Ordering::Acquire)
            && root.fence.retirement_confirmed();
        Ok(WithdrawalReceipt {
            draft: receipt.draft,
            grant: receipt.grant,
            root_identity: receipt.root_identity,
            approval: receipt.approval,
            offer_withdrawn: stopped,
            native_admission_stopped: stopped,
            native_sessions_joined: stopped && root.fence.no_retained_sessions(state),
        })
    }
    pub(super) fn all_original_sessions_joined(&self, state: &ServiceState) -> bool {
        self.roots.lock().is_ok_and(|roots| {
            roots.values().all(|root| {
                root.stopped.load(std::sync::atomic::Ordering::Acquire)
                    && root.fence.retirement_confirmed()
                    && root.fence.no_retained_sessions(state)
            })
        })
    }
    /// Actual native device revoke/remove or provider/account lifecycle hook.
    /// Caller holds native state lock, then root registry/owner admission. No
    /// replacement service or transport can reacquire the original owner.
    pub(super) fn retire_device(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
        device: &str,
    ) -> std::result::Result<(), RootPublicationError> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| RootPublicationError::Denied)?;
        let mut failed = None;
        for root in roots
            .values()
            .filter(|root| root.review.draft.scope.peer_device == device)
        {
            if let Err(error) = root.retire(service, state) {
                failed = Some(error);
            }
        }
        failed.map_or(Ok(()), Err)
    }
    pub(super) fn retire_all(
        &self,
        service: &CenteralService,
        state: &mut ServiceState,
    ) -> std::result::Result<(), RootPublicationError> {
        let roots = self
            .roots
            .lock()
            .map_err(|_| RootPublicationError::Denied)?;
        let mut failed = None;
        for root in roots.values() {
            if let Err(error) = root.retire(service, state) {
                failed = Some(error);
            }
        }
        failed.map_or(Ok(()), Err)
    }
}
impl ActiveRoot {
    fn receipt(&self, published: bool) -> RegistrationReceipt {
        RegistrationReceipt {
            draft: self.review.draft.draft_id().into(),
            grant: self.review.review.grant.clone(),
            root_identity: self.review.review.root_identity.clone(),
            approval: self.review.draft.scope.clone(),
            published,
        }
    }
}

#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
#[path = "android_upload_only_tests.rs"]
mod paired_tests;
