//! Explicit desired subnet policy on the retained original Provider.
use super::super::DeviceMeshController;
use super::super::subnet_policy::{Proposal, Review};
use super::*;
use centeral_sdk::subnet::Ipv4Prefix;
use std::sync::Mutex;

type ReviewedSetup = (Binding, Option<AppRecord>);

#[path = "subnet_withdrawal.rs"]
mod withdrawal;
pub use withdrawal::{
    DeviceSubnetWithdrawalError, DeviceSubnetWithdrawalReview, DeviceSubnetWithdrawalSaved,
};

#[derive(Clone)]
pub struct DeviceSubnetSetupReview {
    reviewed: Arc<Mutex<Option<ReviewedSetup>>>,
}
#[derive(Clone)]
pub struct DeviceSubnetReview {
    reviewed: Arc<Mutex<Option<Reviewed>>>,
}
#[derive(Clone)]
pub struct DeviceSubnetPublicationReview {
    reviewed: Arc<Mutex<Option<(Binding, store::SubnetCheckpoint, Publication)>>>,
}
impl DeviceSubnetSetupReview {
    pub fn initializes_mesh_store(&self) -> Result<bool> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(review
            .as_ref()
            .ok_or("Subnet review already consumed")?
            .0
            .book
            .is_none())
    }
    pub fn device(&self) -> Result<String> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(hex::encode(
            review
                .as_ref()
                .ok_or("Subnet review already consumed")?
                .0
                .remote,
        ))
    }
    pub fn creates_registration(&self) -> Result<bool> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(review
            .as_ref()
            .ok_or("Subnet review already consumed")?
            .1
            .is_none())
    }
}
impl DeviceSubnetReview {
    pub fn device(&self) -> Result<String> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(hex::encode(
            review
                .as_ref()
                .ok_or("Subnet review already consumed")?
                .binding
                .remote,
        ))
    }
    pub fn prefix(&self) -> Result<Ipv4Prefix> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(review
            .as_ref()
            .ok_or("Subnet review already consumed")?
            .proposal
            .prefix())
    }
    pub fn advertisement_revision(&self) -> Result<u64> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(review
            .as_ref()
            .ok_or("Subnet review already consumed")?
            .proposal
            .advertisement_revision())
    }
    pub fn expires_at_ms(&self) -> Result<u64> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(review
            .as_ref()
            .ok_or("Subnet review already consumed")?
            .publication
            .expires_at_ms())
    }
}
impl DeviceSubnetPublicationReview {
    pub fn device(&self) -> Result<String> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(hex::encode(
            review
                .as_ref()
                .ok_or("Subnet review already consumed")?
                .0
                .remote,
        ))
    }
    pub fn publication(&self) -> Result<DeviceSubnetPublication> {
        let review = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(publication_value(
            &review.as_ref().ok_or("Subnet review already consumed")?.2,
        ))
    }
}
struct Reviewed {
    binding: Binding,
    checkpoint: store::SubnetCheckpoint,
    publication: Publication,
    live: Arc<AtomicBool>,
    proposal: Proposal,
    policy: Review,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSubnetGrant {
    pub revision: u64,
    pub router: String,
    pub prefix: Ipv4Prefix,
    pub expires_at_ms: u64,
    pub revoked: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceSubnetTransit {
    Unsupported,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSubnetPublication {
    pub revision: u64,
    pub prefixes: Vec<Ipv4Prefix>,
    pub expires_at_ms: u64,
    pub withdrawn: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSubnetAdvertisement {
    pub router: String,
    pub publication: DeviceSubnetPublication,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSubnetStatus {
    pub checkpoint_revision: u64,
    /// Saved local intent only; never implies receipt or forwarding.
    pub publication: Option<DeviceSubnetPublication>,
    /// Current authenticated metadata only. No saved grant or route follows
    /// from its presence; absent after restart until freshly observed.
    pub advertisements: Vec<DeviceSubnetAdvertisement>,
    pub grants: Vec<DeviceSubnetGrant>,
    pub selected: Vec<Ipv4Prefix>,
    pub transit: DeviceSubnetTransit,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSubnetSaved {
    pub checkpoint_revision: u64,
    pub grant_revision: Option<u64>,
    /// False means the desired change was saved but its original live
    /// observation disappeared. Neither value means forwarding is available.
    pub original_observation_live: bool,
    pub transit: DeviceSubnetTransit,
}
fn detail(error: impl std::fmt::Debug) -> String {
    format!("Subnet policy: {error:?}")
}
pub(super) fn current_generation(service: &CenteralService, binding: &Binding) -> bool {
    binding.generation.is_some_and(|generation| {
        service
            .network
            .as_ref()
            .is_some_and(|network| network.is_current_generation(&binding.remote, generation))
    }) && proved_account(service, binding.remote, binding.account)
}
fn proposal(binding: &Binding, publication: &Publication, prefix: Ipv4Prefix) -> Result<Proposal> {
    if !publication.prefixes().contains(&prefix) {
        return Err("Prefix is not in the current authenticated publication".into());
    }
    Proposal::new(
        binding.remote,
        binding.local,
        prefix,
        publication.revision(),
        publication.expires_at_ms(),
    )
    .map_err(detail)
}
pub(super) fn checkpoint(
    service: &CenteralService,
    state: &ServiceState,
    slot: &SlotState,
) -> Result<store::SubnetCheckpoint> {
    current_registration(state)?;
    slot.owner
        .as_ref()
        .ok_or("Subnet owner is not opted in")?
        .subnet_checkpoint_locked(service, state)?
        .ok_or_else(|| "Subnet policies are not opted in".to_owned())
}
fn consume<T>(review: &Mutex<Option<T>>) -> Result<T> {
    review
        .lock()
        .map_err(|_| "Subnet review poisoned")?
        .take()
        .ok_or_else(|| "Subnet review already consumed".into())
}
impl DeviceMeshController {
    /// Advertise desired prefixes, or withdraw with an empty list and expiry
    /// zero. This review proves no native interface or forwarding capability.
    pub async fn review_subnet_publication(
        &self,
        device: &str,
        prefixes: Vec<Ipv4Prefix>,
        expires_at_ms: u64,
    ) -> Result<DeviceSubnetPublicationReview> {
        let service = self.service(false)?;
        let peer = crate::service::decode_public_key(device)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let binding = binding_locked(service, &state, &slot, peer)?;
        let previous = checkpoint(service, &state, &slot)?;
        if !current_generation(service, &binding) {
            return Err("No current authenticated peer for publication review".into());
        }
        let revision = previous
            .publication()
            .map_or(Some(1), |old| old.revision().checked_add(1))
            .ok_or("Publication revision exhausted")?;
        let publication = if prefixes.is_empty() && expires_at_ms == 0 {
            Publication::withdraw(revision).map_err(detail)?
        } else {
            Publication::advertise(
                revision,
                expires_at_ms,
                prefixes,
                crate::service::unix_millis(),
            )
            .map_err(detail)?
        };
        Ok(DeviceSubnetPublicationReview {
            reviewed: Arc::new(Mutex::new(Some((binding, previous, publication)))),
        })
    }
    /// Saves desired publication only. Sending is a separate explicit action
    /// that can retry exactly these bytes without inventing a new revision.
    pub async fn save_subnet_publication(
        &self,
        review: DeviceSubnetPublicationReview,
    ) -> Result<DeviceSubnetSaved> {
        let (reviewed, previous, publication) = consume(&review.reviewed)?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let current = binding_locked(service, &state, &slot, reviewed.remote)?;
        if current != reviewed
            || checkpoint(service, &state, &slot)? != previous
            || !current_generation(service, &current)
        {
            return Err("Publication review is stale".into());
        }
        if !publication.withdrawn() {
            publication
                .eligible_at(crate::service::unix_millis())
                .map_err(detail)?;
        }
        let next = previous.with_publication(publication)?;
        slot.subnets.close_packet_admission();
        let owner = slot.owner.clone().ok_or("Subnet owner disappeared")?;
        if let Err(error) = owner.save_subnet_locked(service, &state, Some(&previous), &next) {
            slot.subnets.clear();
            return Err(error);
        }
        Ok(DeviceSubnetSaved {
            checkpoint_revision: next.revision(),
            grant_revision: None,
            original_observation_live: current_generation(service, &current),
            transit: DeviceSubnetTransit::Unsupported,
        })
    }
    /// Uses the existing Message envelope and exact original transport
    /// generation. Success is local send completion, not remote approval.
    pub async fn send_saved_subnet_publication(&self, device: &str, revision: u64) -> Result<()> {
        let service = self.service(false)?;
        let peer = crate::service::decode_public_key(device)?;
        let (frame, reviewed, saved_checkpoint, generation, live, watch) = {
            let _control = service.mesh.caller_control.lock().await;
            let state = service.state.lock().await;
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            let binding = binding_locked(service, &state, &slot, peer)?;
            let saved = checkpoint(service, &state, &slot)?;
            let publication = saved.publication().ok_or("No saved publication")?;
            if publication.revision() != revision || !current_generation(service, &binding) {
                return Err("Saved publication or peer changed".into());
            }
            if !publication.withdrawn() {
                publication
                    .eligible_at(crate::service::unix_millis())
                    .map_err(detail)?;
            }
            let generation = binding.generation.ok_or("No current peer generation")?;
            let live = Arc::new(AtomicBool::new(true));
            let closed = live.clone();
            let watch = service
                .network
                .as_ref()
                .ok_or("Network unavailable")?
                .watch_connection_generation(peer, generation, move || {
                    closed.store(false, Ordering::Release);
                })?;
            let frame = crate::service::PeerFrame::Message {
                app_id: advertisement::APP.into(),
                target: Target::device(hex::encode(peer)),
                protocol: advertisement::PROTOCOL.into(),
                payload: publication.encode().map_err(detail)?,
            };
            (frame, binding, saved, generation, live, watch)
        };
        let (bytes, _permit) = service
            .serialize_peer_value(&frame, "Subnet message exceeds existing frame limit")
            .await?;
        let reserved = service
            .network
            .as_ref()
            .ok_or("Network unavailable")?
            .reserve_shared(peer, Some(generation), bytes)
            .await?;
        // All queue/byte waits precede the final check. The existing synchronous
        // commit is serialized with account changes and original Slot.close.
        let pending = {
            // Stop may have advanced the caller epoch while either budget was
            // pending. Do not hold this mutex across transport waits.
            let _control = service.mesh.caller_control.lock().await;
            let state = service.state.lock().await;
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            self.service(false)?;
            if binding_locked(service, &state, &slot, peer)? != reviewed
                || checkpoint(service, &state, &slot)? != saved_checkpoint
                || !current_generation(service, &reviewed)
                || !live.load(Ordering::Acquire)
            {
                return Err("Original subnet context changed while waiting to send".into());
            }
            let publication = saved_checkpoint
                .publication()
                .ok_or("Saved publication absent")?;
            if !publication.withdrawn() {
                publication
                    .eligible_at(crate::service::unix_millis())
                    .map_err(detail)?;
            }
            reserved.commit()?
        };
        let result = pending.wait().await;
        let still_live = live.load(Ordering::Acquire);
        drop(watch);
        result?;
        if !still_live {
            return Err("Publication send completed locally but original peer closed; remote receipt unknown".into());
        }
        Ok(())
    }
    /// Read-only preparation. This creates no registration, store or route.
    pub async fn review_subnet_setup(&self, device: &str) -> Result<DeviceSubnetSetupReview> {
        let service = self.service(false)?;
        let peer = crate::service::decode_public_key(device)?;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let binding = binding_locked(service, &state, &slot, peer)?;
        let existing = state
            .apps
            .iter()
            .find(|app| app.id == advertisement::APP)
            .cloned();
        if existing.as_ref().is_some_and(|app| app != &registration()) {
            return Err("Existing subnet registration differs".into());
        }
        Ok(DeviceSubnetSetupReview {
            reviewed: Arc::new(Mutex::new(Some((binding, existing)))),
        })
    }
    /// Explicit opt-in only. Existing endpoint registration and enablement are
    /// unchanged. An interrupted setup leaves its saved empty state for retry.
    pub async fn enable_subnet_setup(
        &self,
        review: DeviceSubnetSetupReview,
    ) -> Result<DeviceSubnetStatus> {
        let (reviewed, expected_app) = consume(&review.reviewed)?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let registration_guard = service.controlled.registration_gate.lock().await;
        let mut state = service.state.lock().await;
        {
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            if binding_locked(service, &state, &slot, reviewed.remote)? != reviewed
                || state.apps.iter().find(|app| app.id == advertisement::APP)
                    != expected_app.as_ref()
            {
                return Err("Subnet setup changed after review".into());
            }
        }
        if expected_app.is_none() {
            use crate::service::{
                AccountRevisionRollback, AccountStateSyncChangeMask, MAX_ACCOUNT_APPS,
                prepare_account_state_revision_scoped,
            };
            if state.apps.len() >= MAX_ACCOUNT_APPS {
                return Err("Application registration limit reached".into());
            }
            let previous_len = state.apps.len();
            let mask = AccountStateSyncChangeMask {
                apps: true,
                ..Default::default()
            };
            let mut revisions = AccountRevisionRollback::snapshot(&state, mask);
            state.apps.push(registration());
            if let Err(error) =
                prepare_account_state_revision_scoped(&mut state, &mut revisions, mask)
                    .and_then(|_| service.persist(&state))
            {
                state.apps.truncate(previous_len);
                revisions.restore(&mut state);
                return Err(error);
            }
        }
        service.tcp_v2.allow_app(advertisement::APP);
        drop(state);
        drop(registration_guard);
        let existing = service.mesh.caller_owner()?;
        let created = existing.is_none();
        let owner = match existing {
            Some(owner) => owner,
            None => {
                owner::Owner::open_subnet_reviewed(
                    service,
                    reviewed.account,
                    reviewed.local,
                    &reviewed.provider,
                    reviewed.epoch,
                )
                .await?
            }
        };
        let result = {
            let state = service.state.lock().await;
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            let mut current = binding_locked(service, &state, &slot, reviewed.remote)?;
            if created {
                let empty = super::super::super::addressing::AddressBook::create(reviewed.account);
                if current.book.as_ref() != Some(&empty) {
                    return Err("New subnet owner has unexpected endpoint state".into());
                }
                current.book = None;
            }
            if current != reviewed {
                return Err("Subnet setup saved registration but original context changed".into());
            }
            current_registration(&state)?;
            let saved = owner.initialize_subnet_locked(service, &state)?;
            status_value(&saved, Vec::new())
        };
        // Saved setup is complete; account-state notification must not retain
        // the caller mutex while waiting for ordinary transport admission.
        drop(_control);
        service.broadcast_current_account_state().await;
        Ok(result)
    }
    pub async fn review_subnet_prefix(
        &self,
        device: &str,
        prefix: Ipv4Prefix,
    ) -> Result<DeviceSubnetReview> {
        let service = self.service(false)?;
        let peer = crate::service::decode_public_key(device)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let now = crate::service::unix_millis();
        slot.subnets.prune(now);
        let binding = binding_locked(service, &state, &slot, peer)?;
        let checkpoint = checkpoint(service, &state, &slot)?;
        let observation = slot.subnets.observation(&binding, &checkpoint, now)?;
        if !current_generation(service, &binding) {
            return Err("Original peer proof or generation is unavailable".into());
        }
        let proposal = proposal(&binding, &observation.publication, prefix)?;
        let policy = checkpoint
            .policy()
            .review(
                &binding,
                proposal.clone(),
                &protected_endpoints(service)?,
                now,
            )
            .map_err(detail)?;
        Ok(DeviceSubnetReview {
            reviewed: Arc::new(Mutex::new(Some(Reviewed {
                binding,
                checkpoint,
                publication: observation.publication.clone(),
                live: observation.live.clone(),
                proposal,
                policy,
            }))),
        })
    }
    pub async fn approve_subnet_prefix(
        &self,
        review: DeviceSubnetReview,
    ) -> Result<DeviceSubnetSaved> {
        let reviewed = consume(&review.reviewed)?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let now = crate::service::unix_millis();
        slot.subnets.prune(now);
        let binding = binding_locked(service, &state, &slot, reviewed.binding.remote)?;
        let previous = checkpoint(service, &state, &slot)?;
        let observation = slot.subnets.observation(&binding, &previous, now)?;
        if binding != reviewed.binding
            || previous != reviewed.checkpoint
            || observation.publication != reviewed.publication
            || !Arc::ptr_eq(&observation.live, &reviewed.live)
            || !current_generation(service, &binding)
        {
            return Err("Subnet review is stale".into());
        }
        let fresh = proposal(
            &binding,
            &observation.publication,
            reviewed.proposal.prefix(),
        )?;
        let policy = previous
            .policy()
            .approve(
                reviewed.policy,
                &binding,
                &fresh,
                &protected_endpoints(service)?,
                now,
            )
            .map_err(detail)?;
        let revision = policy.revision();
        let next = previous.with_policy(policy)?;
        slot.subnets.clear_selected();
        let owner = slot.owner.clone().ok_or("Subnet owner disappeared")?;
        if let Err(error) = owner.save_subnet_locked(service, &state, Some(&previous), &next) {
            slot.subnets.clear();
            return Err(error);
        }
        let live = reviewed.live.load(Ordering::Acquire)
            && current_generation(service, &binding)
            && reviewed
                .publication
                .eligible_at(crate::service::unix_millis())
                .is_ok();
        if !live {
            slot.subnets.clear_peer(binding.remote);
        }
        Ok(DeviceSubnetSaved {
            checkpoint_revision: next.revision(),
            grant_revision: Some(revision),
            original_observation_live: live,
            transit: DeviceSubnetTransit::Unsupported,
        })
    }
    /// Revocation needs current account ownership, not an online router. It
    /// clears all ephemeral selections before the durable write attempt.
    pub async fn revoke_subnet_grant(
        &self,
        device: &str,
        grant_revision: u64,
        expected_checkpoint: u64,
    ) -> Result<DeviceSubnetSaved> {
        let service = self.service(false)?;
        let peer = crate::service::decode_public_key(device)?;
        let (draining, saved) = {
            let _control = service.mesh.caller_control.lock().await;
            let state = service.state.lock().await;
            let mut slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            // A revoked remote device can still have a tombstone to save. Local
            // account/owner checks remain mandatory in the held Store operation.
            let owner = slot.owner.clone().ok_or("Subnet owner is absent")?;
            let previous = checkpoint(service, &state, &slot)?;
            if previous.revision() != expected_checkpoint
                || !previous.policy().grants().any(|grant| {
                    grant.revision == grant_revision
                        && grant.proposal.router() == peer
                        && !grant.revoked
                })
            {
                return Err("Saved grant changed after review".into());
            }
            let next =
                previous.with_policy(previous.policy().revoke(grant_revision).map_err(detail)?)?;
            slot.subnets.clear_selected();
            let draining = slot.subnets.packets.values().cloned().collect::<Vec<_>>();
            if let Err(error) = owner.save_subnet_locked(service, &state, Some(&previous), &next) {
                slot.subnets.clear();
                return Err(error);
            }
            (
                draining,
                DeviceSubnetSaved {
                    checkpoint_revision: next.revision(),
                    grant_revision: Some(grant_revision),
                    original_observation_live: false,
                    transit: DeviceSubnetTransit::Unsupported,
                },
            )
        };
        packets::drain_snapshot(draining).await?;
        Ok(saved)
    }
    /// Explicit retry of uncertain desired-store durability. Recovery never
    /// reconstitutes an authenticated observation or a selection.
    pub async fn recover_subnet_policy(&self) -> Result<DeviceSubnetStatus> {
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        slot.subnets.clear();
        current_registration(&state)?;
        let owner = slot.owner.clone().ok_or("Subnet owner is absent")?;
        owner.recover_subnet_locked(service, &state)?;
        let saved = owner
            .subnet_checkpoint_locked(service, &state)?
            .ok_or("Subnet opt-in is absent")?;
        Ok(status_value(&saved, Vec::new()))
    }
    pub async fn clear_subnet_selection(&self) -> Result<()> {
        let service = self.service(true)?;
        let draining = {
            let _control = service.mesh.caller_control.lock().await;
            let mut slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "Mesh slot poisoned")?;
            slot.subnets.clear_selected();
            slot.subnets.packets.values().cloned().collect::<Vec<_>>()
        };
        packets::drain_snapshot(draining).await
    }
    /// Selection records desired intent only. Returned transit is explicitly
    /// unsupported; no packet lane, OS route or native owner is created.
    pub async fn select_subnet_grants(
        &self,
        device: &str,
        revisions: &[u64],
        expected_checkpoint: u64,
    ) -> Result<DeviceSubnetStatus> {
        if revisions.is_empty() || revisions.len() > advertisement::MAX_PREFIXES {
            return Err("Select a bounded non-empty grant set".into());
        }
        let service = self.service(false)?;
        let peer = crate::service::decode_public_key(device)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let now = crate::service::unix_millis();
        slot.subnets.prune(now);
        let saved = checkpoint(service, &state, &slot)?;
        if saved.revision() != expected_checkpoint {
            return Err("Saved subnet policy changed".into());
        }
        let protected = protected_endpoints(service)?;
        let mut all = selected_prefixes(
            service,
            &state,
            &mut slot,
            &saved,
            &protected,
            now,
            Some(peer),
        );
        let binding = binding_locked(service, &state, &slot, peer)?;
        let observation = slot.subnets.observation(&binding, &saved, now)?;
        if !current_generation(service, &binding) {
            return Err("Original peer is not current".into());
        }
        let mut selection = saved.policy().unselected(&binding).map_err(detail)?;
        for revision in revisions {
            let grant = saved
                .policy()
                .grants()
                .find(|grant| grant.revision == *revision && !grant.revoked)
                .ok_or("Grant is absent or revoked")?;
            let fresh = proposal(&binding, &observation.publication, grant.proposal.prefix())?;
            if grant.proposal != &fresh {
                return Err("Grant belongs to an older publication".into());
            }
            selection
                .select(*revision, saved.policy(), &binding, &protected, now)
                .map_err(detail)?;
        }
        let prefixes = selection
            .unsupported_plan(saved.policy(), &binding, &protected, now)
            .map_err(detail)?
            .prefixes;
        if prefixes
            .iter()
            .any(|prefix| all.iter().any(|old| prefix.overlaps(*old)))
        {
            return Err("Selected routers advertise overlapping prefixes".into());
        }
        let observation = observation.live.clone();
        if !observation.load(Ordering::Acquire) || !current_generation(service, &binding) {
            return Err("Original publication closed during selection".into());
        }
        all.extend(prefixes);
        all.sort_unstable();
        slot.subnets.close_packet_admission();
        slot.subnets.selected.insert(
            peer,
            Selected {
                binding,
                observation,
                selection,
            },
        );
        let mut status = status_value(&saved, all);
        status.advertisements = advertisements_value(service, &state, &slot, &saved, now);
        Ok(status)
    }
    pub async fn subnet_status(&self) -> Result<DeviceSubnetStatus> {
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        let now = crate::service::unix_millis();
        slot.subnets.prune(now);
        let saved = checkpoint(service, &state, &slot)?;
        let selected = match protected_endpoints(service) {
            Ok(protected) => {
                selected_prefixes(service, &state, &mut slot, &saved, &protected, now, None)
            }
            Err(_) => {
                slot.subnets.clear_selected();
                Vec::new()
            }
        };
        let mut status = status_value(&saved, selected);
        status.advertisements = advertisements_value(service, &state, &slot, &saved, now);
        Ok(status)
    }
}
fn selected_prefixes(
    service: &CenteralService,
    state: &ServiceState,
    slot: &mut SlotState,
    saved: &store::SubnetCheckpoint,
    protected: &[Ipv4Prefix],
    now: u64,
    excluding: Option<[u8; 32]>,
) -> Vec<Ipv4Prefix> {
    let mut all = Vec::new();
    let mut invalid = Vec::new();
    for (peer, selected) in &slot.subnets.selected {
        let checked = (|| -> Result<Vec<Ipv4Prefix>> {
            let current = binding_locked(service, state, slot, *peer)?;
            let observation = slot.subnets.observation(&current, saved, now)?;
            if current != selected.binding
                || !current_generation(service, &current)
                || !Arc::ptr_eq(&observation.live, &selected.observation)
            {
                return Err("Selection context changed".into());
            }
            Ok(selected
                .selection
                .unsupported_plan(saved.policy(), &current, protected, now)
                .map_err(detail)?
                .prefixes)
        })();
        match checked {
            Ok(prefixes) if Some(*peer) != excluding => all.extend(prefixes),
            Ok(_) => {}
            Err(_) => invalid.push(*peer),
        }
    }
    for peer in invalid {
        slot.subnets.close_packet_admission();
        slot.subnets.selected.remove(&peer);
    }
    all.sort_unstable();
    all
}
fn status_value(
    checkpoint: &store::SubnetCheckpoint,
    selected: Vec<Ipv4Prefix>,
) -> DeviceSubnetStatus {
    DeviceSubnetStatus {
        checkpoint_revision: checkpoint.revision(),
        publication: checkpoint.publication().map(publication_value),
        advertisements: Vec::new(),
        grants: checkpoint
            .policy()
            .grants()
            .map(|grant| DeviceSubnetGrant {
                revision: grant.revision,
                router: hex::encode(grant.proposal.router()),
                prefix: grant.proposal.prefix(),
                expires_at_ms: grant.proposal.expires_at_ms(),
                revoked: grant.revoked,
            })
            .collect(),
        selected,
        transit: DeviceSubnetTransit::Unsupported,
    }
}
fn publication_value(publication: &Publication) -> DeviceSubnetPublication {
    DeviceSubnetPublication {
        revision: publication.revision(),
        prefixes: publication.prefixes().to_vec(),
        expires_at_ms: publication.expires_at_ms(),
        withdrawn: publication.withdrawn(),
    }
}
fn advertisements_value(
    service: &CenteralService,
    state: &ServiceState,
    slot: &SlotState,
    saved: &store::SubnetCheckpoint,
    now: u64,
) -> Vec<DeviceSubnetAdvertisement> {
    slot.subnets
        .observations
        .keys()
        .filter_map(|peer| {
            let binding = binding_locked(service, state, slot, *peer).ok()?;
            if !current_generation(service, &binding) {
                return None;
            }
            let observation = slot.subnets.observation(&binding, saved, now).ok()?;
            Some(DeviceSubnetAdvertisement {
                router: hex::encode(peer),
                publication: publication_value(&observation.publication),
            })
        })
        .collect()
}
