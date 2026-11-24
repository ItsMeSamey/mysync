//! Local-only managed executor reports. Uses the real retained ExecutionOwner,
//! current approval, account and bundle, not a caller-created lifetime marker.
use super::folder_run_status::{Observation, OwnerHandle, Query, ReportCache, RunHandle};
use super::managed_sync_runtime::{ExecutionOwner, ManagedSyncCursor, cursor};
use super::{ServiceState, managed_sync};
use centeral_sdk::folder_run::{
    FolderRunBundle, FolderRunCompletion, NativeFolderExecution, NativeFolderSnapshot,
};
use centeral_sdk::managed_sync::{ManagedSyncRequestRecord, ManagedSyncStatus};
use centeral_sdk::protocol::ResourceRecord;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

struct Binding {
    record: ManagedSyncRequestRecord,
    owner: Weak<ExecutionOwner>,
    handle: OwnerHandle,
}

/// Same-process, opaque sample. This is not a permission or execution lease.
/// Its weak identity cannot keep an executor alive or cross a Provider reset.
pub(super) struct ExactSample {
    epoch: Weak<()>,
    account: String,
    bundle: FolderRunBundle,
    resources: [ResourceRecord; 3],
    owner: Option<(ManagedSyncRequestRecord, Weak<ExecutionOwner>)>,
    query: Query,
    native: Vec<(Weak<NativeFolderExecution>, Option<NativeFolderSnapshot>)>,
    inventory_unproven: bool,
}
impl ExactSample {
    pub(super) fn query(&self) -> &Query {
        &self.query
    }
    pub(super) fn inventory_unproven(&self) -> bool {
        self.inventory_unproven
    }

    pub(super) fn action_counts(&self) -> Option<centeral_sdk::folder_run::FolderActionCounts> {
        let [(_, Some(snapshot))] = self.native.as_slice() else {
            return None;
        };
        if !matches!(
            self.query,
            Query::Current {
                observation: Observation::Running,
                ..
            }
        ) {
            return None;
        }
        snapshot.action_counts
    }

    fn same_identity(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.epoch, &other.epoch)
            && self.account == other.account
            && self.bundle == other.bundle
            && self.resources == other.resources
            && self.inventory_unproven == other.inventory_unproven
            && self.native.len() == other.native.len()
            && self
                .native
                .iter()
                .zip(&other.native)
                .all(|((a, av), (b, bv))| Weak::ptr_eq(a, b) && same_native_run(av, bv))
            && match (&self.owner, &other.owner) {
                (None, None) => true,
                (Some((a, owner_a)), Some((b, owner_b))) => {
                    a == b && Weak::ptr_eq(owner_a, owner_b)
                }
                _ => false,
            }
            && same_observation(&self.query, &other.query)
    }
}

// A reply describes the captured sample. A later action in the same running
// owner does not invalidate an age-only or a progress reply while it waits for
// transport capacity. A different run, terminal transition or retirement does.
fn same_native_run(a: &Option<NativeFolderSnapshot>, b: &Option<NativeFolderSnapshot>) -> bool {
    use centeral_sdk::folder_run::NativeFolderObservation::Running;
    match (a, b) {
        (Some(a), Some(b)) if a.observation == Running && b.observation == Running => {
            a.binding == b.binding
                && a.run_id == b.run_id
                && a.updated == b.updated
                && a.completion == b.completion
        }
        _ => a == b,
    }
}

fn same_observation(a: &Query, b: &Query) -> bool {
    match (a, b) {
        (Query::Unknown, Query::Unknown)
        | (Query::Unavailable, Query::Unavailable)
        | (Query::Ambiguous, Query::Ambiguous) => true,
        (
            Query::Current {
                run_id: a_run,
                update_sequence: a_seq,
                observation: a,
                ..
            },
            Query::Current {
                run_id: b_run,
                update_sequence: b_seq,
                observation: b,
                ..
            },
        ) => a_run == b_run && a_seq == b_seq && a == b,
        _ => false,
    }
}

type NativeSessionEntry = (
    Weak<NativeFolderExecution>,
    Arc<dyn Fn() -> bool + Send + Sync>,
);

pub(super) struct Reports {
    cache: ReportCache,
    bindings: BTreeMap<ManagedSyncCursor, Binding>,
    native: Vec<Weak<NativeFolderExecution>>,
    native_overflow: bool,
    native_sessions: Vec<NativeSessionEntry>,
    untracked_bundles: std::collections::BTreeSet<(String, String)>,
    // Invalidation identity only: independent of ReportCache's owner/run epoch.
    // Membership ABA and report transitions cannot revive an earlier sample.
    sample_epoch: Arc<()>,
}
impl Default for Reports {
    fn default() -> Self {
        // Match the actual managed owner bound. Exhaustion makes reporting
        // unavailable; it neither evicts live owners nor fails data operations.
        Self {
            cache: ReportCache::new(1024),
            bindings: BTreeMap::new(),
            native: Vec::new(),
            native_overflow: false,
            native_sessions: Vec::new(),
            untracked_bundles: Default::default(),
            sample_epoch: Arc::new(()),
        }
    }
}
impl Reports {
    pub(super) fn reset_account(&mut self) {
        self.close();
        let debt = std::mem::take(&mut self.untracked_bundles);
        let overflow = self.native_overflow;
        *self = Self::default();
        self.untracked_bundles = debt;
        self.native_overflow = overflow;
    }
    pub(super) fn close(&mut self) {
        self.cache.close();
        self.bindings.clear();
        let owners: Vec<_> = self
            .native
            .drain(..)
            .filter_map(|owner| owner.upgrade())
            .collect();
        for owner in owners {
            self.retire_native(&owner);
        }
        self.native_sessions.clear();
        self.invalidate_samples();
    }
    fn retire_native(&mut self, owner: &NativeFolderExecution) {
        if owner.retire() {
            let binding = owner.binding();
            self.note_untracked(
                binding.bundle.app_id(),
                &format!("sync/{}/files", binding.bundle.set_id()),
            );
        }
    }
    fn invalidate_samples(&mut self) {
        self.sample_epoch = Arc::new(());
    }
    fn remove_binding(&mut self, key: &ManagedSyncCursor) {
        if let Some(previous) = self.bindings.remove(key) {
            let _ = self.cache.retire(&previous.handle);
            self.invalidate_samples();
        }
    }
    /// Runs only after successful state persistence under its original guard.
    /// An unchanged data write retains history. A committed permission/identity
    /// mismatch retires it before restoration can hide the intervening change.
    pub(super) fn revalidate(&mut self, state: &ServiceState) {
        let invalid: Vec<_> = self
            .bindings
            .iter()
            .filter_map(|(key, binding)| (!current(state, &binding.record)).then_some(key.clone()))
            .collect();
        for key in invalid {
            self.remove_binding(&key);
        }
        let invalid_native: Vec<_> = self
            .native
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|owner| !native_current(state, owner))
            .collect();
        for owner in invalid_native {
            self.retire_native(&owner);
        }
        self.prune_native();
    }

    fn prune_native(&mut self) {
        let before = self.native.len();
        let expired: Vec<_> = self
            .native_sessions
            .iter()
            .filter(|(_, current)| !current())
            .filter_map(|(owner, _)| owner.upgrade())
            .collect();
        for owner in expired {
            self.retire_native(&owner);
        }
        self.native_sessions
            .retain(|(owner, _)| owner.upgrade().is_some_and(|owner| !owner.is_retired()));
        self.native
            .retain(|owner| owner.upgrade().is_some_and(|owner| !owner.is_retired()));
        if before != self.native.len() {
            self.invalidate_samples();
        }
    }
    pub(super) fn native_capacity(&mut self) -> bool {
        self.prune_native();
        self.native.len() < 1024
    }
    pub(super) fn enroll_native(
        &mut self,
        state: &ServiceState,
        owner: &Arc<NativeFolderExecution>,
    ) -> bool {
        self.prune_native();
        if !native_current(state, owner) {
            return false;
        }
        let weak = Arc::downgrade(owner);
        if self
            .native
            .iter()
            .any(|current| Weak::ptr_eq(current, &weak))
        {
            return true;
        }
        if self.native.len() >= 1024 {
            self.native_overflow = true;
            self.invalidate_samples();
            return false;
        }
        self.native.push(weak);
        self.invalidate_samples();
        true
    }
    pub(super) fn enroll_native_session(
        &mut self,
        state: &ServiceState,
        owner: &Arc<NativeFolderExecution>,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> bool {
        if !current() || !self.enroll_native(state, owner) {
            return false;
        }
        let weak = Arc::downgrade(owner);
        if !self
            .native_sessions
            .iter()
            .any(|(existing, _)| Weak::ptr_eq(existing, &weak))
        {
            self.native_sessions.push((weak, current));
            self.invalidate_samples();
        }
        true
    }
    pub(super) fn native_report_attachment(
        &self,
        state: &ServiceState,
        binding: &centeral_sdk::folder_run::NativeFolderBinding,
    ) -> Option<Arc<NativeFolderExecution>> {
        let mut owners = self.native_sessions.iter().filter_map(|(owner, current)| {
            let owner = owner.upgrade()?;
            (current() && owner.binding() == binding && native_current(state, &owner))
                .then_some(owner)
        });
        let owner = owners.next()?;
        owners.next().is_none().then_some(owner)
    }
    pub(super) fn native_action_publisher(
        &self,
        state: &ServiceState,
        binding: &centeral_sdk::folder_run::NativeFolderBinding,
        key: &centeral_sdk::folder_run::NativeFolderActionKey,
    ) -> Option<centeral_sdk::folder_run::NativeFolderActionPublisher> {
        self.native_sessions
            .iter()
            .filter(|(_, current)| current())
            .find_map(|(owner, _)| {
                let owner = owner.upgrade()?;
                if owner.binding() != binding || !native_current(state, &owner) {
                    return None;
                }
                owner.action_publisher(key)
            })
    }
    pub(super) fn note_untracked(&mut self, app: &str, resource: &str) {
        let Some(rest) = resource.strip_prefix("sync/") else {
            return;
        };
        let Some((set, role)) = rest.split_once('/') else {
            return;
        };
        if set.len() != 32
            || !set
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || !matches!(role, "files" | "manifest" | "entries")
        {
            return;
        }
        if self.untracked_bundles.len() >= 1024 {
            self.native_overflow = true;
        } else {
            self.untracked_bundles.insert((app.into(), set.into()));
        }
        self.invalidate_samples();
    }
    fn inventory_unproven(
        &self,
        bundle: &FolderRunBundle,
        native: &[(Weak<NativeFolderExecution>, Option<NativeFolderSnapshot>)],
    ) -> bool {
        self.native_overflow
            || self
                .untracked_bundles
                .contains(&(bundle.app_id().into(), bundle.set_id().into()))
            || native.iter().any(|(owner, _)| {
                !self
                    .native_sessions
                    .iter()
                    .any(|(session, current)| Weak::ptr_eq(owner, session) && current())
            })
    }
    fn native_inventory(
        &mut self,
        state: &ServiceState,
        bundle: &FolderRunBundle,
    ) -> Vec<(Weak<NativeFolderExecution>, Option<NativeFolderSnapshot>)> {
        self.prune_native();
        self.native
            .iter()
            .filter_map(|weak| {
                let owner = weak.upgrade()?;
                (owner.binding().bundle == *bundle && native_current(state, &owner))
                    .then(|| (weak.clone(), owner.snapshot()))
            })
            .collect()
    }
    pub(super) fn retire(&mut self, record: &ManagedSyncRequestRecord) {
        self.remove_binding(&cursor(record));
    }
    pub(super) fn enroll(
        &mut self,
        record: &ManagedSyncRequestRecord,
        owner: &Arc<ExecutionOwner>,
    ) {
        let key = cursor(record);
        if self.bindings.get(&key).is_some_and(|binding| {
            binding.record == *record && Weak::ptr_eq(&binding.owner, &Arc::downgrade(owner))
        }) {
            return;
        }
        self.retire(record);
        let Some(bundle) = bundle(record) else {
            return;
        };
        let Some(mode) = record.selected_mode else {
            return;
        };
        if let Ok(handle) = self.cache.register(owner, bundle, mode) {
            self.bindings.insert(
                key,
                Binding {
                    record: record.clone(),
                    owner: Arc::downgrade(owner),
                    handle,
                },
            );
            self.invalidate_samples();
        }
    }
    pub(super) fn begin(
        &mut self,
        record: &ManagedSyncRequestRecord,
        owner: &Arc<ExecutionOwner>,
    ) -> Option<RunHandle> {
        self.enroll(record, owner);
        self.invalidate_samples();
        let handle = &self.bindings.get(&cursor(record))?.handle;
        match self.cache.begin(handle) {
            Ok(run) => Some(run),
            Err(_) => {
                self.cache.forget_owner_run(handle);
                None
            }
        }
    }
    pub(super) fn finish(
        &mut self,
        handle: Option<&RunHandle>,
        completion: Option<FolderRunCompletion>,
    ) {
        let Some(handle) = handle else {
            return;
        };
        self.invalidate_samples();
        if let Some(completion) = completion
            && self
                .cache
                .publish(handle, 1, Observation::LocalCompleted(Box::new(completion)))
                .is_ok()
        {
            return;
        }
        // Missing or rejected report must not leave Running or make a previous
        // completion look fresh. Data/cleanup success is independent of this.
        self.cache.forget_run(handle);
    }
    pub(super) fn query(
        &mut self,
        state: &ServiceState,
        owners: &BTreeMap<ManagedSyncCursor, Arc<ExecutionOwner>>,
        expected: &ManagedSyncRequestRecord,
    ) -> Query {
        self.query_many(state, owners, std::slice::from_ref(expected))
            .pop()
            .unwrap_or(Query::Unknown)
    }
    pub(super) fn query_many(
        &mut self,
        state: &ServiceState,
        owners: &BTreeMap<ManagedSyncCursor, Arc<ExecutionOwner>>,
        expected: &[ManagedSyncRequestRecord],
    ) -> Vec<Query> {
        self.reconcile_inventory(state, owners);
        expected
            .iter()
            .map(|record| {
                if !current(state, record) || !owners.contains_key(&cursor(record)) {
                    return Query::Unknown;
                }
                bundle(record)
                    .map(|bundle| {
                        let native = self.native_inventory(state, &bundle);
                        if self.inventory_unproven(&bundle, &native) || !native.is_empty() {
                            Query::Unavailable
                        } else {
                            self.cache.query(&bundle)
                        }
                    })
                    .unwrap_or(Query::Unknown)
            })
            .collect()
    }

    fn reconcile_inventory(
        &mut self,
        state: &ServiceState,
        owners: &BTreeMap<ManagedSyncCursor, Arc<ExecutionOwner>>,
    ) {
        // Caller retains state and the ACTUAL owner map through this snapshot.
        // Reconcile once per bounded batch; never create an executor for a read.
        let invalid: Vec<_> = self
            .bindings
            .iter()
            .filter_map(|(key, binding)| {
                let valid = owners
                    .get(key)
                    .is_some_and(|owner| Weak::ptr_eq(&binding.owner, &Arc::downgrade(owner)))
                    && current(state, &binding.record);
                (!valid).then_some(key.clone())
            })
            .collect();
        for key in invalid {
            self.remove_binding(&key);
        }
        for (key, owner) in owners {
            let operation = centeral_sdk::managed_sync::ManagedSyncOperationId {
                namespace: key.namespace.clone(),
                sequence: key.sequence,
            };
            if let Ok(record) = managed_sync::lookup_record(state, &key.app_id, &operation)
                && current(state, record)
            {
                self.enroll(record, owner);
            }
        }
    }

    pub(super) fn sample_exact(
        &mut self,
        state: &ServiceState,
        owners: &BTreeMap<ManagedSyncCursor, Arc<ExecutionOwner>>,
        expected: &FolderRunBundle,
        resources: &[ResourceRecord; 3],
    ) -> ExactSample {
        self.reconcile_inventory(state, owners);
        let descriptors_current =
            FolderRunBundle::from_resources(expected.app_id(), expected.set_id(), resources)
                .as_ref()
                == Some(expected)
                && resources.iter().all(|expected| {
                    !state.pending_resource_deletions.contains(&expected.key)
                        && state
                            .resources
                            .iter()
                            .filter(|record| record.key == expected.key)
                            .count()
                            == 1
                        && state.resources.iter().any(|record| record == expected)
                });
        let mut selected = None;
        let mut ambiguous = false;
        if descriptors_current {
            for (key, owner) in owners {
                let operation = centeral_sdk::managed_sync::ManagedSyncOperationId {
                    namespace: key.namespace.clone(),
                    sequence: key.sequence,
                };
                let Ok(record) = managed_sync::lookup_record(state, &key.app_id, &operation) else {
                    continue;
                };
                if !current(state, record)
                    || bundle(record).as_ref() != Some(expected)
                    || record.intent.expected_bundle.len() != 3
                    || !resources
                        .iter()
                        .all(|resource| record.intent.expected_bundle.contains(resource))
                {
                    continue;
                }
                if selected.is_some() {
                    ambiguous = true;
                    break;
                }
                selected = Some((record.clone(), Arc::downgrade(owner)));
            }
        }
        let native = self.native_inventory(state, expected);
        // A legacy content access or uncertain active disconnect remains unknown
        // for this Provider generation. New enrollment never erases that debt.
        let inventory_unproven = self.inventory_unproven(expected, &native);
        let query = if inventory_unproven {
            Query::Unavailable
        } else if !native.is_empty() {
            if native.len() != 1 || selected.is_some() || ambiguous {
                Query::Ambiguous
            } else {
                native[0]
                    .1
                    .as_ref()
                    .map(native_query)
                    .unwrap_or(Query::Unknown)
            }
        } else if !ambiguous && selected.is_some() {
            match self.cache.query(expected) {
                Query::Ambiguous => Query::Unknown,
                other => other,
            }
        } else {
            selected = None;
            Query::Unknown
        };
        ExactSample {
            epoch: Arc::downgrade(&self.sample_epoch),
            account: state.local_public_key.clone(),
            bundle: expected.clone(),
            resources: resources.clone(),
            owner: selected,
            query,
            native,
            inventory_unproven,
        }
    }

    /// Caller retains the state and actual owner map while invoking commit.
    /// The returned age is fresh; wire code may deliberately retain sample age.
    pub(super) fn with_current_sample<T>(
        &mut self,
        state: &ServiceState,
        owners: &BTreeMap<ManagedSyncCursor, Arc<ExecutionOwner>>,
        sample: &ExactSample,
        commit: impl FnOnce(Query) -> T,
    ) -> Option<T> {
        let current = self.sample_exact(state, owners, &sample.bundle, &sample.resources);
        sample
            .same_identity(&current)
            .then(|| commit(current.query))
    }
}

pub(super) fn current(state: &ServiceState, expected: &ManagedSyncRequestRecord) -> bool {
    expected.status == ManagedSyncStatus::Approved
        && managed_sync::lookup_record(state, &expected.app_id, &expected.operation_id)
            .is_ok_and(|record| record == expected)
        && managed_sync::validate_current_bundle(state, &expected.app_id, &expected.intent).is_ok()
        && expected.selected_mode.is_some_and(|mode| {
            expected.intent.expected_bundle.iter().all(|resource| {
                let access = super::resource_access::current_access(state, resource);
                access.can_read
                    && (mode == centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly
                        || access.can_write)
            })
        })
}
fn bundle(record: &ManagedSyncRequestRecord) -> Option<FolderRunBundle> {
    FolderRunBundle::from_resources(
        &record.app_id,
        record.intent.descriptor.set_id(),
        &record.intent.expected_bundle,
    )
}

pub(super) fn native_current(state: &ServiceState, owner: &NativeFolderExecution) -> bool {
    let binding = owner.binding();
    if owner.is_retired()
        || binding.account_public_key != state.local_public_key
        || !state
            .apps
            .iter()
            .any(|app| app.id == binding.bundle.app_id())
    {
        return false;
    }
    let records: Vec<_> = state
        .resources
        .iter()
        .filter(|record| {
            record.key.app_id == binding.bundle.app_id()
                && ["files", "manifest", "entries"].iter().any(|role| {
                    record.key.resource_id == format!("sync/{}/{role}", binding.bundle.set_id())
                })
        })
        .cloned()
        .collect();
    FolderRunBundle::from_resources(binding.bundle.app_id(), binding.bundle.set_id(), &records)
        .as_ref()
        == Some(&binding.bundle)
        && records.iter().all(|record| {
            !state.pending_resource_deletions.contains(&record.key) && {
                let access = super::resource_access::current_access(state, record);
                access.can_read
                    && (binding.mode == centeral_sdk::managed_sync::ManagedSyncMode::ReceiveOnly
                        || access.can_write)
            }
        })
}

fn native_query(snapshot: &NativeFolderSnapshot) -> Query {
    use centeral_sdk::folder_run::NativeFolderObservation;
    let observation = match &snapshot.observation {
        NativeFolderObservation::Running => Observation::Running,
        NativeFolderObservation::Failed => Observation::Failed,
        NativeFolderObservation::Cancelled => Observation::Cancelled,
        NativeFolderObservation::Completed(view) => {
            let Some(completion) = snapshot.completion.as_ref().filter(|completion| {
                centeral_sdk::folder_run::CompletedFolderView::from(*completion) == *view
            }) else {
                return Query::Unavailable;
            };
            Observation::LocalCompleted(Box::new(completion.clone()))
        }
    };
    Query::Current {
        run_id: snapshot.run_id,
        update_sequence: u64::from(!matches!(observation, Observation::Running)),
        observation,
        receipt_age: snapshot.updated.elapsed(),
    }
}
