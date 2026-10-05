#[path = "../../tests/node_runtime.rs"]
mod node_runtime;

use serde_json::{Value, json};
use std::process::Command;

fn surface() -> Value {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/node/surface.js");
    let output = Command::new(node_runtime::node_runtime())
        .arg(script)
        .output()
        .expect("run udx-native surface oracle");
    assert!(
        output.status.success(),
        "udx-native surface oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn udx_native_public_surfaces_match_pinned_reference() {
    let actual = surface();
    assert_eq!(
        actual["udx"],
        json!({
            "methods": ["createSocket","createStream","lookup","networkInterfaces","watchNetworkInterfaces"],
            "getters": ["bytesReceived","bytesTransmitted","packetsDroppedByKernel","packetsReceived","packetsTransmitted"],
            "properties": []
        })
    );
    assert_eq!(actual["udxStatic"], json!(["isIP", "isIPv4", "isIPv6"]));
    assert_eq!(
        actual["udxSocket"],
        json!({
            "methods": ["addMembership","address","bind","close","dropMembership","getRecvBufferSize","getSendBufferSize","send","setRecvBufferSize","setSendBufferSize","setTTL","toJSON","trySend"],
            "getters": ["bound","busy","bytesReceived","bytesTransmitted","closing","idle","packetsDroppedByKernel","packetsReceived","packetsTransmitted"],
            "properties": ["streams","udx","userData"]
        })
    );
    assert_eq!(
        actual["udxStream"],
        json!({
            "methods": ["changeRemote","connect","cork","destroy","end","flush","pause","pipe","push","read","relayTo","resume","send","setEncoding","setInteractive","toJSON","trySend","uncork","unshift","write"],
            "getters": ["bbrBandwidth","bbrState","bytesReceived","bytesTransmitted","connected","cwnd","destroyed","destroying","fastRecoveries","inflight","localFamily","localHost","localPort","mtu","packetsReceived","packetsTransmitted","readable","retransmits","rtoCount","rtt","writable"],
            "properties": ["id","remoteFamily","remoteHost","remoteId","remotePort","socket","udx","userData"]
        })
    );
}
