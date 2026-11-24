//! Local executor observations. These values grant no resource authority and
//! are not resource authority. Admitted session DTOs use exact typed serialization.
//! Completed means one local run ended;
//! it does not mean every peer or the current filesystem is up to date.
use crate::managed_sync::ManagedSyncMode;
use crate::protocol::{ResourceKind, ResourceRecord, validate_app_id};
use serde::{Deserialize, Serialize};

/// Stable identities of one existing folder bundle, without paths or names.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRunBundle {
    app_id: String,
    set_id: String,
    // Fixed role order: files, manifest, entries. IDs follow from set_id.
    public_keys: [String; 3],
}

impl FolderRunBundle {
    /// Shape validation only; the Provider/executor must separately recheck
    /// current records, account, permissions and its retained execution lease.
    pub fn from_resources(app_id: &str, set_id: &str, records: &[ResourceRecord]) -> Option<Self> {
        if !validate_app_id(app_id) || !lower_hex(set_id, 32) || records.len() != 3 {
            return None;
        }
        let expected = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ];
        let mut public_keys = [String::new(), String::new(), String::new()];
        for (index, (suffix, kind)) in expected.into_iter().enumerate() {
            let id = format!("sync/{set_id}/{suffix}");
            let mut matches = records
                .iter()
                .filter(|record| record.key.app_id == app_id && record.key.resource_id == id);
            let record = matches.next()?;
            if matches.next().is_some()
                || record.kind != kind
                || !lower_hex(&record.public_key, 64)
                || record
                    .metadata
                    .get("centeralsync.set_id")
                    .map(String::as_str)
                    != Some(set_id)
            {
                return None;
            }
            public_keys[index] = record.public_key.clone();
        }
        Some(Self {
            app_id: app_id.into(),
            set_id: set_id.into(),
            public_keys,
        })
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }
    pub fn set_id(&self) -> &str {
        &self.set_id
    }
    pub fn public_keys(&self) -> &[String; 3] {
        &self.public_keys
    }
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A bounded statement from a local executor after all existing finalization.
/// The checkpoint identifies its reconciled logical view, not an authenticated
/// peer identity, remote-applied frontier or current filesystem tree hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRunCompletion {
    pub bundle: FolderRunBundle,
    pub mode: ManagedSyncMode,
    pub checkpoint: [u8; 32],
    pub logical_entries: u64,
    pub uploaded: u64,
    pub downloaded: u64,
    pub deleted_local: u64,
    pub deleted_remote: u64,
    pub conflicts: u64,
    pub preserved_local: u64,
}

/// One finalized logical view, not a filesystem frontier or a claim about now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletedFolderView {
    pub bundle: FolderRunBundle,
    pub schema: u32,
    pub mode: ManagedSyncMode,
    pub checkpoint: [u8; 32],
    pub logical_entries: u64,
}
impl From<&FolderRunCompletion> for CompletedFolderView {
    fn from(value: &FolderRunCompletion) -> Self {
        Self {
            bundle: value.bundle.clone(),
            schema: 1,
            mode: value.mode,
            checkpoint: value.checkpoint,
            logical_entries: value.logical_entries,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCompletedFolderView {
    pub view: CompletedFolderView,
    pub age: std::time::Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletedViewComparison {
    Match,
    Differ,
    Unavailable,
}
/// Callers supply only current, authorized Completed observations. Running,
/// failure, retirement, unsupported peers and ambiguous owners supply None.
pub fn compare_completed_views(
    local: Option<&CompletedFolderView>,
    peer: Option<&CompletedFolderView>,
) -> CompletedViewComparison {
    let (Some(local), Some(peer)) = (local, peer) else {
        return CompletedViewComparison::Unavailable;
    };
    if local.schema != 1 || peer.schema != 1 || local.bundle != peer.bundle {
        return CompletedViewComparison::Unavailable;
    }
    if local.checkpoint == peer.checkpoint && local.logical_entries == peer.logical_entries {
        CompletedViewComparison::Match
    } else {
        CompletedViewComparison::Differ
    }
}

/// Binding of an actual retained execution controller. Not a wire credential.
/// The embedding owns the attachment incarnation and retires it on every
/// replacement, including remove/re-add of otherwise equal public identities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFolderBinding {
    pub account_public_key: String,
    pub provider_instance: String,
    pub attachment_incarnation: String,
    pub bundle: FolderRunBundle,
    pub mode: ManagedSyncMode,
}
/// Successful file actions in the current run's fixed plan. A full count is not finalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderActionCounts {
    pub handled: u32,
    pub planned: u32,
}

/// Private to the original authenticated Begin and its trusted in-process engine.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeFolderActionKey([u8; 32]);
impl std::fmt::Debug for NativeFolderActionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeFolderActionKey([redacted])")
    }
}

#[derive(Clone)]
pub struct NativeFolderActionPublisher {
    owner: std::sync::Weak<NativeFolderExecution>,
    run_id: u64,
}
impl NativeFolderActionPublisher {
    pub fn publish(&self, counts: FolderActionCounts) -> bool {
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        let Ok(mut state) = owner.state.lock() else {
            return false;
        };
        if state.retired
            || !state.active
            || state.next_run != self.run_id
            || counts.handled > counts.planned
        {
            return false;
        }
        let Some(snapshot) = state.snapshot.as_mut() else {
            return false;
        };
        if let Some(previous) = snapshot.action_counts {
            if previous.planned != counts.planned || previous.handled > counts.handled {
                return false;
            }
            if previous == counts {
                return true;
            }
        }
        snapshot.action_counts = Some(counts);
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeFolderObservation {
    Running,
    Completed(CompletedFolderView),
    Failed,
    Cancelled,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeFolderSnapshot {
    pub binding: NativeFolderBinding,
    pub run_id: u64,
    pub observation: NativeFolderObservation,
    pub action_counts: Option<FolderActionCounts>,
    pub updated: std::time::Instant,
    pub completion: Option<FolderRunCompletion>,
}
struct NativeExecutionState {
    retired: bool,
    active: bool,
    next_run: u64,
    action_key: Option<NativeFolderActionKey>,
    snapshot: Option<NativeFolderSnapshot>,
}
/// Actual nonoverlapping execution admission, retained by the native controller.
/// The guard must surround the original work through *outer* finalization, not
/// merely an engine callback. This type opens no endpoint and publishes no IPC.
pub struct NativeFolderExecution {
    binding: NativeFolderBinding,
    state: std::sync::Mutex<NativeExecutionState>,
}
pub struct NativeFolderRun {
    owner: std::sync::Arc<NativeFolderExecution>,
    run_id: u64,
    finished: bool,
}
impl NativeFolderExecution {
    pub fn new(binding: NativeFolderBinding) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            binding,
            state: std::sync::Mutex::new(NativeExecutionState {
                retired: false,
                active: false,
                next_run: 0,
                action_key: None,
                snapshot: None,
            }),
        })
    }
    pub fn binding(&self) -> &NativeFolderBinding {
        &self.binding
    }
    pub fn begin(self: &std::sync::Arc<Self>) -> Option<NativeFolderRun> {
        let mut state = self.state.lock().ok()?;
        if state.retired
            || state.active
            || !lower_hex(&self.binding.account_public_key, 64)
            || self.binding.provider_instance.is_empty()
            || self.binding.attachment_incarnation.is_empty()
        {
            return None;
        }
        let run_id = state.next_run.checked_add(1)?;
        state.next_run = run_id;
        state.active = true;
        state.snapshot = Some(NativeFolderSnapshot {
            binding: self.binding.clone(),
            run_id,
            action_counts: None,
            observation: NativeFolderObservation::Running,
            completion: None,
            updated: std::time::Instant::now(),
        });
        Some(NativeFolderRun {
            owner: self.clone(),
            run_id,
            finished: false,
        })
    }
    pub fn action_publisher(
        self: &std::sync::Arc<Self>,
        key: &NativeFolderActionKey,
    ) -> Option<NativeFolderActionPublisher> {
        let state = self.state.lock().ok()?;
        (state.active && !state.retired && state.action_key.as_ref() == Some(key)).then(|| {
            NativeFolderActionPublisher {
                owner: std::sync::Arc::downgrade(self),
                run_id: state.next_run,
            }
        })
    }
    /// Atomically closes admission and returns whether actual work remains.
    /// The Provider records unknown retirement under its inventory lock before
    /// allowing any successor sample to observe removal of this owner.
    pub fn retire(&self) -> bool {
        match self.state.lock() {
            Ok(mut state) => {
                state.retired = true;
                state.snapshot = None;
                state.action_key = None;
                state.active
            }
            Err(_) => true,
        }
    }
    pub fn is_joined(&self) -> bool {
        self.state.lock().is_ok_and(|state| !state.active)
    }
    pub fn is_retired(&self) -> bool {
        self.state.lock().map_or(true, |state| state.retired)
    }
    pub fn snapshot(&self) -> Option<NativeFolderSnapshot> {
        let state = self.state.lock().ok()?;
        if state.retired {
            None
        } else {
            state.snapshot.clone()
        }
    }
}
impl NativeFolderRun {
    /// Failure to obtain optional randomness leaves the admitted run unmodified.
    pub fn issue_action_key(&self) -> Option<NativeFolderActionKey> {
        let mut state = self.owner.state.lock().ok()?;
        if state.retired
            || !state.active
            || state.next_run != self.run_id
            || state.action_key.is_some()
        {
            return None;
        }
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).ok()?;
        let key = NativeFolderActionKey(bytes);
        state.action_key = Some(key.clone());
        Some(key)
    }

    /// Reporting rejection never changes the result of the original sync.
    /// None means no completed evidence (disabled/failed/cancelled finalization).
    pub fn complete(mut self, completion: Option<FolderRunCompletion>) -> bool {
        let valid = completion.as_ref().is_some_and(|value| {
            value.bundle == self.owner.binding.bundle && value.mode == self.owner.binding.mode
        });
        let observation = completion
            .as_ref()
            .filter(|_| valid)
            .map(|value| NativeFolderObservation::Completed(CompletedFolderView::from(value)))
            .unwrap_or(NativeFolderObservation::Failed);
        let applied = self.finish(observation, completion.filter(|_| valid));
        applied && valid
    }
    fn finish(
        &mut self,
        observation: NativeFolderObservation,
        completion: Option<FolderRunCompletion>,
    ) -> bool {
        let Ok(mut state) = self.owner.state.lock() else {
            return false;
        };
        if !state.active || state.next_run != self.run_id {
            return false;
        }
        state.active = false;
        state.action_key = None;
        self.finished = true;
        if state.retired {
            state.snapshot = None;
            return false;
        }
        state.snapshot = Some(NativeFolderSnapshot {
            binding: self.owner.binding.clone(),
            run_id: self.run_id,
            observation,
            completion,
            action_counts: None,
            updated: std::time::Instant::now(),
        });
        true
    }
}
impl Drop for NativeFolderRun {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(NativeFolderObservation::Cancelled, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ResourceKey;
    use std::collections::BTreeMap;

    #[test]
    fn bundle_roles_and_public_keys_are_exact_and_order_independent() {
        let set = "1".repeat(32);
        let mut records: Vec<_> = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (suffix, kind))| ResourceRecord {
            key: ResourceKey {
                app_id: "owned.sync".into(),
                resource_id: format!("sync/{set}/{suffix}"),
            },
            display_name: "Local name is not identity".into(),
            kind,
            public_key: format!("{:064x}", index + 1),
            metadata: BTreeMap::from([("centeralsync.set_id".into(), set.clone())]),
        })
        .collect();
        let original = FolderRunBundle::from_resources("owned.sync", &set, &records).unwrap();
        records.reverse();
        assert_eq!(
            Some(original.clone()),
            FolderRunBundle::from_resources("owned.sync", &set, &records)
        );
        records[0].public_key = "9".repeat(64);
        assert_ne!(
            Some(original),
            FolderRunBundle::from_resources("owned.sync", &set, &records)
        );
        assert!(FolderRunBundle::from_resources("another.app", &set, &records).is_none());
        records[0] = records[1].clone();
        assert!(FolderRunBundle::from_resources("owned.sync", &set, &records).is_none());
    }
    #[test]
    fn actual_native_admission_finalization_and_retirement_never_resurrect_completion() {
        let set = "1".repeat(32);
        let records: Vec<_> = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (role, kind))| ResourceRecord {
            key: ResourceKey {
                app_id: "owned.sync".into(),
                resource_id: format!("sync/{set}/{role}"),
            },
            display_name: "not identity".into(),
            kind,
            public_key: format!("{:064x}", i + 1),
            metadata: BTreeMap::from([("centeralsync.set_id".into(), set.clone())]),
        })
        .collect();
        let bundle = FolderRunBundle::from_resources("owned.sync", &set, &records).unwrap();
        let owner = NativeFolderExecution::new(NativeFolderBinding {
            account_public_key: "a".repeat(64),
            provider_instance: "actual-provider".into(),
            attachment_incarnation: "original-attachment".into(),
            bundle: bundle.clone(),
            mode: ManagedSyncMode::SendReceive,
        });
        let completion = FolderRunCompletion {
            bundle,
            mode: ManagedSyncMode::SendReceive,
            checkpoint: [7; 32],
            logical_entries: 2,
            uploaded: 0,
            downloaded: 0,
            deleted_local: 0,
            deleted_remote: 0,
            conflicts: 0,
            preserved_local: 0,
        };
        let first = owner.begin().unwrap();
        assert!(
            owner.begin().is_none(),
            "the same actual owner cannot admit overlapping work"
        );
        assert!(!owner.is_joined());
        let key = first.issue_action_key().unwrap();
        let begin_time = owner.snapshot().unwrap().updated;
        let publisher = owner.action_publisher(&key).unwrap();
        let impostor = NativeFolderExecution::new(owner.binding().clone());
        let other_run = impostor.begin().unwrap();
        let other_key = other_run.issue_action_key().unwrap();
        assert!(owner.action_publisher(&other_key).is_none());
        assert!(impostor.action_publisher(&key).is_none());
        assert_eq!(owner.snapshot().unwrap().action_counts, None);
        let counts = FolderActionCounts {
            handled: 1,
            planned: 2,
        };
        assert!(publisher.publish(counts));
        assert!(publisher.publish(counts));
        assert!(!publisher.publish(FolderActionCounts {
            handled: 0,
            planned: 2
        }));
        assert!(!publisher.publish(FolderActionCounts {
            handled: 1,
            planned: 3
        }));
        assert!(!publisher.publish(FolderActionCounts {
            handled: 3,
            planned: 2
        }));
        assert_eq!(owner.snapshot().unwrap().action_counts, Some(counts));
        assert_eq!(owner.snapshot().unwrap().updated, begin_time);
        assert!(first.complete(Some(completion.clone())));
        assert!(owner.is_joined());
        let Some(NativeFolderSnapshot {
            observation: NativeFolderObservation::Completed(view),
            ..
        }) = owner.snapshot()
        else {
            panic!("finalized completion missing");
        };
        assert_eq!(
            compare_completed_views(Some(&view), Some(&view)),
            CompletedViewComparison::Match
        );
        let mut different = view.clone();
        different.logical_entries += 1;
        assert_eq!(
            compare_completed_views(Some(&view), Some(&different)),
            CompletedViewComparison::Differ
        );
        different.schema = 2;
        assert_eq!(
            compare_completed_views(Some(&view), Some(&different)),
            CompletedViewComparison::Unavailable
        );
        assert!(!publisher.publish(counts));
        assert!(owner.action_publisher(&key).is_none());
        let second = owner.begin().unwrap();
        assert!(!publisher.publish(counts));
        assert_eq!(owner.snapshot().unwrap().action_counts, None);
        assert!(matches!(
            owner.snapshot().unwrap().observation,
            NativeFolderObservation::Running
        ));
        drop(second);
        assert!(matches!(
            owner.snapshot().unwrap().observation,
            NativeFolderObservation::Cancelled
        ));
        let third = owner.begin().unwrap();
        assert!(!third.complete(None));
        assert!(matches!(
            owner.snapshot().unwrap().observation,
            NativeFolderObservation::Failed
        ));
        let fourth = owner.begin().unwrap();
        let fourth_key = fourth.issue_action_key().unwrap();
        let retiring_publisher = owner.action_publisher(&fourth_key).unwrap();
        owner.retire();
        assert!(!retiring_publisher.publish(counts));
        assert!(owner.action_publisher(&fourth_key).is_none());
        assert!(!owner.is_joined(), "retirement does not invent worker join");
        assert!(owner.snapshot().is_none());
        assert!(!fourth.complete(Some(completion)));
        assert!(owner.is_joined());
        assert!(owner.begin().is_none());
        assert!(owner.snapshot().is_none());
        // The same atomic retirement used by the Provider must account for a
        // Begin racing its fence; no check-then-retire gap can lose active work.
        for _ in 0..16 {
            let racing = NativeFolderExecution::new(owner.binding().clone());
            let gate = std::sync::Arc::new(std::sync::Barrier::new(3));
            let (admitted, active) = std::thread::scope(|scope| {
                let begin_owner = racing.clone();
                let begin_gate = gate.clone();
                let begin = scope.spawn(move || {
                    begin_gate.wait();
                    begin_owner.begin()
                });
                let retire_owner = racing.clone();
                let retire_gate = gate.clone();
                let retire = scope.spawn(move || {
                    retire_gate.wait();
                    retire_owner.retire()
                });
                gate.wait();
                (begin.join().unwrap(), retire.join().unwrap())
            });
            assert_eq!(active, admitted.is_some());
            assert!(racing.snapshot().is_none());
            drop(admitted);
            assert!(racing.is_joined());
        }
    }
}
