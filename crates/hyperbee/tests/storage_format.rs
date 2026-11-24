#![cfg(not(feature = "corestore"))]

use hyperbee::{Hyperbee, HyperbeeError};

#[tokio::test]
async fn corestore_directories_are_rejected_without_creating_legacy_files() {
    for marker in ["CORESTORE", "db"] {
        for mixed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let marker_path = root.join(marker);
            if marker == "db" {
                std::fs::create_dir(&marker_path).unwrap();
                std::fs::write(marker_path.join("CURRENT"), b"original database").unwrap();
            } else {
                std::fs::write(&marker_path, b"original identity").unwrap();
            }
            if mixed {
                std::fs::write(root.join("oplog"), b"existing legacy bytes").unwrap();
            }

            let result = Hyperbee::from_storage_dir(root).await;
            assert!(
                matches!(result, Err(HyperbeeError::InvalidArgument(ref message))
                if message.contains("corestore"))
            );
            let entries = std::fs::read_dir(root).unwrap().count();
            assert_eq!(entries, if mixed { 2 } else { 1 });
            if marker == "db" {
                assert_eq!(
                    std::fs::read(marker_path.join("CURRENT")).unwrap(),
                    b"original database"
                );
            } else {
                assert_eq!(std::fs::read(marker_path).unwrap(), b"original identity");
            }
            if mixed {
                assert_eq!(
                    std::fs::read(root.join("oplog")).unwrap(),
                    b"existing legacy bytes"
                );
            }
        }
    }
}

#[tokio::test]
async fn invalid_storage_path_returns_io_error_without_modifying_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("file");
    std::fs::write(&path, b"original file").unwrap();
    assert!(matches!(
        Hyperbee::from_storage_dir(&path).await,
        Err(HyperbeeError::HypercoreError(
            hypercore::HypercoreError::IO { .. }
        ))
    ));
    assert_eq!(std::fs::read(path).unwrap(), b"original file");
}

#[tokio::test]
async fn legacy_disk_values_survive_close_and_reopen_without_corestore() {
    let directory = tempfile::tempdir().unwrap();
    let bee = Hyperbee::from_storage_dir(directory.path()).await.unwrap();
    bee.put(b"key", Some(b"original")).await.unwrap();
    bee.put(b"key", Some(b"replacement")).await.unwrap();
    bee.put(b"\0\xff", Some(b"\xff\0")).await.unwrap();
    bee.close().await.unwrap();
    drop(bee);

    let reopened = Hyperbee::from_storage_dir(directory.path()).await.unwrap();
    assert_eq!(
        reopened.get(b"key").await.unwrap().unwrap().1,
        Some(b"replacement".to_vec())
    );
    assert_eq!(
        reopened.get(b"\0\xff").await.unwrap().unwrap().1,
        Some(b"\xff\0".to_vec())
    );
    reopened.close().await.unwrap();
}
