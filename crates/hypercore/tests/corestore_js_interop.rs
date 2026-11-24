#![cfg(all(
    feature = "corestore",
    feature = "js_interop_tests",
    not(target_arch = "wasm32")
))]

mod js;

use std::process::Command;

use data_encoding::HEXLOWER;
use hypercore::{
    Corestore, CorestoreGetOptions, CorestoreHandle, HypercoreBuilder, Storage,
    replication::{SessionOptions, SharedAtom, SharedCore},
};

fn run_js(directory: &std::path::Path, mode: &str, key: Option<[u8; 32]>) -> String {
    let mut command = Command::new(js::node_runtime());
    command
        .arg("tests/js/storage_interchange.js")
        .arg(mode)
        .arg(directory);
    if let Some(key) = key {
        command.arg(HEXLOWER.encode(&key));
    }
    let output = command.output().expect("run JavaScript Corestore peer");
    assert!(
        output.status.success(),
        "JavaScript Corestore peer failed: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8 JavaScript output")
        .trim()
        .to_owned()
}

#[tokio::test]
async fn high_level_corestore_factory_roundtrips_with_corestore_7_12_3() {
    js::install();
    let directory = tempfile::tempdir().expect("temporary Corestore directory");
    let created: serde_json::Value = serde_json::from_str(&js::run_script(
        "corestore_api_interop.js",
        &["create", directory.path().to_str().unwrap()],
    ))
    .expect("Corestore JS create JSON");
    assert_eq!(created["version"], "7.12.3");

    let store = Corestore::open(directory.path()).expect("open JS Corestore through Rust factory");
    let root = store.get_by_name("main").await.expect("open JS named root");
    let app = store
        .namespace("app")
        .expect("derive JS-compatible namespace");
    let namespaced = app
        .get_by_name("main")
        .await
        .expect("open JS namespaced core");

    assert_eq!(
        HEXLOWER.encode(&root.key().await.unwrap()),
        created["rootKey"].as_str().unwrap()
    );
    assert_eq!(
        HEXLOWER.encode(&namespaced.key().await.unwrap()),
        created["appKey"].as_str().unwrap()
    );
    assert_eq!(
        HEXLOWER.encode(&app.namespace_key()),
        created["appNamespace"].as_str().unwrap()
    );
    assert_eq!(root.get(0).await.unwrap(), Some(b"js-root-zero".to_vec()));
    assert_eq!(
        namespaced.get(0).await.unwrap(),
        Some(b"js-app-zero".to_vec())
    );

    root.append(b"rust-root-one").await.unwrap();
    namespaced.append(b"rust-app-one").await.unwrap();
    let all = store.list().unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.contains(&root.discovery_key().await.unwrap()));
    assert!(all.contains(&namespaced.discovery_key().await.unwrap()));
    assert_eq!(
        app.list_current_namespace().unwrap(),
        vec![namespaced.discovery_key().await.unwrap()]
    );
    store.close().await.unwrap();

    let verified: serde_json::Value = serde_json::from_str(&js::run_script(
        "corestore_api_interop.js",
        &["verify-rust", directory.path().to_str().unwrap()],
    ))
    .expect("Corestore JS verification JSON");
    assert_eq!(verified["rootKey"], created["rootKey"]);
    assert_eq!(verified["appKey"], created["appKey"]);
    assert_eq!(
        verified["rootValues"],
        serde_json::json!(["js-root-zero", "rust-root-one"])
    );
    assert_eq!(
        verified["appValues"],
        serde_json::json!(["js-app-zero", "rust-app-one"])
    );
}

#[tokio::test]
async fn corestore_key_derivation_matches_live_js_vectors() {
    js::install();
    let directory = tempfile::tempdir().unwrap();
    let vectors: serde_json::Value = serde_json::from_str(&js::run_script(
        "corestore_api_interop.js",
        &["vectors", directory.path().to_str().unwrap()],
    ))
    .unwrap();
    assert_eq!(vectors["version"], "7.12.3");

    let rust_directory = tempfile::tempdir().unwrap();
    let handle = CorestoreHandle::open(rust_directory.path()).unwrap();
    handle.set_seed([0x11; 32], true).unwrap();
    let root = handle.create_key_pair([0; 32], b"alpha").unwrap();
    let app_namespace = hypercore::derive_corestore_namespace([0; 32], b"app").unwrap();
    let app = handle.create_key_pair(app_namespace, b"alpha").unwrap();
    assert_eq!(
        HEXLOWER.encode(&root.public.to_bytes()),
        vectors["rootPublicKey"].as_str().unwrap()
    );
    assert_eq!(
        HEXLOWER.encode(&app_namespace),
        vectors["appNamespace"].as_str().unwrap()
    );
    assert_eq!(
        HEXLOWER.encode(&app.public.to_bytes()),
        vectors["appPublicKey"].as_str().unwrap()
    );
}

#[tokio::test]
async fn session_group_installation_matches_hypercore_11_35_4_and_corestore_7_12_3() {
    js::install();
    let js_directory = tempfile::tempdir().expect("temporary JS group directory");
    let reference: serde_json::Value = serde_json::from_str(&js::run_script(
        "corestore_api_interop.js",
        &["group-session", js_directory.path().to_str().unwrap()],
    ))
    .expect("group-session reference JSON");
    assert_eq!(reference["hypercoreVersion"], "11.35.4");
    assert_eq!(reference["corestoreVersion"], "7.12.3");
    assert_eq!(reference["sameCore"], true);

    let raw_group = [0x71; 32];
    let raw = SharedCore::from(
        HypercoreBuilder::new(Storage::new_memory().await.unwrap())
            .build()
            .await
            .unwrap(),
    );
    let child = raw
        .session(SessionOptions {
            group: Some(raw_group),
            ..SessionOptions::default()
        })
        .await
        .expect("open grouped Hypercore session");
    assert_eq!(raw.group().await.unwrap(), Some(raw_group));
    assert_eq!(reference["rawGroup"], HEXLOWER.encode(&raw_group));
    child.close().await.unwrap();
    raw.close().await.unwrap();

    let rust_directory = tempfile::tempdir().expect("temporary Rust group directory");
    let store = Corestore::open(rust_directory.path()).expect("open Rust Corestore");
    let first = store
        .get(CorestoreGetOptions {
            name: Some("group-session".into()),
            ..CorestoreGetOptions::default()
        })
        .await
        .expect("open ungrouped tracked core");
    assert_eq!(first.group().await.unwrap(), None);

    let store_group = [0x72; 32];
    let second = store
        .get(CorestoreGetOptions {
            name: Some("group-session".into()),
            group: Some(store_group),
            ..CorestoreGetOptions::default()
        })
        .await
        .expect("open grouped tracked core");
    assert_eq!(second.key().await.unwrap(), first.key().await.unwrap());
    assert_eq!(second.group().await.unwrap(), Some(store_group));
    assert_eq!(first.group().await.unwrap(), Some(store_group));
    assert_eq!(reference["corestoreGroup"], HEXLOWER.encode(&store_group));
    second.close().await.unwrap();
    first.close().await.unwrap();
    store.close().await.unwrap();
}

fn create_v1_fixture(directory: &std::path::Path) -> [u8; 32] {
    let output = Command::new(js::node_runtime())
        .arg("tests/js/v1_fixture.js")
        .arg(directory)
        .env("NODE_PATH", ".tmp/jsv1/node_modules")
        .output()
        .expect("run HypercoreStorage v1 fixture writer");
    assert!(
        output.status.success(),
        "v1 fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = HEXLOWER
        .decode(String::from_utf8(output.stdout).unwrap().trim().as_bytes())
        .unwrap();
    bytes.try_into().unwrap()
}

#[tokio::test]
async fn alternates_one_corestore_directory_between_js_and_rust() {
    let directory = tempfile::tempdir().expect("temporary Corestore directory");
    let key_bytes = HEXLOWER
        .decode(run_js(directory.path(), "create", None).as_bytes())
        .expect("JavaScript key hex");
    let key: [u8; 32] = key_bytes.try_into().expect("32-byte Hypercore key");
    let discovery_key = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
        .key(key)
        .build()
        .await
        .unwrap()
        .discovery_key();

    {
        let handle = CorestoreHandle::open(directory.path()).expect("open JS Corestore in Rust");
        let storage = Storage::new_corestore(&handle, Some(discovery_key))
            .await
            .expect("open core storage");
        let mut core = HypercoreBuilder::new(storage)
            .key(key)
            .build()
            .await
            .expect("open JS core in Rust");
        assert_eq!(core.length(), 2, "Rust must decode the JS head");
        assert!(core.has(0), "Rust must decode the JS availability page");
        assert_eq!(core.get(0).await.unwrap(), Some(b"js-zero".to_vec()));
        assert_eq!(core.get(1).await.unwrap(), Some(b"js-one".to_vec()));
        core.append(b"rust-two").await.expect("append from Rust");
        core.close().await.expect("close Rust core");
        drop(core);
        drop(handle);
    }

    assert_eq!(
        run_js(directory.path(), "verify-rust-append", Some(key)),
        "4"
    );

    let handle = CorestoreHandle::open(directory.path()).expect("reopen Corestore after JS");
    let storage = Storage::new_corestore(&handle, Some(discovery_key))
        .await
        .expect("reopen core storage");
    let mut core = HypercoreBuilder::new(storage)
        .key(key)
        .build()
        .await
        .expect("reopen core after JS");
    assert_eq!(core.length(), 4);
    assert_eq!(core.get(3).await.unwrap(), Some(b"js-three".to_vec()));
    core.close().await.expect("close final Rust core");
    drop(core);
    drop(handle);

    let js_named_state = run_js(directory.path(), "named-create", Some(key));

    {
        let handle = CorestoreHandle::open(directory.path()).expect("open JS named-session store");
        let storage = Storage::new_corestore(&handle, Some(discovery_key))
            .await
            .expect("open named root storage");
        let root = SharedCore::from(
            HypercoreBuilder::new(storage)
                .key(key)
                .wait(false)
                .build()
                .await
                .expect("open named root"),
        );
        let named = root
            .session(SessionOptions {
                name: Some("branch".into()),
                ..SessionOptions::default()
            })
            .await
            .expect("resume JS named session");
        assert_eq!(named.length().await.unwrap(), 5);
        assert_eq!(named.get(4).await.unwrap(), Some(b"js-named-four".to_vec()));
        named
            .append(b"rust-named-five")
            .await
            .expect("append through Rust named session");
        named.close().await.expect("close Rust named session");
        root.close().await.expect("close Rust named root");
        drop(named);
        drop(root);
        drop(handle);
    }

    let rust_named_state = run_js(directory.path(), "named-verify-rust", Some(key));
    assert_eq!(js_named_state, "5 missing");
    assert_eq!(rust_named_state, "6 missing");

    assert_eq!(run_js(directory.path(), "atom-create", Some(key)), "5");
    {
        let handle = CorestoreHandle::open(directory.path()).expect("open JS atom store");
        let storage = Storage::new_corestore(&handle, Some(discovery_key))
            .await
            .expect("open atomic root storage");
        let root = SharedCore::from(
            HypercoreBuilder::new(storage)
                .key(key)
                .build()
                .await
                .expect("open atomic root"),
        );
        let atom = SharedAtom::new();
        let atomic = root
            .session(SessionOptions {
                atom: Some(atom.clone()),
                ..SessionOptions::default()
            })
            .await
            .expect("create Rust atomic session");
        atomic
            .append(b"rust-atom-five")
            .await
            .expect("append through Rust atom");
        assert_eq!(
            root.length().await.unwrap(),
            5,
            "atom must remain private before flush"
        );
        atom.flush().await.expect("publish Rust atom");
        assert_eq!(root.length().await.unwrap(), 6);
        atomic.close().await.expect("close Rust atomic session");
        root.close().await.expect("close Rust atomic root");
        drop(atomic);
        drop(root);
        drop(handle);
    }
    assert_eq!(run_js(directory.path(), "atom-verify-rust", Some(key)), "6");

    {
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = Storage::new_corestore(&handle, Some(discovery_key))
            .await
            .unwrap();
        let mut core = HypercoreBuilder::new(storage)
            .key(key)
            .build()
            .await
            .unwrap();
        core.set_group([0x66; 32]).await.unwrap();
        core.close().await.unwrap();
    }
    {
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        let storage = Storage::new_corestore(&handle, Some(discovery_key))
            .await
            .unwrap();
        let mut core = HypercoreBuilder::new(storage)
            .key(key)
            .build()
            .await
            .unwrap();
        assert_eq!(core.group(), Some([0x66; 32]));
        core.close().await.unwrap();
    }
    assert_eq!(
        run_js(directory.path(), "group-verify-rust", Some(key)),
        "66".repeat(32),
    );
}

#[tokio::test]
async fn corestore_utility_surface_matches_javascript_records() {
    let directory = tempfile::tempdir().expect("temporary Corestore directory");
    let created: serde_json::Value =
        serde_json::from_str(&run_js(directory.path(), "utility-create", None))
            .expect("JavaScript utility JSON");
    let key_bytes = HEXLOWER
        .decode(created["key"].as_str().unwrap().as_bytes())
        .unwrap();
    let key: [u8; 32] = key_bytes.try_into().unwrap();
    let discovery_bytes = HEXLOWER
        .decode(created["discoveryKey"].as_str().unwrap().as_bytes())
        .unwrap();
    let discovery_key: [u8; 32] = discovery_bytes.try_into().unwrap();

    assert_eq!(created["firstSeed"], "11".repeat(32));
    assert_eq!(created["retainedSeed"], "11".repeat(32));
    assert_eq!(created["firstDefault"], created["discoveryKey"]);
    assert_eq!(created["retainedDefault"], created["discoveryKey"]);
    assert_eq!(created["has"], true);
    assert_eq!(created["authKey"], created["key"]);
    assert_eq!(created["authDiscoveryKey"], created["discoveryKey"]);
    assert_eq!(created["length"], 2);
    assert_eq!(created["fork"], 0);
    assert_eq!(created["contiguousLength"], 2);
    assert_eq!(created["recovering"], true);
    assert_eq!(
        created["keys"],
        serde_json::json!([created["discoveryKey"].clone()])
    );

    {
        let handle = CorestoreHandle::open(directory.path()).expect("open utility store in Rust");
        assert_eq!(handle.seed().unwrap(), Some([0x11; 32]));
        assert_eq!(handle.default_discovery_key().unwrap(), Some(discovery_key));
        assert_eq!(handle.set_seed([0x44; 32], false).unwrap(), [0x11; 32]);
        assert_eq!(handle.set_seed([0x22; 32], true).unwrap(), [0x22; 32]);
        assert_eq!(
            handle.set_default_discovery_key([0x55; 32], false).unwrap(),
            discovery_key
        );
        assert!(handle.has_core(discovery_key, false).unwrap());
        assert!(handle.has_core(discovery_key, true).unwrap());
        let auth = handle
            .get_auth(discovery_key)
            .unwrap()
            .expect("auth record");
        assert_eq!(auth.key, key);
        assert_eq!(auth.discovery_key, discovery_key);
        let info = handle
            .get_info(discovery_key)
            .unwrap()
            .expect("info record");
        assert_eq!(info.head.as_ref().unwrap().length, 2);
        assert_eq!(info.head.as_ref().unwrap().fork, 0);
        assert_eq!(info.hints.as_ref().unwrap().contiguous_length, 2);
        assert!(info.hints.as_ref().unwrap().recovering > 0);
        assert_eq!(handle.discovery_keys().unwrap(), vec![discovery_key]);
        assert!(handle.set_recovering().unwrap() > 0);

        let storage = Storage::new_corestore(&handle, Some(discovery_key))
            .await
            .unwrap();
        let mut core = HypercoreBuilder::new(storage)
            .key(key)
            .build()
            .await
            .unwrap();
        core.compact().await.expect("compact Corestore core");
        core.close().await.unwrap();
        drop(core);
        drop(handle);
    }

    let verified: serde_json::Value =
        serde_json::from_str(&run_js(directory.path(), "utility-verify-rust", Some(key))).unwrap();
    assert_eq!(verified["seed"], "22".repeat(32));
    assert_eq!(verified["defaultDiscoveryKey"], created["discoveryKey"]);
    assert_eq!(verified["has"], true);
    assert_eq!(verified["length"], 2);
    assert_eq!(verified["recovering"], true);

    {
        let handle = CorestoreHandle::open(directory.path()).unwrap();
        assert!(handle.delete_core(discovery_key).unwrap());
    }
    let deleted: serde_json::Value = serde_json::from_str(&run_js(
        directory.path(),
        "utility-verify-deleted",
        Some(key),
    ))
    .unwrap();
    assert_eq!(
        deleted,
        serde_json::json!({ "has": false, "auth": null, "info": null })
    );
}

#[tokio::test]
async fn v1_corestore_migration_matches_javascript() {
    let js_directory = tempfile::tempdir().unwrap();
    let rust_directory = tempfile::tempdir().unwrap();
    let key = create_v1_fixture(js_directory.path());
    assert_eq!(create_v1_fixture(rust_directory.path()), key);

    let js: serde_json::Value =
        serde_json::from_str(&run_js(js_directory.path(), "migration-verify", Some(key))).unwrap();
    assert_eq!(js["blocks"], serde_json::json!(["v1-zero", "v1-one"]));
    assert_eq!(js["length"], 2);
    assert_eq!(js["version"], 2);

    let discovery_key = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
        .key(key)
        .build()
        .await
        .unwrap()
        .discovery_key();
    let handle = CorestoreHandle::open(rust_directory.path()).unwrap();
    // JS's `ifMigrated` option excludes only v0 records; v1 is considered
    // usable and is upgraded implicitly when the core is resumed.
    assert!(handle.has_core(discovery_key, true).unwrap());
    let storage = Storage::new_corestore(&handle, Some(discovery_key))
        .await
        .unwrap();
    let mut core = HypercoreBuilder::new(storage)
        .key(key)
        .build()
        .await
        .unwrap();
    assert_eq!(core.length(), 2);
    assert_eq!(core.get(0).await.unwrap(), Some(b"v1-zero".to_vec()));
    assert_eq!(core.get(1).await.unwrap(), Some(b"v1-one".to_vec()));
    assert!(handle.has_core(discovery_key, true).unwrap());
    assert_eq!(handle.get_info(discovery_key).unwrap().unwrap().version, 2);
    core.close().await.unwrap();
}

#[tokio::test]
async fn recovery_marker_lifecycle_matches_javascript() {
    let js_directory = tempfile::tempdir().unwrap();
    let rust_directory = tempfile::tempdir().unwrap();
    let js_key_bytes = HEXLOWER
        .decode(run_js(js_directory.path(), "recovery-create", None).as_bytes())
        .unwrap();
    let rust_key_bytes = HEXLOWER
        .decode(run_js(rust_directory.path(), "recovery-create", None).as_bytes())
        .unwrap();
    let key: [u8; 32] = js_key_bytes.try_into().unwrap();
    assert_eq!(rust_key_bytes.as_slice(), key);
    std::fs::write(js_directory.path().join("db/RECOVERING"), []).unwrap();
    std::fs::write(rust_directory.path().join("db/RECOVERING"), []).unwrap();

    let js: serde_json::Value =
        serde_json::from_str(&run_js(js_directory.path(), "recovery-verify", Some(key))).unwrap();
    assert_eq!(
        js,
        serde_json::json!({
            "value": "recovery-block",
            "recovering": true,
            "marker": false
        })
    );

    let discovery_key = HypercoreBuilder::new(Storage::new_memory().await.unwrap())
        .key(key)
        .build()
        .await
        .unwrap()
        .discovery_key();
    let handle = CorestoreHandle::open(rust_directory.path()).unwrap();
    assert!(!rust_directory.path().join("db/RECOVERING").exists());
    let info = handle.get_info(discovery_key).unwrap().unwrap();
    assert!(info.hints.unwrap().recovering > 0);
    let storage = Storage::new_corestore(&handle, Some(discovery_key))
        .await
        .unwrap();
    let mut core = HypercoreBuilder::new(storage)
        .key(key)
        .build()
        .await
        .unwrap();
    assert_eq!(core.get(0).await.unwrap(), Some(b"recovery-block".to_vec()));
    core.close().await.unwrap();
}
