//! Dedicated original Android upload session worker. It reuses the existing
//! verified request/receipt ledger and the actual native V4 route marker.
//! No filesystem implementation, generic output or raw FD. Journal IO and
//! network waits never hold ServiceState or the session mutex.
use super::android_upload_discovery_host::AdmittedRequest;
use super::android_upload_only::{ActiveRoot, CurrentRootObservation, RootExpectation};
use super::android_upload_reservations::{JoinedBrokerLease, RequestedUploadTicket};
use super::folder_read::upload::android_broker::{DedicatedWorkLedger, DedicatedWorkNotice};
use super::folder_upload_android_journal::ExpectedFrame;
use super::folder_upload_android_root::OriginalMobileJournalRoot;
use super::*;
use centeral_sdk::live_folder_upload as upload;
use std::sync::{Arc, Mutex as SyncMutex};

type Pending = Arc<tokio::sync::Mutex<crate::net::retained_frame::RetainedPeerFrame>>;
type Result<T> = std::result::Result<T, String>;
fn denied() -> String {
    "Original Android upload session owner unavailable".into()
}
#[derive(Clone, Serialize)]
pub struct AndroidUploadOpenNotice {
    pub attempt: String,
    pub grant: String,
    pub binding: Vec<u8>,
}
pub struct AndroidUploadWorkNotice {
    pub attempt: String,
    pub request_id: u64,
    pub sequence: u64,
    pub fingerprint: String,
    pub metadata: Vec<u8>,
    pub chunk: Option<Vec<u8>>,
}
pub enum AndroidUploadSessionEvent {
    Open(AndroidUploadOpenNotice),
    Work(AndroidUploadWorkNotice),
    Retire { attempt: String },
    RetireSetup { attempt: String },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetirementReceipt {
    grant: String,
    attempt: String,
    lease: String,
    binding: serde_json::Value,
    admission_stopped: bool,
    worker_joined: bool,
    staging_retired: bool,
    recovery_required: bool,
    recovery_durable: bool,
}
struct Retirement {
    raw: Vec<u8>,
    lease: String,
    clean: bool,
    recovery: bool,
    durable_revision: Option<u64>,
    ack_dispatched: bool,
    ack_observed: bool,
    acked: bool,
}
struct Inner {
    preparing: Option<RequestedUploadTicket>,
    active: Option<Arc<RequestedUploadTicket>>,
    ledger: Option<DedicatedWorkLedger>,
    open_offered: bool,
    work_offered: bool,
    retire_offered: bool,
    retiring: bool,
    observed_open_after: Option<CurrentRootObservation>,
    observed_work_after: Option<CurrentRootObservation>,
    open_pending: Option<Pending>,
    retirement_pending: Option<Pending>,
    terminal_attempted: bool,
    retirement: Option<Retirement>,
    not_admitted: Option<NotAdmitted>,
    local_no_effect_settled: bool,
}
struct NotAdmitted {
    body: [u8; 96],
    durable_revision: Option<u64>,
    ack_dispatched: bool,
    ack_observed: bool,
    acked: bool,
}

pub(super) struct NativeSessionOwner {
    root: Arc<ActiveRoot>,
    id: String,
    attempt: String,
    inner: SyncMutex<Inner>,
}
impl NativeSessionOwner {
    pub(super) fn new(original: AdmittedRequest) -> Arc<Self> {
        let id = original.ticket.session_id().into();
        let attempt = original.ticket.attempt().into();
        Arc::new(Self {
            root: original.root,
            id,
            attempt,
            inner: SyncMutex::new(Inner {
                preparing: Some(original.ticket),
                active: None,
                ledger: None,
                open_offered: false,
                work_offered: false,
                retire_offered: false,
                retiring: false,
                observed_open_after: None,
                observed_work_after: None,
                open_pending: None,
                retirement_pending: None,
                terminal_attempted: false,
                retirement: None,
                not_admitted: None,
                local_no_effect_settled: false,
            }),
        })
    }
    pub(super) fn id(&self) -> &str {
        &self.id
    }
    pub(super) fn attempt(&self) -> &str {
        &self.attempt
    }
    pub(super) fn expectation(&self) -> RootExpectation {
        self.root.expectation()
    }
    pub(super) fn owner(&self) -> &Arc<super::android_upload_platform_review::ActualPlatformOwner> {
        self.root.original_owner()
    }
    fn ticket(inner: &Inner) -> Result<&RequestedUploadTicket> {
        inner
            .active
            .as_deref()
            .or(inner.preparing.as_ref())
            .ok_or_else(denied)
    }
    pub(super) fn poll(&self) -> Result<Option<AndroidUploadSessionEvent>> {
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        if inner.retiring {
            if inner.local_no_effect_settled
                || inner.retirement.as_ref().is_some_and(|r| r.acked)
                || inner.not_admitted.as_ref().is_some_and(|r| r.acked)
            {
                return Ok(None);
            }
            if inner.retire_offered {
                return Ok(None);
            }
            inner.retire_offered = true;
            return Ok(Some(if Self::ticket(&inner)?.open_dispatched() {
                AndroidUploadSessionEvent::Retire {
                    attempt: self.attempt.clone(),
                }
            } else {
                AndroidUploadSessionEvent::RetireSetup {
                    attempt: self.attempt.clone(),
                }
            }));
        }
        if !inner.open_offered {
            let ticket = Self::ticket(&inner)?;
            let binding = self.root.binding_bytes(ticket).map_err(|_| denied())?;
            inner.open_offered = true;
            return Ok(Some(AndroidUploadSessionEvent::Open(
                AndroidUploadOpenNotice {
                    attempt: self.attempt.clone(),
                    grant: self.root.expectation().grant,
                    binding,
                },
            )));
        }
        if inner.work_offered {
            return Ok(None);
        }
        let Some(ledger) = inner.ledger.as_ref() else {
            return Ok(None);
        };
        let Ok(DedicatedWorkNotice {
            request_id,
            sequence,
            metadata,
            raw,
            command_fingerprint,
            ..
        }) = ledger.notice()
        else {
            return Ok(None);
        };
        inner.work_offered = true;
        Ok(Some(AndroidUploadSessionEvent::Work(
            AndroidUploadWorkNotice {
                attempt: self.attempt.clone(),
                request_id,
                sequence,
                fingerprint: hex::encode(command_fingerprint),
                metadata,
                chunk: (!raw.is_empty()).then_some(raw),
            },
        )))
    }
    pub(super) fn receive(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        payload: &[u8],
    ) -> Result<()> {
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let ticket = Self::ticket(&inner)?;
        if inner.retiring
            || ticket.peer().ok() != Some(peer)
            || service.peer_event_generation != Some((peer, ticket.generation()))
            || !self
                .root
                .native_session_current(service, state, peer, ticket)
        {
            return Err(denied());
        }
        let ledger = inner.ledger.as_mut().ok_or_else(denied)?;
        if ledger.offer(payload)? {
            inner.work_offered = false;
        }
        Ok(())
    }
    pub(super) async fn admit_open(
        &self,
        service: &CenteralService,
        journal: &OriginalMobileJournalRoot,
        observed: &CurrentRootObservation,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<()> {
        let seed = {
            let inner = self.inner.lock().map_err(|_| denied())?;
            if inner.retiring || !inner.open_offered {
                return Err(denied());
            }
            self.root
                .pending_open_seed(inner.preparing.as_ref().ok_or_else(denied)?)
                .map_err(|_| denied())?
        };
        let proof = seed
            .verify(journal, revision, digest)
            .map_err(|_| denied())?;
        let state = service.state.lock().await;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        if inner.retiring {
            return Err(denied());
        }
        self.root
            .admit_open(
                service,
                &state,
                observed,
                inner.preparing.as_mut().ok_or_else(denied)?,
                proof,
            )
            .map_err(|_| denied())
    }
    /// Actual acquired original broker lease retained even if post-owner is
    /// stale; publication then fails closed and original cleanup remains.
    pub(super) fn joined_open(
        &self,
        lease: String,
        observed_after: Option<CurrentRootObservation>,
    ) -> Result<String> {
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let facts = self.root.expectation();
        let digest = self
            .root
            .note_joined_lease(
                inner.preparing.as_mut().ok_or_else(denied)?,
                JoinedBrokerLease {
                    session: self.id.clone(),
                    attempt: self.attempt.clone(),
                    lease,
                    grant: facts.grant,
                    root_identity: facts.root_identity,
                },
            )
            .map_err(|_| denied())?;
        inner.observed_open_after = observed_after;
        Ok(hex::encode(digest))
    }
    pub(super) async fn publish_open(
        &self,
        service: &CenteralService,
        journal: &OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<()> {
        let seed = {
            let inner = self.inner.lock().map_err(|_| denied())?;
            if inner.retiring || inner.observed_open_after.is_none() {
                return Err(denied());
            }
            self.root
                .joined_lease_seed(inner.preparing.as_ref().ok_or_else(denied)?)
                .map_err(|_| denied())?
        };
        let proof = seed
            .verify(journal, revision, digest)
            .map_err(|_| denied())?;
        let (ticket, observation) = {
            let mut state = service.state.lock().await;
            let mut inner = self.inner.lock().map_err(|_| denied())?;
            if inner.retiring {
                return Err(denied());
            }
            let observed = inner.observed_open_after.take().ok_or_else(denied)?;
            let ticket = inner.preparing.as_mut().ok_or_else(denied)?;
            self.root
                .persist_acquired_lease(service, &mut state, &observed, ticket, proof)
                .map_err(|_| denied())?;
            let ledger = DedicatedWorkLedger::from_original(
                self.root.typed_binding(ticket).map_err(|_| denied())?,
                ticket.peer()?,
                ticket.generation(),
                ticket.created_at(),
                self.attempt.clone(),
                ticket.lease().ok_or_else(denied)?.into(),
                ticket.journal_revision(),
            )?;
            let ticket = Arc::new(inner.preparing.take().ok_or_else(denied)?);
            inner.active = Some(ticket.clone());
            inner.ledger = Some(ledger);
            (ticket, observed)
        };
        // Ledger exists before actual Open queue commit, so immediate peer
        // data sees only the exact original owner after durable state Open.
        let pending = self
            .root
            .reserve_accept_original(service, &ticket, &observation)
            .await
            .map_err(|_| denied())?;
        {
            self.inner.lock().map_err(|_| denied())?.open_pending = Some(pending.clone());
        }
        let result = pending.lock().await.settle().await;
        if result.is_err() {
            self.retire();
        }
        result
    }
    pub(super) async fn admit_work(
        &self,
        service: &CenteralService,
        journal: &OriginalMobileJournalRoot,
        observed: &CurrentRootObservation,
        request: u64,
        sequence: u64,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<()> {
        let (seed, body) = {
            let inner = self.inner.lock().map_err(|_| denied())?;
            if inner.retiring || !inner.work_offered {
                return Err(denied());
            }
            let ledger = inner.ledger.as_ref().ok_or_else(denied)?;
            let body = ledger.pending_body()?;
            if body[..8] != request.to_be_bytes() || body[8..16] != sequence.to_be_bytes() {
                return Err(denied());
            }
            (
                self.root
                    .owned_journal_expectation(Self::ticket(&inner)?)
                    .map_err(|_| denied())?,
                body,
            )
        };
        let proof = seed
            .verify(journal, ExpectedFrame::WorkPending(&body), revision, digest)
            .map_err(|_| denied())?;
        let state = service.state.lock().await;
        let gate = self.root.original_gate();
        let _fgs = gate.lock().map_err(|_| denied())?;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        if inner.retiring
            || !self
                .root
                .session_current(service, &state, observed, Self::ticket(&inner)?)
        {
            return Err(denied());
        }
        inner
            .ledger
            .as_mut()
            .ok_or_else(denied)?
            .admit(proof.revision(), body)
    }
    pub(super) fn joined_work(
        &self,
        request: u64,
        sequence: u64,
        raw_reply: &[u8],
        after: Option<CurrentRootObservation>,
    ) -> Result<String> {
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let body = inner
            .ledger
            .as_mut()
            .ok_or_else(denied)?
            .joined(request, sequence, raw_reply)?;
        inner.observed_work_after = after;
        Ok(hex::encode(&body[48..80]))
    }
    pub(super) async fn publish_work(
        &self,
        service: &CenteralService,
        journal: &OriginalMobileJournalRoot,
        request: u64,
        sequence: u64,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<String> {
        let (seed, body) = {
            let inner = self.inner.lock().map_err(|_| denied())?;
            if inner.retiring || inner.observed_work_after.is_none() {
                return Err(denied());
            }
            let body = inner.ledger.as_ref().ok_or_else(denied)?.joined_body()?;
            if body[..8] != request.to_be_bytes() || body[8..16] != sequence.to_be_bytes() {
                return Err(denied());
            }
            (
                self.root
                    .owned_journal_expectation(Self::ticket(&inner)?)
                    .map_err(|_| denied())?,
                body,
            )
        };
        let proof = seed
            .verify(journal, ExpectedFrame::WorkJoined(&body), revision, digest)
            .map_err(|_| denied())?;
        let (ticket, payload, observed) = {
            let state = service.state.lock().await;
            let gate = self.root.original_gate();
            let _fgs = gate.lock().map_err(|_| denied())?;
            let mut inner = self.inner.lock().map_err(|_| denied())?;
            if inner.retiring {
                return Err(denied());
            }
            let ticket = inner.active.clone().ok_or_else(denied)?;
            let observed = inner.observed_work_after.take().ok_or_else(denied)?;
            if !self
                .root
                .session_current(service, &state, &observed, &ticket)
            {
                return Err(denied());
            }
            let payload = inner
                .ledger
                .as_mut()
                .ok_or_else(denied)?
                .prepare_output(proof.revision(), body)?;
            (ticket, payload, observed)
        };
        let frame = SessionPayloadFrameRef {
            frame: "session_payload",
            app_id: centeral_sdk::android_upload_only::APP,
            session_id: &self.id,
            payload: &payload,
            datagram: false,
        };
        let (bytes, _permit) = service
            .serialize_peer_value(&frame, "Original upload-only reply exceeds peer frame")
            .await?;
        let network = service.network.as_ref().ok_or_else(denied)?;
        let reservation = network
            .reserve_shared(ticket.peer()?, Some(ticket.generation()), bytes)
            .await
            .map_err(|_| denied())?;
        let pending = {
            let state = service.state.lock().await;
            let gate = self.root.original_gate();
            let _fgs = gate.lock().map_err(|_| denied())?;
            let mut inner = self.inner.lock().map_err(|_| denied())?;
            if inner.retiring
                || !self
                    .root
                    .session_current(service, &state, &observed, &ticket)
            {
                return Err(denied());
            }
            let pending = Arc::new(tokio::sync::Mutex::new(
                reservation.commit().map_err(|_| denied())?.retain(),
            ));
            inner
                .ledger
                .as_mut()
                .ok_or_else(denied)?
                .attach_pending(pending.clone())?;
            pending
        };
        if pending.lock().await.settle().await.is_err() {
            self.retire();
            return Err(denied());
        }
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        inner
            .ledger
            .as_mut()
            .ok_or_else(denied)?
            .settle_output(&pending)?;
        inner.work_offered = false;
        if inner.retiring {
            return Err(denied());
        }
        Ok(hex::encode(&body[48..80]))
    }
    pub(super) fn retire(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.retiring = true;
            if let Some(ledger) = &mut inner.ledger {
                ledger.retire();
            }
        }
    }
    /// Actual original local broker retirement response. The Android bridge
    /// obtains it from the same signed install and retained attempt/lease.
    /// Exact binding is native-derived; no raw path, inferred absence or
    /// caller-created proof. Unknown response stays retained debt.
    pub(super) fn observe_retirement(&self, raw: &[u8]) -> Result<String> {
        if raw.is_empty() || raw.len() > 8192 {
            return Err(denied());
        }
        let receipt: RetirementReceipt = serde_json::from_slice(raw).map_err(|_| denied())?;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        if !inner.retiring || inner.not_admitted.is_some() {
            return Err(denied());
        }
        let ticket = Self::ticket(&inner)?;
        let expectation = self.root.expectation();
        let binding: serde_json::Value =
            serde_json::from_slice(&self.root.binding_bytes(ticket).map_err(|_| denied())?)
                .map_err(|_| denied())?;
        if !ticket.open_dispatched()
            || receipt.attempt != self.attempt
            || receipt.grant != expectation.grant
            || receipt.binding != binding
            || ticket
                .lease()
                .or(ticket.joined_lease())
                .is_some_and(|lease| lease != receipt.lease)
            || receipt.lease.len() != 64
            || hex::decode(&receipt.lease)
                .ok()
                .is_none_or(|lease| lease.len() != 32)
            || receipt.lease == receipt.attempt
            || receipt.lease == receipt.grant
            || receipt.lease == expectation.root_identity
            || !receipt.admission_stopped
            || !receipt.worker_joined
            || (!receipt.staging_retired && !receipt.recovery_required)
            || (receipt.recovery_required && !receipt.recovery_durable)
        {
            return Err(denied());
        }
        let digest = hex::encode(Sha256::digest(raw));
        if let Some(original) = &inner.retirement {
            return if original.raw == raw {
                Ok(digest)
            } else {
                Err(denied())
            };
        }
        inner.retirement = Some(Retirement {
            raw: raw.to_vec(),
            lease: receipt.lease,
            clean: receipt.staging_retired && !receipt.recovery_required,
            recovery: receipt.recovery_required,
            durable_revision: None,
            ack_dispatched: false,
            ack_observed: false,
            acked: false,
        });
        Ok(digest)
    }
    async fn settle_native_queues(&self) -> Result<()> {
        let pending = {
            let inner = self.inner.lock().map_err(|_| denied())?;
            [
                inner.open_pending.clone(),
                inner
                    .ledger
                    .as_ref()
                    .and_then(|ledger| ledger.pending_output()),
                inner.retirement_pending.clone(),
            ]
        };
        for owner in pending.into_iter().flatten() {
            // A negative write result is still actual joined local queue
            // settlement; this never claims remote receipt.
            let _ = owner.lock().await.settle().await;
        }
        Ok(())
    }
    /// Close only the original transport, once, after durable native local
    /// terminal state. No requeue on replacement or uncertainty; an existing
    /// committed local queue owner remains retained through actual settlement.
    async fn send_terminal_once(&self, service: &CenteralService) -> Result<()> {
        let (attempted, peer, generation, existing) = {
            let mut inner = self.inner.lock().map_err(|_| denied())?;
            let ticket = Self::ticket(&inner)?;
            let peer = ticket.peer()?;
            let generation = ticket.generation();
            let attempted = inner.terminal_attempted;
            inner.terminal_attempted = true;
            (
                attempted,
                peer,
                generation,
                inner.retirement_pending.clone(),
            )
        };
        if let Some(existing) = existing {
            let _ = existing.lock().await.settle().await;
            return Ok(());
        }
        if attempted {
            return Ok(());
        }
        let frame = PeerFrame::SessionState {
            app_id: centeral_sdk::android_upload_only::APP.into(),
            session_id: self.id.clone(),
            status: SessionStatus::Closed,
        };
        let Ok((bytes, _permit)) = service
            .serialize_peer_value(&frame, "Original upload terminal frame")
            .await
        else {
            return Ok(());
        };
        let Some(network) = service.network.as_ref() else {
            return Ok(());
        };
        let Ok(reservation) = network.reserve_shared(peer, Some(generation), bytes).await else {
            return Ok(());
        };
        let pending = {
            let state = service.state.lock().await;
            let mut inner = self.inner.lock().map_err(|_| denied())?;
            if !self
                .root
                .retired_session_route_current(service, &state, Self::ticket(&inner)?)
            {
                return Ok(());
            }
            let Ok(pending) = reservation.commit() else {
                return Ok(());
            };
            let pending = Arc::new(tokio::sync::Mutex::new(pending.retain()));
            inner.retirement_pending = Some(pending.clone());
            pending
        };
        let _ = pending.lock().await.settle().await;
        Ok(())
    }
    /// Actual CUHJ1 original retirement receipt + joined local queue and
    /// durable native ColdRetired marker, *before* one-use external close_ack.
    pub(super) async fn may_acknowledge_retirement(
        &self,
        service: &CenteralService,
        journal: &OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<bool> {
        let (seed, raw, last) = {
            let inner = self.inner.lock().map_err(|_| denied())?;
            let receipt = inner.retirement.as_ref().ok_or_else(denied)?;
            let ticket = Self::ticket(&inner)?;
            if !inner.retiring || receipt.ack_dispatched {
                return Ok(false);
            }
            (
                self.root
                    .owned_journal_expectation(ticket)
                    .map_err(|_| denied())?,
                receipt.raw.clone(),
                inner
                    .ledger
                    .as_ref()
                    .map_or(ticket.journal_revision(), |ledger| {
                        ledger.journal_revision()
                    }),
            )
        };
        if revision <= last {
            return Err(denied());
        }
        let proof = seed
            .verify(
                journal,
                ExpectedFrame::RetirementObserved(&raw),
                revision,
                digest,
            )
            .map_err(|_| denied())?;
        self.settle_native_queues().await?;
        let mut state = service.state.lock().await;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let receipt = inner.retirement.as_ref().ok_or_else(denied)?;
        if !inner.retiring || receipt.raw != raw || receipt.ack_dispatched {
            return Ok(false);
        }
        let lease = receipt.lease.clone();
        self.root
            .retire_session_original(
                service,
                &mut state,
                Self::ticket(&inner)?,
                Some(&lease),
                Some(&hex::encode(Sha256::digest(&raw))),
            )
            .map_err(|_| denied())?;
        let receipt = inner.retirement.as_mut().unwrap();
        receipt.durable_revision = Some(proof.revision());
        drop(inner);
        drop(state);
        self.send_terminal_once(service).await?;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let receipt = inner.retirement.as_mut().ok_or_else(denied)?;
        if receipt.ack_dispatched || receipt.raw != raw {
            return Ok(false);
        }
        receipt.ack_dispatched = true;
        Ok(true)
    }
    /// Positive actual exact signed broker ACK only, status-only replay of
    /// local persistence allowed; no second external acknowledgement.
    pub(super) async fn confirm_retirement_ack(
        &self,
        service: &CenteralService,
        receipt_digest: &str,
    ) -> Result<()> {
        let mut state = service.state.lock().await;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let (lease, recovery) = {
            let receipt = inner.retirement.as_mut().ok_or_else(denied)?;
            if !receipt.ack_dispatched
                || receipt.durable_revision.is_none()
                || hex::encode(Sha256::digest(&receipt.raw)) != receipt_digest
            {
                return Err(denied());
            }
            if receipt.acked {
                return Ok(());
            }
            receipt.ack_observed = true;
            (receipt.lease.clone(), receipt.recovery)
        };
        self.root
            .settle_session_original(
                service,
                &mut state,
                Self::ticket(&inner)?,
                Some(&lease),
                recovery,
                Some(receipt_digest),
            )
            .map_err(|_| denied())?;
        inner.retirement.as_mut().unwrap().acked = true;
        Ok(())
    }
    /// Actual signed MyFM NotAdmitted original echo. Only an admitted Open
    /// with no known lease/work may use this path. Never infer from null lease.
    pub(super) fn observe_not_admitted(
        &self,
        grant: &str,
        attempt: &str,
        echoed_binding: &[u8],
    ) -> Result<[u8; 96]> {
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let ticket = Self::ticket(&inner)?;
        if !inner.retiring
            || inner.retirement.is_some()
            || inner.ledger.is_some()
            || !ticket.open_dispatched()
            || ticket.lease().is_some()
            || ticket.joined_lease().is_some()
            || attempt != self.attempt
            || grant != self.root.expectation().grant
            || echoed_binding != self.root.binding_bytes(ticket).map_err(|_| denied())?
        {
            return Err(denied());
        }
        let mut body = [0u8; 96];
        let grant_bytes = hex::decode(grant).map_err(|_| denied())?;
        let attempt_bytes = hex::decode(attempt).map_err(|_| denied())?;
        if grant_bytes.len() != 32 || attempt_bytes.len() != 32 {
            return Err(denied());
        }
        body[..32].copy_from_slice(&grant_bytes);
        body[32..64].copy_from_slice(&attempt_bytes);
        body[64..].copy_from_slice(&Sha256::digest(echoed_binding));
        if let Some(existing) = &inner.not_admitted {
            return if existing.body == body {
                Ok(body)
            } else {
                Err(denied())
            };
        }
        inner.not_admitted = Some(NotAdmitted {
            body,
            durable_revision: None,
            ack_dispatched: false,
            ack_observed: false,
            acked: false,
        });
        Ok(body)
    }
    pub(super) async fn may_acknowledge_not_admitted(
        &self,
        service: &CenteralService,
        journal: &OriginalMobileJournalRoot,
        revision: u64,
        digest: [u8; 32],
    ) -> Result<bool> {
        let (seed, body, last) = {
            let inner = self.inner.lock().map_err(|_| denied())?;
            let original = inner.not_admitted.as_ref().ok_or_else(denied)?;
            let ticket = Self::ticket(&inner)?;
            if !inner.retiring || original.ack_dispatched {
                return Ok(false);
            }
            (
                self.root
                    .owned_journal_expectation(ticket)
                    .map_err(|_| denied())?,
                original.body,
                ticket.journal_revision(),
            )
        };
        if revision <= last {
            return Err(denied());
        }
        let proof = seed
            .verify(
                journal,
                ExpectedFrame::OpenNotAdmitted(&body),
                revision,
                digest,
            )
            .map_err(|_| denied())?;
        let mut state = service.state.lock().await;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let original = inner.not_admitted.as_ref().ok_or_else(denied)?;
        if original.body != body || original.ack_dispatched {
            return Ok(false);
        }
        self.root
            .retire_session_original(
                service,
                &mut state,
                Self::ticket(&inner)?,
                None,
                Some(&hex::encode(Sha256::digest(body))),
            )
            .map_err(|_| denied())?;
        let original = inner.not_admitted.as_mut().unwrap();
        original.durable_revision = Some(proof.revision());
        drop(inner);
        drop(state);
        self.send_terminal_once(service).await?;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        let original = inner.not_admitted.as_mut().ok_or_else(denied)?;
        if original.ack_dispatched || original.body != body {
            return Ok(false);
        }
        original.ack_dispatched = true;
        Ok(true)
    }
    pub(super) async fn confirm_not_admitted_ack(
        &self,
        service: &CenteralService,
        body_digest: &str,
    ) -> Result<()> {
        let mut state = service.state.lock().await;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        {
            let original = inner.not_admitted.as_mut().ok_or_else(denied)?;
            if !original.ack_dispatched
                || original.durable_revision.is_none()
                || hex::encode(Sha256::digest(original.body)) != body_digest
            {
                return Err(denied());
            }
            if original.acked {
                return Ok(());
            }
            original.ack_observed = true;
        }
        self.root
            .settle_session_original(
                service,
                &mut state,
                Self::ticket(&inner)?,
                None,
                false,
                Some(body_digest),
            )
            .map_err(|_| denied())?;
        inner.not_admitted.as_mut().unwrap().acked = true;
        Ok(())
    }
    /// Local no-effect setup retirement only if native never admitted the
    /// original external Open. Never trust caller 'not attempted' assertion.
    pub(super) async fn retire_never_dispatched(&self, service: &CenteralService) -> Result<bool> {
        self.retire();
        let mut state = service.state.lock().await;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        if inner.local_no_effect_settled {
            return Ok(true);
        }
        let ticket = Self::ticket(&inner)?;
        if ticket.open_dispatched() || ticket.joined_lease().is_some() || ticket.lease().is_some() {
            return Ok(false);
        }
        self.root
            .retire_session_original(service, &mut state, ticket, None, None)
            .map_err(|_| denied())?;
        drop(inner);
        drop(state);
        self.send_terminal_once(service).await?;
        let mut state = service.state.lock().await;
        let mut inner = self.inner.lock().map_err(|_| denied())?;
        self.root
            .settle_session_original(
                service,
                &mut state,
                Self::ticket(&inner)?,
                None,
                false,
                None,
            )
            .map_err(|_| denied())?;
        inner.local_no_effect_settled = true;
        Ok(true)
    }
    pub(super) fn is_retiring(&self) -> bool {
        self.inner.lock().map_or(true, |inner| inner.retiring)
    }
    pub(super) fn fully_joined(&self) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            inner.retiring
                && (inner.local_no_effect_settled
                    || inner
                        .retirement
                        .as_ref()
                        .is_some_and(|receipt| receipt.acked)
                    || inner
                        .not_admitted
                        .as_ref()
                        .is_some_and(|receipt| receipt.acked))
        })
    }
    pub(super) fn original_peer_is(&self, peer: [u8; 32]) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            Self::ticket(&inner).is_ok_and(|ticket| ticket.peer().ok() == Some(peer))
        })
    }
    pub(super) fn matches_original_event(&self, service: &CenteralService, peer: [u8; 32]) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            Self::ticket(&inner).is_ok_and(|ticket| {
                ticket.peer().ok() == Some(peer)
                    && service.peer_event_generation == Some((peer, ticket.generation()))
            })
        })
    }
}
