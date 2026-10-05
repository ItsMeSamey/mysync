#![cfg(feature = "js_interop_tests")]

mod js;

use serde_json::{Value, json};

#[test]
fn hypercore_and_corestore_public_surfaces_match_pinned_reference() {
    js::install();
    let actual: Value = serde_json::from_str(&js::run_script("surface.js", &[])).unwrap();
    let expected = json!({
        "hypercore": {
            "methods": ["append","applyProof","cancel","clear","clearMarkings","clearRequests","close","commit","compact","createByteStream","createReadStream","createWriteStream","download","findingPeers","generateRemoteProofForTreeNode","get","getManifest","getUserData","has","info","markBlock","missingNodes","proof","purge","ready","recover","recoverFromRemoteProof","recoverTreeNodeFromPeers","registerExtension","replicate","seek","session","setActive","setEncryption","setEncryptionKey","setGroup","setKeyPair","setUserData","signable","snapshot","startMarking","sweep","transferSession","treeHash","truncate","undownload","update","verifyFullyRemote"],
            "getters": ["byteLength","contiguousByteLength","contiguousLength","discoveryKey","fork","globalCache","id","key","length","manifest","padding","peers","recovering","remoteContiguousLength","replicator","signedLength"],
            "properties": ["activeRequests","closed","closing","core","encodeBatch","encryption","exclusive","extensions","keyPair","ongc","onseq","onwait","opened","opening","preload","readable","sessions","snapshotted","state","timeout","valueEncoding","wait","waits","weak","writable"]
        },
        "hypercoreStatic": ["DefaultEncryption","MAX_SUGGESTED_BLOCK_SIZE","SMALL_WANTS","blockEncryptionKey","clearRequests","createCore","createProtocolStream","defaultStorage","destroyRequests","discoveryKey","enable","getProtocolMuxer","key","parseManifest","setRecoveryPeers","treeHashFromStorage"],
        "corestore": {
            "methods": ["audit","createKeyPair","findingPeers","get","getAuth","list","namespace","notifyGroup","replicate","resume","session","staticify","suspend","unwatch","watch"],
            "getters": [],
            "properties": ["active","closed","closing","cores","corestores","globalCache","manifestVersion","ns","opened","opening","primaryKey","readOnly","root","sessions","shouldSuspend","storage","streamTracker","watchIndex","watchers"]
        },
        "corestoreStatic": []
    });
    assert_eq!(
        actual, expected,
        "published JS public surface changed; classify and add compatibility coverage before updating the pin"
    );
}
