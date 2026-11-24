#[path = "../../tests/node_runtime.rs"]
mod node_runtime;

use serde_json::{Value, json};
use std::process::Command;

fn surface() -> Value {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/node/surface.js");
    let output = Command::new(node_runtime::node_runtime())
        .arg(script)
        .output()
        .expect("run HyperDHT surface oracle");
    assert!(
        output.status.success(),
        "HyperDHT surface oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn hyperdht_public_surfaces_match_pinned_reference() {
    let actual = surface();
    assert_eq!(
        actual["hyperdht"],
        json!({
            "methods": ["addNode","address","announce","bind","connect","createRawStream","createServer","delayedPing","destroy","findNode","findPeer","fullyBootstrapped","immutableGet","immutablePut","localAddress","lookup","lookupAndUnannounce","mutableGet","mutablePut","onmessage","onrequest","ping","pool","query","ready","refresh","register","remoteAddress","request","resume","rttStats","session","suspend","toArray","unannounce","validateLocalAddresses"],
            "getters": ["config","host","id","port","randomized","socket"],
            "properties": ["adaptive","bootstrapNodes","bootstrapped","concurrency","connectionKeepAlive","defaultKeyPair","degraded","destroyed","ephemeral","firewalled","health","io","listening","maxPingDelay","nodes","online","plugins","rawStreams","stats","suspended","table","udx"]
        })
    );
    assert_eq!(
        actual["hyperdhtStatic"],
        json!([
            "BOOTSTRAP",
            "DEFAULTS",
            "FIREWALL",
            "connectRawStream",
            "hash",
            "keyPair"
        ])
    );
    assert_eq!(
        actual["hyperdhtServer"],
        json!({
            "methods": ["address","close","listen","notifyOnline","onconnection","refresh","resume","suspend"],
            "getters": ["listening","publicKey","relayAddresses"],
            "properties": ["closed","dht","handshakeClearWait","pool","relayKeepAlive","relayThrough","suspended","target"]
        })
    );
}
