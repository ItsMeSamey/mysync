//! Local-only reduction of saved publication authority. Never requires a peer.
use super::*;

#[derive(Clone)]
pub struct DeviceSubnetWithdrawalReview {
    reviewed: Arc<Mutex<Option<LocalWithdrawal>>>,
}
struct LocalWithdrawal {
    owner: Arc<owner::Owner>,
    account: [u8; 32],
    local: [u8; 32],
    provider: String,
    epoch: u64,
    previous: store::SubnetCheckpoint,
    publication: Publication,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSubnetWithdrawalSaved {
    pub publication: DeviceSubnetPublication,
    pub checkpoint_revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceSubnetWithdrawalError {
    /// Admission closure and persistence were not entered by this commit.
    Precondition(String),
    /// Admission is closed; retain staged evidence and use policy recovery.
    PersistenceUncertain(String),
}
impl DeviceSubnetWithdrawalReview {
    pub fn previous(&self) -> Result<DeviceSubnetPublication> {
        let held = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        let reviewed = held.as_ref().ok_or("Subnet review already consumed")?;
        reviewed
            .previous
            .publication()
            .map(publication_value)
            .ok_or_else(|| "Reviewed publication is absent".into())
    }
    pub fn publication(&self) -> Result<DeviceSubnetPublication> {
        let held = self.reviewed.lock().map_err(|_| "Subnet review poisoned")?;
        Ok(publication_value(
            &held
                .as_ref()
                .ok_or("Subnet review already consumed")?
                .publication,
        ))
    }
}
fn local_identity(state: &ServiceState, slot: &SlotState) -> Result<([u8; 32], [u8; 32])> {
    if slot.stopped || slot.debt.is_some() {
        return Err("Original mesh owner is closed or requires recovery".into());
    }
    let account = crate::service::decode_public_key(&state.local_public_key)?;
    let local = crate::service::decode_public_key(&state.current_device_id)?;
    owner::require_device(state, local)?;
    // checkpoint() below validates the exact existing registration and owner.
    Ok((account, local))
}
impl DeviceMeshController {
    /// None means there is no saved publication, or it is already withdrawn.
    /// Existing opt-in and exact registration remain prerequisites.
    pub async fn review_local_subnet_withdrawal(
        &self,
    ) -> Result<Option<DeviceSubnetWithdrawalReview>> {
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        self.service(false)?;
        let (account, local) = local_identity(&state, &slot)?;
        let previous = checkpoint(service, &state, &slot)?;
        let Some(publication) = previous.publication().filter(|p| !p.withdrawn()) else {
            return Ok(None);
        };
        // Expired intent can still be withdrawn. Do not require eligible_at().
        let revision = publication
            .revision()
            .checked_add(1)
            .ok_or("Publication revision exhausted")?;
        let publication = Publication::withdraw(revision).map_err(detail)?;
        let owner = slot.owner.clone().ok_or("Subnet owner is absent")?;
        Ok(Some(DeviceSubnetWithdrawalReview {
            reviewed: Arc::new(Mutex::new(Some(LocalWithdrawal {
                owner,
                account,
                local,
                provider: service.persistent_forward_instance.clone(),
                epoch: slot.caller_epoch,
                previous,
                publication,
            }))),
        }))
    }
    /// Consumes a local review once. Success proves local durability only, never
    /// remote receipt or completion of existing packet/native cleanup.
    pub async fn save_local_subnet_withdrawal(
        &self,
        review: DeviceSubnetWithdrawalReview,
    ) -> std::result::Result<DeviceSubnetWithdrawalSaved, DeviceSubnetWithdrawalError> {
        use DeviceSubnetWithdrawalError::{PersistenceUncertain, Precondition};
        let reviewed = consume(&review.reviewed).map_err(Precondition)?;
        let service = self.service(false).map_err(Precondition)?;
        let _control = service.mesh.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| Precondition("Mesh slot poisoned".into()))?;
        self.service(false).map_err(Precondition)?;
        let (account, local) = local_identity(&state, &slot).map_err(Precondition)?;
        let current_owner = slot
            .owner
            .clone()
            .ok_or_else(|| Precondition("Subnet owner is absent".into()))?;
        if reviewed.account != account
            || reviewed.local != local
            || reviewed.provider != service.persistent_forward_instance
            || reviewed.epoch != slot.caller_epoch
            || !Arc::ptr_eq(&reviewed.owner, &current_owner)
            || checkpoint(service, &state, &slot).map_err(Precondition)? != reviewed.previous
        {
            return Err(Precondition(
                "Local withdrawal review is stale; review the current settings again".into(),
            ));
        }
        let publication = publication_value(&reviewed.publication);
        let next = reviewed
            .previous
            .with_publication(reviewed.publication)
            .map_err(Precondition)?;
        slot.subnets.close_packet_admission();
        if let Err(error) =
            reviewed
                .owner
                .save_subnet_locked(service, &state, Some(&reviewed.previous), &next)
        {
            slot.subnets.clear();
            return Err(PersistenceUncertain(error));
        }
        Ok(DeviceSubnetWithdrawalSaved {
            publication,
            checkpoint_revision: next.revision(),
        })
    }
}
