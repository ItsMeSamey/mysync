use centeralsync_core::{Error, SyncEngine, SyncMode};
use std::{fs, io::ErrorKind, path::Path};
use tempfile::tempdir;

const FILE: &[u8] = b"local bytes\0\xff\n";
const ID: &str = "0123456789abcdef0123456789abcdef";

fn refuse_missing_config(store: &Path) {
    let result = SyncEngine::open(store.to_owned());
    assert!(matches!(
        fs::symlink_metadata(store.join("config.json")),
        Err(error) if error.kind() == ErrorKind::NotFound
    ));
    let io = match result {
        Err(Error::Io(io)) => io,
        Err(error) => panic!("expected a configuration I/O error, got {error}"),
        Ok(_) => panic!(
            "opened prior store without config.json: {}",
            store.display()
        ),
    };
    assert_eq!(io.kind(), ErrorKind::InvalidData, "{io}");
    let diagnostic = io.to_string().to_ascii_lowercase();
    assert!(
        diagnostic.contains("restore") && diagnostic.contains("config.json"),
        "missing configuration restoration advice: {io}",
    );
}

#[test]
fn offline_intent_survives_config_loss_and_restore() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let (store, folder) = (root.join("store"), root.join("folder"));
    fs::create_dir(&folder).unwrap();
    let sentinel = folder.join("keep.bin");
    fs::write(&sentinel, FILE).unwrap();
    let saved = SyncEngine::open(store.clone())
        .unwrap()
        .with_existing_attachment_roots()
        .add_set_with_mode("Archive", folder, vec![], SyncMode::SendOnly)
        .unwrap();
    assert!(saved.account_id.is_none() && saved.enabled && saved.resource_creation_pending);
    let journal = store.join("state").join("pending-creations.json");
    let intent = fs::read(&journal).unwrap();
    assert!(
        intent
            .windows(saved.id.len())
            .any(|id| id == saved.id.as_bytes())
    );
    let (config, backup) = (store.join("config.json"), root.join("original.json"));
    let original = fs::read(&config).unwrap();
    fs::rename(&config, &backup).unwrap();
    let check_bytes = || {
        assert_eq!(fs::read(&journal).unwrap(), intent);
        assert_eq!(fs::read(&sentinel).unwrap(), FILE);
    };
    for _ in 0..2 {
        refuse_missing_config(&store);
        assert_eq!(fs::read(&backup).unwrap(), original);
        check_bytes();
    }
    fs::rename(backup, &config).unwrap();
    let engine = SyncEngine::open(store).unwrap();
    assert_eq!(engine.sets(), std::slice::from_ref(&saved));
    assert!(engine.pending_creations().unwrap().is_empty());
    assert_eq!(fs::read(config).unwrap(), original);
    check_bytes();
}

#[test]
fn only_direct_recovery_names_block_initialization() {
    for (name, blocks) in [
        ("offline-detach.json".into(), true),
        ("state/pending-creations.json".into(), true),
        (format!("state/{ID}.json"), true),
        (format!("state/{ID}.bundle.json"), true),
        (format!("state/applied-{ID}.json"), true),
        (format!("state/recase-{ID}.json"), true),
        ("operation.lock".into(), false),
        ("state".into(), false),
        ("README.txt".into(), false),
        ("offline-detach.json.bak".into(), false),
        ("state/offline-detach.json".into(), false),
        ("state/archive/pending-creations.json".into(), false),
        (format!("state/archive/{ID}.json"), false),
        ("state/applied-ab.json".into(), false),
        (format!("state/{}.json", ID.to_ascii_uppercase()), false),
        (format!("state/recase-{}g.json", &ID[..31]), false),
    ] {
        let temp = tempdir().unwrap();
        let store = temp.path().canonicalize().unwrap();
        let path = store.join(&name);
        let bytes = if name == "state/pending-creations.json" {
            b"".as_slice()
        } else {
            FILE
        };
        if name == "state" {
            fs::create_dir(&path).unwrap();
        } else {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
        if blocks {
            refuse_missing_config(&store);
        } else {
            let engine =
                SyncEngine::open(store.clone()).unwrap_or_else(|error| panic!("{name}: {error}"));
            assert!(engine.sets().is_empty(), "{name}");
            assert!(store.join("config.json").is_file(), "{name}");
        }
        if name == "state" {
            assert!(fs::read_dir(path).unwrap().next().is_none(), "{name}");
        } else {
            assert_eq!(fs::read(path).unwrap(), bytes, "{name}");
        }
    }
}
