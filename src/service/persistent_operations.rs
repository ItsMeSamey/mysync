//! Durable operation identities for persistent listener admission and cleanup.

use super::*;
use centeral_sdk::protocol::{
    PersistentForwardCloseOutcome, PersistentForwardOperationPhase as Phase,
    PersistentForwardOperationRecord, PersistentForwardOperationRequest, PersistentForwardRecord,
    PersistentTcpForwardObservations, SessionOperationId, TransportForwardOperationRecord,
    TunnelTransport, UdpForwardCloseOutcome,
};

#[path = "persistent_udp_children.rs"]
mod udp_children;
pub(super) use udp_children::{UdpChildAuthority, UdpChildLedger};

const MAX_APPLICATION_OPERATION_NAMESPACES: usize = 64;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct OperationNamespace {
    pub(super) account_public_key: String,
    pub(super) retired_through: u64,
    pub(super) operations: BTreeMap<u64, StoredOperation>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct StoredOperation {
    #[serde(default = "tcp_transport", skip_serializing_if = "is_tcp")]
    transport: TunnelTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    udp_close: Option<UdpForwardCloseOutcome>,
    account_public_key: String,
    provider_instance: String,
    request: Option<PersistentForwardOperationRequest>,
    forward_id: Option<String>,
    phase: Phase,
    forward: Option<PersistentForwardRecord>,
    close: Option<PersistentForwardCloseOutcome>,
    error: Option<String>,
}

impl StoredOperation {
    pub(super) fn forward_id(&self) -> Option<&str> {
        self.forward_id.as_deref()
    }
    pub(super) fn matches_close_observation(
        &self,
        account: &str,
        provider: &str,
        forward: &PersistentForwardRecord,
    ) -> bool {
        self.account_public_key == account
            && self.provider_instance == provider
            && self.transport == TunnelTransport::Tcp
            && self.forward.as_ref() == Some(forward)
            && forward_matches(self, forward)
            && matches!(self.phase, Phase::Closing | Phase::Closed)
            && self.close.as_ref().is_some_and(|close| close.local_closed)
    }
    fn cancelled(account: &str, provider: &str, transport: TunnelTransport) -> Self {
        Self {
            transport,
            udp_close: None,
            account_public_key: account.into(),
            provider_instance: provider.into(),
            request: None,
            forward_id: None,
            phase: Phase::Cancelled,
            forward: None,
            close: None,
            error: None,
        }
    }

    fn terminal(&self) -> bool {
        match self.phase {
            Phase::Closed => match self.transport {
                TunnelTransport::Tcp => {
                    self.udp_close.is_none() && self.close.as_ref().is_some_and(confirmed_close)
                }
                TunnelTransport::Udp => {
                    self.close.is_none()
                        && self
                            .udp_close
                            .as_ref()
                            .is_some_and(UdpForwardCloseOutcome::is_locally_closed)
                }
            },
            Phase::Failed | Phase::Cancelled => {
                self.forward.is_none() && self.close.is_none() && self.udp_close.is_none()
            }
            _ => false,
        }
    }

    fn observe(
        &self,
        operation_id: SessionOperationId,
        provider: &str,
    ) -> PersistentForwardOperationRecord {
        let current = self.provider_instance == provider;
        PersistentForwardOperationRecord {
            operation_id,
            account_public_key: self.account_public_key.clone(),
            provider_instance: self.provider_instance.clone(),
            provider_current: current,
            request: self.request.clone(),
            phase: if !current && !self.terminal() {
                Phase::Interrupted
            } else {
                self.phase
            },
            forward: self.forward.clone(),
            close: self.close.clone(),
            error: self.error.clone(),
        }
    }
}

enum OperationClose {
    Tcp(PersistentForwardCloseOutcome),
    Udp(UdpForwardCloseOutcome),
}
impl OperationClose {
    fn terminal(&self) -> bool {
        match self {
            Self::Tcp(value) => confirmed_close(value),
            Self::Udp(value) => value.is_locally_closed(),
        }
    }
}
fn tcp_transport() -> TunnelTransport {
    TunnelTransport::Tcp
}
fn is_tcp(value: &TunnelTransport) -> bool {
    *value == TunnelTransport::Tcp
}
fn observe_response(
    operation: &StoredOperation,
    id: SessionOperationId,
    provider: &str,
    generic: bool,
) -> Response {
    wrap_observation(
        operation.observe(id, provider),
        operation.transport,
        operation.udp_close.clone(),
        generic,
    )
}
fn wrap_observation(
    operation: PersistentForwardOperationRecord,
    transport: TunnelTransport,
    udp_close: Option<UdpForwardCloseOutcome>,
    generic: bool,
) -> Response {
    if generic {
        Response::ForwardOperation(Some(TransportForwardOperationRecord {
            transport,
            operation,
            udp_close,
        }))
    } else {
        Response::PersistentForwardOperation(Some(operation))
    }
}
fn no_observation(generic: bool) -> Response {
    if generic {
        Response::ForwardOperation(None)
    } else {
        Response::PersistentForwardOperation(None)
    }
}
fn transport_matches(operation: &StoredOperation, transport: TunnelTransport) -> bool {
    operation.transport == transport
}

fn confirmed_close(outcome: &PersistentForwardCloseOutcome) -> bool {
    outcome.local_closed
        && outcome.remote_confirmed
        && outcome.pending_connections.is_empty()
        && outcome.untracked_cleanup_connections == 0
}

fn bounded_error(mut error: String) -> String {
    while error.len() > 1024 {
        error.pop();
    }
    error
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_SESSION_ID_BYTES
}

fn valid_request(request: &PersistentForwardOperationRequest) -> bool {
    validate_resource_id(&request.tunnel_id)
        && match &request.target {
            Target::Account { public_key } => validate_public_key(public_key).is_ok(),
            Target::Device { device_id } => validate_public_key(device_id).is_ok(),
            Target::AccountDevice {
                public_key,
                device_id,
            } => validate_public_key(public_key).is_ok() && validate_public_key(device_id).is_ok(),
            Target::Group { .. } => false,
        }
}

fn namespace_count(state: &ServiceState) -> usize {
    state
        .persistent_forward_operations
        .values()
        .map(BTreeMap::len)
        .sum()
}

fn operation_count(state: &ServiceState) -> usize {
    state
        .persistent_forward_operations
        .values()
        .flat_map(BTreeMap::values)
        .fold(0usize, |count, namespace| {
            count.saturating_add(namespace.operations.len())
        })
}

fn can_add_namespace(state: &ServiceState, app: &str, namespace: &str) -> bool {
    state
        .persistent_forward_operations
        .get(app)
        .is_some_and(|values| values.contains_key(namespace))
        || (namespace_count(state) < MAX_DURABLE_SESSIONS
            && state
                .persistent_forward_operations
                .get(app)
                .map_or(0, BTreeMap::len)
                < MAX_APPLICATION_OPERATION_NAMESPACES)
}

fn lookup<'a>(
    state: &'a ServiceState,
    app: &str,
    operation: &SessionOperationId,
) -> Result<Option<&'a StoredOperation>, &'static str> {
    let Some(namespace) = state
        .persistent_forward_operations
        .get(app)
        .and_then(|values| values.get(&operation.namespace))
    else {
        return Ok(None);
    };
    if namespace.account_public_key != state.local_public_key {
        return Err("operation_account");
    }
    if operation.sequence <= namespace.retired_through {
        return Err("operation_retired");
    }
    Ok(namespace.operations.get(&operation.sequence))
}

fn put(
    state: &mut ServiceState,
    app: &str,
    operation: &SessionOperationId,
    value: StoredOperation,
) {
    let namespace = state
        .persistent_forward_operations
        .entry(app.into())
        .or_default()
        .entry(operation.namespace.clone())
        .or_insert_with(|| OperationNamespace {
            account_public_key: value.account_public_key.clone(),
            ..OperationNamespace::default()
        });
    namespace.operations.insert(operation.sequence, value);
}

fn previous_namespace(
    state: &ServiceState,
    app: &str,
    namespace: &str,
) -> Option<OperationNamespace> {
    state
        .persistent_forward_operations
        .get(app)
        .and_then(|values| values.get(namespace))
        .cloned()
}

fn restore_namespace(
    state: &mut ServiceState,
    app: &str,
    namespace: &str,
    previous: Option<OperationNamespace>,
) {
    if let Some(previous) = previous {
        state
            .persistent_forward_operations
            .entry(app.into())
            .or_default()
            .insert(namespace.into(), previous);
    } else if let Some(values) = state.persistent_forward_operations.get_mut(app) {
        values.remove(namespace);
        if values.is_empty() {
            state.persistent_forward_operations.remove(app);
        }
    }
}

fn account_matches(state: &ServiceState, expected: &str) -> bool {
    validate_public_key(expected).is_ok() && expected == state.local_public_key
}

fn forward_matches(stored: &StoredOperation, actual: &PersistentForwardRecord) -> bool {
    stored.forward_id.as_deref() == Some(actual.id.as_str())
        && stored.request.as_ref().is_some_and(|request| {
            request.target == actual.target
                && request.tunnel_id == actual.tunnel_id
                && (request.local_port == 0 || request.local_port == actual.port)
        })
        && actual.host == "127.0.0.1"
        && actual.port != 0
}

pub(super) fn valid_operation_state(state: &ServiceState) -> bool {
    if !udp_children::valid_udp_child_state(state)
        || namespace_count(state) > MAX_DURABLE_SESSIONS
        || operation_count(state) > MAX_DURABLE_SESSIONS
    {
        return false;
    }
    let mut ids = HashSet::new();
    for (app, namespaces) in &state.persistent_forward_operations {
        if !validate_app_id(app) || namespaces.len() > MAX_APPLICATION_OPERATION_NAMESPACES {
            return false;
        }
        for (namespace_id, namespace) in namespaces {
            if !SessionOperationId::valid_namespace(namespace_id)
                || validate_public_key(&namespace.account_public_key).is_err()
            {
                return false;
            }
            for (sequence, stored) in &namespace.operations {
                if *sequence == 0
                    || *sequence <= namespace.retired_through
                    || validate_public_key(&stored.account_public_key).is_err()
                    || stored.account_public_key != namespace.account_public_key
                    || !valid_id(&stored.provider_instance)
                    || stored
                        .error
                        .as_ref()
                        .is_some_and(|error| error.len() > 1024)
                    || stored.request.as_ref().is_some_and(|request| {
                        !valid_request(request)
                            || (stored.transport == TunnelTransport::Udp
                                && !matches!(
                                    request.target,
                                    Target::Device { .. } | Target::AccountDevice { .. }
                                ))
                    })
                    || stored
                        .forward_id
                        .as_ref()
                        .is_some_and(|id| !valid_id(id) || !ids.insert(id.clone()))
                    || stored.forward.as_ref().is_some_and(|forward| {
                        !forward_matches(stored, forward)
                            || forward
                                .last_error
                                .as_ref()
                                .is_some_and(|error| error.len() > 1024)
                    })
                {
                    return false;
                }
                if (stored.transport == TunnelTransport::Tcp && stored.udp_close.is_some())
                    || (stored.transport == TunnelTransport::Udp && stored.close.is_some())
                    || stored.udp_close.as_ref().is_some_and(|close| {
                        stored.forward_id.as_deref() != Some(close.forward_id.as_str())
                            || close.pending_associations.len() > MAX_DURABLE_SESSIONS
                            || close
                                .last_error
                                .as_ref()
                                .is_some_and(|error| error.len() > 1024)
                            || close.pending_associations.iter().any(|pending| {
                                !valid_id(&pending.association_id)
                                    || !pending.operation_id.is_valid()
                                    || pending.session_id.as_ref().is_some_and(|id| !valid_id(id))
                            })
                            || (close.local_session_closes_accepted
                                && (!close.pending_associations.is_empty()
                                    || close.untracked_cleanup_associations != 0))
                    })
                {
                    return false;
                }
                if let Some(close) = &stored.close
                    && (stored.forward_id.as_deref() != Some(close.forward_id.as_str())
                        || close.pending_connections.len() > MAX_DURABLE_SESSIONS
                        || close
                            .last_error
                            .as_ref()
                            .is_some_and(|error| error.len() > 1024)
                        || close.pending_connections.iter().any(|pending| {
                            !valid_id(&pending.forward_id) || !valid_id(&pending.session_id)
                        })
                        || (close.remote_confirmed && !confirmed_close(close)))
                {
                    return false;
                }
                let valid_phase = match stored.phase {
                    Phase::Pending => {
                        stored.request.is_some()
                            && stored.forward_id.is_some()
                            && stored.forward.is_none()
                            && stored.close.is_none()
                            && stored.udp_close.is_none()
                    }
                    Phase::Open => {
                        stored.request.is_some()
                            && stored.forward.is_some()
                            && stored.close.is_none()
                            && stored.udp_close.is_none()
                    }
                    Phase::Closing => stored.request.is_some() && stored.forward_id.is_some(),
                    Phase::Closed => stored.request.is_some() && stored.terminal(),
                    Phase::Failed => {
                        stored.request.is_some()
                            && stored.forward.is_none()
                            && stored.close.is_none()
                            && stored.udp_close.is_none()
                            && stored.error.is_some()
                    }
                    Phase::Cancelled => {
                        stored.forward.is_none()
                            && stored.close.is_none()
                            && stored.udp_close.is_none()
                    }
                    Phase::Interrupted => false,
                };
                if !valid_phase {
                    return false;
                }
            }
        }
    }
    true
}

impl CenteralService {
    fn release_transport_operation_owner(
        &self,
        app: &str,
        operation: &StoredOperation,
    ) -> Result<(), String> {
        match operation.transport {
            TunnelTransport::Tcp => {
                let close = operation
                    .close
                    .as_ref()
                    .ok_or("missing TCP closure receipt")?;
                if self.tcp_v2.listeners.get(app, &close.forward_id).is_some() {
                    self.tcp_v2
                        .listeners
                        .release_confirmed(app, &close.forward_id, close)?;
                }
            }
            TunnelTransport::Udp => {
                let close = operation
                    .udp_close
                    .as_ref()
                    .ok_or("missing UDP closure receipt")?;
                if self.persistent_udp.get(app, &close.forward_id).is_some() {
                    self.persistent_udp
                        .release_confirmed(app, &close.forward_id, close)?;
                }
            }
        }
        Ok(())
    }
    fn acknowledge_transport_close(
        &self,
        app: &str,
        id: &str,
        outcome: &OperationClose,
        terminal: bool,
    ) -> Result<(), String> {
        match outcome {
            OperationClose::Tcp(close) if terminal => {
                self.tcp_v2.listeners.release_confirmed(app, id, close)
            }
            OperationClose::Tcp(close) if close.local_closed => self
                .tcp_v2
                .listeners
                .acknowledge_durable_close(app, id, close),
            OperationClose::Udp(close) if terminal => {
                self.persistent_udp.release_confirmed(app, id, close)
            }
            OperationClose::Udp(close)
                if close.local_listener_joined && close.local_workers_joined =>
            {
                self.persistent_udp
                    .acknowledge_durable_close(app, id, close)
            }
            _ => Ok(()),
        }
    }
    /// Identity changes preserve historical receipts but stop admission on their
    /// exact original listener owners. Persistence calls this without awaiting.
    pub(super) fn revalidate_persistent_forward_operations(&self, state: &ServiceState) {
        for (app, namespaces) in &state.persistent_forward_operations {
            for namespace in namespaces.values() {
                if namespace.account_public_key == state.local_public_key {
                    continue;
                }
                for operation in namespace.operations.values() {
                    if operation.provider_instance == self.persistent_forward_instance
                        && let Some(id) = &operation.forward_id
                    {
                        match operation.transport {
                            TunnelTransport::Tcp => self.tcp_v2.listeners.stop_forward(app, id),
                            TunnelTransport::Udp => self.persistent_udp.stop_forward(app, id),
                        }
                    }
                }
            }
        }
    }

    pub(super) async fn open_persistent_forward_operation(
        &self,
        app_id: &str,
        operation_id: SessionOperationId,
        expected_account: String,
        request: PersistentForwardOperationRequest,
    ) -> Response {
        self.open_transport_forward_operation(
            app_id,
            operation_id,
            expected_account,
            request,
            TunnelTransport::Tcp,
            false,
        )
        .await
    }
    pub(super) async fn open_generic_forward_operation(
        &self,
        app_id: &str,
        operation_id: SessionOperationId,
        expected_account: String,
        request: PersistentForwardOperationRequest,
        transport: TunnelTransport,
    ) -> Response {
        self.open_transport_forward_operation(
            app_id,
            operation_id,
            expected_account,
            request,
            transport,
            true,
        )
        .await
    }
    fn persistent_listener_get(
        &self,
        app: &str,
        id: &str,
        transport: TunnelTransport,
    ) -> Option<PersistentForwardRecord> {
        match transport {
            TunnelTransport::Tcp => self.tcp_v2.listeners.get(app, id),
            TunnelTransport::Udp => self.persistent_udp.get(app, id),
        }
    }
    async fn open_transport_forward_operation(
        &self,
        app_id: &str,
        operation_id: SessionOperationId,
        expected_account: String,
        request: PersistentForwardOperationRequest,
        transport: TunnelTransport,
        generic: bool,
    ) -> Response {
        if !validate_app_id(app_id)
            || !operation_id.is_valid()
            || !valid_request(&request)
            || (transport == TunnelTransport::Udp
                && !matches!(
                    request.target,
                    Target::Device { .. } | Target::AccountDevice { .. }
                ))
        {
            return rejected(
                "operation_id",
                if transport == TunnelTransport::Tcp {
                    "invalid persistent TCP operation or request"
                } else {
                    "invalid persistent forward operation or request"
                },
            );
        }
        let _dispatch = self
            .session_operation_dispatch_lock(app_id)
            .lock_owned()
            .await;
        let _registration = self.controlled.registration_gate.lock().await;
        let mut state = self.state.lock().await;
        if transport == TunnelTransport::Udp && !local_integration::owned_udp_admission_open(self) {
            return rejected(
                "permission_denied",
                "original UDP application owner is no longer active",
            );
        }

        if !account_matches(&state, &expected_account) {
            return rejected("account_changed", "Provider account changed");
        }
        let existing = match lookup(&state, app_id, &operation_id) {
            Ok(value) => value.cloned(),
            Err(code) => {
                return rejected(
                    code,
                    if transport == TunnelTransport::Tcp {
                        "persistent TCP operation is retired or belongs to another account"
                    } else {
                        "persistent forward operation is retired or belongs to another account"
                    },
                );
            }
        };
        let mut operation = if let Some(existing) = existing {
            if !transport_matches(&existing, transport) {
                return rejected("operation_mismatch", "persistent forward transport changed");
            }
            if existing.phase == Phase::Cancelled {
                return rejected(
                    "operation_cancelled",
                    if transport == TunnelTransport::Tcp {
                        "persistent TCP operation was cancelled before admission"
                    } else {
                        "persistent forward operation was cancelled before admission"
                    },
                );
            }
            if existing.request.as_ref() != Some(&request) {
                return rejected(
                    "operation_mismatch",
                    if transport == TunnelTransport::Tcp {
                        "persistent TCP operation arguments changed"
                    } else {
                        "persistent forward operation arguments changed"
                    },
                );
            }
            if existing.provider_instance != self.persistent_forward_instance
                || !matches!(existing.phase, Phase::Pending | Phase::Open)
            {
                return observe_response(
                    &existing,
                    operation_id,
                    &self.persistent_forward_instance,
                    generic,
                );
            }
            existing
        } else {
            if !can_add_namespace(&state, app_id, &operation_id.namespace)
                || operation_count(&state) >= MAX_DURABLE_SESSIONS
            {
                return rejected(
                    "operation_limit",
                    if transport == TunnelTransport::Tcp {
                        "persistent TCP operation receipt limit reached"
                    } else {
                        "persistent forward operation receipt limit reached"
                    },
                );
            }
            if !state.apps.iter().any(|app| app.id == app_id) {
                return rejected("application", "application is not registered");
            }
            if transport == TunnelTransport::Udp
                && !Self::app_accepts_protocol(&state, app_id, "centeral.tunnel.udp")
            {
                return rejected(
                    "application_protocol",
                    "application must register centeral.tunnel.udp before opening a UDP listener",
                );
            }
            if let Err(response) = Self::validate_target(&state, &request.target) {
                return *response;
            }
            let intent = StoredOperation {
                transport,
                udp_close: None,
                account_public_key: expected_account.clone(),
                provider_instance: self.persistent_forward_instance.clone(),
                request: Some(request.clone()),
                forward_id: Some(new_id()),
                phase: Phase::Pending,
                forward: None,
                close: None,
                error: None,
            };
            let previous = previous_namespace(&state, app_id, &operation_id.namespace);
            put(&mut state, app_id, &operation_id, intent.clone());
            if let Err(error) = self.persist(&state) {
                restore_namespace(&mut state, app_id, &operation_id.namespace, previous);
                return rejected("storage", &bounded_error(error));
            }
            intent
        };
        let Some(forward_id) = operation.forward_id.clone() else {
            return rejected(
                "operation_state",
                "persistent forward operation has no listener identity",
            );
        };
        if let Some(actual) = self.persistent_listener_get(app_id, &forward_id, transport) {
            if !forward_matches(&operation, &actual) {
                return rejected(
                    "operation_state",
                    if transport == TunnelTransport::Tcp {
                        "persistent TCP listener identity changed"
                    } else {
                        "persistent forward listener identity changed"
                    },
                );
            }
            operation.forward = Some(actual);
            operation.phase = Phase::Open;
        } else if operation.phase == Phase::Open {
            // Never reopen an admitted listener whose original ownership is gone.
            let mut observed = operation.observe(operation_id, &self.persistent_forward_instance);
            observed.phase = Phase::Interrupted;
            return wrap_observation(
                observed,
                operation.transport,
                operation.udp_close.clone(),
                generic,
            );
        } else {
            if !state.apps.iter().any(|app| app.id == app_id) {
                return rejected("application", "application is not registered");
            }
            if transport == TunnelTransport::Udp
                && !Self::app_accepts_protocol(&state, app_id, "centeral.tunnel.udp")
            {
                return rejected(
                    "application_protocol",
                    "application must register centeral.tunnel.udp before opening a UDP listener",
                );
            }
            if let Err(response) = Self::validate_target(&state, &request.target) {
                return *response;
            }
            // The registration gate and state remain held from the durable intent
            // through bind and result persistence. There is no await in this interval.
            let admitted = match transport {
                TunnelTransport::Tcp => self.open_identified_persistent_tcp_forward_locked(
                    app_id,
                    request.target.clone(),
                    request.tunnel_id.clone(),
                    request.local_port,
                    forward_id,
                ),
                TunnelTransport::Udp => self.open_identified_persistent_udp_forward_locked(
                    app_id,
                    &expected_account,
                    request.target.clone(),
                    request.tunnel_id.clone(),
                    request.local_port,
                    forward_id,
                ),
            };
            match admitted {
                Ok(forward) => {
                    operation.forward = Some(forward);
                    operation.phase = Phase::Open;
                }
                Err(error) => {
                    operation.phase = Phase::Failed;
                    operation.error = Some(bounded_error(error));
                }
            }
        }
        let previous = previous_namespace(&state, app_id, &operation_id.namespace);
        put(&mut state, app_id, &operation_id, operation.clone());
        if let Err(error) = self.persist(&state) {
            // A successfully bound identified listener remains owned in Registry.
            // The durable Pending intent resolves that exact ID on a later retry.
            restore_namespace(&mut state, app_id, &operation_id.namespace, previous);
            return rejected("storage", &bounded_error(error));
        }
        observe_response(
            &operation,
            operation_id,
            &self.persistent_forward_instance,
            generic,
        )
    }

    pub(super) async fn get_persistent_forward_operation(
        &self,
        app: &str,
        id: SessionOperationId,
        account: String,
    ) -> Response {
        self.get_transport_forward_operation(app, id, account, TunnelTransport::Tcp, false)
            .await
    }
    pub(super) async fn get_generic_forward_operation(
        &self,
        app: &str,
        id: SessionOperationId,
        account: String,
        transport: TunnelTransport,
    ) -> Response {
        self.get_transport_forward_operation(app, id, account, transport, true)
            .await
    }
    async fn get_transport_forward_operation(
        &self,
        app_id: &str,
        operation_id: SessionOperationId,
        expected_account: String,
        transport: TunnelTransport,
        generic: bool,
    ) -> Response {
        if !validate_app_id(app_id) || !operation_id.is_valid() {
            return rejected(
                "operation_id",
                if transport == TunnelTransport::Tcp {
                    "invalid persistent TCP operation identity"
                } else {
                    "invalid persistent forward operation identity"
                },
            );
        }
        let state = self.state.lock().await;
        if !account_matches(&state, &expected_account) {
            return rejected("account_changed", "Provider account changed");
        }
        let operation = match lookup(&state, app_id, &operation_id) {
            Ok(Some(value)) => value,
            Ok(None) => return no_observation(generic),
            Err(code) => {
                return rejected(
                    code,
                    if transport == TunnelTransport::Tcp {
                        "persistent TCP operation is retired or belongs to another account"
                    } else {
                        "persistent forward operation is retired or belongs to another account"
                    },
                );
            }
        };
        if !transport_matches(operation, transport) {
            return rejected("operation_mismatch", "persistent forward transport changed");
        }
        let mut observed = operation.observe(operation_id, &self.persistent_forward_instance);
        if observed.provider_current
            && matches!(
                operation.phase,
                Phase::Pending | Phase::Open | Phase::Closing
            )
        {
            if let Some(actual) = operation
                .forward_id
                .as_ref()
                .and_then(|id| self.persistent_listener_get(app_id, id, transport))
            {
                if !forward_matches(operation, &actual) {
                    return rejected(
                        "operation_state",
                        if transport == TunnelTransport::Tcp {
                            "persistent TCP listener identity changed"
                        } else {
                            "persistent forward listener identity changed"
                        },
                    );
                }
                observed.forward = Some(actual);
            } else if operation.phase == Phase::Open {
                observed.phase = Phase::Interrupted;
            }
        }
        wrap_observation(observed, transport, operation.udp_close.clone(), generic)
    }

    pub(super) async fn close_persistent_forward_operation(
        &self,
        app: &str,
        id: SessionOperationId,
        account: String,
    ) -> Response {
        self.close_transport_forward_operation(app, id, account, TunnelTransport::Tcp, false, None)
            .await
    }
    pub(super) async fn close_generic_forward_operation(
        &self,
        app: &str,
        id: SessionOperationId,
        account: String,
        transport: TunnelTransport,
    ) -> Response {
        self.close_transport_forward_operation(app, id, account, transport, true, None)
            .await
    }
    /// The response is the unmodified durable Close result; observations are a
    /// transient copy for independently authorized outer-envelope publication.
    pub(super) async fn close_persistent_forward_operation_observed(
        &self,
        app: &str,
        id: SessionOperationId,
        account: String,
    ) -> (Response, Option<PersistentTcpForwardObservations>) {
        let mut observations = None;
        let response = self
            .close_transport_forward_operation(
                app,
                id,
                account,
                TunnelTransport::Tcp,
                false,
                Some(&mut observations),
            )
            .await;
        (response, observations)
    }

    async fn close_transport_forward_operation(
        &self,
        app_id: &str,
        operation_id: SessionOperationId,
        expected_account: String,
        transport: TunnelTransport,
        generic: bool,
        capture: Option<&mut Option<PersistentTcpForwardObservations>>,
    ) -> Response {
        if !validate_app_id(app_id) || !operation_id.is_valid() {
            return rejected(
                "operation_id",
                if transport == TunnelTransport::Tcp {
                    "invalid persistent TCP operation identity"
                } else {
                    "invalid persistent forward operation identity"
                },
            );
        }
        let dispatch = self
            .session_operation_dispatch_lock(app_id)
            .lock_owned()
            .await;
        let mut state = self.state.lock().await;
        if !account_matches(&state, &expected_account) {
            return rejected("account_changed", "Provider account changed");
        }
        let previous = previous_namespace(&state, app_id, &operation_id.namespace);
        let existing = match lookup(&state, app_id, &operation_id) {
            Ok(value) => value.cloned(),
            Err(code) => {
                return rejected(
                    code,
                    if transport == TunnelTransport::Tcp {
                        "persistent TCP operation is retired or belongs to another account"
                    } else {
                        "persistent forward operation is retired or belongs to another account"
                    },
                );
            }
        };
        let Some(mut operation) = existing else {
            if !state.apps.iter().any(|app| app.id == app_id)
                || !can_add_namespace(&state, app_id, &operation_id.namespace)
                || operation_count(&state) >= MAX_DURABLE_SESSIONS
            {
                return rejected(
                    "operation_limit",
                    if transport == TunnelTransport::Tcp {
                        "cannot retain a new persistent TCP cancellation"
                    } else {
                        "cannot retain a new persistent forward cancellation"
                    },
                );
            }
            let cancelled = StoredOperation::cancelled(
                &expected_account,
                &self.persistent_forward_instance,
                transport,
            );
            put(&mut state, app_id, &operation_id, cancelled.clone());
            if let Err(error) = self.persist(&state) {
                restore_namespace(&mut state, app_id, &operation_id.namespace, previous);
                return rejected("storage", &bounded_error(error));
            }
            return observe_response(
                &cancelled,
                operation_id,
                &self.persistent_forward_instance,
                generic,
            );
        };
        if !transport_matches(&operation, transport) {
            return rejected("operation_mismatch", "persistent forward transport changed");
        }
        if operation.provider_instance != self.persistent_forward_instance {
            return observe_response(
                &operation,
                operation_id,
                &self.persistent_forward_instance,
                generic,
            );
        }
        if operation.terminal() {
            // Only this durable, confirmed Closed receipt permits replay after
            // its exact Registry owner was already released. Absence alone is
            // never used to turn an unresolved operation into Closed.
            if operation.phase == Phase::Closed
                && let Err(error) = self.release_transport_operation_owner(app_id, &operation)
            {
                return rejected("cleanup_retained", &bounded_error(error));
            }
            return observe_response(
                &operation,
                operation_id,
                &self.persistent_forward_instance,
                generic,
            );
        }
        let Some(forward_id) = operation.forward_id.clone() else {
            return rejected(
                "operation_state",
                "persistent forward operation has no listener identity",
            );
        };
        let previous_phase = operation.phase;
        if operation.phase == Phase::Pending
            && self
                .persistent_listener_get(app_id, &forward_id, transport)
                .is_none()
        {
            // The app dispatch lock fences all earlier admission. Identified
            // entries cannot vanish before a saved terminal result, so this
            // never-admitted Pending operation is cancelled without socket proof.
            operation.phase = Phase::Cancelled;
        } else {
            operation.phase = Phase::Closing;
        }
        if operation.phase != previous_phase {
            put(&mut state, app_id, &operation_id, operation.clone());
            if let Err(error) = self.persist(&state) {
                restore_namespace(&mut state, app_id, &operation_id.namespace, previous);
                return rejected("storage", &bounded_error(error));
            }
        }
        if operation.phase == Phase::Cancelled {
            return observe_response(
                &operation,
                operation_id,
                &self.persistent_forward_instance,
                generic,
            );
        }
        drop(state);
        // UDP child CloseSession uses this same app dispatch lock. Persist the
        // Closing fence first, then release it before joining those workers.
        let _tcp_dispatch = if transport == TunnelTransport::Tcp {
            Some(dispatch)
        } else {
            drop(dispatch);
            None
        };
        let mut observations = None;
        let outcome = match transport {
            TunnelTransport::Tcp if capture.is_some() => self
                .tcp_v2
                .listeners
                .close_retained_with_observations(
                    app_id,
                    &forward_id,
                    &expected_account,
                    &self.persistent_forward_instance,
                )
                .await
                .map(|(close, captured)| {
                    observations = captured;
                    OperationClose::Tcp(close)
                }),
            TunnelTransport::Tcp => self
                .tcp_v2
                .listeners
                .close_retained(app_id, &forward_id)
                .await
                .map(OperationClose::Tcp),
            TunnelTransport::Udp => self
                .persistent_udp
                .close_retained(app_id, &forward_id)
                .await
                .map(OperationClose::Udp),
        };
        let outcome = match outcome {
            Ok(value) => value,
            Err(error) => return rejected("cleanup_retained", &bounded_error(error)),
        };
        let mut state = self.state.lock().await;
        if !account_matches(&state, &expected_account) {
            return rejected("account_changed", "Provider account changed");
        }
        let previous = previous_namespace(&state, app_id, &operation_id.namespace);
        let current = match lookup(&state, app_id, &operation_id) {
            Ok(Some(value))
                if value.provider_instance == self.persistent_forward_instance
                    && value.transport == transport
                    && value.forward_id.as_deref() == Some(forward_id.as_str()) =>
            {
                value.clone()
            }
            _ => return rejected("operation_state", "persistent TCP cleanup identity changed"),
        };
        operation = current;
        if let Some(actual) = self.persistent_listener_get(app_id, &forward_id, transport) {
            if !forward_matches(&operation, &actual) {
                return rejected(
                    "operation_state",
                    "persistent TCP listener identity changed",
                );
            }
            operation.forward = Some(actual);
        }
        match &outcome {
            OperationClose::Tcp(close) => {
                operation.close = Some(close.clone());
                operation.error = close.last_error.clone().map(bounded_error);
            }
            OperationClose::Udp(close) => {
                operation.udp_close = Some(close.clone());
                operation.error = close.last_error.clone().map(bounded_error);
            }
        }
        operation.phase = if outcome.terminal() {
            Phase::Closed
        } else {
            Phase::Closing
        };
        put(&mut state, app_id, &operation_id, operation.clone());
        if let Err(error) = self.persist(&state) {
            restore_namespace(&mut state, app_id, &operation_id.namespace, previous);
            return rejected("storage", &bounded_error(error));
        }
        if let Err(error) = self.acknowledge_transport_close(
            app_id,
            &forward_id,
            &outcome,
            operation.phase == Phase::Closed,
        ) {
            return rejected("cleanup_retained", &bounded_error(error));
        }
        // Neither a failed persist/acknowledgment nor a replayed terminal row
        // reaches this transfer. The original Entry may now be released.
        if let Some(capture) = capture {
            *capture = observations;
        }
        observe_response(
            &operation,
            operation_id,
            &self.persistent_forward_instance,
            generic,
        )
    }

    /// Called by the original runtime owner after actual listener/child joins,
    /// before Registry drops its retained runners. No app dispatch lock is taken:
    /// an in-flight Close may be waiting for this same physical cleanup.
    pub(super) async fn settle_persistent_forward_operations(
        &self,
        outcomes: &[PersistentForwardCloseOutcome],
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let previous = state.persistent_forward_operations.clone();
        let by_id: HashMap<_, _> = outcomes
            .iter()
            .map(|outcome| (outcome.forward_id.as_str(), outcome))
            .collect();
        if by_id.len() != outcomes.len() {
            return Err("duplicate listener cleanup identity".into());
        }
        for namespaces in state.persistent_forward_operations.values() {
            for namespace in namespaces.values() {
                for operation in namespace.operations.values() {
                    if operation.provider_instance != self.persistent_forward_instance
                        || operation.transport != TunnelTransport::Tcp
                    {
                        continue;
                    }
                    let Some(outcome) =
                        operation.forward_id.as_deref().and_then(|id| by_id.get(id))
                    else {
                        continue;
                    };
                    if operation.terminal() && operation.close.as_ref() != Some(*outcome) {
                        return Err(
                            "terminal persistent TCP operation has different listener cleanup"
                                .into(),
                        );
                    }
                }
            }
        }
        let mut changed = false;
        let mut acknowledgments = Vec::new();
        for (app, namespaces) in &mut state.persistent_forward_operations {
            for namespace in namespaces.values_mut() {
                for operation in namespace.operations.values_mut() {
                    if operation.provider_instance != self.persistent_forward_instance
                        || operation.transport != TunnelTransport::Tcp
                    {
                        continue;
                    }
                    let Some(outcome) =
                        operation.forward_id.as_deref().and_then(|id| by_id.get(id))
                    else {
                        continue;
                    };
                    if outcome.local_closed {
                        let already_durable_closed = operation.phase == Phase::Closed
                            && confirmed_close(outcome)
                            && operation.close.as_ref() == Some(*outcome);
                        acknowledgments.push((
                            app.clone(),
                            (*outcome).clone(),
                            already_durable_closed,
                        ));
                    }
                    if operation.terminal() {
                        continue;
                    }
                    if let Some(actual) = operation
                        .forward_id
                        .as_ref()
                        .and_then(|id| self.tcp_v2.listeners.get(app, id))
                    {
                        operation.forward = Some(actual);
                    }
                    operation.phase = if confirmed_close(outcome) {
                        Phase::Closed
                    } else {
                        Phase::Closing
                    };
                    operation.close = Some((*outcome).clone());
                    operation.error = outcome.last_error.clone().map(bounded_error);
                    changed = true;
                }
            }
        }
        if changed && let Err(error) = self.persist(&state) {
            state.persistent_forward_operations = previous;
            return Err(bounded_error(error));
        }
        // The durable result must precede this in-memory permission to release
        // the original listener's callback ownership during runtime teardown.
        for (app, outcome, already_durable_closed) in acknowledgments {
            // IPC Close can save this exact physical outcome and release the
            // owner after runtime collected it, before this batch acquired state.
            // Only that pre-existing durable Closed receipt permits skipping an
            // absent owner; newly inferred or merely local cleanup never does.
            if already_durable_closed
                && self
                    .tcp_v2
                    .listeners
                    .get(&app, &outcome.forward_id)
                    .is_none()
            {
                continue;
            }
            self.tcp_v2
                .listeners
                .acknowledge_durable_close(&app, &outcome.forward_id, &outcome)?;
        }
        Ok(())
    }

    /// Called only after the UDP registry has joined its actual local owners.
    /// Known failed local CloseSession requests remain durable nonterminal debt.
    pub(super) async fn settle_persistent_udp_forward_operations(
        &self,
        outcomes: &[UdpForwardCloseOutcome],
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let by_id: HashMap<_, _> = outcomes
            .iter()
            .map(|value| (value.forward_id.as_str(), value))
            .collect();
        if by_id.len() != outcomes.len() {
            return Err("duplicate UDP cleanup identity".into());
        }
        // Validate every outcome/retained identity before changing durable state.
        for namespaces in state.persistent_forward_operations.values() {
            for namespace in namespaces.values() {
                for operation in namespace.operations.values() {
                    if operation.transport != TunnelTransport::Udp
                        || operation.provider_instance != self.persistent_forward_instance
                    {
                        continue;
                    }
                    let Some(outcome) =
                        operation.forward_id.as_deref().and_then(|id| by_id.get(id))
                    else {
                        continue;
                    };
                    if operation.terminal() && operation.udp_close.as_ref() != Some(*outcome) {
                        return Err("terminal UDP operation has different cleanup".into());
                    }
                    if outcome.pending_associations.len() > MAX_DURABLE_SESSIONS {
                        return Err("UDP cleanup exceeds bound".into());
                    }
                }
            }
        }
        let previous = state.persistent_forward_operations.clone();
        let mut changed = false;
        let mut acknowledgments = Vec::new();
        for (app, namespaces) in &mut state.persistent_forward_operations {
            for namespace in namespaces.values_mut() {
                for operation in namespace.operations.values_mut() {
                    if operation.transport != TunnelTransport::Udp
                        || operation.provider_instance != self.persistent_forward_instance
                    {
                        continue;
                    }
                    let Some(outcome) =
                        operation.forward_id.as_deref().and_then(|id| by_id.get(id))
                    else {
                        continue;
                    };
                    let already_terminal = operation.phase == Phase::Closed
                        && operation.udp_close.as_ref() == Some(*outcome)
                        && outcome.is_locally_closed();
                    if outcome.local_listener_joined
                        && outcome.local_workers_joined
                        && outcome.untracked_cleanup_associations == 0
                    {
                        acknowledgments.push((app.clone(), (*outcome).clone(), already_terminal));
                    }
                    if operation.terminal() {
                        continue;
                    }
                    if let Some(actual) = self.persistent_udp.get(app, &outcome.forward_id) {
                        operation.forward = Some(actual);
                    }
                    operation.phase = if outcome.is_locally_closed() {
                        Phase::Closed
                    } else {
                        Phase::Closing
                    };
                    operation.udp_close = Some((*outcome).clone());
                    operation.error = outcome.last_error.clone().map(bounded_error);
                    changed = true;
                }
            }
        }
        if changed && let Err(error) = self.persist(&state) {
            state.persistent_forward_operations = previous;
            return Err(bounded_error(error));
        }
        for (app, outcome, already_terminal) in acknowledgments {
            if already_terminal && self.persistent_udp.get(&app, &outcome.forward_id).is_none() {
                continue;
            }
            self.persistent_udp
                .acknowledge_durable_close(&app, &outcome.forward_id, &outcome)?;
        }
        Ok(())
    }

    /// Policy replacement closes only namespaces bound to that exact retained
    /// Android package principal; legacy unbound desktop operations are untouched.
    pub(in crate::service) async fn settle_package_udp_forwards(
        &self,
        principal: &local_integration::LocalPackagePrincipal,
        expected_account: &str,
    ) -> Result<(), Box<Response>> {
        let app = &principal.package_name;
        let selected = {
            let state = self.state.lock().await;
            if !account_matches(&state, expected_account) {
                return Err(Box::new(rejected(
                    "account_changed",
                    "original UDP policy owner account changed",
                )));
            }
            let mut selected = Vec::new();
            for (namespace, values) in state
                .persistent_forward_operations
                .get(app)
                .into_iter()
                .flat_map(|values| values.iter())
            {
                if !local_integration::owned_udp_operation_namespace(&state, principal, namespace) {
                    continue;
                }
                for (sequence, operation) in &values.operations {
                    if operation.transport != TunnelTransport::Udp {
                        continue;
                    }
                    if operation.account_public_key != expected_account {
                        return Err(Box::new(rejected(
                            "account_changed",
                            "original UDP policy owner account changed",
                        )));
                    }
                    selected.push((
                        SessionOperationId {
                            namespace: namespace.clone(),
                            sequence: *sequence,
                        },
                        operation.account_public_key.clone(),
                        operation.provider_instance.clone(),
                        operation.forward_id.clone(),
                    ));
                }
            }
            selected
        };
        for (_, _, _, forward) in &selected {
            if let Some(forward) = forward {
                self.persistent_udp.stop_forward(app, forward);
            }
        }
        for (operation_id, account, provider, _) in selected {
            let response = self
                .close_generic_forward_operation(
                    app,
                    operation_id.clone(),
                    account,
                    TunnelTransport::Udp,
                )
                .await;
            let Response::ForwardOperation(Some(record)) = response else {
                return Err(Box::new(rejected(
                    "cleanup_retained",
                    "original UDP package cleanup is unresolved",
                )));
            };
            let settled = record.transport == TunnelTransport::Udp
                && record.operation.operation_id == operation_id
                && record.operation.provider_instance == provider
                && record.operation.close.is_none()
                && match record.operation.phase {
                    Phase::Closed => record
                        .udp_close
                        .as_ref()
                        .is_some_and(UdpForwardCloseOutcome::is_locally_closed),
                    Phase::Failed | Phase::Cancelled => {
                        record.operation.forward.is_none() && record.udp_close.is_none()
                    }
                    _ => false,
                };
            if !settled {
                return Err(Box::new(rejected(
                    "cleanup_retained",
                    "original UDP package cleanup is unresolved",
                )));
            }
        }
        Ok(())
    }

    pub(super) async fn retire_persistent_forward_operations(
        &self,
        app: &str,
        namespace: String,
        through: u64,
        account: String,
    ) -> Response {
        self.retire_transport_forward_operations(app, namespace, through, account, true)
            .await
    }
    pub(super) async fn retire_generic_forward_operations(
        &self,
        app: &str,
        namespace: String,
        through: u64,
        account: String,
    ) -> Response {
        self.retire_transport_forward_operations(app, namespace, through, account, false)
            .await
    }
    async fn retire_transport_forward_operations(
        &self,
        app_id: &str,
        namespace: String,
        through: u64,
        expected_account: String,
        tcp_only: bool,
    ) -> Response {
        if !validate_app_id(app_id)
            || !SessionOperationId::valid_namespace(&namespace)
            || through == 0
        {
            return rejected("operation_id", "invalid persistent TCP retirement prefix");
        }
        let _dispatch = self
            .session_operation_dispatch_lock(app_id)
            .lock_owned()
            .await;
        let mut state = self.state.lock().await;
        if !account_matches(&state, &expected_account) {
            return rejected("account_changed", "Provider account changed");
        }
        let previous = previous_namespace(&state, app_id, &namespace);
        if let Some(value) = &previous {
            if value.account_public_key != expected_account {
                return rejected(
                    "operation_account",
                    "persistent TCP namespace belongs to another account",
                );
            }
            if through <= value.retired_through {
                return Response::Applied;
            }
            // Validate the whole prefix before releasing ANY registry owner.
            // In particular a legacy TCP call cannot partially retire a mixed prefix.
            for operation in value
                .operations
                .range(..=through)
                .map(|(_, operation)| operation)
            {
                if tcp_only && operation.transport != TunnelTransport::Tcp {
                    return rejected(
                        "operation_mismatch",
                        "legacy TCP retirement cannot retire UDP operations",
                    );
                }
                if !operation.terminal() {
                    return rejected(
                        "operation_active",
                        "cannot retire unresolved forward cleanup",
                    );
                }
                if operation.provider_instance == self.persistent_forward_instance
                    && operation.phase != Phase::Closed
                    && operation.forward_id.as_ref().is_some_and(|id| {
                        self.persistent_listener_get(app_id, id, operation.transport)
                            .is_some()
                    })
                {
                    return rejected("cleanup_retained", "unexpected listener remains owned");
                }
            }
            for operation in value
                .operations
                .range(..=through)
                .map(|(_, operation)| operation)
            {
                if operation.provider_instance == self.persistent_forward_instance
                    && operation.phase == Phase::Closed
                    && let Err(error) = self.release_transport_operation_owner(app_id, operation)
                {
                    return rejected("cleanup_retained", &bounded_error(error));
                }
            }
        } else if !state.apps.iter().any(|app| app.id == app_id) {
            return rejected("application", "application is not registered");
        }
        if !can_add_namespace(&state, app_id, &namespace) {
            return rejected("operation_limit", "persistent TCP namespace limit reached");
        }
        let value = state
            .persistent_forward_operations
            .entry(app_id.into())
            .or_default()
            .entry(namespace.clone())
            .or_insert_with(|| OperationNamespace {
                account_public_key: expected_account,
                ..OperationNamespace::default()
            });
        value.operations.retain(|sequence, _| *sequence > through);
        value.retired_through = through;
        if let Err(error) = self.persist(&state) {
            restore_namespace(&mut state, app_id, &namespace, previous);
            return rejected("storage", &bounded_error(error));
        }
        Response::Applied
    }
}

#[cfg(test)]
#[path = "persistent_operations_tests.rs"]
mod tests;
