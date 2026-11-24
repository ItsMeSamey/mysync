//! Durable external request inbox. Approval and data execution are internal.
use super::*;
use centeral_sdk::managed_sync::{
    ManagedSyncIntent, ManagedSyncOperationId, ManagedSyncRequestRecord, ManagedSyncStatus,
};

// Inbox receipts are bounded independently of session receipts. Retiring closed
// requests frees record capacity, but never removes namespace watermarks.
const MAX_MANAGED_SYNC_RECORDS: usize = 1_024;
const MAX_APPLICATION_MANAGED_SYNC_RECORDS: usize = 64;
const MAX_MANAGED_SYNC_NAMESPACES: usize = 1_024;
const MAX_APPLICATION_MANAGED_SYNC_NAMESPACES: usize = 64;
const MAX_MANAGED_SYNC_INTENT_BYTES: usize = 64 * 1024;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct ManagedSyncNamespace {
    #[serde(default)]
    pub(super) local_package_principal: Option<super::local_integration::LocalPackagePrincipal>,
    pub(super) retired_through: u64,
    pub(super) records: BTreeMap<u64, ManagedSyncRequestRecord>,
}

impl ManagedSyncNamespace {
    pub(super) fn permits(
        &self,
        caller: Option<&super::local_integration::LocalPackagePrincipal>,
        cleanup: bool,
    ) -> bool {
        match (caller, self.local_package_principal.as_ref()) {
            (None, _) => true, // Internal trusted controller / ordinary OS-user SDK boundary.
            (Some(actual), Some(original)) => actual == original,
            (Some(_), None) => cleanup, // Legacy app/account-owned cleanup only; no invented signer provenance.
        }
    }
}

fn valid_intent(app_id: &str, intent: &ManagedSyncIntent) -> bool {
    intent.validate_for(app_id).is_ok()
        && intent.expected_bundle.iter().all(|resource| {
            resource.display_name.len() <= MAX_DISPLAY_NAME_BYTES
                && resource_metadata_within_limits(&resource.metadata)
        })
        && serde_json::to_vec(intent)
            .is_ok_and(|bytes| bytes.len() <= MAX_MANAGED_SYNC_INTENT_BYTES)
}

fn boxed_rejection(code: &str, message: &str) -> Box<Response> {
    Box::new(rejected(code, message))
}

pub(super) fn lookup_record<'a>(
    state: &'a ServiceState,
    app_id: &str,
    operation: &ManagedSyncOperationId,
) -> Result<&'a ManagedSyncRequestRecord, Box<Response>> {
    if !validate_app_id(app_id) || !operation.is_valid() {
        return Err(boxed_rejection(
            "managed_operation_id",
            "invalid managed sync operation identity",
        ));
    }
    let Some(namespace) = state
        .managed_sync_requests
        .get(app_id)
        .and_then(|namespaces| namespaces.get(&operation.namespace))
    else {
        return Err(boxed_rejection(
            "managed_not_found",
            "managed sync request was not found",
        ));
    };
    if operation.sequence <= namespace.retired_through {
        return Err(boxed_rejection(
            "managed_operation_retired",
            "managed sync operation has been retired and cannot be reused",
        ));
    }
    namespace
        .records
        .get(&operation.sequence)
        .ok_or_else(|| boxed_rejection("managed_not_found", "managed sync request was not found"))
}

/// Validates the actual current records and read authority under the caller's
/// existing state guard. Dispatch additionally checks direction/write authority.
pub(super) fn validate_current_bundle(
    state: &ServiceState,
    app_id: &str,
    intent: &ManagedSyncIntent,
) -> Result<(), Box<Response>> {
    if !valid_intent(app_id, intent) {
        return Err(boxed_rejection(
            "managed_intent",
            "unsupported or malformed managed folder intent",
        ));
    }
    if state.local_public_key != intent.expected_account {
        return Err(boxed_rejection(
            "managed_account",
            "the current account changed; review the request again",
        ));
    }
    if !state.apps.iter().any(|app| app.id == app_id) {
        return Err(boxed_rejection(
            "managed_application",
            "the requesting application is no longer registered",
        ));
    }
    for expected in &intent.expected_bundle {
        if state.pending_resource_deletions.contains(&expected.key)
            || !state.resources.iter().any(|resource| resource == expected)
        {
            return Err(boxed_rejection(
                "managed_bundle_changed",
                "the approved folder resource bundle changed",
            ));
        }
        let owner = state
            .resource_owners
            .get(&resource_entity_id(&expected.key));
        let mut shared = false;
        let mut readable = false;
        for group in &state.groups {
            if group.resources.contains(&expected.key) {
                shared = true;
                readable |= unique_group_member_index(group, &state.local_public_key)
                    .ok()
                    .flatten()
                    .is_some();
            }
        }
        let local = owner.map_or(!shared, |owner| owner == &state.local_public_key);
        if !local && !readable {
            return Err(boxed_rejection(
                "permission_denied",
                "the current account cannot read the requested folder bundle",
            ));
        }
    }
    Ok(())
}

pub(super) fn restore_namespace(
    state: &mut ServiceState,
    app_id: &str,
    namespace: &str,
    previous: Option<ManagedSyncNamespace>,
) {
    if let Some(previous) = previous {
        state
            .managed_sync_requests
            .entry(app_id.into())
            .or_default()
            .insert(namespace.into(), previous);
    } else if let Some(namespaces) = state.managed_sync_requests.get_mut(app_id) {
        namespaces.remove(namespace);
        if namespaces.is_empty() {
            state.managed_sync_requests.remove(app_id);
        }
    }
}

fn counts(state: &ServiceState, app_id: &str) -> (usize, usize, usize, usize) {
    let mut all_namespaces = 0usize;
    let mut all_records = 0usize;
    let mut app_namespaces = 0usize;
    let mut app_records = 0usize;
    for (owner, namespaces) in &state.managed_sync_requests {
        all_namespaces = all_namespaces.saturating_add(namespaces.len());
        let records = namespaces
            .values()
            .fold(0usize, |n, ns| n.saturating_add(ns.records.len()));
        all_records = all_records.saturating_add(records);
        if owner == app_id {
            app_namespaces = namespaces.len();
            app_records = records;
        }
    }
    (all_namespaces, all_records, app_namespaces, app_records)
}

fn namespace_capacity(state: &ServiceState, app_id: &str, namespace: &str) -> bool {
    if state
        .managed_sync_requests
        .get(app_id)
        .is_some_and(|ns| ns.contains_key(namespace))
    {
        return true;
    }
    let (all, _, app, _) = counts(state, app_id);
    all < MAX_MANAGED_SYNC_NAMESPACES && app < MAX_APPLICATION_MANAGED_SYNC_NAMESPACES
}

pub(super) fn valid_state(state: &ServiceState) -> bool {
    let (namespaces, records, _, _) = counts(state, "");
    if namespaces > MAX_MANAGED_SYNC_NAMESPACES || records > MAX_MANAGED_SYNC_RECORDS {
        return false;
    }
    let mut attachments = HashSet::new();
    for (app_id, namespaces) in &state.managed_sync_requests {
        if !validate_app_id(app_id) || namespaces.len() > MAX_APPLICATION_MANAGED_SYNC_NAMESPACES {
            return false;
        }
        if namespaces
            .values()
            .map(|ns| ns.records.len())
            .sum::<usize>()
            > MAX_APPLICATION_MANAGED_SYNC_RECORDS
        {
            return false;
        }
        for (namespace_id, namespace) in namespaces {
            if !ManagedSyncOperationId::valid_namespace(namespace_id)
                || namespace
                    .local_package_principal
                    .as_ref()
                    .is_some_and(|principal| {
                        !principal.valid() || principal.package_name != *app_id
                    })
            {
                return false;
            }
            for (sequence, record) in &namespace.records {
                if *sequence == 0
                    || *sequence <= namespace.retired_through
                    || record.app_id != *app_id
                    || record.operation_id.namespace != *namespace_id
                    || record.operation_id.sequence != *sequence
                    || record.revision == 0
                    || !valid_intent(app_id, &record.intent)
                    || record.intent.expected_account != state.local_public_key
                {
                    return false;
                }
                let has_attachment = record.attachment_id.is_some();
                if has_attachment != record.selected_mode.is_some() {
                    return false;
                }
                if let Some(id) = &record.attachment_id
                    && (!ManagedSyncOperationId::valid_namespace(id)
                        || !attachments.insert(id.as_str()))
                {
                    return false;
                }
                match record.status {
                    ManagedSyncStatus::Pending
                    | ManagedSyncStatus::Declined
                    | ManagedSyncStatus::Cancelled
                        if has_attachment =>
                    {
                        return false;
                    }
                    ManagedSyncStatus::Approved
                    | ManagedSyncStatus::Paused
                    | ManagedSyncStatus::Pausing
                    | ManagedSyncStatus::Stopping
                    | ManagedSyncStatus::Stopped
                        if !has_attachment =>
                    {
                        return false;
                    }
                    _ => {}
                }
            }
        }
    }
    true
}

impl CenteralService {
    pub(super) async fn request_managed_folder_sync(
        &self,
        app_id: &str,
        operation_id: ManagedSyncOperationId,
        intent: ManagedSyncIntent,
    ) -> Response {
        if !validate_app_id(app_id) || !operation_id.is_valid() {
            return rejected(
                "managed_operation_id",
                "invalid managed sync operation identity",
            );
        }
        if !valid_intent(app_id, &intent) {
            return rejected(
                "managed_intent",
                "unsupported or malformed managed folder intent",
            );
        }
        let mut state = self.state.lock().await;
        if state.local_public_key != intent.expected_account {
            return rejected(
                "managed_account",
                "the current account changed; review the request again",
            );
        }
        if let Some(namespace) = state
            .managed_sync_requests
            .get(app_id)
            .and_then(|ns| ns.get(&operation_id.namespace))
        {
            if !namespace.permits(self.local_package_principal.as_ref(), false) {
                return rejected(
                    "managed_package_principal",
                    "Use a fresh namespace for this verified package principal",
                );
            }
            if operation_id.sequence <= namespace.retired_through {
                return rejected(
                    "managed_operation_retired",
                    "managed sync operation has been retired and cannot be reused",
                );
            }
            if let Some(record) = namespace.records.get(&operation_id.sequence) {
                return if record.intent == intent {
                    Response::ManagedFolderSync(record.clone())
                } else {
                    rejected(
                        "managed_operation_mismatch",
                        "the operation identity already belongs to a different folder request",
                    )
                };
            }
        }
        if let Err(error) = validate_current_bundle(&state, app_id, &intent) {
            return *error;
        }
        let (_, all_records, _, app_records) = counts(&state, app_id);
        if !namespace_capacity(&state, app_id, &operation_id.namespace)
            || all_records >= MAX_MANAGED_SYNC_RECORDS
            || app_records >= MAX_APPLICATION_MANAGED_SYNC_RECORDS
        {
            return rejected(
                "managed_request_limit",
                "managed folder request history capacity reached",
            );
        }
        let record = ManagedSyncRequestRecord {
            app_id: app_id.into(),
            operation_id: operation_id.clone(),
            intent,
            revision: 1,
            status: ManagedSyncStatus::Pending,
            attachment_id: None,
            selected_mode: None,
        };
        let previous = state
            .managed_sync_requests
            .get(app_id)
            .and_then(|ns| ns.get(&operation_id.namespace))
            .cloned();
        let namespace = state
            .managed_sync_requests
            .entry(app_id.into())
            .or_default()
            .entry(operation_id.namespace.clone())
            .or_insert_with(|| ManagedSyncNamespace {
                local_package_principal: self.local_package_principal.clone(),
                ..ManagedSyncNamespace::default()
            });
        namespace
            .records
            .insert(operation_id.sequence, record.clone());
        if let Err(error) = self.persist(&state) {
            restore_namespace(&mut state, app_id, &operation_id.namespace, previous);
            return rejected("storage", &error);
        }
        Response::ManagedFolderSync(record)
    }

    pub(super) async fn get_managed_folder_sync(
        &self,
        app_id: &str,
        operation_id: ManagedSyncOperationId,
    ) -> Response {
        if !validate_app_id(app_id) || !operation_id.is_valid() {
            return rejected(
                "managed_operation_id",
                "invalid managed sync operation identity",
            );
        }
        let state = self.state.lock().await;
        let Some(namespace) = state
            .managed_sync_requests
            .get(app_id)
            .and_then(|ns| ns.get(&operation_id.namespace))
        else {
            return Response::ManagedFolderSyncOperation(None);
        };
        if !namespace.permits(
            self.local_package_principal.as_ref(),
            self.local_package_cleanup,
        ) {
            return rejected(
                "managed_package_principal",
                "Managed request belongs to a different package principal",
            );
        }
        if operation_id.sequence <= namespace.retired_through {
            return rejected(
                "managed_operation_retired",
                "managed sync operation has been retired and cannot be reused",
            );
        }
        Response::ManagedFolderSyncOperation(namespace.records.get(&operation_id.sequence).cloned())
    }

    pub(super) async fn list_managed_folder_sync(&self, app_id: &str) -> Response {
        if !validate_app_id(app_id) {
            return rejected("managed_application", "invalid application identity");
        }
        let state = self.state.lock().await;
        let records = state
            .managed_sync_requests
            .get(app_id)
            .into_iter()
            .flat_map(BTreeMap::values)
            .filter(|namespace| namespace.permits(self.local_package_principal.as_ref(), false))
            .flat_map(|namespace| namespace.records.values().cloned())
            .collect();
        Response::ManagedFolderSyncs(records)
    }

    pub(super) async fn cancel_managed_folder_sync(
        &self,
        app_id: &str,
        operation_id: ManagedSyncOperationId,
        expected_revision: u64,
    ) -> Response {
        if expected_revision == 0 {
            return rejected(
                "managed_revision",
                "managed folder revision must be nonzero",
            );
        }
        let mut state = self.state.lock().await;
        if !state
            .managed_sync_requests
            .get(app_id)
            .and_then(|n| n.get(&operation_id.namespace))
            .is_some_and(|n| {
                n.permits(
                    self.local_package_principal.as_ref(),
                    self.local_package_cleanup,
                )
            })
        {
            return rejected(
                "managed_package_principal",
                "Managed request belongs to a different package principal",
            );
        }
        let current = match lookup_record(&state, app_id, &operation_id) {
            Ok(record) => record.clone(),
            Err(error) => return *error,
        };
        if current.status.is_terminal() || current.status == ManagedSyncStatus::Stopping {
            return Response::ManagedFolderSync(current);
        }
        if current.revision != expected_revision {
            return rejected(
                "managed_revision",
                "the managed folder request changed; review it again",
            );
        }
        let Some(revision) = current.revision.checked_add(1) else {
            return rejected("managed_revision", "managed folder revision exhausted");
        };
        let mut updated = current;
        updated.revision = revision;
        updated.status = if updated.attachment_id.is_some() {
            ManagedSyncStatus::Stopping
        } else {
            ManagedSyncStatus::Cancelled
        };
        let Some(namespace) = state
            .managed_sync_requests
            .get_mut(app_id)
            .and_then(|namespaces| namespaces.get_mut(&operation_id.namespace))
        else {
            return rejected("managed_not_found", "managed sync request was not found");
        };
        let previous = Some(namespace.clone());
        namespace
            .records
            .insert(operation_id.sequence, updated.clone());
        if let Err(error) = self.persist(&state) {
            restore_namespace(&mut state, app_id, &operation_id.namespace, previous);
            return rejected("storage", &error);
        }
        // Stopping is only closed admission. It is never a claim that runtime
        // jobs, filesystem work or already-queued backend mutations have joined.
        Response::ManagedFolderSync(updated)
    }

    pub(super) async fn retire_managed_folder_sync_through(
        &self,
        app_id: &str,
        namespace: String,
        through: u64,
    ) -> Response {
        if !validate_app_id(app_id)
            || !ManagedSyncOperationId::valid_namespace(&namespace)
            || through == 0
        {
            return rejected(
                "managed_operation_id",
                "invalid managed sync retirement identity",
            );
        }
        let mut state = self.state.lock().await;
        let previous = state
            .managed_sync_requests
            .get(app_id)
            .and_then(|ns| ns.get(&namespace))
            .cloned();
        if self.local_package_principal.is_some()
            && !previous.as_ref().is_some_and(|n| {
                n.permits(
                    self.local_package_principal.as_ref(),
                    self.local_package_cleanup,
                )
            })
        {
            return rejected(
                "managed_package_principal",
                "No existing package-owned namespace to retire",
            );
        }
        if state
            .managed_sync_cycles
            .iter()
            .chain(
                state
                    .managed_sync_completed_cycles
                    .iter()
                    .filter(|completion| !completion.acknowledged)
                    .map(|completion| &completion.receipt),
            )
            .any(|receipt| {
                receipt.app_id == app_id
                    && receipt.operation_id.namespace == namespace
                    && receipt.operation_id.sequence <= through
            })
        {
            return rejected(
                "managed_request_active",
                "managed folder cycle closure must be settled and acknowledged before retirement",
            );
        }
        if let Some(previous) = &previous {
            if through <= previous.retired_through {
                return Response::Applied;
            }
            if previous
                .records
                .range(..=through)
                .any(|(_, record)| !record.status.is_terminal())
            {
                return rejected(
                    "managed_request_active",
                    "only completed managed folder receipts can be retired",
                );
            }
        } else if !namespace_capacity(&state, app_id, &namespace) {
            return rejected(
                "managed_request_limit",
                "managed folder request namespace capacity reached",
            );
        }
        let previous_completions = state.managed_sync_completed_cycles.clone();
        state.managed_sync_completed_cycles.retain(|completion| {
            let receipt = &completion.receipt;
            !(receipt.app_id == app_id
                && receipt.operation_id.namespace == namespace
                && receipt.operation_id.sequence <= through)
        });
        let current = state
            .managed_sync_requests
            .entry(app_id.into())
            .or_default()
            .entry(namespace.clone())
            .or_default();
        current.records.retain(|sequence, _| *sequence > through);
        current.retired_through = through;
        if let Err(error) = self.persist(&state) {
            restore_namespace(&mut state, app_id, &namespace, previous);
            state.managed_sync_completed_cycles = previous_completions;
            return rejected("storage", &error);
        }
        Response::Applied
    }
}

#[cfg(test)]
#[path = "managed_sync_tests.rs"]
mod tests;
