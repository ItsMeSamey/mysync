//! Incoming binary transport admission binds an existing host approval; it adds no user permission.
use super::vpn_session_scope::{
    Outcome, validate_local_group_membership, validate_terminal_session,
};
use super::{CenteralService, ServiceState};
#[cfg(test)]
use centeral_sdk::vpn::{ExitDestinationPolicy, ExitNetwork};
use centeral_sdk::{
    protocol::{SessionStatus, SessionTransport, Target},
    vpn::PROTOCOL,
};
use centeral_vpn::negotiation::Control;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_HOST_LEASE_SECS: u64 = 3600;
use centeral_sdk::protocol::SessionPeerRecord;
use centeral_sdk::vpn::{AdmittedVpnSession, PacketDirection};
use centeral_sdk::vpn_packet_lane::{
    IncomingVpnPacketAdmission, IncomingVpnPacketApproval, IncomingVpnPacketBinding,
};
use centeral_vpn::negotiation::HostNegotiation;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_HOST_RECORDS: usize = 128;
const HELLO_LIFETIME: Duration = Duration::from_secs(20);
#[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
const RETAINED_REVIEW_LIFETIME: Duration = Duration::from_secs(120);
#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope {
    app: String,
    account: String,
    session: String,
    peer: SessionPeerRecord,
    generation: u64,
    target: Target,
    system_dns_metadata: Option<[Option<String>; 2]>,
}
#[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
#[derive(Clone, Default)]
pub(super) struct IncomingLaneLifetime(Arc<Mutex<Option<std::sync::Weak<()>>>>);
#[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
#[derive(Debug, PartialEq, Eq)]
pub enum IncomingLaneRetirement {
    Waiting,
    NeverAdmitted,
    HandlerExited,
}
#[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
impl IncomingLaneLifetime {
    pub(super) fn observe(&self, witness: std::sync::Weak<()>) -> Outcome<()> {
        let mut original = self
            .0
            .lock()
            .map_err(|_| "incoming lane witness unavailable")?;
        if original
            .as_ref()
            .is_some_and(|last| last.strong_count() != 0)
        {
            return Err("previous incoming lane still retiring");
        }
        *original = Some(witness);
        Ok(())
    }
    pub(super) fn after_withdrawal(&self) -> Outcome<IncomingLaneRetirement> {
        let original = self
            .0
            .lock()
            .map_err(|_| "incoming lane witness unavailable")?;
        Ok(match original.as_ref() {
            None => IncomingLaneRetirement::NeverAdmitted,
            Some(witness) if witness.strong_count() == 0 => IncomingLaneRetirement::HandlerExited,
            Some(_) => IncomingLaneRetirement::Waiting,
        })
    }
}
struct Record {
    #[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
    lane_lifetime: IncomingLaneLifetime,
    scope: Scope,
    hello: Option<Control>,
    admission: Option<IncomingVpnPacketAdmission>,
    negotiation: Option<HostNegotiation>,
    configured: Option<Control>,
    established: Option<Control>,
    configured_observed: bool,
    established_observed: bool,
    revoked: Arc<AtomicBool>,
    deadline: Instant,
    retained_system_dns_review: Option<IncomingVpnPacketApproval>,
    connection: Option<crate::net::ConnectionGenerationGuard>,
}
/// Incoming-only state. Its owner does not require a kernel or client underlay actor.
pub(super) struct IncomingHostAuthority {
    network: Arc<crate::net::Swarm>,
    peer_accounts: Arc<RwLock<HashMap<[u8; 32], String>>>,
    incoming: Mutex<BTreeMap<String, Record>>,
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    retirement: std::sync::OnceLock<std::sync::Weak<super::runtime_retirement::Retirement>>,
}

impl IncomingHostAuthority {
    pub(super) fn new(
        network: Arc<crate::net::Swarm>,
        peer_accounts: Arc<RwLock<HashMap<[u8; 32], String>>>,
    ) -> Self {
        Self {
            network,
            peer_accounts,
            incoming: Mutex::new(BTreeMap::new()),
            #[cfg(all(target_os = "android", feature = "android-exit-host"))]
            retirement: std::sync::OnceLock::new(),
        }
    }
}
#[cfg(all(target_os = "android", feature = "android-exit-host"))]
pub(super) struct AndroidSendEpoch {
    pub(super) peer: [u8; 32],
    pub(super) generation: u64,
    marker: Arc<AtomicBool>,
}

#[cfg(all(target_os = "android", feature = "android-exit-host"))]
impl IncomingHostAuthority {
    pub(super) fn bind_android_retirement(
        &self,
        owner: &Arc<super::runtime_retirement::Retirement>,
    ) -> Result<(), String> {
        self.retirement
            .set(Arc::downgrade(owner))
            .map_err(|_| "Android exit owner already bound".into())
    }

    pub(super) fn with_android_active<T>(
        &self,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let owner = self
            .retirement
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or("Original Android exit runtime absent")?;
        owner.with_active_admission(action)
    }

    pub(super) fn android_send_epoch(
        &self,
        state: &ServiceState,
        app: &str,
        id: &str,
    ) -> Outcome<AndroidSendEpoch> {
        let scope = self.incoming_scope(state, app, id)?;
        let ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let record = ledger.get(id).ok_or("original incoming Hello absent")?;
        if record.scope != scope || dead(record) || record.admission.is_none() {
            return Err("original incoming approval unavailable");
        }
        let peer = hex::decode(&scope.peer.device_id)
            .map_err(|_| "invalid incoming peer")?
            .try_into()
            .map_err(|_| "invalid incoming peer")?;
        Ok(AndroidSendEpoch {
            peer,
            generation: scope.generation,
            marker: record.revoked.clone(),
        })
    }

    pub(super) fn android_reviewed_control_epoch(
        &self,
        state: &ServiceState,
        app: &str,
        marker: &Arc<AtomicBool>,
        admission: &IncomingVpnPacketAdmission,
    ) -> Outcome<AndroidSendEpoch> {
        let id = &admission.approval.session_id;
        let expected = self.android_send_epoch(state, app, id)?;
        let ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let original = ledger.get(id).ok_or("original incoming approval absent")?;
        if !Arc::ptr_eq(marker, &expected.marker)
            || original.admission.as_ref() != Some(admission)
            || dead(original)
        {
            return Err("reviewed Android exit control approval changed");
        }
        Ok(expected)
    }

    pub(super) fn validate_android_send_epoch(
        &self,
        state: &ServiceState,
        app: &str,
        id: &str,
        expected: &AndroidSendEpoch,
    ) -> Outcome<()> {
        let current = self.android_send_epoch(state, app, id)?;
        if current.peer != expected.peer
            || current.generation != expected.generation
            || !Arc::ptr_eq(&current.marker, &expected.marker)
        {
            return Err("original Android exit send epoch changed");
        }
        Ok(())
    }
}

fn now() -> Outcome<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| "system time unavailable")
}
fn dead(record: &Record) -> bool {
    dead_at(record, Instant::now())
}
fn dead_at(record: &Record, at: Instant) -> bool {
    record.revoked.load(Ordering::Acquire)
        || at >= record.deadline
        || record
            .admission
            .as_ref()
            .is_some_and(|a| now().map_or(true, |n| n >= a.approval.grant.expires_at_unix_seconds))
}
fn host_records_full(ledger: &BTreeMap<String, Record>) -> bool {
    ledger.len() >= MAX_HOST_RECORDS
}
fn original_admission(
    record: &Record,
    scope: &Scope,
    approval: &IncomingVpnPacketApproval,
) -> Outcome<Option<IncomingVpnPacketAdmission>> {
    if &record.scope != scope || dead(record) {
        return Err("original incoming admission revoked");
    }
    match &record.admission {
        Some(original) if &original.approval == approval => Ok(Some(original.clone())),
        Some(_) => Err("incoming grant retry changed original approval"),
        None => Ok(None),
    }
}
fn matches_established(record: &Record, scope: &Scope, binding: &IncomingVpnPacketBinding) -> bool {
    &record.scope == scope
        && !dead(record)
        && record.admission.as_ref() == Some(&binding.admission)
        && record.configured_observed
        && record.established_observed
        && record.configured.as_ref()
            == Some(&Control::Configured {
                nonce: binding.handshake_nonce.clone(),
                network: binding.admission.approval.network.clone(),
                access: binding.access,
            })
        && record.established.as_ref()
            == Some(&Control::Established {
                nonce: binding.handshake_nonce.clone(),
            })
}
impl Record {
    fn invalidate(&mut self) {
        self.revoked.store(true, Ordering::Release);
        self.connection.take();
        self.retained_system_dns_review.take();
    }
    fn pins_original_session(&self) -> bool {
        self.admission.is_some() || self.scope.system_dns_metadata.is_some()
    }
    fn retain_terminal(&mut self, committed: bool) -> bool {
        self.invalidate();
        !committed && self.pins_original_session()
    }
    fn retain_open(&mut self, current_scope: bool, at: Instant) -> bool {
        if !current_scope || dead_at(self, at) {
            self.invalidate();
        }
        // An original selected system-DNS session cannot acquire a later first Hello
        // after expiry or revocation. Its capped slot clears on ordinary terminal Close.
        self.pins_original_session() || !dead_at(self, at)
    }
    fn matches_review(
        &self,
        scope: &Scope,
        approval: &IncomingVpnPacketApproval,
        at: Instant,
    ) -> bool {
        &self.scope == scope
            && !dead_at(self, at)
            && scope.peer == approval.peer
            && scope.account == approval.account_public_key
            && self
                .hello
                .as_ref()
                .and_then(Control::hello_parts)
                .is_some_and(|(_, access, system_dns)| {
                    access == approval.grant.destination_policy
                        && system_dns == approval.network.uses_android_system_dns()
                        && system_dns == scope.system_dns_metadata.is_some()
                })
    }
    fn retained_review_matches(&self, approval: &IncomingVpnPacketApproval) -> bool {
        !approval.network.uses_android_system_dns()
            || self.retained_system_dns_review.as_ref() == Some(approval)
    }
    fn allows_reviewed_admission(
        &self,
        scope: &Scope,
        approval: &IncomingVpnPacketApproval,
        marker: &Arc<AtomicBool>,
        at: Instant,
    ) -> bool {
        Arc::ptr_eq(marker, &self.revoked)
            && self.matches_review(scope, approval, at)
            && self.retained_review_matches(approval)
    }
    #[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
    fn retain_system_dns_review(
        &mut self,
        scope: &Scope,
        approval: &IncomingVpnPacketApproval,
        marker: &Arc<AtomicBool>,
        at: Instant,
    ) -> Outcome<()> {
        if !Arc::ptr_eq(marker, &self.revoked)
            || self.admission.is_some()
            || !approval.network.uses_android_system_dns()
            || !self.matches_review(scope, approval, at)
        {
            return Err("original Android system DNS review changed or expired");
        }
        if self.retained_system_dns_review.is_some() {
            return if self.retained_review_matches(approval) {
                Ok(())
            } else {
                Err("original Android system DNS review is already retained")
            };
        }
        // The unapproved deadline still starts at the first authenticated Hello.
        self.deadline += RETAINED_REVIEW_LIFETIME - HELLO_LIFETIME;
        self.retained_system_dns_review = Some(approval.clone());
        Ok(())
    }
    fn observe_hello(&mut self, control: Control) -> Outcome<()> {
        if self
            .hello
            .as_ref()
            .is_some_and(|original| original != &control)
        {
            self.invalidate();
            return Err("incoming VPN Hello cannot replace original negotiation");
        }
        if control.hello_parts().is_none() {
            return Err("expected incoming Hello");
        }
        self.hello = Some(control.clone());
        if let Some(negotiation) = self.negotiation.as_mut() {
            let reply = negotiation
                .handle(control)
                .map_err(|_| "incoming Hello exceeds approval")?;
            if self
                .configured
                .as_ref()
                .is_some_and(|original| original != &reply)
            {
                self.invalidate();
                return Err("incoming VPN configuration changed");
            }
            self.configured = Some(reply);
        }
        Ok(())
    }
}
impl IncomingHostAuthority {
    fn incoming_scope(&self, state: &ServiceState, app: &str, id: &str) -> Outcome<Scope> {
        if !CenteralService::app_accepts_protocol(state, app, PROTOCOL) {
            return Err("VPN application registration revoked");
        }
        let session = state
            .sessions
            .iter()
            .find(|s| s.id == id && s.owner_app == app)
            .ok_or("incoming VPN session not owned")?;
        if session.protocol != PROTOCOL
            || session.transport != SessionTransport::Datagram
            || session.status != SessionStatus::Open
        {
            return Err("incoming VPN session is not accepted and open");
        }
        let routes = state
            .session_routes
            .get(id)
            .ok_or("incoming VPN route absent")?;
        let [route] = routes.as_slice() else {
            return Err("incoming VPN route ambiguous");
        };
        if route.initiated_by_local || route.status != SessionStatus::Open {
            return Err("incoming VPN direction changed");
        }
        // Incoming targets identify this recipient, not the remote caller. Reuse
        // the actual SessionRequest admission predicate, never outgoing targeting.
        if !CenteralService::incoming_target_allowed(
            state,
            &route.account_public_key,
            &session.target,
        ) {
            return Err("incoming VPN target permission revoked");
        }
        validate_local_group_membership(state, &session.target)?;
        let device = route
            .device_id
            .as_ref()
            .ok_or("incoming VPN peer device absent")?;
        let peer: [u8; 32] = hex::decode(device)
            .map_err(|_| "invalid incoming peer")?
            .try_into()
            .map_err(|_| "invalid incoming peer")?;
        if self
            .peer_accounts
            .read()
            .map_err(|_| "peer identity registry unavailable")?
            .get(&peer)
            != Some(&route.account_public_key)
        {
            return Err("incoming peer lacks current authenticated account");
        }
        let generation = self
            .network
            .connection_generation(&peer)
            .ok_or("incoming peer disconnected")?;
        #[cfg(all(target_os = "android", feature = "android-exit-host"))]
        let system_dns_metadata = (app == super::android_exit_host::APP
            && session
                .metadata
                .get("vpn_dns_mode")
                .is_some_and(|mode| mode == "android_system_proxy"))
        .then(|| {
            [
                session.metadata.get("vpn_dns_endpoint").cloned(),
                session.metadata.get("vpn_dns_revision").cloned(),
            ]
        });
        #[cfg(not(all(target_os = "android", feature = "android-exit-host")))]
        let system_dns_metadata = None;
        Ok(Scope {
            app: app.into(),
            account: state.local_public_key.clone(),
            session: id.into(),
            peer: SessionPeerRecord {
                session_id: id.into(),
                account_public_key: route.account_public_key.clone(),
                device_id: device.clone(),
                initiated_by_local: false,
            },
            generation,
            target: session.target.clone(),
            system_dns_metadata,
        })
    }
    fn new_host_record(&self, scope: Scope) -> Outcome<Record> {
        let revoked = Arc::new(AtomicBool::new(false));
        let signal = revoked.clone();
        let peer: [u8; 32] = hex::decode(&scope.peer.device_id)
            .map_err(|_| "invalid incoming peer")?
            .try_into()
            .map_err(|_| "invalid incoming peer")?;
        let connection = self
            .network
            .watch_connection_generation(peer, scope.generation, move || {
                signal.store(true, Ordering::Release);
            })
            .map_err(|_| "incoming peer generation changed")?;
        Ok(Record {
            #[cfg(any(test, all(target_os = "android", feature = "android-exit-host")))]
            lane_lifetime: Default::default(),
            scope,
            hello: None,
            admission: None,
            negotiation: None,
            configured: None,
            established: None,
            configured_observed: false,
            established_observed: false,
            revoked,
            deadline: Instant::now() + HELLO_LIFETIME,
            retained_system_dns_review: None,
            connection: Some(connection),
        })
    }
    pub(super) fn reconcile_incoming(&self, state: &ServiceState) {
        self.reconcile_records(state, true);
    }
    fn reconcile_records(&self, state: &ServiceState, forget_terminal: bool) {
        let mut ledger = self.incoming.lock().unwrap_or_else(|e| e.into_inner());
        ledger.retain(|id, record| {
            if validate_terminal_session(state, &record.scope.app, id).is_ok() {
                return record.retain_terminal(forget_terminal);
            }
            let current = self.incoming_scope(state, &record.scope.app, id);
            record.retain_open(current.as_ref() == Ok(&record.scope), Instant::now())
        });
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    pub(super) fn eligible_hellos(
        &self,
        state: &ServiceState,
        app: &str,
    ) -> Outcome<Vec<(String, SessionPeerRecord, Arc<AtomicBool>, bool)>> {
        let candidates: Vec<_> = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?
            .values()
            .filter(|r| r.scope.app == app && r.admission.is_none() && !dead(r))
            .filter_map(|r| {
                let (_, access, system_dns) = r.hello.as_ref()?.hello_parts()?;
                (access == centeral_sdk::vpn::ExitDestinationPolicy::InternetOnly
                    && system_dns == r.scope.system_dns_metadata.is_some())
                .then(|| (r.scope.clone(), r.revoked.clone(), system_dns))
            })
            .collect();
        Ok(candidates
            .into_iter()
            .filter_map(|(scope, marker, system_dns)| {
                (self.incoming_scope(state, app, &scope.session).as_ref() == Ok(&scope))
                    .then_some((scope.account, scope.peer, marker, system_dns))
            })
            .collect())
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    pub(super) fn invalidate_before_persist(&self, state: &ServiceState) {
        self.reconcile_records(state, false);
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    fn review_scope(
        &self,
        state: &ServiceState,
        app: &str,
        approval: &IncomingVpnPacketApproval,
    ) -> Outcome<Scope> {
        approval
            .grant
            .expires_at_unix_seconds
            .checked_sub(now()?)
            .filter(|s| *s > 0 && *s <= MAX_HOST_LEASE_SECS)
            .ok_or("incoming approval expired or outside lease bound")?;
        self.incoming_scope(state, app, &approval.session_id)
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    pub(super) fn review_marker(
        &self,
        state: &ServiceState,
        app: &str,
        approval: &IncomingVpnPacketApproval,
        require_retained: bool,
    ) -> Outcome<(Arc<AtomicBool>, IncomingLaneLifetime)> {
        let scope = self.review_scope(state, app, approval)?;
        let ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let record = ledger
            .get(&approval.session_id)
            .ok_or("original incoming Hello is absent")?;
        if !record.matches_review(&scope, approval, Instant::now())
            || record.admission.is_some()
            || (require_retained && !record.retained_review_matches(approval))
        {
            return Err("incoming Hello no longer matches requested review");
        }
        Ok((record.revoked.clone(), record.lane_lifetime.clone()))
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    pub(super) fn retain_system_dns_review(
        &self,
        state: &ServiceState,
        app: &str,
        approval: &IncomingVpnPacketApproval,
        marker: &Arc<AtomicBool>,
    ) -> Outcome<()> {
        let scope = self.review_scope(state, app, approval)?;
        let mut ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let record = ledger
            .get_mut(&approval.session_id)
            .ok_or("original incoming Hello is absent")?;
        record.retain_system_dns_review(&scope, approval, marker, Instant::now())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn register_incoming(
        &self,
        state: &ServiceState,
        app: &str,
        approval: IncomingVpnPacketApproval,
    ) -> Outcome<IncomingVpnPacketAdmission> {
        self.register_checked(state, app, approval, None)
    }

    pub(super) fn register_checked(
        &self,
        state: &ServiceState,
        app: &str,
        approval: IncomingVpnPacketApproval,
        reviewed: Option<&Arc<AtomicBool>>,
    ) -> Outcome<IncomingVpnPacketAdmission> {
        if approval.network.uses_android_system_dns() && reviewed.is_none() {
            return Err("Android system DNS requires the original Android review");
        }
        approval
            .validate()
            .map_err(|_| "invalid existing incoming approval")?;
        let scope = self.incoming_scope(state, app, &approval.session_id)?;
        if approval.account_public_key != scope.account || approval.peer != scope.peer {
            return Err("incoming approval owner changed");
        }
        let seconds = approval
            .grant
            .expires_at_unix_seconds
            .checked_sub(now()?)
            .filter(|s| *s > 0 && *s <= MAX_HOST_LEASE_SECS)
            .ok_or("incoming approval expired or outside lease bound")?;
        let session = state
            .sessions
            .iter()
            .find(|s| s.id == approval.session_id && s.owner_app == app)
            .ok_or("incoming session absent")?;
        AdmittedVpnSession::admit(
            app,
            session,
            &scope.peer,
            approval.grant.clone(),
            approval.network.clone(),
            now()?,
        )
        .map_err(|_| "incoming explicit grant is invalid")?;
        self.reconcile_incoming(state);
        let mut ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        if let Some(marker) = reviewed {
            let record = ledger
                .get(&approval.session_id)
                .ok_or("reviewed incoming Hello has retired")?;
            if !record.allows_reviewed_admission(&scope, &approval, marker, Instant::now()) {
                return Err("reviewed incoming Hello was replaced");
            }
        }
        if let Some(record) = ledger.get(&approval.session_id) {
            if let Some(original) = original_admission(record, &scope, &approval)? {
                return Ok(original);
            }
        } else {
            if host_records_full(&ledger) {
                return Err("incoming ledger capacity reached");
            }
            ledger.insert(approval.session_id.clone(), self.new_host_record(scope)?);
        }
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|_| "cannot allocate incoming admission identity")?;
        let admission = IncomingVpnPacketAdmission {
            admission_id: hex::encode(id),
            approval,
        };
        let record = ledger
            .get_mut(&admission.approval.session_id)
            .ok_or("incoming record absent")?;
        record.negotiation = Some(
            HostNegotiation::new(
                admission.approval.network.clone(),
                admission.approval.grant.destination_policy,
            )
            .map_err(|_| "incoming negotiation configuration invalid")?,
        );
        if let Some(hello) = record.hello.clone() {
            record.observe_hello(hello)?;
        }
        if admission.approval.network.uses_android_system_dns() && dead(record) {
            return Err("reviewed system DNS approval expired before admission");
        }
        record.deadline = Instant::now() + Duration::from_secs(seconds);
        record.admission = Some(admission.clone());
        Ok(admission)
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn query_incoming(
        &self,
        state: &ServiceState,
        app: &str,
        session: &str,
        grant: &str,
    ) -> Outcome<Option<IncomingVpnPacketAdmission>> {
        let scope = self.incoming_scope(state, app, session)?;
        self.reconcile_incoming(state);
        let ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let Some(record) = ledger.get(session) else {
            return Ok(None);
        };
        if record.scope != scope || dead(record) {
            return Err("original incoming admission revoked");
        }
        match &record.admission {
            Some(admission) if admission.approval.grant.grant_id == grant => {
                Ok(Some(admission.clone()))
            }
            Some(_) => Err("incoming session belongs to another original grant"),
            None => Ok(None),
        }
    }
    pub(crate) fn revoke_incoming(
        &self,
        state: &ServiceState,
        app: &str,
        session: &str,
        grant: &str,
        id: &str,
    ) -> Outcome<()> {
        let mut ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let record = ledger
            .get_mut(session)
            .ok_or("original incoming admission absent")?;
        if record.scope.app != app
            || record.scope.account != state.local_public_key
            || record
                .admission
                .as_ref()
                .is_none_or(|a| a.admission_id != id || a.approval.grant.grant_id != grant)
        {
            return Err("incoming revocation binding mismatch");
        }
        record.invalidate();
        Ok(())
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    pub(super) fn original_reply(
        &self,
        state: &ServiceState,
        app: &str,
        marker: &Arc<AtomicBool>,
        admission: &IncomingVpnPacketAdmission,
        ready: Option<&[u8]>,
    ) -> Outcome<(Vec<u8>, String, centeral_sdk::vpn::ExitDestinationPolicy)> {
        let scope = self.incoming_scope(state, app, &admission.approval.session_id)?;
        let ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let r = ledger
            .get(&scope.session)
            .ok_or("original incoming host admission is absent")?;
        if r.scope != scope
            || dead(r)
            || !Arc::ptr_eq(marker, &r.revoked)
            || r.admission.as_ref() != Some(admission)
        {
            return Err("original incoming host admission changed");
        }
        let Some(configured @ Control::Configured { nonce, access, .. }) = &r.configured else {
            return Err("original incoming host configuration is absent");
        };
        let frame = if let Some(bytes) = ready {
            if !r.configured_observed
                || Control::decode(bytes).ok()
                    != Some(Control::Ready {
                        nonce: nonce.clone(),
                    })
            {
                return Err("original incoming Ready does not match configured host");
            }
            match &r.established {
                Some(frame @ Control::Established { nonce: actual }) if actual == nonce => frame,
                _ => return Err("original authenticated Ready is absent"),
            }
        } else {
            configured
        };
        Ok((
            frame.encode().map_err(|_| "invalid original host reply")?,
            nonce.clone(),
            *access,
        ))
    }
    pub(crate) fn validate_incoming_binding(
        &self,
        state: &ServiceState,
        app: &str,
        binding: &IncomingVpnPacketBinding,
    ) -> Outcome<()> {
        binding
            .validate()
            .map_err(|_| "invalid incoming packet binding")?;
        let scope = self.incoming_scope(state, app, binding.session_id())?;
        let ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let record = ledger
            .get(binding.session_id())
            .ok_or("incoming approval absent")?;
        if !matches_established(record, &scope, binding) {
            return Err("incoming lane has no exact approved established handshake");
        }
        Ok(())
    }
    #[cfg(all(target_os = "android", feature = "android-exit-host"))]
    pub(super) fn observe_lane(
        &self,
        state: &ServiceState,
        app: &str,
        binding: &IncomingVpnPacketBinding,
        witness: std::sync::Weak<()>,
    ) -> Outcome<()> {
        let scope = self.incoming_scope(state, app, binding.session_id())?;
        let ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let record = ledger
            .get(binding.session_id())
            .ok_or("original incoming approval absent")?;
        if !matches_established(record, &scope, binding) {
            return Err("original incoming admission changed");
        }
        record.lane_lifetime.observe(witness)
    }
    pub(super) fn observe_host_incoming(
        &self,
        state: &ServiceState,
        app: &str,
        id: &str,
        peer: [u8; 32],
        bytes: &[u8],
    ) -> Outcome<()> {
        let scope = self.incoming_scope(state, app, id)?;
        if scope.peer.device_id != hex::encode(peer) {
            return Err("incoming control transport peer mismatch");
        }
        let Ok(control) = Control::decode(bytes) else {
            return Ok(());
        };
        self.reconcile_incoming(state);
        let mut ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        if !ledger.contains_key(id) {
            if control.hello_parts().is_none() {
                return Ok(());
            }
            // A full optional evidence cache cannot seize the legacy host path.
            // Explicit binary registration still rejects while the ledger is full.
            if host_records_full(&ledger) {
                return Ok(());
            }
            ledger.insert(id.into(), self.new_host_record(scope.clone())?);
        }
        let record = ledger.get_mut(id).ok_or("incoming evidence absent")?;
        if record.scope != scope || dead(record) {
            record.invalidate();
            return Err("incoming original peer changed");
        }
        // Legacy incoming owners retain their original control path. Evidence alone
        // never captures it or grants a binary lane; only explicit registration does.
        if record.admission.is_none() && control.hello_parts().is_none() {
            return Ok(());
        }
        match control {
            Control::Hello { .. } | Control::HelloSystemDns { .. } => record.observe_hello(control),
            Control::Ready { .. } if record.configured_observed => {
                let response = match record
                    .negotiation
                    .as_mut()
                    .ok_or("incoming approval absent")?
                    .handle(control)
                {
                    Ok(response) => response,
                    Err(_) => {
                        record.invalidate();
                        return Err("incoming Ready changed original nonce");
                    }
                };
                if record
                    .established
                    .as_ref()
                    .is_some_and(|old| old != &response)
                {
                    record.invalidate();
                    return Err("incoming Established changed");
                }
                record.established = Some(response);
                Ok(())
            }
            _ => {
                record.invalidate();
                Err("unexpected incoming VPN control")
            }
        }
    }
    pub(super) fn observe_host_outgoing(
        &self,
        state: &ServiceState,
        app: &str,
        id: &str,
        bytes: &[u8],
    ) -> Outcome<()> {
        let scope = self.incoming_scope(state, app, id)?;
        let mut ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let Some(record) = ledger.get_mut(id) else {
            return Ok(());
        };
        if record.admission.is_none() {
            return Ok(());
        }
        if record.scope != scope || dead(record) {
            record.invalidate();
            return Err("incoming host approval revoked");
        }
        if bytes.starts_with(b"CVPN") {
            if !record.established_observed {
                return Err("incoming host handshake not established");
            }
            let admission = record
                .admission
                .as_ref()
                .ok_or("incoming approval absent")?;
            let session = state
                .sessions
                .iter()
                .find(|s| s.id == id && s.owner_app == app)
                .ok_or("incoming session absent")?;
            let mut lease = AdmittedVpnSession::admit(
                app,
                session,
                &scope.peer,
                admission.approval.grant.clone(),
                admission.approval.network.clone(),
                now()?,
            )
            .map_err(|_| "incoming packet grant invalid")?;
            lease
                .restrict_to(
                    record
                        .negotiation
                        .as_ref()
                        .ok_or("incoming negotiation absent")?
                        .selected_access()
                        .map_err(|_| "incoming selected access absent")?,
                )
                .map_err(|_| "incoming selected policy invalid")?;
            lease
                .decode(id, bytes, PacketDirection::ToClient, now()?)
                .map_err(|_| "incoming host packet outside grant")?;
            return Ok(());
        }
        let control =
            Control::decode(bytes).map_err(|_| "invalid outgoing incoming-session control")?;
        if record.configured.as_ref() == Some(&control) {
            if matches!(control, Control::Rejected { .. }) {
                record.invalidate();
            } else {
                record.configured_observed = true;
            }
            return Ok(());
        }
        if record.established.as_ref() == Some(&control) && record.configured_observed {
            record.established_observed = true;
            return Ok(());
        }
        record.invalidate();
        Err("outgoing control differs from approved incoming negotiation")
    }
    pub(crate) fn incoming_repeat_reply(
        &self,
        state: &ServiceState,
        app: &str,
        binding: &IncomingVpnPacketBinding,
        bytes: &[u8],
    ) -> Outcome<Vec<u8>> {
        self.validate_incoming_binding(state, app, binding)?;
        let control = Control::decode(bytes).map_err(|_| "invalid repeated incoming control")?;
        let mut ledger = self
            .incoming
            .lock()
            .map_err(|_| "incoming ledger unavailable")?;
        let record = ledger
            .get_mut(binding.session_id())
            .ok_or("incoming record absent")?;
        if record.hello.as_ref() != Some(&control)
            && !matches!(&control, Control::Ready { nonce } if nonce == &binding.handshake_nonce)
        {
            record.invalidate();
            return Err("repeated incoming control changed binding");
        }
        record
            .negotiation
            .as_mut()
            .ok_or("incoming negotiation absent")?
            .handle(control)
            .map_err(|_| "repeated incoming handshake rejected")?
            .encode()
            .map_err(|_| "incoming control encoding failed")
    }
}

#[cfg(test)]
#[path = "vpn_incoming_authority_tests.rs"]
mod tests;
