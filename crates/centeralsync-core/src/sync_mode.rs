//! Local direction policy; Provider permissions remain authoritative.

use super::{Action, Error, Manifest, ManifestEntry, Result, merge_manifests, newest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    #[default]
    SendReceive,
    SendOnly,
    ReceiveOnly,
}

impl SyncMode {
    pub const fn publishes(self) -> bool {
        matches!(self, Self::SendReceive | Self::SendOnly)
    }

    pub const fn receives(self) -> bool {
        matches!(self, Self::SendReceive | Self::ReceiveOnly)
    }
}

impl fmt::Display for SyncMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::SendReceive => "Send and receive",
            Self::SendOnly => "Send only",
            Self::ReceiveOnly => "Receive only",
        })
    }
}

fn same_content(left: Option<&ManifestEntry>, right: Option<&ManifestEntry>) -> bool {
    let left = left.filter(|entry| !entry.deleted);
    let right = right.filter(|entry| !entry.deleted);
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.content_hash == right.content_hash && left.size == right.size
        }
        _ => false,
    }
}

fn paths(base: &Manifest, local: &Manifest, remote: &Manifest) -> BTreeSet<String> {
    base.entries
        .keys()
        .chain(local.entries.keys())
        .chain(remote.entries.keys())
        .cloned()
        .collect()
}

// Match legacy merge normalization: missing live baseline paths are observed
// deletions; missing tombstones retain their accepted revision.
fn normalized_local(
    baseline: Option<&ManifestEntry>,
    scanned: Option<&ManifestEntry>,
    local_origin: &str,
    now: u64,
) -> Option<ManifestEntry> {
    scanned.cloned().or_else(|| {
        baseline.map(|entry| {
            if entry.deleted {
                entry.clone()
            } else {
                ManifestEntry {
                    content_hash: String::new(),
                    size: 0,
                    modified_ms: now.max(entry.modified_ms.saturating_add(1)),
                    deleted: true,
                    origin: local_origin.into(),
                    chunks: 0,
                    object_key: None,
                }
            }
        })
    })
}

/// Plan the entire set before newly planned data application or publication. A blocked
/// direction must not apply an earlier path or advance the accepted baseline.
pub(super) fn plan_manifests(
    mode: SyncMode,
    base: &Manifest,
    local_scan: &Manifest,
    remote: &Manifest,
    local_origin: &str,
    now: u64,
) -> Result<(Manifest, Vec<Action>, usize)> {
    match mode {
        SyncMode::SendReceive => Ok(merge_manifests(base, local_scan, remote, local_origin, now)),
        SyncMode::SendOnly => {
            let plan = merge_manifests(base, local_scan, remote, local_origin, now);
            for path in paths(base, local_scan, remote) {
                if !same_content(plan.0.entries.get(&path), local_scan.entries.get(&path)) {
                    return Err(Error::SyncModeConflict { mode, path });
                }
            }
            // The physical-content guard excludes both Download and DeleteLocal;
            // VerifyLocal can still validate a selected metadata-only revision.
            Ok(plan)
        }
        SyncMode::ReceiveOnly => {
            let mut merged = Manifest::default();
            let mut actions = Vec::new();
            for path in paths(base, local_scan, remote) {
                let baseline = base.entries.get(&path);
                let local =
                    normalized_local(baseline, local_scan.entries.get(&path), local_origin, now);
                let target = newest(remote.entries.get(&path).cloned(), baseline.cloned());
                if local.as_ref() != baseline && !same_content(local.as_ref(), target.as_ref()) {
                    return Err(Error::SyncModeConflict { mode, path });
                }
                let Some(target) = target else { continue };
                if Some(&target) != local.as_ref() {
                    if target.deleted {
                        if local.as_ref().is_some_and(|entry| !entry.deleted) {
                            actions.push(Action::DeleteLocal(path.clone()));
                        }
                    } else if same_content(local.as_ref(), Some(&target)) {
                        actions.push(Action::VerifyLocal(path.clone()));
                    } else {
                        actions.push(Action::Download(path.clone(), target.content_hash.clone()));
                    }
                }
                // Preserve the chosen revision, including its object/chunk layout.
                merged.entries.insert(path, target);
            }
            Ok((merged, actions, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(content: &str, revision: u64, origin: &str) -> ManifestEntry {
        ManifestEntry {
            content_hash: content.into(),
            size: 73,
            modified_ms: revision,
            deleted: false,
            origin: origin.into(),
            chunks: 3,
            object_key: Some(format!("object-{content}-{revision}")),
        }
    }

    fn deleted(revision: u64, origin: &str) -> ManifestEntry {
        ManifestEntry {
            content_hash: String::new(),
            size: 0,
            modified_ms: revision,
            deleted: true,
            origin: origin.into(),
            chunks: 0,
            object_key: None,
        }
    }

    fn manifest(entries: &[(&str, ManifestEntry)]) -> Manifest {
        Manifest {
            entries: entries
                .iter()
                .map(|(path, entry)| ((*path).into(), entry.clone()))
                .collect(),
        }
    }

    fn one(entry: ManifestEntry) -> Manifest {
        manifest(&[("file", entry)])
    }

    fn blocked(result: Result<(Manifest, Vec<Action>, usize)>, mode: SyncMode, path: &str) {
        assert!(
            matches!(result, Err(Error::SyncModeConflict { mode: actual_mode, path: actual_path })
            if actual_mode == mode && actual_path == path)
        );
    }

    #[test]
    fn mode_wire_contract_rejects_unknown_and_null_but_defaults_missing_field() {
        #[derive(Deserialize)]
        struct Saved {
            #[serde(default)]
            mode: SyncMode,
        }
        assert_eq!(
            serde_json::from_str::<Saved>("{}").unwrap().mode,
            SyncMode::SendReceive
        );
        for (mode, wire, publishes, receives) in [
            (SyncMode::SendReceive, "send_receive", true, true),
            (SyncMode::SendOnly, "send_only", true, false),
            (SyncMode::ReceiveOnly, "receive_only", false, true),
        ] {
            assert_eq!(serde_json::to_value(mode).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<SyncMode>(serde_json::json!(wire)).unwrap(),
                mode
            );
            assert_eq!((mode.publishes(), mode.receives()), (publishes, receives));
        }
        assert!(serde_json::from_str::<Saved>("{\"mode\":null}").is_err());
        assert!(serde_json::from_str::<Saved>("{\"mode\":\"future_mode\"}").is_err());
        assert!(serde_json::from_str::<Saved>("{\"mode\":7}").is_err());
    }

    #[test]
    fn bidirectional_preserves_legacy_conflict_decisions_and_layout() {
        let base = one(live("before", 10, "a"));
        let local = manifest(&[
            ("file", live("local", 30, "a")),
            ("new", live("new", 40, "a")),
        ]);
        let remote = manifest(&[
            ("file", live("remote", 50, "b")),
            ("other", deleted(60, "b")),
        ]);
        assert_eq!(
            plan_manifests(SyncMode::SendReceive, &base, &local, &remote, "a", 70).unwrap(),
            merge_manifests(&base, &local, &remote, "a", 70),
        );
    }

    #[test]
    fn send_only_local_add_edit_delete_publish_without_receiving() {
        let before = live("before", 10, "a");
        let base = manifest(&[("edit", before.clone()), ("remove", before)]);
        let local = manifest(&[
            ("edit", live("after", 20, "a")),
            ("new", live("new", 20, "a")),
        ]);
        let (merged, actions, _) =
            plan_manifests(SyncMode::SendOnly, &base, &local, &base, "a", 30).unwrap();
        assert_eq!(
            actions,
            vec![
                Action::Upload("edit".into()),
                Action::Upload("new".into()),
                Action::DeleteRemote("remove".into())
            ]
        );
        assert_eq!(merged.entries["edit"], local.entries["edit"]);
        assert_eq!(merged.entries["remove"], deleted(30, "a"));
    }

    #[test]
    fn send_only_blocks_remote_content_and_divergent_deletions_before_returning_a_plan() {
        let before = one(live("before", 10, "a"));
        let empty = Manifest::default();
        for (local, remote) in [
            (before.clone(), one(live("remote", 30, "b"))),
            (before.clone(), one(deleted(30, "b"))),
            (empty.clone(), one(live("remote", 50, "b"))),
        ] {
            blocked(
                plan_manifests(SyncMode::SendOnly, &before, &local, &remote, "a", 20),
                SyncMode::SendOnly,
                "file",
            );
        }
        let local = one(live("local", 50, "a"));
        let remote = one(deleted(30, "b"));
        let (_, actions, conflicts) =
            plan_manifests(SyncMode::SendOnly, &before, &local, &remote, "a", 60).unwrap();
        assert_eq!(actions, vec![Action::Upload("file".into())]);
        assert_eq!(conflicts, 1);
    }

    #[test]
    fn send_only_metadata_and_missing_tombstones_do_not_replace_local_content() {
        let old = live("same", 10, "a");
        let mut selected = live("same", 30, "b");
        selected.chunks = 9;
        let base = manifest(&[("file", old.clone())]);
        let remote = manifest(&[("file", selected.clone()), ("gone", deleted(40, "b"))]);
        let (merged, actions, _) =
            plan_manifests(SyncMode::SendOnly, &base, &base, &remote, "a", 50).unwrap();
        assert_eq!(merged.entries["file"], selected);
        assert_eq!(merged.entries["gone"], remote.entries["gone"]);
        assert_eq!(actions, vec![Action::VerifyLocal("file".into())]);
    }

    #[test]
    fn receive_only_downloads_remote_edits_and_deletions_without_publishing() {
        let base = manifest(&[
            ("edit", live("before", 10, "a")),
            ("remove", live("old", 10, "a")),
        ]);
        let remote = manifest(&[
            ("edit", live("after", 30, "b")),
            ("new", live("new", 30, "b")),
            ("remove", deleted(30, "b")),
        ]);
        let (merged, actions, conflicts) =
            plan_manifests(SyncMode::ReceiveOnly, &base, &base, &remote, "a", 40).unwrap();
        assert_eq!(merged, remote);
        assert_eq!(
            actions,
            vec![
                Action::Download("edit".into(), "after".into()),
                Action::Download("new".into(), "new".into()),
                Action::DeleteLocal("remove".into())
            ]
        );
        assert_eq!(conflicts, 0);
    }

    #[test]
    fn receive_only_preserves_base_against_stale_or_missing_remote_history() {
        let base = manifest(&[
            ("file", live("accepted", 50, "b")),
            ("gone", deleted(50, "b")),
        ]);
        let local = one(base.entries["file"].clone());
        for remote in [
            Manifest::default(),
            manifest(&[
                ("file", live("old", 10, "b")),
                ("gone", live("resurrect", 10, "b")),
            ]),
        ] {
            let (merged, actions, conflicts) =
                plan_manifests(SyncMode::ReceiveOnly, &base, &local, &remote, "a", 70).unwrap();
            assert_eq!(merged, base);
            assert!(actions.is_empty());
            assert_eq!(conflicts, 0);
        }
    }

    #[test]
    fn receive_only_blocks_local_edits_deletions_and_returned_old_bytes_revisions() {
        let base = one(live("accepted", 50, "b"));
        for (local, remote) in [
            (one(live("local", 70, "a")), one(live("remote", 60, "b"))),
            (one(live("accepted", 70, "a")), one(live("remote", 60, "b"))),
            (Manifest::default(), base.clone()),
            (one(live("old", 70, "a")), one(live("old", 10, "b"))),
            (one(live("local", 70, "a")), one(deleted(60, "b"))),
        ] {
            blocked(
                plan_manifests(SyncMode::ReceiveOnly, &base, &local, &remote, "a", 80),
                SyncMode::ReceiveOnly,
                "file",
            );
        }
        blocked(
            plan_manifests(
                SyncMode::ReceiveOnly,
                &Manifest::default(),
                &one(live("new-local", 70, "a")),
                &Manifest::default(),
                "a",
                80,
            ),
            SyncMode::ReceiveOnly,
            "file",
        );
    }

    #[test]
    fn receive_only_adopts_matching_content_layout_and_agreed_deletions() {
        let base = one(live("before", 10, "a"));
        let local = one(live("shared", 50, "a"));
        let mut target = live("shared", 40, "b");
        target.chunks = 13;
        let remote = one(target.clone());
        let (merged, actions, conflicts) =
            plan_manifests(SyncMode::ReceiveOnly, &base, &local, &remote, "a", 60).unwrap();
        assert_eq!(merged.entries["file"], target);
        assert_eq!(actions, vec![Action::VerifyLocal("file".into())]);
        assert_eq!(conflicts, 0);
        let remote = one(deleted(40, "b"));
        let (merged, actions, _) = plan_manifests(
            SyncMode::ReceiveOnly,
            &base,
            &Manifest::default(),
            &remote,
            "a",
            60,
        )
        .unwrap();
        assert_eq!(merged, remote);
        assert!(actions.is_empty());
    }

    #[test]
    fn matching_hash_with_different_size_is_not_matching_physical_content() {
        let base = one(live("same", 10, "a"));
        let mut remote_entry = live("same", 50, "b");
        remote_entry.size += 1;
        let remote = one(remote_entry);
        blocked(
            plan_manifests(SyncMode::SendOnly, &base, &base, &remote, "a", 60),
            SyncMode::SendOnly,
            "file",
        );
        let local = one(live("same", 30, "a"));
        blocked(
            plan_manifests(SyncMode::ReceiveOnly, &base, &local, &remote, "a", 60),
            SyncMode::ReceiveOnly,
            "file",
        );
    }

    #[test]
    fn later_direction_conflict_rejects_entire_plan_and_keeps_inputs_unchanged() {
        let base = manifest(&[("a", live("old-a", 10, "a")), ("z", live("old-z", 10, "a"))]);
        let local = manifest(&[
            ("a", base.entries["a"].clone()),
            ("z", live("local-z", 40, "a")),
        ]);
        let remote = manifest(&[
            ("a", live("new-a", 30, "b")),
            ("z", live("remote-z", 50, "b")),
        ]);
        let before = (base.clone(), local.clone(), remote.clone());
        blocked(
            plan_manifests(SyncMode::ReceiveOnly, &base, &local, &remote, "a", 60),
            SyncMode::ReceiveOnly,
            "z",
        );
        assert_eq!((base, local, remote), before);
    }
}
