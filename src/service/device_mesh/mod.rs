//! Shared same-account mesh storage/admission and retained session ownership.
mod addressing;
mod caller;
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
pub use caller::DeviceMeshNativeReview;
pub use caller::{
    DeviceMeshController, DeviceMeshPhase, DeviceMeshReview, DeviceMeshSetReview,
    DeviceMeshSnapshot,
};
pub use caller::{
    DeviceSubnetAdvertisement, DeviceSubnetGrant, DeviceSubnetNativeCleanup,
    DeviceSubnetNativeLease, DeviceSubnetNativePlan, DeviceSubnetNativePrepared,
    DeviceSubnetNativeRole, DeviceSubnetNativeStatus, DeviceSubnetNativeWrite, DeviceSubnetPacket,
    DeviceSubnetPacketAddressReview, DeviceSubnetPacketAddresses, DeviceSubnetPacketLease,
    DeviceSubnetPacketReview, DeviceSubnetPacketStatus, DeviceSubnetPublication,
    DeviceSubnetPublicationReview, DeviceSubnetReview, DeviceSubnetSaved, DeviceSubnetSetupReview,
    DeviceSubnetStatus, DeviceSubnetTransit, DeviceSubnetWithdrawalError,
    DeviceSubnetWithdrawalReview, DeviceSubnetWithdrawalSaved, DeviceSubnetWriteOutcome,
};
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use caller::{
    DeviceSubnetConfirmationRecovery, DeviceSubnetConnectionCompletion,
    DeviceSubnetConnectionDescription, DeviceSubnetConnectionHandle, DeviceSubnetConnectionPhase,
    DeviceSubnetConnectionReview, DeviceSubnetConnectionSnapshot,
};
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
pub use caller::{
    DeviceSubnetConsumerHandle, DeviceSubnetConsumerPhase, DeviceSubnetConsumerSnapshot,
};
pub use caller::{DeviceSubnetSetupPhase, DeviceSubnetSetupSnapshot};
mod coordinator;
mod platform_packets;
pub use platform_packets::{
    DeviceMeshPacketLease, DeviceMeshPacketPlan, DeviceMeshPacketStatus, DeviceMeshTunWrite,
};
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
mod native_host;
mod negotiation;
mod owner;
mod store;
mod wire;
pub(super) fn recognized(bytes: &[u8]) -> bool {
    wire::recognized(bytes) || caller::subnet_owner::packets::recognized(bytes)
}

use super::{CenteralService, ServiceState, runtime_retirement};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct Slot {
    inner: Mutex<SlotState>,
    caller_control: tokio::sync::Mutex<()>,
}
#[derive(Default)]
struct SlotState {
    caller_epoch: u64,
    subnets: caller::subnet_owner::State,
    platform: Option<Arc<platform_packets::PlatformPackets>>,
    owner: Option<Arc<owner::Owner>>,
    stopped: bool,
    debt: Option<String>,
    coordinators: std::collections::BTreeMap<[u8; 32], Arc<coordinator::Coordinator>>,
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    native: Option<Arc<native_host::NativeHost>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Status {
    pub(super) enabled: bool,
    pub(super) revision: Option<u64>,
    pub(super) admission_closed: bool,
    pub(super) in_flight: usize,
    pub(super) debt: Option<String>,
}

impl Slot {
    pub(super) async fn receive_frame(
        &self,
        service: &CenteralService,
        peer: [u8; 32],
        generation: u64,
        bytes: &[u8],
    ) {
        if caller::subnet_owner::packets::recognized(bytes) {
            let _ = self
                .receive_subnet_packet_frame(service, peer, generation, bytes)
                .await;
            return;
        }
        let owner = self.inner.lock().ok().and_then(|slot| slot.owner.clone());
        if let Some(owner) = owner {
            // Invalid/unregistered frames cannot instantiate a mesh owner.
            let _ = owner.receive_mesh(service, peer, generation, bytes).await;
        }
    }
    #[cfg(test)]
    pub(super) fn status(&self) -> Status {
        let slot = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.owner.as_ref().map_or_else(
            || Status {
                enabled: false,
                revision: None,
                admission_closed: true,
                in_flight: 0,
                debt: slot.debt.clone(),
            },
            |owner| owner.status(),
        )
    }
    pub(super) fn state_changed(&self, state: &ServiceState) {
        let mut slot = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.subnets.state_changed(state);
        if let Some(owner) = &slot.owner {
            owner.state_changed(state);
        }
    }

    fn close(&self) -> Option<Arc<owner::Owner>> {
        let mut slot = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.stopped = true;
        slot.subnets.clear();
        if let Some(platform) = &slot.platform {
            platform.request_stop();
        }
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if let Some(native) = &slot.native {
            native.request_stop();
        }
        for coordinator in slot.coordinators.values() {
            coordinator.request_stop();
        }
        if let Some(owner) = &slot.owner {
            owner.stop_admission();
        }
        slot.owner.clone()
    }
}

/// Missing store means unchanged legacy behavior. Existing invalid state is
/// preserved as explicit mesh debt; it does not recreate a store or fail normal IPC.
pub(super) async fn restore_existing(service: &CenteralService) {
    let path = service.base_path.join(store::DIRECTORY);
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        _ => {}
    }
    if let Err(error) = owner::Owner::open(service, false).await {
        let mut slot = service
            .mesh
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.debt = Some(error);
    }
}

pub(super) fn retirement_barrier(
    service: CenteralService,
    next: Option<runtime_retirement::Cleanup>,
) -> runtime_retirement::Cleanup {
    let slot = service.mesh.clone();
    Arc::new(move || {
        let service = service.clone();
        // Runs on invoking the retained cleanup closure, before its first await.
        let owner = slot.close();
        let slot = slot.clone();
        let next = next.clone();
        Box::pin(async move {
            let existing_cleanup = async {
                // The native ledger owns counted packets. Close/drain it before waiting
                // for coordinator retirement, which deliberately waits for those counts.
                // Pending native debt stays retained and must not skip unrelated cleanup.
                #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
                let native = slot.stop_native().await;
                // Linux helper ownership and the shared platform writer are mutually
                // exclusive. Both must settle before the counted coordinator drain.
                #[cfg(not(all(target_os = "linux", feature = "linux-vpn")))]
                let native = Ok::<(), String>(());
                let platform = slot.stop_platform().await;
                let native = match (native, platform) {
                    (Ok(()), result) => result,
                    (Err(error), Ok(())) => Err(error),
                    (Err(first), Err(second)) => Err(format!("{first}; {second}")),
                };
                let coordinators = if native.is_ok() {
                    slot.stop_coordinators(&service).await
                } else {
                    Ok(())
                };
                let existing = match next {
                    Some(next) => next().await,
                    None => Ok(()),
                };
                let mesh = match (coordinators, native) {
                    (Ok(()), result) => result,
                    (Err(error), Ok(())) => Err(error),
                    (Err(first), Err(second)) => Err(format!("{first}; {second}")),
                };
                (mesh, existing)
            };
            let connections = async {
                #[cfg(any(target_os = "linux", target_os = "android"))]
                {
                    slot.stop_subnet_connections(&service).await
                }
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                {
                    Ok::<(), String>(())
                }
            };
            let ((mesh, existing), subnet, connections) =
                tokio::join!(existing_cleanup, slot.stop_subnet_packets(), connections,);
            let drained = match (subnet, connections) {
                (Ok(()), result) => result,
                (Err(error), Ok(())) => Err(error),
                (Err(first), Err(second)) => Err(format!("{first}; {second}")),
            };
            let cleanup = match (mesh, drained) {
                (Ok(()), result) => result,
                (Err(error), Ok(())) => Err(error),
                (Err(first), Err(second)) => Err(format!("{first}; {second}")),
            };
            // Original session/native owners finish before releasing their Store.
            // Restored journal debt without a live owner is fenced by Owner::retire.
            let mesh = match (cleanup, owner) {
                (Err(error), _) => Err(error),
                (Ok(()), Some(owner)) => owner.retire().await,
                (Ok(()), None) => Ok(()),
            };
            match (mesh, existing) {
                (Ok(()), result) => result,
                (Err(error), Ok(())) => Err(error),
                (Err(mesh), Err(existing)) => {
                    Err(format!("{mesh}; existing retirement: {existing}"))
                }
            }
        })
    })
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod store_tests;
