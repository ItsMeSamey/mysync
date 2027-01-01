//! Opaque original Android native host actor used by the in-process mobile
//! bridge. No generic SDK/Ipc/JNI method, caller-supplied paths or replacement
//! owner. Actual broker observations are facts supplied by the verified
//! Android bridge, not grants by themselves.
use super::android_upload_discovery_host::{
    AdmittedRequest, HostObservationWork, NativeHostEndpoint,
};
use super::android_upload_only::{
    self as native, CurrentRootObservation, Draft, MyFmReviewedRoot, RootExpectation,
};
use super::android_upload_platform_review::AndroidUploadPlatformReview;
use super::*;
use centeral_sdk::{android_upload_only as wire, live_folder_upload::UploadProfile};
use std::sync::{Arc, Mutex as SyncMutex};

type Result<T> = std::result::Result<T, String>;
fn denied() -> String {
    "Original Android upload host actor unavailable".into()
}
const MAX_ACTOR_WORK: usize = 32;
/// The actual signed broker observation is obtained by the trusted same-process
/// Android bridge after exact package/UID/install/provider identity checks.
/// These facts never construct a native review, selected peer or route.
pub struct AndroidUploadObservedGrant {
    pub draft: String,
    pub grant: String,
    pub approval: wire::ReviewRequest,
    pub root_identity: String,
    pub package: String,
    pub signer: String,
    pub uid: u32,
    pub install_epoch: String,
}
#[derive(Clone, Serialize)]
pub struct AndroidUploadObservationNotice {
    pub ticket: String,
    pub kind: &'static str,
    roots: Vec<RootExpectation>,
}
#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AndroidUploadObservationOutcome {
    Committed,
    Rejected,
    Unresolved,
}

#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct AndroidUploadOwnerJoinReceipt {
    pub owner_attempt_serial: u64,
    pub service_instance: String,
    pub android_generation: String,
    pub account_generation: u64,
    pub fgs_nonce: String,
    pub admission_stopped: bool,
    pub native_workers_joined: bool,
    pub all_acks_settled: bool,
    pub endpoint_detached: bool,
}
pub enum AndroidUploadNativeEvent {
    Observation(AndroidUploadObservationNotice),
    Session(super::android_upload_session_owner::AndroidUploadSessionEvent),
}
struct ObservationSlot {
    ticket: String,
    work: HostObservationWork,
}
struct ActorState {
    stopped: bool,
    join_entered: bool,
    detached: bool,
    drafts: BTreeMap<String, Draft>,
    observations: Option<ObservationSlot>,
    outcomes: BTreeMap<String, AndroidUploadObservationOutcome>,
    unpublished: Vec<native::UnpublishedRoot>,
    rejected_reviews: Vec<native::RejectedReview>,
}
pub struct AndroidUploadHostActor {
    review: Arc<AndroidUploadPlatformReview>,
    endpoint: Arc<NativeHostEndpoint>,
    state: SyncMutex<ActorState>,
}
impl AndroidUploadHostActor {
    /// Construct only from actual original platform review. Service retains
    /// endpoint (not this actor/review/service Arc), avoiding an ownership cycle.
    pub async fn bind(review: Arc<AndroidUploadPlatformReview>) -> Result<Self> {
        review.require_live().await?;
        let owner = review.original_owner();
        let service = review.original_service();
        let endpoint = Arc::new(NativeHostEndpoint::for_original(owner));
        {
            let state = service.state.lock().await;
            if !review.state_current(&state) {
                return Err(denied());
            }
            let mut host = service.android_upload_host.lock().map_err(|_| denied())?;
            if host.is_some() {
                return Err(denied());
            }
            *host = Some(endpoint.clone());
        }
        Ok(Self {
            review,
            endpoint,
            state: SyncMutex::new(ActorState {
                stopped: false,
                join_entered: false,
                detached: false,
                drafts: BTreeMap::new(),
                observations: None,
                outcomes: BTreeMap::new(),
                unpublished: Vec::new(),
                rejected_reviews: Vec::new(),
            }),
        })
    }
    fn observed(
        &self,
        expected: &RootExpectation,
        actual: AndroidUploadObservedGrant,
    ) -> Result<CurrentRootObservation> {
        let owner = self.review.original_owner();
        if actual.draft != expected.draft
            || actual.grant != expected.grant
            || actual.approval != expected.approval
            || actual.root_identity != expected.root_identity
            || actual.uid != owner.myfm_uid
            || actual.install_epoch != owner.myfm_install_epoch
            || actual.package != "app.itsmesamey.myfm"
            || actual.signer != "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
        {
            return Err(denied());
        }
        Ok(CurrentRootObservation {
            owner,
            package: actual.package,
            signer: actual.signer,
            grant: actual.grant,
            root_identity: actual.root_identity,
        })
    }
    /// Original selected one-use target review; private durable draft retained
    /// before this result can leave the native actor. No repeat creation.
    pub async fn prepare_review(
        &self,
        draft: &str,
        target_token: &str,
        profile: UploadProfile,
    ) -> Result<wire::ReviewRequest> {
        self.review.require_live().await?;
        {
            let inner = self.state.lock().map_err(|_| denied())?;
            if inner.stopped
                || inner.drafts.contains_key(draft)
                || inner.drafts.len() >= centeral_sdk::live_folder::MAX_EXPORTS
            {
                return Err(denied());
            }
        }
        let receipt = self
            .review
            .prepare_receipt(draft, target_token, profile)
            .await?;
        let service = self.review.original_service();
        let native = {
            let state = service.state.lock().await;
            Draft::from_native_receipt(service, &state, receipt)?
        };
        let owner = self.review.original_owner();
        let state = service.state.lock().await;
        let scope = native.review_request(service, &state, &owner)?;
        let mut inner = self.state.lock().map_err(|_| denied())?;
        if inner.stopped || inner.drafts.contains_key(draft) {
            return Err(denied());
        }
        inner.drafts.insert(draft.into(), native);
        Ok(scope)
    }
    /// Status-only original draft readback; never calls backend creation.
    pub async fn review_status(&self, draft: &str) -> Result<wire::ReviewRequest> {
        let service = self.review.original_service();
        let state = service.state.lock().await;
        let inner = self.state.lock().map_err(|_| denied())?;
        if inner.stopped {
            return Err(denied());
        }
        inner.drafts.get(draft).ok_or_else(denied)?.review_request(
            service,
            &state,
            &self.review.original_owner(),
        )
    }
    /// Independent actual signed MyFM review result, then original durable
    /// native root publication. Returned JSON is exact native receipt only.
    pub async fn finalize_review(
        &self,
        actual: AndroidUploadObservedGrant,
    ) -> Result<serde_json::Value> {
        self.review.require_live().await?;
        let owner = self.review.original_owner();
        if actual.uid != owner.myfm_uid
            || actual.install_epoch != owner.myfm_install_epoch
            || actual.package != "app.itsmesamey.myfm"
            || actual.signer != "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
        {
            return Err(denied());
        }
        let service = self.review.original_service();
        let mut state = service.state.lock().await;
        let draft = {
            let mut actor = self.state.lock().map_err(|_| denied())?;
            if actor.stopped {
                return Err(denied());
            }
            actor.drafts.remove(&actual.draft).ok_or_else(denied)?
        };
        let original_approval = match draft.review_request(service, &state, &owner) {
            Ok(scope) => scope,
            Err(_) => {
                let rejected = native::RejectedReview {
                    draft,
                    review: MyFmReviewedRoot {
                        draft: actual.draft,
                        scope: actual.approval,
                        owner: owner.clone(),
                        package: actual.package,
                        signer: actual.signer,
                        grant: actual.grant,
                        root_identity: actual.root_identity,
                    },
                    reason: denied(),
                };
                self.state
                    .lock()
                    .map_err(|_| denied())?
                    .rejected_reviews
                    .push(rejected);
                return Err(denied());
            }
        };
        let expected = RootExpectation {
            draft: actual.draft.clone(),
            grant: actual.grant.clone(),
            approval: original_approval,
            root_identity: actual.root_identity.clone(),
        };
        if actual.approval != expected.approval {
            let rejected = native::RejectedReview {
                draft,
                review: MyFmReviewedRoot {
                    draft: actual.draft,
                    scope: actual.approval,
                    owner: owner.clone(),
                    package: actual.package,
                    signer: actual.signer,
                    grant: actual.grant,
                    root_identity: actual.root_identity,
                },
                reason: denied(),
            };
            self.state
                .lock()
                .map_err(|_| denied())?
                .rejected_reviews
                .push(rejected);
            return Err(denied());
        }
        let observed = self.observed(&expected, actual)?;
        let reviewed = match draft.finalize(
            service,
            &state,
            MyFmReviewedRoot {
                draft: expected.draft.clone(),
                scope: expected.approval,
                owner: owner.clone(),
                package: observed.package.clone(),
                signer: observed.signer.clone(),
                grant: observed.grant.clone(),
                root_identity: observed.root_identity.clone(),
            },
        ) {
            Ok(reviewed) => reviewed,
            Err(rejected) => {
                self.state
                    .lock()
                    .map_err(|_| denied())?
                    .rejected_reviews
                    .push(rejected);
                return Err(denied());
            }
        };
        let registry = self.endpoint.roots(&owner)?;
        match registry.publish(service, &mut state, reviewed, &observed) {
            Ok(receipt) => serde_json::to_value(receipt).map_err(|_| denied()),
            Err(original) => {
                let mut actor = self.state.lock().map_err(|_| denied())?;
                actor.unpublished.push(original);
                Err(denied())
            }
        }
    }
    /// Poll exact native owner work; repeated readback of the same original
    /// pending observation token is status-only, never duplicate network work.
    pub async fn poll_observation(&self) -> Result<Option<AndroidUploadObservationNotice>> {
        {
            let state = self.review.original_service().state.lock().await;
            if !self.review.state_current(&state) {
                return Err(denied());
            }
        }
        let owner = self.review.original_owner();
        let mut actor = self.state.lock().map_err(|_| denied())?;
        if actor.stopped || actor.outcomes.len() >= MAX_ACTOR_WORK {
            return Err(denied());
        }
        if actor.observations.is_none() {
            let Some(work) = self.endpoint.take_work(&owner)? else {
                return Ok(None);
            };
            let ticket = hex::encode(rand::random::<[u8; 32]>());
            actor.observations = Some(ObservationSlot { ticket, work });
        }
        let slot = actor.observations.as_ref().ok_or_else(denied)?;
        Ok(Some(AndroidUploadObservationNotice {
            ticket: slot.ticket.clone(),
            kind: match &slot.work {
                HostObservationWork::Discovery(_) => "discovery",
                HostObservationWork::Requested(_) => "requested",
            },
            roots: slot.work.expectations(),
        }))
    }
    /// Consumes the original observation exactly once. On uncertainty retain
    /// original status only, never repeat network publication or broker Open.
    pub async fn submit_observation(
        &self,
        ticket: &str,
        actual: Vec<AndroidUploadObservedGrant>,
    ) -> Result<AndroidUploadObservationOutcome> {
        let slot = {
            let mut actor = self.state.lock().map_err(|_| denied())?;
            if actor.stopped || actor.outcomes.contains_key(ticket) {
                return Err(denied());
            }
            if actor
                .observations
                .as_ref()
                .is_none_or(|slot| slot.ticket != ticket)
            {
                return Err(denied());
            }
            // Admission stops now; concurrent status sees unresolved until
            // actual original queue/marker result is known.
            actor
                .outcomes
                .insert(ticket.into(), AndroidUploadObservationOutcome::Unresolved);
            actor.observations.take().ok_or_else(denied)?
        };
        let expected = slot.work.expectations();
        let mut seen = std::collections::BTreeSet::new();
        let observed = actual
            .into_iter()
            .map(|item| {
                let original = expected
                    .iter()
                    .find(|root| root.draft == item.draft)
                    .ok_or_else(denied)?;
                if !seen.insert(item.draft.clone()) {
                    return Err(denied());
                }
                Ok((item.draft.clone(), self.observed(original, item)?))
            })
            .collect::<Result<Vec<_>>>();
        let service = self.review.original_service();
        let outcome = match (slot.work, observed) {
            (HostObservationWork::Discovery(query), Ok(observed)) => {
                let prepared = {
                    let state = service.state.lock().await;
                    query.prepare(service, &state, observed)
                };
                match prepared {
                    Ok(reply) => {
                        if reply.send(service).await.is_ok() {
                            AndroidUploadObservationOutcome::Committed
                        } else {
                            AndroidUploadObservationOutcome::Unresolved
                        }
                    }
                    Err(_) => AndroidUploadObservationOutcome::Rejected,
                }
            }
            (HostObservationWork::Requested(request), Ok(mut observed)) if observed.len() == 1 => {
                let (_, observation) = observed.remove(0);
                let admitted = {
                    let mut state = service.state.lock().await;
                    request.admit(service, &mut state, &observation)
                };
                match admitted {
                    Ok(original) => {
                        let owner = self.review.original_owner();
                        self.endpoint.retain_session(&owner, original)?;
                        let actor = self.state.lock().map_err(|_| denied())?;
                        if actor.stopped {
                            AndroidUploadObservationOutcome::Unresolved
                        } else {
                            // Native marker is durable, but no broker lease or
                            // remote Open has happened. Worker owns original ticket.
                            AndroidUploadObservationOutcome::Committed
                        }
                    }
                    Err(rejected) => {
                        let uncertain=matches!(rejected.error,super::android_upload_reservations::RootPublicationError::CommittedUnconfirmed);
                        rejected.original.reject(service).await;
                        if uncertain {
                            AndroidUploadObservationOutcome::Unresolved
                        } else {
                            AndroidUploadObservationOutcome::Rejected
                        }
                    }
                }
            }
            (HostObservationWork::Requested(request), _) => {
                request.reject(service).await;
                AndroidUploadObservationOutcome::Rejected
            }
            _ => AndroidUploadObservationOutcome::Rejected,
        };
        self.state
            .lock()
            .map_err(|_| denied())?
            .outcomes
            .insert(ticket.into(), outcome);
        Ok(outcome)
    }
    pub async fn reject_observation(
        &self,
        ticket: &str,
    ) -> Result<AndroidUploadObservationOutcome> {
        let work = {
            let mut actor = self.state.lock().map_err(|_| denied())?;
            if actor.outcomes.contains_key(ticket)
                || actor
                    .observations
                    .as_ref()
                    .is_none_or(|slot| slot.ticket != ticket)
            {
                return Err(denied());
            }
            actor
                .outcomes
                .insert(ticket.into(), AndroidUploadObservationOutcome::Unresolved);
            actor.observations.take().ok_or_else(denied)?.work
        };
        if let HostObservationWork::Requested(request) = work {
            request.reject(self.review.original_service()).await;
        }
        self.state
            .lock()
            .map_err(|_| denied())?
            .outcomes
            .insert(ticket.into(), AndroidUploadObservationOutcome::Rejected);
        Ok(AndroidUploadObservationOutcome::Rejected)
    }
    pub fn observation_status(
        &self,
        ticket: &str,
    ) -> Result<Option<AndroidUploadObservationOutcome>> {
        Ok(self
            .state
            .lock()
            .map_err(|_| denied())?
            .outcomes
            .get(ticket)
            .copied())
    }
    pub fn acknowledge_observation(
        &self,
        ticket: &str,
        outcome: AndroidUploadObservationOutcome,
    ) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| denied())?;
        if outcome == AndroidUploadObservationOutcome::Unresolved
            || state.outcomes.get(ticket) != Some(&outcome)
        {
            return Err(denied());
        }
        state.outcomes.remove(ticket);
        Ok(())
    }
    /// Exact original registration receipt readback; no new grant or Open.
    pub async fn registration_status(
        &self,
        actual: AndroidUploadObservedGrant,
    ) -> Result<serde_json::Value> {
        let owner = self.review.original_owner();
        let expected = RootExpectation {
            draft: actual.draft.clone(),
            grant: actual.grant.clone(),
            approval: actual.approval.clone(),
            root_identity: actual.root_identity.clone(),
        };
        let observation = self.observed(&expected, actual)?;
        let service = self.review.original_service();
        let state = service.state.lock().await;
        let receipt =
            self.endpoint
                .roots(&owner)?
                .status(service, &state, &expected.draft, &observation)?;
        if receipt.approval != expected.approval {
            return Err(denied());
        }
        serde_json::to_value(receipt).map_err(|_| denied())
    }
    /// Cleanup-only exact original root; signed broker may already be revoked,
    /// so no fresh grant is necessary to withdraw.
    pub async fn withdraw_review(
        &self,
        draft: &str,
        grant: &str,
        root_identity: &str,
        approval: &wire::ReviewRequest,
    ) -> Result<serde_json::Value> {
        let owner = self.review.original_owner();
        let service = self.review.original_service();
        let receipt = {
            let mut state = service.state.lock().await;
            let registry = self.endpoint.roots(&owner)?;
            let observation = CurrentRootObservation {
                owner: owner.clone(),
                package: "app.itsmesamey.myfm".into(),
                signer: "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe".into(),
                grant: grant.into(),
                root_identity: root_identity.into(),
            };
            let status = registry.status(service, &state, draft, &observation)?;
            if &status.approval != approval {
                return Err(denied());
            }
            registry
                .retire_original(service, &mut state, draft, &owner)
                .map_err(|_| denied())?
        };
        self.endpoint
            .retire_root_pending(service, &owner, draft)
            .await?;
        serde_json::to_value(receipt).map_err(|_| denied())
    }
    /// Close original admission and durable roots, retain actual original
    /// admitted tickets. Not a worker/peer join receipt.
    pub async fn stop_admission(&self) -> Result<()> {
        self.review.request_stop();
        self.review.close_admission();
        let work = {
            let mut actor = self.state.lock().map_err(|_| denied())?;
            actor.stopped = true;
            actor.observations.take().map(|slot| slot.work)
        };
        let service = self.review.original_service();
        let owner = self.review.original_owner();
        if let Some(HostObservationWork::Requested(request)) = work {
            request.reject(service).await;
        }
        {
            let mut state = service.state.lock().await;
            self.endpoint
                .roots(&owner)?
                .retire_all(service, &mut state)
                .map_err(|_| denied())?;
        }
        self.endpoint.stop_pending(service, &owner).await
    }
    /// Single original FGS worker, actual queue notifications. No busy loop
    /// and no external effect/fsync inside bounded poll.
    pub async fn next(&self, deadline_millis: u64) -> Result<Option<AndroidUploadNativeEvent>> {
        if !(1..=1000).contains(&deadline_millis) {
            return Err(denied());
        }
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(deadline_millis);
        let poll = async {
            loop {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                let wake = self.endpoint.notifier().notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                if let Some(event) = self.poll_observation().await? {
                    return Ok(Some(AndroidUploadNativeEvent::Observation(event)));
                }
                if let Some(event) = self.poll_session().await? {
                    return Ok(Some(AndroidUploadNativeEvent::Session(event)));
                }
                wake.await;
            }
        };
        match tokio::time::timeout_at(deadline, poll).await {
            Ok(result) => result,
            Err(_) => Ok(None),
        }
    }
    pub async fn poll_session(
        &self,
    ) -> Result<Option<super::android_upload_session_owner::AndroidUploadSessionEvent>> {
        {
            let state = self.review.original_service().state.lock().await;
            if !self.review.state_current(&state) {
                return Err(denied());
            }
        }
        self.endpoint.poll_session(&self.review.original_owner())
    }
    fn session(
        &self,
        attempt: &str,
    ) -> Result<Arc<super::android_upload_session_owner::NativeSessionOwner>> {
        self.endpoint
            .session_by_attempt(&self.review.original_owner(), attempt)
    }
    pub async fn admit_open(
        &self,
        attempt: &str,
        actual: AndroidUploadObservedGrant,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<()> {
        self.review.require_live().await?;
        let session = self.session(attempt)?;
        let observation = self.observed(&session.expectation(), actual)?;
        session
            .admit_open(
                self.review.original_service(),
                self.review.original_root(),
                &observation,
                revision,
                digest,
            )
            .await
    }
    pub fn observe_joined_open(
        &self,
        attempt: &str,
        lease: String,
        after: Option<AndroidUploadObservedGrant>,
    ) -> Result<String> {
        let session = self.session(attempt)?;
        let observation =
            after.and_then(|actual| self.observed(&session.expectation(), actual).ok());
        session.joined_open(lease, observation)
    }
    pub async fn publish_joined_open(
        &self,
        attempt: &str,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<bool> {
        let session = self.session(attempt)?;
        if session
            .publish_open(
                self.review.original_service(),
                self.review.original_root(),
                revision,
                digest,
            )
            .await
            .is_err()
        {
            session.retire();
            return Ok(false);
        }
        Ok(true)
    }
    pub async fn admit_work(
        &self,
        attempt: &str,
        request: u64,
        sequence: u64,
        actual: AndroidUploadObservedGrant,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<()> {
        self.review.require_live().await?;
        let session = self.session(attempt)?;
        let observation = self.observed(&session.expectation(), actual)?;
        session
            .admit_work(
                self.review.original_service(),
                self.review.original_root(),
                &observation,
                request,
                sequence,
                revision,
                digest,
            )
            .await
    }
    pub fn observe_joined_work(
        &self,
        attempt: &str,
        request: u64,
        sequence: u64,
        raw_reply: &[u8],
        after: Option<AndroidUploadObservedGrant>,
    ) -> Result<String> {
        let session = self.session(attempt)?;
        let observation =
            after.and_then(|actual| self.observed(&session.expectation(), actual).ok());
        session.joined_work(request, sequence, raw_reply, observation)
    }
    pub async fn publish_joined_work(
        &self,
        attempt: &str,
        request: u64,
        sequence: u64,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<Option<String>> {
        let session = self.session(attempt)?;
        match session
            .publish_work(
                self.review.original_service(),
                self.review.original_root(),
                request,
                sequence,
                revision,
                digest,
            )
            .await
        {
            Ok(digest) => Ok(Some(digest)),
            Err(_) => {
                session.retire();
                Ok(None)
            }
        }
    }
    pub fn retire_session(&self, attempt: &str) -> Result<()> {
        self.session(attempt)?.retire();
        Ok(())
    }
    pub async fn retire_setup(&self, attempt: &str) -> Result<bool> {
        let settled = self
            .session(attempt)?
            .retire_never_dispatched(self.review.original_service())
            .await?;
        if settled {
            self.advance_original_join().await?;
        }
        Ok(settled)
    }
    pub fn observe_retirement(&self, attempt: &str, raw: &[u8]) -> Result<String> {
        self.session(attempt)?.observe_retirement(raw)
    }
    pub async fn may_acknowledge_retirement(
        &self,
        attempt: &str,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<bool> {
        self.session(attempt)?
            .may_acknowledge_retirement(
                self.review.original_service(),
                self.review.original_root(),
                revision,
                digest,
            )
            .await
    }
    pub async fn confirm_retirement_ack(&self, attempt: &str, receipt_digest: &str) -> Result<()> {
        self.session(attempt)?
            .confirm_retirement_ack(self.review.original_service(), receipt_digest)
            .await?;
        self.advance_original_join().await
    }
    pub fn observe_open_not_admitted(
        &self,
        attempt: &str,
        grant: &str,
        echoed_binding: &[u8],
    ) -> Result<Vec<u8>> {
        Ok(self
            .session(attempt)?
            .observe_not_admitted(grant, attempt, echoed_binding)?
            .to_vec())
    }
    pub async fn may_acknowledge_open_not_admitted(
        &self,
        attempt: &str,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<bool> {
        self.session(attempt)?
            .may_acknowledge_not_admitted(
                self.review.original_service(),
                self.review.original_root(),
                revision,
                digest,
            )
            .await
    }
    pub async fn confirm_open_not_admitted_ack(
        &self,
        attempt: &str,
        receipt_digest: &str,
    ) -> Result<()> {
        self.session(attempt)?
            .confirm_not_admitted_ack(self.review.original_service(), receipt_digest)
            .await?;
        self.advance_original_join().await
    }
    /// One original join requested after native admission stop. If debt is
    /// unresolved, later exact original local ACK/settlement may advance this
    /// same retained join; the read-only status never retries external work.
    pub async fn join_original_owner(&self) -> Result<AndroidUploadOwnerJoinReceipt> {
        {
            let mut actor = self.state.lock().map_err(|_| denied())?;
            if !actor.stopped {
                return Err(denied());
            }
            if actor.join_entered {
                return Err(denied());
            }
            actor.join_entered = true;
        }
        self.advance_original_join().await?;
        self.original_join_status().await
    }
    pub async fn original_join_status(&self) -> Result<AndroidUploadOwnerJoinReceipt> {
        let owner = self.review.original_owner();
        let service = self.review.original_service();
        let state = service.state.lock().await;
        let actor = self.state.lock().map_err(|_| denied())?;
        let joined = self.endpoint.require_settled(&state).is_ok()
            && actor.observations.is_none()
            && actor
                .outcomes
                .values()
                .all(|outcome| *outcome != AndroidUploadObservationOutcome::Unresolved)
            && actor.drafts.is_empty()
            && actor.unpublished.is_empty()
            && actor.rejected_reviews.is_empty();
        Ok(AndroidUploadOwnerJoinReceipt {
            owner_attempt_serial: self.review.original_attempt_serial(),
            service_instance: owner.native_instance.clone(),
            android_generation: owner.android_generation.clone(),
            account_generation: owner.account_generation,
            fgs_nonce: owner.fgs_nonce.clone(),
            admission_stopped: actor.stopped,
            native_workers_joined: joined,
            all_acks_settled: joined,
            endpoint_detached: actor.detached,
        })
    }
    async fn advance_original_join(&self) -> Result<()> {
        {
            let actor = self.state.lock().map_err(|_| denied())?;
            if !actor.join_entered || actor.detached {
                return Ok(());
            }
        }
        if !self.original_join_status().await?.all_acks_settled {
            return Ok(());
        }
        let service = self.review.original_service();
        let state = service.state.lock().await;
        let mut actor = self.state.lock().map_err(|_| denied())?;
        if actor.detached {
            return Ok(());
        }
        if !actor.stopped
            || self.endpoint.require_settled(&state).is_err()
            || actor.observations.is_some()
            || actor
                .outcomes
                .values()
                .any(|outcome| *outcome == AndroidUploadObservationOutcome::Unresolved)
            || !actor.drafts.is_empty()
            || !actor.unpublished.is_empty()
            || !actor.rejected_reviews.is_empty()
        {
            return Ok(());
        }
        let mut host = service.android_upload_host.lock().map_err(|_| denied())?;
        if host
            .as_ref()
            .is_none_or(|current| !Arc::ptr_eq(current, &self.endpoint))
        {
            return Err(denied());
        }
        host.take();
        actor.detached = true;
        Ok(())
    }
    /// Cleanup-only original draft, including uncertain prepare before any
    /// external grant. Private backend debt is retained, never speculative
    /// deletion or a new active root. A live root requires withdrawal.
    pub async fn retire_pending_review(&self, draft: &str) -> Result<()> {
        use super::android_upload_drafts::DraftPhase;
        use legacy_folder_reservations::{Publication, commit_reservation};
        let owner = self.review.original_owner();
        let service = self.review.original_service();
        let mut state = service.state.lock().await;
        if state.android_upload_reservations.draft_has_live_root(draft) {
            return Err(denied());
        }
        let record = state
            .android_upload_reservations
            .draft_mut(draft)
            .ok_or_else(denied)?;
        if record.account != owner.local_account
            || record.device != owner.local_device
            || record.service_instance != owner.native_instance
            || record.android_generation != owner.android_generation
            || record.account_generation != owner.account_generation
            || record.fgs_nonce != owner.fgs_nonce
            || record.install_epoch != owner.myfm_install_epoch
            || record.uid != owner.myfm_uid
        {
            return Err(denied());
        }
        record.phase = DraftPhase::ColdRetired;
        match commit_reservation(service, &state, sync_service_state_directory) {
            Publication::Durable => {
                self.state
                    .lock()
                    .map_err(|_| denied())?
                    .drafts
                    .remove(draft);
                Ok(())
            }
            _ => Err(denied()),
        }
    }
    pub async fn session_settlement_status(
        &self,
        attempt: &str,
    ) -> Result<Option<native::SessionSettlementReceipt>> {
        let state = self.review.original_service().state.lock().await;
        self.endpoint
            .session_settlement_status(&state, &self.review.original_owner(), attempt)
    }
    pub async fn acknowledge_session_settlement(
        &self,
        exact: &native::SessionSettlementReceipt,
    ) -> Result<()> {
        {
            let state = self.review.original_service().state.lock().await;
            self.endpoint.acknowledge_session_settlement(
                &state,
                &self.review.original_owner(),
                exact,
            )?;
        }
        self.advance_original_join().await
    }
    pub async fn withdrawal_status(
        &self,
        draft: &str,
        grant: &str,
        root_identity: &str,
        approval: &wire::ReviewRequest,
    ) -> Result<serde_json::Value> {
        let owner = self.review.original_owner();
        let service = self.review.original_service();
        let state = service.state.lock().await;
        let receipt = self.endpoint.roots(&owner)?.withdrawal_status(
            &state,
            draft,
            &owner,
            grant,
            root_identity,
            approval,
        )?;
        serde_json::to_value(receipt).map_err(|_| denied())
    }
}
