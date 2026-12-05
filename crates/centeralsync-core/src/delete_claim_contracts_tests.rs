// PRIVATE ordinary source packet. Invoke once inside existing applied::tests.
// Uses the actual production composed DeleteLocal boundary, never a fake outcome.
macro_rules! sync_delete_claim_contracts {
    () => {
        mod delete_claim_contracts {
            use super::*;

            const PATH: &str = "a.txt";

            // Same production closure; only the existing Backup callback receives
            // a deterministic owned-fixture action AFTER its durable append.
            fn live_attempt(
                fixture: &Fixture,
                baseline: &Manifest,
                progress: &mut Progress,
                after_backup: impl FnOnce(&storage::Claim) -> Result<()>,
            ) -> Result<Option<storage::Claim>> {
                crate::FileVerification::default().preserve_current_by(
                    &fixture.root,
                    PATH,
                    baseline.entries.get(PATH),
                    |parent, name, prefix| {
                        let outcome = storage::claim_delete_with(parent, name, prefix, |claim| {
                            progress.backup(claim)?;
                            after_backup(claim)
                        })?;
                        progress.resolve_delete_claim(PATH, outcome)
                    },
                )
            }

            #[test]
            fn unlink_after_durable_backup_reopens_for_owned_delete_revision() {
                for replacement in [None, Some(b"later local recreation".as_slice())] {
                    let fixture = Fixture::new();
                    fixture.root.write(PATH, b"old").unwrap();
                    let baseline = save_delete_baseline(&fixture);
                    let incoming = manifest(tombstone(11));
                    let mut progress = fixture.open(&baseline);
                    progress.begin_delete_local(
                        &fixture.root,
                        PATH,
                        baseline.entries.get(PATH),
                        &incoming.entries[PATH],
                    ).unwrap();
                    let mut owned = None;
                    let result = live_attempt(&fixture, &baseline, &mut progress, |claim| {
                        let directory = claim.location.rsplit_once('/').unwrap().0.to_owned();
                        assert!(!directory.contains('/'));
                        assert!(directory.starts_with(".centeralsync-preserved-"));
                        owned = Some((directory, Identity::of(claim.dir.dir_metadata()?)));
                        let saved = decode_log(&journal_bytes(&fixture)).unwrap();
                        assert!(saved.pending.unwrap().backup.is_some());
                        fixture.root.remove_file(PATH)?;
                        Ok(())
                    });
                    assert!(matches!(result, Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound));
                    assert!(progress.journal.pending.is_none());
                    assert!(!has_pending(&fixture.state, SET).unwrap());
                    assert_eq!(&*progress.overlay(&baseline), &baseline);
                    assert!(progress.preserved().is_empty());
                    let saved: Manifest = serde_json::from_slice(
                        &fixture.state.read(format!("{SET}.json")).unwrap(),
                    ).unwrap();
                    assert_eq!(saved, baseline, "failed attempt never saves its remote11 plan");
                    drop(progress);

                    // First actual reopen/scan happens with any empty reserved claim
                    // still present. It must neither block recovery nor appear as data.
                    let mut reopened = fixture.open(&baseline);
                    reopened.recover(&fixture.root).unwrap();
                    assert!(!has_pending(&fixture.state, SET).unwrap());
                    assert!(crate::scan_directory(&fixture.root, "c").unwrap().entries.is_empty());
                    assert_eq!(&*reopened.overlay(&baseline), &baseline);
                    assert!(reopened.preserved().is_empty());
                    if replacement.is_none() {
                        let mut local = crate::scan_directory(&fixture.root, "c").unwrap();
                        let raw = reopened.raw_observations(&local, &baseline);
                        crate::preserve_unchanged_metadata(&mut local, &baseline).unwrap();
                        reopened.observe(&mut local, &raw, &baseline, "c", 30).unwrap();
                        assert!(local.entries[PATH].deleted);
                        assert_eq!(local.entries[PATH].modified_ms, 30);
                        assert_eq!(local.entries[PATH].origin, "c");
                        drop(reopened);
                        let mut retried = fixture.open(&baseline);
                        retried.recover(&fixture.root).unwrap();
                        let mut next = crate::scan_directory(&fixture.root, "c").unwrap();
                        let raw = retried.raw_observations(&next, &baseline);
                        crate::preserve_unchanged_metadata(&mut next, &baseline).unwrap();
                        retried.observe(&mut next, &raw, &baseline, "c", 90).unwrap();
                        assert_eq!(next, local, "unchanged retry retains deletion revision30/originc");
                        drop(retried);
                    } else {
                        drop(reopened);
                    }

                    // The production fix permits leaving an empty reserved directory.
                    // Only after durable Discard and the real reopen/scan above, retire
                    // this exact empty owned identity for the EXISTING oracle's strict
                    // final namespace-count assertion. Never remove retained contents.
                    let (name, identity) = owned.unwrap();
                    match fixture.root.open_dir_nofollow(&name) {
                        Ok(directory) => {
                            assert_eq!(Identity::of(directory.dir_metadata().unwrap()), identity);
                            assert_eq!(directory.entries().unwrap().count(), 0);
                            drop(directory);
                            fixture.root.remove_dir(name).unwrap();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => panic!("cannot inspect owned empty claim: {error}"),
                    }
                    if let Some(bytes) = replacement { fixture.root.write(PATH, bytes).unwrap(); }
                    // Unchanged existing full baseline10/remote11/local30, action,
                    // bytes/preserved0/reopen/finish/retirement oracle, not a copy.
                    assert_delete_retry(&fixture, &baseline, &incoming, replacement);
                }
            }

            #[cfg(unix)]
            #[test]
            fn attempted_rename_error_keeps_pending_immediately() {
                let fixture = Fixture::new();
                fixture.root.write(PATH, b"old").unwrap();
                let baseline = save_delete_baseline(&fixture);
                let incoming = manifest(tombstone(11));
                let mut progress = fixture.open(&baseline);
                progress.begin_delete_local(
                    &fixture.root,
                    PATH,
                    baseline.entries.get(PATH),
                    &incoming.entries[PATH],
                ).unwrap();
                let original = identity_at(&fixture.root, PATH).unwrap();
                let mut destination_removed = false;
                let result = live_attempt(&fixture, &baseline, &mut progress, |claim| {
                    let directory = claim.location.rsplit_once('/').unwrap().0;
                    assert_eq!(claim.dir.entries()?.count(), 0);
                    assert_eq!(fixture.root.read(PATH)?, b"old");
                    // On Unix the open capability remains valid after unlinking its
                    // empty directory. Source remains a file for the fresh precheck;
                    // only the subsequent REAL rename into the unlinked dir fails.
                    fixture.root.remove_dir(directory)?;
                    assert!(fixture.root.symlink_metadata(PATH)?.is_file());
                    assert!(matches!(fixture.root.symlink_metadata(directory), Err(error) if error.kind() == std::io::ErrorKind::NotFound));
                    destination_removed = true;
                    Ok(())
                });
                assert!(destination_removed, "a callback/remove_dir failure is NOT an attempted rename");
                assert!(matches!(result, Err(Error::Io(_))));
                assert!(progress.journal.pending.as_ref().unwrap().backup.is_some());
                assert!(has_pending(&fixture.state, SET).unwrap());
                assert_eq!(identity_at(&fixture.root, PATH).unwrap(), original);
                assert_eq!(fixture.root.read(PATH).unwrap(), b"old");
                assert_eq!(&*progress.overlay(&baseline), &baseline);
                assert!(progress.preserved().is_empty());
                let saved: Manifest = serde_json::from_slice(
                    &fixture.state.read(format!("{SET}.json")).unwrap(),
                ).unwrap();
                assert_eq!(saved, baseline);
                // Immediate pending is the contract here. Normal later recovery with
                // the unchanged original remains the existing conservative path.
            }
        }
    };
}
