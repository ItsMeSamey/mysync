use super::*;

struct Fixture {
    root: Dir,
    snapshots: Dir,
    _owned: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let owned = tempfile::tempdir().unwrap();
        let path = owned.path().canonicalize().unwrap();
        let root = storage::directory(&path.join("root"), true).unwrap();
        let snapshots = storage::directory(&path.join("snapshots"), true).unwrap();
        Self {
            root,
            snapshots,
            _owned: owned,
        }
    }
}

fn live_entry(bytes: &[u8]) -> ManifestEntry {
    let hash = hex::encode(Sha256::digest(bytes));
    let entry = ManifestEntry {
        object_key: Some(format!("{hash}-{CHUNK_SIZE}")),
        content_hash: hash,
        size: bytes.len() as u64,
        modified_ms: 1,
        deleted: false,
        origin: "a".into(),
        chunks: bytes.len().div_ceil(CHUNK_SIZE).max(1) as u32,
    };
    validate_entry_metadata("note.txt", &entry).unwrap();
    entry
}

fn tombstone() -> ManifestEntry {
    let entry = ManifestEntry {
        content_hash: String::new(),
        size: 0,
        modified_ms: 2,
        deleted: true,
        origin: "a".into(),
        chunks: 0,
        object_key: None,
    };
    validate_entry_metadata("note.txt", &entry).unwrap();
    entry
}

fn assert_changed(error: Error, path: &str) {
    let Error::Centeral(message) = error else {
        panic!("expected the local-content mismatch error: {error}");
    };
    assert_eq!(
        message,
        format!("local file changed during synchronization: {path}; retry to reconcile")
    );
}

#[test]
fn verification_reuses_one_buffer_for_owned_files_and_read_errors() {
    let fixture = Fixture::new();
    let large: Vec<u8> = (0..2 * CHUNK_SIZE + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    let rows: [(&str, &[u8]); 3] = [
        ("large.bin", &large),
        ("short.bin", b"short"),
        ("empty.bin", b""),
    ];
    for (name, bytes) in rows {
        fixture.root.write(name, bytes).unwrap();
    }
    let mut verification = FileVerification::default();
    assert_eq!(verification.buffer.capacity(), 0);
    let mut initial_capacity = None;
    for _ in 0..2 {
        for (name, bytes) in rows {
            let expected = live_entry(bytes);
            let mut file = storage::read(&fixture.root, name).unwrap();
            assert_eq!(
                verification.digest_reader(&mut file).unwrap(),
                (expected.content_hash.clone(), expected.size)
            );
            assert_eq!(file.stream_position().unwrap(), bytes.len() as u64);
            verification
                .verify_current(&fixture.root, name, Some(&expected))
                .unwrap();
            assert_eq!(verification.buffer.len(), CHUNK_SIZE);
            let capacity = *initial_capacity.get_or_insert(verification.buffer.capacity());
            assert_eq!(verification.buffer.capacity(), capacity);
            assert_eq!(fixture.root.read(name).unwrap(), bytes);
        }
    }

    struct InterruptedReader {
        reads: usize,
    }
    impl Read for InterruptedReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            assert_eq!(buffer.len(), CHUNK_SIZE);
            self.reads += 1;
            match self.reads {
                1 => {
                    buffer[..7].copy_from_slice(b"partial");
                    Ok(7)
                }
                2 => Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "verification read interrupted",
                )),
                _ => panic!("the digest must propagate the first read error without retry"),
            }
        }
    }
    let mut reader = InterruptedReader { reads: 0 };
    let Error::Io(error) = verification.digest_reader(&mut reader).unwrap_err() else {
        panic!("read failure must remain an I/O error");
    };
    assert_eq!(reader.reads, 2);
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(error.to_string(), "verification read interrupted");
    for (name, bytes) in rows.into_iter().rev() {
        let mut file = storage::read(&fixture.root, name).unwrap();
        assert_eq!(
            verification.digest_reader(&mut file).unwrap(),
            (hex::encode(Sha256::digest(bytes)), bytes.len() as u64)
        );
        assert_eq!(verification.buffer.len(), CHUNK_SIZE);
        assert_eq!(verification.buffer.capacity(), initial_capacity.unwrap());
    }
}

#[test]
fn absent_and_deleted_expectations_keep_buffer_lazy() {
    let fixture = Fixture::new();
    let deleted = tombstone();
    let live = live_entry(b"expected");
    let mut verification = FileVerification::default();
    for expected in [None, Some(&deleted)] {
        verification
            .verify_current(&fixture.root, "absent.txt", expected)
            .unwrap();
        assert!(
            verification
                .preserve_current_with(&fixture.root, "absent.txt", expected, |_| {
                    panic!("an absent file must not be claimed")
                })
                .unwrap()
                .is_none()
        );
        assert!(
            verification
                .prepare_target_with(&fixture.root, "absent.txt", expected, |_| {
                    panic!("an absent target needs no move")
                })
                .unwrap()
                .is_none()
        );
        assert!(verification.buffer.is_empty());
        assert_eq!(verification.buffer.capacity(), 0);
    }
    assert_changed(
        verification
            .verify_current(&fixture.root, "absent.txt", Some(&live))
            .unwrap_err(),
        "absent.txt",
    );
    assert!(verification.buffer.is_empty());
    assert_eq!(verification.buffer.capacity(), 0);
    assert_eq!(fixture.root.entries().unwrap().count(), 0);

    fixture.root.write("empty.txt", b"").unwrap();
    for expected in [None, Some(&deleted)] {
        assert_changed(
            verification
                .verify_current(&fixture.root, "empty.txt", expected)
                .unwrap_err(),
            "empty.txt",
        );
        assert_eq!(verification.buffer.len(), CHUNK_SIZE);
    }
    verification
        .verify_current(&fixture.root, "empty.txt", Some(&live_entry(b"")))
        .unwrap();
    assert_eq!(fixture.root.read("empty.txt").unwrap(), b"");
}

#[test]
fn snapshots_verify_content_rewind_and_reuse_after_mismatch() {
    let fixture = Fixture::new();
    let mut verification = FileVerification::default();
    let missing = verification
        .verified_snapshot(
            &fixture.root,
            "missing.txt",
            &live_entry(b"expected"),
            &fixture.snapshots,
        )
        .err()
        .expect("opening a missing source must fail before creating a snapshot");
    assert!(matches!(missing, Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound));
    assert_eq!(fixture.snapshots.entries().unwrap().count(), 0);
    assert!(verification.buffer.is_empty());
    assert_eq!(verification.buffer.capacity(), 0);

    let large: Vec<u8> = (0..3 * CHUNK_SIZE + 29)
        .map(|index| (index % 239) as u8)
        .collect();
    let mut initial_capacity = None;
    for bytes in [large.as_slice(), b"tiny", b""] {
        fixture.root.write("note.txt", bytes).unwrap();
        let expected = live_entry(bytes);
        let mut snapshot = verification
            .verified_snapshot(&fixture.root, "note.txt", &expected, &fixture.snapshots)
            .unwrap();
        assert_eq!(snapshot.stream_position().unwrap(), 0);
        // The returned reader owns the copied bytes, even after the source changes.
        fixture
            .root
            .write("note.txt", b"edited after copy")
            .unwrap();
        let mut copied = Vec::new();
        snapshot.read_to_end(&mut copied).unwrap();
        assert_eq!(copied, bytes);
        assert_eq!(hex::encode(Sha256::digest(&copied)), expected.content_hash);
        assert_eq!(copied.len() as u64, expected.size);
        drop(snapshot);
        assert_eq!(fixture.snapshots.entries().unwrap().count(), 0);
        assert_eq!(verification.buffer.len(), CHUNK_SIZE);
        let capacity = *initial_capacity.get_or_insert(verification.buffer.capacity());
        assert_eq!(verification.buffer.capacity(), capacity);

        fixture.root.write("note.txt", bytes).unwrap();
        let mut wrong_hash = expected.clone();
        wrong_hash.content_hash = hex::encode(Sha256::digest(b"different hash"));
        wrong_hash.object_key = Some(format!("{}-{CHUNK_SIZE}", wrong_hash.content_hash));
        let mut wrong_size = expected.clone();
        wrong_size.size += 1;
        wrong_size.chunks = wrong_size.size.div_ceil(CHUNK_SIZE as u64).max(1) as u32;
        for mismatch in [wrong_hash, wrong_size] {
            validate_entry_metadata("note.txt", &mismatch).unwrap();
            let error = verification
                .verified_snapshot(&fixture.root, "note.txt", &mismatch, &fixture.snapshots)
                .err()
                .expect("a hash or size mismatch must reject the temporary snapshot");
            assert_changed(error, "note.txt");
            assert_eq!(fixture.root.read("note.txt").unwrap(), bytes);
            assert_eq!(fixture.snapshots.entries().unwrap().count(), 0);
            let mut retry = verification
                .verified_snapshot(&fixture.root, "note.txt", &expected, &fixture.snapshots)
                .unwrap();
            let mut copied = Vec::new();
            assert_eq!(retry.stream_position().unwrap(), 0);
            retry.read_to_end(&mut copied).unwrap();
            assert_eq!(copied, bytes);
            drop(retry);
            assert_eq!(fixture.snapshots.entries().unwrap().count(), 0);
            assert_eq!(verification.buffer.len(), CHUNK_SIZE);
            assert_eq!(verification.buffer.capacity(), capacity);
        }
    }
}

#[test]
fn upload_snapshot_is_released_on_process_exit_before_reopen() {
    const CHILD_ROOT: &str = "CENTERALSYNC_TEST_UPLOAD_SNAPSHOT_CHILD_ROOT";
    const SNAPSHOT_HELD: i32 = 73;
    const PRIOR_TEMP: &str = ".centeralsync-00000000000000000000000000000000.tmp";

    if let Some(owned) = std::env::var_os(CHILD_ROOT) {
        let owned = PathBuf::from(owned);
        let engine = SyncEngine::open(owned.join("config")).unwrap();
        let _lock = storage::lock(&engine.config_root).unwrap();
        let root = storage::directory(&owned.join("folder"), false).unwrap();
        let _snapshot = FileVerification::default()
            .verified_snapshot(
                &root,
                "note.txt",
                &live_entry(b"first"),
                &engine.config_root,
            )
            .unwrap();
        root.write("note.txt", b"later").unwrap();
        // Terminate with the upload handle live. No Rust destructors run.
        std::process::exit(SNAPSHOT_HELD);
    }

    let owned = tempfile::tempdir().unwrap();
    let path = owned.path().canonicalize().unwrap();
    let config = path.join("config");
    let root = storage::directory(&path.join("folder"), true).unwrap();
    root.write("note.txt", b"first").unwrap();
    drop(root);
    let engine = SyncEngine::open(config.clone()).unwrap();
    engine
        .config_root
        .write(PRIOR_TEMP, b"keep this file")
        .unwrap();
    let saved_config = engine.config_root.read("config.json").unwrap();
    drop(engine);
    let config_names = || {
        std::fs::read_dir(&config)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let before = config_names();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "file_verification_tests::upload_snapshot_is_released_on_process_exit_before_reopen",
        ])
        .env(CHILD_ROOT, &path)
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(SNAPSHOT_HELD), "{child:?}");

    let after_exit = config_names();
    let reopened = SyncEngine::open(config.clone()).unwrap();
    let _lock = storage::lock(&reopened.config_root).unwrap();
    let root = storage::directory(&path.join("folder"), false).unwrap();
    let mut snapshot = FileVerification::default()
        .verified_snapshot(
            &root,
            "note.txt",
            &live_entry(b"later"),
            &reopened.config_root,
        )
        .unwrap();
    let mut copied = Vec::new();
    snapshot.read_to_end(&mut copied).unwrap();
    assert_eq!(copied, b"later");
    drop(snapshot);
    assert_eq!(
        reopened.config_root.read("config.json").unwrap(),
        saved_config
    );
    assert_eq!(
        reopened.config_root.read(PRIOR_TEMP).unwrap(),
        b"keep this file"
    );
    assert_eq!(after_exit, before);
    assert_eq!(config_names(), before);
}

#[test]
fn preservation_rechecks_moved_bytes_restores_and_reuses_buffer() {
    let fixture = Fixture::new();
    fixture.root.write("note.txt", b"original").unwrap();
    let original = live_entry(b"original");
    let edited = b"edited before the move";
    let mut verification = FileVerification::default();
    let mut prepared_location = None;
    let error = verification
        .preserve_current_with(&fixture.root, "note.txt", Some(&original), |claim| {
            prepared_location = Some(claim.location.clone());
            assert_eq!(claim.name, "note.txt");
            assert_eq!(claim.dir.entries().unwrap().count(), 0);
            // This deterministic callback runs after verification, before moving.
            fixture.root.write("note.txt", edited)?;
            Ok(())
        })
        .err()
        .expect("the moved content must be checked again");
    let Error::Preserved { message, location } = error else {
        panic!("a post-move mismatch must report preservation: {error}");
    };
    assert_eq!(
        message,
        "local file changed while claiming note.txt (restore: None)"
    );
    assert_eq!(Some(&location), prepared_location.as_ref());
    assert_eq!(fixture.root.read("note.txt").unwrap(), edited);
    assert_eq!(fixture.root.read(&location).unwrap(), edited);
    assert_eq!(verification.buffer.len(), CHUNK_SIZE);
    let capacity = verification.buffer.capacity();
    assert_changed(
        verification
            .verify_current(&fixture.root, "note.txt", Some(&original))
            .unwrap_err(),
        "note.txt",
    );

    let expected = live_entry(edited);
    let claim = verification
        .prepare_target_with(&fixture.root, "note.txt", Some(&expected), |_| Ok(()))
        .unwrap()
        .expect("the restored live file must remain eligible for a later claim");
    assert!(matches!(
        fixture.root.read("note.txt"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ));
    assert_eq!(claim.dir.read("note.txt").unwrap(), edited);
    claim.restore(&fixture.root).unwrap();
    verification
        .verify_current(&fixture.root, "note.txt", Some(&expected))
        .unwrap();
    assert_eq!(fixture.root.read("note.txt").unwrap(), edited);
    assert_eq!(fixture.root.read(&location).unwrap(), edited);
    assert_eq!(verification.buffer.len(), CHUNK_SIZE);
    assert_eq!(verification.buffer.capacity(), capacity);
}

#[test]
fn preservation_callback_failure_leaves_original_and_verifier_reusable() {
    let fixture = Fixture::new();
    fixture.root.write("note.txt", b"original").unwrap();
    let expected = live_entry(b"original");
    let mut verification = FileVerification::default();
    let mut callbacks = 0;
    let error = verification
        .prepare_target_with(&fixture.root, "note.txt", Some(&expected), |_| {
            callbacks += 1;
            Err(Error::Centeral("ordinary callback failure".into()))
        })
        .err()
        .expect("callback failure must stop before moving the file");
    assert_eq!(callbacks, 1);
    assert!(matches!(error, Error::Centeral(message) if message == "ordinary callback failure"));
    assert_eq!(fixture.root.read("note.txt").unwrap(), b"original");
    assert_eq!(verification.buffer.len(), CHUNK_SIZE);
    let capacity = verification.buffer.capacity();
    verification
        .verify_current(&fixture.root, "note.txt", Some(&expected))
        .unwrap();
    let claim = verification
        .preserve_current_with(&fixture.root, "note.txt", Some(&expected), |_| Ok(()))
        .unwrap()
        .expect("the next ordinary claim must succeed");
    assert_eq!(claim.dir.read("note.txt").unwrap(), b"original");
    claim.restore(&fixture.root).unwrap();
    assert_eq!(fixture.root.read("note.txt").unwrap(), b"original");
    assert_eq!(verification.buffer.len(), CHUNK_SIZE);
    assert_eq!(verification.buffer.capacity(), capacity);
}
