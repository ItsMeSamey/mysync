#![cfg(feature = "js_interop_tests")]

mod common;

use serde_json::{Value, json};
use std::process::Command;

#[test]
fn hyperdrive_public_surfaces_match_pinned_reference() {
    let dir = common::oracle_dir();
    let output = Command::new(common::node_runtime())
        .current_dir(&dir)
        .arg("surface.js")
        .output()
        .expect("run Hyperdrive JS surface oracle");
    assert!(
        output.status.success(),
        "Hyperdrive surface oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
    let drive = json!({
        "methods": ["batch","checkout","clear","clearAll","closeMonitors","compare","createReadStream","createWriteStream","del","diff","download","downloadDiff","downloadRange","entries","entry","exists","findingPeers","flush","get","getBlobs","getBlobsLength","has","list","mirror","monitor","purge","put","putEntry","readdir","replicate","setActive","symlink","truncate","update","watch"],
        "getters": ["contentKey","discoveryKey","id","key","readable","version","writable"],
        "properties": ["blobs","closed","closing","core","corestore","db","encryptionKey","monitors","opened","opening","supportsMetadata"]
    });
    let expected = json!({
        "hyperdrive": drive.clone(),
        "hyperdriveStatic": ["getContentKey","getContentManifest","getDriveKey","normalizePath"],
        "batch": drive,
        "monitor": {
            "methods": ["downloadSpeed","uploadSpeed"],
            "getters": [],
            "properties": ["blobs","closed","closing","downloadStats","drive","entry","name","opened","opening","peers","uploadStats"]
        },
        "mirror": {
            "methods": ["done","monitor"],
            "getters": ["downloadProgress","peers"],
            "properties": ["batch","bytesAdded","bytesRemoved","count","dedup","downloadSpeed","downloadedBlocks","downloadedBlocksEstimate","downloadedBytes","dryRun","dst","entries","filter","finished","ignore","includeEquals","includeProgress","iterator","metadataEquals","monitors","prefix","preload","preloaded","prune","src","transformers","uploadSpeed","uploadedBlocks","uploadedBytes"]
        }
    });
    assert_eq!(
        actual, expected,
        "published Hyperdrive surface changed; classify and cover the delta before updating the pin"
    );
}
