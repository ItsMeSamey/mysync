//! Retire historical, locally joined cleanup debt after an accepted Provider replacement.
//!
//! The caller must supply the exact remembered predecessor only after a different
//! successor context has been accepted under the parent shell's retire-before-
//! rebind contract. This helper does not establish Provider retirement, local
//! task joins, or successful remote cleanup.

use super::Context;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LiveJobs {
    pub(super) pending: bool,
    pub(super) session: bool,
    pub(super) closing: bool,
    pub(super) hosting: bool,
}

impl LiveJobs {
    fn any(self) -> bool {
        self.pending || self.session || self.closing || self.hosting
    }
}

/// Release only debt already stored by the normal joined-completion path.
/// Historical errors remain errors; the returned notices are not cleanup passes.
pub(super) fn retire_joined_debt<O>(
    failed: &mut BTreeMap<u64, (O, String)>,
    origins: &mut BTreeMap<u64, Context>,
    predecessor: &Context,
    jobs: LiveJobs,
) -> Vec<String> {
    if jobs.any() {
        return Vec::new();
    }

    let retired: Vec<u64> = failed
        .keys()
        .filter(|serial| origins.get(*serial) == Some(predecessor))
        .copied()
        .collect();
    let mut notices = Vec::with_capacity(retired.len());
    for serial in retired {
        let Some((owner, error)) = failed.remove(&serial) else {
            continue;
        };
        origins.remove(&serial);
        notices.push(format!(
            "Terminal {serial}: cleanup unconfirmed before previous Provider retired: {error}"
        ));
        drop(owner);
    }
    notices
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // This inert owner records ordinary Rust drops only. It is not a Session
    // substitute and supplies no evidence of process, socket, or task cleanup.
    struct DropSpy(Arc<AtomicUsize>);

    impl Drop for DropSpy {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn owner() -> (DropSpy, Arc<AtomicUsize>) {
        let drops = Arc::new(AtomicUsize::new(0));
        (DropSpy(drops.clone()), drops)
    }

    fn context(generation: u64) -> Context {
        Context {
            account_id: "owned-test-account".into(),
            generation,
            endpoint: centeral_sdk::Endpoint {
                port: 0,
                token: "owned-retirement-test-token".into(),
            },
            config_dir: std::path::PathBuf::from("unused-retirement-test"),
        }
    }

    #[test]
    fn every_live_work_kind_preserves_debt_and_ownership() {
        for jobs in [
            LiveJobs {
                pending: true,
                ..LiveJobs::default()
            },
            LiveJobs {
                session: true,
                ..LiveJobs::default()
            },
            LiveJobs {
                closing: true,
                ..LiveJobs::default()
            },
            LiveJobs {
                hosting: true,
                ..LiveJobs::default()
            },
            LiveJobs {
                pending: true,
                session: true,
                closing: true,
                hosting: true,
            },
        ] {
            let predecessor = context(1);
            let (owned, drops) = owner();
            let mut failed = BTreeMap::from([(7, (owned, "retained timeout".to_owned()))]);
            let mut origins = BTreeMap::from([(7, predecessor.clone())]);

            let notices = retire_joined_debt(&mut failed, &mut origins, &predecessor, jobs);

            assert!(notices.is_empty());
            assert_eq!(failed.len(), 1);
            assert_eq!(failed.get(&7).unwrap().1, "retained timeout");
            assert_eq!(origins.get(&7), Some(&predecessor));
            assert_eq!(drops.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn only_exact_predecessor_is_removed_and_its_failure_is_preserved() {
        let predecessor = context(10);
        let successor = context(11);
        let mut another_account = predecessor.clone();
        another_account.account_id = "other-owned-test-account".into();
        let mut another_endpoint = predecessor.clone();
        another_endpoint.endpoint.token = "different-owned-test-token".into();
        let mut another_config = predecessor.clone();
        another_config.config_dir = "different-unused-retirement-test".into();

        let mut failed = BTreeMap::new();
        let mut counters = BTreeMap::new();
        for serial in 1..=6 {
            let (owned, drops) = owner();
            failed.insert(serial, (owned, format!("original failure {serial}")));
            counters.insert(serial, drops);
        }
        let mut origins = BTreeMap::from([
            (1, predecessor.clone()),
            (2, successor.clone()),
            (3, another_account.clone()),
            (4, another_endpoint.clone()),
            (6, another_config.clone()),
            // An origin without failed debt belongs to another lifecycle path.
            (99, predecessor.clone()),
        ]);

        let notices =
            retire_joined_debt(&mut failed, &mut origins, &predecessor, LiveJobs::default());

        assert_eq!(notices, vec![
            "Terminal 1: cleanup unconfirmed before previous Provider retired: original failure 1".to_owned()
        ]);
        assert!(!failed.contains_key(&1));
        assert!(!origins.contains_key(&1));
        assert_eq!(counters[&1].load(Ordering::Relaxed), 1);
        for serial in 2..=6 {
            assert_eq!(
                failed.get(&serial).unwrap().1,
                format!("original failure {serial}")
            );
            assert_eq!(counters[&serial].load(Ordering::Relaxed), 0);
        }
        assert_eq!(origins.get(&2), Some(&successor));
        assert_eq!(origins.get(&3), Some(&another_account));
        assert_eq!(origins.get(&4), Some(&another_endpoint));
        assert!(!origins.contains_key(&5));
        assert_eq!(origins.get(&6), Some(&another_config));
        assert_eq!(origins.get(&99), Some(&predecessor));

        assert!(
            retire_joined_debt(&mut failed, &mut origins, &predecessor, LiveJobs::default(),)
                .is_empty()
        );
        assert_eq!(failed.len(), 5);
        assert_eq!(counters[&1].load(Ordering::Relaxed), 1);
        for serial in 2..=6 {
            assert_eq!(counters[&serial].load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn wrapped_successor_does_not_change_exact_predecessor_matching() {
        // Acceptance of this successor is the caller's separate responsibility.
        // This test establishes only exact-origin disposition, not retirement.
        let predecessor = context(u64::MAX);
        let successor = context(0);
        let unrelated_older = context(u64::MAX - 1);
        let mut failed = BTreeMap::new();
        let mut counters = BTreeMap::new();
        for serial in 1..=3 {
            let (owned, drops) = owner();
            failed.insert(serial, (owned, format!("wrap failure {serial}")));
            counters.insert(serial, drops);
        }
        let mut origins = BTreeMap::from([
            (1, predecessor.clone()),
            (2, successor.clone()),
            (3, unrelated_older.clone()),
        ]);

        let notices =
            retire_joined_debt(&mut failed, &mut origins, &predecessor, LiveJobs::default());

        assert_eq!(notices.len(), 1);
        assert!(notices[0].ends_with("wrap failure 1"));
        assert_eq!(counters[&1].load(Ordering::Relaxed), 1);
        assert_eq!(counters[&2].load(Ordering::Relaxed), 0);
        assert_eq!(counters[&3].load(Ordering::Relaxed), 0);
        assert_eq!(origins.get(&2), Some(&successor));
        assert_eq!(origins.get(&3), Some(&unrelated_older));
        assert_eq!(failed.len(), 2);
    }
}
