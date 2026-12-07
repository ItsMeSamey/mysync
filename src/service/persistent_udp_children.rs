//! Original-account child operation bindings for owned UDP listeners.
use super::*;

#[derive(Clone, Debug)]
pub(in crate::service) struct UdpChildAuthority {
    pub(in crate::service) account: String,
    pub(in crate::service) provider: String,
    pub(in crate::service) forward_id: String,
    pub(in crate::service) association_id: String,
    pub(in crate::service) operation_id: SessionOperationId,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::service) struct UdpChildLedger {
    namespace: String,
    next: u64,
    associations: BTreeMap<String, UdpChildRecord>,
}
#[derive(Clone, Serialize, Deserialize)]
struct UdpChildRecord {
    forward_id: String,
    provider: String,
    operation_id: SessionOperationId,
    session_id: Option<String>,
    admission_finished: bool,
    no_session_admitted: bool,
    local_close_accepted: bool,
    rejected_admission: bool,
    worker_joined: bool,
}

pub(super) fn valid_udp_child_state(state: &ServiceState) -> bool {
    let mut count = 0usize;
    let mut operations = HashSet::new();
    for (app, accounts) in &state.udp_forward_children {
        if !validate_app_id(app) || accounts.len() > MAX_APPLICATION_OPERATION_NAMESPACES {
            return false;
        }
        for (account, ledger) in accounts {
            if validate_public_key(account).is_err()
                || !SessionOperationId::valid_namespace(&ledger.namespace)
                || ledger.next == 0
            {
                return false;
            }
            let Some(session_namespace) = state
                .session_operations
                .get(app)
                .and_then(|values| values.get(&ledger.namespace))
            else {
                return false;
            };
            if session_namespace.retired_through >= ledger.next {
                return false;
            }
            for (association, child) in &ledger.associations {
                count = count.saturating_add(1);
                if count > MAX_DURABLE_SESSIONS
                    || !valid_id(association)
                    || !valid_id(&child.forward_id)
                    || !valid_id(&child.provider)
                    || !child.operation_id.is_valid()
                    || child.operation_id.namespace != ledger.namespace
                    || child.operation_id.sequence >= ledger.next
                    || child.operation_id.sequence <= session_namespace.retired_through
                    || !operations.insert((
                        app,
                        child.operation_id.namespace.as_str(),
                        child.operation_id.sequence,
                    ))
                    || child.session_id.as_ref().is_some_and(|id| !valid_id(id))
                    || (child.no_session_admitted
                        && (!child.admission_finished || child.session_id.is_some()))
                    || ((child.local_close_accepted || child.rejected_admission)
                        && !child.admission_finished)
                    || (child.rejected_admission
                        && (child.local_close_accepted
                            || child.session_id.is_none()
                            || child.no_session_admitted))
                    || (child.worker_joined
                        && !(child.local_close_accepted || child.rejected_admission))
                {
                    return false;
                }
            }
        }
    }
    true
}

fn child<'a>(
    state: &'a ServiceState,
    app: &str,
    authority: &UdpChildAuthority,
) -> Option<&'a UdpChildRecord> {
    state
        .udp_forward_children
        .get(app)?
        .get(&authority.account)?
        .associations
        .get(&authority.association_id)
        .filter(|value| {
            value.forward_id == authority.forward_id
                && value.provider == authority.provider
                && value.operation_id == authority.operation_id
        })
}
fn child_mut<'a>(
    state: &'a mut ServiceState,
    app: &str,
    authority: &UdpChildAuthority,
) -> Option<&'a mut UdpChildRecord> {
    state
        .udp_forward_children
        .get_mut(app)?
        .get_mut(&authority.account)?
        .associations
        .get_mut(&authority.association_id)
        .filter(|value| {
            value.forward_id == authority.forward_id
                && value.provider == authority.provider
                && value.operation_id == authority.operation_id
        })
}
fn put_ledger(state: &mut ServiceState, app: &str, account: &str, ledger: UdpChildLedger) {
    state
        .udp_forward_children
        .entry(app.into())
        .or_default()
        .insert(account.into(), ledger);
}
fn parent<'a>(
    state: &'a ServiceState,
    app: &str,
    account: &str,
    provider: &str,
    forward: &str,
) -> Option<&'a StoredOperation> {
    state
        .persistent_forward_operations
        .get(app)?
        .values()
        .filter(|value| value.account_public_key == account)
        .flat_map(|value| value.operations.values())
        .find(|value| {
            value.transport == TunnelTransport::Udp
                && value.account_public_key == account
                && value.provider_instance == provider
                && value.forward_id.as_deref() == Some(forward)
        })
}
fn session<'a>(
    state: &'a ServiceState,
    app: &str,
    authority: &UdpChildAuthority,
) -> Result<Option<&'a SessionRecord>, String> {
    let Some(namespace) = state
        .session_operations
        .get(app)
        .and_then(|values| values.get(&authority.operation_id.namespace))
    else {
        return Ok(None);
    };
    if authority.operation_id.sequence <= namespace.retired_through {
        return Err("original UDP child operation was retired".into());
    }
    let Some(id) = namespace.sessions.get(&authority.operation_id.sequence) else {
        return Ok(None);
    };
    let value = state
        .sessions
        .iter()
        .find(|value| value.id == *id && value.owner_app == app)
        .ok_or("UDP child operation lost its session")?;
    let owner = parent(
        state,
        app,
        &authority.account,
        &authority.provider,
        &authority.forward_id,
    )
    .ok_or("UDP listener ownership changed")?;
    let request = owner
        .request
        .as_ref()
        .ok_or("UDP listener request is missing")?;
    if value.target != request.target
        || value.protocol != "centeral.tunnel.udp"
        || value.transport != SessionTransport::Datagram
        || value.metadata != BTreeMap::from([("tunnel_id".into(), request.tunnel_id.clone())])
    {
        return Err("UDP child session identity changed".into());
    }
    Ok(Some(value))
}

impl CenteralService {
    pub(in crate::service) fn validate_udp_child_authority(
        &self,
        state: &ServiceState,
        app: &str,
        authority: &UdpChildAuthority,
        admitting: bool,
    ) -> Result<(), String> {
        if !account_matches(state, &authority.account)
            || authority.provider != self.persistent_forward_instance
        {
            return Err("original UDP account or Provider changed".into());
        }
        let owner = parent(
            state,
            app,
            &authority.account,
            &authority.provider,
            &authority.forward_id,
        )
        .ok_or("original UDP listener operation is missing")?;
        let record = child(state, app, authority).ok_or("original UDP child binding is missing")?;
        if admitting {
            if !matches!(owner.phase, Phase::Pending | Phase::Open)
                || record.local_close_accepted
                || record.rejected_admission
                || record.admission_finished
                || !self.persistent_udp.is_admitting(app, &authority.forward_id)
                || !state.apps.iter().any(|value| value.id == app)
                || !local_integration::owned_udp_admission_open(self)
            {
                return Err("original UDP admission is closed".into());
            }
            let request = owner
                .request
                .as_ref()
                .ok_or("UDP listener request is missing")?;
            Self::validate_target(state, &request.target)
                .map_err(|_| "UDP target is no longer authorized".to_string())?;
        }
        Ok(())
    }

    pub(in crate::service) fn udp_child_session_matches(
        &self,
        state: &ServiceState,
        app: &str,
        authority: &UdpChildAuthority,
        id: &str,
    ) -> bool {
        session(state, app, authority).is_ok_and(|value| value.is_some_and(|value| value.id == id))
            && child(state, app, authority).is_some_and(|value| {
                value
                    .session_id
                    .as_deref()
                    .is_none_or(|expected| expected == id)
            })
    }

    pub(in crate::service) fn udp_child_request_matches(
        &self,
        state: &ServiceState,
        app: &str,
        authority: &UdpChildAuthority,
        target: &Target,
        metadata: &BTreeMap<String, String>,
    ) -> bool {
        parent(
            state,
            app,
            &authority.account,
            &authority.provider,
            &authority.forward_id,
        )
        .and_then(|owner| owner.request.as_ref())
        .is_some_and(|request| {
            request.target == *target
                && metadata == &BTreeMap::from([("tunnel_id".into(), request.tunnel_id.clone())])
        })
    }

    pub(in crate::service) fn udp_session_belongs_to_forward(
        &self,
        state: &ServiceState,
        app: &str,
        account: &str,
        provider: &str,
        forward: &str,
        session_id: &str,
    ) -> bool {
        state
            .udp_forward_children
            .get(app)
            .and_then(|accounts| accounts.get(account))
            .is_some_and(|ledger| {
                ledger.associations.iter().any(|(association, value)| {
                    if value.forward_id != forward
                        || value.provider != provider
                        || value.session_id.as_deref() != Some(session_id)
                        || value.local_close_accepted
                        || value.rejected_admission
                        || value.worker_joined
                    {
                        return false;
                    }
                    let authority = UdpChildAuthority {
                        account: account.into(),
                        provider: provider.into(),
                        forward_id: forward.into(),
                        association_id: association.clone(),
                        operation_id: value.operation_id.clone(),
                    };
                    self.validate_udp_child_authority(state, app, &authority, false)
                        .is_ok()
                        && session(state, app, &authority).is_ok_and(|value| {
                            value.is_some_and(|value| {
                                value.id == session_id && value.status == SessionStatus::Open
                            })
                        })
                })
            })
    }

    /// Optional original-owner fence in the existing final per-peer send check.
    /// A non-UDP-owned session keeps the original dispatch contract unchanged.
    pub(in crate::service) fn udp_child_dispatch_current(
        &self,
        state: &ServiceState,
        expected: &SessionRecord,
    ) -> bool {
        let Some(accounts) = state.udp_forward_children.get(&expected.owner_app) else {
            return true;
        };
        for (account, ledger) in accounts {
            for (association, record) in &ledger.associations {
                let mapped = state
                    .session_operations
                    .get(&expected.owner_app)
                    .and_then(|values| values.get(&ledger.namespace))
                    .and_then(|namespace| namespace.sessions.get(&record.operation_id.sequence));
                if mapped.is_none_or(|id| id != &expected.id) {
                    continue;
                }
                let authority = UdpChildAuthority {
                    account: account.clone(),
                    provider: record.provider.clone(),
                    forward_id: record.forward_id.clone(),
                    association_id: association.clone(),
                    operation_id: record.operation_id.clone(),
                };
                return self
                    .validate_udp_child_authority(state, &expected.owner_app, &authority, false)
                    .is_ok()
                    && !record.local_close_accepted
                    && !record.rejected_admission
                    && !record.worker_joined
                    && parent(
                        state,
                        &expected.owner_app,
                        account,
                        &record.provider,
                        &record.forward_id,
                    )
                    .is_some_and(|owner| matches!(owner.phase, Phase::Pending | Phase::Open))
                    && self
                        .persistent_udp
                        .is_admitting(&expected.owner_app, &record.forward_id)
                    && local_integration::owned_udp_admission_open(self);
            }
        }
        true
    }

    pub(in crate::service) fn udp_internal_namespace(
        state: &ServiceState,
        app: &str,
        namespace: &str,
    ) -> bool {
        state.udp_forward_children.get(app).is_some_and(|accounts| {
            accounts
                .values()
                .any(|ledger| ledger.namespace == namespace)
        })
    }

    pub(in crate::service) async fn reserve_udp_forward_child(
        &self,
        app: &str,
        account: &str,
        provider: &str,
        forward: &str,
        association: &str,
    ) -> Result<UdpChildAuthority, String> {
        if !validate_app_id(app) || !valid_id(association) {
            return Err("invalid UDP child identity".into());
        }
        let _dispatch = self.session_operation_dispatch_lock(app).lock_owned().await;
        let _registration = self.controlled.registration_gate.lock().await;
        let mut state = self.state.lock().await;
        if !account_matches(&state, account)
            || provider != self.persistent_forward_instance
            || !state.apps.iter().any(|value| value.id == app)
            || !local_integration::owned_udp_admission_open(self)
            || !self.persistent_udp.is_admitting(app, forward)
        {
            return Err("original UDP owner no longer admits clients".into());
        }
        let owner = parent(&state, app, account, provider, forward)
            .ok_or("original UDP listener operation is missing")?;
        if !matches!(owner.phase, Phase::Pending | Phase::Open) {
            return Err("original UDP listener is closing".into());
        }
        let request = owner
            .request
            .as_ref()
            .ok_or("UDP listener request is missing")?;
        Self::validate_target(&state, &request.target)
            .map_err(|_| "UDP target is no longer authorized".to_string())?;
        if let Some(existing) = state
            .udp_forward_children
            .get(app)
            .and_then(|accounts| accounts.get(account))
            .and_then(|ledger| ledger.associations.get(association))
        {
            if existing.forward_id != forward || existing.provider != provider {
                return Err("UDP association identity changed".into());
            }
            return Ok(UdpChildAuthority {
                account: account.into(),
                provider: provider.into(),
                forward_id: forward.into(),
                association_id: association.into(),
                operation_id: existing.operation_id.clone(),
            });
        }
        let count = state
            .udp_forward_children
            .values()
            .flat_map(BTreeMap::values)
            .map(|ledger| ledger.associations.len())
            .sum::<usize>();
        if count >= MAX_DURABLE_SESSIONS
            || state.udp_forward_children.get(app).is_some_and(|accounts| {
                !accounts.contains_key(account)
                    && accounts.len() >= MAX_APPLICATION_OPERATION_NAMESPACES
            })
        {
            return Err("UDP child operation receipt limit reached".into());
        }
        let previous = state.udp_forward_children.get(app).cloned();
        let existing_namespace = previous
            .as_ref()
            .and_then(|accounts| accounts.get(account))
            .map(|ledger| ledger.namespace.clone());
        let namespace = existing_namespace.clone().unwrap_or_else(new_id);
        if existing_namespace.is_none() {
            if state
                .session_operations
                .get(app)
                .is_some_and(|values| values.contains_key(&namespace))
            {
                return Err("generated UDP namespace already exists".into());
            }
            // Reserve this shared session-namespace budget in the same durable
            // transaction as the first child, before any asynchronous admission.
            Self::advance_session_operation_prefix(&mut state, app, namespace.clone(), 0)
                .map_err(|_| "UDP child namespace limit reached".to_string())?;
        } else if state
            .session_operations
            .get(app)
            .is_none_or(|values| !values.contains_key(&namespace))
        {
            return Err("original UDP session namespace is missing".into());
        }
        let ledger = state
            .udp_forward_children
            .entry(app.into())
            .or_default()
            .entry(account.into())
            .or_insert_with(|| UdpChildLedger {
                namespace: namespace.clone(),
                next: 1,
                associations: BTreeMap::new(),
            });
        let next = ledger
            .next
            .checked_add(1)
            .ok_or("UDP child sequence exhausted")?;
        let operation_id = SessionOperationId {
            namespace: ledger.namespace.clone(),
            sequence: ledger.next,
        };
        ledger.next = next;
        ledger.associations.insert(
            association.into(),
            UdpChildRecord {
                forward_id: forward.into(),
                provider: provider.into(),
                operation_id: operation_id.clone(),
                session_id: None,
                admission_finished: false,
                no_session_admitted: false,
                local_close_accepted: false,
                rejected_admission: false,
                worker_joined: false,
            },
        );
        if let Err(error) = self.persist(&state) {
            match previous {
                Some(value) => {
                    state.udp_forward_children.insert(app.into(), value);
                }
                None => {
                    state.udp_forward_children.remove(app);
                }
            }
            if existing_namespace.is_none()
                && let Some(values) = state.session_operations.get_mut(app)
            {
                values.remove(&namespace);
                if values.is_empty() {
                    state.session_operations.remove(app);
                }
            }
            return Err(bounded_error(error));
        }
        Ok(UdpChildAuthority {
            account: account.into(),
            provider: provider.into(),
            forward_id: forward.into(),
            association_id: association.into(),
            operation_id,
        })
    }

    pub(in crate::service) async fn udp_child_authority(
        &self,
        app: &str,
        account: &str,
        provider: &str,
        forward: &str,
        operation: &SessionOperationId,
    ) -> Result<UdpChildAuthority, String> {
        let state = self.state.lock().await;
        let (association, _) = state
            .udp_forward_children
            .get(app)
            .and_then(|values| values.get(account))
            .and_then(|ledger| {
                ledger.associations.iter().find(|(_, value)| {
                    value.operation_id == *operation
                        && value.forward_id == forward
                        && value.provider == provider
                })
            })
            .ok_or("UDP child operation is not owned by this listener")?;
        let authority = UdpChildAuthority {
            account: account.into(),
            provider: provider.into(),
            forward_id: forward.into(),
            association_id: association.clone(),
            operation_id: operation.clone(),
        };
        self.validate_udp_child_authority(&state, app, &authority, false)?;
        Ok(authority)
    }

    /// The admission call has actually returned; an error is not an unknown IPC
    /// receipt here. Missing state is accepted only for that completed no-session
    /// rejection, never merely because a later query did not find an operation.
    pub(in crate::service) async fn finish_udp_child_admission(
        &self,
        app: &str,
        authority: &UdpChildAuthority,
        response: &Response,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        self.validate_udp_child_authority(&state, app, authority, false)?;
        let actual = session(&state, app, authority)?.cloned();
        let no_session = matches!(response, Response::Error { .. }) && actual.is_none();
        match response {
            Response::Session(value)
                if actual.as_ref().is_some_and(|actual| actual.id == value.id) => {}
            Response::Error { .. } => {}
            _ => return Err("unexpected UDP admission response".into()),
        }
        let previous = state
            .udp_forward_children
            .get(app)
            .and_then(|accounts| accounts.get(&authority.account))
            .cloned()
            .ok_or("UDP child ledger is missing")?;
        let record =
            child_mut(&mut state, app, authority).ok_or("UDP child binding disappeared")?;
        record.admission_finished = true;
        record.no_session_admitted = no_session;
        record.session_id = actual.map(|value| value.id);
        if let Err(error) = self.persist(&state) {
            put_ledger(&mut state, app, &authority.account, previous);
            return Err(bounded_error(error));
        }
        Ok(())
    }

    pub(in crate::service) async fn query_udp_forward_child(
        &self,
        app: &str,
        authority: &UdpChildAuthority,
    ) -> Result<(Option<SessionRecord>, bool), String> {
        let state = self.state.lock().await;
        self.validate_udp_child_authority(&state, app, authority, false)?;
        let value = session(&state, app, authority)?.cloned();
        let record = child(&state, app, authority).ok_or("UDP child binding disappeared")?;
        Ok((
            value,
            record.admission_finished && record.no_session_admitted,
        ))
    }

    pub(in crate::service) async fn acknowledge_udp_child_close(
        &self,
        app: &str,
        authority: &UdpChildAuthority,
        session_id: Option<&str>,
        admission_attempted: bool,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        self.validate_udp_child_authority(&state, app, authority, false)?;
        let actual = session(&state, app, authority)?;
        if let Some(id) = session_id {
            if actual.is_none_or(|value| value.id != id || value.status != SessionStatus::Closed) {
                return Err("UDP local session close is unconfirmed".into());
            }
        } else {
            let record = child(&state, app, authority).ok_or("UDP child binding disappeared")?;
            if actual.is_some()
                || (admission_attempted
                    && !(record.admission_finished && record.no_session_admitted))
            {
                return Err("UDP child admission remains unresolved".into());
            }
        }
        let previous = state
            .udp_forward_children
            .get(app)
            .and_then(|accounts| accounts.get(&authority.account))
            .cloned()
            .ok_or("UDP child ledger is missing")?;
        let record =
            child_mut(&mut state, app, authority).ok_or("UDP child binding disappeared")?;
        record.admission_finished = true;
        record.no_session_admitted = session_id.is_none();
        record.local_close_accepted = true;
        record.session_id = session_id.map(str::to_string);
        if let Err(error) = self.persist(&state) {
            put_ledger(&mut state, app, &authority.account, previous);
            return Err(bounded_error(error));
        }
        Ok(())
    }
    pub(in crate::service) async fn acknowledge_udp_child_rejection(
        &self,
        app: &str,
        authority: &UdpChildAuthority,
        session_id: &str,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        self.validate_udp_child_authority(&state, app, authority, false)?;
        let actual = session(&state, app, authority)?;
        if actual
            .is_none_or(|value| value.id != session_id || value.status != SessionStatus::Rejected)
            || child(&state, app, authority).is_none_or(|record| {
                !record.admission_finished || record.session_id.as_deref() != Some(session_id)
            })
        {
            return Err("original UDP admission rejection is unconfirmed".into());
        }
        let previous = state
            .udp_forward_children
            .get(app)
            .and_then(|accounts| accounts.get(&authority.account))
            .cloned()
            .ok_or("UDP child ledger is missing")?;
        let record =
            child_mut(&mut state, app, authority).ok_or("UDP child binding disappeared")?;
        record.rejected_admission = true;
        if let Err(error) = self.persist(&state) {
            put_ledger(&mut state, app, &authority.account, previous);
            return Err(bounded_error(error));
        }
        Ok(())
    }

    /// Called only by the retained registry after the association JoinHandle
    /// returned. Close acceptance alone cannot reclaim worker-owned identity.
    pub(in crate::service) async fn join_udp_forward_child(
        &self,
        app: &str,
        account: &str,
        provider: &str,
        forward: &str,
        operation: &SessionOperationId,
    ) -> Result<(), String> {
        let _dispatch = self.session_operation_dispatch_lock(app).lock_owned().await;
        let mut state = self.state.lock().await;
        if !account_matches(&state, account)
            || provider != self.persistent_forward_instance
            || parent(&state, app, account, provider, forward).is_none()
        {
            return Err("original UDP owner changed before worker join receipt".into());
        }
        let ledger = state
            .udp_forward_children
            .get(app)
            .and_then(|accounts| accounts.get(account))
            .ok_or("UDP child ledger is missing")?;
        if operation.namespace != ledger.namespace
            || !operation.is_valid()
            || operation.sequence >= ledger.next
        {
            return Err("UDP child identity changed before worker join receipt".into());
        }
        let retired = state
            .session_operations
            .get(app)
            .and_then(|values| values.get(&ledger.namespace))
            .map_or(0, |value| value.retired_through);
        if operation.sequence <= retired {
            return Ok(());
        } // original durable joined-prefix receipt
        let (association, record) = ledger
            .associations
            .iter()
            .find(|(_, value)| {
                value.operation_id == *operation
                    && value.forward_id == forward
                    && value.provider == provider
            })
            .ok_or("UDP child binding disappeared before worker join receipt")?;
        if !(record.local_close_accepted || record.rejected_admission) {
            return Err("UDP child cleanup remains unresolved".into());
        }
        let association = association.clone();
        let previous_ledger = ledger.clone();
        let namespace = ledger.namespace.clone();
        // Validate and stage the joined receipt before changing either durable
        // ledger. Prefix rejection leaves the original child ledger untouched.
        let mut updated_ledger = previous_ledger.clone();
        updated_ledger
            .associations
            .get_mut(&association)
            .ok_or("UDP child binding disappeared before worker join receipt")?
            .worker_joined = true;
        let first_pending = updated_ledger
            .associations
            .values()
            .filter(|value| !value.worker_joined)
            .map(|value| value.operation_id.sequence)
            .min()
            .unwrap_or(updated_ledger.next);
        let through = first_pending - 1;
        let previous_namespace = if through > retired {
            match Self::advance_session_operation_prefix(
                &mut state,
                app,
                namespace.clone(),
                through,
            ) {
                Ok((previous, _)) => Some(previous),
                Err(_) => {
                    return Err("UDP child session prefix is not safely retirable".into());
                }
            }
        } else {
            None
        };
        if through > retired {
            updated_ledger
                .associations
                .retain(|_, value| value.operation_id.sequence > through);
        }
        put_ledger(&mut state, app, account, updated_ledger);
        if let Err(error) = self.persist(&state) {
            put_ledger(&mut state, app, account, previous_ledger);
            if let Some(previous) = previous_namespace {
                if let Some(previous) = previous {
                    state
                        .session_operations
                        .entry(app.into())
                        .or_default()
                        .insert(namespace, previous);
                } else if let Some(values) = state.session_operations.get_mut(app) {
                    values.remove(&namespace);
                    if values.is_empty() {
                        state.session_operations.remove(app);
                    }
                }
            }
            return Err(bounded_error(error));
        }
        Ok(())
    }
}
