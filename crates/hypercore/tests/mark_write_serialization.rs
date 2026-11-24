use hypercore::replication::{SessionOptions, SharedCore};
use hypercore::{HypercoreBuilder, Storage};

#[tokio::test]
async fn concurrent_mark_writes_from_sibling_sessions_do_not_lose_bits() {
    let mut root = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
        .build()
        .await
        .unwrap();
    root.append_batch([b"a".as_slice(), b"b", b"c", b"d"])
        .await
        .unwrap();

    let core = SharedCore::from(root);
    let left = core.session(SessionOptions::default()).await.unwrap();
    let right = core.session(SessionOptions::default()).await.unwrap();
    core.start_marking().await.unwrap();

    let (left_result, right_result) = tokio::join!(left.mark_block(0, 2), right.mark_block(2, 4));
    left_result.unwrap();
    right_result.unwrap();

    let cleared = core.sweep().await.unwrap();
    assert_eq!(cleared.blocks, 0);
    assert!(core.has_range(0, 4).await.unwrap());
}
