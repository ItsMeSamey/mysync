pub mod common;

use anyhow::Result;
use common::{create_hypercore, get_test_key_pair, open_hypercore, storage_contains_data};
#[cfg(feature = "shared-core")]
use hypercore::replication::{SessionOptions, SharedCore};
use hypercore::{
    AppendOptions, HypercoreBuilder, MAX_SUGGESTED_BLOCK_SIZE, Storage, TruncateOptions,
    default_signer_manifest,
};
use tempfile::Builder;
use test_log::test;

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
fn named_session_path(root: &std::path::Path, name: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(name.as_bytes());
    let encoded: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    root.join("sessions").join(encoded)
}

#[cfg(feature = "async-std")]
use async_std::test as async_test;
#[cfg(feature = "tokio")]
use tokio::test as async_test;

#[cfg(feature = "shared-core")]
#[test(async_test)]
async fn persistent_named_batch_reopens_with_uncommitted_tail() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_named_batch").tempdir()?;
    let path = dir.path().to_path_buf();
    let mut root = HypercoreBuilder::new(Storage::new_disk(&path, true).await?)
        .build()
        .await?;
    root.append_batch([b"a".as_slice(), b"b", b"c"]).await?;
    let core = SharedCore::from(root);
    let batch = core
        .session(SessionOptions {
            name: Some("batch".into()),
            ..SessionOptions::default()
        })
        .await?;
    batch.append_batch([b"d".as_slice(), b"e", b"f"]).await?;
    assert_eq!(batch.length().await?, 6);
    batch.close().await?;
    core.close().await?;

    let reopened = SharedCore::from(
        HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
            .open(true)
            .build()
            .await?,
    );
    let batch = reopened
        .session(SessionOptions {
            name: Some("batch".into()),
            ..SessionOptions::default()
        })
        .await?;
    assert_eq!(batch.length().await?, 6);
    assert_eq!(batch.byte_length().await?, 6);
    assert_eq!(batch.get(5).await?.as_deref(), Some(b"f".as_slice()));
    batch.close().await?;
    reopened.close().await?;
    Ok(())
}

#[cfg(feature = "shared-core")]
#[test(async_test)]
async fn persistent_named_session_rebases_to_current_parent_fork_on_reopen() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_named_rebase").tempdir()?;
    let path = dir.path().to_path_buf();
    let mut root = HypercoreBuilder::new(Storage::new_disk(&path, true).await?)
        .build()
        .await?;
    root.append_batch([b"a".as_slice(), b"b"]).await?;
    let core = SharedCore::from(root);
    let named = core
        .session(SessionOptions {
            name: Some("named".into()),
            ..SessionOptions::default()
        })
        .await?;
    named.append(b"N").await?;

    core.truncate(1, None).await?;
    core.append(b"Q").await?;
    assert_eq!(core.info().await?.fork, 1);
    assert_eq!(named.info().await?.fork, 0);
    assert_eq!(named.get(1).await?.as_deref(), Some(b"Q".as_slice()));
    assert_eq!(named.get(2).await?.as_deref(), Some(b"N".as_slice()));

    named.close().await?;
    core.close().await?;

    let reopened = SharedCore::from(
        HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
            .open(true)
            .build()
            .await?,
    );
    let named = reopened
        .session(SessionOptions {
            name: Some("named".into()),
            ..SessionOptions::default()
        })
        .await?;
    assert_eq!(reopened.info().await?.fork, 1);
    assert_eq!(named.info().await?.fork, 1);
    assert_eq!(named.signed_length().await?, 2);
    assert_eq!(named.get(0).await?.as_deref(), Some(b"a".as_slice()));
    assert_eq!(named.get(1).await?.as_deref(), Some(b"Q".as_slice()));
    assert_eq!(named.get(2).await?.as_deref(), Some(b"N".as_slice()));
    named.close().await?;
    reopened.close().await?;
    Ok(())
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
#[test(async_test)]
async fn corrupt_persisted_named_base_beyond_branch_length_is_rejected() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_named_corrupt_base")
        .tempdir()?;
    let path = dir.path().to_path_buf();
    let mut root = HypercoreBuilder::new(Storage::new_disk(&path, true).await?)
        .build()
        .await?;
    root.append_batch([b"a".as_slice(), b"b", b"c"]).await?;
    let core = SharedCore::from(root);
    let batch = core
        .session(SessionOptions {
            name: Some("batch".into()),
            ..SessionOptions::default()
        })
        .await?;
    batch.append(b"d").await?;
    batch.close().await?;
    core.close().await?;

    std::fs::write(
        named_session_path(&path, "batch").join("session-base"),
        u64::MAX.to_le_bytes(),
    )?;

    let reopened = SharedCore::from(
        HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
            .open(true)
            .build()
            .await?,
    );
    let error = reopened
        .session(SessionOptions {
            name: Some("batch".into()),
            ..SessionOptions::default()
        })
        .await
        .expect_err("corrupt named dependency must not be trusted");
    assert!(matches!(
        error,
        hypercore::HypercoreError::CorruptStorage { .. }
    ));
    Ok(())
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
#[test(async_test)]
async fn named_commit_does_not_report_failure_after_parent_already_changed() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_named_commit_metadata_failure")
        .tempdir()?;
    let path = dir.path().to_path_buf();
    let mut root = HypercoreBuilder::new(Storage::new_disk(&path, true).await?)
        .build()
        .await?;
    root.append(b"a").await?;
    let core = SharedCore::from(root);
    let batch = core
        .session(SessionOptions {
            name: Some("batch".into()),
            ..SessionOptions::default()
        })
        .await?;
    batch.append(b"b").await?;

    let metadata = named_session_path(&path, "batch").join("session-base");
    std::fs::remove_file(&metadata)?;
    std::fs::create_dir(&metadata)?;

    let outcome = core
        .commit(&batch, None)
        .await?
        .expect("compatible named branch should commit");
    assert_eq!(outcome.length, 2);
    assert_eq!(core.length().await?, 2);
    assert_eq!(batch.signed_length().await?, 2);
    assert_eq!(core.get(1).await?.as_deref(), Some(b"b".as_slice()));
    Ok(())
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
#[test(async_test)]
async fn missing_named_base_does_not_trust_current_parent_length() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_named_missing_base")
        .tempdir()?;
    let path = dir.path().to_path_buf();
    let mut root = HypercoreBuilder::new(Storage::new_disk(&path, true).await?)
        .build()
        .await?;
    root.append_batch([b"a".as_slice(), b"b", b"c"]).await?;
    let core = SharedCore::from(root);
    let batch = core
        .session(SessionOptions {
            name: Some("batch".into()),
            ..SessionOptions::default()
        })
        .await?;
    batch.append(b"branch-tail").await?;
    batch.close().await?;
    core.close().await?;

    std::fs::remove_file(named_session_path(&path, "batch").join("session-base"))?;

    let mut root = HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
        .open(true)
        .build()
        .await?;
    root.append(b"parent-tail").await?;
    let reopened = SharedCore::from(root);
    let batch = reopened
        .session(SessionOptions {
            name: Some("batch".into()),
            ..SessionOptions::default()
        })
        .await?;

    assert!(reopened.commit(&batch, None).await?.is_none());
    assert_eq!(
        reopened.get(3).await?.as_deref(),
        Some(b"parent-tail".as_slice())
    );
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
        core.set_user_data("large", Some(expected.clone())).await?;
    }

    assert!(std::fs::metadata(dir.path().join("header"))?.len() >= expected.len() as u64);
    assert!(std::fs::metadata(dir.path().join("oplog"))?.len() <= 8192);

    let mut core = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert_eq!(core.get_user_data("large").await?, Some(expected.clone()));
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
    let mut core = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert_eq!(core.get_user_data("large").await?, Some(expected.clone()));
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
    let core = HypercoreBuilder::new(storage)
        .key(key)
        .compat(false)
        .build()
        .await?;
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
async fn encrypted_append_limit_includes_encryption_padding() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage)
        .encryption_key([7u8; 32])
        .build()
        .await?;

    let accepted = vec![0xabu8; MAX_SUGGESTED_BLOCK_SIZE - 8];
    let outcome = core.append(&accepted).await?;
    assert_eq!(outcome.length, 1);
    assert_eq!(core.byte_length(), (MAX_SUGGESTED_BLOCK_SIZE - 8) as i64);
    assert_eq!(core.encoded_byte_length(), MAX_SUGGESTED_BLOCK_SIZE as u64);
    assert_eq!(core.get(0).await?.as_deref(), Some(accepted.as_slice()));

    let rejected = vec![0xcdu8; MAX_SUGGESTED_BLOCK_SIZE - 7];
    assert!(core.append(&rejected).await.is_err());
    assert_eq!(core.length(), 1);
    Ok(())
}

#[test(async_test)]
async fn enabling_encryption_over_short_plaintext_matches_javascript_logical_lengths() -> Result<()>
{
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"abc").await?;
    assert_eq!(core.byte_length(), 3);

    core.set_encryption_key([11u8; 32]);
    assert_eq!(core.byte_length(), -5);
    assert_eq!(core.get(0).await?, Some(Vec::new()));
    assert_eq!(core.encoded_byte_length(), 3);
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
            AppendOptions {
                writable: true,
                ..AppendOptions::default()
            },
        )
        .await?;

    assert_eq!(outcome.length, 1);
    assert_eq!(
        core.get(0).await?.as_deref(),
        Some(b"unsigned-local".as_slice())
    );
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
        .truncate_with_options(
            0,
            TruncateOptions {
                fork: Some(fork),
                ..TruncateOptions::default()
            },
        )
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
            AppendOptions {
                writable: true,
                ..AppendOptions::default()
            },
        )
        .await?;
        assert_eq!(core.signed_length(), 1);
    }

    let mut reopened = open_hypercore(&dir.path().to_string_lossy()).await?;
    assert_eq!(reopened.length(), 1);
    assert_eq!(reopened.signed_length(), 1);
    assert_eq!(
        reopened.get(0).await?.as_deref(),
        Some(b"unsigned".as_slice())
    );
    Ok(())
}

#[test(async_test)]
async fn zero_length_block_survives_prefix_clear_and_reopen() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_empty_after_clear")
        .tempdir()?;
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
    assert_ne!(
        wrong.public.to_bytes(),
        core.manifest().unwrap().signers[0].public_key
    );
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
    let dir = Builder::new()
        .prefix("hypercore_empty_append_flush")
        .tempdir()?;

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
    let mut reopened = HypercoreBuilder::new(storage)
        .key(key)
        .open(true)
        .build()
        .await?;
    assert_eq!(reopened.length(), 4);
    for i in 0..4 {
        assert_eq!(
            reopened.get(i).await?.as_deref(),
            Some([b'0' + i as u8].as_slice())
        );
    }
    Ok(())
}

#[test(async_test)]
async fn lifecycle_close_is_idempotent_and_blocks_operations() -> Result<()> {
    let storage = Storage::new_memory().await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"hello").await?;
    let key = *core.key();
    core.close().await?;
    core.close().await?;
    assert!(core.closed());
    assert!(!core.active());
    assert!(!core.writable());
    assert_eq!(*core.key(), key);
    assert_eq!(core.length(), 0);
    assert_eq!(core.signed_length(), 0);
    assert_eq!(core.byte_length(), 0);
    assert_eq!(core.contiguous_length(), 0);
    assert_eq!(core.remote_contiguous_length(), 0);
    assert_eq!(core.fork(), 0);
    assert_eq!(core.recovering(), 0);
    let info = core.info();
    assert_eq!(info.length, 0);
    assert_eq!(info.byte_length, 0);
    assert_eq!(info.contiguous_length, 0);
    assert_eq!(info.fork, 0);
    // Hypercore JS resolves seek offsets that are already derivable from the
    // in-memory Merkle roots before it checks the closed-session state.
    assert_eq!(core.seek(0).await?, Some((0, 0)));
    assert_eq!(core.seek(5).await?, Some((1, 0)));
    assert!(matches!(
        core.seek(6).await,
        Err(hypercore::HypercoreError::SessionClosed { .. })
    ));
    assert!(core.ready().await.is_ok());
    assert!(core.get(0).await.is_err());
    assert!(core.append(b"world").await.is_err());
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test(async_test)]
async fn closed_disk_info_hides_storage_usage_like_javascript() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_closed_info").tempdir()?;
    let storage = Storage::new_disk(&dir.path().to_path_buf(), true).await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"hello").await?;
    assert!(core.info_with_storage().await.storage.is_some());

    core.close().await?;
    let info = core.info_with_storage().await;
    assert_eq!(info.length, 0);
    assert_eq!(info.byte_length, 0);
    assert_eq!(info.contiguous_length, 0);
    assert_eq!(info.fork, 0);
    assert!(info.storage.is_none());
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

    for name in [
        "tree", "data", "bitfield", "oplog", "header", "mark", "group",
    ] {
        assert!(!dir.path().join(name).exists(), "{name}");
    }
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);

    let storage = Storage::new_disk(&dir.path().to_path_buf(), false).await?;
    assert!(
        HypercoreBuilder::new(storage)
            .key(key)
            .open(true)
            .build()
            .await
            .is_err()
    );
    Ok(())
}

#[cfg(all(not(target_arch = "wasm32"), unix))]
#[test(async_test)]
async fn failed_purge_still_closes_core() -> Result<()> {
    let dir = Builder::new().prefix("hypercore_purge_failure").tempdir()?;
    let path = dir.path().to_path_buf();
    let storage = Storage::new_disk(&path, true).await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"still here").await?;
    core.flush().await?;

    // Open file descriptors survive unlink on Unix. Replace the backing directory with a
    // regular file so purge deterministically fails at read_dir after releasing disk handles.
    std::fs::remove_dir_all(&path)?;
    std::fs::write(&path, b"not a directory")?;
    let purge_result = core.purge().await;

    assert!(purge_result.is_err());
    assert!(core.closed());
    assert!(!core.active());
    assert!(core.get(0).await.is_err());
    assert!(core.append(b"world").await.is_err());

    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test(async_test)]
async fn compaction_ignores_stale_legacy_temp_path() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_compact_failure")
        .tempdir()?;
    let path = dir.path().to_path_buf();
    let storage = Storage::new_disk(&path, true).await?;
    let mut core = HypercoreBuilder::new(storage).build().await?;
    core.append(b"before").await?;
    core.flush().await?;

    // Old versions used this predictable path. A stale entry there must neither block nor be
    // reused by compaction now that staging files are created under exclusive unique names.
    std::fs::create_dir(path.join("tree.compact-tmp"))?;
    core.compact().await?;

    assert_eq!(core.get(0).await?.as_deref(), Some(b"before".as_slice()));
    core.append(b"after").await?;
    assert_eq!(core.get(1).await?.as_deref(), Some(b"after".as_slice()));
    Ok(())
}

#[cfg(all(not(target_arch = "wasm32"), unix))]
#[test(async_test)]
async fn failed_compaction_reopen_closes_detached_core() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_compact_reopen_failure")
        .tempdir()?;
    let path = dir.path().to_path_buf();
    let mut core = HypercoreBuilder::new(Storage::new_disk(&path, true).await?)
        .build()
        .await?;
    core.append(b"still here").await?;
    core.flush().await?;

    // The live RandomAccessDisk handle still references the old inode on Unix, but reopening the
    // path after compaction will fail because the path is now a directory.
    std::fs::remove_file(path.join("data"))?;
    std::fs::create_dir(path.join("data"))?;

    assert!(core.compact().await.is_err());
    assert!(core.closed());
    assert!(matches!(
        core.get(0).await,
        Err(hypercore::HypercoreError::SessionClosed { .. })
    ));
    assert!(std::fs::read_dir(&path)?.all(|entry| {
        entry
            .ok()
            .and_then(|entry| entry.file_name().into_string().ok())
            .is_none_or(|name| !name.contains(".compact-tmp-"))
    }));
    core.purge().await?;
    Ok(())
}

#[test(async_test)]
async fn explicit_key_manifest_is_persisted_during_open() -> Result<()> {
    let dir = Builder::new()
        .prefix("hypercore_manifest_persist_open")
        .tempdir()?;
    let path = dir.path().to_path_buf();
    let key = [14; 32];
    let manifest = default_signer_manifest([15; 32]);

    let mut initial = HypercoreBuilder::new(Storage::new_disk(&path, true).await?)
        .key(key)
        .build()
        .await?;
    initial.close().await?;

    let opened = HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
        .key(key)
        .manifest(manifest.clone())
        .open(true)
        .build()
        .await?;
    assert_eq!(opened.manifest(), Some(&manifest));
    drop(opened);

    let reopened = HypercoreBuilder::new(Storage::new_disk(&path, false).await?)
        .key(key)
        .open(true)
        .build()
        .await?;
    assert_eq!(reopened.manifest(), Some(&manifest));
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
        if let Ok(Event::GroupUpdate(update)) = events.recv().await {
            group_heads.push(update);
        }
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
