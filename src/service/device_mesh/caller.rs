//! Explicit desktop-owned mesh control. Restoring policy or a journal never starts work.
//! This facade retains the original Provider; SDK JSON cannot create its reviews.
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
use super::native_host;
use super::{Slot, addressing::AddressBook, coordinator, owner, store};
use crate::service::{
    CenteralService, Handler, Request, Response, ServiceRuntime,
    runtime_retirement::RetirementStatus,
};
use centeral_sdk::protocol::{AppRecord, SessionRecord, SessionStatus, SessionTransport, Target};
use std::sync::{Arc, Mutex};
type Result<T> = std::result::Result<T, String>;
const APP: &str = "com.centeral.device-mesh";
const NAME: &str = "Centeral device connections";
const PROTOCOL: &str = "centeral.mesh.ip.v1";
const MTU: u16 = super::negotiation::MAX_MTU;

#[path = "caller_batch.rs"]
mod batch;
pub use batch::DeviceMeshSetReview;
#[path = "subnet_advertisement.rs"]
pub(super) mod subnet_advertisement;
#[path = "subnet_owner.rs"]
pub(super) mod subnet_owner;
#[path = "subnet_policy.rs"]
pub(super) mod subnet_policy;
pub use subnet_owner::{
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
pub use subnet_owner::{
    DeviceSubnetConfirmationRecovery, DeviceSubnetConnectionCompletion,
    DeviceSubnetConnectionDescription, DeviceSubnetConnectionHandle, DeviceSubnetConnectionPhase,
    DeviceSubnetConnectionReview, DeviceSubnetConnectionSnapshot,
};
pub use subnet_owner::{DeviceSubnetSetupPhase, DeviceSubnetSetupSnapshot};

#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
pub use subnet_owner::{
    DeviceSubnetConsumerHandle, DeviceSubnetConsumerPhase, DeviceSubnetConsumerSnapshot,
};

#[derive(Clone)]
pub struct DeviceMeshController {
    runtime: ServiceRuntime,
    #[cfg(test)]
    batch_checkpoint: Option<Arc<batch::BatchCheckpoint>>,
}
impl std::fmt::Debug for DeviceMeshController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceMeshController(original Provider)")
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceMeshPhase {
    Idle,
    SavedOperation,
    WaitingSession,
    Negotiating,
    NegotiatedNoNative,
    ConsentAndSetup,
    HostOwned,
    LocalPeerInstalled,
    Stopping,
    CleanupPending,
    Closed,
}
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DeviceMeshSnapshot {
    pub device: String,
    pub phase: DeviceMeshPhase,
    pub local_address: Option<String>,
    pub peer_address: Option<String>,
    pub error: Option<String>,
    pub active_devices: Vec<String>,
    pub unknown_deliveries: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    account: [u8; 32],
    local: [u8; 32],
    remote: [u8; 32],
    provider: String,
    epoch: u64,
    book: Option<AddressBook>,
    app: Option<AppRecord>,
    generation: Option<u64>,
    owned: Vec<[u8; 32]>,
}
#[derive(Clone, Debug)]
pub struct DeviceMeshReview {
    device: String,
    stops: Vec<String>,
    binding: Arc<Mutex<Option<Binding>>>,
}
impl DeviceMeshReview {
    pub fn device(&self) -> &str {
        &self.device
    }
    /// Exact devices whose existing mesh connections must close before policy changes.
    pub fn stops_devices(&self) -> &[String] {
        &self.stops
    }
}
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
#[derive(Clone)]
pub struct DeviceMeshNativeReview {
    runtime: ServiceRuntime,
    device: String,
    epoch: u64,
    review: Arc<Mutex<Option<native_host::Review>>>,
}
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
impl std::fmt::Debug for DeviceMeshNativeReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceMeshNativeReview")
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
impl DeviceMeshNativeReview {
    pub fn device(&self) -> &str {
        &self.device
    }
}
impl ServiceRuntime {
    /// Retained same-account mesh control; creation performs no registration, store write or activation.
    /// Native setup methods are available only with the Linux native backend.
    pub fn device_mesh_controller(&self) -> DeviceMeshController {
        DeviceMeshController {
            runtime: self.clone(),
            #[cfg(test)]
            batch_checkpoint: None,
        }
    }
}
impl DeviceMeshController {
    pub(super) fn service(&self, cleanup: bool) -> Result<&CenteralService> {
        let status = self.runtime.retirement.status();
        if status == RetirementStatus::Closed || (!cleanup && status != RetirementStatus::Active) {
            return Err("Original Provider is no longer available for this action".into());
        }
        self.runtime
            .tasks
            .local_integration_service
            .as_ref()
            .ok_or_else(|| "Native mesh controller unavailable".into())
    }
    async fn binding(&self, remote: [u8; 32]) -> Result<Binding> {
        let service = self.service(false)?;
        let (epoch, owner, mut owned) = {
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "mesh slot poisoned")?;
            if slot.stopped || slot.debt.is_some() {
                return Err("Mesh cleanup must finish before a new review".into());
            }
            (
                slot.caller_epoch,
                slot.owner.clone(),
                slot.coordinators.keys().copied().collect::<Vec<_>>(),
            )
        };
        let book = match owner {
            Some(owner) => {
                let book = owner.caller_book(service).await?;
                if let Some(journal) = owner.caller_journal(service, false).await? {
                    if journal.records().any(|intent| intent.device == remote) {
                        return Err("This device has a retained operation. Stop all device connections and finish cleanup before reviewing a new connection".into());
                    }
                    // Policy changes also affect passive restored operation debt, not
                    // just currently running coordinators. Disclose that complete set.
                    owned.extend(journal.records().map(|intent| intent.device));
                    owned.sort_unstable();
                    owned.dedup();
                }
                Some(book)
            }
            None => None,
        };
        let state = service.state.lock().await;
        let account = crate::service::decode_public_key(&state.local_public_key)?;
        let local = crate::service::decode_public_key(&state.current_device_id)?;
        owner::require_device(&state, local)?;
        owner::require_device(&state, remote)?;
        if local == remote {
            return Err("Choose another device in your account".into());
        }
        let app = state.apps.iter().find(|app| app.id == APP).cloned();
        if app.as_ref().is_some_and(|app| app != &registration()) {
            return Err(
                "The saved built-in mesh registration differs; no registration was replaced".into(),
            );
        }
        let generation = service.network.as_ref().and_then(|network| {
            network
                .connection_observations()
                .into_iter()
                .find(|row| row.peer == remote)
                .map(|row| row.generation)
        });
        Ok(Binding {
            account,
            local,
            remote,
            provider: service.persistent_forward_instance.clone(),
            epoch,
            book,
            app,
            generation,
            owned,
        })
    }
    pub async fn review_device(&self, device: &str) -> Result<DeviceMeshReview> {
        let binding = self
            .binding(crate::service::decode_public_key(device)?)
            .await?;
        let changes_policy = policy_changes(&binding);
        Ok(DeviceMeshReview {
            device: hex::encode(binding.remote),
            stops: if changes_policy {
                binding.owned.iter().map(hex::encode).collect()
            } else {
                vec![]
            },
            binding: Arc::new(Mutex::new(Some(binding))),
        })
    }
    /// Confirmation consumes the exact review once. It never launches the native helper.
    pub async fn enable_reviewed(&self, review: DeviceMeshReview) -> Result<DeviceMeshSnapshot> {
        let reviewed = review
            .binding
            .lock()
            .map_err(|_| "mesh review poisoned")?
            .take()
            .ok_or("Mesh review already consumed")?;
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        if self.binding(reviewed.remote).await? != reviewed {
            return Err("Device, policy or connection changed; review again".into());
        }
        let changes = policy_changes(&reviewed);
        let epoch = if changes {
            // Capture our own stop generation before awaiting, so another Stop cannot
            // be absorbed as permission to resume this action after cleanup.
            let epoch = service.mesh.request_caller_stop_if(reviewed.epoch)?;
            stop_locked(service).await?;
            service.mesh.check_caller_epoch(epoch)?;
            epoch
        } else {
            reviewed.epoch
        };
        service.mesh.check_caller_epoch(epoch)?;
        let owner = match service.mesh.caller_owner()? {
            Some(owner) => owner,
            None => owner::Owner::open(service, true).await?,
        };
        let mut book = owner.caller_book(service).await?;
        for device in [reviewed.local, reviewed.remote] {
            if book.address(device).is_err() {
                service.mesh.check_caller_epoch(epoch)?;
                owner
                    .include_device(service, book.revision(), device)
                    .await?;
                book = owner.caller_book(service).await?;
            }
        }
        if !book.enabled() {
            service.mesh.check_caller_epoch(epoch)?;
            owner.save_enabled(service, book.revision(), true).await?;
            book = owner.caller_book(service).await?;
        }
        service.mesh.check_caller_epoch(epoch)?;
        // Registration itself grants no mesh admission. Later capture pins the full record.
        register_reviewed(service, reviewed.app.as_ref()).await?;
        service.mesh.check_caller_epoch(epoch)?;
        let old = owner.caller_journal(service, false).await?;
        let mut next = old
            .clone()
            .unwrap_or_else(|| store::Journal::new(reviewed.account, reviewed.local));
        let intent = next.allocate(reviewed.remote, reviewed.provider, book.revision(), MTU)?;
        owner.save_caller(service, old.as_ref(), &next).await?;
        // Failed/cancelled capture leaves this exact saved operation for explicit Stop/Retry.
        service.mesh.check_caller_epoch(epoch)?;
        let review = coordinator::Review::capture(
            service,
            APP,
            reviewed.remote,
            book.revision(),
            intent.operation,
            MTU,
        )
        .await?
        .for_caller(epoch);
        service.mesh.start_reviewed(service, review).await?;
        self.snapshot(&hex::encode(reviewed.remote)).await
    }
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub async fn review_native(&self, device: &str) -> Result<DeviceMeshNativeReview> {
        self.review_native_options(device, false, false).await
    }
    /// Explicit account-local DNS opt-in, using the ordinary native authorization flow.
    /// This does not activate DNS, change saved policy, or promise that the helper supports it.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub async fn review_native_with_device_names(
        &self,
        device: &str,
    ) -> Result<DeviceMeshNativeReview> {
        self.review_native_options(device, true, false).await
    }
    /// Capture an exact DNS choice for first-party authorization. A different retained
    /// host mode is rejected at admission; this does not change the legacy scalar policy.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub async fn review_native_with_name_choice(
        &self,
        device: &str,
        names: bool,
    ) -> Result<DeviceMeshNativeReview> {
        self.review_native_options(device, names, true).await
    }
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    async fn review_native_options(
        &self,
        device: &str,
        names: bool,
        exact: bool,
    ) -> Result<DeviceMeshNativeReview> {
        let service = self.service(false)?;
        let remote = crate::service::decode_public_key(device)?;
        let (epoch, actor) = {
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "mesh slot poisoned")?;
            (
                slot.caller_epoch,
                slot.coordinators
                    .get(&remote)
                    .cloned()
                    .ok_or("Negotiate the device connection first")?,
            )
        };
        let review = native_host::Review::capture(service, actor)
            .await?
            .for_caller(epoch);
        let review = if exact {
            review.with_exact_device_names(names)
        } else if names {
            review.with_device_names()
        } else {
            review
        };
        service.mesh.check_caller_epoch(epoch)?;
        Ok(DeviceMeshNativeReview {
            runtime: self.runtime.clone(),
            device: hex::encode(remote),
            epoch,
            review: Arc::new(Mutex::new(Some(review))),
        })
    }
    /// Explicit ordinary authorization/setup. Local installation is not remote readiness.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub async fn start_native_reviewed(
        &self,
        review: DeviceMeshNativeReview,
    ) -> Result<DeviceMeshSnapshot> {
        if !Arc::ptr_eq(&self.runtime.tasks, &review.runtime.tasks) {
            return Err("Native review belongs to another Provider owner".into());
        }
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let native_review = review
            .review
            .lock()
            .map_err(|_| "mesh review poisoned")?
            .take()
            .ok_or("Native review already consumed")?;
        // The lexical scope also ensures no synchronous map guard crosses an await.
        let start = {
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "mesh slot poisoned")?;
            if slot.stopped || slot.caller_epoch != review.epoch {
                return Err("Native review ended; review again".into());
            }
            if let Some(native) = &slot.native {
                native.add_reviewed(native_review)?;
                None
            } else {
                Some(native_review)
            }
        };
        if let Some(review) = start {
            service.mesh.start_native(service, review)?;
        }
        self.snapshot(&review.device).await
    }
    /// Original retained host choice, including setup/cleanup. Some(true) is not readiness.
    /// None means no native host is retained; it does not change the caller's unsaved draft.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub fn native_device_names_requested(&self) -> Result<Option<bool>> {
        let service = self.service(true)?;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?;
        Ok(slot
            .native
            .as_ref()
            .map(|native| native.device_names_requested()))
    }
    /// Working-name observation only after the original helper reports DNS configured and
    /// current native peer admission is active. Absence never activates a resolver.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub fn resolved_device_name(&self, device: &str) -> Result<Option<String>> {
        let service = self.service(false)?;
        let device = crate::service::decode_public_key(device)?;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?;
        if slot.stopped {
            return Ok(None);
        }
        Ok(slot
            .native
            .as_ref()
            .and_then(|native| native.resolved_name(device)))
    }
    /// Numeric endpoint from the installed native peer lease, not the negotiated proposal.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub fn installed_peer_address(&self, device: &str) -> Result<Option<std::net::Ipv4Addr>> {
        let service = self.service(false)?;
        let device = crate::service::decode_public_key(device)?;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?;
        if slot.stopped || slot.debt.is_some() {
            return Ok(None);
        }
        Ok(slot
            .native
            .as_ref()
            .and_then(|native| native.installed_peer_address(device)))
    }
    /// One current display snapshot of installed peer addresses and configured names.
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    pub fn installed_routes(
        &self,
    ) -> Result<std::collections::BTreeMap<String, (std::net::Ipv4Addr, Option<String>)>> {
        let service = self.service(false)?;
        let slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?;
        if slot.stopped || slot.debt.is_some() {
            return Ok(Default::default());
        }
        Ok(slot
            .native
            .as_ref()
            .map_or_else(Default::default, |native| native.installed_routes()))
    }
    /// Immediate admission closure; callers still await stop() and retain errors/owners.
    pub fn request_stop(&self) -> Result<()> {
        self.service(true)?.mesh.request_caller_stop().map(|_| ())
    }
    /// Stops every local mesh connection. The UI labels this all-device scope explicitly.
    pub async fn stop(&self) -> Result<()> {
        let service = self.service(true)?;
        service.mesh.request_caller_stop()?;
        let _control = service.mesh.caller_control.lock().await;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let (existing, saved) = tokio::join!(
                stop_locked(service),
                self.recover_and_join_subnet_connections(),
            );
            combine_cleanup(existing, saved)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        stop_locked(service).await
    }
    pub async fn snapshot(&self, device: &str) -> Result<DeviceMeshSnapshot> {
        let service = self.service(true)?;
        let remote = crate::service::decode_public_key(device)?;
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        let native;
        let (owner, actor, active) = {
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "mesh slot poisoned")?;
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            {
                native = slot.native.clone();
            }
            (
                slot.owner.clone(),
                slot.coordinators.get(&remote).cloned(),
                slot.coordinators.keys().map(hex::encode).collect(),
            )
        };
        let mut value = DeviceMeshSnapshot {
            device: hex::encode(remote),
            phase: DeviceMeshPhase::Idle,
            local_address: None,
            peer_address: None,
            error: None,
            active_devices: active,
            unknown_deliveries: 0,
        };
        if let Some(owner) = owner {
            match owner.caller_journal(service, false).await {
                Ok(Some(journal)) if journal.records().any(|intent| intent.device == remote) => {
                    value.phase = DeviceMeshPhase::SavedOperation
                }
                Err(error) => {
                    value.phase = DeviceMeshPhase::CleanupPending;
                    value.error = Some(error);
                }
                _ => {}
            }
        }
        if let Some(actor) = actor {
            let status = actor.status();
            value.phase = match status.phase {
                coordinator::Phase::WaitingSession => DeviceMeshPhase::WaitingSession,
                coordinator::Phase::Negotiating => DeviceMeshPhase::Negotiating,
                coordinator::Phase::NegotiatedNoNative => DeviceMeshPhase::NegotiatedNoNative,
                coordinator::Phase::Stopping => DeviceMeshPhase::Stopping,
                coordinator::Phase::Closed => DeviceMeshPhase::SavedOperation,
                coordinator::Phase::CleanupPending => DeviceMeshPhase::CleanupPending,
            };
            value.error = status
                .cleanup_error
                .or(status.operation_error)
                .or(value.error);
            if let Some(agreement) = status.agreement {
                let local_initiator = agreement.responder == remote;
                value.local_address = Some(
                    if local_initiator {
                        agreement.initiator_address
                    } else {
                        agreement.responder_address
                    }
                    .to_string(),
                );
                value.peer_address = Some(
                    if local_initiator {
                        agreement.responder_address
                    } else {
                        agreement.initiator_address
                    }
                    .to_string(),
                );
            }
        }
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if let Some(native) = native.filter(|native| native.contains_peer(remote)) {
            let status = native.status();
            value.unknown_deliveries = status.unknown_deliveries;
            value.error = status.error.or(value.error);
            value.phase = match status.phase {
                native_host::Phase::ConsentAndSetup => DeviceMeshPhase::ConsentAndSetup,
                native_host::Phase::Active if status.installed_peers.contains_key(&remote) => {
                    DeviceMeshPhase::LocalPeerInstalled
                }
                native_host::Phase::HostOwned | native_host::Phase::Active => {
                    DeviceMeshPhase::HostOwned
                }
                native_host::Phase::Stopping => DeviceMeshPhase::Stopping,
                native_host::Phase::CleanupPending => DeviceMeshPhase::CleanupPending,
                _ => value.phase,
            };
        }
        Ok(value)
    }
}
fn registration() -> AppRecord {
    AppRecord {
        id: APP.into(),
        display_name: NAME.into(),
        protocols: vec![PROTOCOL.into()],
    }
}
fn policy_changes(binding: &Binding) -> bool {
    binding.book.as_ref().is_none_or(|book| {
        !book.enabled()
            || book.address(binding.local).is_err()
            || book.address(binding.remote).is_err()
    })
}
fn owned_session(
    state: &crate::service::ServiceState,
    session: &SessionRecord,
    local: [u8; 32],
    remote: [u8; 32],
    account: &str,
) -> bool {
    session.owner_app == APP && session.protocol == PROTOCOL && session.transport == SessionTransport::Datagram
        && session.target == Target::Device { device_id: hex::encode(if local < remote { remote } else { local }) }
        && session.metadata.get("centeral.mesh.coordinator").map(String::as_str) == Some("1")
        && state.session_routes.get(&session.id).is_some_and(|routes| matches!(routes.as_slice(), [route] if route.account_public_key == account && route.device_id.as_deref() == Some(hex::encode(remote).as_str()) && route.initiated_by_local == (local < remote)))
}
impl Slot {
    fn caller_owner(&self) -> Result<Option<Arc<owner::Owner>>> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?
            .owner
            .clone())
    }
    fn caller_epoch(&self) -> Result<u64> {
        let slot = self.inner.lock().map_err(|_| "mesh slot poisoned")?;
        if slot.stopped {
            return Err("Mesh Provider is stopping".into());
        }
        Ok(slot.caller_epoch)
    }
    fn check_caller_epoch(&self, expected: u64) -> Result<()> {
        if self.caller_epoch()? != expected {
            return Err("Mesh action cancelled; saved state retained".into());
        }
        Ok(())
    }
    fn request_caller_stop(&self) -> Result<u64> {
        self.advance_caller_stop(None)
    }
    fn request_caller_stop_if(&self, epoch: u64) -> Result<u64> {
        self.advance_caller_stop(Some(epoch))
    }
    fn advance_caller_stop(&self, expected: Option<u64>) -> Result<u64> {
        let mut slot = self.inner.lock().map_err(|_| "mesh slot poisoned")?;
        if expected.is_some_and(|epoch| slot.stopped || slot.caller_epoch != epoch) {
            return Err("Mesh review was cancelled before policy drain".into());
        }
        if let Some(platform) = &slot.platform {
            platform.request_stop();
        }
        slot.subnets.clear();
        // Close first even if the control generation is exhausted.
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if let Some(native) = &slot.native {
            native.request_stop();
        }
        for coordinator in slot.coordinators.values() {
            coordinator.request_stop();
        }
        slot.caller_epoch = slot
            .caller_epoch
            .checked_add(1)
            .ok_or("Mesh caller epoch exhausted")?;
        Ok(slot.caller_epoch)
    }
}

/// Exact create-or-keep under the same registration serialization as ordinary SDK
/// registration/unregister. No compare-then-unconditional-replacement race.
async fn register_reviewed(service: &CenteralService, expected: Option<&AppRecord>) -> Result<()> {
    use crate::service::{
        AccountRevisionRollback, AccountStateSyncChangeMask, MAX_ACCOUNT_APPS,
        prepare_account_state_revision_scoped,
    };
    let registration_guard = service.controlled.registration_gate.lock().await;
    let mut state = service.state.lock().await;
    if state.apps.iter().find(|app| app.id == APP) != expected {
        return Err("Built-in registration changed after review; no record replaced".into());
    }
    let registration = registration();
    if let Some(existing) = expected {
        if existing != &registration {
            return Err("Built-in registration differs".into());
        }
        service.tcp_v2.allow_app(APP);
        return Ok(());
    }
    if state.apps.len() >= MAX_ACCOUNT_APPS {
        return Err("Application registration limit reached".into());
    }
    let previous_len = state.apps.len();
    let mask = AccountStateSyncChangeMask {
        apps: true,
        ..Default::default()
    };
    let mut revisions = AccountRevisionRollback::snapshot(&state, mask);
    state.apps.push(registration);
    if let Err(error) = prepare_account_state_revision_scoped(&mut state, &mut revisions, mask)
        .and_then(|_| service.persist(&state))
    {
        state.apps.truncate(previous_len);
        revisions.restore(&mut state);
        return Err(error);
    }
    service.tcp_v2.allow_app(APP);
    drop(revisions);
    drop(state);
    drop(registration_guard);
    service.broadcast_current_account_state().await;
    Ok(())
}

async fn stop_locked(service: &CenteralService) -> Result<()> {
    let connections = async {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            service.mesh.stop_subnet_connections(service).await
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            Ok::<(), String>(())
        }
    };
    let (subnet, endpoint, connections) = tokio::join!(
        service.mesh.stop_subnet_packets(),
        stop_endpoint_locked(service),
        connections,
    );
    combine_cleanup(combine_cleanup(subnet, endpoint), connections)
}
fn combine_cleanup(first: Result<()>, second: Result<()>) -> Result<()> {
    match (first, second) {
        (Ok(()), result) => result,
        (Err(error), Ok(())) => Err(error),
        (Err(first), Err(second)) => Err(format!("{first}; {second}")),
    }
}
async fn stop_endpoint_locked(service: &CenteralService) -> Result<()> {
    service.mesh.stop_platform().await?;
    #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
    {
        let native = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?
            .native
            .clone();
        if let Some(native) = native {
            native.retry_cleanup()?;
        }
        service.mesh.stop_native().await?;
    }
    service.mesh.stop_coordinators(service).await?;
    let Some(owner) = service.mesh.caller_owner()? else {
        return Ok(());
    };
    if owner.status().debt.is_some() {
        owner.recover_checkpoint(service).await?;
    }
    let Some(mut journal) = owner.caller_journal(service, true).await? else {
        return Ok(());
    };
    let original = journal.clone();
    let intents = journal.records().cloned().collect::<Vec<_>>();
    // Existing local sessions may survive a Provider restart. Only exact owned routes
    // qualify; no global app/session sweep and no remote-delivery claim.
    for intent in &intents {
        if intent.terminal {
            continue;
        }
        let indexed = match service
            .handle(
                APP,
                Request::GetSessionOperation {
                    operation: intent.operation.clone(),
                },
            )
            .await
        {
            Response::SessionOperation(session) => session,
            _ => return Err("Original mesh operation query failed; journal retained".into()),
        };
        let sessions = {
            let state = service.state.lock().await;
            let local = crate::service::decode_public_key(&state.current_device_id)?;
            let account = state.local_public_key.clone();
            if let Some(session) = &indexed
                && !owned_session(&state, session, local, intent.device, &account)
            {
                return Err(
                    "Mesh operation resolved to different ownership; not closing it".into(),
                );
            }
            state
                .sessions
                .iter()
                .filter(|session| {
                    session.status != SessionStatus::Rejected
                        && owned_session(&state, session, local, intent.device, &account)
                })
                .map(|session| session.id.clone())
                .collect::<Vec<_>>()
        };
        for session_id in sessions {
            if service
                .handle(APP, Request::CloseSession { session_id })
                .await
                != Response::Applied
            {
                return Err("Local mesh session closure remains pending".into());
            }
        }
        journal.mark_terminal(intent)?;
    }
    owner
        .save_caller(service, Some(&original), &journal)
        .await?;
    if let Some((namespace, through)) = journal.retirement_prefix() {
        // Applied is the durable delayed-open fence; query None was not closure.
        if service
            .handle(
                APP,
                Request::RetireSessionOperationsThrough { namespace, through },
            )
            .await
            != Response::Applied
        {
            return Err(
                "Mesh operation retirement is unconfirmed; retry the original cleanup".into(),
            );
        }
        let old = journal.clone();
        journal.acknowledge_retirement(through)?;
        owner.save_caller(service, Some(&old), &journal).await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "caller_tests.rs"]
mod tests;
