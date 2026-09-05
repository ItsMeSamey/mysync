#[path = "../../tests/node_runtime.rs"]
mod node_runtime;

use serde_json::{Value, json};
use std::process::Command;

#[test]
fn hyperswarm_public_surface_matches_pinned_reference() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/node/surface.js");
    let output = Command::new(node_runtime::node_runtime())
        .arg(script)
        .output()
        .expect("run Hyperswarm surface oracle");
    assert!(
        output.status.success(),
        "Hyperswarm surface oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(actual["hyperswarmStatic"], json!([]));
    assert_eq!(
        actual["hyperswarm"],
        json!({
            "methods": ["clear","destroy","flush","join","joinPeer","leave","leavePeer","listen","resume","status","suspend","topics"],
            "getters": [],
            "properties": ["connecting","connections","destroyed","dht","explicitPeers","keyPair","listening","maxClientConnections","maxParallel","maxPeers","maxServerConnections","peers","relayThrough","server","stats","suspended"]
        })
    );
}
