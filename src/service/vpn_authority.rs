//! Private child module of service.rs. Uses actual ServiceState/session_routes.
//! Hook observer methods only after existing session/peer authentication succeeds.
#![forbid(unsafe_code)]
#[cfg(target_os = "linux")]
use super::underlay_actor::{Authority, Caller, Outcome, ProviderUnderlay, Work};
#[cfg(windows)]
use super::windows_underlay_ledger::WindowsUnderlay as ProviderUnderlay;
use super::{ServiceState, underlay_api::PrepareUnderlay};
#[cfg(windows)]
type Outcome<T> = Result<T, &'static str>;
#[cfg(target_os = "linux")]
use super::vpn_incoming_authority::IncomingHostAuthority;
use super::vpn_session_scope::{validate_local_group_membership, validate_terminal_session};
use centeral_sdk::{
    protocol::{SessionStatus, SessionTransport},
    vpn::{ClientConfiguration, ExitDestinationPolicy, ExitNetwork, PROTOCOL},
};
use centeral_vpn::negotiation::Control;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex, OnceLock, Weak},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, watch};

const MAX_NEGOTIATIONS: usize = 64;
const MAX_CLIENT_LEASE_SECS: u64 = 3600;
struct Negotiation {
    owner_app: String,
    local_account: String,
    peer_account: String,
    peer_device: String,
    connection_generation: u64,
    nonce: String,
    access: ExitDestinationPolicy,
    system_dns: bool,
    network: Option<ExitNetwork>,
    revoked: watch::Sender<bool>,
    _connection_lifetime: crate::net::ConnectionGenerationGuard,
}
/// One instance is retained by CenteralService, its underlay actor and RuntimeTasks.
/// No caller can insert a configured proof through the SDK request dispatcher.
pub(crate) struct ServiceVpnAuthority {
    #[cfg(target_os = "linux")]
    self_ref: Weak<ServiceVpnAuthority>,
    state: Arc<Mutex<ServiceState>>,
    network: Arc<crate::net::Swarm>,
    peer_accounts: Arc<std::sync::RwLock<std::collections::HashMap<[u8; 32], String>>>,
    negotiations: StdMutex<BTreeMap<String, Negotiation>>,
    #[cfg(target_os = "linux")]
    pub(super) incoming: IncomingHostAuthority,
    owner: OnceLock<Weak<ProviderUnderlay>>,
}
impl ServiceVpnAuthority {
    pub fn new(
        state: Arc<Mutex<ServiceState>>,
        network: Arc<crate::net::Swarm>,
        peer_accounts: Arc<std::sync::RwLock<std::collections::HashMap<[u8; 32], String>>>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|_self_ref| Self {
            #[cfg(target_os = "linux")]
            self_ref: _self_ref.clone(),
            state,
            #[cfg(target_os = "linux")]
            incoming: IncomingHostAuthority::new(network.clone(), peer_accounts.clone()),
            network,
            peer_accounts,
            negotiations: StdMutex::new(BTreeMap::new()),
            owner: OnceLock::new(),
        })
    }
    /// Complete before accepting underlay requests. Weak linkage avoids a service cycle.
    pub fn bind_owner(&self, owner: &Arc<ProviderUnderlay>) -> Outcome<()> {
        self.owner
            .set(Arc::downgrade(owner))
            .map_err(|_| "underlay authority owner already set")
    }
    pub(super) fn is_incoming(state: &ServiceState, session: &str) -> bool {
        state
            .session_routes
            .get(session)
            .is_some_and(|routes| matches!(routes.as_slice(), [route] if !route.initiated_by_local))
    }
    fn revoke(&self, session_id: &str, entry: &Negotiation) {
        // Gate closure precedes the watch and any event publication; no queued
        // service event or stalled application consumer can retain admission.
        if let Some(owner) = self.owner.get().and_then(Weak::upgrade) {
            owner.suspend_session(session_id);
        }
        entry.revoked.send_replace(true);
    }
    fn exact_peer<'a>(
        &self,
        state: &'a ServiceState,
        app: &str,
        session_id: &str,
    ) -> Outcome<(&'a super::SessionRoute, u64)> {
        if !super::CenteralService::app_accepts_protocol(state, app, PROTOCOL) {
            return Err("VPN application registration revoked");
        }
        let session = state
            .sessions
            .iter()
            .find(|session| session.id == session_id && session.owner_app == app)
            .ok_or("VPN session not owned by application")?;
        if session.protocol != PROTOCOL
            || session.transport != SessionTransport::Datagram
            || session.status != SessionStatus::Open
        {
            return Err("VPN session is not open");
        }
        let routes = state
            .session_routes
            .get(session_id)
            .ok_or("VPN peer route missing")?;
        let [route] = routes.as_slice() else {
            return Err("VPN peer route ambiguous");
        };
        if !route.initiated_by_local || route.status != SessionStatus::Open {
            return Err("VPN client peer not established");
        }
        super::CenteralService::validate_target(state, &session.target)
            .map_err(|_| "VPN target permission revoked")?;
        validate_local_group_membership(state, &session.target)?;
        if !super::CenteralService::target_session_routes(state, &session.target)
            .iter()
            .any(|allowed| {
                allowed.account_public_key == route.account_public_key
                    && allowed
                        .device_id
                        .as_ref()
                        .is_none_or(|device| route.device_id.as_ref() == Some(device))
            })
        {
            return Err("VPN target no longer includes original peer");
        }
        let device = route.device_id.as_ref().ok_or("VPN peer device missing")?;
        let peer: [u8; 32] = hex::decode(device)
            .map_err(|_| "invalid VPN peer device")?
            .try_into()
            .map_err(|_| "invalid VPN peer device")?;
        if self
            .peer_accounts
            .read()
            .map_err(|_| "VPN peer identity registry poisoned")?
            .get(&peer)
            != Some(&route.account_public_key)
        {
            return Err("VPN peer has no current authenticated account binding");
        }
        let generation = self
            .network
            .connection_generation(&peer)
            .ok_or("VPN peer disconnected")?;
        Ok((route, generation))
    }
    /// Invoke for the ORIGINAL authenticated local SessionSendDatagram after its
    /// session validation, while the actual ServiceState lock is held, before send.
    /// Failed send leaves only an unconfigured nonce, which cannot authorize Prepare.
    pub fn observe_outgoing(
        &self,
        state: &ServiceState,
        app: &str,
        session_id: &str,
        bytes: &[u8],
    ) -> Outcome<()> {
        if Self::is_incoming(state, session_id) {
            #[cfg(windows)]
            return Ok(());
            #[cfg(target_os = "linux")]
            return self
                .incoming
                .observe_host_outgoing(state, app, session_id, bytes);
        }
        let Ok(control) = Control::decode(bytes) else {
            return Ok(());
        };
        let Some((nonce, access, system_dns)) = control.hello_parts() else {
            return Ok(());
        };
        let (route, generation) = self.exact_peer(state, app, session_id)?;
        let device = route.device_id.as_ref().ok_or("VPN peer device missing")?;
        let mut entries = self
            .negotiations
            .lock()
            .map_err(|_| "VPN negotiation ledger poisoned")?;
        reap_terminal_orphan_negotiations(state, &mut entries);
        if let Some(existing) = entries.get(session_id) {
            if existing.nonce == nonce
                && existing.system_dns == system_dns
                && existing.access == access
                && existing.owner_app == app
                && existing.local_account == state.local_public_key
                && existing.peer_account == route.account_public_key
                && existing.peer_device == *device
                && existing.connection_generation == generation
                && !*existing.revoked.borrow()
            {
                return Ok(());
            }
            self.revoke(session_id, existing);
            return Err("VPN negotiation cannot replace original owner");
        }
        if entries.len() >= MAX_NEGOTIATIONS {
            return Err("VPN negotiation ledger full");
        }
        let (revoked, _) = watch::channel(false);
        let signal = revoked.clone();
        let owner = self
            .owner
            .get()
            .cloned()
            .ok_or("VPN authority owner unavailable")?;
        let revoked_session = session_id.to_owned();
        let peer: [u8; 32] = hex::decode(device)
            .map_err(|_| "invalid VPN peer device")?
            .try_into()
            .map_err(|_| "invalid VPN peer device")?;
        let lifetime = self
            .network
            .watch_connection_generation(peer, generation, move || {
                if let Some(owner) = owner.upgrade() {
                    owner.suspend_session(&revoked_session);
                }
                signal.send_replace(true);
            })
            .map_err(|_| "VPN peer generation closed during negotiation")?;
        entries.insert(
            session_id.into(),
            Negotiation {
                owner_app: app.into(),
                local_account: state.local_public_key.clone(),
                peer_account: route.account_public_key.clone(),
                peer_device: device.clone(),
                connection_generation: generation,
                nonce: nonce.to_owned(),
                access,
                system_dns,
                network: None,
                revoked,
                _connection_lifetime: lifetime,
            },
        );
        Ok(())
    }
    /// Invoke only in PeerFrame::SessionPayload after existing `valid` and exact
    /// authenticated peer checks, before payload moves into Event::SessionDatagram.
    /// `peer` is the network event's authenticated transport key, never payload metadata.
    pub fn observe_incoming(
        &self,
        state: &ServiceState,
        app: &str,
        session_id: &str,
        peer: [u8; 32],
        bytes: &[u8],
    ) -> Outcome<()> {
        if Self::is_incoming(state, session_id) {
            #[cfg(windows)]
            return Ok(());
            #[cfg(target_os = "linux")]
            return self
                .incoming
                .observe_host_incoming(state, app, session_id, peer, bytes);
        }
        let Ok(control) = Control::decode(bytes) else {
            return Ok(());
        };
        if !matches!(
            control,
            Control::Configured { .. } | Control::Rejected { .. }
        ) {
            return Ok(());
        }
        let (route, generation) = self.exact_peer(state, app, session_id)?;
        if route.device_id.as_deref() != Some(hex::encode(peer).as_str()) {
            return Err("VPN configuration peer mismatch");
        }
        let mut entries = self
            .negotiations
            .lock()
            .map_err(|_| "VPN negotiation ledger poisoned")?;
        let entry = entries
            .get_mut(session_id)
            .ok_or("VPN configuration has no original Hello")?;
        if entry.owner_app != app
            || entry.local_account != state.local_public_key
            || entry.peer_account != route.account_public_key
            || entry.peer_device != hex::encode(peer)
            || entry.connection_generation != generation
            || *entry.revoked.borrow()
        {
            self.revoke(session_id, entry);
            return Err("VPN negotiation owner changed");
        }
        match control {
            Control::Configured {
                nonce,
                network,
                access,
            } => {
                if network.uses_android_system_dns() != entry.system_dns
                    || nonce != entry.nonce
                    || access != entry.access
                    || entry
                        .network
                        .as_ref()
                        .is_some_and(|original| original != &network)
                {
                    self.revoke(session_id, entry);
                    return Err("VPN configuration changed");
                }
                entry.network = Some(network);
                Ok(())
            }
            Control::Rejected { nonce, .. } if nonce == entry.nonce => {
                self.revoke(session_id, entry);
                Err("VPN negotiation rejected")
            }
            _ => Ok(()),
        }
    }
    /// Called synchronously by service persistence under the mutation lock.
    /// Revalidate session, route, account and permission authority before publication.
    pub fn reconcile_state(&self, state: &ServiceState) {
        #[cfg(target_os = "linux")]
        self.incoming.reconcile_incoming(state);
        let mut entries = self
            .negotiations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (session, entry) in entries.iter() {
            let unchanged = self.exact_peer(state, &entry.owner_app, session).is_ok_and(
                |(route, generation)| {
                    entry.local_account == state.local_public_key
                        && entry.peer_account == route.account_public_key
                        && route.device_id.as_ref() == Some(&entry.peer_device)
                        && generation == entry.connection_generation
                },
            );
            if !unchanged {
                self.revoke(session, entry);
            }
        }
        reap_terminal_orphan_negotiations(state, &mut entries);
    }
    fn validate_locked(
        &self,
        state: &ServiceState,
        app: &str,
        intent: &PrepareUnderlay,
    ) -> Outcome<watch::Receiver<bool>> {
        if state.local_public_key != intent.account_id {
            return Err("original VPN account changed");
        }
        let (route, generation) = self.exact_peer(state, app, &intent.session_id)?;
        if route.account_public_key != intent.peer_account_id
            || route.device_id.as_ref() != Some(&intent.peer_id)
        {
            return Err("original authenticated VPN peer changed");
        }
        let entries = self
            .negotiations
            .lock()
            .map_err(|_| "VPN negotiation ledger poisoned")?;
        let entry = entries
            .get(&intent.session_id)
            .ok_or("no authenticated VPN configuration")?;
        if entry.owner_app != app
            || entry.local_account != intent.account_id
            || entry.peer_account != intent.peer_account_id
            || entry.peer_device != intent.peer_id
            || entry.connection_generation != generation
            || *entry.revoked.borrow()
            || entry.network.as_ref() != Some(&intent.configuration.network)
            || entry.access != intent.configuration.access
        {
            return Err("VPN configuration does not match original authenticated negotiation");
        }
        validate_local_configuration(&intent.configuration)?;
        if intent
            .configuration
            .digest()
            .map_err(|_| "invalid VPN configuration")?
            != intent.config_digest
        {
            return Err("VPN configuration digest mismatch");
        }
        Ok(entry.revoked.subscribe())
    }
}
#[cfg(target_os = "linux")]
impl Authority for ServiceVpnAuthority {
    fn retire_closed_sessions(&self, caller: Caller, sessions: Vec<String>) -> Work<Outcome<()>> {
        let Some(authority) = self.self_ref.upgrade() else {
            return Box::pin(async { Err("VPN authority owner unavailable") });
        };
        Box::pin(async move {
            let state = authority.state.lock().await;
            validate_terminal_sessions(&state, &caller.app_id, &sessions)?;
            let mut entries = authority
                .negotiations
                .lock()
                .map_err(|_| "VPN negotiation ledger poisoned")?;
            for session in sessions {
                entries.remove(&session);
            }
            Ok(())
        })
    }
    fn validate(
        &self,
        caller: Caller,
        intent: PrepareUnderlay,
    ) -> Work<Outcome<watch::Receiver<bool>>> {
        // The actor owns an Arc<ServiceVpnAuthority>; clone its fields into the
        // work without fabricating a new configuration store or Provider generation.
        let state = self.state.clone();
        let Some(authority) = self.self_ref.upgrade() else {
            return Box::pin(async { Err("VPN authority owner unavailable") });
        };
        Box::pin(async move {
            let state = state.lock().await;
            authority.validate_locked(&state, &caller.app_id, &intent)
        })
    }
}
fn validate_local_configuration(configuration: &ClientConfiguration) -> Outcome<()> {
    configuration
        .validate()
        .map_err(|_| "invalid VPN configuration")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system time unavailable")?
        .as_secs();
    if configuration.expires_at_unix_seconds <= now
        || configuration.expires_at_unix_seconds.saturating_sub(now) > MAX_CLIENT_LEASE_SECS
    {
        return Err("VPN configuration expiry outside local lease bound");
    }
    Ok(())
}

// Validate the entire prefix before retiring any original generation guard.
fn validate_terminal_sessions(state: &ServiceState, app: &str, sessions: &[String]) -> Outcome<()> {
    for session_id in sessions {
        validate_terminal_session(state, app, session_id)?;
    }
    Ok(())
}

fn terminal_negotiation_is_unobserved(
    state: &ServiceState,
    app: &str,
    session_id: &str,
    revoked: &watch::Sender<bool>,
) -> bool {
    revoked.receiver_count() == 0 && validate_terminal_session(state, app, session_id).is_ok()
}

fn reap_terminal_orphan_negotiations(
    state: &ServiceState,
    entries: &mut BTreeMap<String, Negotiation>,
) {
    // Called with the service and negotiation locks held. Validation subscribes
    // under the same locks, and an admitted actor retains its receiver even after
    // Closed until explicit retirement. Only terminal, unprepared proofs can disappear.
    entries.retain(|session, entry| {
        !terminal_negotiation_is_unobserved(state, &entry.owner_app, session, &entry.revoked)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{GroupMember, GroupRecord, GroupRole, SessionRecord, Target};

    fn terminal_state() -> ServiceState {
        let mut state = ServiceState::default();
        state.sessions.push(SessionRecord {
            id: "original".into(),
            owner_app: "vpn.client".into(),
            target: Target::Account {
                public_key: "ab".repeat(32),
            },
            protocol: PROTOCOL.into(),
            transport: SessionTransport::Datagram,
            status: SessionStatus::Closed,
            metadata: BTreeMap::new(),
            created_at: 0,
        });
        state.session_routes.insert(
            "original".into(),
            vec![super::super::SessionRoute {
                controlled: None,
                account_public_key: "ab".repeat(32),
                device_id: Some("cd".repeat(32)),
                initiated_by_local: true,
                status: SessionStatus::Closed,
            }],
        );
        state
    }

    #[test]
    fn underlay_retirement_requires_original_terminal_session_and_routes() {
        let mut state = terminal_state();
        let sessions = vec!["original".to_owned()];
        assert!(validate_terminal_sessions(&state, "vpn.client", &sessions).is_ok());
        state.session_routes.get_mut("original").unwrap()[0].status = SessionStatus::Open;
        assert!(validate_terminal_sessions(&state, "vpn.client", &sessions).is_err());
        state.session_routes.get_mut("original").unwrap()[0].status = SessionStatus::Closed;
        state.sessions[0].status = SessionStatus::Open;
        assert!(validate_terminal_sessions(&state, "vpn.client", &sessions).is_err());
        state.sessions[0].status = SessionStatus::Closed;
        assert!(validate_terminal_sessions(&state, "different.app", &sessions).is_err());
        state.sessions.clear();
        assert!(validate_terminal_sessions(&state, "vpn.client", &sessions).is_err());
    }

    #[test]
    fn underlay_retirement_rejects_missing_route_and_mixed_prefix() {
        let mut state = terminal_state();
        assert!(
            validate_terminal_sessions(
                &state,
                "vpn.client",
                &["original".into(), "missing".into()]
            )
            .is_err()
        );
        state.session_routes.clear();
        assert!(validate_terminal_sessions(&state, "vpn.client", &["original".into()]).is_err());
    }

    #[test]
    fn orphan_negotiation_reclamation_requires_terminal_state_and_no_actor_watch() {
        let mut state = terminal_state();
        let (revoked, actor_watch) = watch::channel(true);
        assert!(!terminal_negotiation_is_unobserved(
            &state,
            "vpn.client",
            "original",
            &revoked
        ));
        drop(actor_watch);
        assert!(terminal_negotiation_is_unobserved(
            &state,
            "vpn.client",
            "original",
            &revoked
        ));

        let delayed_prepare_watch = revoked.subscribe();
        assert!(!terminal_negotiation_is_unobserved(
            &state,
            "vpn.client",
            "original",
            &revoked
        ));
        drop(delayed_prepare_watch);
        state.sessions[0].status = SessionStatus::Open;
        assert!(!terminal_negotiation_is_unobserved(
            &state,
            "vpn.client",
            "original",
            &revoked
        ));
        state.sessions[0].status = SessionStatus::Closed;
        state.session_routes.get_mut("original").unwrap()[0].status = SessionStatus::Open;
        assert!(!terminal_negotiation_is_unobserved(
            &state,
            "vpn.client",
            "original",
            &revoked
        ));
        state.session_routes.clear();
        assert!(!terminal_negotiation_is_unobserved(
            &state,
            "vpn.client",
            "original",
            &revoked
        ));
        assert!(!terminal_negotiation_is_unobserved(
            &state,
            "vpn.client",
            "missing",
            &revoked
        ));
    }

    #[test]
    fn vpn_group_authority_requires_one_local_membership_even_with_original_remote_member() {
        let local_key = "ab".repeat(32);
        let mut state = ServiceState {
            local_public_key: local_key.clone(),
            ..Default::default()
        };
        let target = Target::Group {
            group_id: "vpn-group".into(),
        };
        assert!(validate_local_group_membership(&state, &target).is_err());
        state.groups.push(GroupRecord {
            id: "vpn-group".into(),
            name: "VPN group".into(),
            members: vec![GroupMember {
                public_key: "cd".repeat(32),
                role: GroupRole::Member,
            }],
            resources: vec![],
            created_at: 0,
        });
        assert!(validate_local_group_membership(&state, &target).is_err());
        state.groups[0].members.push(GroupMember {
            public_key: local_key.clone(),
            role: GroupRole::Member,
        });
        assert!(validate_local_group_membership(&state, &target).is_ok());
        state.groups[0].members.push(GroupMember {
            public_key: local_key.to_ascii_uppercase(),
            role: GroupRole::Admin,
        });
        assert!(validate_local_group_membership(&state, &target).is_err());
        state.groups[0].members.truncate(1);
        assert!(validate_local_group_membership(&state, &target).is_err());
    }
}

#[cfg(windows)]
impl ServiceVpnAuthority {
    // Original authenticated Hello/Configured, exact local grant and session,
    // connection generation and watch captured under the same ServiceState lock.
    pub(super) async fn windows_route(
        &self,
        app: &str,
        intent: &PrepareUnderlay,
    ) -> Outcome<(
        crate::net::original_route::OriginalRoute,
        watch::Receiver<bool>,
    )> {
        let state = self.state.lock().await;
        let revoked = self.validate_locked(&state, app, intent)?;
        let (route, generation) = self.exact_peer(&state, app, &intent.session_id)?;
        let peer: [u8; 32] = hex::decode(
            route
                .device_id
                .as_ref()
                .ok_or("missing authenticated VPN device")?,
        )
        .map_err(|_| "invalid VPN device key")?
        .try_into()
        .map_err(|_| "invalid VPN device key")?;
        let original = self
            .network
            .observe_original_route(peer, generation)
            .ok_or("original Windows UDP transport unavailable")?;
        Ok((original, revoked))
    }
    pub(super) async fn validate_windows(
        &self,
        app: &str,
        intent: &PrepareUnderlay,
    ) -> Outcome<()> {
        let state = self.state.lock().await;
        let current = self.validate_locked(&state, app, intent)?;
        if *current.borrow() || current.has_changed().is_err() {
            Err("original VPN approval revoked")
        } else {
            Ok(())
        }
    }
    pub(super) async fn retire_closed_windows_sessions(
        &self,
        app: &str,
        sessions: &[String],
    ) -> Outcome<()> {
        let state = self.state.lock().await;
        validate_terminal_sessions(&state, app, sessions)?;
        let mut entries = self
            .negotiations
            .lock()
            .map_err(|_| "VPN negotiation ledger poisoned")?;
        for session in sessions {
            entries.remove(session);
        }
        Ok(())
    }
}
