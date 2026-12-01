use super::*;

const SET: &str = "0123456789abcdef0123456789abcdef";
const PATH: &str = "a.txt";

struct Fixture {
    root: Dir,
    state: Dir,
    snapshots: Dir,
    _owned: tempfile::TempDir,
}

impl Fixture {
    fn new(paths: &[&str]) -> Self {
        let owned = tempfile::tempdir().unwrap();
        let canonical = owned.path().canonicalize().unwrap();
        let root = storage::directory(&canonical.join("root"), true).unwrap();
        let state = storage::directory(&canonical.join("state"), true).unwrap();
        let snapshots = storage::directory(&canonical.join("snapshots"), true).unwrap();
        for path in paths {
            storage::atomic_write(&root, path, b"abc").unwrap();
        }
        Self {
            root,
            state,
            snapshots,
            _owned: owned,
        }
    }

    fn scan(&self) -> Manifest {
        let mut raw = scan_directory(&self.root, "b").unwrap();
        for entry in raw.entries.values_mut() {
            assert_eq!(entry.content_hash, digest(b"abc"));
            assert_eq!(entry.size, 3);
            // Keep actual scanned content/layout; model a deterministic old mtime.
            entry.modified_ms = 5;
        }
        validate_manifest(&raw).unwrap();
        raw
    }
}

fn baseline(raw: &Manifest, size: u64, revision: u64) -> Manifest {
    let mut saved = raw.clone();
    for entry in saved.entries.values_mut() {
        entry.size = size;
        entry.modified_ms = revision;
        entry.origin = "a".into();
    }
    // Both three and four bytes fit the scanned one-chunk layout. The stored
    // size discrepancy is structurally valid, without inventing a hash collision.
    validate_manifest(&saved).unwrap();
    saved
}

#[test]
fn size_mismatch_preserves_scanned_content_and_retry_intent_across_modes() {
    for mode in [
        SyncMode::SendReceive,
        SyncMode::SendOnly,
        SyncMode::ReceiveOnly,
    ] {
        for remote_has_saved_entry in [true, false] {
            let fixture = Fixture::new(&[PATH]);
            let raw = fixture.scan();
            let saved = baseline(&raw, 4, 10);
            let saved_name = format!("{SET}.json");
            storage::atomic_write(
                &fixture.state,
                &saved_name,
                &serde_json::to_vec(&saved).unwrap(),
            )
            .unwrap();
            let loaded: Manifest = serde_json::from_slice(
                &storage::read_optional(&fixture.state, &saved_name)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(loaded, saved);
            validate_manifest(&loaded).unwrap();
            let remote = if remote_has_saved_entry {
                saved.clone()
            } else {
                Manifest::default()
            };
            let mut expected = raw.clone();
            expected.entries.get_mut(PATH).unwrap().modified_ms = 11;

            // Reopen after an unfinished attempt: observation is durable, while
            // the accepted baseline still contains the inconsistent old size.
            for (attempt, now) in [20, 40].into_iter().enumerate() {
                let mut progress =
                    applied::Progress::open(&fixture.state, SET, &fixture.root, &loaded).unwrap();
                progress.recover(&fixture.root).unwrap();
                assert_eq!(progress.has_observation(PATH), attempt != 0);
                let base = progress.overlay(&loaded);
                assert_eq!(&*base, &loaded);
                let mut raw = fixture.scan();
                if attempt != 0 {
                    // Equal bytes with a later observed mtime must still reuse
                    // the first attempt's durable revision after normalization.
                    raw.entries.get_mut(PATH).unwrap().modified_ms = 30;
                }
                let retained_raw = progress.raw_observations(&raw, &base);
                if attempt == 0 {
                    assert!(retained_raw.entries.is_empty());
                } else {
                    assert_eq!(retained_raw, raw);
                }
                let mut local = raw;
                preserve_unchanged_metadata(&mut local, &base).unwrap();
                let mut normalized = expected.clone();
                if attempt != 0 {
                    normalized.entries.get_mut(PATH).unwrap().modified_ms = 30;
                }
                assert_eq!(
                    local, normalized,
                    "{mode:?}, saved remote={remote_has_saved_entry}"
                );
                progress
                    .observe(&mut local, &retained_raw, &base, "b", now)
                    .unwrap();
                assert_eq!(local, expected);
                assert!(progress.has_observation(PATH));

                let plan = plan_manifests(mode, &base, &local, &remote, "b", now);
                if mode.publishes() {
                    let (mut merged, actions, conflicts) = plan.unwrap();
                    assert_eq!(merged, expected);
                    assert_eq!(actions, [Action::Upload(PATH.into())]);
                    assert_eq!(conflicts, 0);
                    apply_upload_layouts(&mut merged, &remote).unwrap();
                    assert_eq!(merged, expected);
                    let mut snapshot = FileVerification::default()
                        .verified_snapshot(
                            &fixture.root,
                            PATH,
                            &merged.entries[PATH],
                            &fixture.snapshots,
                        )
                        .unwrap();
                    let mut bytes = Vec::new();
                    snapshot
                        .file
                        .as_mut()
                        .unwrap()
                        .read_to_end(&mut bytes)
                        .unwrap();
                    assert_eq!(bytes, b"abc");
                } else {
                    assert!(matches!(
                        plan,
                        Err(Error::SyncModeConflict {
                            mode: SyncMode::ReceiveOnly,
                            path,
                        }) if path == PATH
                    ));
                }
                drop(progress);
                assert_eq!(
                    storage::read_optional(&fixture.state, &saved_name)
                        .unwrap()
                        .unwrap(),
                    serde_json::to_vec(&saved).unwrap()
                );
            }

            if mode.publishes() {
                // Complete the local checkpoint after the modeled publication.
                // Reopen against the actual corrected saved bytes, not the old
                // inconsistent predecessor retained by the retry cases above.
                let mut progress =
                    applied::Progress::open(&fixture.state, SET, &fixture.root, &loaded).unwrap();
                progress.recover(&fixture.root).unwrap();
                progress.finish(&expected).unwrap();
                storage::atomic_write(
                    &fixture.state,
                    &saved_name,
                    &serde_json::to_vec(&expected).unwrap(),
                )
                .unwrap();
                progress.clear().unwrap();
                drop(progress);
                let journal_name = format!("applied-{SET}.json");
                assert!(
                    storage::read_optional(&fixture.state, &journal_name)
                        .unwrap()
                        .is_none()
                );
                let corrected: Manifest = serde_json::from_slice(
                    &storage::read_optional(&fixture.state, &saved_name)
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                validate_manifest(&corrected).unwrap();
                assert_eq!(corrected, expected);
                let mut progress =
                    applied::Progress::open(&fixture.state, SET, &fixture.root, &corrected)
                        .unwrap();
                progress.recover(&fixture.root).unwrap();
                let base = progress.overlay(&corrected);
                let mut local = fixture.scan();
                let retained_raw = progress.raw_observations(&local, &base);
                assert!(retained_raw.entries.is_empty());
                preserve_unchanged_metadata(&mut local, &base).unwrap();
                progress
                    .observe(&mut local, &retained_raw, &base, "b", 60)
                    .unwrap();
                assert_eq!(local, expected);
                assert!(!progress.has_observation(PATH));
                let (merged, actions, conflicts) =
                    plan_manifests(mode, &base, &local, &expected, "b", 60).unwrap();
                assert_eq!(merged, expected);
                assert!(actions.is_empty());
                assert_eq!(conflicts, 0);
                assert!(
                    storage::read_optional(&fixture.state, &journal_name)
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}

#[test]
fn equal_hash_and_size_reuse_complete_metadata_at_max_revision() {
    let fixture = Fixture::new(&[PATH]);
    let raw = fixture.scan();
    let mut saved = baseline(&raw, 3, i64::MAX as u64);
    let entry = saved.entries.get_mut(PATH).unwrap();
    entry.object_key = Some(format!("{}-{CHUNK_SIZE}", entry.content_hash));
    validate_manifest(&saved).unwrap();
    assert_ne!(raw.entries[PATH].object_key, saved.entries[PATH].object_key);

    let mut progress = applied::Progress::open(&fixture.state, SET, &fixture.root, &saved).unwrap();
    let retained_raw = progress.raw_observations(&raw, &saved);
    let mut local = raw;
    preserve_unchanged_metadata(&mut local, &saved).unwrap();
    assert_eq!(local, saved);
    progress
        .observe(&mut local, &retained_raw, &saved, "b", 40)
        .unwrap();
    assert_eq!(local, saved);
    assert!(!progress.has_observation(PATH));
    for mode in [
        SyncMode::SendReceive,
        SyncMode::SendOnly,
        SyncMode::ReceiveOnly,
    ] {
        let (merged, actions, conflicts) =
            plan_manifests(mode, &saved, &local, &saved, "b", 40).unwrap();
        assert_eq!(merged, saved);
        assert!(actions.is_empty());
        assert_eq!(conflicts, 0);
    }
}

#[test]
fn size_mismatch_overflow_reports_first_path_without_changing_rows() {
    let fixture = Fixture::new(&["z.txt", PATH]);
    let raw = fixture.scan();
    let saved = baseline(&raw, 4, i64::MAX as u64);
    let mut local = raw.clone();
    let error = preserve_unchanged_metadata(&mut local, &saved).unwrap_err();
    assert!(matches!(
        error,
        Error::Centeral(message) if message == "timestamp cannot advance for a.txt"
    ));
    assert_eq!(local, raw);
}

#[test]
fn size_mismatch_overflow_keeps_successful_prefix_and_untouched_suffix() {
    let fixture = Fixture::new(&["z.txt", "m.txt", PATH]);
    let raw = fixture.scan();
    let mut saved = baseline(&raw, 4, 10);
    saved.entries.get_mut("m.txt").unwrap().modified_ms = i64::MAX as u64;
    validate_manifest(&saved).unwrap();
    let mut local = raw.clone();
    let error = preserve_unchanged_metadata(&mut local, &saved).unwrap_err();
    assert!(matches!(
        error,
        Error::Centeral(message) if message == "timestamp cannot advance for m.txt"
    ));
    let mut expected = raw;
    expected.entries.get_mut(PATH).unwrap().modified_ms = 11;
    assert_eq!(local, expected);
}

// Frozen R128 body from lib.rs SHA256
// 9a791128577883841e64e918585e194b4030b5ca23413f702743a3834a041f19.
// Only the function name differs from that accepted source.
fn frozen_r128_normalize(local: &mut Manifest, baseline: &Manifest) -> Result<()> {
    for (path, entry) in &mut local.entries {
        if let Some(previous) = baseline.entries.get(path) {
            if !previous.deleted
                && previous.content_hash == entry.content_hash
                && previous.size == entry.size
            {
                *entry = previous.clone();
            } else {
                let next = previous
                    .modified_ms
                    .checked_add(1)
                    .filter(|time| *time <= i64::MAX as u64)
                    .ok_or_else(|| {
                        Error::Centeral(format!("timestamp cannot advance for {path}"))
                    })?;
                entry.modified_ms = entry.modified_ms.max(next);
            }
        }
    }
    Ok(())
}

fn enlarge_metadata_buffers(entry: &mut ManifestEntry) {
    for value in [&mut entry.content_hash, &mut entry.origin]
        .into_iter()
        .chain(entry.object_key.iter_mut())
    {
        value.reserve_exact(256);
        assert!(value.capacity() > value.len());
    }
}

fn metadata_string_capacity(entry: &ManifestEntry) -> usize {
    entry.content_hash.capacity()
        + entry.origin.capacity()
        + entry.object_key.as_ref().map_or(0, String::capacity)
}

fn assert_normalization_matches(actual: &Manifest, expected: &Manifest) {
    assert_eq!(actual, expected);
    assert_eq!(
        serde_json::to_vec(actual).unwrap(),
        serde_json::to_vec(expected).unwrap()
    );
    for (path, entry) in &actual.entries {
        assert!(
            metadata_string_capacity(entry) <= metadata_string_capacity(&expected.entries[path]),
            "normalization retained more string capacity than R128 at {path}"
        );
    }
}

#[test]
fn metadata_copy_matches_r128_layouts_origins_and_capacity_bounds() {
    let fixture = Fixture::new(&[]);
    let bytes = vec![7u8; 32769];
    storage::atomic_write(&fixture.root, PATH, &bytes).unwrap();
    for (local_origin_length, saved_origin_length) in [(1, 1), (32, 32), (1, 128), (128, 1)] {
        let raw = scan_directory(&fixture.root, &"b".repeat(local_origin_length)).unwrap();
        assert_eq!(raw.entries[PATH].content_hash, digest(&bytes));
        assert_eq!(raw.entries[PATH].size, 32769);
        assert_eq!(raw.entries[PATH].chunks, 1);
        for saved_chunk_size in [None, Some(CHUNK_SIZE), Some(FILE_CHUNK_SIZE)] {
            for local_legacy_layout in [false, true] {
                for oversized in [false, true] {
                    let mut saved = raw.clone();
                    let entry = saved.entries.get_mut(PATH).unwrap();
                    entry.modified_ms = 10;
                    entry.origin = "a".repeat(saved_origin_length);
                    entry.object_key =
                        saved_chunk_size.map(|size| format!("{}-{size}", entry.content_hash));
                    entry.chunks = if saved_chunk_size == Some(CHUNK_SIZE) {
                        2
                    } else {
                        1
                    };
                    if oversized {
                        enlarge_metadata_buffers(entry);
                    }
                    validate_manifest(&saved).unwrap();
                    let make_local = || {
                        let mut local = raw.clone();
                        let entry = local.entries.get_mut(PATH).unwrap();
                        entry.modified_ms = 5;
                        if local_legacy_layout {
                            // Also cover None -> Some/None using the same real
                            // scanned bytes in a valid legacy one-chunk layout.
                            entry.object_key = None;
                        }
                        if oversized {
                            // Inflate each input after cloning: cloning an
                            // inflated fixture would erase the capacity control.
                            enlarge_metadata_buffers(entry);
                        }
                        validate_manifest(&local).unwrap();
                        local
                    };
                    let mut actual = make_local();
                    let mut expected = make_local();
                    assert_eq!(
                        metadata_string_capacity(&actual.entries[PATH]),
                        metadata_string_capacity(&expected.entries[PATH])
                    );
                    frozen_r128_normalize(&mut expected, &saved).unwrap();
                    preserve_unchanged_metadata(&mut actual, &saved).unwrap();
                    assert_eq!(actual, saved);
                    validate_manifest(&actual).unwrap();
                    assert_normalization_matches(&actual, &expected);
                }
            }
        }
    }
}

#[test]
fn metadata_copy_matches_r128_mixed_rows_and_overflow_prefix() {
    let fixture = Fixture::new(&[
        "a-healthy",
        "b-changed",
        "c-size",
        "d-new",
        "e-recreated",
        "m-overflow",
        "n-overflow",
        "z-later",
    ]);
    let raw = fixture.scan();
    for overflow in [false, true] {
        let mut saved = baseline(&raw, 3, 10);
        saved.entries.get_mut("a-healthy").unwrap().object_key = None;
        let changed = saved.entries.get_mut("b-changed").unwrap();
        changed.content_hash = digest(b"old");
        changed.object_key = Some(format!("{}-{FILE_CHUNK_SIZE}", changed.content_hash));
        saved.entries.get_mut("c-size").unwrap().size = 4;
        saved.entries.remove("d-new");
        let deleted = saved.entries.get_mut("e-recreated").unwrap();
        deleted.content_hash.clear();
        deleted.size = 0;
        deleted.deleted = true;
        deleted.chunks = 0;
        deleted.object_key = None;
        saved
            .entries
            .insert("f-absent-local".into(), saved.entries["a-healthy"].clone());
        for path in ["m-overflow", "n-overflow"] {
            let entry = saved.entries.get_mut(path).unwrap();
            entry.size = 4;
            if overflow {
                entry.modified_ms = i64::MAX as u64;
            }
        }
        saved.entries.get_mut("z-later").unwrap().object_key = None;
        for entry in saved.entries.values_mut() {
            enlarge_metadata_buffers(entry);
        }
        validate_manifest(&saved).unwrap();
        let mut actual = raw.clone();
        let mut expected = raw.clone();
        for local in [&mut actual, &mut expected] {
            for entry in local.entries.values_mut() {
                enlarge_metadata_buffers(entry);
            }
        }
        let expected_result =
            frozen_r128_normalize(&mut expected, &saved).map_err(|error| error.to_string());
        let actual_result =
            preserve_unchanged_metadata(&mut actual, &saved).map_err(|error| error.to_string());
        assert_eq!(actual_result, expected_result);
        assert_normalization_matches(&actual, &expected);
        validate_manifest(&actual).unwrap();
        assert_eq!(actual.entries["a-healthy"], saved.entries["a-healthy"]);
        for path in ["b-changed", "c-size", "e-recreated"] {
            let mut changed = raw.entries[path].clone();
            changed.modified_ms = 11;
            assert_eq!(actual.entries[path], changed);
        }
        assert_eq!(actual.entries["d-new"], raw.entries["d-new"]);
        assert!(!actual.entries.contains_key("f-absent-local"));
        if overflow {
            assert_eq!(
                actual_result,
                Err(
                    "Centeral rejected the operation: timestamp cannot advance for m-overflow"
                        .into()
                )
            );
            for path in ["m-overflow", "n-overflow", "z-later"] {
                assert_eq!(actual.entries[path], raw.entries[path]);
                assert_eq!(
                    metadata_string_capacity(&actual.entries[path]),
                    metadata_string_capacity(&expected.entries[path])
                );
            }
        } else {
            actual_result.unwrap();
            for path in ["m-overflow", "n-overflow"] {
                let mut changed = raw.entries[path].clone();
                changed.modified_ms = 11;
                assert_eq!(actual.entries[path], changed);
            }
            assert_eq!(actual.entries["z-later"], saved.entries["z-later"]);
        }
    }
}

// Append to metadata_normalization_tests; reuse its owned scan fixture and
// frozen R128 oracle. All synthetic paths carry metadata from a real abc scan.
fn ordered_metadata_manifest(paths: &[String], seed: &ManifestEntry) -> Manifest {
    Manifest {
        entries: paths
            .iter()
            .map(|path| (path.clone(), seed.clone()))
            .collect(),
    }
}

#[test]
fn metadata_ordered_matching_matches_r128_thresholds_and_shapes() {
    let fixture = Fixture::new(&[PATH]);
    let scanned = fixture.scan();
    let seed = &scanned.entries[PATH];
    let keys = |count: usize, stride: usize, offset: usize| -> Vec<String> {
        (0..count)
            .map(|index| format!("files/item-{:08}.bin", index * stride + offset))
            .collect()
    };
    let mut shapes = Vec::new();
    for count in [63, 64] {
        let local = keys(count, 1, 0);
        shapes.push(("equal", local.clone(), local.clone()));
        shapes.push(("baseline larger", local.clone(), keys(count + 17, 1, 0)));
        shapes.push(("baseline smaller", local.clone(), keys(4, 1, count - 4)));
        shapes.push(("interleaved", keys(count, 2, 0), keys(count, 3, 0)));
        shapes.push((
            "all baseline before",
            local.clone(),
            (0..count)
                .map(|index| format!("before-{index:08}"))
                .collect(),
        ));
        shapes.push((
            "all baseline after",
            local,
            (0..count)
                .map(|index| format!("z-after-{index:08}"))
                .collect(),
        ));
    }
    shapes.push((
        "small scan large baseline",
        keys(3, 1, 254),
        keys(257, 1, 0),
    ));
    shapes.push(("empty baseline", keys(64, 1, 0), Vec::new()));
    shapes.push(("empty local", Vec::new(), keys(64, 1, 0)));
    shapes.push(("both empty", Vec::new(), Vec::new()));
    for (shape, local_paths, saved_paths) in shapes {
        let raw = ordered_metadata_manifest(&local_paths, seed);
        let mut saved = baseline(&ordered_metadata_manifest(&saved_paths, seed), 3, 10);
        for entry in saved.entries.values_mut() {
            entry.object_key = None;
        }
        validate_manifest(&raw).unwrap();
        validate_manifest(&saved).unwrap();
        let mut expected = raw.clone();
        let mut actual = raw.clone();
        frozen_r128_normalize(&mut expected, &saved).unwrap();
        preserve_unchanged_metadata(&mut actual, &saved).unwrap();
        assert_normalization_matches(&actual, &expected);
        for (path, entry) in &actual.entries {
            assert_eq!(
                entry,
                saved.entries.get(path).unwrap_or(&raw.entries[path]),
                "{shape}: {path}"
            );
        }
        validate_manifest(&actual).unwrap();
    }
}

#[test]
fn metadata_ordered_matching_uses_raw_string_keys() {
    let fixture = Fixture::new(&[PATH]);
    let scanned = fixture.scan();
    let differently_spelled = [
        ("Case.txt", "case.txt"),
        ("e\u{301}.txt", "é.txt"),
        ("Σ.txt", "σ.txt"),
    ];
    for count in [63, 64] {
        let common: Vec<String> = (0..count - differently_spelled.len())
            .map(|index| format!("files/shared-{index:08}.bin"))
            .collect();
        let mut local_paths = common.clone();
        let mut saved_paths = common;
        for (local, saved) in differently_spelled {
            assert_ne!(local, saved);
            assert_eq!(portable_identity(local), portable_identity(saved));
            local_paths.push(local.into());
            saved_paths.push(saved.into());
        }
        saved_paths.reverse();
        let raw = ordered_metadata_manifest(&local_paths, &scanned.entries[PATH]);
        let mut saved = baseline(
            &ordered_metadata_manifest(&saved_paths, &scanned.entries[PATH]),
            3,
            10,
        );
        for entry in saved.entries.values_mut() {
            entry.object_key = None;
        }
        validate_manifest(&raw).unwrap();
        validate_manifest(&saved).unwrap();
        let mut expected = raw.clone();
        let mut actual = raw.clone();
        frozen_r128_normalize(&mut expected, &saved).unwrap();
        preserve_unchanged_metadata(&mut actual, &saved).unwrap();
        assert_normalization_matches(&actual, &expected);
        for (local, saved_spelling) in differently_spelled {
            assert_eq!(actual.entries[local], raw.entries[local]);
            assert!(!actual.entries.contains_key(saved_spelling));
        }
        assert_eq!(
            actual.entries["files/shared-00000000.bin"],
            saved.entries["files/shared-00000000.bin"]
        );
        validate_manifest(&actual).unwrap();
    }
}

#[test]
fn metadata_ordered_matching_preserves_mixed_rows_and_first_error_prefix() {
    let fixture = Fixture::new(&[PATH]);
    let scanned = fixture.scan();
    let paths: Vec<String> = (0..64)
        .map(|index| format!("item-{index:02}.bin"))
        .collect();
    let raw = ordered_metadata_manifest(&paths, &scanned.entries[PATH]);
    for overflow in [false, true] {
        let mut saved = baseline(&raw, 3, 10);
        for entry in saved.entries.values_mut() {
            entry.object_key = None;
        }
        saved.entries.get_mut(&paths[1]).unwrap().content_hash = digest(b"old");
        saved.entries.get_mut(&paths[2]).unwrap().size = 4;
        let deleted = saved.entries.get_mut(&paths[3]).unwrap();
        deleted.content_hash.clear();
        deleted.size = 0;
        deleted.deleted = true;
        deleted.chunks = 0;
        deleted.object_key = None;
        saved.entries.remove(&paths[4]);
        for index in [20, 21] {
            let entry = saved.entries.get_mut(&paths[index]).unwrap();
            entry.size = 4;
            if overflow {
                entry.modified_ms = i64::MAX as u64;
            }
        }
        assert_eq!(raw.entries.len(), 64);
        assert_eq!(saved.entries.len(), 63);
        validate_manifest(&raw).unwrap();
        validate_manifest(&saved).unwrap();
        let mut actual = raw.clone();
        let mut expected = raw.clone();
        for local in [&mut actual, &mut expected] {
            for entry in local.entries.values_mut() {
                enlarge_metadata_buffers(entry);
            }
        }
        let expected_result =
            frozen_r128_normalize(&mut expected, &saved).map_err(|error| error.to_string());
        let actual_result =
            preserve_unchanged_metadata(&mut actual, &saved).map_err(|error| error.to_string());
        assert_eq!(actual_result, expected_result);
        assert_normalization_matches(&actual, &expected);
        if overflow {
            assert_eq!(
                actual_result,
                Err(
                    "Centeral rejected the operation: timestamp cannot advance for item-20.bin"
                        .into()
                )
            );
        } else {
            actual_result.unwrap();
        }
        for (index, path) in paths.iter().enumerate() {
            let wanted = if (overflow && index >= 20) || index == 4 {
                raw.entries[path].clone()
            } else if [1, 2, 3, 20, 21].contains(&index) {
                let mut changed = raw.entries[path].clone();
                changed.modified_ms = 11;
                changed
            } else {
                saved.entries[path].clone()
            };
            assert_eq!(actual.entries[path], wanted, "{path}, overflow={overflow}");
        }
        validate_manifest(&actual).unwrap();
    }
}
