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
                    let mut snapshot = verified_snapshot(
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
