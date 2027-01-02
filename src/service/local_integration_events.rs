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
    let mut original_generation:Option<Arc<str>>=None;
    loop {
        let global = service.event_notify.notified();
        let app = app_notify.notified();
        let closed = owner.event_closed.notified();
        let account_changed=service.local_integrations.account_events_changed.notified();
        tokio::pin!(account_changed);
        tokio::pin!(global);
        tokio::pin!(app);
        tokio::pin!(closed);
        global.as_mut().enable();
        app.as_mut().enable();
        closed.as_mut().enable();
        account_changed.as_mut().enable();
        #[cfg(test)]
        owner.event_wait_registered.notify_one();
        let selected = {
            let mut state = service.state.lock().await;
            if !owner.open.load(Ordering::Acquire)
                || service.local_integrations.admission_closed()
                || state.local_public_key != owner.policy.account_id
            {
                return denied("Event admission is no longer current");
            }
            let Some(generation)=state.session_write_generation.as_ref().and_then(|generation|{
                generation.current_for(&service.provider_write_generation)?;
                generation.current.as_ref()
            })else{return denied("Event admission generation unavailable");};
            if original_generation.as_ref().is_some_and(|original|!Arc::ptr_eq(original,generation)){
                return denied("Event admission generation changed");
            }
            if original_generation.is_none(){original_generation=Some(generation.clone());}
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
            // Snapshot only before the first genuinely eligible unbound
            // incoming session claim. Idle waits and existing claims never
            // clone the retained package ownership registry.
            let mut previous = None;
            let mut changed = false;
            let mut principal=None;
            for id in ids {
                if state
                    .session_routes
                    .get(&id)
                    .is_some_and(|rs| !rs.is_empty() && rs.iter().all(|r| !r.initiated_by_local))
                {
                    if previous.is_none()&&!state.local_package_bindings.sessions.contains_key(&id){
                        #[cfg(test)]
                        owner.event_binding_snapshots.fetch_add(1,Ordering::Relaxed);
                        previous=Some(state.local_package_bindings.clone());
                    }
                    let principal=principal.get_or_insert_with(||owner.policy.principal());
                    match connections::claim_session(&mut state, principal, &id) {
                        Ok(value) => changed |= value,
                        Err(_) => continue,
                    }
                }
            }
            if changed && service.persist(&state).is_err() {
                if let Some(previous)=previous {state.local_package_bindings=previous;}
                return denied("Incoming package ownership could not be saved");
            }
            select(&state, &owner.policy, after, limit)
        };
        if !owner.open.load(Ordering::Acquire)||service.local_integrations.admission_closed(){
            return denied("Event admission is no longer current");
        }
        if !selected.is_empty() || tokio::time::Instant::now() >= deadline || limit == 0 {
            return Response::Events(selected);
        }
        #[cfg(test)]
        owner.event_wait_armed.notify_one();
        let wake = async {
            tokio::select! {_=&mut global=>{},_=&mut app=>{},_=&mut closed=>{},_=&mut account_changed=>{}}
        };
        if tokio::time::timeout_at(deadline, wake).await.is_err() {
            // A deadline racing retirement/account transition does not
            // turn a stale owner into a successful empty result.
            // The caller's deadline must not wait behind a new State lock.
            let Ok(state)=service.state.try_lock()else{return denied("Event admission cannot be verified at deadline");};
            let current=state.session_write_generation.as_ref().and_then(|generation|{
                generation.current_for(&service.provider_write_generation)?;
                generation.current.as_ref()
            });
            if !owner.open.load(Ordering::Acquire)||service.local_integrations.admission_closed()
                ||state.local_public_key!=owner.policy.account_id
                ||!current.zip(original_generation.as_ref()).is_some_and(|(current,previous)|Arc::ptr_eq(current,previous)){
                return denied("Event admission is no longer current");
            }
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
