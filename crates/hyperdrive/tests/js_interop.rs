#![cfg(feature = "js_interop_tests")]

mod common;

use common::{node_runtime, oracle_dir};
use hypercore::Corestore;
use hyperdrive_rs::{Hyperdrive, PutOptions, WriteOptions};
use serde_json::{Value, json};
use std::process::Command;

fn normalize_integral_json_numbers(value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                normalize_integral_json_numbers(value);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                normalize_integral_json_numbers(value);
            }
        }
        Value::Number(number) => {
            if number.is_f64()
                && let Some(value) = number.as_f64()
                && value.fract() == 0.0
                && value >= i64::MIN as f64
                && value <= i64::MAX as f64
            {
                *number = serde_json::Number::from(value as i64);
            }
        }
        _ => {}
    }
}

fn run_js(reference: &str, mode: &str, storage: &std::path::Path, key: Option<[u8; 32]>) -> Value {
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/js/corestore-interop.js");
    let mut command = Command::new(node_runtime());
    command
        .arg(script)
        .arg(mode)
        .arg(storage)
        .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/js"));
    if std::path::Path::new(reference).join("index.js").is_file() {
        command.env("HYPERDRIVE_JS_DIR", reference);
    }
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
    let reference = oracle_dir().to_string_lossy().into_owned();
    let storage = tempfile::tempdir().unwrap();
    let created = run_js(&reference, "create", storage.path(), None);
    let key: [u8; 32] = hex::decode(created["key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let content_key = created["contentKey"].as_str().unwrap().to_owned();

    {
        let store = Corestore::open(storage.path()).unwrap();
        assert_eq!(Hyperdrive::get_drive_key(&store).await.unwrap(), key);
        store.close().await.unwrap();
    }

    {
        let drive = Hyperdrive::open_corestore(storage.path(), key)
            .await
            .unwrap();
        assert_eq!(hex::encode(drive.content_key()), content_key);
        let manifest = drive.metadata_core().manifest().await.unwrap().unwrap();
        let content_manifest = Hyperdrive::get_content_manifest(&manifest, &key).unwrap();
        assert_eq!(
            Hyperdrive::get_content_key(&manifest, &key)
                .unwrap()
                .unwrap(),
            drive.content_key()
        );
        assert_eq!(
            hypercore::hypercore_key(&content_manifest, false).unwrap(),
            drive.content_key()
        );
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
    use hyperdrive_rs::{
        EntriesOptions, ListOptions, ListReadOptions, ReadOptions, ReadStreamOptions,
    };

    let reference = oracle_dir().to_string_lossy().into_owned();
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
    writer.write(b"b").await.unwrap();
    let stream_entry = writer.finish().await.unwrap();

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

    drive
        .put("/dedup", b"old", PutOptions::default())
        .await
        .unwrap();
    let dedup_before = drive.content_core().length().await.unwrap();
    let mut dedup_writer = drive
        .create_write_stream_with_options(
            "/dedup",
            WriteOptions {
                put: PutOptions::default(),
                dedup: true,
                block_map: false,
            },
        )
        .await
        .unwrap();
    dedup_writer.write(b"old").await.unwrap();
    dedup_writer.write(b"new").await.unwrap();
    let dedup_entry = dedup_writer.finish().await.unwrap();
    let dedup_content = drive.get("/dedup").await.unwrap().unwrap();
    let dedup_result = json!({
        "blockMap": dedup_entry.value.blob.as_ref().unwrap().is_block_map(),
        "blockLength": dedup_entry.value.blob.as_ref().unwrap().block_length,
        "content": String::from_utf8(dedup_content).unwrap(),
        "growth": drive.content_core().length().await.unwrap() - dedup_before,
    });

    drive
        .put("/wait-local", b"wait-local", PutOptions::default())
        .await
        .unwrap();
    drive.clear("/wait-local").await.unwrap();
    let nowait_error = match drive
        .get_with_options(
            "/wait-local",
            ReadOptions {
                wait: false,
                timeout_ms: 0,
            },
        )
        .await
    {
        Err(hyperdrive_rs::Error::BlockNotAvailable) => Some("BLOCK_NOT_AVAILABLE".to_string()),
        Err(error) => Some(error.to_string()),
        Ok(_) => None,
    };

    drive
        .put("/ignored/a", b"ignored-a", PutOptions::default())
        .await
        .unwrap();
    drive
        .put("/visible", b"visible", PutOptions::default())
        .await
        .unwrap();
    let ignored_list = drive
        .list_with_options(
            "/",
            ListReadOptions {
                ignore: vec!["ignored".into()],
                ..ListReadOptions::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.key)
        .collect::<Vec<_>>();

    let batch_after = drive.get("/batch").await.unwrap();
    let has_before_clear = drive.has("/batch").await.unwrap();
    drive.clear("/batch").await.unwrap();
    let has_after_clear = drive.has("/batch").await.unwrap();
    let mut monitor = drive.monitor(Some("/stream")).await.unwrap();
    let monitor_initial = monitor.snapshot().await.unwrap();
    let monitor_json = json!({
        "peers": monitor_initial.peers,
        "upload": {
            "blocks": monitor_initial.upload.blocks,
            "monitoringBytes": monitor_initial.upload.monitoring_bytes,
            "targetBytes": monitor_initial.upload.target_bytes,
            "targetBlocks": monitor_initial.upload.target_blocks
        },
        "download": {
            "blocks": monitor_initial.download.blocks,
            "monitoringBytes": monitor_initial.download.monitoring_bytes,
            "targetBytes": monitor_initial.download.target_bytes,
            "targetBlocks": monitor_initial.download.target_blocks
        }
    });
    monitor.close();
    let historical_b = checkout.get("/b").await.unwrap();
    let historical_c = checkout.get("/c").await.unwrap();
    checkout.close().await.unwrap();

    drive.truncate(previous, None).await.unwrap();

    let mirror_src = Hyperdrive::memory().await.unwrap();
    let mirror_dst = Hyperdrive::memory().await.unwrap();
    mirror_src
        .put("/same", b"same", PutOptions::default())
        .await
        .unwrap();
    mirror_dst
        .put("/same", b"same", PutOptions::default())
        .await
        .unwrap();
    mirror_src
        .put("/change", b"new", PutOptions::default())
        .await
        .unwrap();
    mirror_dst
        .put("/change", b"old", PutOptions::default())
        .await
        .unwrap();
    mirror_src
        .put(
            "/meta",
            b"payload",
            PutOptions {
                executable: true,
                metadata: Some(json!({"v": 2})),
            },
        )
        .await
        .unwrap();
    let old_meta = mirror_dst
        .put(
            "/meta",
            b"payload",
            PutOptions {
                executable: false,
                metadata: Some(json!({"v": 1})),
            },
        )
        .await
        .unwrap();
    mirror_dst
        .put("/remove", b"remove", PutOptions::default())
        .await
        .unwrap();
    mirror_src.symlink("/link", "/same", None).await.unwrap();
    let mirror_changes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let changes_out = mirror_changes.clone();
    let mirror_report = mirror_src
        .mirror(
            &mirror_dst,
            hyperdrive_rs::MirrorOptions {
                batch: true,
                include_equals: true,
                on_change: Some(std::sync::Arc::new(move |change| {
                    let op = match change.operation {
                        hyperdrive_rs::MirrorOperation::Add => "add",
                        hyperdrive_rs::MirrorOperation::Remove => "remove",
                        hyperdrive_rs::MirrorOperation::Change => "change",
                        hyperdrive_rs::MirrorOperation::Equal => "equal",
                    };
                    changes_out.lock().unwrap().push(op.to_string());
                })),
                ..hyperdrive_rs::MirrorOptions::default()
            },
        )
        .await
        .unwrap();
    let mirrored_meta = mirror_dst.entry("/meta", false).await.unwrap().unwrap();
    let mut mirror_change_names = mirror_changes.lock().unwrap().clone();
    mirror_change_names.sort();
    let mirror_json = json!({
        "count": {
            "files": mirror_report.count.files,
            "add": mirror_report.count.add,
            "remove": mirror_report.count.remove,
            "change": mirror_report.count.change
        },
        "bytesRemoved": mirror_report.bytes_removed,
        "bytesAdded": mirror_report.bytes_added,
        "changes": mirror_change_names,
        "change": String::from_utf8(mirror_dst.get("/change").await.unwrap().unwrap()).unwrap(),
        "removed": mirror_dst.get("/remove").await.unwrap().map(|bytes| String::from_utf8(bytes).unwrap()),
        "link": mirror_dst.entry("/link", false).await.unwrap().unwrap().value.linkname,
        "meta": mirrored_meta.value.metadata,
        "executable": mirrored_meta.value.executable,
        "retainedBlob": mirrored_meta.value.blob == old_meta.value.blob
    });

    let mirror_dedup_src = Hyperdrive::memory().await.unwrap();
    let mirror_dedup_dst = Hyperdrive::memory().await.unwrap();
    let mut mirror_payload = vec![0u8; 4 * 1024 * 1024];
    let mut mirror_state = 0x1234_5678u32;
    for byte in &mut mirror_payload {
        mirror_state ^= mirror_state << 13;
        mirror_state ^= mirror_state >> 17;
        mirror_state ^= mirror_state << 5;
        *byte = mirror_state as u8;
    }
    mirror_dedup_src
        .put("/large", &mirror_payload, PutOptions::default())
        .await
        .unwrap();
    let mirror_dedup_before = mirror_dedup_dst.content_core().length().await.unwrap();
    let (_, mirror_dedup_first_progress) = mirror_dedup_src
        .mirror_with_progress(
            &mirror_dedup_dst,
            hyperdrive_rs::MirrorOptions {
                dedup: true,
                preload: true,
                progress: true,
                ..hyperdrive_rs::MirrorOptions::default()
            },
        )
        .await
        .unwrap();
    let mirror_dedup_first_growth =
        mirror_dedup_dst.content_core().length().await.unwrap() - mirror_dedup_before;

    mirror_payload[2_000_000] ^= 1;
    mirror_dedup_src
        .put("/large", &mirror_payload, PutOptions::default())
        .await
        .unwrap();
    let mirror_dedup_before = mirror_dedup_dst.content_core().length().await.unwrap();
    let (_, mirror_dedup_second_progress) = mirror_dedup_src
        .mirror_with_progress(
            &mirror_dedup_dst,
            hyperdrive_rs::MirrorOptions {
                dedup: true,
                preload: true,
                progress: true,
                ..hyperdrive_rs::MirrorOptions::default()
            },
        )
        .await
        .unwrap();
    let mirror_dedup_entry = mirror_dedup_dst
        .entry("/large", false)
        .await
        .unwrap()
        .unwrap();
    let mirror_dedup_content = mirror_dedup_dst.get("/large").await.unwrap().unwrap();
    let mirror_dedup_json = json!({
        "firstGrowth": mirror_dedup_first_growth,
        "secondGrowth": mirror_dedup_dst.content_core().length().await.unwrap() - mirror_dedup_before,
        "blockMap": mirror_dedup_entry.value.blob.as_ref().unwrap().is_block_map(),
        "contentMatches": mirror_dedup_content == mirror_payload,
        "firstPreloaded": mirror_dedup_first_progress.preloaded,
        "firstProgress": mirror_dedup_first_progress.download_progress,
        "secondPreloaded": mirror_dedup_second_progress.preloaded,
        "secondProgress": mirror_dedup_second_progress.download_progress
    });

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
        "streamBlockLength": stream_entry.value.blob.as_ref().unwrap().block_length,
        "dedup": dedup_result,
        "nowaitError": nowait_error,
        "ignoredList": ignored_list,
        "hasBeforeClear": has_before_clear,
        "hasAfterClear": has_after_clear,
        "monitorInitial": monitor_json,
        "afterTruncate": {
            "version": drive.version().await.unwrap(),
            "blobs": drive.content_core().length().await.unwrap(),
            "a": String::from_utf8(drive.get("/a").await.unwrap().unwrap()).unwrap(),
            "b": String::from_utf8(drive.get("/b").await.unwrap().unwrap()).unwrap(),
            "c": drive.get("/c").await.unwrap().map(|bytes| String::from_utf8(bytes).unwrap())
        },
        "mirror": mirror_json,
        "mirrorDedup": mirror_dedup_json
    });

    let mut rust = rust;
    let mut expected = expected;
    normalize_integral_json_numbers(&mut rust);
    normalize_integral_json_numbers(&mut expected);
    assert_eq!(rust, expected);

    // Keep the list/download facade in the oracle-enabled test graph too.
    assert!(
        drive
            .download("/", ListOptions::default())
            .await
            .unwrap()
            .done()
            .await
            .unwrap()
    );
}
