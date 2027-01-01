//! Native-only foundation for a typed keyboard broker. No Binder ingress,
//! generic IPC request or transport operation is exposed by this module yet.
use super::*;
use std::time::{Duration, Instant};

// Retain the protocol ID across Android package changes.
const APP: &str = "dev.mykb";
const PACKAGE: &str = "app.itsmesamey.mykb";
const SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
const PROTOCOL: &str = "mykb.sync";
const TUNNELS: [&str; 2] = ["mykb", "mykb-wake"];
const OFFER_TTL: Duration = Duration::from_secs(60);

#[path = "local_integration_keyboard_forward.rs"]
mod forward;

pub(super) fn valid_policy(policy: &LocalIntegrationPolicy) -> bool {
    policy.schema_version == 3
        && policy.package_name == PACKAGE
        && policy.signer_sha256.as_slice() == [SIGNER]
        && policy.status == LocalPolicyStatus::Active
        && policy.scopes == BTreeSet::from([LocalIntegrationScope::KeyboardSync])
        && policy.resources.is_empty()
        && policy.publication_rules.is_empty()
        && policy.sharing_approvals.is_empty()
        && matches!(policy.connection_rules.as_slice(), [rule]
            if matches!(&rule.target, Target::Device { device_id } if hex(device_id,64))
                && rule.protocols.len() == 1 && rule.protocols[0] == PROTOCOL
                && rule.tunnel_ids.len() == 2
                && TUNNELS.iter().all(|id| rule.tunnel_ids.iter().any(|v|v==id))
                && rule.allow_incoming && rule.allow_outgoing)
}

// Shared live peer/account check used by ingress and typed forward effects.
fn verify_peer(
    service: &CenteralService,
    state: &ServiceState,
    principal: &LocalPackagePrincipal,
    peer: [u8; 32],
    peer_generation: u64,
    selected_lease: u64,
) -> Result<(), String> {
    if principal.package_name != PACKAGE
        || principal.signer_sha256.as_slice() != [SIGNER]
        || selected_lease == 0
        || peer_generation == 0
        || !hex(&state.current_device_id, 64)
        || hex::encode(peer) == state.current_device_id
        || !state
            .devices
            .iter()
            .any(|d| d.id == state.current_device_id && d.current && !d.revoked)
        || !service.peer_accounts.read().ok().is_some_and(|accounts| {
            accounts.get(&peer) == Some(&state.local_public_key)
                && linked_device_for_account(state, peer, &state.local_public_key)
                && service
                    .file_payload_received_hello
                    .observed(&peer)
                    .is_some_and(|(observed, _)| observed == peer_generation)
        })
        || !service
            .network
            .as_ref()
            .is_some_and(|n| n.is_current_generation(&peer, peer_generation))
    {
        return Err("keyboard peer or owner is not current".into());
    }
    Ok(())
}

// Selected-IME lease must originate in the future trusted Android broker,
// after original Binder identity/certificate/selected-IME checks. It must
// never come from caller args or persisted event records.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Context {
    account: String,
    local_device: String,
    provider_generation: Arc<str>,
    principal: LocalPackagePrincipal,
    revision: u64,
    selected_lease: u64,
    peer: [u8; 32],
    peer_generation: u64,
}

impl Context {
    // A live network generation and linked same-account identity are both
    // necessary. A target ID and the peer's asserted payload are insufficient.
    // Hold state and original policy slot through this synchronous action.
    pub(super) fn with_current<T>(
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        peer_generation: u64,
        selected_lease: u64,
        action: impl FnOnce(Self) -> T,
    ) -> Result<T, String> {
        let principal = service
            .local_package_principal
            .as_ref()
            .ok_or("keyboard package owner unavailable")?;
        verify_peer(
            service,
            state,
            principal,
            peer,
            peer_generation,
            selected_lease,
        )?;
        let target = Target::Device {
            device_id: hex::encode(peer),
        };
        let grant = active_package_grant(
            service,
            &state.local_public_key,
            "keyboard cleanup cannot authorize",
            "keyboard grant changed",
            |policy| valid_policy(policy) && policy.connection_rules[0].target == target,
        )?;
        let revision = grant.revision().ok_or("keyboard grant unavailable")?;
        let result = action(Self {
            account: state.local_public_key.clone(),
            local_device: state.current_device_id.clone(),
            provider_generation: service.provider_write_generation.clone(),
            principal: principal.clone(),
            revision,
            selected_lease,
            peer,
            peer_generation,
        });
        drop(grant);
        Ok(result)
    }

    // Construct from current authenticated consumed transport event only;
    // do not accept a serialized/persisted EventRecord as provenance.
    pub(super) fn with_live_message<T>(
        service: &CenteralService,
        state: &ServiceState,
        peer: [u8; 32],
        selected_lease: u64,
        app: &str,
        target: &Target,
        protocol: &str,
        payload: &[u8],
        action: impl FnOnce(Self, Proof) -> T,
    ) -> Result<T, String> {
        let generation = service
            .tcp_v2_current_event_generation(peer)
            .ok_or("keyboard live event unavailable")?;
        if app != APP
            || protocol != PROTOCOL
            || target
                != &(Target::Device {
                    device_id: state.current_device_id.clone(),
                })
            || !CenteralService::app_accepts_protocol(state, app, protocol)
            || !service.incoming_target_is_current(
                state,
                peer,
                &service.peer_account_id(peer),
                target,
            )
        {
            return Err("keyboard event not admitted".into());
        }
        let proof = Proof::parse(peer, payload).ok_or("invalid keyboard offer")?;
        Self::with_current(
            service,
            state,
            peer,
            generation,
            selected_lease,
            |context| action(context, proof),
        )
    }
}

// Store/consume under the original active package grant lock, never via a
// generic Request or a persisted event replay. No async work under this lock.
pub(super) fn retain_live_offer(
    service: &CenteralService,
    state: &ServiceState,
    peer: [u8; 32],
    selected_lease: u64,
    app: &str,
    target: &Target,
    protocol: &str,
    payload: &[u8],
) -> Result<(), String> {
    let owner = service
        .local_package_owner
        .as_ref()
        .ok_or("keyboard owner unavailable")?;
    Context::with_live_message(
        service,
        state,
        peer,
        selected_lease,
        app,
        target,
        protocol,
        payload,
        |context, proof| {
            let mut offers = owner
                .keyboard_offers
                .lock()
                .map_err(|_| "keyboard offer state unavailable")?;
            if !owner.open.load(Ordering::Acquire) {
                return Err("keyboard owner closed".into());
            }
            let version = owner
                .keyboard_offer_version
                .as_ref()
                .ok_or("keyboard offer notifier unavailable")?;
            let next = version
                .borrow()
                .checked_add(1)
                .filter(|v| *v <= i64::MAX as u64)
                .ok_or("keyboard offer notifier exhausted")?;
            offers.replace(context, proof, Instant::now());
            version.send_replace(next);
            Ok(())
        },
    )?
}

pub(super) fn consume_current_offer(
    service: &CenteralService,
    state: &ServiceState,
    peer: [u8; 32],
    peer_generation: u64,
    selected_lease: u64,
) -> Result<Proof, String> {
    let owner = service
        .local_package_owner
        .as_ref()
        .ok_or("keyboard owner unavailable")?;
    let result = Context::with_current(
        service,
        state,
        peer,
        peer_generation,
        selected_lease,
        |context| {
            let mut offers = owner
                .keyboard_offers
                .lock()
                .map_err(|_| "keyboard offer state unavailable")?;
            if !owner.open.load(Ordering::Acquire) {
                return Err("keyboard owner closed".into());
            }
            offers
                .consume(&context, Instant::now())
                .ok_or_else(|| "keyboard offer unavailable".into())
        },
    );
    if result.is_err() {
        // Even failed owner/route admission retires this original owner's offer.
        owner
            .keyboard_offers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire();
    }
    result?
}

// The future platform owner must explicitly turn this on for its provider
// lifetime. Once enabled, no fallback to ordinary persisted messages, even
// after selection retirement, grant revocation or a malformed/stale offer.
// Production cannot select an owner yet; only a cfg(test) adapter below can.
pub(super) struct Selection {
    enabled: bool,
    lease: u64,
    owner: Option<std::sync::Weak<Owner>>,
    changed: watch::Sender<Option<u64>>,
    bound_device: Option<String>,
    bound_provider: Option<Arc<str>>,
    bound_attempt: Option<u64>,
}
impl Default for Selection {
    fn default() -> Self {
        Self {
            enabled: cfg!(all(
                target_os = "android",
                feature = "typed-keyboard-broker"
            )),
            lease: 0,
            owner: None,
            changed: watch::channel(None).0,
            bound_device: None,
            bound_provider: None,
            bound_attempt: None,
        }
    }
}
impl Selection {
    pub(super) fn retire(&mut self) {
        self.changed.send_replace(None);
        self.bound_device = None;
        self.bound_provider = None;
        self.bound_attempt = None;
        if let Some(owner) = self.owner.take().and_then(|o| o.upgrade()) {
            owner
                .keyboard_offers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retire();
        }
    }
    fn context(&self, service: &CenteralService) -> Option<CenteralService> {
        let owner = self.owner.as_ref()?.upgrade()?;
        if !self.enabled
            || self.lease == 0
            || !owner.open.load(Ordering::Acquire)
            || service.local_integrations.closed.load(Ordering::Acquire)
        {
            return None;
        }
        let mut scoped = service.clone();
        scoped.local_package_principal = Some(owner.policy.principal());
        scoped.local_package_owner = Some(owner);
        scoped.local_package_cleanup = false;
        Some(scoped)
    }
    fn rotate(&mut self, owner: &Arc<Owner>) -> Result<u64, String> {
        let next = self
            .lease
            .checked_add(1)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or("keyboard selection lease exhausted")?;
        if !valid_policy(&owner.policy) || !owner.open.load(Ordering::Acquire) {
            return Err("keyboard owner unavailable".into());
        }
        self.retire();
        self.enabled = true;
        self.lease = next;
        self.owner = Some(Arc::downgrade(owner));
        self.changed.send_replace(Some(next));
        Ok(next)
    }
    #[cfg(test)]
    fn select_test_owner(&mut self, owner: &Arc<Owner>) -> Result<(), String> {
        self.rotate(owner).map(|_| ())
    }
    #[cfg(any(feature = "typed-keyboard-broker", test))]
    fn select_reviewed(
        &mut self,
        owner: &Arc<Owner>,
        state: &ServiceState,
        service: &CenteralService,
        attempt: u64,
    ) -> Result<u64, String> {
        if attempt == 0 || attempt > i64::MAX as u64 { return Err("invalid keyboard selection attempt".into()); }
        if self
            .owner
            .as_ref()
            .and_then(|o| o.upgrade())
            .is_some_and(|o| Arc::ptr_eq(&o, owner))
            && self.bound_device.as_deref() == Some(state.current_device_id.as_str())
            && self.bound_provider.as_deref() == Some(service.provider_write_generation.as_ref())
            && self.bound_attempt == Some(attempt)
        {
            return Ok(self.lease);
        }
        let lease = self.rotate(owner)?;
        self.bound_device = Some(state.current_device_id.clone());
        self.bound_provider = Some(service.provider_write_generation.clone());
        self.bound_attempt = Some(attempt);
        Ok(lease)
    }
}

// Local-only durable TCP-v2 owner snapshot. No proof, port, payload or raw
// authentication token. An existing persisted snapshot never restores authority.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service) struct KeyboardForwardOwner {
    account: String,
    local_device: String,
    provider_generation: String,
    principal: LocalPackagePrincipal,
    revision: u64,
    selected_lease: u64,
    peer: [u8; 32],
    peer_generation: u64,
    tunnel: String,
}
impl std::fmt::Debug for KeyboardForwardOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyboardForwardOwner(<redacted>)")
    }
}
impl KeyboardForwardOwner {
    // Future typed selected-owner adapter only. No generic caller construction.
    fn from_context(context: &Context, tunnel: &str) -> Option<Self> {
        TUNNELS.contains(&tunnel).then(|| Self {
            account: context.account.clone(),
            local_device: context.local_device.clone(),
            provider_generation: context.provider_generation.to_string(),
            principal: context.principal.clone(),
            revision: context.revision,
            selected_lease: context.selected_lease,
            peer: context.peer,
            peer_generation: context.peer_generation,
            tunnel: tunnel.into(),
        })
    }
    pub(in crate::service) fn matches_record(
        &self,
        session: &SessionRecord,
        account: &str,
        device: &str,
    ) -> bool {
        self.principal.package_name == PACKAGE
            && self.principal.signer_sha256.as_slice() == [SIGNER]
            && self.matches_durable_record(session, account, device)
    }

    // A cold record is authenticated registry metadata describing a previous
    // local owner, not an authorization to open or resume a keyboard socket.
    // Package/signer metadata may legitimately change over time. Preserve
    // settlement debt without interpreting that metadata as current caller
    // authority; the stable protocol/session identity is checked below and
    // current operations still require matches_record.
    pub(in crate::service) fn matches_durable_record(
        &self,
        session: &SessionRecord,
        account: &str,
        device: &str,
    ) -> bool {
        self.principal.valid()
            && hex(&self.account, 64)
            && hex(&self.local_device, 64)
            && self.revision > 0
            && self.revision <= i64::MAX as u64
            && self.selected_lease > 0
            && self.peer_generation > 0
            && !self.provider_generation.is_empty()
            && self.provider_generation.len() <= 128
            && !self.provider_generation.chars().any(char::is_control)
            && TUNNELS.contains(&self.tunnel.as_str())
            && self.account == account
            && hex::encode(self.peer) == device
            && self.local_device != device
            && session.owner_app == APP
            && session.target
                == (Target::Device {
                    device_id: device.into(),
                })
            && session.metadata.get("tunnel_id") == Some(&self.tunnel)
    }
    pub(in crate::service) fn matches_binding(&self, peer: [u8; 32], generation: u64) -> bool {
        self.peer == peer && self.peer_generation == generation
    }
    pub(in crate::service) fn peer(&self) -> [u8; 32] {
        self.peer
    }
    pub(in crate::service) fn generation(&self) -> u64 {
        self.peer_generation
    }
    pub(in crate::service) fn account(&self) -> &str {
        &self.account
    }
    pub(in crate::service) fn tunnel(&self) -> &str {
        &self.tunnel
    }
    #[cfg(test)]
    pub(in crate::service) fn test_call_fence(&self) -> KeyboardCallFence {
        KeyboardCallFence {
            account: self.account.clone(),
            principal: self.principal.clone(),
            revision: self.revision,
            lease: self.selected_lease,
        }
    }
}
// Holds the actual selected-owner lock and original active package grant
// across one synchronous effect; no await with either guard. The selection
// owns a Weak reference; the applied slot keeps the same original owner live.
pub(in crate::service) struct KeyboardForwardGrant<'a> {
    _selection: std::sync::MutexGuard<'a, Selection>,
    _grant: ActivePackageGrant<'a>,
}
pub(in crate::service) fn keyboard_forward_grant<'a>(
    service: &'a CenteralService,
    state: &ServiceState,
    expected: &KeyboardForwardOwner,
) -> Result<KeyboardForwardGrant<'a>, String> {
    if service.local_package_cleanup
        || state.local_public_key != expected.account
        || state.current_device_id != expected.local_device
        || service.provider_write_generation.as_ref() != expected.provider_generation.as_str()
    {
        return Err("keyboard forward provider/account changed".into());
    }
    let runtime = &service.local_integrations;
    let selection = runtime
        .keyboard_selection
        .lock()
        .map_err(|_| "keyboard selection unavailable")?;
    let owner = selection
        .owner
        .as_ref()
        .and_then(|o| o.upgrade())
        .ok_or("keyboard selection unavailable")?;
    if !selection.enabled
        || selection.lease != expected.selected_lease
        || owner.policy.principal() != expected.principal
        || owner.policy.revision != expected.revision
    {
        return Err("keyboard forward selected owner changed".into());
    }
    verify_peer(
        service,
        state,
        &expected.principal,
        expected.peer,
        expected.peer_generation,
        expected.selected_lease,
    )?;
    let target = Target::Device {
        device_id: hex::encode(expected.peer),
    };
    let grant = active_owner_grant(
        runtime,
        &owner,
        &expected.principal,
        &expected.account,
        "keyboard forward grant changed",
        |policy| valid_policy(policy) && policy.connection_rules[0].target == target,
    )?;
    Ok(KeyboardForwardGrant {
        _selection: selection,
        _grant: grant,
    })
}

// One retained typed work slot per original selected package. It is never
// created by generic IPC; current production has no selected-owner setter.
pub(in crate::service) struct KeyboardAdmission {
    owner: Arc<Owner>,
    pub(in crate::service) expected: KeyboardForwardOwner,
    proof: Option<Proof>,
    _permit: tokio::sync::OwnedSemaphorePermit,
    selection: watch::Receiver<Option<u64>>,
    closed: watch::Receiver<bool>,
}
pub(in crate::service) struct KeyboardRetirement {
    expected: u64,
    selection: watch::Receiver<Option<u64>>,
    closed: watch::Receiver<bool>,
}
impl KeyboardRetirement {
    pub(in crate::service) async fn wait(&mut self) {
        loop {
            if *self.closed.borrow() || *self.selection.borrow() != Some(self.expected) {
                return;
            }
            tokio::select! {biased;
                changed=self.closed.changed()=>if changed.is_err(){return;},
                changed=self.selection.changed()=>if changed.is_err(){return;},
            }
        }
    }
}
impl KeyboardAdmission {
    pub(in crate::service) fn retain_local_debt(&self) {
        if let Ok(mut debt) = self.owner.debt.lock() {
            debt.push("Keyboard original local join remains unresolved".into());
        }
        self.owner.close();
    }
    pub(in crate::service) fn take_proof(&mut self) -> Option<Proof> {
        self.proof.take()
    }
    pub(in crate::service) fn retirement(&self) -> KeyboardRetirement {
        KeyboardRetirement {
            expected: self.expected.selected_lease,
            selection: self.selection.clone(),
            closed: self.closed.clone(),
        }
    }
    pub(in crate::service) fn spawn<F, Fut>(self, work: F) -> bool
    where
        F: FnOnce(Self) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let owner = self.owner.clone();
        if !owner.open.load(Ordering::Acquire) {
            return false;
        }
        let task_owner = owner.clone();
        owner.tasks.spawn(async move {
            let mut completion = Completion {
                owner: task_owner,
                finished: false,
            };
            work(self).await;
            completion.finished = true;
        })
    }
}
pub(in crate::service) async fn capture_keyboard_admission(
    service: &CenteralService,
    tunnel: &str,
    fence: Option<&KeyboardCallFence>,
) -> Result<KeyboardAdmission, String> {
    if !TUNNELS.contains(&tunnel) || service.local_package_cleanup {
        return Err("invalid keyboard purpose".into());
    }
    let state = service.state.lock().await;
    let selection = service
        .local_integrations
        .keyboard_selection
        .lock()
        .map_err(|_| "keyboard selection unavailable")?;
    let scoped = selection
        .context(service)
        .ok_or("keyboard selection unavailable")?;
    let owner = scoped
        .local_package_owner
        .as_ref()
        .ok_or("keyboard owner unavailable")?
        .clone();
    if !valid_policy(&owner.policy)
        || fence.is_some_and(|f| !f.matches(service, &state, &selection, &owner))
        || (fence.is_none() && !cfg!(test))
    {
        return Err("keyboard grant or selected caller unavailable".into());
    }
    let Target::Device { device_id } = &owner.policy.connection_rules[0].target else {
        return Err("keyboard peer unavailable".into());
    };
    let peer = decode_public_key(device_id)?;
    let generation = service
        .network
        .as_ref()
        .and_then(|n| n.connection_generation(&peer))
        .ok_or("keyboard peer unavailable")?;
    if !service.keyboard_v2_supported(peer, generation) {
        return Err("keyboard peer does not support TCP v2".into());
    }
    let permit = owner
        .keyboard_slot
        .as_ref()
        .ok_or("keyboard owner unavailable")?
        .clone()
        .try_acquire_owned()
        .map_err(|_| "keyboard operation already active")?;
    // Open consumes the original live offer while exact grant and selection are
    // held. Wake requires only the reviewed peer, never an offered secret.
    let (expected, proof) = Context::with_current(
        &scoped,
        &state,
        peer,
        generation,
        selection.lease,
        |context| {
            let expected = KeyboardForwardOwner::from_context(&context, tunnel)
                .ok_or("keyboard purpose unavailable")?;
            let proof = if tunnel == "mykb" {
                let mut offers = owner
                    .keyboard_offers
                    .lock()
                    .map_err(|_| "keyboard offer unavailable")?;
                if !owner.open.load(Ordering::Acquire) {
                    return Err("keyboard owner retired");
                }
                Some(
                    offers
                        .consume(&context, Instant::now())
                        .ok_or("keyboard offer unavailable")?,
                )
            } else {
                None
            };
            Ok::<_, &str>((expected, proof))
        },
    )??;
    let closed = owner
        .keyboard_closed
        .as_ref()
        .ok_or("keyboard owner unavailable")?
        .subscribe();
    let selection = selection.changed.subscribe();
    Ok(KeyboardAdmission {
        owner,
        expected,
        proof,
        _permit: permit,
        selection,
        closed,
    })
}

#[derive(Clone)]
pub(in crate::service) struct KeyboardCallFence {
    pub(in crate::service) account: String,
    pub(in crate::service) principal: LocalPackagePrincipal,
    pub(in crate::service) revision: u64,
    pub(in crate::service) lease: u64,
}
impl KeyboardCallFence {
    fn matches(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        selection: &Selection,
        owner: &Owner,
    ) -> bool {
        state.local_public_key == self.account
            && owner.policy.account_id == self.account
            && selection.enabled
            && self.lease != 0
            && self.lease == selection.lease
            && selection.bound_device.as_deref() == Some(state.current_device_id.as_str())
            && selection.bound_provider.as_deref()
                == Some(service.provider_write_generation.as_ref())
            && owner.policy.principal() == self.principal
            && owner.policy.revision == self.revision
    }
}
/// Selected owner check without consuming an offer/proof or opening a peer
/// stream. Exact original active policy and native selection remain authority.
#[cfg(feature="android-native-specialized")]
pub(super) fn check_installed_fence(service:&CenteralService,state:&ServiceState,fence:&KeyboardCallFence)->Result<(),String>{
    let runtime=&service.local_integrations;
    let selection=runtime.keyboard_selection.lock().map_err(|_|"keyboard selection unavailable")?;
    let owner=selection.owner.as_ref().and_then(|owner|owner.upgrade()).ok_or("keyboard owner unavailable")?;
    if !fence.matches(service,state,&selection,&owner){return Err("keyboard selected owner changed".into());}
    let _grant=active_owner_grant(runtime,&owner,&fence.principal,&fence.account,"keyboard grant changed",valid_policy)?;
    Ok(())
}

#[cfg(any(feature = "typed-keyboard-broker", test))]
pub struct KeyboardSelectionReceipt {
    pub lease: u64,
    pub revision: u64,
    pub offer_version: u64,
}
#[cfg(any(feature = "typed-keyboard-broker", test))]
pub struct KeyboardOfferHint {
    pub version: u64,
    pub available: bool,
}
// No Debug or generic Response/Serialize for raw proof.
#[cfg(any(feature = "typed-keyboard-broker", test))]
pub struct KeyboardOpenReceipt {
    pub port: u16,
    pub proof: String,
}

#[cfg(any(feature = "typed-keyboard-broker", test))]
pub(super) async fn select_reviewed_owner(
    service: &CenteralService,
    account: &str,
    authorization: LocalPackageAuthorization,
    attempt: u64,
) -> Result<KeyboardSelectionReceipt, String> {
    if attempt == 0 || attempt > i64::MAX as u64 { return Err("invalid keyboard selection attempt".into()); }
    let runtime = &service.local_integrations;
    let registration = service.controlled.registration_gate.lock().await;
    let mut state = service.state.lock().await;
    if state.local_public_key != account
        || !state
            .devices
            .iter()
            .any(|d| d.current && !d.revoked && d.id == state.current_device_id)
    {
        return Err("keyboard account unavailable".into());
    }
    let owner = runtime
        .admission(account, &authorization)
        .map_err(|_| "keyboard permission review required")?;
    if !valid_policy(&owner.policy) {
        return Err("keyboard permission review required".into());
    }
    let Target::Device { device_id } = &owner.policy.connection_rules[0].target else {
        return Err("keyboard peer unavailable".into());
    };
    if !state
        .devices
        .iter()
        .any(|d| !d.current && !d.revoked && d.id == *device_id)
    {
        return Err("reviewed keyboard peer unavailable".into());
    }
    // Exact app registration only, no generic RegisterApp IPC. Never overwrite
    // conflicting historical app. Preserve account revision and rollback.
    let mut registered = false;
    {
        let selection = runtime
            .keyboard_selection
            .lock()
            .map_err(|_| "keyboard selection unavailable")?;
        let grant = active_owner_grant(
            runtime,
            &owner,
            &authorization.principal,
            account,
            "keyboard grant changed",
            valid_policy,
        )?;
        if let Some(app) = state.apps.iter().find(|a| a.id == APP) {
            if !app.protocols.iter().any(|p| p == PROTOCOL) {
                return Err("keyboard app registration conflicts".into());
            }
        } else {
            if state.apps.len() >= MAX_ACCOUNT_APPS {
                return Err("keyboard app registration limit".into());
            }
            let mask = AccountStateSyncChangeMask {
                apps: true,
                ..Default::default()
            };
            let mut rollback = AccountRevisionRollback::snapshot(&state, mask);
            state.apps.push(AppRecord {
                id: APP.into(),
                display_name: "mykb".into(),
                protocols: vec![PROTOCOL.into()],
            });
            if prepare_account_state_revision_scoped(&mut state, &mut rollback, mask)
                .and_then(|_| service.persist_with_commit_guard(&state, (selection, grant)))
                .is_err()
            {
                state.apps.pop();
                rollback.restore(&mut state);
                return Err("keyboard app registration failed".into());
            }
            registered = true;
        }
    }
    // Persist callbacks release the original guards; recheck before enabling
    // current selected lease. A concurrent revoke cannot activate old owner.
    let result = {
        let mut selection = runtime
            .keyboard_selection
            .lock()
            .map_err(|_| "keyboard selection unavailable")?;
        let _grant = active_owner_grant(
            runtime,
            &owner,
            &authorization.principal,
            account,
            "keyboard grant changed",
            valid_policy,
        )?;
        if !CenteralService::app_accepts_protocol(&state, APP, PROTOCOL) {
            return Err("keyboard app unavailable".into());
        }
        let lease = selection.select_reviewed(&owner, &state, service, attempt)?;
        service.tcp_v2.allow_app(APP);
        let hint = owner
            .keyboard_offer_version
            .as_ref()
            .ok_or("keyboard hint unavailable")?;
        let offer_version = *hint.borrow();
        KeyboardSelectionReceipt {
            lease,
            revision: owner.policy.revision,
            offer_version,
        }
    };
    drop(state);
    drop(registration);
    if registered {
        service.broadcast_current_account_state().await;
    }
    Ok(result)
}
#[cfg(any(feature = "typed-keyboard-broker", test))]
pub(super) fn retire_selected_owner(
    service: &CenteralService,
    account: &str,
    principal: &LocalPackagePrincipal,
    lease: u64,
) -> Result<(), String> {
    let mut selection = service
        .local_integrations
        .keyboard_selection
        .lock()
        .map_err(|_| "keyboard selection unavailable")?;
    // A delayed notification for an old owner cannot retire its successor.
    if selection.lease == lease
        && selection
            .owner
            .as_ref()
            .and_then(|o| o.upgrade())
            .is_some_and(|o| o.policy.account_id == account && o.policy.principal() == *principal)
    {
        selection.retire();
    }
    Ok(())
}
// The trusted serial Android FGS generates an attempt before invoking JNI.
// If receipt serialization/return fails, it can retire the exact original
// native selection without learning its service-issued lease. A late cleanup
// for an older attempt cannot retire an activated successor.
#[cfg(any(feature = "typed-keyboard-broker", test))]
pub(super) fn abandon_selection_attempt(
    service: &CenteralService, account: &str, principal: &LocalPackagePrincipal,
    revision: u64, attempt: u64,
) -> Result<(), String> {
    if attempt == 0 || revision == 0 { return Err("invalid keyboard selection attempt".into()); }
    let mut selection = service.local_integrations.keyboard_selection.lock()
        .map_err(|_| "keyboard selection unavailable")?;
    if selection.bound_attempt == Some(attempt)
        && selection.bound_provider.as_deref() == Some(service.provider_write_generation.as_ref())
        && selection.owner.as_ref().and_then(|o|o.upgrade()).is_some_and(|o|
            o.policy.account_id == account && o.policy.principal() == *principal && o.policy.revision == revision)
    {
        selection.retire();
    }
    Ok(())
}
#[cfg(any(feature = "typed-keyboard-broker", test))]
pub(super) async fn wait_offer_hint(
    service: &CenteralService,
    fence: KeyboardCallFence,
    after: u64,
) -> Result<KeyboardOfferHint, String> {
    let (mut hint, mut selected, mut closed) = {
        let state = service.state.lock().await;
        let runtime = &service.local_integrations;
        let selection = runtime
            .keyboard_selection
            .lock()
            .map_err(|_| "keyboard selection unavailable")?;
        let owner = selection
            .owner
            .as_ref()
            .and_then(|o| o.upgrade())
            .ok_or("keyboard owner unavailable")?;
        if !fence.matches(service, &state, &selection, &owner) {
            return Err("keyboard selected owner changed".into());
        }
        let _grant = active_owner_grant(
            runtime,
            &owner,
            &fence.principal,
            &fence.account,
            "keyboard grant changed",
            valid_policy,
        )?;
        let hint = owner
            .keyboard_offer_version
            .as_ref()
            .ok_or("keyboard hint unavailable")?
            .subscribe();
        let closed = owner
            .keyboard_closed
            .as_ref()
            .ok_or("keyboard owner unavailable")?
            .subscribe();
        (hint, selection.changed.subscribe(), closed)
    };
    let _ = tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if *hint.borrow() > after || *selected.borrow() != Some(fence.lease) || *closed.borrow()
            {
                break;
            }
            tokio::select! {biased;
                changed=closed.changed()=>if changed.is_err(){break;},
                changed=selected.changed()=>if changed.is_err(){break;},
                changed=hint.changed()=>if changed.is_err(){break;},
            }
        }
    })
    .await;
    // Recheck exact original platform-selected owner after wait. An expired
    // or disconnected offer advances cursor without signalling MyKB.
    let state = service.state.lock().await;
    let runtime = &service.local_integrations;
    let selection = runtime
        .keyboard_selection
        .lock()
        .map_err(|_| "keyboard selection unavailable")?;
    let owner = selection
        .owner
        .as_ref()
        .and_then(|o| o.upgrade())
        .ok_or("keyboard owner unavailable")?;
    if !fence.matches(service, &state, &selection, &owner) {
        return Err("keyboard selected owner changed".into());
    }
    let _grant = active_owner_grant(
        runtime,
        &owner,
        &fence.principal,
        &fence.account,
        "keyboard grant changed",
        valid_policy,
    )?;
    let version = *owner
        .keyboard_offer_version
        .as_ref()
        .ok_or("keyboard hint unavailable")?
        .borrow();
    let offers = owner
        .keyboard_offers
        .lock()
        .map_err(|_| "keyboard offer unavailable")?;
    let available = version > after
        && offers.0.as_ref().is_some_and(|offer| {
            offer.context.selected_lease == fence.lease
                && offer.context.revision == fence.revision
                && Instant::now()
                    .checked_duration_since(offer.received)
                    .is_some_and(|age| age < OFFER_TTL)
                && verify_peer(
                    service,
                    &state,
                    &fence.principal,
                    offer.context.peer,
                    offer.context.peer_generation,
                    fence.lease,
                )
                .is_ok()
        });
    Ok(KeyboardOfferHint { version, available })
}

// Explicit synthetic selected-owner adapter only. No production selector,
// user account, Binder identity or device permission fabrication.
#[cfg(test)]
pub(in crate::service) async fn test_select_keyboard_forward(
    service: &CenteralService,
    peer: [u8; 32],
    generation: u64,
    tunnel: &str,
) -> Result<KeyboardForwardOwner, String> {
    let account = service.state.lock().await.local_public_key.clone();
    let policy = LocalIntegrationPolicy {
        schema_version: 3,
        package_name: PACKAGE.into(),
        uid: 11069,
        signer_sha256: vec![SIGNER.into()],
        account_id: account,
        revision: 1,
        status: LocalPolicyStatus::Active,
        scopes: BTreeSet::from([LocalIntegrationScope::KeyboardSync]),
        resources: vec![],
        connection_rules: vec![LocalConnectionRule {
            target: Target::Device {
                device_id: hex::encode(peer),
            },
            protocols: vec![PROTOCOL.into()],
            tunnel_ids: TUNNELS.map(str::to_string).to_vec(),
            allow_incoming: true,
            allow_outgoing: true,
        }],
        publication_rules: vec![],
        sharing_approvals: vec![],
    };
    let runtime = &service.local_integrations;
    runtime
        .apply(service, policy.clone())
        .await
        .map_err(|_| "owned test policy apply failed")?;
    let state = service.state.lock().await;
    let owner = runtime
        .admission(
            &state.local_public_key,
            &LocalPackageAuthorization {
                principal: policy.principal(),
                policy: Some(policy),
            },
        )
        .map_err(|_| "owned test policy admission failed")?;
    let mut selection = runtime
        .keyboard_selection
        .lock()
        .map_err(|_| "owned test selection unavailable")?;
    selection.select_test_owner(&owner)?;
    let scoped = selection
        .context(service)
        .ok_or("owned test selection unavailable")?;
    Context::with_current(
        &scoped,
        &state,
        peer,
        generation,
        selection.lease,
        |context| KeyboardForwardOwner::from_context(&context, tunnel),
    )?
    .ok_or_else(|| "invalid test tunnel".into())
}

#[cfg(test)]
pub(in crate::service) async fn test_revoke_keyboard_forward(
    service: &CenteralService,
) -> Result<(), String> {
    let runtime = &service.local_integrations;
    let account = service.state.lock().await.local_public_key.clone();
    let mut policy = {
        let slots = runtime
            .packages
            .lock()
            .map_err(|_| "owned test policy unavailable")?;
        slots
            .get(&(account, PACKAGE.into()))
            .ok_or("owned test policy missing")?
            .applied
            .policy
            .clone()
    };
    policy.revision = policy
        .revision
        .checked_add(1)
        .ok_or("owned test revision exhausted")?;
    policy.status = LocalPolicyStatus::Revoked;
    policy.scopes.clear();
    policy.connection_rules.clear();
    runtime
        .apply(service, policy)
        .await
        .map_err(|_| "owned test policy revoke failed")?;
    Ok(())
}

#[cfg(test)]
pub(in crate::service) async fn test_wait_keyboard_idle(
    service: &CenteralService,
) -> Result<(), String> {
    loop {
        let idle = {
            let selection = service
                .local_integrations
                .keyboard_selection
                .lock()
                .map_err(|_| "owned test selection unavailable")?;
            let owner = selection
                .owner
                .as_ref()
                .and_then(|o| o.upgrade())
                .ok_or("owned test owner unavailable")?;
            owner
                .keyboard_slot
                .as_ref()
                .is_some_and(|slot| slot.available_permits() == 1)
        };
        if idle {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub(super) fn route_message(
    service: &CenteralService,
    state: &ServiceState,
    peer: [u8; 32],
    app: &str,
    target: &Target,
    protocol: &str,
    payload: &[u8],
) -> bool {
    if app != APP || protocol != PROTOCOL {
        return false;
    }
    let Ok(selection) = service.local_integrations.keyboard_selection.lock() else {
        // Poisoned typed selection must not authorize persistence.
        return true;
    };
    if !selection.enabled {
        return false;
    }
    if let Some(scoped) = selection.context(service) {
        // No proof, identity, error payload or event is logged. Selection lock
        // serializes scope and owner change until the volatile offer is stored.
        let _ = retain_live_offer(
            &scoped,
            state,
            peer,
            selection.lease,
            app,
            target,
            protocol,
            payload,
        );
    }
    true
}
// Deliberately no Debug, Clone or Serialize for this proof or its slot.
pub(in crate::service) struct Proof([u8; 128]);
impl Proof {
    fn parse(peer: [u8; 32], raw: &[u8]) -> Option<Self> {
        if raw.len() != 193 || raw[64] != b':' || raw[..64] != hex::encode(peer).as_bytes()[..] {
            return None;
        }
        let text = std::str::from_utf8(&raw[65..]).ok()?;
        if !hex(text, 128) {
            return None;
        }
        Some(Self(raw[65..].try_into().ok()?))
    }
    // Only the future typed bridge may disclose this to its verified owner.
    pub(in crate::service) fn as_ascii(&self) -> &[u8; 128] {
        &self.0
    }
}

struct Offer {
    context: Context,
    proof: Proof,
    received: Instant,
}
#[derive(Default)]
pub(super) struct Offers(Option<Offer>);
impl Offers {
    pub(super) fn replace(&mut self, context: Context, proof: Proof, now: Instant) {
        self.0 = Some(Offer {
            context,
            proof,
            received: now,
        });
    }
    pub(super) fn retire(&mut self) {
        self.0 = None;
    }
    // Consume even on mismatch/expiry, so a previously selected owner or peer
    // generation cannot regain access on a subsequent retry. Caller must still
    // check exact owner/route again at transport reservation AND commitment.
    pub(super) fn consume(&mut self, current: &Context, now: Instant) -> Option<Proof> {
        let offer = self.0.take()?;
        if &offer.context != current || now.checked_duration_since(offer.received)? >= OFFER_TTL {
            return None;
        }
        Some(offer.proof)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy() -> LocalIntegrationPolicy {
        LocalIntegrationPolicy {
            schema_version: 3,
            package_name: PACKAGE.into(),
            uid: 11069,
            signer_sha256: vec![SIGNER.into()],
            account_id: "a".repeat(64),
            revision: 1,
            status: LocalPolicyStatus::Active,
            scopes: BTreeSet::from([LocalIntegrationScope::KeyboardSync]),
            resources: vec![],
            connection_rules: vec![LocalConnectionRule {
                target: Target::Device {
                    device_id: "b".repeat(64),
                },
                protocols: vec![PROTOCOL.into()],
                tunnel_ids: TUNNELS.map(str::to_string).to_vec(),
                allow_incoming: true,
                allow_outgoing: true,
            }],
            publication_rules: vec![],
            sharing_approvals: vec![],
        }
    }
    fn context() -> Context {
        let p = policy();
        Context {
            account: p.account_id.clone(),
            local_device: "c".repeat(64),
            provider_generation: Arc::from("synthetic-provider"),
            principal: p.principal(),
            revision: p.revision,
            selected_lease: 1,
            peer: [0xbb; 32],
            peer_generation: 1,
        }
    }
    fn proof(c: &Context) -> Proof {
        Proof::parse(
            c.peer,
            format!("{}:{}", hex::encode(c.peer), "e".repeat(128)).as_bytes(),
        )
        .unwrap()
    }
    #[test]
    fn typed_grant_requires_exact_selected_rule_and_no_generic_authority() {
        let p = policy();
        assert!(p.validate().is_ok());
        for mutate in [
            (|p: &mut LocalIntegrationPolicy| p.schema_version = 2)
                as fn(&mut LocalIntegrationPolicy),
            |p| p.package_name = APP.into(),
            |p| p.signer_sha256 = vec!["d".repeat(64)],
            |p| p.package_name = "other".into(),
            |p| {
                p.scopes.insert(LocalIntegrationScope::UseConnections);
            },
            |p| p.connection_rules[0].protocols.push("other".into()),
            |p| p.connection_rules[0].tunnel_ids.push("other".into()),
            |p| p.connection_rules[0].allow_incoming = false,
            |p| {
                p.connection_rules[0].target = Target::Account {
                    public_key: "a".repeat(64),
                }
            },
            |p| p.connection_rules.clear(),
        ] {
            let mut altered = p.clone();
            mutate(&mut altered);
            assert!(altered.validate().is_err());
        }
        for req in [
            Request::SendMessage {
                target: p.connection_rules[0].target.clone(),
                protocol: PROTOCOL.into(),
                payload: vec![],
            },
            Request::ListDevices,
            Request::ListResources,
            Request::PollEvents {
                after_sequence: 0,
                limit: 1,
            },
            Request::OpenPersistentTcpForward {
                target: p.connection_rules[0].target.clone(),
                tunnel_id: "mykb".into(),
                local_port: 0,
            },
        ] {
            assert!(classify(&p, &req).is_err());
        }
    }
    #[test]
    fn durable_forward_owner_is_exact_local_only_and_redacted() {
        let c = context();
        let snapshot = KeyboardForwardOwner::from_context(&c, "mykb").unwrap();
        let peer = hex::encode(c.peer);
        let mut session = SessionRecord {
            id: "owned".into(),
            owner_app: APP.into(),
            target: Target::Device {
                device_id: peer.clone(),
            },
            protocol: "fixture.v2".into(),
            transport: SessionTransport::ReliableStream,
            status: SessionStatus::Requested,
            created_at: 1,
            metadata: BTreeMap::from([("tunnel_id".into(), "mykb".into())]),
        };
        assert!(snapshot.matches_record(&session, &c.account, &peer));
        assert!(snapshot.matches_binding(c.peer, c.peer_generation));
        assert!(!snapshot.matches_binding(c.peer, c.peer_generation + 1));
        assert!(!snapshot.matches_record(&session, "other", &peer));
        assert!(!snapshot.matches_record(&session, &c.account, "wrong"));
        session
            .metadata
            .insert("tunnel_id".into(), "mykb-wake".into());
        assert!(!snapshot.matches_record(&session, &c.account, &peer));
        assert!(KeyboardForwardOwner::from_context(&c, "other").is_none());
        let json = serde_json::to_value(&snapshot).unwrap();
        assert!(json.get("proof").is_none() && json.get("port").is_none());
        assert_eq!(
            format!("{:?}", snapshot),
            "KeyboardForwardOwner(<redacted>)"
        );
    }
    #[test]
    fn offer_requires_actual_sender_exact_ascii_length_and_delimiter() {
        let c = context();
        let raw = format!("{}:{}", hex::encode(c.peer), "e".repeat(128));
        assert_eq!(proof(&c).as_ascii(), &[b'e'; 128]);
        assert!(Proof::parse([0xaa; 32], raw.as_bytes()).is_none());
        assert!(Proof::parse(c.peer, &raw.as_bytes()[..192]).is_none());
        for (index, value) in [(64, b';'), (65, b'E'), (192, 0xff)] {
            let mut bad = raw.as_bytes().to_vec();
            bad[index] = value;
            assert!(Proof::parse(c.peer, &bad).is_none());
        }
    }
    #[test]
    fn offers_consumed_once_and_retired_on_every_owner_epoch_change() {
        let c = context();
        let now = Instant::now();
        let mut offers = Offers::default();
        offers.replace(c.clone(), proof(&c), now);
        assert!(offers.consume(&c, now).is_some());
        assert!(offers.consume(&c, now).is_none());
        for mutate in [
            (|c: &mut Context| c.account = "f".repeat(64)) as fn(&mut Context),
            |c| c.local_device = "f".repeat(64),
            |c| c.provider_generation = Arc::from("replacement"),
            |c| c.principal.uid += 1,
            |c| c.principal.signer_sha256 = vec!["f".repeat(64)],
            |c| c.revision += 1,
            |c| c.selected_lease += 1,
            |c| c.peer = [0xaa; 32],
            |c| c.peer_generation += 1,
        ] {
            offers.replace(c.clone(), proof(&c), now);
            let mut changed = c.clone();
            mutate(&mut changed);
            assert!(offers.consume(&changed, now).is_none());
            assert!(offers.consume(&c, now).is_none());
        }
        offers.replace(c.clone(), proof(&c), now);
        assert!(offers.consume(&c, now + OFFER_TTL).is_none());
        offers.replace(c.clone(), proof(&c), now);
        offers.retire();
        assert!(offers.consume(&c, now).is_none());
        let owner = Owner::new(policy());
        owner
            .keyboard_offers
            .lock()
            .unwrap()
            .replace(c.clone(), proof(&c), now);
        owner.close();
        assert!(!owner.open.load(Ordering::Acquire));
        assert!(
            owner
                .keyboard_offers
                .lock()
                .unwrap()
                .consume(&c, now)
                .is_none()
        );
    }
}

#[cfg(all(
    test,
    feature = "mesh-core",
    any(target_os = "linux", target_os = "android")
))]
mod paired_ingress_tests {
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::Client;
    const BARRIER: &str = "fixture.barrier";

    fn check(condition: bool) -> Result<(), String> {
        if condition {
            Ok(())
        } else {
            Err("keyboard fixture assertion failed".into())
        }
    }
    fn no_detail(_: impl std::fmt::Debug) -> String {
        "keyboard fixture operation failed".into()
    }

    async fn select(
        service: &CenteralService,
        policy: LocalIntegrationPolicy,
    ) -> Result<(), String> {
        let runtime = &service.local_integrations;
        runtime
            .apply(service, policy.clone())
            .await
            .map_err(no_detail)?;
        let state = service.state.lock().await;
        let owner = runtime
            .admission(
                &state.local_public_key,
                &LocalPackageAuthorization {
                    principal: policy.principal(),
                    policy: Some(policy),
                },
            )
            .map_err(no_detail)?;
        runtime
            .keyboard_selection
            .lock()
            .map_err(no_detail)?
            .select_test_owner(&owner)?;
        Ok(())
    }
    async fn consume(service: &CenteralService, peer: [u8; 32]) -> Option<Proof> {
        let state = service.state.lock().await;
        let generation = service.network.as_ref()?.connection_generation(&peer)?;
        let selection = service.local_integrations.keyboard_selection.lock().ok()?;
        let scoped = selection.context(service)?;
        consume_current_offer(&scoped, &state, peer, generation, selection.lease).ok()
    }
    async fn barrier(
        sender: &Client,
        receiver: &Client,
        target: &Target,
        id: u8,
    ) -> Result<(), String> {
        sender
            .send_message(target.clone(), BARRIER, vec![id])
            .await
            .map_err(no_detail)?;
        loop {
            let events = receiver.poll_events(0, 128).await.map_err(no_detail)?;
            check(!events.iter().any(
                |row| matches!(&row.event, Event::Message{protocol,..} if protocol==PROTOCOL),
            ))?;
            if events.iter().any(|row|matches!(&row.event, Event::Message{protocol,payload,..} if protocol==BARRIER && payload==&vec![id])) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
        pair.setup().await?;
        let sender = pair.pair().client(0, APP).await?;
        let receiver = pair.pair().client(1, APP).await?;
        // Synthetic registration only; production must register through a
        // distinct typed reviewed platform path, not this normal SDK call.
        for client in [&sender, &receiver] {
            client
                .register_app("owned fixture", vec![PROTOCOL.into(), BARRIER.into()])
                .await
                .map_err(no_detail)?;
        }
        let service = pair.service(1)?;
        let from = pair.pair().side(0)?;
        let to = pair.pair().side(1)?;
        let peer = decode_public_key(&from.device_id)?;
        let target = Target::Device {
            device_id: to.device_id,
        };
        let mut p = LocalIntegrationPolicy {
            schema_version: 3,
            package_name: PACKAGE.into(),
            uid: 11069,
            signer_sha256: vec![SIGNER.into()],
            account_id: to.account_id,
            revision: 1,
            status: LocalPolicyStatus::Active,
            scopes: BTreeSet::from([LocalIntegrationScope::KeyboardSync]),
            resources: vec![],
            connection_rules: vec![LocalConnectionRule {
                target: Target::Device {
                    device_id: from.device_id.clone(),
                },
                protocols: vec![PROTOCOL.into()],
                tunnel_ids: TUNNELS.map(str::to_string).to_vec(),
                allow_incoming: true,
                allow_outgoing: true,
            }],
            publication_rules: vec![],
            sharing_approvals: vec![],
        };
        select(&service, p.clone()).await?;

        // Genuine encrypted peer message, not fabricated ingress provenance.
        let payload = format!("{}:{}", from.device_id, "e".repeat(128)).into_bytes();
        sender
            .send_message(target.clone(), PROTOCOL, payload.clone())
            .await
            .map_err(no_detail)?;
        barrier(&sender, &receiver, &target, 1).await?;
        check(
            consume(&service, peer)
                .await
                .is_some_and(|proof| proof.as_ascii() == &[b'e'; 128]),
        )?;
        check(consume(&service, peer).await.is_none())?;

        // Same authenticated sender, mismatched claimed device and malformed proof.
        let foreign = format!("{}:{}", "f".repeat(64), "e".repeat(128)).into_bytes();
        sender
            .send_message(target.clone(), PROTOCOL, foreign)
            .await
            .map_err(no_detail)?;
        sender
            .send_message(target.clone(), PROTOCOL, vec![1])
            .await
            .map_err(no_detail)?;
        barrier(&sender, &receiver, &target, 2).await?;
        check(consume(&service, peer).await.is_none())?;

        sender
            .send_message(target.clone(), PROTOCOL, payload.clone())
            .await
            .map_err(no_detail)?;
        barrier(&sender, &receiver, &target, 3).await?;
        // Selection turnover under same grant must retire the old offer.
        select(&service, p.clone()).await?;
        check(consume(&service, peer).await.is_none())?;

        sender
            .send_message(target.clone(), PROTOCOL, payload.clone())
            .await
            .map_err(no_detail)?;
        barrier(&sender, &receiver, &target, 4).await?;
        // Actual production selection path: fresh lease from reviewed grant,
        // not caller-controlled fixture selector. A delayed old retire must
        // not invalidate the replacement selected owner.
        let auth = LocalPackageAuthorization {
            principal: p.principal(),
            policy: Some(p.clone()),
        };
        let first = select_reviewed_owner(&service, &p.account_id, auth.clone(), 1).await?;
        let same = select_reviewed_owner(&service, &p.account_id, auth.clone(), 1).await?;
        check(first.lease == same.lease)?;
        abandon_selection_attempt(&service, &p.account_id, &p.principal(), p.revision, 1)?;
        let second = select_reviewed_owner(&service, &p.account_id, auth, 2).await?;
        check(second.lease != first.lease)?;
        abandon_selection_attempt(&service, &p.account_id, &p.principal(), p.revision, 1)?;
        retire_selected_owner(&service, &p.account_id, &p.principal(), first.lease)?;
        let fence = |lease| KeyboardCallFence {
            account: p.account_id.clone(),
            principal: p.principal(),
            revision: p.revision,
            lease,
        };
        check(wait_offer_hint(&service, fence(first.lease), 0).await.is_err())?;
        sender.send_message(target.clone(), PROTOCOL, payload.clone()).await.map_err(no_detail)?;
        barrier(&sender, &receiver, &target, 40).await?;
        let notice = wait_offer_hint(&service, fence(second.lease), second.offer_version).await?;
        check(notice.available && notice.version > second.offer_version)?;
        check(consume(&service, peer).await.is_some())?;
        check(!wait_offer_hint(&service, fence(second.lease), second.offer_version).await?.available)?;
        // Real original active grant retirement, not simulated policy equality.
        p.revision = 2;
        p.status = LocalPolicyStatus::Revoked;
        p.scopes.clear();
        p.connection_rules.clear();
        service
            .local_integrations
            .apply(&service, p)
            .await
            .map_err(no_detail)?;
        check(consume(&service, peer).await.is_none())?;
        sender
            .send_message(target.clone(), PROTOCOL, payload)
            .await
            .map_err(no_detail)?;
        barrier(&sender, &receiver, &target, 5).await?;
        check(consume(&service, peer).await.is_none())?;
        let state = service.state.lock().await;
        check(!state.events.get(APP).is_some_and(|records| {
            records
                .iter()
                .any(|r| matches!(&*r.event,Event::Message{protocol,..} if protocol==PROTOCOL))
        }))?;
        Ok(())
    }

    async fn exercise_auto_enrolled_peer(pair:&mut OwnedMeshPair,stage:&std::cell::Cell<&'static str>)->Result<(),String>{
        stage.set("pair setup");
        pair.setup().await?;
        stage.set("original clients");
        let original=pair.pair().client(0,APP).await?;
        let receiver=pair.pair().client(1,APP).await?;
        stage.set("original registration");
        for client in [&original,&receiver]{
            client.register_app("owned fixture",vec![PROTOCOL.into(),BARRIER.into()]).await.map_err(no_detail)?;
        }
        let service=pair.service(1)?;
        let from=pair.pair().side(0)?;
        let to=pair.pair().side(1)?;
        let original_peer=decode_public_key(&from.device_id)?;
        let target=Target::Device{device_id:to.device_id.clone()};
        let policy=LocalIntegrationPolicy{
            schema_version:3,package_name:PACKAGE.into(),uid:11069,signer_sha256:vec![SIGNER.into()],
            account_id:to.account_id.clone(),revision:1,status:LocalPolicyStatus::Active,
            scopes:BTreeSet::from([LocalIntegrationScope::KeyboardSync]),resources:vec![],
            connection_rules:vec![LocalConnectionRule{
                target:Target::Device{device_id:from.device_id.clone()},
                protocols:vec![PROTOCOL.into()],tunnel_ids:TUNNELS.map(str::to_string).to_vec(),
                allow_incoming:true,allow_outgoing:true,
            }],publication_rules:vec![],sharing_approvals:vec![],
        };
        stage.set("reviewed grant apply");
        service.local_integrations.apply(&service,policy.clone()).await.map_err(no_detail)?;
        stage.set("production selection");
        let selected=select_reviewed_owner(&service,&policy.account_id,LocalPackageAuthorization{
            principal:policy.principal(),policy:Some(policy.clone())
        },1).await?;
        let fence=||KeyboardCallFence{account:policy.account_id.clone(),principal:policy.principal(),
            revision:policy.revision,lease:selected.lease};
        let old_payload=format!("{}:{}",from.device_id,"e".repeat(128)).into_bytes();
        stage.set("original first message");
        original.send_message(target.clone(),PROTOCOL,old_payload.clone()).await.map_err(no_detail)?;
        stage.set("original first barrier");
        barrier(&original,&receiver,&target,1).await?;
        stage.set("original first hint");
        let first=wait_offer_hint(&service,fence(),selected.offer_version).await?;
        stage.set("original first available");
        check(first.available)?;

        // Real third transport holds the same test account key, but was never
        // the reviewed target. Its enrollment occurs through user's exact
        // current signed AccountHello logic, not a manually inserted device.
        stage.set("fresh transport actual auto-enrollment");
        let new_peer=pair.auto_enroll_keyboard_test_peer(1).await?;
        stage.set("newcomer client");
        let newcomer=pair.pair().client(2,APP).await?;
        stage.set("newcomer registration");
        newcomer.register_app("owned fixture",vec![PROTOCOL.into(),BARRIER.into()]).await.map_err(no_detail)?;
        stage.set("newcomer current transport");
        {
            let state=service.state.lock().await;
            let g=service.network.as_ref().ok_or("owned network absent")?
                .connection_generation(&new_peer).ok_or("owned new generation absent")?;
            let selection=service.local_integrations.keyboard_selection.lock().map_err(no_detail)?;
            let scoped=selection.context(&service).ok_or("owned selection absent")?;
            // Prove current same-account authenticated transport/record alone
            // really passes the general peer predicate; exact reviewed grant
            // must be the separate denial before any effect.
            stage.set("newcomer generally authenticated");
            check(verify_peer(&service,&state,&policy.principal(),new_peer,g,selected.lease).is_ok())?;
            stage.set("newcomer exact grant denial");
            check(Context::with_current(&scoped,&state,new_peer,g,selected.lease,|_|()).is_err())?;
        }
        let fresh_payload=format!("{}:{}",hex::encode(new_peer),"f".repeat(128)).into_bytes();
        stage.set("newcomer true prefix message");
        newcomer.send_message(target.clone(),PROTOCOL,fresh_payload.clone()).await.map_err(no_detail)?;
        stage.set("newcomer spoofed prefix message");
        newcomer.send_message(target.clone(),PROTOCOL,old_payload.clone()).await.map_err(no_detail)?;
        stage.set("newcomer first barrier");
        barrier(&newcomer,&receiver,&target,2).await?;
        // Newcomer cannot overwrite the original authenticated proof, nor
        // consume an offer through its own newly enrolled transport.
        // Check inbound messages did not overwrite the original before
        // deliberately exercising a synthetic invalid consume. That helper
        // intentionally retires any original offer on failed route admission.
        stage.set("original retained proof");
        check(consume(&service,original_peer).await.is_some_and(|p|p.as_ascii()==&[b'e';128]))?;
        stage.set("newcomer consume denial");
        check(consume(&service,new_peer).await.is_none())?;
        stage.set("original second message");
        original.send_message(target.clone(),PROTOCOL,old_payload).await.map_err(no_detail)?;
        stage.set("original second barrier");
        barrier(&original,&receiver,&target,3).await?;
        stage.set("original second hint");
        let original_fresh=wait_offer_hint(&service,fence(),first.version).await?;
        stage.set("original second available");
        check(original_fresh.available)?;
        stage.set("reviewed old revoke client");
        let control=pair.pair().client(1,"owned.goodput.control").await?;
        stage.set("reviewed old revoke");
        control.revoke_device(&from.device_id).await.map_err(no_detail)?;
        // Actual revoke of reviewed old transport while new same-account
        // device remains linked. No implicit substitution or forward port.
        stage.set("revoked original Open denial");
        check(service.open_keyboard_forward_for(fence()).await.is_err())?;
        stage.set("revoked original Wake denial");
        check(service.wake_keyboard_forward_for(fence()).await.is_err())?;
        stage.set("revoked old proof denial");
        check(consume(&service,original_peer).await.is_none())?;
        stage.set("newcomer after revoke message");
        newcomer.send_message(target.clone(),PROTOCOL,fresh_payload).await.map_err(no_detail)?;
        stage.set("newcomer after revoke barrier");
        barrier(&newcomer,&receiver,&target,4).await?;
        check(consume(&service,new_peer).await.is_none())?;
        stage.set("exact selection retire");
        retire_selected_owner(&service,&policy.account_id,&policy.principal(),selected.lease)?;
        stage.set("retired hint denial");
        check(wait_offer_hint(&service,fence(),original_fresh.version).await.is_err())?;
        Ok(())
    }

    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    #[ignore="owned actual signed auto-enrollment and exact keyboard grant/revoke fixture"]
    async fn auto_enrolled_same_account_peer_cannot_inherit_reviewed_keyboard_grant(){
        let mut pair=OwnedMeshPair::new().expect("owned fixture");
        let stage=std::cell::Cell::new("initial");
        let result={
            let future=exercise_auto_enrolled_peer(&mut pair,&stage);
            tokio::pin!(future);
            let guarded=std::future::poll_fn(|cx|match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||future.as_mut().poll(cx))){
                Ok(x)=>x,Err(_)=>std::task::Poll::Ready(Err("fixture panic".into())),
            });
            tokio::time::timeout(Duration::from_secs(120),guarded).await
        };
        let cleanup=tokio::time::timeout(Duration::from_secs(60),pair.cleanup()).await;
        assert!(matches!(cleanup,Ok(Ok(())))&&pair.owned_remaining().is_empty(),"owned fixture cleanup incomplete");
        assert!(matches!(result,Ok(Ok(()))),"owned auto-enrolled keyboard fixture failed at {}",stage.get());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "owned authenticated pairing and transport fixture, no external endpoint"]
    async fn actual_typed_ingress_is_live_single_consume_and_never_generic_event() {
        let mut pair = OwnedMeshPair::new().expect("owned fixture");
        let result = {
            let future = exercise(&mut pair);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(x) => x,
                    Err(_) => std::task::Poll::Ready(Err("fixture panic".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(90), guarded).await
        };
        // Always await retained original actual fixture teardown; report
        // unknown cleanup rather than declaring a pass after timeout.
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned fixture cleanup incomplete"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "keyboard live ingress qualification failed"
        );
    }
}
