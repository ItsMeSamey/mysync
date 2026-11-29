//! Local direction policy; Provider permissions remain authoritative.

use super::{
    Action, Error, Manifest, ManifestEntry, Result, manifest_rows, merge_manifests, newest_ref,
};
use serde::{Deserialize, Serialize};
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
            // The general merger retains every union key, including tombstones.
            // Its ordered output therefore preserves the first conflicting path.
            for (path, selected) in &plan.0.entries {
                if !same_content(Some(selected), local_scan.entries.get(path)) {
                    return Err(Error::SyncModeConflict {
                        mode,
                        path: path.clone(),
                    });
                }
            }
            // The physical-content guard excludes both Download and DeleteLocal;
            // VerifyLocal can still validate a selected metadata-only revision.
            Ok(plan)
        }
        SyncMode::ReceiveOnly => {
            let mut merged = Manifest::default();
            let mut actions = Vec::new();
            for (path, [baseline, scanned, remote_entry]) in manifest_rows(base, local_scan, remote)
            {
                let deletion = baseline
                    .filter(|entry| scanned.is_none() && !entry.deleted)
                    .map(|entry| ManifestEntry {
                        content_hash: String::new(),
                        size: 0,
                        modified_ms: now.max(entry.modified_ms.saturating_add(1)),
                        deleted: true,
                        origin: local_origin.into(),
                        chunks: 0,
                        object_key: None,
                    });
                let local = scanned
                    .or(deletion.as_ref())
                    .or(baseline.filter(|entry| entry.deleted));
                let target = newest_ref(remote_entry, baseline);
                // Check even absent targets: a local-only live path must still conflict.
                if local != baseline && !same_content(local, target) {
                    return Err(Error::SyncModeConflict {
                        mode,
                        path: path.clone(),
                    });
                }
                let Some(target) = target else { continue };
                if Some(target) != local {
                    if target.deleted {
                        if local.is_some_and(|entry| !entry.deleted) {
                            actions.push(Action::DeleteLocal(path.clone()));
                        }
                    } else if same_content(local, Some(target)) {
                        actions.push(Action::VerifyLocal(path.clone()));
                    } else {
                        actions.push(Action::Download(path.clone(), target.content_hash.clone()));
                    }
                }
                // Preserve the chosen revision, including its object/chunk layout.
                merged.entries.insert(path.clone(), target.clone());
            }
            Ok((merged, actions, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::newest;
    use std::collections::BTreeSet;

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

    type Plan = (Manifest, Vec<Action>, usize);

    fn outcome(result: Result<Plan>) -> std::result::Result<Plan, (SyncMode, String)> {
        match result {
            Ok(plan) => Ok(plan),
            Err(Error::SyncModeConflict { mode, path }) => Err((mode, path)),
            Err(error) => panic!("unexpected planning error: {error}"),
        }
    }

    #[test]
    fn borrowed_directional_plans_match_legacy_cross_product() {
        let original = live("same", 10, "a");
        let mut values = vec![None, Some(original.clone())];
        for field in 0..11 {
            let mut value = original.clone();
            match field {
                0 => value.modified_ms = 9,
                1 => value.modified_ms = 11,
                2 => value.origin = "b".into(),
                3 => value.content_hash = "z".into(),
                4 => value.deleted = true,
                5 => value.size += 1,
                6 => value.chunks += 1,
                7 => value.object_key = None,
                8 => value.object_key = Some("z-layout".into()),
                9 => value.modified_ms = u64::MAX - 1,
                10 => value.modified_ms = u64::MAX,
                _ => unreachable!(),
            }
            values.push(Some(value));
        }
        values.push(Some(deleted(10, "b")));
        let manifests: Vec<Manifest> = values
            .into_iter()
            .map(|value| Manifest {
                entries: value
                    .map(|value| ("file".into(), value))
                    .into_iter()
                    .collect(),
            })
            .collect();
        for (b, base) in manifests.iter().enumerate() {
            for (l, local) in manifests.iter().enumerate() {
                for (r, remote) in manifests.iter().enumerate() {
                    let keys = legacy_paths(base, local, remote);
                    for now in [0, 10, u64::MAX] {
                        let merged = merge_manifests(base, local, remote, "a", now).0;
                        assert_eq!(
                            merged.entries.keys().cloned().collect::<BTreeSet<_>>(),
                            keys
                        );
                        for mode in [
                            SyncMode::SendReceive,
                            SyncMode::SendOnly,
                            SyncMode::ReceiveOnly,
                        ] {
                            assert_eq!(
                                outcome(plan_manifests(mode, base, local, remote, "a", now)),
                                outcome(legacy_plan_manifests(mode, base, local, remote, "a", now)),
                                "mode={mode:?} base={b} local={l} remote={r} now={now}",
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn borrowed_directional_plans_keep_union_coverage_and_first_conflict() {
        let value = live("same", 10, "a");
        let base = manifest(&[
            ("b", value.clone()),
            ("m", value.clone()),
            ("x", value.clone()),
        ]);
        let local = manifest(&[
            ("a", value.clone()),
            ("m", value.clone()),
            ("x", value.clone()),
            ("雪", value.clone()),
        ]);
        let remote = manifest(&[
            ("c", value.clone()),
            ("m", value.clone()),
            ("y", value.clone()),
            ("é", value.clone()),
        ]);
        let merged = merge_manifests(&base, &local, &remote, "a", 40).0;
        assert_eq!(
            merged
                .entries
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a", "b", "c", "m", "x", "y", "é", "雪"]
        );
        assert_eq!(merged.entries["b"], deleted(40, "a"));
        for mode in [SyncMode::SendOnly, SyncMode::ReceiveOnly] {
            assert_eq!(
                outcome(plan_manifests(mode, &base, &local, &remote, "a", 40)),
                outcome(legacy_plan_manifests(mode, &base, &local, &remote, "a", 40))
            );
            for (bad_keys, first) in [
                (&["z", "m"][..], "m"),
                (&["z"][..], "z"),
                (&["z", "b"][..], "b"),
            ] {
                let base = manifest(&[
                    ("a", value.clone()),
                    ("m", value.clone()),
                    ("z", value.clone()),
                ]);
                let mut local = base.clone();
                let mut remote = base.clone();
                // An allowed earlier action must not escape a later conflict.
                let (allowed, blocked_side) = if mode == SyncMode::SendOnly {
                    (&mut local, &mut remote)
                } else {
                    (&mut remote, &mut local)
                };
                allowed.entries.insert("a".into(), live("allowed", 20, "a"));
                for path in bad_keys {
                    blocked_side
                        .entries
                        .insert((*path).into(), live("blocked", 30, "b"));
                }
                let before = (base.clone(), local.clone(), remote.clone());
                let expected = Err((mode, first.to_owned()));
                assert_eq!(
                    outcome(legacy_plan_manifests(mode, &base, &local, &remote, "a", 40)),
                    expected
                );
                assert_eq!(
                    outcome(plan_manifests(mode, &base, &local, &remote, "a", 40)),
                    expected
                );
                assert_eq!((base, local, remote), before);
            }
        }
    }

    #[cfg(all(target_os = "linux", not(debug_assertions)))]
    #[test]
    #[ignore = "run one R74_PLANNER=legacy|candidate selection per fresh release process"]
    fn directional_planner_workload() {
        use crate::{CHUNK_SIZE, LEGACY_CHUNK_SIZE, chunk_count, validate_manifest};

        fn workload_entry(hash: &str, revision: u64, origin: &str) -> ManifestEntry {
            let size = (CHUNK_SIZE + 73) as u64;
            ManifestEntry {
                content_hash: hash.into(),
                size,
                modified_ms: revision,
                deleted: false,
                origin: origin.into(),
                chunks: chunk_count(size, CHUNK_SIZE as u64).unwrap(),
                object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
            }
        }

        type Planner = fn(SyncMode, &Manifest, &Manifest, &Manifest, &str, u64) -> Result<Plan>;
        let selection = std::env::var("R74_PLANNER").expect("set R74_PLANNER=legacy|candidate");
        let plan: Planner = match selection.as_str() {
            "legacy" => legacy_plan_manifests,
            "candidate" => plan_manifests,
            _ => panic!("R74_PLANNER must be legacy or candidate"),
        };
        let mode_name = std::env::var("R74_MODE").expect("set R74_MODE=send|receive");
        let mode = match mode_name.as_str() {
            "send" => SyncMode::SendOnly,
            "receive" => SyncMode::ReceiveOnly,
            _ => panic!("R74_MODE must be send or receive"),
        };
        let count: usize = std::env::var("R74_ENTRIES")
            .unwrap_or_else(|_| "32000".into())
            .parse()
            .unwrap();
        assert!(count > 0);
        let case = std::env::var("R74_CASE").unwrap_or_else(|_| "unchanged".into());
        let blocked_index = match case.as_str() {
            "unchanged" | "sparse_allowed" => None,
            "early_blocked" => Some(0),
            "late_blocked" => Some(count - 1),
            _ => {
                panic!("R74_CASE must be unchanged, sparse_allowed, early_blocked or late_blocked")
            }
        };
        let path_for = |index| format!("files/item-{index:012}.txt");
        let base = Manifest {
            entries: (0..count)
                .map(|index| (path_for(index), workload_entry(&"a".repeat(64), 10, "a")))
                .collect(),
        };
        let mut local = base.clone();
        let mut remote = base.clone();
        if case == "sparse_allowed" {
            for index in 0..count {
                let path = path_for(index);
                match index % 64 {
                    1 => {
                        let changed = if mode == SyncMode::SendOnly {
                            &mut local
                        } else {
                            &mut remote
                        };
                        changed
                            .entries
                            .insert(path, workload_entry(&"b".repeat(64), 20, "a"));
                    }
                    2 if mode == SyncMode::SendOnly => {
                        local.entries.remove(&path);
                    }
                    2 => {
                        remote.entries.insert(path, deleted(30, "b"));
                    }
                    3 => {
                        let mut metadata = workload_entry(&"a".repeat(64), 30, "b");
                        metadata.object_key =
                            Some(format!("{}-{LEGACY_CHUNK_SIZE}", metadata.content_hash));
                        metadata.chunks = chunk_count(metadata.size, LEGACY_CHUNK_SIZE).unwrap();
                        remote.entries.insert(path, metadata);
                    }
                    4 => {
                        local
                            .entries
                            .insert(path.clone(), workload_entry(&"b".repeat(64), 20, "a"));
                        remote
                            .entries
                            .insert(path, workload_entry(&"b".repeat(64), 20, "a"));
                    }
                    _ => {}
                }
            }
        }
        if let Some(index) = blocked_index {
            let changed = if mode == SyncMode::SendOnly {
                &mut remote
            } else {
                &mut local
            };
            changed
                .entries
                .insert(path_for(index), workload_entry(&"c".repeat(64), 30, "b"));
        }
        for manifest in [&base, &local, &remote] {
            validate_manifest(manifest).unwrap();
        }
        fn cpu_ticks() -> u64 {
            let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
            let fields: Vec<_> = stat
                .rsplit_once(") ")
                .unwrap()
                .1
                .split_whitespace()
                .collect();
            fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
        }
        // Both selections share setup; exactly one planner runs in this process.
        let before_cpu = cpu_ticks();
        let start = std::time::Instant::now();
        let result = plan(mode, &base, &local, &remote, "a", 40);
        let elapsed = start.elapsed();
        let cpu = cpu_ticks() - before_cpu;
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let hwm = status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))
            .unwrap();
        // Exact validation is outside timing, without a second planner/output tree.
        let summary = if let Some(index) = blocked_index {
            let path = path_for(index);
            blocked(result, mode, &path);
            format!("blocked path={path}")
        } else {
            let (merged, actions, conflicts) = result.unwrap();
            validate_manifest(&merged).unwrap();
            assert_eq!(merged.entries.len(), count);
            assert_eq!(conflicts, 0);
            let local_deletion = deleted(40, "a");
            let mut actual_actions = actions.iter();
            for (index, (path, value)) in merged.entries.iter().enumerate() {
                assert_eq!(path, &path_for(index));
                let slot = if case == "sparse_allowed" {
                    index % 64
                } else {
                    0
                };
                let expected = match slot {
                    1 if mode == SyncMode::SendOnly => &local.entries[path],
                    2 if mode == SyncMode::SendOnly => &local_deletion,
                    1..=4 => &remote.entries[path],
                    _ => &base.entries[path],
                };
                assert_eq!(value, expected, "{path}");
                let action = match slot {
                    1 if mode == SyncMode::SendOnly => Some(Action::Upload(path.clone())),
                    1 => Some(Action::Download(
                        path.clone(),
                        expected.content_hash.clone(),
                    )),
                    2 if mode == SyncMode::SendOnly => Some(Action::DeleteRemote(path.clone())),
                    2 => Some(Action::DeleteLocal(path.clone())),
                    3 => Some(Action::VerifyLocal(path.clone())),
                    _ => None,
                };
                if let Some(action) = action {
                    assert_eq!(actual_actions.next(), Some(&action), "{path}");
                }
            }
            assert!(actual_actions.next().is_none());
            format!("ok actions={} conflicts={conflicts}", actions.len())
        };
        println!(
            "planner={selection} mode={mode_name} case={case} entries={count} result={summary} plan_us={} cpu_ticks={cpu} {hwm}",
            elapsed.as_micros()
        );
    }

    // Frozen pre-R74 directional logic; merge_manifests is current on both sides.
    fn legacy_same_content(left: Option<&ManifestEntry>, right: Option<&ManifestEntry>) -> bool {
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

    fn legacy_paths(base: &Manifest, local: &Manifest, remote: &Manifest) -> BTreeSet<String> {
        base.entries
            .keys()
            .chain(local.entries.keys())
            .chain(remote.entries.keys())
            .cloned()
            .collect()
    }

    // Match legacy merge normalization: missing live baseline paths are observed
    // deletions; missing tombstones retain their accepted revision.
    fn legacy_normalized_local(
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
    fn legacy_plan_manifests(
        mode: SyncMode,
        base: &Manifest,
        local_scan: &Manifest,
        remote: &Manifest,
        local_origin: &str,
        now: u64,
    ) -> Result<(Manifest, Vec<Action>, usize)> {
        match mode {
            SyncMode::SendReceive => {
                Ok(merge_manifests(base, local_scan, remote, local_origin, now))
            }
            SyncMode::SendOnly => {
                let plan = merge_manifests(base, local_scan, remote, local_origin, now);
                for path in legacy_paths(base, local_scan, remote) {
                    if !legacy_same_content(
                        plan.0.entries.get(&path),
                        local_scan.entries.get(&path),
                    ) {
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
                for path in legacy_paths(base, local_scan, remote) {
                    let baseline = base.entries.get(&path);
                    let local = legacy_normalized_local(
                        baseline,
                        local_scan.entries.get(&path),
                        local_origin,
                        now,
                    );
                    let target = newest(remote.entries.get(&path).cloned(), baseline.cloned());
                    if local.as_ref() != baseline
                        && !legacy_same_content(local.as_ref(), target.as_ref())
                    {
                        return Err(Error::SyncModeConflict { mode, path });
                    }
                    let Some(target) = target else { continue };
                    if Some(&target) != local.as_ref() {
                        if target.deleted {
                            if local.as_ref().is_some_and(|entry| !entry.deleted) {
                                actions.push(Action::DeleteLocal(path.clone()));
                            }
                        } else if legacy_same_content(local.as_ref(), Some(&target)) {
                            actions.push(Action::VerifyLocal(path.clone()));
                        } else {
                            actions
                                .push(Action::Download(path.clone(), target.content_hash.clone()));
                        }
                    }
                    // Preserve the chosen revision, including its object/chunk layout.
                    merged.entries.insert(path, target);
                }
                Ok((merged, actions, 0))
            }
        }
    }
}
