use futures::StreamExt;
use hyperbee::{traverse::TraverseConfig, HistoryOptions, Hyperbee, HyperbeeError, PrefixedConfig};

#[tokio::test]
async fn prefixed_batch_checkout_diff_and_history_match_view_semantics() -> Result<(), HyperbeeError>
{
    let bee = Hyperbee::from_ram().await?;
    let sub = bee.sub(b"sub", PrefixedConfig::default());

    bee.put(b"outside", Some(b"root")).await?;
    let batch = sub.batch().await?;
    batch.put(b"a", Some(b"one")).await?;
    batch.put(b"b", Some(b"two")).await?;
    assert_eq!(batch.get(b"a").await?.unwrap().key, b"a");
    assert!(sub.get(b"a").await?.is_none());
    batch.flush().await?;

    let version = sub.version().await?;
    let checkout = sub.checkout(version).await?;
    sub.put(b"c", Some(b"three")).await?;

    let mut keys = Vec::new();
    let mut entries = checkout
        .create_read_stream(TraverseConfig::default())
        .await?;
    while let Some(entry) = entries.next().await {
        keys.push(entry?.key);
    }
    assert_eq!(keys, [b"a".to_vec(), b"b".to_vec()]);

    let diff = sub
        .create_diff_stream(version, TraverseConfig::default())
        .await?;
    futures::pin_mut!(diff);
    let change = diff.next().await.transpose()?.expect("one sub change");
    assert_eq!(change.left.as_ref().unwrap().key, b"c");
    assert!(diff.next().await.is_none());

    let history = sub.create_history_stream(HistoryOptions::default()).await?;
    futures::pin_mut!(history);
    let mut seen = Vec::new();
    while let Some(entry) = history.next().await {
        let entry = entry?;
        if matches!(entry.entry.key.as_slice(), b"a" | b"b" | b"c") {
            seen.push(entry.entry.key);
        }
    }
    assert_eq!(seen, [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);

    checkout.close().await?;
    Ok(())
}

#[tokio::test]
async fn prefixed_watch_is_rejected_like_javascript() -> Result<(), HyperbeeError> {
    let bee = Hyperbee::from_ram().await?;
    let sub = bee.sub(b"sub", PrefixedConfig::default());
    let mut watch = Box::pin(sub.watch());
    assert!(matches!(
        watch.next().await,
        Some(Err(HyperbeeError::InvalidArgument(message)))
            if message == "Can only watch the main bee instance"
    ));
    Ok(())
}
