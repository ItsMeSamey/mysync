pub mod common;

use anyhow::Result;
use common::{create_hypercore, get_test_key_pair, open_hypercore, storage_contains_data};
use hypercore::{AppendOptions, HypercoreBuilder, Storage, TruncateOptions, MAX_SUGGESTED_BLOCK_SIZE};
#[cfg(feature = "shared-core")]
use hypercore::replication::{SessionOptions, SharedCore};
use tempfile::Builder;
use test_log::test;

#[cfg(feature = "async-std")]
use async_std::test as async_test;
#[cfg(feature = "tokio")]
use tokio::test as async_test;


#[cfg(feature = "shared-core")]
#[test(async_test)]
async fn persistent_named_batch_reopens_with_uncommitted_tail() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_named_batch").tempdir()?;
    let path = dir.path().to_path_buf();
    let mut root = HypercoreBuilder::new(Storage::new_disk(&path, true).await?).build().await?;
    root.append_batch([b"a".as_slice(), b"b", b"c"]).await?;
    let core = SharedCore::from(root);
    let batch = core.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await?;
    batch.append_batch([b"d".as_slice(), b"e", b"f"]).await?;
    assert_eq!(batch.length().await?, 6);
    batch.close().await?;
    core.close().await?;

    let reopened = SharedCore::from(
        HypercoreBuilder::new(Storage::new_disk(&path, false).await?).open(true).build().await?
    );
    let batch = reopened.session(SessionOptions { name: Some("batch".into()), ..SessionOptions::default() }).await?;
    assert_eq!(batch.length().await?, 6);
    assert_eq!(batch.byte_length().await?, 6);
    assert_eq!(batch.get(5).await?.as_deref(), Some(b"f".as_slice()));
    batch.close().await?;
    reopened.close().await?;
    Ok(())
}

#[test(async_test)]
async fn hypercore_new() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let _hypercore = HypercoreBuilder::new(storage).build();
    Ok(())
}

#[test(async_test)]
async fn hypercore_new_with_key_pair() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let key_pair = get_test_key_pair();
    let _hypercore = HypercoreBuilder::new(storage)
        .key_pair(key_pair)
        .build()
        .await?;
    Ok(())
}

#[test(async_test)]
async fn hypercore_open_with_key_pair_error() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let key_pair = get_test_key_pair();
    assert!(
        HypercoreBuilder::new(storage)
            .key_pair(key_pair)
            .open(true)
            .build()
            .await
            .is_err()
    );
    Ok(())
}

#[test(async_test)]
async fn hypercore_make_read_only() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_make_read_only")
        .tempdir()
        .unwrap();
    let write_key_pair = {
        let mut hypercore = create_hypercore(&dir.path().to_string_lossy()).await?;
        hypercore.append(b"Hello").await?;
        hypercore.append(b"World!").await?;
        hypercore.key_pair().cloned().expect("writer keypair")
    };
    assert!(storage_contains_data(
        dir.path(),
        &write_key_pair.secret.as_ref().unwrap().to_bytes()
    ));
    assert!(write_key_pair.secret.is_some());
    let read_key_pair = {
        let mut hypercore = open_hypercore(&dir.path().to_string_lossy()).await?;
        assert_eq!(&hypercore.get(0).await?.unwrap(), b"Hello");
        assert_eq!(&hypercore.get(1).await?.unwrap(), b"World!");
        assert!(hypercore.make_read_only().await?);
        hypercore.key_pair().cloned().expect("writer keypair")
    };
    assert!(read_key_pair.secret.is_none());
    assert!(!storage_contains_data(
        dir.path(),
        &write_key_pair.secret.as_ref().unwrap().to_bytes()[16..],
    ));

    let mut hypercore = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert_eq!(&hypercore.get(0).await?.unwrap(), b"Hello");
    assert_eq!(&hypercore.get(1).await?.unwrap(), b"World!");
    Ok(())
}

#[test(async_test)]
async fn large_user_data_uses_external_header_and_reopens() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_external_header")
        .tempdir()
        .unwrap();
    let expected = vec![0x5au8; 60_000];

    {
        let mut core = create_hypercore(&dir.path().to_string_lossy()).await?;
        assert!(core.set_user_data("large", Some(expected.clone())).await?);
    }

    assert!(std::fs::metadata(dir.path().join("header"))?.len() >= expected.len() as u64);
    assert!(std::fs::metadata(dir.path().join("oplog"))?.len() <= 8192);

    let core = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert_eq!(core.get_user_data("large"), Some(expected.as_slice()));
    Ok(())
}


#[test(async_test)]
async fn external_header_read_only_removes_secret_traces() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_external_header_read_only")
        .tempdir()
        .unwrap();
    let expected = vec![0xa5u8; 60_000];

    let secret = {
        let mut core = create_hypercore(&dir.path().to_string_lossy()).await?;
        core.set_user_data("large", Some(expected.clone())).await?;
        let secret = core
            .key_pair()
            .and_then(|kp| kp.secret.as_ref())
            .expect("writer secret")
            .to_bytes();
        assert!(storage_contains_data(dir.path(), &secret[16..]));
        assert!(core.make_read_only().await?);
        secret
    };

    assert!(!storage_contains_data(dir.path(), &secret[16..]));
    let core = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert_eq!(core.get_user_data("large"), Some(expected.as_slice()));
    assert!(!core.writable());
    Ok(())
}

#[test(async_test)]
async fn key_only_defaults_to_noncompat_without_inventing_a_manifest() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let key = get_test_key_pair().public.to_bytes();
    let core = HypercoreBuilder::new(storage).key(key).build().await?;
    assert_eq!(core.key(), &key);
    assert!(!core.compat());
    assert!(core.manifest().is_none());
    assert!(!core.writable());
    Ok(())
}

#[test(async_test)]
async fn key_only_noncompat_keeps_manifest_unknown() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let key = [0x42; 32];
    let core = HypercoreBuilder::new(storage).key(key).compat(false).build().await?;
    assert_eq!(core.key(), &key);
    assert!(!core.compat());
    assert!(core.manifest().is_none());
    assert!(!core.writable());
    Ok(())
}

#[test(async_test)]
async fn generated_default_core_uses_manifest_hash_identity() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let core = HypercoreBuilder::new(storage).build().await?;
    let manifest = core.manifest().expect("generated core manifest");
    assert!(!core.compat());
    assert_eq!(hypercore::manifest_hash(manifest)?, *core.key());
    assert_ne!(manifest.signers[0].public_key, *core.key());
    assert!(core.writable());
    Ok(())
}

#[test(async_test)]
async fn generated_explicit_compat_core_uses_signer_identity() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let core = HypercoreBuilder::new(storage).compat(true).build().await?;
    let manifest = core.manifest().expect("generated core manifest");
    assert!(core.compat());
    assert_eq!(manifest.signers[0].public_key, *core.key());
    assert!(core.writable());
    Ok(())
}

#[test(async_test)]
async fn generated_noncompat_core_uses_manifest_hash_identity() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let core = HypercoreBuilder::new(storage).compat(false).build().await?;
    let manifest = core.manifest().expect("generated core manifest");
    assert!(!core.compat());
    assert_eq!(hypercore::manifest_hash(manifest)?, *core.key());
    assert!(core.writable());
    Ok(())
}


#[test(async_test)]
async fn encrypted_append_limit_is_checked_before_padding() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage)
        .encryption_key([7u8; 32])
        .build()
        .await?;
    let block = vec![0xabu8; MAX_SUGGESTED_BLOCK_SIZE];
    let outcome = core.append(&block).await?;
    assert_eq!(outcome.length, 1);
    assert_eq!(core.byte_length(), MAX_SUGGESTED_BLOCK_SIZE as u64);
    assert_eq!(core.encoded_byte_length(), (MAX_SUGGESTED_BLOCK_SIZE + 8) as u64);
    assert_eq!(core.get(0).await?.as_deref(), Some(block.as_slice()));
    Ok(())
}

#[test(async_test)]
async fn writable_override_allows_unsigned_append() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let key = get_test_key_pair().public.to_bytes();
    let mut core = HypercoreBuilder::new(storage).key(key).build().await?;
    assert!(!core.writable());

    let outcome = core
        .append_batch_with_options(
            &[b"unsigned-local".as_slice()],
            AppendOptions { writable: true, ..AppendOptions::default() },
        )
        .await?;

    assert_eq!(outcome.length, 1);
    assert_eq!(core.get(0).await?.as_deref(), Some(b"unsigned-local".as_slice()));
    assert_eq!(core.signed_length(), 1);
    Ok(())
}


#[test(async_test)]
async fn readonly_core_can_unsigned_truncate_to_zero_without_fork_change() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"one").await?;
    core.append(b"two").await?;
    assert!(core.make_read_only().await?);
    let fork = core.fork();

    let outcome = core
        .truncate_with_options(0, TruncateOptions { fork: Some(fork), ..TruncateOptions::default() })
        .await?;
    assert_eq!(outcome.length, 0);
    assert_eq!(core.fork(), fork);
    assert_eq!(core.signed_length(), 0);
    Ok(())
}


#[test(async_test)]
async fn unsigned_local_head_reopens_from_disk() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_unsigned_head").tempdir()?;
    let key = get_test_key_pair().public.to_bytes();
    {
        let storage = Storage::new_disk(&dir.path().to_path_buf(), true).await?;
        let mut core = HypercoreBuilder::new(storage).key(key).build().await?;
        core.append_batch_with_options(
            &[b"unsigned".as_slice()],
            AppendOptions { writable: true, ..AppendOptions::default() },
        ).await?;
        assert_eq!(core.signed_length(), 1);
    }

    let mut reopened = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert_eq!(reopened.length(), 1);
    assert_eq!(reopened.signed_length(), 1);
    assert_eq!(reopened.get(0).await?.as_deref(), Some(b"unsigned".as_slice()));
    Ok(())
}

#[test(async_test)]
async fn zero_length_block_survives_prefix_clear_and_reopen() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_empty_after_clear").tempdir()?;
    let path = dir.path().to_path_buf();

    {
        let storage = Storage::new_disk(&path, false).await?;
        let mut core = HypercoreBuilder::new(storage).build().await?;
        core.append(b"abc").await?;
        core.append(b"").await?;
        assert!(core.has(1));
        core.clear(0, 1).await?;
        assert!(core.has(1));
        assert_eq!(core.get(1).await?, Some(Vec::new()));
        core.close().await?;
    }

    let storage = Storage::new_disk(&path, false).await?;
    let mut reopened = HypercoreBuilder::new(storage).open(true).build().await?;
    assert!(reopened.has(1));
    assert_eq!(reopened.get(1).await?, Some(Vec::new()));
    Ok(())
}

#[test(async_test)]
async fn raw_manifest_roundtrips_and_key_derives_from_bytes() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let core = HypercoreBuilder::new(storage).build().await?;
    let raw = core.manifest_raw()?.expect("manifest");
    let parsed = hypercore::parse_manifest(&raw, Some(core.key()))?;
    assert_eq!(Some(&parsed), core.manifest());
    assert_eq!(hypercore::hypercore_key_from_encoded(&raw)?, *core.key());
    Ok(())
}

#[test(async_test)]
async fn set_key_pair_does_not_change_identity_and_wrong_signer_fails_on_append() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"hello").await?;
    let key = *core.key();

    let mut wrong = get_test_key_pair();
    // The fixture key can accidentally be the generated key only with negligible probability,
    // but make the assertion explicit so this regression cannot silently stop testing the path.
    assert_ne!(wrong.public.to_bytes(), core.manifest().unwrap().signers[0].public_key);
    core.set_key_pair(Some(wrong.clone()));
    assert_eq!(*core.key(), key);
    assert!(core.append(b"world").await.is_err());
    wrong.secret = None;
    core.set_key_pair(Some(wrong));
    assert_eq!(*core.key(), key);
    Ok(())
}

#[test(async_test)]
async fn missing_tree_roots_open_in_repair_mode_and_block_mutations() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_repair_mode").tempdir()?;

    {
        let mut core = create_hypercore(&dir.path().to_string_lossy()).await?;
        core.append(b"one").await?;
        core.append(b"two").await?;
        assert_eq!(core.length(), 2);
        core.flush().await?;
    }

    // Hypercore JS enters repair mode when the authenticated head is non-empty but
    // one or more root nodes are unavailable from storage. Simulate that state by
    // removing the Merkle-tree store while keeping the header/oplog intact.
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join("tree"))?
        .set_len(0)?;

    let mut core = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert!(core.repair_mode());
    assert_eq!(core.length(), 2);
    assert!(core.append(b"three").await.is_err());
    assert!(core.truncate(1).await.is_err());
    Ok(())
}

#[test(async_test)]
async fn empty_append_flushes_pending_tree_and_oplog_state() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_empty_append_flush").tempdir()?;

    let key = {
        let storage = Storage::new_disk(&dir.path().to_path_buf(), true).await?;
        let mut core = HypercoreBuilder::new(storage).build().await?;
        let key = *core.key();

        // The first append flushes, then the following appends exercise the delayed
        // maintenance-flush cadence. JS append([]) explicitly calls flush().
        core.append(b"0").await?;
        core.append(b"1").await?;
        core.append(b"2").await?;
        core.append(b"3").await?;
        core.append_batch::<&[u8], _>(&[]).await?;
        key
    };

    let storage = Storage::new_disk(&dir.path().to_path_buf(), false).await?;
    let mut reopened = HypercoreBuilder::new(storage).key(key).open(true).build().await?;
    assert_eq!(reopened.length(), 4);
    for i in 0..4 {
        assert_eq!(reopened.get(i).await?.as_deref(), Some([b'0' + i as u8].as_slice()));
    }
    Ok(())
}

#[test(async_test)]
async fn lifecycle_close_is_idempotent_and_blocks_operations() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"hello").await?;
    core.close().await?;
    core.close().await?;
    assert!(core.closed());
    assert!(!core.active());
    assert!(core.ready().await.is_err());
    assert!(core.get(0).await.is_err());
    assert!(core.append(b"world").await.is_err());
    Ok(())
}

#[test(async_test)]
async fn purge_removes_all_persisted_state() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_purge").tempdir()?;
    let key = {
        let storage = Storage::new_disk(&dir.path().to_path_buf(), true).await?;
        let mut core = HypercoreBuilder::new(storage).build().await?;
        let key = *core.key();
        core.append(b"hello").await?;
        core.set_user_data("hello", Some(b"world".to_vec())).await?;
        core.purge().await?;
        assert!(core.closed());
        key
    };

    for name in ["tree", "data", "bitfield", "oplog", "header", "mark", "group"] {
        assert!(!dir.path().join(name).exists(), "{name}");
    }
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);

    let storage = Storage::new_disk(&dir.path().to_path_buf(), false).await?;
    assert!(HypercoreBuilder::new(storage).key(key).open(true).build().await.is_err());
    Ok(())
}

#[test(async_test)]
async fn builder_exposes_current_wait_timeout_and_active_defaults() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage)
        .wait(false)
        .timeout(123)
        .active(false)
        .build()
        .await?;
    assert!(!core.wait());
    assert_eq!(core.timeout(), 123);
    assert!(!core.active());
    core.set_wait(true);
    core.set_timeout(456);
    core.set_active(true);
    assert!(core.wait());
    assert_eq!(core.timeout(), 456);
    assert!(core.active());
    Ok(())
}

#[test(async_test)]
async fn snapshot_isolated_from_source_truncation_and_append() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"a").await?;
    core.append(b"b").await?;
    core.append(b"c").await?;
    let mut snapshot = core.snapshot().await?;
    let snapshot_hash = snapshot.tree_hash(snapshot.length()).await?;

    core.truncate(1).await?;
    core.append(b"replacement").await?;

    assert_eq!(snapshot.length(), 3);
    assert_eq!(snapshot.get(0).await?.as_deref(), Some(b"a".as_slice()));
    assert_eq!(snapshot.get(1).await?.as_deref(), Some(b"b".as_slice()));
    assert_eq!(snapshot.get(2).await?.as_deref(), Some(b"c".as_slice()));
    assert_eq!(snapshot.tree_hash(snapshot.length()).await?, snapshot_hash);
    assert!(!snapshot.writable());
    assert!(snapshot.append(b"nope").await.is_err());
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test(async_test)]
async fn group_is_persistent_and_immutable() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().to_path_buf();
    let group = [7u8; 32];
    let mut core = HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
        .group(group)
        .build()
        .await?;
    assert_eq!(core.group(), Some(group));
    core.set_group(group).await?;
    assert!(core.set_group([8u8; 32]).await.is_err());
    core.close().await?;

    let reopened = HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
        .build()
        .await?;
    assert_eq!(reopened.group(), Some(group));
    Ok(())
}

#[cfg(feature = "replication")]
#[test(async_test)]
async fn group_head_updates_follow_append_and_truncate() -> anyhow::Result<()> {
    use hypercore::replication::events::Event;
    let group = [9u8; 32];
    let mut core = HypercoreBuilder::new(Storage::new_memory().await?)
        .group(group)
        .build()
        .await?;
    let mut events = core.event_subscribe();
    core.append(b"a").await?;
    let mut group_heads = Vec::new();
    for _ in 0..3 {
        if let Ok(Event::GroupUpdate(update)) = events.recv().await { group_heads.push(update); }
    }
    assert_eq!(group_heads.len(), 1);
    assert_eq!(group_heads[0].group, group);
    assert_eq!(group_heads[0].head.length, 1);
    core.truncate(0).await?;
    loop {
        if let Ok(Event::GroupUpdate(update)) = events.recv().await {
            assert_eq!(update.head.length, 0);
            assert_eq!(update.head.fork, 1);
            break;
        }
    }
    Ok(())
}
