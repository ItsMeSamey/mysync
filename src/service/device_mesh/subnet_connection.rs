//! Explicit original-Provider subnet operations. Restoring state never starts work.
use super as subnet_owner;
use super::super::{DeviceMeshController, Result, store};
#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "subnet_connection_linux.rs"]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use linux::{
    DeviceSubnetConfirmationRecovery, DeviceSubnetConnectionCompletion,
    DeviceSubnetConnectionDescription, DeviceSubnetConnectionHandle, DeviceSubnetConnectionPhase,
    DeviceSubnetConnectionReview, DeviceSubnetConnectionSnapshot,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSubnetSetupPhase {
    Unavailable,
    NotConfigured,
    Configured,
    RecoveryRequired,
}
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DeviceSubnetSetupSnapshot {
    pub phase: DeviceSubnetSetupPhase,
    pub account: Option<String>,
    pub local_device: Option<String>,
    pub provider_instance: Option<String>,
    pub checkpoint_revision: Option<u64>,
    pub retained_operations: usize,
    pub error: Option<String>,
    pub transit: super::DeviceSubnetTransit,
}
impl DeviceMeshController {
    /// Observe setup without registering an application, creating a Store or
    /// selecting a prefix. This control-path read may report saved recovery debt.
    /// It never shares a mutex with the synchronous original-operation Stop.
    pub async fn subnet_setup_snapshot(&self) -> Result<DeviceSubnetSetupSnapshot> {
        let mut snapshot = DeviceSubnetSetupSnapshot {
            phase: DeviceSubnetSetupPhase::Unavailable,
            account: None,
            local_device: None,
            provider_instance: None,
            checkpoint_revision: None,
            retained_operations: 0,
            error: None,
            transit: super::DeviceSubnetTransit::Unsupported,
        };
        let service = match self.service(false) {
            Ok(service) => service,
            Err(error) => {
                snapshot.error = Some(error);
                return Ok(snapshot);
            }
        };
        let state = service.state.lock().await;
        snapshot.account = Some(state.local_public_key.clone());
        snapshot.local_device = Some(state.current_device_id.clone());
        snapshot.provider_instance = Some(service.persistent_forward_instance.clone());
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "Mesh slot poisoned")?;
        snapshot.phase = DeviceSubnetSetupPhase::NotConfigured;
        if slot.stopped || slot.debt.is_some() {
            snapshot.phase = DeviceSubnetSetupPhase::RecoveryRequired;
            snapshot.error = Some(
                slot.debt
                    .clone()
                    .unwrap_or_else(|| "Original device connections are stopped".into()),
            );
            return Ok(snapshot);
        }
        let expected = subnet_owner::registration();
        let app = state.apps.iter().find(|app| app.id == expected.id);
        if app.is_some_and(|app| app != &expected) {
            snapshot.phase = DeviceSubnetSetupPhase::RecoveryRequired;
            snapshot.error = Some("Saved subnet metadata registration differs".into());
            return Ok(snapshot);
        }
        let Some(owner) = &slot.owner else {
            return Ok(snapshot);
        };
        // A malformed or uncertain original journal is surfaced even if the
        // metadata registration was removed; it cannot disappear as NotConfigured.
        let journal = match owner.subnet_sessions_locked(service, &state, false) {
            Ok(value) => value,
            Err(error) => {
                snapshot.phase = DeviceSubnetSetupPhase::RecoveryRequired;
                snapshot.error = Some(error);
                return Ok(snapshot);
            }
        };
        snapshot.retained_operations = journal
            .as_ref()
            .map_or(0, |journal| journal.records().count());
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let requires_recovery = journal.as_ref().is_some_and(|journal| {
            journal.records().any(|intent| {
                !slot
                    .subnets
                    .connections
                    .get(&intent.context.remote())
                    .is_some_and(|worker| {
                        worker.operation() == intent.operation
                            && worker
                                .snapshot()
                                .is_ok_and(|current| current.cleanup_error.is_none())
                    })
            })
        });
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let requires_recovery = snapshot.retained_operations != 0;
        let checkpoint = match owner.subnet_checkpoint_locked(service, &state) {
            Ok(value) => value,
            Err(error) => {
                snapshot.phase = DeviceSubnetSetupPhase::RecoveryRequired;
                snapshot.error = Some(error);
                return Ok(snapshot);
            }
        };
        snapshot.checkpoint_revision = checkpoint.as_ref().map(store::SubnetCheckpoint::revision);
        if requires_recovery {
            snapshot.phase = DeviceSubnetSetupPhase::RecoveryRequired;
            snapshot.error =
                Some("Original subnet session operations require reconciliation".into());
        } else if app.is_some() && checkpoint.is_some() {
            snapshot.phase = DeviceSubnetSetupPhase::Configured;
        }
        Ok(snapshot)
    }
}
