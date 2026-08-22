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
