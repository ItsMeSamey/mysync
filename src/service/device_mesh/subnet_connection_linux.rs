//! Retained explicit consumer connection and incoming router session decisions.
#[cfg(all(test, target_os = "linux", feature = "linux-vpn"))]
#[path = "subnet_connection_tests.rs"]
mod tests;
use super::super::{packets, session_worker as worker};
use super::{DeviceMeshController, Result, store};
use crate::service::{CenteralService, ServiceState};
use centeral_sdk::{
    protocol::{AppRecord, SessionOperationId, SessionRecord},
    subnet::Ipv4Prefix,
};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

pub use worker::{
    Outcome as DeviceSubnetConnectionCompletion, Phase as DeviceSubnetConnectionPhase,
    Snapshot as DeviceSubnetConnectionSnapshot,
};

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DeviceSubnetConnectionDescription {
    pub account: String,
    pub local_device: String,
    pub remote_device: String,
    pub provider_instance: String,
    pub prefix: Ipv4Prefix,
    pub grant_revision: u64,
    pub publication_revision: u64,
    pub expires_at_ms: u64,
    pub creates_packet_registration: bool,
    pub consumer: bool,
    /// Exact incoming request being reviewed; absent for outgoing connections.
    pub incoming_session: Option<String>,
    pub transit: super::super::DeviceSubnetTransit,
}
struct Input {
    authority: packets::ConnectionAuthority,
    registration: Option<AppRecord>,
    incoming: Option<SessionRecord>,
}
struct Admission {
    confirming: AtomicBool,
    stopped: AtomicBool,
    changed: tokio::sync::Notify,
    input: Mutex<Option<Input>>,
    original: OnceLock<DeviceSubnetConnectionHandle>,
    storage: Mutex<Option<AdmissionStorage>>,
    failure: Mutex<Option<String>>,
}
struct AdmissionStorage {
    owner: Arc<crate::service::device_mesh::owner::Owner>,
    // Published before saving the allocation; no SDK mutation can occur before
    // the original Worker is subsequently published in this same review.
    intended: Option<store::SubnetSessionIntent>,
    predecessor: Option<store::SubnetSessionJournal>,
}
pub enum DeviceSubnetConfirmationRecovery {
    NotEntered { confirmation_error: Option<String> },
    Original(DeviceSubnetConnectionHandle),
}
impl Admission {
    fn claim_confirmation(&self) -> Result<()> {
        if self.confirming.swap(true, Ordering::AcqRel) {
            return Err("Original subnet connection confirmation already attempted".into());
        }
        Ok(())
    }
    fn record_failure(&self, error: String) -> Result<()> {
        let mut failure = self
            .failure
            .lock()
            .map_err(|_| "Subnet confirmation outcome poisoned")?;
        let first = failure.get_or_insert(error).clone();
        if let Some(original) = self.original.get() {
            original.original.record_operation_error(first);
        }
        Ok(())
    }
    async fn stopped(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}
/// Clones share one consumed review and one persistent cancellation request.
/// An app task stamp is never a service SessionOperationId.
#[derive(Clone)]
pub struct DeviceSubnetConnectionReview {
    description: DeviceSubnetConnectionDescription,
    admission: Arc<Admission>,
}
impl DeviceSubnetConnectionReview {
    pub fn description(&self) -> &DeviceSubnetConnectionDescription {
        &self.description
    }
    pub fn request_stop(&self) {
        self.admission.stopped.store(true, Ordering::Release);
        self.admission.changed.notify_waiters();
        if let Some(original) = self.admission.original.get() {
            original.request_stop();
        }
    }
    /// Exact original operation, including when the app lost confirmation delivery.
    /// None means no operation has been published through this review yet.
    pub fn original_operation(&self) -> Option<DeviceSubnetConnectionHandle> {
        self.admission.original.get().cloned()
    }
}
#[derive(Clone)]
pub struct DeviceSubnetConnectionHandle {
    controller: DeviceMeshController,
    original: Arc<worker::Worker>,
}
impl DeviceSubnetConnectionHandle {
    pub fn operation(&self) -> SessionOperationId {
        self.original.operation()
    }
    pub fn snapshot(&self) -> Result<DeviceSubnetConnectionSnapshot> {
        self.original.snapshot()
    }
    pub fn request_stop(&self) {
        self.original.request_stop();
    }
    /// Claim only the original retained Consumer preparation. No OS resource is created.
    pub async fn claim_platform_consumer(&self) -> Result<packets::DeviceSubnetNativeLease> {
        self.original.claim_platform_native().await
    }
    /// The platform owner calls this after its actual writer joined and descriptor closed.
    /// This receipt does not replace join(), which closes the session and saved operation.
    pub async fn platform_writer_joined(&self) -> Result<()> {
        self.original.platform_writer_joined().await
    }
    /// Close admission and refuse an active unjoined platform writer before a
    /// control owner enters the dependent packet drain. This does not claim join.
    pub async fn prepare_platform_consumer_stop(&self) -> Result<()> {
        self.original.prepare_platform_stop().await
    }
    pub async fn join(&self) -> Result<DeviceSubnetConnectionCompletion> {
        self.request_stop();
        let service = self.controller.service(true)?;
        let final_outcome = self.original.join(service).await;
        // A native Closed receipt alone cannot remove the whole operation. Only
        // this original worker's session/journal/packet/native closure can do so.
        if final_outcome.whole_joined {
            let mut slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            slot.subnets
                .connections
                .retain(|_, owner| !Arc::ptr_eq(owner, &self.original));
        }
        Ok(final_outcome)
    }
}
fn expected_registration(state: &ServiceState) -> Result<Option<AppRecord>> {
    let expected = packets::registration();
    let current = state.apps.iter().find(|app| app.id == expected.id).cloned();
    if current.as_ref().is_some_and(|app| app != &expected) {
        return Err("Saved subnet packet registration differs; it was not replaced".into());
    }
    Ok(current)
}
fn session_context(
    authority: &packets::ConnectionAuthority,
) -> Result<store::SubnetSessionContext> {
    Ok(store::SubnetSessionContext {
        provider: authority.binding.provider.clone(),
        epoch: authority.binding.epoch,
        generation: authority
            .binding
            .generation
            .ok_or("Original peer generation absent")?,
        book_revision: authority
            .binding
            .book
            .as_ref()
            .ok_or("Original address book absent")?
            .revision(),
        checkpoint_revision: authority.checkpoint.revision(),
        registration: packets::registration(),
        terms: authority.terms.clone(),
        consumer: authority.consumer,
    })
}
fn incoming_review_available(
    service: &CenteralService,
    state: &ServiceState,
    slot: &crate::service::device_mesh::SlotState,
    remote: [u8; 32],
) -> Result<()> {
    if slot.subnets.connections.contains_key(&remote) {
        return Err("Original subnet connection remains owned; stop and join it first".into());
    }
    let owner = slot
        .owner
        .as_ref()
        .ok_or("Explicit subnet setup is required")?;
    if owner
        .subnet_sessions_locked(service, state, false)?
        .as_ref()
        .is_some_and(|journal| {
            journal
                .records()
                .any(|intent| intent.context.remote() == remote)
        })
    {
        return Err("Original saved subnet operation requires explicit recovery".into());
    }
    Ok(())
}
fn incoming_review_input(
    service: &CenteralService,
    state: &ServiceState,
    slot: &crate::service::device_mesh::SlotState,
    remote: [u8; 32],
    incoming: &SessionRecord,
) -> Result<(DeviceSubnetConnectionDescription, Input)> {
    let terms = worker::incoming_terms(incoming)?;
    // All identities, addresses and publication terms are reconstructed from
    // local authority. Peer metadata supplies comparison data, never a grant.
    let authority = packets::connection_authority(
        service,
        state,
        slot,
        remote,
        terms.prefix,
        terms.grant_revision,
        false,
    )?;
    let context = session_context(&authority)?;
    worker::check_incoming(state, &context, incoming)?;
    let registration = expected_registration(state)?;
    let description = DeviceSubnetConnectionDescription {
        account: hex::encode(authority.binding.account),
        local_device: hex::encode(authority.binding.local),
        remote_device: hex::encode(remote),
        provider_instance: authority.binding.provider.clone(),
        prefix: authority.terms.prefix,
        grant_revision: authority.terms.grant_revision,
        publication_revision: authority.terms.publication_revision,
        expires_at_ms: authority.terms.expires_at_ms,
        creates_packet_registration: registration.is_none(),
        consumer: false,
        incoming_session: Some(incoming.id.clone()),
        transit: super::super::DeviceSubnetTransit::Unsupported,
    };
    Ok((
        description,
        Input {
            authority,
            registration,
            incoming: Some(incoming.clone()),
        },
    ))
}

impl DeviceMeshController {
    /// A selected, authenticated exact grant is required before review. Address
    /// assignment, setup and selection are separate explicit actions.
    pub async fn review_subnet_connection(
        &self,
        device: &str,
        grant_revision: u64,
    ) -> Result<DeviceSubnetConnectionReview> {
        let service = self.service(false)?;
        let remote = crate::service::decode_public_key(device)?;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        if slot.subnets.connections.contains_key(&remote) {
            return Err("Original subnet connection remains owned; stop and join it first".into());
        }
        let owner = slot
            .owner
            .as_ref()
            .ok_or("Explicit subnet setup is required")?;
        if owner
            .subnet_sessions_locked(service, &state, false)?
            .as_ref()
            .is_some_and(|journal| {
                journal
                    .records()
                    .any(|intent| intent.context.remote() == remote)
            })
        {
            return Err("Original saved subnet operation requires explicit recovery".into());
        }
        let checkpoint = owner
            .subnet_checkpoint_locked(service, &state)?
            .ok_or("Explicit subnet setup is required")?;
        let prefix = checkpoint
            .policy()
            .grants()
            .find(|grant| grant.revision == grant_revision && !grant.revoked)
            .ok_or("Exact subnet grant absent or revoked")?
            .proposal
            .prefix();
        let authority = packets::connection_authority(
            service,
            &state,
            &slot,
            remote,
            prefix,
            grant_revision,
            true,
        )?;
        let registration = expected_registration(&state)?;
        let description = DeviceSubnetConnectionDescription {
            account: hex::encode(authority.binding.account),
            local_device: hex::encode(authority.binding.local),
            remote_device: hex::encode(remote),
            provider_instance: authority.binding.provider.clone(),
            prefix,
            grant_revision,
            publication_revision: authority.terms.publication_revision,
            expires_at_ms: authority.terms.expires_at_ms,
            creates_packet_registration: registration.is_none(),
            consumer: true,
            incoming_session: None,
            transit: super::super::DeviceSubnetTransit::Unsupported,
        };
        Ok(DeviceSubnetConnectionReview {
            description,
            admission: Arc::new(Admission {
                confirming: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                changed: tokio::sync::Notify::new(),
                original: OnceLock::new(),
                storage: Mutex::new(None),
                failure: Mutex::new(None),
                input: Mutex::new(Some(Input {
                    authority,
                    registration,
                    incoming: None,
                })),
            }),
        })
    }
    /// Current authenticated requests for this selected linked device only.
    /// Descriptions are display data; decisions require a fresh exact review.
    /// No registration, session decision, journal creation or native work occurs.
    pub async fn incoming_subnet_connection_requests(
        &self,
        device: &str,
    ) -> Result<Vec<DeviceSubnetConnectionDescription>> {
        if !cfg!(all(target_os = "linux", feature = "linux-vpn")) {
            return Err("Native subnet Router is unavailable on this platform".into());
        }
        let service = self.service(false)?;
        let remote = crate::service::decode_public_key(device)?;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        incoming_review_available(service, &state, &slot, remote)?;
        expected_registration(&state)?;
        let mut requests = Vec::new();
        for incoming in &state.sessions {
            if let Ok((description, _)) =
                incoming_review_input(service, &state, &slot, remote, incoming)
            {
                requests.push(description);
            }
        }
        requests.sort_by(|left, right| left.incoming_session.cmp(&right.incoming_session));
        Ok(requests)
    }
    /// Review one authenticated incoming request against this router's current
    /// publication. Reading the request neither accepts it nor starts native work.
    /// Confirmation authorizes this exact session and, after negotiation, requests
    /// ordinary consent for its scoped native Router. Forwarding remains unqualified.
    pub async fn review_incoming_subnet_connection(
        &self,
        device: &str,
        session_id: &str,
    ) -> Result<DeviceSubnetConnectionReview> {
        if !cfg!(all(target_os = "linux", feature = "linux-vpn")) {
            return Err("Native subnet Router is unavailable on this platform".into());
        }
        let service = self.service(false)?;
        let remote = crate::service::decode_public_key(device)?;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        incoming_review_available(service, &state, &slot, remote)?;
        let incoming = state
            .sessions
            .iter()
            .find(|row| row.id == session_id)
            .ok_or("Incoming subnet request is unavailable")?;
        let (description, input) = incoming_review_input(service, &state, &slot, remote, incoming)?;
        Ok(DeviceSubnetConnectionReview {
            description,
            admission: Arc::new(Admission {
                confirming: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                changed: tokio::sync::Notify::new(),
                original: OnceLock::new(),
                storage: Mutex::new(None),
                failure: Mutex::new(None),
                input: Mutex::new(Some(input)),
            }),
        })
    }
    /// Persist and publish the exact original owner before any cancellable session
    /// mutation. Lost app delivery is recoverable through this same shared review.
    pub async fn confirm_subnet_connection(
        &self,
        review: DeviceSubnetConnectionReview,
    ) -> Result<DeviceSubnetConnectionHandle> {
        if !cfg!(all(target_os = "linux", feature = "linux-vpn")) {
            self.confirm_platform_subnet_consumer(review).await
        } else {
            self.decide_subnet_connection(review, worker::Decision::Connect)
                .await
        }
    }
    /// Explicit platform Consumer adapter. Linux callers can exercise this path
    /// without requesting helper consent; it never grants Router authority.
    pub async fn confirm_platform_subnet_consumer(
        &self,
        review: DeviceSubnetConnectionReview,
    ) -> Result<DeviceSubnetConnectionHandle> {
        if !review.description.consumer || review.description.incoming_session.is_some() {
            return Err("Platform subnet adapters accept only outgoing Consumers".into());
        }
        self.decide_subnet_connection(review, worker::Decision::PlatformConsumer)
            .await
    }
    /// Decline this exact incoming request through a retained finite worker.
    /// Cancellation retains its operation in the shared review. Success confirms
    /// the local Rejected record and owned cleanup, not remote acknowledgement.
    pub async fn decline_subnet_connection(
        &self,
        review: DeviceSubnetConnectionReview,
    ) -> Result<DeviceSubnetConnectionCompletion> {
        if !cfg!(all(target_os = "linux", feature = "linux-vpn")) {
            return Err("Native subnet Router is unavailable on this platform".into());
        }
        if review.description.consumer || review.description.incoming_session.is_none() {
            return Err("Only an incoming subnet request can be declined".into());
        }
        let original = self
            .decide_subnet_connection(review, worker::Decision::Decline)
            .await?;
        original.original.finish_decline().await?;
        original.join().await
    }
    async fn decide_subnet_connection(
        &self,
        review: DeviceSubnetConnectionReview,
        decision: worker::Decision,
    ) -> Result<DeviceSubnetConnectionHandle> {
        // A duplicate call is not the original attempt's failure outcome.
        review.admission.claim_confirmation()?;
        let result = self
            .confirm_subnet_decision_inner(review.clone(), decision)
            .await;
        if let Err(error) = &result {
            review.admission.record_failure(error.clone())?;
        }
        result
    }
    #[cfg(test)]
    async fn confirm_subnet_connection_inner(
        &self,
        review: DeviceSubnetConnectionReview,
    ) -> Result<DeviceSubnetConnectionHandle> {
        self.confirm_subnet_decision_inner(review, worker::Decision::Connect)
            .await
    }
    async fn confirm_subnet_decision_inner(
        &self,
        review: DeviceSubnetConnectionReview,
        decision: worker::Decision,
    ) -> Result<DeviceSubnetConnectionHandle> {
        let service = self.service(false)?;
        let state = tokio::select! {
            biased;
            _ = review.admission.stopped() => return Err("Original subnet confirmation was stopped".into()),
            state = service.state.lock() => state,
        };
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        if !std::ptr::eq(self.service(false)?, service) {
            return Err("Original subnet Provider changed".into());
        }
        if review.admission.stopped.load(Ordering::Acquire) {
            return Err("Original subnet confirmation was stopped".into());
        }
        let input = review
            .admission
            .input
            .lock()
            .map_err(|_| "Subnet connection review poisoned")?
            .take()
            .ok_or("Original subnet connection review already consumed")?;
        packets::connection_current(service, &state, &slot, &input.authority)?;
        if expected_registration(&state)? != input.registration {
            return Err("Reviewed packet registration changed".into());
        }
        let context = session_context(&input.authority)?;
        if let Some(incoming) = &input.incoming {
            worker::check_incoming(&state, &context, incoming)?;
        } else if decision == worker::Decision::Decline {
            return Err("Only an incoming subnet request can be declined".into());
        }
        let remote = input.authority.binding.remote;
        if slot.subnets.connections.contains_key(&remote) {
            return Err("Original subnet connection is already retained".into());
        }
        let owner = slot.owner.clone().ok_or("Original subnet owner absent")?;
        *review
            .admission
            .storage
            .lock()
            .map_err(|_| "Subnet admission storage poisoned")? = Some(AdmissionStorage {
            owner: owner.clone(),
            intended: None,
            predecessor: None,
        });
        let previous = owner.initialize_subnet_sessions_locked(service, &state)?;
        let mut next = previous.clone();
        let intent = next.allocate(context)?;
        *review
            .admission
            .storage
            .lock()
            .map_err(|_| "Subnet admission storage poisoned")? = Some(AdmissionStorage {
            owner: owner.clone(),
            intended: Some(intent.clone()),
            predecessor: Some(previous.clone()),
        });
        owner.save_subnet_sessions_locked(service, &state, &previous, &next)?;
        let original = worker::Worker::new(
            self.clone(),
            owner,
            input.authority,
            intent,
            input.incoming,
            input.registration,
            decision,
        )?;
        slot.subnets.connections.insert(remote, original.clone());
        let handle = DeviceSubnetConnectionHandle {
            controller: self.clone(),
            original: original.clone(),
        };
        // Publish before rechecking Stop: either Stop sees the original, or this
        // recheck sees its persistent flag. No task-delivery cancellation gap.
        review
            .admission
            .original
            .set(handle.clone())
            .map_err(|_| "Original subnet operation publication differs")?;
        if review.admission.stopped.load(Ordering::Acquire) {
            original.request_stop();
        }
        original.start(service)?;
        Ok(handle)
    }
    /// Reconcile only this consumed review after lost/failed confirmation. This
    /// never stops another subnet owner and never opens a saved session.
    pub async fn recover_subnet_confirmation(
        &self,
        review: &DeviceSubnetConnectionReview,
    ) -> Result<DeviceSubnetConfirmationRecovery> {
        review.request_stop();
        let service = self.service(true)?;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        if let Some(original) = review.original_operation() {
            if !std::ptr::eq(original.controller.service(true)?, service) {
                return Err("Original confirmation Provider differs".into());
            }
            return Ok(DeviceSubnetConfirmationRecovery::Original(original));
        }
        let storage = review
            .admission
            .storage
            .lock()
            .map_err(|_| "Subnet admission storage poisoned")?;
        if let Some(storage) = storage.as_ref() {
            if !slot
                .owner
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &storage.owner))
            {
                return Err("Original confirmation Store owner differs".into());
            }
            let journal = storage
                .owner
                .subnet_sessions_locked(service, &state, true)?;
            if let Some(intended) = &storage.intended {
                let journal = journal.ok_or("Original allocated journal disappeared")?;
                if let Some(saved) = journal
                    .records()
                    .find(|saved| saved.operation == intended.operation)
                {
                    if saved != intended {
                        return Err(
                            "Original confirmation intent changed before publication".into()
                        );
                    }
                    let remote = intended.context.remote();
                    if slot.subnets.connections.contains_key(&remote) {
                        return Err("A different subnet owner is retained for this peer".into());
                    }
                    let original = worker::Worker::recover(
                        self.clone(),
                        storage.owner.clone(),
                        saved.clone(),
                    )?;
                    // The same lock covers reading the first failure and publishing
                    // its original handle; a concurrent failure cannot fall between.
                    let failure = review
                        .admission
                        .failure
                        .lock()
                        .map_err(|_| "Subnet confirmation outcome poisoned")?;
                    if let Some(error) = failure.clone() {
                        original.record_operation_error(error);
                    }
                    slot.subnets.connections.insert(remote, original.clone());
                    let handle = DeviceSubnetConnectionHandle {
                        controller: self.clone(),
                        original: original.clone(),
                    };
                    review
                        .admission
                        .original
                        .set(handle.clone())
                        .map_err(|_| "Original confirmation recovery already published")?;
                    drop(failure);
                    original.start(service)?;
                    return Ok(DeviceSubnetConfirmationRecovery::Original(handle));
                }
                // Absence only qualifies if the exact pre-allocation journal
                // survived; a missing/replaced/advanced record is not evidence.
                if storage.predecessor.as_ref() != Some(&journal) {
                    return Err(
                        "Original confirmation allocation outcome remains unresolved".into(),
                    );
                }
            }
        }
        let confirmation_error = review
            .admission
            .failure
            .lock()
            .map_err(|_| "Subnet confirmation outcome poisoned")?
            .clone();
        Ok(DeviceSubnetConfirmationRecovery::NotEntered { confirmation_error })
    }
    /// Enumerate retained owners, never synthesize a handle from a session ID or
    /// select a latest operation after an app task lost its response.
    pub fn subnet_connections(&self) -> Result<Vec<DeviceSubnetConnectionHandle>> {
        let service = self.service(true)?;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        Ok(slot
            .subnets
            .connections
            .values()
            .map(|original| DeviceSubnetConnectionHandle {
                controller: self.clone(),
                original: original.clone(),
            })
            .collect())
    }
    /// Explicit cleanup of saved original operations. This never opens or accepts
    /// a session and never starts native work from decoded state.
    pub async fn recover_subnet_connections(&self) -> Result<Vec<DeviceSubnetConnectionHandle>> {
        let service = self.service(true)?;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let mut handles = slot
            .subnets
            .connections
            .values()
            .map(|original| {
                original.request_stop();
                DeviceSubnetConnectionHandle {
                    controller: self.clone(),
                    original: original.clone(),
                }
            })
            .collect::<Vec<_>>();
        let Some(owner) = slot.owner.clone() else {
            return Ok(handles);
        };
        let Some(journal) = owner.subnet_sessions_locked(service, &state, true)? else {
            return Ok(handles);
        };
        for intent in journal.records() {
            let remote = intent.context.remote();
            let original = if let Some(existing) = slot.subnets.connections.get(&remote) {
                if existing.operation() != intent.operation {
                    return Err("Saved subnet operation differs from retained owner".into());
                }
                existing.clone()
            } else {
                let original =
                    worker::Worker::recover(self.clone(), owner.clone(), intent.clone())?;
                slot.subnets.connections.insert(remote, original.clone());
                original.start(service)?;
                original
            };
            original.request_stop();
            if !handles
                .iter()
                .any(|handle| Arc::ptr_eq(&handle.original, &original))
            {
                handles.push(DeviceSubnetConnectionHandle {
                    controller: self.clone(),
                    original,
                });
            }
        }
        Ok(handles)
    }
    pub(in crate::service::device_mesh) async fn recover_and_join_subnet_connections(
        &self,
    ) -> Result<()> {
        let handles = self.recover_subnet_connections().await?;
        let mut errors = Vec::new();
        for handle in handles {
            match handle.join().await {
                Ok(outcome) if outcome.whole_joined => {}
                Ok(outcome) => errors.push(
                    outcome
                        .cleanup_error
                        .unwrap_or_else(|| "Original subnet cleanup remains pending".into()),
                ),
                Err(error) => errors.push(error),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl crate::service::device_mesh::Slot {
    pub(in crate::service::device_mesh) async fn stop_subnet_connections(
        &self,
        service: &CenteralService,
    ) -> Result<()> {
        let owners = self
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?
            .subnets
            .connections
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for original in &owners {
            original.request_stop();
        }
        let mut errors = Vec::new();
        for original in owners {
            let outcome = original.join(service).await;
            if outcome.whole_joined {
                self.inner
                    .lock()
                    .map_err(|_| "Mesh slot poisoned")?
                    .subnets
                    .connections
                    .retain(|_, current| !Arc::ptr_eq(current, &original));
            } else {
                errors.push(
                    outcome
                        .cleanup_error
                        .unwrap_or_else(|| "Original subnet cleanup remains pending".into()),
                );
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
