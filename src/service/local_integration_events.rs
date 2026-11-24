//! Event consent is applied before pagination and byte accounting.
use super::*;
use std::time::Duration;
fn scope(policy: &LocalIntegrationPolicy, needed: LocalIntegrationScope) -> bool {
    policy.scopes.contains(&needed)
}
fn active_rule(policy: &LocalIntegrationPolicy, rule: &LocalConnectionRule) -> bool {
    (rule.allow_outgoing && scope(policy, LocalIntegrationScope::UseConnections))
        || (rule.allow_incoming && scope(policy, LocalIntegrationScope::PublishServices))
}
fn reviewed_targets(policy: &LocalIntegrationPolicy) -> impl Iterator<Item = &Target> {
    policy
        .connection_rules
        .iter()
        .filter(|r| active_rule(policy, r))
        .map(|r| &r.target)
        .chain(
            policy
                .publication_rules
                .iter()
                .filter(|_| scope(policy, LocalIntegrationScope::PublishServices))
                .flat_map(|r| r.allowed_targets.iter()),
        )
}
fn owns_device(policy: &LocalIntegrationPolicy, id: &str) -> bool {
    reviewed_targets(policy).any(|t| match t {
        Target::Device { device_id } => device_id == id,
        Target::AccountDevice {
            public_key,
            device_id,
        } => public_key == &policy.account_id && device_id == id,
        _ => false,
    })
}
fn owns_group(policy: &LocalIntegrationPolicy, id: &str) -> bool {
    reviewed_targets(policy).any(|t| matches!(t,Target::Group{group_id} if group_id==id))
}
fn owns_account(state: &ServiceState, policy: &LocalIntegrationPolicy, id: &str) -> bool {
    reviewed_targets(policy).any(|t| match t {
        Target::Account { public_key } | Target::AccountDevice { public_key, .. } => {
            public_key == id
        }
        Target::Group { group_id } => state.groups.iter().any(|g| {
            g.id == *group_id && unique_group_member_index(g, id).ok().flatten().is_some()
        }),
        Target::Device { .. } => false,
    })
}
fn owns_tunnel(policy: &LocalIntegrationPolicy, tunnel: &TunnelRecord) -> bool {
    tunnel.owner_app == policy.package_name
        && (policy
            .publication_rules
            .iter()
            .any(|r| r.tunnel_id == tunnel.id)
            || policy
                .connection_rules
                .iter()
                .any(|r| r.tunnel_ids.contains(&tunnel.id)))
}
fn message(
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
    from: &str,
    device: Option<&str>,
    protocol: &str,
) -> bool {
    // Device provenance is set only by the original authenticated receive path;
    // old events without that proof cannot satisfy an exact-device rule.
    policy.connection_rules.iter().any(|r| {
        (match &r.target {
            Target::Account { public_key } => public_key == from,
            Target::AccountDevice {
                public_key,
                device_id,
            } => public_key == from && device == Some(device_id.as_str()),
            Target::Device { device_id } => {
                from == policy.account_id && device == Some(device_id.as_str())
            }
            Target::Group { group_id } => state.groups.iter().any(|g| {
                g.id == *group_id && unique_group_member_index(g, from).ok().flatten().is_some()
            }),
        }) && r.protocols.iter().any(|p| p == protocol)
            && ((r.allow_outgoing && scope(policy, LocalIntegrationScope::UseConnections))
                || (r.allow_incoming && scope(policy, LocalIntegrationScope::PublishServices)))
    })
}
fn allowed(
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
    stored: &StoredEventRecord,
) -> bool {
    match stored.event.as_ref() {
        Event::ConnectionRequest(_) => scope(policy, LocalIntegrationScope::AccountAdmin),
        Event::ConnectionChanged(account) => {
            scope(policy, LocalIntegrationScope::AccountAdmin)
                || owns_account(state, policy, &account.public_key)
        }
        Event::DeviceChanged(d) => {
            scope(policy, LocalIntegrationScope::DeviceAdmin) || owns_device(policy, &d.id)
        }
        Event::GroupChanged(g) => {
            scope(policy, LocalIntegrationScope::GroupAdmin) || owns_group(policy, &g.id)
        }
        Event::GroupRemoved { group_id } => {
            scope(policy, LocalIntegrationScope::GroupAdmin) || owns_group(policy, group_id)
        }
        Event::ResourceChanged(r) => {
            r.key.app_id == policy.package_name
                && policy.resources.iter().any(|g| {
                    g.read
                        && g.resource_id == r.key.resource_id
                        && g.expected_public_key == r.public_key
                })
                && state
                    .resources
                    .iter()
                    .any(|current| current.key == r.key && current.public_key == r.public_key)
        }
        Event::SessionRequested(s) | Event::SessionChanged(s) => {
            connections::session_allowed(state, policy, &s.id)
                && state.sessions.iter().any(|actual| {
                    actual.id == s.id
                        && actual.owner_app == s.owner_app
                        && actual.target == s.target
                        && actual.protocol == s.protocol
                        && actual.transport == s.transport
                        && actual.metadata == s.metadata
                })
        }
        Event::SessionData { session_id, .. } | Event::SessionDatagram { session_id, .. } => {
            connections::session_allowed(state, policy, session_id)
        }
        Event::TunnelChanged(t) => {
            scope(policy, LocalIntegrationScope::PublishServices) && owns_tunnel(policy, t)
        }
        Event::Message { from, protocol, .. } => message(
            state,
            policy,
            from,
            stored.authenticated_message_device.as_deref(),
            protocol,
        ),
        Event::NotificationDelivered { .. } => false,
    }
}
pub(super) fn select(
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
    after: u64,
    limit: u32,
) -> Vec<EventRecord> {
    let mut output = Vec::new();
    let mut bytes = 0usize;
    for stored in state
        .events
        .get(&policy.package_name)
        .into_iter()
        .flatten()
        .filter(|e| e.sequence > after)
    {
        if !allowed(state, policy, stored) {
            continue;
        }
        if output.len() >= limit.min(MAX_EVENT_POLL) as usize {
            break;
        }
        let size = serialized_size_with_limit(stored, MAX_EVENT_RESPONSE_BYTES)
            .unwrap_or(MAX_EVENT_RESPONSE_BYTES);
        if !output.is_empty() && bytes.saturating_add(size) > MAX_EVENT_RESPONSE_BYTES {
            break;
        }
        bytes = bytes.saturating_add(size);
        output.push(stored.to_event_record());
        if bytes >= MAX_EVENT_RESPONSE_BYTES {
            break;
        }
    }
    output
}
pub(super) async fn poll(
    service: &CenteralService,
    owner: &Arc<Owner>,
    after: u64,
    limit: u32,
    timeout_ms: u64,
) -> Response {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.min(30_000));
    let app_notify = service.app_event_notifier(&owner.policy.package_name);
    loop {
        let global = service.event_notify.notified();
        let app = app_notify.notified();
        tokio::pin!(global);
        tokio::pin!(app);
        global.as_mut().enable();
        app.as_mut().enable();
        let selected = {
            let mut state = service.state.lock().await;
            if !owner.open.load(Ordering::Acquire)
                || state.local_public_key != owner.policy.account_id
            {
                return denied("Event admission is no longer current");
            }
            // Bind only actual remote-requested sessions covered by the current
            // hosting rule. Save that principal before exposing request metadata.
            let ids: Vec<_> = state
                .events
                .get(&owner.policy.package_name)
                .into_iter()
                .flatten()
                .filter(|e| e.sequence > after)
                .filter_map(|e| match e.event.as_ref() {
                    Event::SessionRequested(s)
                        if connections::session_rule(&state, &owner.policy, s) =>
                    {
                        Some(s.id.clone())
                    }
                    _ => None,
                })
                .collect();
            let previous = state.local_package_bindings.clone();
            let mut changed = false;
            for id in ids {
                if state
                    .session_routes
                    .get(&id)
                    .is_some_and(|rs| !rs.is_empty() && rs.iter().all(|r| !r.initiated_by_local))
                {
                    match connections::claim_session(&mut state, &owner.policy.principal(), &id) {
                        Ok(value) => changed |= value,
                        Err(_) => continue,
                    }
                }
            }
            if changed && service.persist(&state).is_err() {
                state.local_package_bindings = previous;
                return denied("Incoming package ownership could not be saved");
            }
            select(&state, &owner.policy, after, limit)
        };
        if !selected.is_empty() || tokio::time::Instant::now() >= deadline || limit == 0 {
            return Response::Events(selected);
        }
        let wake = async {
            tokio::select! {_=&mut global=>{},_=&mut app=>{},_ = tokio::time::sleep(Duration::from_millis(50))=>{}}
        };
        if tokio::time::timeout_at(deadline, wake).await.is_err() {
            return Response::Events(Vec::new());
        }
    }
}
pub(super) fn discovery(
    state: &ServiceState,
    policy: &LocalIntegrationPolicy,
    response: Response,
) -> Response {
    match response {
        Response::People(mut rows) if !scope(policy, LocalIntegrationScope::AccountAdmin) => {
            rows.retain(|r| owns_account(state, policy, &r.public_key));
            Response::People(rows)
        }
        Response::Devices(mut rows) if !scope(policy, LocalIntegrationScope::DeviceAdmin) => {
            // Scoped discovery must retain the local identity already exposed by
            // package bootstrap, without revealing other unreviewed devices.
            rows.retain(|r| {
                (r.id == state.current_device_id && r.current && !r.revoked)
                    || owns_device(policy, &r.id)
            });
            Response::Devices(rows)
        }
        Response::Groups(mut rows) if !scope(policy, LocalIntegrationScope::GroupAdmin) => {
            rows.retain(|r| owns_group(policy, &r.id));
            Response::Groups(rows)
        }
        Response::Tunnels(mut rows) => {
            rows.retain(|r| owns_tunnel(policy, r));
            Response::Tunnels(rows)
        }
        Response::PersistentForwards(mut rows) => {
            rows.retain(|r| connections::filter_forward(policy, r));
            Response::PersistentForwards(rows)
        }
        Response::PersistentForwardOperation(Some(row))
            if row.request.as_ref().is_some_and(|r| {
                !policy.connection_rules.iter().any(|rule| {
                    rule.allow_outgoing
                        && rule.target == r.target
                        && rule.tunnel_ids.contains(&r.tunnel_id)
                })
            }) =>
        {
            denied("Persistent operation is outside current connection rules")
        }
        Response::ForwardOperation(Some(row))
            if row.operation.request.as_ref().is_some_and(|r| {
                !policy.connection_rules.iter().any(|rule| {
                    rule.allow_outgoing
                        && rule.target == r.target
                        && rule.tunnel_ids.contains(&r.tunnel_id)
                })
            }) =>
        {
            denied("Forward operation is outside current connection rules")
        }
        other => other,
    }
}
