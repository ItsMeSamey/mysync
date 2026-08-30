#![cfg(feature = "js_interop_tests")]

use hyperdrive_rs::{Hyperdrive, PutOptions};
use serde_json::{Value, json};
use std::process::Command;

fn run_js(reference: &str, mode: &str, storage: &std::path::Path, key: Option<[u8; 32]>) -> Value {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/js/corestore-interop.js");
    let mut command = Command::new("node");
    command
        .arg(script)
        .arg(mode)
        .arg(storage)
        .env("HYPERDRIVE_JS_DIR", reference);
    if let Some(key) = key {
        command.arg(hex::encode(key));
    }
    let output = command.output().expect("run Node.js Hyperdrive oracle");
    assert!(
        output.status.success(),
        "JavaScript oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("JSON oracle output")
}

#[tokio::test]
async fn javascript_corestore_and_rust_are_bidirectionally_compatible() {
    let Ok(reference) = std::env::var("HYPERDRIVE_JS_DIR") else {
        eprintln!("skipping: set HYPERDRIVE_JS_DIR to a Hyperdrive 13.3.3 checkout");
        return;
    };
    let storage = tempfile::tempdir().unwrap();
    let created = run_js(&reference, "create", storage.path(), None);
    let key: [u8; 32] = hex::decode(created["key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let content_key = created["contentKey"].as_str().unwrap().to_owned();

    {
        let drive = Hyperdrive::open_corestore(storage.path(), key)
            .await
            .unwrap();
        assert_eq!(hex::encode(drive.content_key()), content_key);
        assert_eq!(
            drive.get("/from-js.txt").await.unwrap().unwrap(),
            b"written by JavaScript"
        );
        let entry = drive.entry("/from-js.txt", false).await.unwrap().unwrap();
        assert!(entry.value.executable);
        assert_eq!(entry.value.metadata, Some(json!({ "runtime": "js" })));
        drive
            .put(
                "/from-rust.txt",
                b"written by Rust",
                PutOptions {
                    metadata: Some(json!({ "runtime": "rust" })),
                    ..PutOptions::default()
                },
            )
            .await
            .unwrap();
    }

    let verified = run_js(&reference, "verify", storage.path(), Some(key));
    assert_eq!(verified["data"], "written by Rust");
    assert_eq!(verified["metadata"], json!({ "runtime": "rust" }));
    assert_eq!(verified["contentKey"], content_key);
}

#[tokio::test]
async fn current_javascript_feature_semantics_match_rust() {
    use futures::StreamExt;
    use hyperdrive_rs::{EntriesOptions, ListOptions, ReadStreamOptions};

    let Ok(reference) = std::env::var("HYPERDRIVE_JS_DIR") else {
        eprintln!("skipping: set HYPERDRIVE_JS_DIR to a Hyperdrive 13.3.3 checkout");
        return;
    };
    let js_storage = tempfile::tempdir().unwrap();
    let expected = run_js(&reference, "features", js_storage.path(), None);

    let drive = Hyperdrive::memory().await.unwrap();
    drive.put("/a", b"a", PutOptions::default()).await.unwrap();
    drive
        .put("/b", b"old-b", PutOptions::default())
        .await
        .unwrap();
    let previous = drive.version().await.unwrap();
    let blobs_at_previous = drive.get_blobs_length_at(previous).await.unwrap();
    let checkout = drive.checkout(previous).await.unwrap();

    drive.delete("/a").await.unwrap();
    drive
        .put("/b", b"new-b", PutOptions::default())
        .await
        .unwrap();
    drive.put("/c", b"c", PutOptions::default()).await.unwrap();

    let entries = drive
        .entries(EntriesOptions {
            gte: Some("/b".into()),
            lt: Some("/d".into()),
            ..EntriesOptions::default()
        })
        .await
        .unwrap()
        .into_iter()
        .map(|entry| Value::String(entry.key))
        .collect::<Vec<_>>();
    let diff = drive
        .diff(previous, "/")
        .await
        .unwrap()
        .into_iter()
        .map(|change| {
            json!([
                change.left.map(|entry| entry.key),
                change.right.map(|entry| entry.key)
            ])
        })
        .collect::<Vec<_>>();

    let batch = drive.batch().await.unwrap();
    batch
        .put("/batch", b"batch", PutOptions::default())
        .await
        .unwrap();
    batch.symlink("/batch-link", "/batch", None).await.unwrap();
    let batch_before = drive.get("/batch").await.unwrap();
    let batch_pending = batch.get("/batch").await.unwrap();
    batch.flush().await.unwrap();

    let mut writer = drive
        .create_write_stream(
            "/stream",
            PutOptions {
                executable: true,
                metadata: Some(json!({"streamed": true})),
            },
        )
        .await
        .unwrap();
    writer.write(&vec![b'a'; 65_535]).await.unwrap();
    writer.write(b"bcdef").await.unwrap();
    writer.finish().await.unwrap();

    let stream = drive
        .create_read_stream(
            "/stream",
            ReadStreamOptions {
                start: 65_534,
                length: Some(5),
                ..ReadStreamOptions::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    let mut streamed = Vec::new();
    for chunk in stream.collect::<Vec<_>>().await {
        streamed.extend_from_slice(&chunk.unwrap());
    }

    let batch_after = drive.get("/batch").await.unwrap();
    let has_before_clear = drive.has("/batch").await.unwrap();
    drive.clear("/batch").await.unwrap();
    let has_after_clear = drive.has("/batch").await.unwrap();
    let historical_b = checkout.get("/b").await.unwrap();
    let historical_c = checkout.get("/c").await.unwrap();
    checkout.close().await.unwrap();

    drive.truncate(previous, None).await.unwrap();
    let rust = json!({
        "previous": previous,
        "blobsAtPrevious": blobs_at_previous,
        "entries": entries,
        "diff": diff,
        "historicalB": String::from_utf8(historical_b.unwrap()).unwrap(),
        "historicalC": historical_c.map(|bytes| String::from_utf8(bytes).unwrap()),
        "batchBefore": batch_before.map(|bytes| String::from_utf8(bytes).unwrap()),
        "batchPending": String::from_utf8(batch_pending.unwrap()).unwrap(),
        "batchAfter": String::from_utf8(batch_after.unwrap()).unwrap(),
        "stream": String::from_utf8(streamed).unwrap(),
        "hasBeforeClear": has_before_clear,
        "hasAfterClear": has_after_clear,
        "afterTruncate": {
            "version": drive.version().await.unwrap(),
            "blobs": drive.content_core().length().await.unwrap(),
            "a": String::from_utf8(drive.get("/a").await.unwrap().unwrap()).unwrap(),
            "b": String::from_utf8(drive.get("/b").await.unwrap().unwrap()).unwrap(),
            "c": drive.get("/c").await.unwrap().map(|bytes| String::from_utf8(bytes).unwrap())
        }
    });

    assert_eq!(rust, expected);

    // Keep the list/download facade in the oracle-enabled test graph too.
    assert!(drive
        .download("/", ListOptions::default())
        .await
        .unwrap()
        .done()
        .await
        .unwrap());
}
