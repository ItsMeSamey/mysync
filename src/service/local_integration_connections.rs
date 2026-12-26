//! Verified-package connection admission. App IDs alone never claim new ownership.
use super::*;
use centeral_sdk::protocol::{PersistentForwardRecord, SessionOperationId};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(in crate::service) struct Bindings {
    pub(super) sessions: BTreeMap<String, LocalPackagePrincipal>,
    pub(super) operations: BTreeMap<String, BTreeMap<String, LocalPackagePrincipal>>,
    pub(super) persistent_operations: BTreeMap<String, BTreeMap<String, LocalPackagePrincipal>>,
    pub(super) publications: BTreeMap<String, BTreeMap<String, LocalPackagePrincipal>>,
    pub(super) forwards: BTreeMap<String, LocalPackagePrincipal>,
}
impl Bindings {
    pub(in crate::service) fn valid(&self) -> bool {
        fn direct(map: &BTreeMap<String, LocalPackagePrincipal>) -> bool {
            map.len() <= MAX_DURABLE_SESSIONS
                && map
                    .iter()
                    .all(|(id, p)| validate_resource_id(id) && p.valid())
        }
        fn nested(
            map: &BTreeMap<String, BTreeMap<String, LocalPackagePrincipal>>,
            operation: bool,
        ) -> bool {
            map.len() <= MAX_DURABLE_SESSIONS
                && map.values().map(BTreeMap::len).sum::<usize>() <= MAX_DURABLE_SESSIONS
                && map.iter().all(|(app, rows)| {
                    !rows.is_empty()
                        && rows.iter().all(|(id, p)| {
                            p.valid()
                                && p.package_name == *app
                                && if operation {
                                    SessionOperationId::valid_namespace(id)
                                } else {
                                    validate_resource_id(id)
                                }
                        })
                })
        }
        direct(&self.sessions)
            && direct(&self.forwards)
            && nested(&self.operations, true)
            && nested(&self.persistent_operations, true)
            && nested(&self.publications, false)
    }
}
fn has(policy: &LocalIntegrationPolicy, scope: LocalIntegrationScope) -> bool {
    policy.scopes.contains(&scope)
}
fn target_matches_route(state: &ServiceState, target: &Target, route: &SessionRoute) -> bool {
    match target {
        Target::Account { public_key } => route.account_public_key == *public_key,
        Target::AccountDevice {
            public_key,
            device_id,
        } => route.account_public_key == *public_key && route.device_id.as_ref() == Some(device_id),
        Target::Device { device_id } => {
            route.account_public_key == state.local_public_key
                && route.device_id.as_ref() == Some(device_id)
        }
        Target::Group { group_id } => state.groups.iter().any(|g| {
            g.id == *group_id
                && unique_group_member_index(g, &route.account_public_key)
                    .ok()
                    .flatten()
                    .is_some()
        }),
    }
}
fn outbound(
    policy: &LocalIntegrationPolicy,
    target: &Target,
    protocol: Option<&str>,
    tunnel: Option<&str>,
) -> bool {
    has(policy, LocalIntegrationScope::UseConnections)
        && policy.connection_rules.iter().any(|rule| {
            rule.allow_outgoing
                && rule.target == *target
                && protocol.is_none_or(|p| rule.protocols.iter().any(|allowed| allowed == p))
                && tunnel.is_none_or(|id| rule.tunnel_ids.iter().any(|allowed| allowed == id))
        })
}
pub(super) fn session_rule(
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
    session: &SessionRecord,
) -> bool {
    if session.owner_app != policy.package_name {
        return false;
    }
    let Some(routes) = state.session_routes.get(&session.id) else {
        return false;
    };
    if routes.is_empty() {
        return false;
    }
    if routes.iter().all(|r| r.initiated_by_local) {
        if matches!(session.target, Target::Group { .. })
            && !routes
                .iter()
                .all(|r| target_matches_route(state, &session.target, r))
        {
            return false;
        }
        let tunnel = session.metadata.get("tunnel_id").map(String::as_str);
        return if session.protocol.starts_with("centeral.tunnel.") {
            tunnel.is_some_and(|id| outbound(policy, &session.target, None, Some(id)))
        } else {
            outbound(policy, &session.target, Some(&session.protocol), None)
        };
    }
    let [route] = routes.as_slice() else {
        return false;
    };
    if session.protocol.starts_with("centeral.tunnel.") {
        return !route.initiated_by_local
            && session.metadata.get("tunnel_id").is_some_and(|id| {
                publication(policy, id).is_some_and(|rule| {
                    state.tunnels.iter().any(|t| {
                        t.owner_app == policy.package_name
                            && t.id == *id
                            && t.host == rule.host
                            && t.port == rule.port
                            && t.transport == rule.transport
                            && state
                                .local_package_bindings
                                .publications
                                .get(&policy.package_name)
                                .and_then(|ns| ns.get(id))
                                == Some(&policy.principal())
                            && CenteralService::tunnel_route_allowed(state, t, route)
                    })
                })
            });
    }
    !route.initiated_by_local
        && has(policy, LocalIntegrationScope::PublishServices)
        && policy.connection_rules.iter().any(|rule| {
            rule.allow_incoming
                && target_matches_route(state, &rule.target, route)
                && rule.protocols.contains(&session.protocol)
        })
}
pub(super) fn session_allowed(
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
    id: &str,
) -> bool {
    state.local_package_bindings.sessions.get(id) == Some(&policy.principal())
        && state
            .sessions
            .iter()
            .find(|s| s.id == id)
            .is_some_and(|s| session_rule(state, policy, s))
}
pub(super) fn session_cleanup_allowed(
    state: &ServiceState,
    principal: &LocalPackagePrincipal,
    id: &str,
) -> bool {
    state
        .sessions
        .iter()
        .any(|s| s.id == id && s.owner_app == principal.package_name)
        && state
            .local_package_bindings
            .sessions
            .get(id)
            .is_none_or(|original| original == principal)
}
pub(super) fn claim_session(
    state: &mut ServiceState,
    principal: &LocalPackagePrincipal,
    id: &str,
) -> Result<bool, Box<Response>> {
    if let Some(original) = state.local_package_bindings.sessions.get(id) {
        return if original == principal {
            Ok(false)
        } else {
            Err(boxed_denied(
                "Session belongs to a different verified package principal",
            ))
        };
    }
    state
        .local_package_bindings
        .sessions
        .retain(|id, _| state.sessions.iter().any(|s| s.id == *id));
    if state.local_package_bindings.sessions.len() >= MAX_DURABLE_SESSIONS {
        return Err(boxed_denied("Package session ownership capacity reached"));
    }
    state
        .local_package_bindings
        .sessions
        .insert(id.into(), principal.clone());
    Ok(true)
}
/// Called under the original storage guard before a newly created session's first
/// durable commit. It is intentionally absent on unscoped OS-user SDK calls.
fn created_session(
    service: &CenteralService,
    state: &mut ServiceState,
    session: &SessionRecord,
) -> Result<(), String> {
    if let Some(principal) = &service.local_package_principal {
        if session.owner_app != principal.package_name {
            return Err("Package session owner changed".into());
        }
        if service.local_package_cleanup {
            return Err("Cleanup cannot create a session".into());
        }
        claim_session(state, principal, &session.id)
            .map_err(|_| "Package session principal changed".to_string())?;
    }
    Ok(())
}
pub(in crate::service) fn persist_session(
    service: &CenteralService,
    state: &mut ServiceState,
    session: &SessionRecord,
) -> Result<(), String> {
    commit_session(service, state, session, |state| service.persist(state))
}
// Caller-owned session/routes/event rollback remains at the original admission
// site. Restore the whole principal map too, including entries pruned by claim.
pub(super) fn commit_session(
    service: &CenteralService,
    state: &mut ServiceState,
    session: &SessionRecord,
    commit: impl FnOnce(&ServiceState) -> Result<(), String>,
) -> Result<(), String> {
    if service.local_package_principal.is_none() {
        return commit(state);
    }
    let previous = state.local_package_bindings.clone();
    let outcome = created_session(service, state, session).and_then(|()| commit(state));
    if outcome.is_err() {
        state.local_package_bindings = previous;
    }
    outcome
}
pub(in crate::service) fn retain_forward(
    service: &CenteralService,
    state: &mut ServiceState,
    app: &str,
    id: &str,
) -> Result<(), String> {
    let Some(principal) = &service.local_package_principal else {
        return Ok(());
    };
    if principal.package_name != app
        || service.local_package_cleanup
        || service
            .local_package_owner
            .as_ref()
            .is_none_or(|owner| !owner.open.load(Ordering::Acquire))
    {
        return Err("Original package forward admission closed".into());
    }
    if let Some(original) = state.local_package_bindings.forwards.get(id) {
        return if original == principal {
            Ok(())
        } else {
            Err("Forward belongs to another package principal".into())
        };
    }
    if state.local_package_bindings.forwards.len() >= MAX_DURABLE_SESSIONS {
        return Err("Package forward ownership capacity reached".into());
    }
    state
        .local_package_bindings
        .forwards
        .insert(id.into(), principal.clone());
    if let Err(error) = service.persist(state) {
        state.local_package_bindings.forwards.remove(id);
        return Err(error);
    }
    Ok(())
}
pub(super) fn is_connection_request(request: &Request) -> bool {
    matches!(
        request,
        Request::GetStreamControlVersion
            | Request::SendMessage { .. }
            | Request::OpenSession { .. }
            | Request::OpenSessionIdempotent { .. }
            | Request::AcceptSession { .. }
            | Request::GetSession { .. }
            | Request::GetSessionWriteContext { .. }
            | Request::SessionWrite { .. }
            | Request::SessionWriteIfCurrent { .. }
            | Request::SessionSendDatagram { .. }
            | Request::OpenTunnel { .. }
            | Request::OpenLocalTcpForward { .. }
            | Request::PrepareControlledLocalForward { .. }
            | Request::RegisterTunnel(_)
            | Request::PrepareControlledTunnelPublication(_)
            | Request::SetTunnelAccess { .. }
            | Request::OpenPersistentTcpForward { .. }
            | Request::OpenPersistentTcpForwardOperation { .. }
            | Request::OpenPersistentForwardOperation { .. }
            | Request::PollEvents { .. }
            | Request::WaitEvents { .. }
    )
}
fn publication<'a>(
    policy: &'a LocalIntegrationPolicy,
    id: &str,
) -> Option<&'a LocalPublicationRule> {
    has(policy, LocalIntegrationScope::PublishServices)
        .then(|| policy.publication_rules.iter().find(|r| r.tunnel_id == id))
        .flatten()
}
fn namespace_claim(
    map: &mut BTreeMap<String, BTreeMap<String, LocalPackagePrincipal>>,
    principal: &LocalPackagePrincipal,
    id: &str,
    legacy_exists: bool,
) -> Result<bool, Box<Response>> {
    if let Some(original) = map.get(&principal.package_name).and_then(|n| n.get(id)) {
        return if original == principal {
            Ok(false)
        } else {
            Err(boxed_denied(
                "Operation namespace belongs to a different verified principal",
            ))
        };
    }
    if legacy_exists {
        return Err(boxed_denied(
            "A legacy namespace cannot admit new work for this package; use a fresh operation namespace",
        ));
    }
    if map.values().map(BTreeMap::len).sum::<usize>() >= MAX_DURABLE_SESSIONS {
        return Err(boxed_denied("Package namespace ownership capacity reached"));
    }
    map.entry(principal.package_name.clone())
        .or_default()
        .insert(id.into(), principal.clone());
    Ok(true)
}
/// Exact current checks and durable principal claim precede the original handler.
/// No network or data payload is accepted as evidence of caller identity.
pub(super) async fn prepare(
    service: &CenteralService,
    policy: &LocalIntegrationPolicy,
    request: Request,
) -> Result<Request, Box<Response>> {
    let principal = policy.principal();
    let mut state = service.state.lock().await;
    if state.local_public_key != policy.account_id {
        return Err(boxed_denied("Connection account changed"));
    }
    let before = state.local_package_bindings.clone();
    let mut changed = false;
    let allowed = match &request {
        Request::GetStreamControlVersion => {
            has(policy, LocalIntegrationScope::UseConnections)
                || has(policy, LocalIntegrationScope::PublishServices)
        }
        Request::SendMessage {
            target, protocol, ..
        } => outbound(policy, target, Some(protocol), None),
        Request::OpenSession {
            target,
            protocol,
            metadata,
            ..
        } => {
            if protocol.starts_with("centeral.tunnel.") {
                metadata
                    .get("tunnel_id")
                    .is_some_and(|id| outbound(policy, target, None, Some(id)))
            } else {
                outbound(policy, target, Some(protocol), None)
            }
        }
        Request::OpenSessionIdempotent {
            target,
            protocol,
            metadata,
            operation,
            ..
        } => {
            let permitted = if protocol.starts_with("centeral.tunnel.") {
                metadata
                    .get("tunnel_id")
                    .is_some_and(|id| outbound(policy, target, None, Some(id)))
            } else {
                outbound(policy, target, Some(protocol), None)
            };
            if !permitted {
                false
            } else {
                let legacy = state
                    .session_operations
                    .get(&principal.package_name)
                    .is_some_and(|n| n.contains_key(&operation.namespace));
                changed = namespace_claim(
                    &mut state.local_package_bindings.operations,
                    &principal,
                    &operation.namespace,
                    legacy,
                )?;
                true
            }
        }
        Request::AcceptSession { session_id } => {
            let incoming = state
                .session_routes
                .get(session_id)
                .is_some_and(|r| !r.is_empty() && r.iter().all(|route| !route.initiated_by_local));
            let permitted = incoming
                && state
                    .sessions
                    .iter()
                    .find(|s| s.id == *session_id)
                    .is_some_and(|s| session_rule(&state, policy, s));
            if permitted {
                changed = claim_session(&mut state, &principal, session_id)?;
            }
            permitted
        }
        Request::GetSession { session_id }
        | Request::GetSessionWriteContext { session_id }
        | Request::SessionWrite { session_id, .. }
        | Request::SessionSendDatagram { session_id, .. } => {
            session_allowed(&state, policy, session_id)
        }
        Request::SessionWriteIfCurrent { context, .. } => session_allowed(&state, policy, &context.session_id),
        Request::OpenTunnel {
            target, tunnel_id, ..
        }
        | Request::OpenLocalTcpForward {
            target, tunnel_id, ..
        }
        | Request::PrepareControlledLocalForward {
            target, tunnel_id, ..
        } => outbound(policy, target, None, Some(tunnel_id)),
        Request::OpenPersistentTcpForwardOperation {
            target,
            tunnel_id,
            operation_id,
            expected_account,
            ..
        }
        | Request::OpenPersistentForwardOperation {
            target,
            tunnel_id,
            operation_id,
            expected_account,
            ..
        } => {
            if expected_account != &policy.account_id
                || !outbound(policy, target, None, Some(tunnel_id))
            {
                false
            } else {
                let legacy = state
                    .persistent_forward_operations
                    .get(&principal.package_name)
                    .is_some_and(|n| n.contains_key(&operation_id.namespace));
                changed = namespace_claim(
                    &mut state.local_package_bindings.persistent_operations,
                    &principal,
                    &operation_id.namespace,
                    legacy,
                )?;
                true
            }
        }
        Request::OpenPersistentTcpForward { .. } => false, // Converted to a durable operation before this function.
        Request::RegisterTunnel(reg) | Request::PrepareControlledTunnelPublication(reg) => {
            let permitted = publication(policy, &reg.id).is_some_and(|r| {
                r.transport == reg.transport && r.host == reg.host && r.port == reg.port
            });
            if permitted {
                let legacy = state
                    .tunnels
                    .iter()
                    .any(|t| t.owner_app == principal.package_name && t.id == reg.id);
                changed = namespace_claim(
                    &mut state.local_package_bindings.publications,
                    &principal,
                    &reg.id,
                    legacy,
                )?;
            }
            permitted
        }
        Request::SetTunnelAccess {
            tunnel_id,
            target,
            allowed,
        } => {
            publication(policy, tunnel_id)
                .is_some_and(|r| !allowed || r.allowed_targets.contains(target))
                && state
                    .local_package_bindings
                    .publications
                    .get(&principal.package_name)
                    .and_then(|n| n.get(tunnel_id))
                    == Some(&principal)
        }
        Request::PollEvents { .. } | Request::WaitEvents { .. } => {
            has(policy, LocalIntegrationScope::UseConnections)
                || has(policy, LocalIntegrationScope::PublishServices)
        }
        _ => false,
    };
    if !allowed {
        state.local_package_bindings = before;
        return Err(boxed_denied(
            "Connection or publication is outside the approved rules",
        ));
    }
    if changed && let Err(_) = service.persist(&state) {
        state.local_package_bindings = before;
        return Err(boxed_denied(
            "Package ownership could not be saved before connection admission",
        ));
    }
    Ok(request)
}
pub(super) fn convert_persistent_open(request: Request, account: &str) -> (Request, bool) {
    match request {
        Request::OpenPersistentTcpForward {
            target,
            tunnel_id,
            local_port,
        } => (
            Request::OpenPersistentTcpForwardOperation {
                operation_id: SessionOperationId {
                    namespace: new_id(),
                    sequence: 1,
                },
                expected_account: account.into(),
                target,
                tunnel_id,
                local_port,
            },
            true,
        ),
        other => (other, false),
    }
}
pub(super) async fn full_query(
    service: &CenteralService,
    policy: &LocalIntegrationPolicy,
    request: &Request,
) -> bool {
    if let Request::GetManagedFolderSync { operation_id }
    | Request::CancelManagedFolderSync { operation_id, .. } = request
    {
        if !has(policy, LocalIntegrationScope::ManagedSyncRequests) {
            return false;
        }
        let state = service.state.lock().await;
        return state.local_public_key == policy.account_id
            && state
                .managed_sync_requests
                .get(&policy.package_name)
                .and_then(|ns| ns.get(&operation_id.namespace))
                .is_some_and(|ns| ns.permits(Some(&policy.principal()), false));
    }
    if !has(policy, LocalIntegrationScope::UseConnections) {
        return false;
    }
    let state = service.state.lock().await;
    if state.local_public_key != policy.account_id {
        return false;
    }
    match request {
        Request::GetSessionOperation { operation } => state
            .session_operations
            .get(&policy.package_name)
            .and_then(|n| n.get(&operation.namespace))
            .and_then(|n| n.sessions.get(&operation.sequence))
            .is_some_and(|id| session_allowed(&state, policy, id)),
        Request::ListPersistentTcpForwards => true, // Response is filtered to exact reviewed target/tunnel pairs.
        Request::GetPersistentTcpForwardOperation {
            operation_id,
            expected_account,
        }
        | Request::GetPersistentForwardOperation {
            operation_id,
            expected_account,
            ..
        } => {
            expected_account == &policy.account_id
                && state
                    .local_package_bindings
                    .persistent_operations
                    .get(&policy.package_name)
                    .and_then(|n| n.get(&operation_id.namespace))
                    == Some(&policy.principal())
        }
        _ => false,
    }
}
pub(super) fn filter_forward(
    policy: &LocalIntegrationPolicy,
    forward: &PersistentForwardRecord,
) -> bool {
    outbound(policy, &forward.target, None, Some(&forward.tunnel_id))
}
pub(super) fn namespace_cleanup_allowed(
    bindings: &BTreeMap<String, BTreeMap<String, LocalPackagePrincipal>>,
    principal: &LocalPackagePrincipal,
    id: &str,
) -> bool {
    bindings
        .get(&principal.package_name)
        .and_then(|n| n.get(id))
        .is_none_or(|original| original == principal)
}
pub(super) fn persistent_cleanup_allowed(
    state: &ServiceState,
    principal: &LocalPackagePrincipal,
    id: &str,
) -> bool {
    state
        .persistent_forward_operations
        .get(&principal.package_name)
        .into_iter()
        .flat_map(|n| n.iter())
        .filter(|(_, n)| {
            n.operations
                .values()
                .any(|operation| operation.forward_id() == Some(id))
        })
        .all(|(namespace, _)| {
            namespace_cleanup_allowed(
                &state.local_package_bindings.persistent_operations,
                principal,
                namespace,
            )
        })
}
/// Diagnostic data requires a positively bound current principal and exact
/// current outgoing rule. The legacy cleanup fallback is deliberately absent.
pub(super) fn observations_allowed(
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
    forward: &PersistentForwardRecord,
) -> bool {
    if state.local_public_key != policy.account_id || !filter_forward(policy, forward) {
        return false;
    }
    let mut owners = state
        .persistent_forward_operations
        .get(&policy.package_name)
        .into_iter()
        .flat_map(|rows| rows.iter())
        .filter(|(_, namespace)| {
            namespace
                .operations
                .values()
                .any(|operation| operation.forward_id() == Some(&forward.id))
        });
    let Some((namespace, _)) = owners.next() else {
        return false;
    };
    owners.next().is_none()
        && state
            .local_package_bindings
            .persistent_operations
            .get(&policy.package_name)
            .and_then(|rows| rows.get(namespace))
            == Some(&policy.principal())
}

pub(super) fn rejected_udp_session_owned(
    state: &ServiceState,
    principal: &LocalPackagePrincipal,
    expected_account: &str,
    session_id: &str,
) -> bool {
    state.local_public_key == expected_account
        && state.local_package_bindings.sessions.get(session_id) == Some(principal)
        && state.sessions.iter().any(|session| {
            session.id == session_id
                && session.owner_app == principal.package_name
                && session.protocol == "centeral.tunnel.udp"
                && session.transport == SessionTransport::Datagram
                && session.status == SessionStatus::Rejected
        })
}

/// A changed policy closes this principal's new runtime connections before its
/// Apply acknowledgment. Legacy registrations without a retained principal are
/// preserved. No PID, process group or external host is signalled here.
pub(super) async fn settle_policy(
    service: &CenteralService,
    principal: &LocalPackagePrincipal,
    expected_account: &str,
) -> Result<(), Box<Response>> {
    let (sessions, forwards, persistent, publications) = {
        let state = service.state.lock().await;
        if state.local_public_key != expected_account {
            return Err(boxed_denied(
                "Original package policy account changed before cleanup",
            ));
        }
        let sessions = state
            .sessions
            .iter()
            .filter(|s| {
                s.owner_app == principal.package_name
                    && state.local_package_bindings.sessions.get(&s.id) == Some(principal)
            })
            .map(|s| s.id.clone())
            .collect::<Vec<_>>();
        let forwards = state
            .local_package_bindings
            .forwards
            .iter()
            .filter(|(_, p)| *p == principal)
            .map(|(id, _)| id.clone())
            .collect::<BTreeSet<_>>();
        let persistent = state
            .persistent_forward_operations
            .get(&principal.package_name)
            .into_iter()
            .flat_map(|ns| ns.iter())
            .filter(|(name, _)| {
                state
                    .local_package_bindings
                    .persistent_operations
                    .get(&principal.package_name)
                    .and_then(|m| m.get(*name))
                    == Some(principal)
            })
            .flat_map(|(_, ns)| ns.operations.values())
            .filter_map(|op| op.forward_id().map(str::to_owned))
            .collect::<BTreeSet<_>>();
        let publications = state
            .tunnels
            .iter()
            .filter(|t| {
                t.owner_app == principal.package_name
                    && state
                        .local_package_bindings
                        .publications
                        .get(&principal.package_name)
                        .and_then(|m| m.get(&t.id))
                        == Some(principal)
            })
            .map(|t| t.id.clone())
            .collect::<Vec<_>>();
        (sessions, forwards, persistent, publications)
    };
    let app = &principal.package_name;
    let mut forward_ids: BTreeSet<_> = service
        .controlled
        .package_forwards(app)
        .into_iter()
        .filter(|(id, session)| forwards.contains(id) || sessions.contains(session))
        .map(|(id, _)| id)
        .collect();
    forward_ids.extend(
        service
            .local_forwards
            .lock()
            .await
            .iter()
            .filter(|(_, task)| task.app_id == *app && sessions.contains(&task.session_id))
            .map(|(id, _)| id.clone()),
    );
    for id in forward_ids {
        if !matches!(
            service
                .handle(app, Request::CloseLocalForward { forward_id: id })
                .await,
            Response::Applied
        ) {
            return Err(boxed_denied("Package forward cleanup remains unresolved"));
        }
    }
    let active_persistent: BTreeSet<_> = service
        .tcp_v2
        .listeners
        .list(app)
        .into_iter()
        .map(|f| f.id)
        .collect();
    for id in persistent {
        if active_persistent.contains(&id) {
            match service
                .handle(app, Request::ClosePersistentTcpForward { forward_id: id })
                .await
            {
                Response::PersistentForwardClosed(r)
                    if r.local_closed
                        && r.remote_confirmed
                        && r.pending_connections.is_empty()
                        && r.untracked_cleanup_connections == 0 => {}
                _ => {
                    return Err(boxed_denied(
                        "Package persistent listener cleanup remains unresolved",
                    ));
                }
            }
        }
    }
    service
        .settle_package_udp_forwards(principal, expected_account)
        .await?;
    for id in sessions {
        // A persisted Rejected admission never opened. Its original terminal
        // state is evidence; CloseSession cannot transition it to Closed.
        if rejected_udp_session_owned(
            &*service.state.lock().await,
            principal,
            expected_account,
            &id,
        ) {
            continue;
        }
        if !matches!(
            service
                .handle(app, Request::CloseSession { session_id: id })
                .await,
            Response::Applied
        ) {
            return Err(boxed_denied("Package session cleanup remains unresolved"));
        }
    }
    for id in publications {
        let request = if let Some(owner) = service.controlled.publication_owner(app, &id) {
            Request::RetireTunnelPublication {
                tunnel_id: id,
                control_capability: owner.endpoint.capability.clone(),
                generation: owner.generation.clone(),
                retirement: None,
            }
        } else if let Some(endpoint) = service.controlled.publication(app, &id) {
            Request::RemoveControlledTunnel {
                tunnel_id: id,
                control_capability: endpoint.capability,
                retirement: None,
            }
        } else {
            Request::RemoveTunnel { tunnel_id: id }
        };
        if !matches!(service.handle(app, request).await, Response::Applied) {
            return Err(boxed_denied(
                "Package publication cleanup remains unresolved",
            ));
        }
    }
    Ok(())
}
