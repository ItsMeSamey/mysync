//! Android verified-package policy. This is not desktop app-ID isolation.
//! Only a retained in-process ServiceRuntime controller can apply or dispatch it.
use super::*;
use crate::backend::admission::{Admission, AdmissionFuture, Dispatch};
use centeral_sdk::protocol::{PersistentForwardRecord, PersistentTcpForwardObservations};
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_PACKAGES: usize = 1024;
const MAX_IN_FLIGHT: usize = 8;
#[path = "local_integration_connections.rs"]
mod connections;
#[path = "local_integration_events.rs"]
mod events;
#[path = "local_integration_sharing.rs"]
mod sharing;
#[path = "local_integration_keyboard.rs"]
mod keyboard;
#[path = "local_integration_passwords.rs"]
mod passwords;
pub use passwords::PasswordsResourceWake;
#[path = "local_integration_own_data.rs"]
pub(super) mod own_data;
#[cfg(feature="android-native-specialized")]
#[path="local_integration_mobile_specialized.rs"]
mod mobile_specialized;
#[cfg(feature="android-native-specialized")]
pub use mobile_specialized::{MobileSpecializedExchange,MobileSpecializedKind,MobileSpecializedTransport,MobileFolderDemandOwner};
#[cfg(all(feature="android-native-specialized",feature="typed-keyboard-broker"))]
pub use mobile_specialized::{MobileKeyboardExchange,MobileKeyboardTransport};
#[cfg(feature="android-native-specialized")]
pub use own_data::ControlRetainedTransport;
#[cfg(all(target_os="linux",feature="desktop-native-control-file"))]
#[path="local_integration_control_file.rs"]
pub(super) mod control_file;
pub use own_data::{OwnDataExchange, OwnDataRetirement, OwnResourceWake};
#[path = "local_integration_resource_wake.rs"]
pub(super) mod resource_wake;
pub use resource_wake::{ResourceWakeSubscription, ResourceWakeListener};
#[path = "local_integration_passwords_bridge.rs"]
mod passwords_bridge;
pub use passwords_bridge::{PasswordsExchange, PasswordsLocalDialogue, PasswordsTransport};
pub(super) use keyboard::{KeyboardForwardOwner,KeyboardAdmission,Proof,KeyboardCallFence,keyboard_forward_grant,capture_keyboard_admission};
#[cfg(any(feature="typed-keyboard-broker",test))]
pub use keyboard::{KeyboardSelectionReceipt,KeyboardOfferHint,KeyboardOpenReceipt};
#[cfg(test)]
pub(super) use keyboard::{test_select_keyboard_forward,test_revoke_keyboard_forward,test_wait_keyboard_idle};
pub(super) use connections::Bindings;
pub(super) use connections::persist_session;
pub(super) use connections::retain_forward;
pub use sharing::{LocalSharingAction, LocalSharingApproval};
pub(super) use sharing::{
    check_bundle as check_sharing_bundle, check_snapshot as check_sharing_snapshot,
};
fn denied(message: &str) -> Response {
    rejected("local_integration_permission", message)
}
fn boxed_denied(message: &str) -> Box<Response> {
    Box::new(denied(message))
}
fn hex(value: &str, size: usize) -> bool {
    value.len() == size
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalPackagePrincipal {
    pub package_name: String,
    pub uid: u32,
    pub signer_sha256: Vec<String>,
}
impl LocalPackagePrincipal {
    pub(in crate::service) fn valid(&self) -> bool {
        !self.package_name.is_empty()
            && self.package_name.len() <= 255
            && !self.package_name.chars().any(char::is_control)
            && self.uid <= i32::MAX as u32
            && (1..=8).contains(&self.signer_sha256.len())
            && self.signer_sha256.iter().all(|s| hex(s, 64))
            && self.signer_sha256.windows(2).all(|w| w[0] < w[1])
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalIntegrationScope {
    ResourceRegistration,
    ResourceDiscovery,
    ManagedSyncRequests,
    AccountAdmin,
    GroupAdmin,
    DeviceAdmin,
    UseConnections,
    PublishServices,
    KeyboardSync,
    PasswordsSync,
    PasswordsLocalResume,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalConnectionRule {
    pub target: Target,
    pub protocols: Vec<String>,
    pub tunnel_ids: Vec<String>,
    pub allow_incoming: bool,
    pub allow_outgoing: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalPublicationRule {
    pub tunnel_id: String,
    pub transport: TunnelTransport,
    pub host: String,
    pub port: u16,
    pub allowed_targets: Vec<Target>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalResourceGrant {
    pub resource_id: String,
    pub expected_public_key: String,
    pub read: bool,
    pub write: bool,
    pub share: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPolicyStatus {
    Active,
    Revoked,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalIntegrationPolicy {
    pub schema_version: u16,
    pub package_name: String,
    pub uid: u32,
    pub signer_sha256: Vec<String>,
    pub account_id: String,
    pub revision: u64,
    pub status: LocalPolicyStatus,
    pub scopes: BTreeSet<LocalIntegrationScope>,
    pub resources: Vec<LocalResourceGrant>,
    #[serde(default)]
    pub connection_rules: Vec<LocalConnectionRule>,
    #[serde(default)]
    pub publication_rules: Vec<LocalPublicationRule>,
    #[serde(default)]
    pub sharing_approvals: Vec<LocalSharingApproval>,
}
impl LocalIntegrationPolicy {
    pub fn principal(&self) -> LocalPackagePrincipal {
        LocalPackagePrincipal {
            package_name: self.package_name.clone(),
            uid: self.uid,
            signer_sha256: self.signer_sha256.clone(),
        }
    }
    pub fn validate(&self) -> Result<(), Box<Response>> {
        if !(1..=3).contains(&self.schema_version)
            || !self.principal().valid()
            || !hex(&self.account_id, 64)
            || self.revision == 0
            || self.revision > i64::MAX as u64
            || self.resources.len() > 4096
            || self.connection_rules.len() > 128
            || self.publication_rules.len() > 128
            || (self.schema_version == 1
                && (!self.connection_rules.is_empty()
                    || !self.publication_rules.is_empty()
                    || self.scopes.contains(&LocalIntegrationScope::UseConnections)
                    || self
                        .scopes
                        .contains(&LocalIntegrationScope::PublishServices)))
            || (self.status == LocalPolicyStatus::Revoked
                && (!self.scopes.is_empty()
                    || !self.resources.is_empty()
                    || !self.connection_rules.is_empty()
                    || !self.publication_rules.is_empty()
                    || !self.sharing_approvals.is_empty()))
        {
            return Err(boxed_denied("Invalid package policy"));
        }
        sharing::validate(self)?;
        if self.scopes.contains(&LocalIntegrationScope::KeyboardSync)
            && !keyboard::valid_policy(self)
        {
            return Err(boxed_denied("Invalid typed keyboard policy"));
        }
        if (passwords::scoped(self) && !passwords::valid_policy(self))
            || (!passwords::scoped(self) && passwords::has_review_marker(self))
            || (passwords::requires_typed_package(&self.package_name)
                && self.status == LocalPolicyStatus::Active && !passwords::scoped(self))
        {
            return Err(boxed_denied("Invalid typed passwords policy"));
        }
        let mut ids = BTreeSet::new();
        for r in &self.resources {
            if !centeral_sdk::protocol::validate_resource_id(&r.resource_id)
                || !hex(&r.expected_public_key, 64)
                || !(r.read || r.write || r.share)
                || !ids.insert(&r.resource_id)
            {
                return Err(boxed_denied("Invalid resource grant"));
            }
        }
        for (index, rule) in self.connection_rules.iter().enumerate() {
            if !valid_policy_target(&rule.target)
                || !(rule.allow_incoming || rule.allow_outgoing)
                || rule.protocols.len() > 64
                || rule.tunnel_ids.len() > 64
                || (rule.protocols.is_empty() && rule.tunnel_ids.is_empty())
                || (rule.allow_incoming && rule.protocols.is_empty())
                || self.connection_rules[..index].contains(rule)
                || rule.protocols.iter().collect::<BTreeSet<_>>().len() != rule.protocols.len()
                || rule.tunnel_ids.iter().collect::<BTreeSet<_>>().len() != rule.tunnel_ids.len()
                || rule.protocols.iter().any(|p| !validate_protocol(p))
                || rule.tunnel_ids.iter().any(|p| !validate_resource_id(p))
            {
                return Err(boxed_denied("Invalid connection rule"));
            }
        }
        let mut publications = BTreeSet::new();
        for rule in &self.publication_rules {
            if !publications.insert(&rule.tunnel_id)
                || !validate_resource_id(&rule.tunnel_id)
                || rule.host.trim().is_empty()
                || rule.host.len() > 255
                || rule.host.chars().any(char::is_control)
                || rule.port == 0
                || rule.allowed_targets.len() > 128
                || rule.allowed_targets.iter().enumerate().any(|(index, t)| {
                    !valid_publication_target(t) || rule.allowed_targets[..index].contains(t)
                })
            {
                return Err(boxed_denied("Invalid publication rule"));
            }
        }
        Ok(())
    }
}
fn valid_policy_target(target: &Target) -> bool {
    match target {
        Target::Account { public_key } => hex(public_key, 64),
        Target::AccountDevice {
            public_key,
            device_id,
        } => hex(public_key, 64) && hex(device_id, 64),
        Target::Device { device_id } => hex(device_id, 64),
        Target::Group { group_id } => validate_resource_id(group_id),
    }
}
fn valid_publication_target(target: &Target) -> bool {
    match target {
        Target::Device { .. } => false,
        Target::Group { group_id } => validate_resource_id(group_id),
        other => valid_policy_target(other),
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalPackageAuthorization {
    pub principal: LocalPackagePrincipal,
    pub policy: Option<LocalIntegrationPolicy>,
}
pub(super) struct Owner {
    policy: LocalIntegrationPolicy,
    open: AtomicBool,
    event_closed: Notify,
    #[cfg(test)]
    event_wait_registered: Notify,
    #[cfg(test)]
    event_wait_armed: Notify,
    #[cfg(test)]
    event_binding_snapshots: std::sync::atomic::AtomicUsize,
    tasks: OwnedServiceTasks,
    slots: Arc<tokio::sync::Semaphore>,
    debt: StdMutex<Vec<String>>,
    keyboard_offers: StdMutex<keyboard::Offers>,
    keyboard_slot: Option<Arc<tokio::sync::Semaphore>>,
    keyboard_closed: Option<watch::Sender<bool>>,
    keyboard_offer_version:Option<watch::Sender<u64>>,
}
impl Owner {
    fn new(policy: LocalIntegrationPolicy) -> Self {
        let keyboard=policy.scopes.contains(&LocalIntegrationScope::KeyboardSync);
        Self {
            open: AtomicBool::new(policy.status == LocalPolicyStatus::Active),
            event_closed: Notify::new(),
            #[cfg(test)]
            event_wait_registered: Notify::new(),
            #[cfg(test)]
            event_wait_armed: Notify::new(),
            #[cfg(test)]
            event_binding_snapshots: std::sync::atomic::AtomicUsize::new(0),
            policy,
            tasks: OwnedServiceTasks::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT)),
            debt: StdMutex::new(Vec::new()),
            keyboard_offers: StdMutex::new(keyboard::Offers::default()),
            keyboard_slot:keyboard.then(||Arc::new(tokio::sync::Semaphore::new(1))),
            keyboard_closed:keyboard.then(||watch::channel(false).0),
            keyboard_offer_version:keyboard.then(||watch::channel(0).0),
        }
    }
    fn close(&self) {
        // Exact original owner retirement wakes reviewed event waits once.
        // Waiters register before checking open; closed owners never reopen.
        if self.open.swap(false, Ordering::AcqRel) {
            self.event_closed.notify_waiters();
        }
        if let Some(closed)=&self.keyboard_closed{closed.send_replace(true);}
        // Poison still means closed admission; discard any unconsumed proof.
        self.keyboard_offers.lock().unwrap_or_else(|p|p.into_inner()).retire();
    }
}
struct Slot {
    applied: Arc<Owner>,
    pending: Option<LocalIntegrationPolicy>,
}
pub(super) struct Runtime {
    closed: AtomicBool,
    account_events_changed: Notify,
    controls: Mutex<()>,
    packages: StdMutex<BTreeMap<(String, String), Slot>>,
    cleanup: OwnedServiceTasks,
    cleanup_slots: Arc<tokio::sync::Semaphore>,
    cleanup_debt: AtomicBool,
    keyboard_selection: StdMutex<keyboard::Selection>,
    pub(super) resource_wake: resource_wake::Registry,
}
impl Runtime {
    pub(super) fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            account_events_changed: Notify::new(),
            controls: Mutex::new(()),
            packages: StdMutex::new(BTreeMap::new()),
            cleanup: OwnedServiceTasks::default(),
            cleanup_slots: Arc::new(tokio::sync::Semaphore::new(MAX_IN_FLIGHT)),
            cleanup_debt: AtomicBool::new(false),
            keyboard_selection: StdMutex::new(keyboard::Selection::default()),
            resource_wake: resource_wake::Registry::new(),
        }
    }
    pub(super) fn admission_closed(&self)->bool{self.closed.load(Ordering::Acquire)}
    /// Original committed account transition only; callers capture and
    /// compare the exact volatile generation, never just account equality.
    pub(super) fn notify_account_event_transition(&self){
        self.account_events_changed.notify_waiters();
    }
    pub(super) fn close_admission(&self) {
        self.closed.store(true, Ordering::Release);
        self.resource_wake.close();
        self.keyboard_selection.lock().unwrap_or_else(|p|p.into_inner()).retire();
        // Poison is still closed admission. Retain the exact existing owner
        // Arcs long enough to notify their waiters; never mint new authority.
        let slots=self.packages.lock().unwrap_or_else(|poisoned|poisoned.into_inner());
        for slot in slots.values() {
            slot.applied.close();
        }
    }
    pub(super) async fn shutdown(&self) -> Result<(), String> {
        self.close_admission();
        let _control = self.controls.lock().await;
        let owners: Vec<_> = self
            .packages
            .lock()
            .map_err(|_| "Package policy ownership poisoned")?
            .values()
            .map(|s| s.applied.clone())
            .collect();
        let mut unresolved = false;
        for owner in owners {
            owner.tasks.join().await;
            unresolved |= owner.debt.lock().map_or(true, |debt| !debt.is_empty());
        }
        self.cleanup.join().await;
        if unresolved || self.cleanup_debt.load(Ordering::Acquire) {
            return Err(
                "Package workers joined with retained incomplete request or cleanup outcomes"
                    .into(),
            );
        }
        Ok(())
    }
    async fn apply(
        &self,
        service: &CenteralService,
        policy: LocalIntegrationPolicy,
    ) -> Result<u64, Box<Response>> {
        policy.validate()?;
        if self.closed.load(Ordering::Acquire) {
            return Err(boxed_denied("Provider package admission is closed"));
        }
        let state = service.state.lock().await;
        if state.local_public_key != policy.account_id {
            return Err(boxed_denied("Package policy account changed"));
        }
        let typed_state = if policy.scopes.contains(&LocalIntegrationScope::PasswordsSync) {
            passwords::validate_policy_review_locked(service, &state, &policy)
                .map_err(|_| boxed_denied("Passwords review changed"))?;
            Some(state)
        } else { drop(state); None };
        let key = (policy.account_id.clone(), policy.package_name.clone());
        let previous = {
            let mut slots = self
                .packages
                .lock()
                .map_err(|_| boxed_denied("Package policy ownership poisoned"))?;
            if let Some(slot) = slots.get_mut(&key) {
                if let Some(pending) = &slot.pending {
                    if policy.revision < pending.revision {
                        return Err(boxed_denied("Package policy was superseded"));
                    }
                    if policy.revision == pending.revision && pending != &policy {
                        return Err(boxed_denied("Pending policy revision was rebound"));
                    }
                    if policy.revision > pending.revision {
                        slot.pending = Some(policy.clone());
                    }
                } else if policy.revision == slot.applied.policy.revision {
                    if policy != slot.applied.policy {
                        return Err(boxed_denied("Policy revision was rebound"));
                    }
                    return Ok(policy.revision);
                } else if policy.revision < slot.applied.policy.revision {
                    return Err(boxed_denied("Stale package policy"));
                } else {
                    slot.pending = Some(policy.clone());
                }
                slot.applied.close();
                Some(slot.applied.clone())
            } else {
                if slots.len() >= MAX_PACKAGES {
                    return Err(boxed_denied("Package policy capacity reached"));
                }
                let owner = Arc::new(Owner::new(policy.clone()));
                owner.close();
                slots.insert(
                    key.clone(),
                    Slot {
                        applied: owner.clone(),
                        pending: Some(policy.clone()),
                    },
                );
                Some(owner)
            }
        };
        drop(typed_state);
        // Announce and close admission BEFORE waiting for a previous Apply. A newer
        // persisted revoke cannot be reopened by an older completion's late ACK.
        let _control = self.controls.lock().await;
        if let Some(previous) = previous {
            // No abort: operations that reached storage remain owned until real completion.
            previous.tasks.join().await;
            if !previous
                .debt
                .lock()
                .map_err(|_| boxed_denied("Package completion debt poisoned"))?
                .is_empty()
            {
                return Err(boxed_denied("Package cleanup remains unresolved"));
            }
            if previous.policy != policy {
                connections::settle_policy(
                    service,
                    &previous.policy.principal(),
                    &previous.policy.account_id,
                )
                .await?;
            }
            let state = service.state.lock().await;
            if state.local_public_key != policy.account_id || self.closed.load(Ordering::Acquire) {
                return Err(boxed_denied("Original Provider closed before policy acknowledgment"));
            }
            // A roster/registration/resource can change while old tasks
            // drain. For this dedicated scope keep exact State through
            // final slot commitment; never widen a stale reviewed policy.
            let typed_state = if policy.scopes.contains(&LocalIntegrationScope::PasswordsSync) {
                passwords::validate_policy_review_locked(service, &state, &policy)
                    .map_err(|_| boxed_denied("Passwords review changed while draining"))?;
                Some(state)
            } else { drop(state); None };
            let mut slots = self
                .packages
                .lock()
                .map_err(|_| boxed_denied("Package policy ownership poisoned"))?;
            let slot = slots
                .get_mut(&key)
                .ok_or_else(|| boxed_denied("Pending policy disappeared"))?;
            if slot.pending.as_ref() != Some(&policy) {
                return Err(boxed_denied("Package policy was superseded while draining"));
            }
            slot.applied = Arc::new(Owner::new(policy.clone()));
            slot.pending = None;
            drop(slots);
            drop(typed_state);
        }
        Ok(policy.revision)
    }
    // Optional diagnostics never wait for, restore, or widen a package grant.
    fn observation_owner(
        &self,
        account: &str,
        authorization: &LocalPackageAuthorization,
    ) -> Option<Arc<Owner>> {
        let policy = authorization.policy.as_ref()?;
        if self.closed.load(Ordering::Acquire)
            || !authorization.principal.valid()
            || policy.account_id != account
            || policy.principal() != authorization.principal
            || policy.status != LocalPolicyStatus::Active
            || !policy
                .scopes
                .contains(&LocalIntegrationScope::UseConnections)
        {
            return None;
        }
        let slots = self.packages.try_lock().ok()?;
        let slot = slots.get(&(account.into(), authorization.principal.package_name.clone()))?;
        (slot.pending.is_none()
            && slot.applied.policy == *policy
            && slot.applied.open.load(Ordering::Acquire))
        .then(|| slot.applied.clone())
    }

    fn admission(
        &self,
        account: &str,
        authorization: &LocalPackageAuthorization,
    ) -> Result<Arc<Owner>, Box<Response>> {
        if self.closed.load(Ordering::Acquire) || !authorization.principal.valid() {
            return Err(boxed_denied("Package admission is closed or invalid"));
        }
        let policy = authorization
            .policy
            .as_ref()
            .ok_or_else(|| boxed_denied("Package permission review is required"))?;
        policy.validate()?;
        if policy.account_id != account || policy.principal() != authorization.principal {
            return Err(boxed_denied("Package policy principal or account changed"));
        }
        let slots = self
            .packages
            .lock()
            .map_err(|_| boxed_denied("Package policy ownership poisoned"))?;
        let slot = slots
            .get(&(account.into(), authorization.principal.package_name.clone()))
            .ok_or_else(|| boxed_denied("Policy has not been applied to this Provider"))?;
        if slot.pending.is_some()
            || slot.applied.policy != *policy
            || !slot.applied.open.load(Ordering::Acquire)
        {
            return Err(boxed_denied("Policy is revoked, pending, or stale"));
        }
        Ok(slot.applied.clone())
    }
}
// Consume only the reserved keyboard topic after the platform owner enables
// the typed ingress. No generic event persistence/fallback after retirement.
pub(super) fn route_keyboard_message(service:&CenteralService,state:&ServiceState,peer:[u8;32],
    app:&str,target:&Target,protocol:&str,payload:&[u8]) -> bool {
    keyboard::route_message(service,state,peer,app,target,protocol,payload)
}
#[derive(Clone)]
struct ClosedObservation {
    owner: Arc<Owner>,
    operation_id: centeral_sdk::protocol::SessionOperationId,
    forward: PersistentForwardRecord,
    data: PersistentTcpForwardObservations,
}
struct PackageResponse {
    response: Response,
    observation: Option<ClosedObservation>,
}
impl From<Response> for PackageResponse {
    fn from(response: Response) -> Self {
        Self {
            response,
            observation: None,
        }
    }
}

// A cleanup grant is not observation authority. Recheck the ORIGINAL current
// grant after Close/join, without a policy restore, query, await or blocking lock.
fn close_observation_json(
    service: &CenteralService,
    observed: ClosedObservation,
) -> Option<serde_json::Value> {
    let runtime = &service.local_integrations;
    if runtime.closed.load(Ordering::Acquire) || !observed.owner.open.load(Ordering::Acquire) {
        return None;
    }
    let policy = &observed.owner.policy;
    let slots = runtime.packages.try_lock().ok()?;
    let slot = slots.get(&(policy.account_id.clone(), policy.package_name.clone()))?;
    if slot.pending.is_some()
        || !Arc::ptr_eq(&slot.applied, &observed.owner)
        || !slot.applied.open.load(Ordering::Acquire)
        || policy.status != LocalPolicyStatus::Active
        || !policy
            .scopes
            .contains(&LocalIntegrationScope::UseConnections)
    {
        return None;
    }
    let state = service.state.try_lock().ok()?;
    if !state.apps.iter().any(|app| app.id == policy.package_name)
        || observed.data.account_public_key != policy.account_id
        || observed.data.provider_instance != service.persistent_forward_instance
        || observed.data.forward_id != observed.forward.id
        || state
            .local_package_bindings
            .persistent_operations
            .get(&policy.package_name)
            .and_then(|rows| rows.get(&observed.operation_id.namespace))
            != Some(&policy.principal())
        || !state
            .persistent_forward_operations
            .get(&policy.package_name)
            .and_then(|rows| rows.get(&observed.operation_id.namespace))
            .filter(|namespace| {
                namespace.account_public_key == policy.account_id
                    && observed.operation_id.sequence > namespace.retired_through
            })
            .and_then(|namespace| namespace.operations.get(&observed.operation_id.sequence))
            .is_some_and(|operation| {
                operation.matches_close_observation(
                    &policy.account_id,
                    &service.persistent_forward_instance,
                    &observed.forward,
                )
            })
        || !connections::observations_allowed(&state, policy, &observed.forward)
    {
        return None;
    }
    // Bounded immutable evidence is outside result/data, never in a durable
    // terminal receipt. A later Close replay has no snapshot to reconstruct.
    Some(serde_json::json!({"schema_version":1,"status":"available",
        "operation_id":observed.operation_id,"data":observed.data}))
}

struct Completion {
    owner: Arc<Owner>,
    finished: bool,
}
impl Drop for Completion {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(mut debt) = self.owner.debt.lock() {
                debt.push("Package request interrupted before actual completion".into());
            }
            self.owner.close();
        }
    }
}

#[derive(Clone)]
pub struct LocalIntegrationController {
    runtime: ServiceRuntime,
}
impl ServiceRuntime {
    pub fn local_integration_controller(&self) -> LocalIntegrationController {
        LocalIntegrationController {
            runtime: self.clone(),
        }
    }
}
impl LocalIntegrationController {

    /// Additional typed-package bootstrap fence before Android can call the
    /// ordinary account-private native path. Existing bootstrap shape and
    /// permission checks remain required for all other packages.
    pub fn permits_package_bootstrap(package: &str, request: &Request) -> bool {
        if passwords::reserved_wire_namespace(package) { return false; }
        if passwords::requires_typed_package(package) {
            return matches!(request, Request::Ping | Request::GetIdentity
                | Request::ListDevices | Request::ListAppDataDevices);
        }
        true
    }
    /// A retained Binder/controller capability, never a generic SDK grant.
    /// The platform retains the actual Binder death fence and caller identity.
    pub async fn open_native_folder_session(
        &self,
        account: String,
        authorization: LocalPackageAuthorization,
        context: centeral_sdk::native_folder_session::NativeFolderSessionContext,
    ) -> centeral_sdk::Result<
        Box<dyn centeral_sdk::native_folder_session::NativeFolderSessionHandler>,
    > {
        if passwords::requires_typed_package(&authorization.principal.package_name) {
            return Err(centeral_sdk::Error::Protocol("Passwords package requires typed admission".into()));
        }
        if passwords::requires_typed_package(&authorization.principal.package_name) {
            return Err(centeral_sdk::Error::Protocol("Passwords package requires typed admission".into()));
        }
        let service = self
            .service(false)
            .map_err(|_| {
                centeral_sdk::Error::Protocol("original package Provider unavailable".into())
            })?
            .clone();
        if account != context.account_public_key {
            return Err(centeral_sdk::Error::Protocol(
                "package account changed".into(),
            ));
        }
        let owner = service
            .local_integrations
            .admission(&account, &authorization)
            .map_err(|_| {
                centeral_sdk::Error::Protocol("original package admission unavailable".into())
            })?;
        let app = owner.policy.package_name.clone();
        let dispatcher = Arc::new(NativePackageDispatch {
            service: service.clone(),
            account,
            owner,
        });
        service
            .open_native_execution_session_with_package(&app, context, Some(dispatcher))
            .await
    }
    fn service(&self, cleanup: bool) -> Result<&CenteralService, Box<Response>> {
        if self.runtime.retirement.status() == RetirementStatus::Closed
            || (!cleanup && self.runtime.retirement.status() != RetirementStatus::Active)
        {
            return Err(boxed_denied("Original Provider is closed"));
        }
        self.runtime
            .tasks
            .local_integration_service
            .as_ref()
            .ok_or_else(|| boxed_denied("Package admission controller is unavailable"))
    }
    pub async fn apply(&self, policy: LocalIntegrationPolicy) -> Result<u64, Box<Response>> {
        let service = self.service(false)?;
        service.local_integrations.apply(service, policy).await
    }
    #[cfg(any(feature="typed-keyboard-broker",test))]
    pub async fn select_keyboard(&self,account:String,authorization:LocalPackageAuthorization,attempt:u64)->Result<KeyboardSelectionReceipt,String>{
        let service=self.service(false).map_err(|_|"original Provider unavailable")?;
        keyboard::select_reviewed_owner(service,&account,authorization,attempt).await
    }
    #[cfg(any(feature="typed-keyboard-broker",test))]
    pub fn retire_keyboard(&self,account:&str,principal:&LocalPackagePrincipal,lease:u64)->Result<(),String>{
        let service=self.service(true).map_err(|_|"original Provider unavailable")?;
        keyboard::retire_selected_owner(service,account,principal,lease)
    }
    #[cfg(any(feature="typed-keyboard-broker",test))]
    pub fn abandon_keyboard_attempt(&self,account:&str,principal:&LocalPackagePrincipal,revision:u64,attempt:u64)->Result<(),String>{
        let service=self.service(true).map_err(|_|"original Provider unavailable")?;
        keyboard::abandon_selection_attempt(service,account,principal,revision,attempt)
    }
    #[cfg(any(feature="typed-keyboard-broker",test))]
    pub async fn keyboard_offer_hint(&self,account:String,principal:LocalPackagePrincipal,revision:u64,lease:u64,after:u64)->Result<KeyboardOfferHint,String>{
        let service=self.service(false).map_err(|_|"original Provider unavailable")?;
        keyboard::wait_offer_hint(service,KeyboardCallFence{account,principal,revision,lease},after).await
    }
    #[cfg(any(feature="typed-keyboard-broker",test))]
    pub async fn keyboard_wake(&self,account:String,principal:LocalPackagePrincipal,revision:u64,lease:u64)->Result<(),String>{
        let service=self.service(false).map_err(|_|"original Provider unavailable")?;
        service.wake_keyboard_forward_for(KeyboardCallFence{account,principal,revision,lease}).await
    }
    #[cfg(any(feature="typed-keyboard-broker",test))]
    pub async fn keyboard_open(&self,account:String,principal:LocalPackagePrincipal,revision:u64,lease:u64)->Result<KeyboardOpenReceipt,String>{
        let service=self.service(false).map_err(|_|"original Provider unavailable")?;
        let result=service.open_keyboard_forward_for(KeyboardCallFence{account,principal,revision,lease}).await?;
        // Proof is returned only to the verified in-process JNI/Binder bridge.
        // DTO has no Debug and is never part of generic serializable Response.
        let proof=std::str::from_utf8(result.proof.as_ascii()).map_err(|_|"keyboard proof unavailable")?.to_owned();
        Ok(KeyboardOpenReceipt{port:result.port,proof})
    }
    pub async fn request(
        &self,
        account: String,
        authorization: LocalPackageAuthorization,
        request: Request,
    ) -> serde_json::Value {
        if passwords::requires_typed_package(&authorization.principal.package_name) {
            return serde_json::to_value(denied("Passwords package requires typed admission"))
                .unwrap_or_else(|_| serde_json::json!({"result":"error","data":{"code":"local_integration_serialization","message":"Package response serialization failed"}}));
        }
        let approved_query = if let Ok(service) = self.service(false) {
            if let Ok(owner) = service
                .local_integrations
                .admission(&account, &authorization)
            {
                connections::full_query(service, &owner.policy, &request).await
            } else {
                false
            }
        } else {
            false
        };
        let cleanup = is_cleanup(&request) && !approved_query;
        let observed_close = matches!(&request, Request::ClosePersistentTcpForwardOperation { .. });
        // Borrow only this controller's retained service. Ordinary request
        // admission below still checks retirement; optional evidence must not
        // add another blocking watch borrow after Close has completed.
        let observation_service = if observed_close {
            self.runtime.tasks.local_integration_service.as_ref()
        } else {
            None
        };
        let observation_owner = observation_service.and_then(|service| {
            service
                .local_integrations
                .observation_owner(&account, &authorization)
        });
        let returned = self
            .request_inner(account, authorization, request, cleanup, observation_owner)
            .await;
        let mut response = if cleanup {
            cleanup_response(returned.response)
        } else {
            serde_json::to_value(returned.response).unwrap_or_else(|_|serde_json::json!({"result":"error","data":{"code":"local_integration_serialization","message":"Package response serialization failed"}}))
        };
        if observed_close {
            let sidecar = returned
                .observation
                .and_then(|observed| {
                    observation_service
                        .and_then(|service| close_observation_json(service, observed))
                })
                .unwrap_or_else(|| serde_json::json!({"schema_version":1,"status":"unavailable"}));
            if let Some(object) = response.as_object_mut() {
                object.insert("persistent_tcp_observations".into(), sidecar);
            }
        }
        response
    }
    async fn request_inner(
        &self,
        account: String,
        authorization: LocalPackageAuthorization,
        request: Request,
        cleanup: bool,
        observation_owner: Option<Arc<Owner>>,
    ) -> PackageResponse {
        if passwords::requires_typed_package(&authorization.principal.package_name) {
            return denied("Passwords package requires typed admission").into();
        }
        if !authorization.principal.valid() || !hex(&account, 64) {
            return denied("Invalid package request owner").into();
        }
        let service = match self.service(cleanup) {
            Ok(s) => s.clone(),
            Err(e) => return (*e).into(),
        };
        if service.local_integrations.closed.load(Ordering::Acquire) {
            return denied("Provider package admission is closed").into();
        }
        if cleanup {
            return if observation_owner.is_some() {
                cleanup_request_observed(
                    service,
                    account,
                    authorization.principal,
                    request,
                    observation_owner,
                )
                .await
            } else {
                cleanup_request(service, account, authorization.principal, request)
                    .await
                    .into()
            };
        }
        let owner = match service
            .local_integrations
            .admission(&account, &authorization)
        {
            Ok(o) => o,
            Err(e) => return (*e).into(),
        };
        let slot = match owner.slots.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => return denied("Package request backpressure").into(),
        };
        let (send, receive) = tokio::sync::oneshot::channel();
        let task_owner = owner.clone();
        if !owner.tasks.spawn(async move {
            let _slot = slot;
            let mut completion = Completion {
                owner: task_owner.clone(),
                finished: false,
            };
            let result = dispatch(service, account, task_owner, request).await;
            completion.finished = true;
            let _ = send.send(result);
        }) {
            return denied("Package request admission closed").into();
        }
        receive
            .await
            .unwrap_or_else(|_| {
                denied("Package request outcome is unknown; cleanup remains retained")
            })
            .into()
    }
}
#[derive(Clone, Copy)]
enum Access {
    Read,
    Write,
    Share,
}
fn require_scope(
    policy: &LocalIntegrationPolicy,
    scope: LocalIntegrationScope,
) -> Result<(), Box<Response>> {
    if policy.scopes.contains(&scope) {
        Ok(())
    } else {
        Err(boxed_denied("Package scope is not approved"))
    }
}
fn resource_grant<'a>(
    policy: &'a LocalIntegrationPolicy,
    id: &str,
    access: Access,
) -> Result<&'a LocalResourceGrant, Box<Response>> {
    let grant = policy
        .resources
        .iter()
        .find(|r| r.resource_id == id)
        .ok_or_else(|| boxed_denied("Resource is not approved"))?;
    if !match access {
        Access::Read => grant.read,
        Access::Write => grant.write,
        Access::Share => grant.share,
    } {
        return Err(boxed_denied("Resource operation is not approved"));
    }
    Ok(grant)
}
fn current_resource(
    state: &ServiceState,
    app: &str,
    grant: &LocalResourceGrant,
) -> Result<ResourceRecord, Box<Response>> {
    state
        .resources
        .iter()
        .find(|r| {
            r.key.app_id == app
                && r.key.resource_id == grant.resource_id
                && r.public_key == grant.expected_public_key
        })
        .cloned()
        .ok_or_else(|| boxed_denied("Reviewed resource is missing or its public key changed"))
}
fn classify(
    policy: &LocalIntegrationPolicy,
    request: &Request,
) -> Result<Vec<(String, Access)>, Box<Response>> {
    if policy.scopes.contains(&LocalIntegrationScope::KeyboardSync) {
        return Err(boxed_denied("Keyboard synchronization requires typed admission"));
    }
    if passwords::scoped(policy) || passwords::requires_typed_package(&policy.package_name) {
        return Err(boxed_denied("Passwords synchronization requires typed admission"));
    }
    if let Some(approval) = sharing::classify(policy, request) {
        approval?;
        return Ok(Vec::new());
    }
    use LocalIntegrationScope as S;
    use Request::*;
    let resources = match request {
        RegisterApp(_)
            if policy.scopes.contains(&S::UseConnections)
                || policy.scopes.contains(&S::PublishServices) =>
        {
            vec![]
        }
        RegisterApp(_) | RegisterResource(_) => {
            require_scope(policy, S::ResourceRegistration)?;
            vec![]
        }
        ListResources => {
            require_scope(policy, S::ResourceDiscovery)?;
            vec![]
        }
        RequestManagedFolderSync { .. }
        | ListManagedFolderSync
        | GetManagedFolderSync { .. }
        | CancelManagedFolderSync { .. } => {
            require_scope(policy, S::ManagedSyncRequests)?;
            vec![]
        }
        ListPeople | ListGroups | ListDevices
            if policy.scopes.contains(&S::UseConnections)
                || policy.scopes.contains(&S::PublishServices) =>
        {
            vec![]
        }
        GetConnectionPolicy
        | SetConnectionPolicy { .. }
        | ListPeople
        | ListConnectionRequests
        | Connect { .. }
        | RespondToConnection { .. }
        | Disconnect { .. } => {
            require_scope(policy, S::AccountAdmin)?;
            vec![]
        }
        ListTunnels
            if policy.scopes.contains(&S::UseConnections)
                || policy.scopes.contains(&S::PublishServices) =>
        {
            vec![]
        }
        ListGroups
        | GetGroupAccessSnapshot { .. }
        | CreateGroup { .. }
        | DeleteGroup { .. }
        | AddGroupMember { .. }
        | RemoveGroupMember { .. }
        | SetGroupRole { .. } => {
            require_scope(policy, S::GroupAdmin)?;
            vec![]
        }
        ListDevices
        | CreateDeviceInvite { .. }
        | RespondToDevicePairing { .. }
        | ListDevicePairingReviews { .. }
        | CreateDeviceInviteExact { .. }
        | RespondToDevicePairingExact { .. }
        | RenameDevice { .. }
        | RevokeDevice { .. } => {
            require_scope(policy, S::DeviceAdmin)?;
            vec![]
        }
        // Dedicated enrollment Handler checks original active grant, exact
        // role and peer. Never use legacy prepare/namespace preclaim.
        EnrollmentControlV1 { .. } | OwnedRecordV1 { .. } => vec![],
        GetSessionOperation { .. }
        | GetPersistentTcpForwardOperation { .. }
        | GetPersistentForwardOperation { .. }
        | ListPersistentTcpForwards => {
            require_scope(policy, S::UseConnections)?;
            vec![]
        }
        // A package's local resource grant is not remote live-folder authority.
        // Platform attachment/worker ownership is not exposed through Binder yet.
        BeginFolderRead(_) | FolderReadOutput(_) | GetFolderRead(_) | CloseFolderRead(_)
        | RetireFolderReads(_) | WriteOwnAccountFolderIfCurrent{..} | CloseOwnAccountFolderIfCurrent{..}
        | CheckOwnAccountFolderReadIfCurrent{..} | WriteOwnAccountFolderReadIfCurrent{..} => {
            return Err(boxed_denied(
                "Live-folder operations are not admitted for this package",
            ));
        }
        request if connections::is_connection_request(request) => vec![],
        GetResourceAccess { resource_id, .. }
        | KvGet { resource_id, .. }
        | KvGetRange { resource_id, .. }
        | KvGetSnapshotRange { resource_id, .. }
        | LogRead { resource_id, .. }
        | FileGet { resource_id, .. }
        | FileGetRange { resource_id, .. }
        | FileList { resource_id, .. } => vec![(resource_id.clone(), Access::Read)],
        KvPut { resource_id, .. }
        | KvDelete { resource_id, .. }
        | LogAppend { resource_id, .. }
        | FilePut { resource_id, .. }
        | FileDelete { resource_id, .. } => vec![(resource_id.clone(), Access::Write)],
        ShareResource { resource_id, .. }
        | UnshareResource { resource_id, .. }
        | ShareResourceIfCurrent { resource_id, .. }
        | UnshareResourceIfCurrent { resource_id, .. } => {
            require_scope(policy, S::GroupAdmin)?;
            vec![(resource_id.clone(), Access::Share)]
        }
        ShareResourcesIfCurrent { resources, .. } | UnshareResourcesIfCurrent { resources, .. } => {
            require_scope(policy, S::GroupAdmin)?;
            resources
                .iter()
                .map(|r| (r.resource_id.clone(), Access::Share))
                .collect()
        }
        ListFolderUploadOffers { .. }|ListAndroidUploadOnlyOffers{..}|OpenAndroidUploadOnlySelected{..} => {
            return Err(boxed_denied("This package operation is not admitted"));
        }
        _ => return Err(boxed_denied("This package operation is not admitted")),
    };
    for (id, access) in &resources {
        resource_grant(policy, id, *access)?;
    }
    Ok(resources)
}
struct ResourceAdmission {
    state: Arc<Mutex<ServiceState>>,
    owner: Arc<Owner>,
    account: String,
    expected: Vec<(ResourceRecord, PathBuf)>,
    native: Option<super::native_folder_sessions::RequestOwner>,
}
impl Admission for ResourceAdmission {
    fn admit<'a>(&'a self, dispatch: &'a Dispatch) -> AdmissionFuture<'a> {
        Box::pin(async move {
            let guard = self.state.clone().lock_owned().await;
            if !self.owner.open.load(Ordering::Acquire)
                || guard.local_public_key != self.account
                || self
                    .native
                    .as_ref()
                    .is_some_and(|native| !native.current(&guard))
            {
                return Err("Package admission was revoked before storage commitment".into());
            }
            let Some((record, _)) = self
                .expected
                .iter()
                .find(|(_, path)| path == &dispatch.path)
            else {
                return Err("Package request reached an unapproved storage resource".into());
            };
            if !guard.resources.iter().any(|current| current == record) {
                return Err("Package storage resource changed before commitment".into());
            }
            Ok(Box::new(guard) as crate::backend::admission::AdmissionGuard)
        })
    }
}
async fn dispatch(
    mut service: CenteralService,
    account: String,
    owner: Arc<Owner>,
    mut request: Request,
) -> Response {
    service.local_package_principal = Some(owner.policy.principal());
    service.local_package_cleanup = false;
    service.local_package_owner = Some(owner.clone());
    // A dedicated keyboard grant cannot reach generic polling, connection
    // preparation, durable reservation or raw Request dispatch.
    if owner.policy.scopes.contains(&LocalIntegrationScope::KeyboardSync) {
        return denied("Keyboard synchronization requires typed admission");
    }
    if passwords::scoped(&owner.policy) || passwords::requires_typed_package(&owner.policy.package_name) {
        return denied("Passwords synchronization requires typed admission");
    }
    if let Request::PollEvents {
        after_sequence,
        limit,
    } = &request
    {
        return events::poll(&service, &owner, *after_sequence, *limit, 0).await;
    }
    if let Request::WaitEvents {
        after_sequence,
        limit,
        timeout_ms,
    } = &request
    {
        return events::poll(&service, &owner, *after_sequence, *limit, *timeout_ms).await;
    }
    let (converted, legacy_persistent) = connections::convert_persistent_open(request, &account);
    request = converted;
    if connections::is_connection_request(&request) {
        request = match connections::prepare(&service, &owner.policy, request).await {
            Ok(request) => request,
            Err(error) => return *error,
        };
    }
    let selected = match classify(&owner.policy, &request) {
        Ok(r) => r,
        Err(e) => return *e,
    };
    let expected = {
        let state = service.state.lock().await;
        if state.local_public_key != account || !owner.open.load(Ordering::Acquire) {
            return denied("Package/account admission changed");
        }
        let mut expected = Vec::new();
        for (id, access) in &selected {
            let grant = match resource_grant(&owner.policy, id, *access) {
                Ok(g) => g,
                Err(e) => return *e,
            };
            let record = match current_resource(&state, &owner.policy.package_name, grant) {
                Ok(r) => r,
                Err(e) => return *e,
            };
            expected.push(record);
        }
        expected
    };
    // Legacy sharing requests acquire the same resource identity CAS as reviewed calls.
    request = match request {
        Request::ShareResource {
            group_id,
            resource_id,
        } => Request::ShareResourceIfCurrent {
            group_id,
            resource_id,
            expected_public_key: expected[0].public_key.clone(),
        },
        Request::UnshareResource {
            group_id,
            resource_id,
        } => Request::UnshareResourceIfCurrent {
            group_id,
            resource_id,
            expected_public_key: expected[0].public_key.clone(),
        },
        other => other,
    };
    if !expected.is_empty() {
        let paths = expected
            .into_iter()
            .map(|record| {
                let path = service.resource_path(&record.key);
                (record, path)
            })
            .collect();
        service.backends = service.backends.with_admission(Arc::new(ResourceAdmission {
            state: service.state.clone(),
            owner: owner.clone(),
            account: account.clone(),
            expected: paths,
            native: service.native_execution_request.clone(),
        }));
    }
    let app = owner.policy.package_name.clone();
    let mut response = service.handle(&app, request).await;
    if legacy_persistent {
        response = match response {
            Response::PersistentForwardOperation(Some(record)) => match record.forward {
                Some(forward) => Response::PersistentForward(forward),
                None => denied("Persistent forward admission remains unresolved"),
            },
            other => other,
        };
    }
    let response = {
        let state = service.state.lock().await;
        events::discovery(&state, &owner.policy, response)
    };
    match response {
        Response::Resources(mut resources) => {
            resources.retain(|r| r.key.app_id == app);
            Response::Resources(resources)
        }
        other => other,
    }
}
/// Retained UDP workers may admit data only through their original package grant.
/// Desktop/built-in callers retain the existing OS-user authority boundary.
pub(super) fn owned_udp_operation_namespace(
    state: &ServiceState,
    principal: &LocalPackagePrincipal,
    namespace: &str,
) -> bool {
    state
        .local_package_bindings
        .persistent_operations
        .get(&principal.package_name)
        .and_then(|namespaces| namespaces.get(namespace))
        == Some(principal)
}

// An original package mutation must not survive regrant, revoke, or cleanup.
// The caller already holds ServiceState; reverse observation uses try_lock and
// package control releases slots before awaiting state. Durable callers hand
// the grant to persist_with_commit_guard, which drops it immediately after
// the write, before owner revalidation/notification.
pub(super) struct ActivePackageGrant<'a> {
    _slot: Option<std::sync::MutexGuard<'a, BTreeMap<(String, String), Slot>>>,
    revision: Option<u64>,
}

impl ActivePackageGrant<'_>{
    pub(super) fn revision(&self)->Option<u64>{self.revision}
}

/// Original active package owner only. A remote app label is not
/// admission; incoming follows the existing PublishServices rule, outgoing
/// follows UseConnections, each requiring the exact linked device and purpose.
pub(super) fn enrollment_control_grant<'a>(service:&'a CenteralService,state:&ServiceState,app:&str,peer:&str,
    role:centeral_sdk::protocol::EnrollmentLocalRoleV1)->Result<ActivePackageGrant<'a>,String>{
    enrollment_grant(service,state,app,peer,role,false)
}
pub(super) fn owned_record_grant<'a>(service:&'a CenteralService,state:&ServiceState,app:&str,peer:&str,
    role:centeral_sdk::protocol::EnrollmentLocalRoleV1)->Result<ActivePackageGrant<'a>,String>{
    enrollment_grant(service,state,app,peer,role,true)
}
fn enrollment_grant<'a>(service:&'a CenteralService,state:&ServiceState,app:&str,peer:&str,
    role:centeral_sdk::protocol::EnrollmentLocalRoleV1, records:bool)->Result<ActivePackageGrant<'a>,String>{
    use centeral_sdk::protocol::EnrollmentLocalRoleV1 as Role;
    if service.local_package_principal.is_some()!=service.local_package_owner.is_some(){
        return Err("enrollment original package owner unavailable".into());
    }
    let target=Target::Device{device_id:peer.into()};
    active_package_grant(service,&state.local_public_key,
        "cleanup cannot authorize enrollment", "enrollment package grant changed",|policy|{
            if policy.package_name!=app{return false;}
            let scope=match role{Role::Initiator=>LocalIntegrationScope::UseConnections,Role::Responder=>LocalIntegrationScope::PublishServices};
            policy.scopes.contains(&scope)&&policy.connection_rules.iter().any(|rule|{
                rule.target==target
                    &&rule.protocols.iter().any(|p|p==super::reserved_admission::control_v1::POLICY_PROTOCOL)
                    &&(!records||rule.protocols.iter().any(|p|p==super::reserved_admission::control_v1::records::PROTOCOL))
                    &&match role{Role::Initiator=>rule.allow_outgoing,Role::Responder=>rule.allow_incoming}
            })
        })
}

fn active_package_grant<'a>(
    service: &'a CenteralService, account: &str, cleanup_error: &str, changed_error: &str,
    authorized: impl FnOnce(&LocalIntegrationPolicy) -> bool,
) -> Result<ActivePackageGrant<'a>, String> {
    if service.local_package_cleanup { return Err(cleanup_error.into()); }
    let Some(principal) = service.local_package_principal.as_ref() else {
        return Ok(ActivePackageGrant { _slot: None, revision: None });
    };
    let owner = service.local_package_owner.as_ref().ok_or("original package grant unavailable")?;
    active_owner_grant(&service.local_integrations,owner,principal,account,changed_error,authorized)
}
// Shared original-owner slot check; no desktop bypass at this layer.
fn active_owner_grant<'a>(
    runtime:&'a Runtime,owner:&Arc<Owner>,principal:&LocalPackagePrincipal,account:&str,
    changed_error:&str,authorized:impl FnOnce(&LocalIntegrationPolicy)->bool,
)->Result<ActivePackageGrant<'a>,String>{
    let policy = &owner.policy;
    let slots = runtime.packages.lock().map_err(|_| "package grant unavailable")?;
    let slot = slots.get(&(policy.account_id.clone(), policy.package_name.clone())).ok_or("package grant retired")?;
    if runtime.closed.load(Ordering::Acquire) || slot.pending.is_some()
        || !Arc::ptr_eq(&slot.applied, owner) || !owner.open.load(Ordering::Acquire)
        || policy.status != LocalPolicyStatus::Active || policy.principal() != *principal
        || policy.account_id != account || !authorized(policy)
    { return Err(changed_error.into()); }
    Ok(ActivePackageGrant { _slot: Some(slots), revision: Some(policy.revision) })
}

pub(super) fn with_session_write_grant<T>(service: &CenteralService, state: &ServiceState,
    session_id: &str, action: impl FnOnce(Option<u64>) -> Result<T, String>) -> Result<T, String> {
    let grant = active_package_grant(service, &state.local_public_key,
        "cleanup cannot authorize a session write", "package session write grant changed",
        |policy| connections::session_allowed(state, policy, session_id))?;
    let result = action(grant.revision);
    drop(grant);
    result
}

/// Desktop/built-in OS-user authority is unchanged. An Android package
/// needs its original active DeviceAdmin slot at each durable or queue
/// admission, not merely at asynchronous dispatch entry.
pub(super) fn device_admin_grant<'a>(service: &'a CenteralService, account: &str)
    -> Result<ActivePackageGrant<'a>, String> {
    active_package_grant(service, account,
        "cleanup cannot authorize device pairing", "package device admin grant changed",
        |policy| policy.scopes.contains(&LocalIntegrationScope::DeviceAdmin))
}

pub(super) fn owned_udp_admission_open(service: &CenteralService) -> bool {
    if service.local_package_cleanup {
        return false;
    }
    let Some(principal) = service.local_package_principal.as_ref() else {
        return true;
    };
    service.local_package_owner.as_ref().is_some_and(|owner| {
        owner.open.load(Ordering::Acquire) && owner.policy.principal() == *principal
    })
}

/// Use the existing policy and durable namespace claim before child admission.
/// The caller must recheck original account/Provider and this live grant at commit.
pub(super) async fn prepare_owned_udp_session(
    service: &CenteralService,
    request: Request,
) -> Result<Request, Box<Response>> {
    if !owned_udp_admission_open(service) {
        return Err(boxed_denied("Original package UDP admission is closed"));
    }
    let Some(owner) = service.local_package_owner.as_ref() else {
        return Ok(request);
    };
    connections::prepare(service, &owner.policy, request).await
}

fn is_cleanup(request: &Request) -> bool {
    matches!(
        request,
        Request::GetSessionOperation { .. }
            | Request::RetireSessionOperationsThrough { .. }
            | Request::GetSessionPeer { .. }
            | Request::RejectSession { .. }
            | Request::CloseSession { .. }
            | Request::CloseLocalForward { .. }
            | Request::ClosePersistentTcpForward { .. }
            | Request::ListPersistentTcpForwards
            | Request::RetireTunnelPublication { .. }
            | Request::RemoveControlledTunnel { .. }
            | Request::RemoveTunnel { .. }
            | Request::GetManagedFolderSync { .. }
            | Request::CancelManagedFolderSync { .. }
            | Request::RetireManagedFolderSyncThrough { .. }
            | Request::GetPersistentTcpForwardOperation { .. }
            | Request::ClosePersistentTcpForwardOperation { .. }
            | Request::RetirePersistentTcpForwardOperationsThrough { .. }
            | Request::GetPersistentForwardOperation { .. }
            | Request::ClosePersistentForwardOperation { .. }
            | Request::RetirePersistentForwardOperationsThrough { .. }
    )
}
async fn cleanup_proof(
    service: &CenteralService,
    account: &str,
    principal: &LocalPackagePrincipal,
    request: &Request,
) -> bool {
    let app = principal.package_name.as_str();
    let state = service.state.lock().await;
    if state.local_public_key != account {
        return false;
    }
    match request {
        Request::GetSessionPeer { session_id }
        | Request::RejectSession { session_id }
        | Request::CloseSession { session_id } => {
            connections::session_cleanup_allowed(&state, principal, session_id)
        }
        Request::GetSessionOperation { operation } => {
            connections::namespace_cleanup_allowed(
                &state.local_package_bindings.operations,
                principal,
                &operation.namespace,
            ) && state
                .session_operations
                .get(app)
                .and_then(|n| n.get(&operation.namespace))
                .is_some_and(|n| {
                    n.sessions.contains_key(&operation.sequence)
                        || operation.sequence <= n.retired_through
                })
        }
        Request::RetireSessionOperationsThrough { namespace, through } => {
            connections::namespace_cleanup_allowed(
                &state.local_package_bindings.operations,
                principal,
                namespace,
            ) && state
                .session_operations
                .get(app)
                .and_then(|n| n.get(namespace))
                .is_some_and(|n| {
                    *through <= n.retired_through
                        || n.sessions.keys().any(|sequence| sequence == through)
                })
        }
        Request::GetManagedFolderSync { operation_id }
        | Request::CancelManagedFolderSync { operation_id, .. } => state
            .managed_sync_requests
            .get(app)
            .and_then(|n| n.get(&operation_id.namespace))
            .is_some_and(|n| {
                n.records.contains_key(&operation_id.sequence)
                    || operation_id.sequence <= n.retired_through
            }),
        Request::RetireManagedFolderSyncThrough { namespace, through } => state
            .managed_sync_requests
            .get(app)
            .and_then(|n| n.get(namespace))
            .is_some_and(|n| {
                *through <= n.retired_through
                    || n.records.keys().any(|sequence| sequence == through)
            }),
        Request::ClosePersistentTcpForward { forward_id } => {
            connections::persistent_cleanup_allowed(&state, principal, forward_id)
                && service
                    .tcp_v2
                    .listeners
                    .list(app)
                    .iter()
                    .any(|f| f.id == *forward_id)
        }
        Request::ListPersistentTcpForwards => true,
        Request::GetPersistentTcpForwardOperation {
            operation_id,
            expected_account,
        }
        | Request::ClosePersistentTcpForwardOperation {
            operation_id,
            expected_account,
        }
        | Request::GetPersistentForwardOperation {
            operation_id,
            expected_account,
            ..
        }
        | Request::ClosePersistentForwardOperation {
            operation_id,
            expected_account,
            ..
        } => {
            expected_account == account
                && connections::namespace_cleanup_allowed(
                    &state.local_package_bindings.persistent_operations,
                    principal,
                    &operation_id.namespace,
                )
                && state
                    .persistent_forward_operations
                    .get(app)
                    .and_then(|n| n.get(&operation_id.namespace))
                    .is_some_and(|n| {
                        n.account_public_key == account
                            && (n.operations.contains_key(&operation_id.sequence)
                                || operation_id.sequence <= n.retired_through)
                    })
        }
        Request::RetirePersistentTcpForwardOperationsThrough {
            namespace,
            through,
            expected_account,
        }
        | Request::RetirePersistentForwardOperationsThrough {
            namespace,
            through,
            expected_account,
        } => {
            expected_account == account
                && connections::namespace_cleanup_allowed(
                    &state.local_package_bindings.persistent_operations,
                    principal,
                    namespace,
                )
                && state
                    .persistent_forward_operations
                    .get(app)
                    .and_then(|n| n.get(namespace))
                    .is_some_and(|n| {
                        n.account_public_key == account
                            && (*through <= n.retired_through || n.operations.contains_key(through))
                    })
        }
        Request::RetireTunnelPublication {
            tunnel_id,
            generation,
            control_capability,
            ..
        } => {
            connections::namespace_cleanup_allowed(
                &state.local_package_bindings.publications,
                principal,
                tunnel_id,
            ) && service
                .controlled
                .publication_lease_owner(app, tunnel_id, generation)
                .is_some_and(|owner| owner.endpoint.capability == *control_capability)
        }
        Request::RemoveControlledTunnel {
            tunnel_id,
            control_capability,
            ..
        } => {
            connections::namespace_cleanup_allowed(
                &state.local_package_bindings.publications,
                principal,
                tunnel_id,
            ) && state
                .tunnels
                .iter()
                .any(|t| t.owner_app == app && t.id == *tunnel_id)
                && service
                    .controlled
                    .publication(app, tunnel_id)
                    .is_some_and(|p| p.capability == *control_capability)
        }
        Request::RemoveTunnel { tunnel_id } => {
            connections::namespace_cleanup_allowed(
                &state.local_package_bindings.publications,
                principal,
                tunnel_id,
            ) && state
                .tunnels
                .iter()
                .any(|t| t.owner_app == app && t.id == *tunnel_id)
        }
        Request::CloseLocalForward { forward_id } => {
            if state
                .local_package_bindings
                .forwards
                .get(forward_id)
                .is_some_and(|original| original != principal)
            {
                return false;
            }
            if let Some((_, id)) = service
                .controlled
                .package_forwards(app)
                .into_iter()
                .find(|(id, _)| id == forward_id)
            {
                return state
                    .local_package_bindings
                    .sessions
                    .get(&id)
                    .is_none_or(|original| original == principal);
            }
            let bindings = state.local_package_bindings.sessions.clone();
            drop(state);
            service
                .local_forwards
                .lock()
                .await
                .get(forward_id)
                .is_some_and(|f| {
                    f.app_id == app
                        && bindings
                            .get(&f.session_id)
                            .is_none_or(|original| original == principal)
                })
        }
        _ => false,
    }
}
async fn cleanup_request(
    service: CenteralService,
    account: String,
    principal: LocalPackagePrincipal,
    request: Request,
) -> Response {
    cleanup_request_observed(service, account, principal, request, None)
        .await
        .response
}
async fn cleanup_request_observed(
    mut service: CenteralService,
    account: String,
    principal: LocalPackagePrincipal,
    request: Request,
    observation_owner: Option<Arc<Owner>>,
) -> PackageResponse {
    service.local_package_principal = Some(principal.clone());
    service.local_package_cleanup = true;
    service.local_package_owner = None;
    let slot = match service
        .local_integrations
        .cleanup_slots
        .clone()
        .try_acquire_owned()
    {
        Ok(p) => p,
        Err(_) => return denied("Package cleanup backpressure").into(),
    };
    let (send, receive) = tokio::sync::oneshot::channel();
    let runtime = service.local_integrations.clone();
    if !runtime.cleanup.spawn(async move {
        let _slot = slot;
        let mut completion = CleanupCompletion {
            runtime: service.local_integrations.clone(),
            finished: false,
        };
        let response = if cleanup_proof(&service, &account, &principal, &request).await {
            match (request, observation_owner) {
                (
                    Request::ClosePersistentTcpForwardOperation {
                        operation_id,
                        expected_account,
                    },
                    Some(owner),
                ) => {
                    let (response, data) = service
                        .close_persistent_forward_operation_observed(
                            &principal.package_name,
                            operation_id.clone(),
                            expected_account,
                        )
                        .await;
                    let observation = match (&response, data) {
                        (Response::PersistentForwardOperation(Some(record)), Some(data))
                            if record.operation_id == operation_id
                                && record.account_public_key == account
                                && record.provider_instance
                                    == service.persistent_forward_instance =>
                        {
                            record.forward.clone().map(|forward| ClosedObservation {
                                owner,
                                operation_id,
                                forward,
                                data,
                            })
                        }
                        _ => None,
                    };
                    PackageResponse {
                        response,
                        observation,
                    }
                }
                (request, _) => service
                    .handle(&principal.package_name, request)
                    .await
                    .into(),
            }
        } else {
            denied("No exact existing package-owned cleanup record").into()
        };
        completion.finished = true;
        let _ = send.send(response);
    }) {
        return denied("Package cleanup admission closed").into();
    }
    receive
        .await
        .unwrap_or_else(|_| denied("Package cleanup outcome is unknown").into())
}
struct CleanupCompletion {
    runtime: Arc<Runtime>,
    finished: bool,
}
impl Drop for CleanupCompletion {
    fn drop(&mut self) {
        if !self.finished {
            self.runtime.cleanup_debt.store(true, Ordering::Release);
        }
    }
}

// A cleanup grant is not a data-read grant. Project only typed status fields;
// never serialize the original record and recursively delete known secrets.
fn cleanup_response(response: Response) -> serde_json::Value {
    use serde_json::json;
    let response = match response {
        Response::Applied => Response::Applied,
        Response::SessionPeer(peer) => Response::SessionPeer(peer),
        Response::PersistentForwardClosed(mut record) => {
            record.last_error = record
                .last_error
                .map(|_| "Cleanup remains unresolved; details are redacted".into());
            Response::PersistentForwardClosed(record)
        }
        Response::Error { .. } => {
            return json!({"result":"error","data":{"code":"local_integration_cleanup","message":"Package cleanup did not complete; retain its exact operation identity"}});
        }
        response => {
            match centeral_sdk::local_integration::LocalCleanupReceipt::from_response(response) {
                Ok(receipt) => Response::LocalIntegrationCleanup(receipt),
                Err(_) => {
                    return json!({"result":"error","data":{"code":"local_integration_cleanup_response","message":"Unexpected package cleanup response; outcome remains unresolved"}});
                }
            }
        }
    };
    serde_json::to_value(response).unwrap_or_else(|_|json!({"result":"error","data":{"code":"local_integration_serialization","message":"Cleanup receipt serialization failed"}}))
}
#[cfg(test)]
#[path = "local_integration_tests.rs"]
mod tests;

/// Reuses the original package classifier, exact resource grant and owned task
/// dispatcher. Session enrollment does not upgrade a package to OS-user access.
struct NativePackageDispatch {
    service: CenteralService,
    account: String,
    owner: Arc<Owner>,
}
impl super::native_folder_sessions::PackageDispatch for NativePackageDispatch {
    fn current(&self) -> bool {
        self.owner.open.load(Ordering::Acquire)
    }
    fn validate<'a>(
        &'a self,
        binding: &'a centeral_sdk::folder_run::NativeFolderBinding,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            if !self.owner.open.load(Ordering::Acquire)
                || binding.account_public_key != self.account
                || binding.bundle.app_id() != self.owner.policy.package_name
            {
                return false;
            }
            let state = self.service.state.lock().await;
            if state.local_public_key != self.account {
                return false;
            }
            let mut records = Vec::new();
            for role in ["files", "manifest", "entries"] {
                let id = format!("sync/{}/{role}", binding.bundle.set_id());
                let request = match role {
                    "files" => Request::FileGet {
                        resource_id: id.clone(),
                        path: String::new(),
                    },
                    "manifest" => Request::KvGet {
                        resource_id: id.clone(),
                        key: "manifest".into(),
                    },
                    _ => Request::LogRead {
                        resource_id: id.clone(),
                        start: 0,
                        limit: 1,
                    },
                };
                if classify(&self.owner.policy, &request).is_err() {
                    return false;
                }
                let Ok(grant) = resource_grant(&self.owner.policy, &id, Access::Read) else {
                    return false;
                };
                let Ok(record) = current_resource(&state, &self.owner.policy.package_name, grant)
                else {
                    return false;
                };
                if binding.mode != centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly {
                    let Ok(grant) = resource_grant(&self.owner.policy, &id, Access::Write) else {
                        return false;
                    };
                    if current_resource(&state, &self.owner.policy.package_name, grant)
                        .as_ref()
                        .ok()
                        != Some(&record)
                    {
                        return false;
                    }
                }
                records.push(record);
            }
            centeral_sdk::folder_run::FolderRunBundle::from_resources(
                binding.bundle.app_id(),
                binding.bundle.set_id(),
                &records,
            )
            .as_ref()
                == Some(&binding.bundle)
        })
    }
    fn request(
        &self,
        request: Request,
        native: super::native_folder_sessions::RequestOwner,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send + '_>> {
        Box::pin(async move {
            if !self.owner.open.load(Ordering::Acquire) {
                return denied("Original package admission is closed");
            }
            let slot = match self.owner.slots.clone().try_acquire_owned() {
                Ok(slot) => slot,
                Err(_) => return denied("Package request backpressure"),
            };
            let (send, receive) = tokio::sync::oneshot::channel();
            let owner = self.owner.clone();
            let mut service = self.service.clone();
            service.native_execution_request = Some(native);
            let account = self.account.clone();
            if !self.owner.tasks.spawn(async move {
                let _slot = slot;
                let mut completion = Completion {
                    owner: owner.clone(),
                    finished: false,
                };
                let result = dispatch(service, account, owner, request).await;
                completion.finished = true;
                let _ = send.send(result);
            }) {
                return denied("Package request admission closed");
            }
            receive.await.unwrap_or_else(|_| {
                denied("Package request outcome is unknown; cleanup remains retained")
            })
        })
    }
}
