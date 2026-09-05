mod common;

use futures::StreamExt;
use hyperbee::{
    traverse::TraverseConfig, ChangeType, HistoryOptions, Hyperbee, HyperbeeError, PrefixedConfig,
};
use serde_json::json;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[tokio::test]
async fn prefixed_batch_checkout_diff_and_history_match_view_semantics() -> common::Result<()> {
    let reference = common::js::run_oracle_script("prefixed-oracle.cjs")?;
    let expected: serde_json::Value = serde_json::from_slice(&reference.stdout)?;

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

    let mut checkout_keys = Vec::new();
    let mut entries = checkout
        .create_read_stream(TraverseConfig::default())
        .await?;
    while let Some(entry) = entries.next().await {
        checkout_keys.push(hex(&entry?.key));
    }

    let diff_stream = sub
        .create_diff_stream(version, TraverseConfig::default())
        .await?;
    futures::pin_mut!(diff_stream);
    let mut diff = Vec::new();
    while let Some(change) = diff_stream.next().await {
        let change = change?;
        diff.push(json!({
            "left": change.left.as_ref().map(|entry| hex(&entry.key)),
            "right": change.right.as_ref().map(|entry| hex(&entry.key)),
        }));
    }

    let history_stream = sub.create_history_stream(HistoryOptions::default()).await?;
    futures::pin_mut!(history_stream);
    let mut history = Vec::new();
    while let Some(entry) = history_stream.next().await {
        let entry = entry?;
        history.push(json!({
            "type": match entry.change { ChangeType::Put => "put", ChangeType::Del => "del" },
            "key": hex(&entry.entry.key),
        }));
    }

    let mut watch = Box::pin(sub.watch());
    let watch_error = match watch.next().await {
        Some(Err(HyperbeeError::InvalidArgument(message))) => message,
        other => panic!("unexpected prefixed watch result: {other:?}"),
    };
    let get_and_watch_error = match sub.get_and_watch(b"a").await {
        Err(HyperbeeError::InvalidArgument(message)) => message,
        Ok(_) => panic!("prefixed getAndWatch unexpectedly succeeded"),
        Err(error) => panic!("unexpected prefixed getAndWatch error: {error}"),
    };

    let actual = json!({
        "version": version,
        "checkoutKeys": checkout_keys,
        "diff": diff,
        "history": history,
        "watchError": watch_error,
        "getAndWatchError": get_and_watch_error,
    });
    assert_eq!(actual, expected);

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
