use super::{Error, SyncEngine, SyncMode};
use std::{collections::BTreeSet, fs};

#[test]
fn missing_chosen_folder_leaves_no_state_and_an_existing_folder_can_be_saved_on_retry() {
    let owned = tempfile::tempdir().unwrap();
    let root = owned.path().canonicalize().unwrap();
    let config = root.join("config");
    let mut engine = SyncEngine::open(config.clone())
        .unwrap()
        .with_existing_attachment_roots();
    let config_entries = || {
        fs::read_dir(&config)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let entries_before = config_entries();
    let config_before = fs::read(config.join("config.json")).unwrap();
    let missing_parent = root.join("missing");
    let missing = missing_parent.join("archive");
    assert!(!missing_parent.try_exists().unwrap());

    let error = engine
        .add_set_with_mode("Archive", missing, vec![], SyncMode::SendOnly)
        .unwrap_err();
    assert!(
        matches!(&error, Error::ChosenFolderUnavailable),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("choose another folder"),
        "expected an instruction to choose another folder, got {error}"
    );
    assert!(!missing_parent.try_exists().unwrap());
    assert!(engine.sets().is_empty());
    assert!(engine.pending_creations().unwrap().is_empty());
    assert_eq!(fs::read(config.join("config.json")).unwrap(), config_before);
    assert_eq!(config_entries(), entries_before);

    let chosen = root.join("chosen");
    fs::create_dir(&chosen).unwrap();
    fs::write(chosen.join("keep.md"), b"owned archive contents\n").unwrap();
    let saved = engine
        .add_set_with_mode("Archive", chosen.clone(), vec![], SyncMode::SendOnly)
        .unwrap();
    assert_eq!(saved.local_root, chosen);
    assert_eq!(saved.mode, SyncMode::SendOnly);
    drop(engine);

    let reopened = SyncEngine::open(config).unwrap();
    assert_eq!(reopened.sets(), std::slice::from_ref(&saved));
    assert_eq!(
        fs::read(reopened.sets()[0].local_root.join("keep.md")).unwrap(),
        b"owned archive contents\n"
    );
    assert!(!missing_parent.try_exists().unwrap());
}

#[test]
fn ordinary_add_set_still_provisions_an_absent_root() {
    let owned = tempfile::tempdir().unwrap();
    let root = owned.path().canonicalize().unwrap();
    let config = root.join("config");
    let mut engine = SyncEngine::open(config.clone()).unwrap();
    let folder = root.join("archive");
    assert!(!folder.try_exists().unwrap());

    let saved = engine.add_set("Archive", folder.clone(), vec![]).unwrap();
    assert!(folder.is_dir());
    assert_eq!(saved.local_root, folder);
    drop(engine);

    let reopened = SyncEngine::open(config).unwrap();
    assert_eq!(reopened.sets(), std::slice::from_ref(&saved));
}

#[cfg(unix)]
#[test]
fn chosen_folder_parent_fsync_failure_prevents_save_until_retry() {
    use super::storage::{self, directory_sync_fault};

    let owned = tempfile::tempdir().unwrap();
    let root = owned.path().canonicalize().unwrap();
    let config = root.join("config");
    let mut engine = SyncEngine::open(config.clone())
        .unwrap()
        .with_existing_attachment_roots();
    let config_before = fs::read(config.join("config.json")).unwrap();

    let parent = root.join("folders");
    let chosen = parent.join("archive");
    fs::create_dir_all(&chosen).unwrap();
    let marker = chosen.join("keep.md");
    let contents = b"original archive contents\n";
    fs::write(&marker, contents).unwrap();

    let parent_dir = storage::directory(&parent, false).unwrap();
    let fault = directory_sync_fault::Failure::start(&parent_dir).unwrap();
    let error = engine
        .add_set_with_mode("Archive", chosen.clone(), vec![], SyncMode::SendOnly)
        .unwrap_err();
    assert!(
        fault.hits() > 0,
        "the chosen folder's parent must be synced"
    );
    assert!(
        matches!(&error, Error::Io(source) if source.to_string() == directory_sync_fault::MESSAGE),
        "{error:?}"
    );
    assert_eq!(fs::read(config.join("config.json")).unwrap(), config_before);
    assert!(engine.sets().is_empty());
    assert!(engine.pending_creations().unwrap().is_empty());
    assert_eq!(fs::read(&marker).unwrap(), contents);
    drop(fault);

    let saved = engine
        .add_set_with_mode("Archive", chosen.clone(), vec![], SyncMode::SendOnly)
        .unwrap();
    assert_eq!(saved.local_root, chosen);
    drop(engine);
    let reopened = SyncEngine::open(config).unwrap();
    assert_eq!(reopened.sets(), std::slice::from_ref(&saved));
    assert_eq!(fs::read(&marker).unwrap(), contents);
}
