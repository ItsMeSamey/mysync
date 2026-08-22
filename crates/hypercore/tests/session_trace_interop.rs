#![cfg(all(feature = "js_interop_tests", not(target_arch = "wasm32")))]

use std::process::Command;

use hypercore::{
    HypercoreBuilder, Storage,
    replication::{SessionOptions, SharedCore},
};

#[tokio::test]
async fn snapshot_session_trace_matches_javascript() {
    let output = Command::new("node")
        .arg("tests/js/session_trace.js")
        .env("NODE_PATH", ".tmp/jsref/node_modules")
        .output()
        .expect("run JavaScript session trace");
    assert!(
        output.status.success(),
        "JS trace failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = String::from_utf8(output.stdout).unwrap();

    let core = SharedCore::from(
        HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .build()
            .await
            .unwrap(),
    );
    core.append_batch([b"a".as_slice(), b"bb", b"ccc"])
        .await
        .unwrap();
    let snapshot = core.snapshot().await.unwrap();
    let child = snapshot.session(SessionOptions::default()).await.unwrap();
    let strong = core.session(SessionOptions::default()).await.unwrap();
    let weak = core
        .session(SessionOptions {
            weak: Some(true),
            ..SessionOptions::default()
        })
        .await
        .unwrap();
    let readonly = core
        .session(SessionOptions {
            writable: Some(false),
            active: Some(false),
            ..SessionOptions::default()
        })
        .await
        .unwrap();

    core.append(b"dddd").await.unwrap();
    let grow = format!(
        "GROW={}:{}:{}:{}\n",
        core.length().await.unwrap(),
        snapshot.length().await.unwrap(),
        child.length().await.unwrap(),
        String::from_utf8(snapshot.get(2).await.unwrap().unwrap()).unwrap(),
    );
    core.truncate(1, None).await.unwrap();
    core.append(b"fork").await.unwrap();
    let fork = format!(
        "FORK={}:{}:{}:{}:{}\n",
        core.fork().await.unwrap(),
        core.length().await.unwrap(),
        snapshot.fork().await.unwrap(),
        snapshot.length().await.unwrap(),
        String::from_utf8(snapshot.get(2).await.unwrap().unwrap()).unwrap(),
    );
    // JS's `writable` getter reports key capability even though a snapshot
    // append is rejected by the snapshotted storage state.
    let flags = format!(
        "FLAGS=true:{}:false:{}\n",
        snapshot.writable(),
        child.writable(),
    );
    let sessions = format!(
        "SESSIONS={}:false:{}:true:{}:{}\n",
        strong.writable(),
        weak.writable(),
        readonly.writable(),
        core.active_sessions(),
    );
    assert_eq!(format!("{grow}{fork}{flags}{sessions}"), expected);
}
