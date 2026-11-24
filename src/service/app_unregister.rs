//! Durable local-Provider unregister receipts; Applied is not physical cleanup acknowledgement.
use super::*;
use centeral_sdk::app_unregister::{
    AppRegistrationBinding, AppUnregisterClosureBasis, AppUnregisterOperationRecord,
    AppUnregisterOutcome, AppUnregisterRejection,
};
use centeral_sdk::protocol::SessionOperationId;

const MAX_NAMESPACES_PER_APP: usize = 64;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AppUnregisterNamespace {
    pub(super) account_public_key: String,
    pub(super) retired_through: u64,
    pub(super) operations: BTreeMap<u64, AppUnregisterOperationRecord>,
}

pub(super) enum Decision {
    Replay(AppUnregisterOperationRecord),
    Proceed(AppUnregisterOperationRecord),
}

pub(super) struct InsertionRollback {
    app: String,
    namespace: String,
    sequence: u64,
    had_app: bool,
    had_namespace: bool,
}

fn error(code: &str, message: &str) -> Box<Response> {
    Box::new(Response::Error {
        code: code.into(),
        message: message.into(),
    })
}
fn valid_instance(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn valid_closure_basis(
    expected: &AppRegistrationBinding,
    basis: &AppUnregisterClosureBasis,
) -> bool {
    match basis {
        AppUnregisterClosureBasis::JoinedOriginalProvider {
            provider_instance,
            retirement_id,
        } => {
            valid_instance(provider_instance)
                && provider_instance == &expected.provider_instance
                && *retirement_id > 0
        }
    }
}
fn validate_scope(state: &ServiceState, app: &str, account: &str) -> Result<(), Box<Response>> {
    if !validate_app_id(app) || !AppRegistrationBinding::valid_account(account) {
        return Err(error(
            "operation_binding",
            "Invalid application or account binding",
        ));
    }
    if state.local_public_key != account {
        return Err(error(
            "account_mismatch",
            "The current account differs from the saved unregister operation",
        ));
    }
    Ok(())
}
fn validate_operation(operation: &SessionOperationId) -> Result<(), Box<Response>> {
    if operation.is_valid() {
        Ok(())
    } else {
        Err(error(
            "operation_id",
            "Invalid unregister operation identifier",
        ))
    }
}
fn namespace<'a>(
    state: &'a ServiceState,
    app: &str,
    operation: &SessionOperationId,
    account: &str,
) -> Result<Option<&'a AppUnregisterNamespace>, Box<Response>> {
    let namespace = state
        .unregister_operations
        .get(app)
        .and_then(|all| all.get(&operation.namespace));
    if let Some(namespace) = namespace {
        if namespace.account_public_key != account {
            return Err(error(
                "account_mismatch",
                "The operation namespace belongs to a different account",
            ));
        }
        if operation.sequence <= namespace.retired_through {
            return Err(error(
                "operation_retired",
                "This unregister operation has been retired",
            ));
        }
    }
    Ok(namespace)
}
fn capacity(
    state: &ServiceState,
    app: &str,
    namespace: &str,
    add_record: bool,
) -> Result<(), Box<Response>> {
    let all = state.unregister_operations.get(app);
    let has_namespace = all.is_some_and(|all| all.contains_key(namespace));
    let namespaces: usize = state
        .unregister_operations
        .values()
        .map(BTreeMap::len)
        .sum();
    let records: usize = state
        .unregister_operations
        .values()
        .flat_map(|all| all.values())
        .map(|namespace| namespace.operations.len())
        .sum();
    let app_records: usize = all
        .into_iter()
        .flat_map(|all| all.values())
        .map(|namespace| namespace.operations.len())
        .sum();
    if (!has_namespace
        && (namespaces >= MAX_DURABLE_SESSIONS
            || all.map_or(0, BTreeMap::len) >= MAX_NAMESPACES_PER_APP))
        || (add_record && (records >= MAX_DURABLE_SESSIONS || app_records >= MAX_DURABLE_SESSIONS))
    {
        return Err(error(
            "operation_limit",
            "Unregister operation history is full; acknowledge and retire completed operations",
        ));
    }
    Ok(())
}

pub(super) fn insert(
    state: &mut ServiceState,
    app: &str,
    record: AppUnregisterOperationRecord,
) -> InsertionRollback {
    let had_app = state.unregister_operations.contains_key(app);
    let all = state.unregister_operations.entry(app.into()).or_default();
    let had_namespace = all.contains_key(&record.operation_id.namespace);
    let rollback = InsertionRollback {
        app: app.into(),
        namespace: record.operation_id.namespace.clone(),
        sequence: record.operation_id.sequence,
        had_app,
        had_namespace,
    };
    let namespace = all
        .entry(record.operation_id.namespace.clone())
        .or_insert_with(|| AppUnregisterNamespace {
            account_public_key: record.expected.account_public_key.clone(),
            retired_through: 0,
            operations: BTreeMap::new(),
        });
    // The caller retains the State lock from validated absence through this insertion.
    debug_assert!(
        !namespace
            .operations
            .contains_key(&record.operation_id.sequence)
    );
    namespace
        .operations
        .insert(record.operation_id.sequence, record);
    rollback
}
impl InsertionRollback {
    pub(super) fn restore(self, state: &mut ServiceState) {
        if let Some(all) = state.unregister_operations.get_mut(&self.app) {
            if self.had_namespace {
                if let Some(namespace) = all.get_mut(&self.namespace) {
                    namespace.operations.remove(&self.sequence);
                }
            } else {
                all.remove(&self.namespace);
            }
        }
        if !self.had_app {
            state.unregister_operations.remove(&self.app);
        }
    }
}

impl CenteralService {
    pub(super) fn app_registration_binding(
        &self,
        state: &ServiceState,
        app: &str,
    ) -> Result<Option<AppRegistrationBinding>, Box<Response>> {
        let Some(record) = state.apps.iter().find(|record| record.id == app) else {
            return Ok(None);
        };
        let revision = state
            .account_entity_revisions
            .apps
            .get(app)
            .filter(|revision| !revision.is_empty())
            .ok_or_else(|| {
                error(
                    "operation_binding",
                    "The saved registration has no durable revision",
                )
            })?;
        let binding = AppRegistrationBinding {
            account_public_key: state.local_public_key.clone(),
            provider_instance: self.persistent_forward_instance.clone(),
            app: record.clone(),
            registration_revision: revision.clone(),
        };
        binding.validate_for(app).map_err(|_| {
            error(
                "operation_binding",
                "The saved registration binding is invalid",
            )
        })?;
        Ok(Some(binding))
    }

    fn persist_unregister_receipt(
        &self,
        state: &mut ServiceState,
        app: &str,
        record: AppUnregisterOperationRecord,
    ) -> Result<AppUnregisterOperationRecord, Box<Response>> {
        let rollback = insert(state, app, record.clone());
        if let Err(failure) = self.persist(state) {
            rollback.restore(state);
            return Err(error("storage", &failure.to_string()));
        }
        Ok(record)
    }

    pub(super) fn preflight_unregister(
        &self,
        state: &mut ServiceState,
        app: &str,
        operation: &SessionOperationId,
        expected: &AppRegistrationBinding,
    ) -> Result<Decision, Box<Response>> {
        validate_operation(operation)?;
        expected.validate_for(app).map_err(|_| {
            error(
                "operation_binding",
                "Invalid unregister registration binding",
            )
        })?;
        validate_scope(state, app, &expected.account_public_key)?;
        if let Some(record) = namespace(state, app, operation, &expected.account_public_key)?
            .and_then(|namespace| namespace.operations.get(&operation.sequence))
        {
            if record.expected != *expected {
                return Err(error(
                    "operation_mismatch",
                    "This operation identifier has a different saved intent",
                ));
            }
            return Ok(Decision::Replay(record.clone()));
        }
        capacity(state, app, &operation.namespace, true)?;
        let rejection = if expected.provider_instance != self.persistent_forward_instance {
            Some(AppUnregisterRejection::ProviderChanged)
        } else {
            match self.app_registration_binding(state, app)? {
                None => Some(AppUnregisterRejection::RegistrationMissing),
                Some(actual) if actual != *expected => {
                    Some(AppUnregisterRejection::RegistrationChanged)
                }
                Some(_) => {
                    let removed: Vec<_> = state
                        .resources
                        .iter()
                        .filter(|resource| resource.key.app_id == app)
                        .map(|resource| resource.key.clone())
                        .collect();
                    (!pending_resource_deletions_within_limit(
                        &state.pending_resource_deletions,
                        &removed,
                    ))
                    .then_some(AppUnregisterRejection::ResourceDeletionLimit)
                }
            }
        };
        let record = AppUnregisterOperationRecord {
            operation_id: operation.clone(),
            expected: expected.clone(),
            decision_provider_instance: self.persistent_forward_instance.clone(),
            closure_basis: None,
            outcome: rejection.map_or(AppUnregisterOutcome::Applied, |reason| {
                AppUnregisterOutcome::Rejected { reason }
            }),
        };
        if matches!(record.outcome, AppUnregisterOutcome::Applied) {
            Ok(Decision::Proceed(record))
        } else {
            self.persist_unregister_receipt(state, app, record)
                .map(Decision::Replay)
        }
    }

    pub(super) fn get_unregister_operation(
        &self,
        state: &ServiceState,
        app: &str,
        operation: &SessionOperationId,
        account: &str,
    ) -> Result<Option<AppUnregisterOperationRecord>, Box<Response>> {
        validate_operation(operation)?;
        validate_scope(state, app, account)?;
        Ok(namespace(state, app, operation, account)?
            .and_then(|namespace| namespace.operations.get(&operation.sequence))
            .cloned())
    }

    pub(super) fn cancel_unregister_operation(
        &self,
        state: &mut ServiceState,
        app: &str,
        operation: &SessionOperationId,
        expected: &AppRegistrationBinding,
    ) -> Result<AppUnregisterOperationRecord, Box<Response>> {
        validate_operation(operation)?;
        expected.validate_for(app).map_err(|_| {
            error(
                "operation_binding",
                "Invalid unregister registration binding",
            )
        })?;
        validate_scope(state, app, &expected.account_public_key)?;
        if let Some(record) = namespace(state, app, operation, &expected.account_public_key)?
            .and_then(|namespace| namespace.operations.get(&operation.sequence))
        {
            if record.expected != *expected {
                return Err(error(
                    "operation_mismatch",
                    "This operation identifier has a different saved intent",
                ));
            }
            return Ok(record.clone());
        }
        capacity(state, app, &operation.namespace, true)?;
        self.persist_unregister_receipt(
            state,
            app,
            AppUnregisterOperationRecord {
                operation_id: operation.clone(),
                expected: expected.clone(),
                decision_provider_instance: self.persistent_forward_instance.clone(),
                closure_basis: None,
                outcome: AppUnregisterOutcome::Cancelled,
            },
        )
    }

    /// Internal only: the caller must already have verified an opaque same-store
    /// shutdown token. The serializable basis itself never authorizes this method.
    pub(super) fn cancel_unregister_operation_with_closure(
        &self,
        state: &mut ServiceState,
        app: &str,
        operation: &SessionOperationId,
        expected: &AppRegistrationBinding,
        basis: AppUnregisterClosureBasis,
    ) -> Result<AppUnregisterOperationRecord, Box<Response>> {
        validate_operation(operation)?;
        expected.validate_for(app).map_err(|_| {
            error(
                "operation_binding",
                "Invalid unregister registration binding",
            )
        })?;
        validate_scope(state, app, &expected.account_public_key)?;
        if !valid_closure_basis(expected, &basis) {
            return Err(error(
                "operation_binding",
                "Closure evidence does not bind the original Provider",
            ));
        }
        if let Some(record) = namespace(state, app, operation, &expected.account_public_key)?
            .and_then(|namespace| namespace.operations.get(&operation.sequence))
            .cloned()
        {
            if record.expected != *expected {
                return Err(error(
                    "operation_mismatch",
                    "This operation identifier has a different saved intent",
                ));
            }
            if let Some(saved) = &record.closure_basis {
                return if saved == &basis {
                    Ok(record)
                } else {
                    Err(error(
                        "operation_mismatch",
                        "This operation has different saved closure evidence",
                    ))
                };
            }
            // A committed removal or original-runtime decision already has its
            // own exact history. Do not rewrite its original decision provenance.
            if matches!(record.outcome, AppUnregisterOutcome::Applied)
                || record.decision_provider_instance == expected.provider_instance
            {
                return Ok(record);
            }
            let mut updated = record.clone();
            updated.closure_basis = Some(basis);
            state
                .unregister_operations
                .get_mut(app)
                .expect("validated app namespace")
                .get_mut(&operation.namespace)
                .expect("validated operation namespace")
                .operations
                .insert(operation.sequence, updated.clone());
            if let Err(failure) = self.persist(state) {
                state
                    .unregister_operations
                    .get_mut(app)
                    .expect("validated app namespace")
                    .get_mut(&operation.namespace)
                    .expect("validated operation namespace")
                    .operations
                    .insert(operation.sequence, record);
                return Err(error("storage", &failure.to_string()));
            }
            return Ok(updated);
        }
        if self.persistent_forward_instance == expected.provider_instance {
            return Err(error(
                "operation_binding",
                "Closure evidence requires a successor Provider",
            ));
        }
        capacity(state, app, &operation.namespace, true)?;
        self.persist_unregister_receipt(
            state,
            app,
            AppUnregisterOperationRecord {
                operation_id: operation.clone(),
                expected: expected.clone(),
                decision_provider_instance: self.persistent_forward_instance.clone(),
                outcome: AppUnregisterOutcome::Cancelled,
                closure_basis: Some(basis),
            },
        )
    }

    pub(super) fn retire_unregister_operations(
        &self,
        state: &mut ServiceState,
        app: &str,
        namespace_id: &str,
        through: u64,
        account: &str,
    ) -> Result<(), Box<Response>> {
        if !valid_instance(namespace_id) || through == 0 {
            return Err(error(
                "operation_id",
                "Invalid unregister operation namespace or retirement prefix",
            ));
        }
        validate_scope(state, app, account)?;
        if let Some(namespace) = state
            .unregister_operations
            .get(app)
            .and_then(|all| all.get(namespace_id))
        {
            if namespace.account_public_key != account {
                return Err(error(
                    "account_mismatch",
                    "The operation namespace belongs to a different account",
                ));
            }
            if through <= namespace.retired_through {
                return Ok(());
            }
        }
        capacity(state, app, namespace_id, false)?;
        let had_app = state.unregister_operations.contains_key(app);
        let all = state.unregister_operations.entry(app.into()).or_default();
        let had_namespace = all.contains_key(namespace_id);
        let namespace = all
            .entry(namespace_id.into())
            .or_insert_with(|| AppUnregisterNamespace {
                account_public_key: account.into(),
                retired_through: 0,
                operations: BTreeMap::new(),
            });
        let previous_floor = namespace.retired_through;
        let keys: Vec<u64> = namespace
            .operations
            .range(..=through)
            .map(|(sequence, _)| *sequence)
            .collect();
        let removed: Vec<_> = keys
            .into_iter()
            .filter_map(|sequence| {
                namespace
                    .operations
                    .remove(&sequence)
                    .map(|record| (sequence, record))
            })
            .collect();
        namespace.retired_through = through;
        if let Err(failure) = self.persist(state) {
            let all = state
                .unregister_operations
                .get_mut(app)
                .expect("inserted app namespace");
            if had_namespace {
                let namespace = all.get_mut(namespace_id).expect("inserted namespace");
                namespace.retired_through = previous_floor;
                namespace.operations.extend(removed);
            } else {
                all.remove(namespace_id);
            }
            if !had_app {
                state.unregister_operations.remove(app);
            }
            return Err(error("storage", &failure.to_string()));
        }
        Ok(())
    }
}

pub(super) fn valid_state(state: &ServiceState) -> bool {
    let mut namespaces = 0usize;
    let mut records = 0usize;
    for (app, all) in &state.unregister_operations {
        if !validate_app_id(app) || all.is_empty() || all.len() > MAX_NAMESPACES_PER_APP {
            return false;
        }
        let mut app_records = 0usize;
        for (id, namespace) in all {
            namespaces += 1;
            if !valid_instance(id)
                || !AppRegistrationBinding::valid_account(&namespace.account_public_key)
            {
                return false;
            }
            for (sequence, record) in &namespace.operations {
                records += 1;
                app_records += 1;
                if *sequence <= namespace.retired_through
                    || !record.operation_id.is_valid()
                    || record.operation_id.sequence != *sequence
                    || record.operation_id.namespace != *id
                    || record.expected.account_public_key != namespace.account_public_key
                    || record.expected.validate_for(app).is_err()
                    || !valid_instance(&record.decision_provider_instance)
                    || record.closure_basis.as_ref().is_some_and(|basis| {
                        !valid_closure_basis(&record.expected, basis)
                            || record.decision_provider_instance
                                == record.expected.provider_instance
                            || matches!(record.outcome, AppUnregisterOutcome::Applied)
                    })
                {
                    return false;
                }
            }
        }
        if app_records > MAX_DURABLE_SESSIONS {
            return false;
        }
    }
    namespaces <= MAX_DURABLE_SESSIONS && records <= MAX_DURABLE_SESSIONS
}

pub(super) struct ForwardSnapshot {
    tasks: BTreeMap<String, (String, tokio::task::Id)>,
}
impl CenteralService {
    pub(super) async fn capture_unregister_forwards(&self, app: &str) -> ForwardSnapshot {
        let tasks = self
            .local_forwards
            .lock()
            .await
            .iter()
            .filter(|(_, task)| task.app_id == app)
            .map(|(id, task)| (id.clone(), (task.session_id.clone(), task.abort.id())))
            .collect();
        ForwardSnapshot { tasks }
    }
    pub(super) async fn cleanup_unregister_forwards(
        &self,
        app: &str,
        snapshot: ForwardSnapshot,
        removed_sessions: &[(String, String)],
    ) {
        #[cfg(test)]
        let hook = {
            self.unregister_cleanup_hook
                .lock()
                .expect("unregister cleanup hook")
                .clone()
        };
        #[cfg(test)]
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.release.notified().await;
        }
        let sessions: BTreeSet<_> = removed_sessions
            .iter()
            .filter(|(_, owner)| owner == app)
            .map(|(session, _)| session.as_str())
            .collect();
        let mut tasks = self.local_forwards.lock().await;
        tasks.retain(|id, task| {
            let captured = snapshot.tasks.get(id).is_some_and(|(session, task_id)| {
                *session == task.session_id && *task_id == task.abort.id()
            });
            if task.app_id == app && (captured || sessions.contains(task.session_id.as_str())) {
                task.abort.abort();
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct CleanupHook {
    pub(super) reached: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}
