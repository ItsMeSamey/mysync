//! Filesystem fixtures and retained tasks only; no helper, bus, sockets, or routes.
use super::*;
use tempfile::TempDir;
use tokio::sync::oneshot;

fn private_directory(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn created_private_parent_is_owned_and_removed_without_removing_outer_parent() {
    let outer = TempDir::new().unwrap();
    let marker = outer.path().join("preserve-parent.txt");
    fs::write(&marker, b"parent retained").unwrap();
    let directory = outer.path().join("provider-only");
    let uid = fs::symlink_metadata(outer.path()).unwrap().uid();
    let mut owned = None;

    ensure_private_parent(&directory, uid, &mut owned).unwrap();
    let metadata = fs::symlink_metadata(&directory).unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o700);
    assert!(
        owned
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap()
            .matches(&metadata)
    );
    // Repeating the same admission retains the original ownership receipt.
    ensure_private_parent(&directory, uid, &mut owned).unwrap();
    assert!(owned.as_mut().unwrap().cleanup().unwrap());
    assert!(!directory.exists());
    assert!(owned.as_mut().unwrap().cleanup().unwrap());
    assert_eq!(fs::read(&marker).unwrap(), b"parent retained");
    assert!(outer.path().is_dir());
}

#[test]
fn existing_private_parent_is_not_claimed_or_deleted() {
    let outer = TempDir::new().unwrap();
    let directory = outer.path().join("existing-provider-parent");
    private_directory(&directory);
    let marker = directory.join("existing-content");
    fs::write(&marker, b"pre-existing").unwrap();
    let before = fs::symlink_metadata(&directory).unwrap();
    let mut owned = None;

    ensure_private_parent(&directory, before.uid(), &mut owned).unwrap();
    ensure_private_parent(&directory, before.uid(), &mut owned).unwrap();
    assert!(owned.is_none());
    assert!(Identity::of(&before).matches(&fs::symlink_metadata(&directory).unwrap()));
    assert_eq!(fs::read(&marker).unwrap(), b"pre-existing");
}

#[test]
fn wrong_mode_parent_is_rejected_without_chmod_or_ownership() {
    let outer = TempDir::new().unwrap();
    let directory = outer.path().join("shared-existing-parent");
    private_directory(&directory);
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o750)).unwrap();
    let marker = directory.join("existing-content");
    fs::write(&marker, b"preserve mode and content").unwrap();
    let before = fs::symlink_metadata(&directory).unwrap();
    let mut owned = None;

    assert!(ensure_private_parent(&directory, before.uid(), &mut owned).is_err());
    assert!(owned.is_none());
    let after = fs::symlink_metadata(&directory).unwrap();
    assert!(Identity::of(&before).matches(&after));
    assert_eq!(after.mode() & 0o777, 0o750);
    assert_eq!(fs::read(&marker).unwrap(), b"preserve mode and content");
}

#[test]
fn replacement_parent_is_retained_and_original_receipt_is_not_rebound() {
    let outer = TempDir::new().unwrap();
    let directory = outer.path().join("provider-only");
    let displaced = outer.path().join("original-provider-directory");
    let uid = fs::symlink_metadata(outer.path()).unwrap().uid();
    let mut owned = None;
    ensure_private_parent(&directory, uid, &mut owned).unwrap();
    let original = owned.as_ref().unwrap().directory_identity.unwrap();
    // Keep the old inode alive so replacement cannot accidentally reuse it.
    fs::rename(&directory, &displaced).unwrap();
    private_directory(&directory);
    let marker = directory.join("replacement-content");
    fs::write(&marker, b"replacement retained").unwrap();
    let replacement = fs::symlink_metadata(&directory).unwrap();
    assert!(!original.matches(&replacement));

    assert!(ensure_private_parent(&directory, uid, &mut owned).is_err());
    assert!(owned.as_mut().unwrap().cleanup().is_err());
    assert!(!owned.as_ref().unwrap().directory_removed);
    assert_eq!(fs::read(&marker).unwrap(), b"replacement retained");
    assert!(original.matches(&fs::symlink_metadata(&displaced).unwrap()));

    // Restoring this test's exact original inode makes its existing receipt usable;
    // cleanup never acquired authority over the replacement in the interim.
    fs::remove_file(marker).unwrap();
    fs::remove_dir(&directory).unwrap();
    fs::rename(&displaced, &directory).unwrap();
    assert!(owned.as_mut().unwrap().cleanup().unwrap());
    assert!(outer.path().is_dir());
}

#[tokio::test]
async fn cancelled_join_keeps_owned_worker_until_completion_is_observed() {
    let (release, released) = oneshot::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let worker_completed = completed.clone();
    let owner = AsyncMutex::new(OwnedTask {
        task: Some(tokio::spawn(async move {
            // Sender drop also ends the fixture if an earlier assertion fails.
            released.await.map_err(|_| "test release owner dropped")?;
            worker_completed.store(true, Ordering::Release);
            Ok(())
        })),
        result: None,
    });
    {
        let mut joining = Box::pin(join_task(&owner));
        assert!(
            std::future::poll_fn(|context| std::task::Poll::Ready(joining.as_mut().poll(context)))
                .await
                .is_pending()
        );
    }
    {
        let retained = owner.lock().await;
        assert!(retained.task.is_some());
        assert!(retained.result.is_none());
    }
    assert!(!completed.load(Ordering::Acquire));
    release.send(()).unwrap();
    assert_eq!(join_task(&owner).await, Ok(()));
    assert!(completed.load(Ordering::Acquire));
    assert!(owner.lock().await.task.is_none());
    assert_eq!(join_task(&owner).await, Ok(()));
}

#[tokio::test]
async fn failed_worker_result_remains_failed_on_later_cleanup_join() {
    let owner = AsyncMutex::new(OwnedTask {
        task: Some(tokio::spawn(async { Err("owned test worker failed") })),
        result: None,
    });
    assert_eq!(join_task(&owner).await, Err("owned test worker failed"));
    assert!(owner.lock().await.task.is_none());
    assert_eq!(join_task(&owner).await, Err("owned test worker failed"));
}
