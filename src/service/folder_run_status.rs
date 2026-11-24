//! Local report storage consumed by the managed executor adapter.
//! Bounded local observations, not authorization, peer acknowledgements or
//! convergence. The adapter must check its actual current lease/context and
//! bundle before admission, updates and query. No IO, tasks or wire messages.
use centeral_sdk::folder_run::{FolderRunBundle, FolderRunCompletion};
use centeral_sdk::managed_sync::ManagedSyncMode;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

// Handles cannot be constructed from an IPC request, a saved token or a report.
#[derive(Clone, Debug)]
pub(super) struct OwnerHandle {
    epoch: Weak<()>,
    id: u64,
}
#[derive(Clone, Debug)]
pub(super) struct RunHandle {
    owner: OwnerHandle,
    id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Running,
    LocalCompleted(Box<FolderRunCompletion>),
    Failed,
    Cancelled,
}
impl Observation {
    fn terminal(&self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    Unknown,
    Ambiguous,
    Unavailable,
    Current {
        run_id: u64,
        update_sequence: u64,
        observation: Observation,
        // Same-process monotonic receipt age, not remote or filesystem freshness.
        receipt_age: Duration,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejected {
    Closed,
    Capacity,
    Stale,
    Busy,
    BindingChanged,
    Sequence,
    Terminal,
}

type Lease = dyn Send + Sync;
struct Entry {
    // Weak reference to the ACTUAL executor owner. This cache cannot prolong it
    // and is not a second shutdown or task ownership mechanism.
    lease: Weak<Lease>,
    bundle: FolderRunBundle,
    mode: ManagedSyncMode,
    run: Option<Run>,
}
struct Run {
    id: u64,
    sequence: u64,
    observation: Observation,
    received: Instant,
}

pub(super) struct ReportCache {
    epoch: Arc<()>,
    capacity: usize,
    next_owner: u64,
    next_run: u64,
    closed: bool,
    untracked_owner: bool,
    entries: BTreeMap<u64, Entry>,
}

impl ReportCache {
    /// One cache per real Provider generation. Capacity is an internal bounded
    /// storage policy; exhaustion returns unavailable, never evicts a live owner.
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            epoch: Arc::new(()),
            capacity,
            next_owner: 0,
            next_run: 0,
            closed: false,
            untracked_owner: false,
            entries: BTreeMap::new(),
        }
    }

    /// `lease` must be the existing executor's retained owner, not a fresh marker
    /// invented to keep observations alive. Multiple owners are never collapsed.
    pub(super) fn register<T: Send + Sync + 'static>(
        &mut self,
        lease: &Arc<T>,
        bundle: FolderRunBundle,
        mode: ManagedSyncMode,
    ) -> Result<OwnerHandle, Rejected> {
        if self.closed {
            return Err(Rejected::Closed);
        }
        self.prune();
        let lease: Arc<Lease> = lease.clone();
        let weak = Arc::downgrade(&lease);
        let existing = self.entries.iter().find_map(|(&id, entry)| {
            (Weak::ptr_eq(&entry.lease, &weak) && entry.bundle == bundle)
                .then_some((id, entry.mode))
        });
        if let Some((id, previous_mode)) = existing {
            if previous_mode != mode {
                // An old binding must not revive via a queued callback.
                self.entries.remove(&id);
                return Err(Rejected::BindingChanged);
            }
            return Ok(OwnerHandle {
                epoch: Arc::downgrade(&self.epoch),
                id,
            });
        }
        if self.entries.len() >= self.capacity {
            // Reporting must not stop data work. An untracked executor therefore
            // makes uniqueness unknowable; do not keep reporting the old owner.
            self.untracked_owner = true;
            return Err(Rejected::Capacity);
        }
        let Some(id) = self.next_owner.checked_add(1) else {
            self.untracked_owner = true;
            return Err(Rejected::Capacity);
        };
        self.next_owner = id;
        self.entries.insert(
            id,
            Entry {
                lease: weak,
                bundle,
                mode,
                run: None,
            },
        );
        Ok(OwnerHandle {
            epoch: Arc::downgrade(&self.epoch),
            id,
        })
    }

    pub(super) fn begin(&mut self, owner: &OwnerHandle) -> Result<RunHandle, Rejected> {
        self.check_owner(owner)?;
        let entry = self.entries.get_mut(&owner.id).ok_or(Rejected::Stale)?;
        if entry
            .run
            .as_ref()
            .is_some_and(|run| !run.observation.terminal())
        {
            return Err(Rejected::Busy);
        }
        let id = self.next_run.checked_add(1).ok_or(Rejected::Capacity)?;
        self.next_run = id;
        entry.run = Some(Run {
            id,
            sequence: 0,
            observation: Observation::Running,
            received: Instant::now(),
        });
        Ok(RunHandle {
            owner: owner.clone(),
            id,
        })
    }

    /// Exact duplicate is idempotent and does not renew its receipt time.
    /// Late callbacks cannot replace a successor or change a terminal result.
    pub(super) fn publish(
        &mut self,
        handle: &RunHandle,
        sequence: u64,
        observation: Observation,
    ) -> Result<(), Rejected> {
        self.check_owner(&handle.owner)?;
        let entry = self
            .entries
            .get_mut(&handle.owner.id)
            .ok_or(Rejected::Stale)?;
        let run = entry
            .run
            .as_mut()
            .filter(|run| run.id == handle.id)
            .ok_or(Rejected::Stale)?;
        if let Observation::LocalCompleted(completed) = &observation
            && (completed.bundle != entry.bundle || completed.mode != entry.mode)
        {
            return Err(Rejected::BindingChanged);
        }
        if sequence == run.sequence && observation == run.observation {
            return Ok(());
        }
        if sequence <= run.sequence {
            return Err(Rejected::Sequence);
        }
        if run.observation.terminal() {
            return Err(Rejected::Terminal);
        }
        run.sequence = sequence;
        run.observation = observation;
        run.received = Instant::now();
        Ok(())
    }

    /// Discard only this cycle's evidence, including a failed publication. A
    /// successor cannot be cleared and no previous completion is resurrected.
    pub(super) fn forget_run(&mut self, handle: &RunHandle) {
        if self.check_owner(&handle.owner).is_err() {
            return;
        }
        if let Some(entry) = self.entries.get_mut(&handle.owner.id)
            && entry.run.as_ref().is_some_and(|run| run.id == handle.id)
        {
            entry.run = None;
        }
    }

    /// The adapter calls this only after a new real cycle has been admitted but
    /// its reporting admission failed. It preserves ambiguity without old data.
    pub(super) fn forget_owner_run(&mut self, owner: &OwnerHandle) {
        if self.check_owner(owner).is_ok()
            && let Some(entry) = self.entries.get_mut(&owner.id)
        {
            entry.run = None;
        }
    }

    pub(super) fn retire(&mut self, owner: &OwnerHandle) -> Result<(), Rejected> {
        self.check_owner(owner)?;
        self.entries.remove(&owner.id);
        Ok(())
    }

    /// Must be called within the existing Provider retirement transition. Weak
    /// lease expiry is a second stale-callback check, not a substitute for it.
    pub(super) fn close(&mut self) {
        self.closed = true;
        self.entries.clear();
    }

    pub(super) fn query(&mut self, bundle: &FolderRunBundle) -> Query {
        if self.closed {
            return Query::Unknown;
        }
        // No freshness-by-eviction. Only a new fully reconciled Provider cache
        // can clear this latch; it does not grant authority or stop data work.
        if self.untracked_owner {
            return Query::Unavailable;
        }
        self.prune();
        let mut owners = self
            .entries
            .values()
            .filter(|entry| entry.bundle == *bundle);
        let Some(owner) = owners.next() else {
            return Query::Unknown;
        };
        if owners.next().is_some() {
            return Query::Ambiguous;
        }
        let Some(run) = &owner.run else {
            return Query::Unknown;
        };
        Query::Current {
            run_id: run.id,
            update_sequence: run.sequence,
            observation: run.observation.clone(),
            receipt_age: run.received.elapsed(),
        }
    }

    fn check_owner(&mut self, owner: &OwnerHandle) -> Result<(), Rejected> {
        if self.closed {
            return Err(Rejected::Closed);
        }
        if !Weak::ptr_eq(&owner.epoch, &Arc::downgrade(&self.epoch)) {
            return Err(Rejected::Stale);
        }
        self.prune();
        self.entries
            .contains_key(&owner.id)
            .then_some(())
            .ok_or(Rejected::Stale)
    }
    fn prune(&mut self) {
        self.entries
            .retain(|_, entry| entry.lease.strong_count() > 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{ResourceKey, ResourceKind, ResourceRecord};

    fn bundle(key: char) -> FolderRunBundle {
        let set = "1".repeat(32);
        let resources: Vec<_> = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .map(|(suffix, kind)| ResourceRecord {
            key: ResourceKey {
                app_id: "owned.sync".into(),
                resource_id: format!("sync/{set}/{suffix}"),
            },
            display_name: "owned".into(),
            kind,
            public_key: key.to_string().repeat(64),
            metadata: BTreeMap::from([("centeralsync.set_id".into(), set.clone())]),
        })
        .collect();
        FolderRunBundle::from_resources("owned.sync", &set, &resources).unwrap()
    }
    fn completed(bundle: FolderRunBundle) -> Observation {
        Observation::LocalCompleted(Box::new(FolderRunCompletion {
            bundle,
            mode: ManagedSyncMode::ReceiveOnly,
            checkpoint: [3; 32],
            logical_entries: 1,
            uploaded: 0,
            downloaded: 1,
            deleted_local: 0,
            deleted_remote: 0,
            conflicts: 0,
            preserved_local: 0,
        }))
    }
    fn owner(cache: &mut ReportCache, lease: &Arc<()>, bundle: &FolderRunBundle) -> OwnerHandle {
        cache
            .register(lease, bundle.clone(), ManagedSyncMode::ReceiveOnly)
            .unwrap()
    }

    #[test]
    fn old_callback_cannot_replace_next_run_or_provider_generation() {
        let bundle = bundle('a');
        let lease = Arc::new(());
        let mut cache = ReportCache::new(4);
        let owner = owner(&mut cache, &lease, &bundle);
        let first = cache.begin(&owner).unwrap();
        assert!(matches!(cache.begin(&owner), Err(Rejected::Busy)));
        cache.publish(&first, 1, completed(bundle.clone())).unwrap();
        let second = cache.begin(&owner).unwrap();
        assert_eq!(
            cache.publish(&first, 2, Observation::Failed),
            Err(Rejected::Stale)
        );
        assert!(matches!(
            cache.query(&bundle),
            Query::Current {
                observation: Observation::Running,
                ..
            }
        ));
        let mut replacement = ReportCache::new(4);
        assert_eq!(
            replacement.publish(&second, 1, Observation::Failed),
            Err(Rejected::Stale)
        );
        cache.close();
        assert_eq!(
            cache.publish(&second, 1, Observation::Failed),
            Err(Rejected::Closed)
        );
        assert_eq!(cache.query(&bundle), Query::Unknown);
    }

    #[test]
    fn duplicate_is_idempotent_but_conflict_rollback_and_terminal_changes_are_rejected() {
        let bundle = bundle('a');
        let lease = Arc::new(());
        let mut cache = ReportCache::new(4);
        let owner = owner(&mut cache, &lease, &bundle);
        let run = cache.begin(&owner).unwrap();
        cache.publish(&run, 2, Observation::Running).unwrap();
        assert_eq!(
            cache.publish(&run, 1, Observation::Running),
            Err(Rejected::Sequence)
        );
        assert_eq!(
            cache.publish(&run, 2, Observation::Failed),
            Err(Rejected::Sequence)
        );
        let value = completed(bundle.clone());
        cache.publish(&run, 3, value.clone()).unwrap();
        let received = cache.entries[&owner.id].run.as_ref().unwrap().received;
        cache.publish(&run, 3, value).unwrap();
        assert_eq!(
            cache.entries[&owner.id].run.as_ref().unwrap().received,
            received
        );
        assert_eq!(
            cache.publish(&run, 4, Observation::Cancelled),
            Err(Rejected::Terminal)
        );
    }

    #[test]
    fn multiple_live_owners_are_ambiguous_until_real_retirement() {
        let bundle = bundle('a');
        let lease_a = Arc::new(());
        let lease_b = Arc::new(());
        let mut cache = ReportCache::new(4);
        let a = owner(&mut cache, &lease_a, &bundle);
        let run = cache.begin(&a).unwrap();
        cache.publish(&run, 1, completed(bundle.clone())).unwrap();
        let b = owner(&mut cache, &lease_b, &bundle);
        assert_eq!(cache.query(&bundle), Query::Ambiguous);
        cache.retire(&b).unwrap();
        assert!(matches!(
            cache.query(&bundle),
            Query::Current {
                observation: Observation::LocalCompleted(_),
                ..
            }
        ));
        assert_eq!(
            cache.publish(
                &RunHandle {
                    owner: b,
                    id: run.id
                },
                1,
                Observation::Failed
            ),
            Err(Rejected::Stale)
        );
        drop(lease_a);
        assert_eq!(cache.query(&bundle), Query::Unknown);
        assert_eq!(
            cache.publish(&run, 2, Observation::Failed),
            Err(Rejected::Stale)
        );
    }

    #[test]
    fn identity_and_mode_binding_and_capacity_are_not_best_effort() {
        let bundle = bundle('a');
        let lease = Arc::new(());
        let other = Arc::new(());
        let mut cache = ReportCache::new(1);
        let owner = owner(&mut cache, &lease, &bundle);
        assert_eq!(
            cache
                .register(&lease, bundle.clone(), ManagedSyncMode::ReceiveOnly)
                .unwrap()
                .id,
            owner.id
        );
        let run = cache.begin(&owner).unwrap();
        assert_eq!(
            cache.publish(&run, 1, completed(self::bundle('b'))),
            Err(Rejected::BindingChanged)
        );
        let mut wrong_mode = completed(bundle.clone());
        if let Observation::LocalCompleted(value) = &mut wrong_mode {
            value.mode = ManagedSyncMode::SendOnly;
        }
        assert_eq!(
            cache.publish(&run, 1, wrong_mode),
            Err(Rejected::BindingChanged)
        );
        cache.publish(&run, 1, Observation::Cancelled).unwrap();
        assert!(matches!(
            cache.query(&bundle),
            Query::Current {
                observation: Observation::Cancelled,
                ..
            }
        ));
        assert_eq!(cache.query(&self::bundle('b')), Query::Unknown);
        assert!(matches!(
            cache.register(&lease, bundle.clone(), ManagedSyncMode::SendOnly),
            Err(Rejected::BindingChanged)
        ));
        assert_eq!(
            cache.publish(&run, 2, Observation::Running),
            Err(Rejected::Stale)
        );
        assert_eq!(cache.query(&bundle), Query::Unknown);
        let _replacement = cache
            .register(&lease, bundle.clone(), ManagedSyncMode::SendOnly)
            .unwrap();
        assert!(matches!(
            cache.register(&other, bundle.clone(), ManagedSyncMode::ReceiveOnly),
            Err(Rejected::Capacity)
        ));
        assert_eq!(cache.query(&bundle), Query::Unavailable);
        drop(lease);
        assert_eq!(cache.query(&bundle), Query::Unavailable);
    }
}
