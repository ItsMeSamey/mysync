//! Private source-only tests for application-owned folder engines.
//! Include as a child module of core lib.rs after the application scope layer.
//! These tests use only owned temporary stores and an explicitly started local Provider.
use super::*;
use centeral_sdk::protocol::ResourceRecord;
use std::time::Duration;

const APP_A: &str = "com.centeral.tests.application-a";
const APP_B: &str = "com.centeral.tests.application-b";

fn scope(id: &str) -> ApplicationScope {
    ApplicationScope::new(id, "Owned test application").unwrap()
}
fn read_config(root: &std::path::Path) -> Vec<u8> {
    std::fs::read(root.join("config.json")).unwrap()
}
fn read_owner(root: &std::path::Path) -> Vec<u8> {
    std::fs::read(root.join("application-owner.json")).unwrap()
}
fn owner_bytes(id: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"version": 1, "app_id": id})).unwrap()
}

#[test]
fn application_scope_is_explicit_and_restart_keeps_native_default_compatible() {
    for invalid in [
        "",
        "com.smallthingz.centeralsync",
        "com.smallthingz.centeralsync.qa",
    ] {
        assert!(
            ApplicationScope::new(invalid, "Owned test").is_err(),
            "reserved or invalid app accepted: {invalid}"
        );
    }
    assert!(ApplicationScope::new("x".repeat(1025), "Owned test").is_err());
    let directory = tempfile::tempdir().unwrap();
    let app_path = directory.path().join("application");
    let native_path = directory.path().join("native");
    let selected = scope(APP_A);
    assert_eq!(selected.app_id(), APP_A);
    assert_eq!(selected.display_name(), "Owned test application");
    let engine = SyncEngine::open_for_application(selected, app_path.clone()).unwrap();
    assert_eq!(engine.application_id(), APP_A);
    assert_eq!(engine.application_scope().unwrap().app_id(), APP_A);
    let config = read_config(&app_path);
    let marker = read_owner(&app_path);
    let value: serde_json::Value = serde_json::from_slice(&config).unwrap();
    assert_eq!(value["sets"]["version"], 2);
    assert_eq!(value["sets"]["app_id"], APP_A);
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PriorVersionedSets {
        #[serde(rename = "version")]
        _version: u8,
        #[serde(rename = "items")]
        _items: Vec<serde_json::Value>,
    }
    assert!(serde_json::from_value::<PriorVersionedSets>(value["sets"].clone()).is_err());
    let mut without_owner = value["sets"].clone();
    without_owner.as_object_mut().unwrap().remove("app_id");
    assert!(serde_json::from_value::<PriorVersionedSets>(without_owner).is_ok());
    drop(engine);
    let renamed = ApplicationScope::new(APP_A, "New presentation name").unwrap();
    let reopened = SyncEngine::open_for_application(renamed, app_path.clone()).unwrap();
    assert_eq!(
        reopened.application_scope().unwrap().display_name(),
        "New presentation name"
    );
    assert_eq!(read_config(&app_path), config);
    assert_eq!(read_owner(&app_path), marker);
    drop(reopened);
    assert!(SyncEngine::open(app_path.clone()).is_err());
    assert!(SyncEngine::open_for_application(scope(APP_B), app_path.clone()).is_err());
    assert_eq!(read_config(&app_path), config);
    assert_eq!(read_owner(&app_path), marker);

    let native = SyncEngine::open(native_path.clone()).unwrap();
    assert_eq!(native.application_id(), APP_ID);
    assert!(native.application_scope().is_none());
    let native_before = read_config(&native_path);
    let native_value: serde_json::Value = serde_json::from_slice(&native_before).unwrap();
    assert!(native_value["sets"].is_array());
    drop(native);
    assert!(SyncEngine::open_for_application(scope(APP_A), native_path.clone()).is_err());
    assert_eq!(read_config(&native_path), native_before);
    assert!(!native_path.join("application-owner.json").exists());
    assert!(
        SyncEngine::open(native_path)
            .unwrap()
            .application_scope()
            .is_none()
    );
    // SDK AppId is an opaque label, not a path or reverse-DNS restriction.
    // The longest valid control-byte ID expands beyond 4096 bytes as JSON.
    for (index, id) in ["opaque / app name".to_owned(), "\u{0001}".repeat(1024)]
        .into_iter()
        .enumerate()
    {
        let path = directory.path().join(format!("opaque-{index}"));
        let opened = SyncEngine::open_for_application(scope(&id), path.clone()).unwrap();
        assert_eq!(opened.application_id(), id);
        let marker = read_owner(&path);
        let config = read_config(&path);
        if index == 1 {
            assert!(marker.len() > 4096);
        }
        drop(opened);
        assert_eq!(
            SyncEngine::open_for_application(scope(&id), path.clone())
                .unwrap()
                .application_id(),
            id
        );
        assert_eq!(read_owner(&path), marker);
        assert_eq!(read_config(&path), config);
    }
}

#[test]
fn initialization_rejects_unowned_data_and_only_completes_empty_matching_marker() {
    let directory = tempfile::tempdir().unwrap();
    let baseline = directory.path().join("baseline");
    drop(SyncEngine::open_for_application(scope(APP_A), baseline.clone()).unwrap());
    let valid_config = read_config(&baseline);
    for variant in [
        "unmarked-data",
        "config-only",
        "wrong-owner",
        "extra-marker-field",
        "oversized-marker",
        "marker-and-data",
        "envelope-owner",
        "envelope-null",
        "envelope-invalid",
        "envelope-missing",
    ] {
        let root = directory.path().join(variant);
        std::fs::create_dir(&root).unwrap();
        let mut preserved = Vec::new();
        let mut put = |name: &str, bytes: Vec<u8>| {
            std::fs::write(root.join(name), &bytes).unwrap();
            preserved.push((name.to_owned(), bytes));
        };
        match variant {
            "unmarked-data" => put("keep.bin", b"existing unrelated bytes".to_vec()),
            "config-only" => put("config.json", valid_config.clone()),
            "wrong-owner" => put("application-owner.json", owner_bytes(APP_B)),
            "extra-marker-field" => put(
                "application-owner.json",
                serde_json::to_vec(
                    &serde_json::json!({"version":1,"app_id":APP_A,"unexpected":true}),
                )
                .unwrap(),
            ),
            "oversized-marker" => {
                let mut valid_but_oversized = owner_bytes(APP_A);
                valid_but_oversized.resize(8193, b' ');
                put("application-owner.json", valid_but_oversized);
            }
            "marker-and-data" => {
                put("application-owner.json", owner_bytes(APP_A));
                put(
                    "keep.bin",
                    b"not an empty interrupted initialization".to_vec(),
                );
            }
            "envelope-owner" | "envelope-null" | "envelope-invalid" | "envelope-missing" => {
                put("application-owner.json", owner_bytes(APP_A));
                let mut value: serde_json::Value = serde_json::from_slice(&valid_config).unwrap();
                match variant {
                    "envelope-owner" => value["sets"]["app_id"] = serde_json::json!(APP_B),
                    "envelope-null" => value["sets"]["app_id"] = serde_json::Value::Null,
                    "envelope-invalid" => value["sets"]["app_id"] = serde_json::json!(""),
                    "envelope-missing" => {
                        value["sets"].as_object_mut().unwrap().remove("app_id");
                    }
                    _ => unreachable!(),
                }
                put("config.json", serde_json::to_vec(&value).unwrap());
            }
            _ => unreachable!(),
        }
        assert!(
            SyncEngine::open_for_application(scope(APP_A), root.clone()).is_err(),
            "invalid store admitted: {variant}"
        );
        if variant == "config-only" {
            assert!(
                SyncEngine::open(root.clone()).is_err(),
                "native engine accepted an application envelope without its marker"
            );
        }
        for (name, bytes) in preserved {
            assert_eq!(
                std::fs::read(root.join(name)).unwrap(),
                bytes,
                "input rewritten for {variant}"
            );
        }
        if variant != "config-only" && !variant.starts_with("envelope-") {
            assert!(
                !root.join("config.json").exists(),
                "failed initialization created config for {variant}"
            );
        }
    }
    let interrupted = directory.path().join("matching-marker-only");
    std::fs::create_dir(&interrupted).unwrap();
    let marker = owner_bytes(APP_A);
    std::fs::write(interrupted.join("application-owner.json"), &marker).unwrap();
    std::fs::write(interrupted.join("operation.lock"), []).unwrap();
    let engine = SyncEngine::open_for_application(scope(APP_A), interrupted.clone()).unwrap();
    assert_eq!(engine.application_id(), APP_A);
    assert_eq!(read_owner(&interrupted), marker);
    let value: serde_json::Value = serde_json::from_slice(&read_config(&interrupted)).unwrap();
    assert_eq!(value["sets"]["app_id"], APP_A);
}

#[test]
fn stale_engine_rechecks_both_owner_bindings_before_creating_a_folder() {
    let directory = tempfile::tempdir().unwrap();
    for changed in ["marker", "envelope"] {
        let config = directory.path().join(changed);
        let mut engine = SyncEngine::open_for_application(scope(APP_A), config.clone()).unwrap();
        let marker = read_owner(&config);
        let saved = read_config(&config);
        if changed == "marker" {
            std::fs::write(config.join("application-owner.json"), owner_bytes(APP_B)).unwrap();
        } else {
            let mut value: serde_json::Value = serde_json::from_slice(&saved).unwrap();
            value["sets"]["app_id"] = serde_json::json!(APP_B);
            std::fs::write(
                config.join("config.json"),
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
        }
        let altered_marker = read_owner(&config);
        let altered_config = read_config(&config);
        let folder = directory.path().join(format!("not-created-{changed}"));
        assert!(
            engine
                .add_set("New attachment", folder.clone(), vec![])
                .is_err()
        );
        assert!(
            !folder.exists(),
            "stale scope created a folder before checking {changed}"
        );
        assert_eq!(read_owner(&config), altered_marker);
        assert_eq!(read_config(&config), altered_config);
        // Restore only this fixture's exact original files; a fresh engine still opens.
        std::fs::write(config.join("application-owner.json"), marker).unwrap();
        std::fs::write(config.join("config.json"), saved).unwrap();
        drop(engine);
        assert!(SyncEngine::open_for_application(scope(APP_A), config).is_ok());
    }
}

/// A failed or cancelled cleanup must not remove files still owned by retirement.
/// Only confirmed closure below takes the TempDir back for ordinary deletion.
struct PreserveUntilClosed(Option<tempfile::TempDir>);

impl Drop for PreserveUntilClosed {
    fn drop(&mut self) {
        if let Some(directory) = self.0.take() {
            let retained = directory.keep();
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "Unconfirmed Provider cleanup; fixture retained at {}",
                retained.display()
            );
        }
    }
}

async fn owned_provider<F, Fut>(exercise: F)
where
    F: FnOnce(PathBuf, PathBuf, String) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let mut directory = PreserveUntilClosed(Some(tempfile::tempdir().unwrap()));
    let root = directory.0.as_ref().unwrap().path().canonicalize().unwrap();
    let endpoint = root.join("endpoint.json");
    let account = "ab".repeat(32);
    let runtime = centeral::service::start_with_identity_at(
        root.join("provider"),
        None,
        Some(account.clone()),
        &endpoint,
    )
    .await
    .unwrap();
    let mut exercise = tokio::spawn(exercise(root, endpoint.clone(), account));
    let outcome = tokio::time::timeout(Duration::from_secs(90), &mut exercise).await;
    if outcome.is_err() {
        exercise.abort();
        let _ = exercise.await;
    }
    // Keep a real runtime handle if a bounded wait expires; never replace it or
    // report timeout as cleanup success. Normal shutdown joins real owned backends.
    let closed = tokio::time::timeout(Duration::from_secs(20), runtime.clone().shutdown()).await;
    let ipc_finished = runtime.is_ipc_finished();
    let endpoint_present = endpoint.exists();
    if closed.is_err() || !ipc_finished || endpoint_present {
        panic!(
            "Owned Provider closure is unconfirmed: shutdown={closed:?}, ipc_finished={}, endpoint_present={}; exercise={outcome:?}; fixture retained at {}",
            ipc_finished,
            endpoint_present,
            directory.0.as_ref().unwrap().path().display(),
        );
    }
    drop(runtime);
    // Actual owned closure is established before removing state or rethrowing
    // an exercise failure. Every other exit retains the original directory.
    drop(directory.0.take());
    outcome
        .expect("application sync exercise timed out")
        .expect("application sync exercise failed");
}

async fn provision_same_id(
    app_id: &str,
    endpoint: &std::path::Path,
    id: &str,
) -> Vec<ResourceRecord> {
    let client = Client::connect_to(app_id, endpoint).await.unwrap();
    client
        .register_app("Owned app fixture", vec![])
        .await
        .unwrap();
    let metadata = BTreeMap::from([
        ("centeralsync.set_id".into(), id.into()),
        (
            "centeralsync.name".into(),
            "Shared identifier, distinct app".into(),
        ),
        ("centeralsync.alpha".into(), "true".into()),
    ]);
    let mut records = Vec::new();
    for (resource_id, kind) in [
        (files_resource(id), ResourceKind::Hyperdrive),
        (manifest_resource(id), ResourceKind::KeyValue),
        (entries_resource(id), ResourceKind::AppendOnlyLog),
    ] {
        records.push(
            client
                .register_resource(resource_id, "Owned resource", kind, metadata.clone())
                .await
                .unwrap(),
        );
    }
    records
}

#[tokio::test]
async fn application_namespaces_keep_same_resource_ids_separate_and_sync_real_edits() {
    owned_provider(|root, endpoint, account| async move {
        let id = "67".repeat(16);
        let settings_client = Client::connect_to(APP_A, &endpoint).await.unwrap();
        settings_client
            .register_app("Owned app fixture", vec![])
            .await
            .unwrap();
        for (key, metadata_id) in [
            ("config/settings", "settings"),
            ("config/profile", id.as_str()),
        ] {
            settings_client
                .register_resource(
                    key,
                    "Application configuration",
                    ResourceKind::KeyValue,
                    BTreeMap::from([
                        ("centeralsync.set_id".into(), metadata_id.into()),
                        ("centeralsync.name".into(), "Configuration metadata".into()),
                    ]),
                )
                .await
                .unwrap();
        }
        settings_client
            .kv_put("config/settings", "theme", b"dark".to_vec())
            .await
            .unwrap();
        let resources_a = provision_same_id(APP_A, &endpoint, &id).await;
        let resources_b = provision_same_id(APP_B, &endpoint, &id).await;
        for (a, b) in resources_a.iter().zip(&resources_b) {
            assert_eq!(a.key.resource_id, b.key.resource_id);
            assert_eq!(a.key.app_id, APP_A);
            assert_eq!(b.key.app_id, APP_B);
            assert_ne!(a.public_key, b.public_key);
        }
        let mut source_a = SyncEngine::open_for_application_with_endpoint(
            scope(APP_A),
            root.join("config-a"),
            endpoint.clone(),
        )
        .unwrap();
        let mut source_b = SyncEngine::open_for_application_with_endpoint(
            scope(APP_B),
            root.join("config-b"),
            endpoint.clone(),
        )
        .unwrap();
        let discovered_a = source_a.discover_for_application().await.unwrap();
        let discovered_b = source_b.discover_for_application().await.unwrap();
        assert_eq!(discovered_a.account_id, account);
        assert_eq!(discovered_b.account_id, account);
        assert_eq!(discovered_a.available.len(), 1);
        assert_eq!(discovered_b.available.len(), 1);
        assert_eq!(discovered_a.available[0].app_id(), APP_A);
        assert_eq!(discovered_b.available[0].app_id(), APP_B);
        assert_eq!(discovered_a.available[0].set().id, id);
        assert_eq!(discovered_b.available[0].set().id, id);
        assert_eq!(
            discovered_a.available[0].set().name,
            "Shared identifier, distinct app"
        );
        let before_cross_app = read_config(&root.join("config-a"));
        let raw_folder = root.join("never-created-from-raw-id");
        assert!(
            source_a
                .attach_set(&id, "Unbound raw selection", raw_folder.clone(), vec![])
                .is_err()
        );
        assert!(!raw_folder.exists());
        assert_eq!(read_config(&root.join("config-a")), before_cross_app);
        let cross_folder = root.join("never-created-from-app-b");
        assert!(
            source_a
                .attach_application_set_for_account(
                    &discovered_b.available[0],
                    "Wrong application descriptor",
                    cross_folder.clone(),
                    vec![]
                )
                .await
                .is_err()
        );
        assert!(!cross_folder.exists());
        assert_eq!(read_config(&root.join("config-a")), before_cross_app);
        let set_a = source_a
            .attach_application_set_for_account(
                &discovered_a.available[0],
                "Application A",
                root.join("folder-a"),
                vec![],
            )
            .await
            .unwrap();
        let set_b = source_b
            .attach_application_set_for_account(
                &discovered_b.available[0],
                "Application B",
                root.join("folder-b"),
                vec![],
            )
            .await
            .unwrap();
        std::fs::write(
            set_a.local_root.join("settings.txt"),
            b"application A original",
        )
        .unwrap();
        std::fs::write(
            set_b.local_root.join("settings.txt"),
            b"application B separate",
        )
        .unwrap();
        source_a.sync_expected(&set_a).await.unwrap();
        source_b.sync_expected(&set_b).await.unwrap();
        let pinned_endpoint: centeral_sdk::Endpoint =
            serde_json::from_slice(&std::fs::read(&endpoint).unwrap()).unwrap();
        let mut reader = SyncEngine::open_for_application_with_provider_endpoint(
            scope(APP_A),
            root.join("config-a-reader"),
            pinned_endpoint,
        )
        .unwrap();
        let available = reader.discover_for_application().await.unwrap().available;
        let received = reader
            .attach_application_set_for_account(
                &available[0],
                "Application A receiver",
                root.join("folder-a-reader"),
                vec![],
            )
            .await
            .unwrap();
        reader.sync_expected(&received).await.unwrap();
        assert_eq!(
            std::fs::read(received.local_root.join("settings.txt")).unwrap(),
            b"application A original"
        );
        assert_eq!(
            std::fs::read(set_b.local_root.join("settings.txt")).unwrap(),
            b"application B separate"
        );
        // A different-size edit guarantees content change without clock/sleep assumptions.
        std::fs::write(
            set_a.local_root.join("settings.txt"),
            b"application A changed settings, revision two",
        )
        .unwrap();
        source_a.sync(&id).await.unwrap();
        reader.sync(&id).await.unwrap();
        assert_eq!(
            std::fs::read(received.local_root.join("settings.txt")).unwrap(),
            b"application A changed settings, revision two"
        );
        source_b.sync(&id).await.unwrap();
        assert_eq!(
            std::fs::read(set_b.local_root.join("settings.txt")).unwrap(),
            b"application B separate"
        );
        for app_id in [APP_A, APP_B] {
            let client = Client::connect_to(app_id, &endpoint).await.unwrap();
            let resources = client.list_resources().await.unwrap();
            assert_eq!(resources.len(), if app_id == APP_A { 5 } else { 3 });
            assert!(resources.iter().all(|record| record.key.app_id == app_id));
        }
        assert_eq!(
            settings_client
                .kv_get("config/settings", "theme")
                .await
                .unwrap(),
            Some(b"dark".to_vec())
        );
    })
    .await;
}

#[tokio::test]
async fn retained_sharing_review_cannot_cross_apps_with_identical_folder_snapshots() {
    owned_provider(|root, endpoint, account| async move {
        let id = "89".repeat(16);
        let resources_a = provision_same_id(APP_A, &endpoint, &id).await;
        let resources_b = provision_same_id(APP_B, &endpoint, &id).await;
        let client_a = Client::connect_to(APP_A, &endpoint).await.unwrap();
        let client_b = Client::connect_to(APP_B, &endpoint).await.unwrap();
        let group = client_a.create_group("Owned cross-application review fixture").await.unwrap();
        for (client, resources) in [(&client_a, &resources_a), (&client_b, &resources_b)] {
            for resource in resources {
                client.share_resource(&group.id, &resource.key.resource_id).await.unwrap();
            }
        }
        let config_a = root.join("review-config-a");
        let config_b = root.join("review-config-b");
        let mut a = SyncEngine::open_for_application_with_endpoint(scope(APP_A), config_a, endpoint.clone()).unwrap();
        let mut b = SyncEngine::open_for_application_with_endpoint(scope(APP_B), config_b.clone(), endpoint.clone()).unwrap();
        let available_a = a.discover_for_application().await.unwrap().available;
        let available_b = b.discover_for_application().await.unwrap().available;
        // Deliberately equal user-facing snapshots ensure rejection cannot pass
        // merely because account, local path, name, group or set ID differ.
        // This test never synchronizes either engine against the shared folder.
        let folder = root.join("same-owned-folder");
        let set_a = a.attach_application_set_for_account(&available_a[0], "Same snapshot", folder.clone(), vec![group.id.clone()]).await.unwrap();
        let set_b = b.attach_application_set_for_account(&available_b[0], "Same snapshot", folder, vec![group.id.clone()]).await.unwrap();
        assert_eq!(set_a, set_b);
        assert_eq!(set_a.account_id.as_deref(), Some(account.as_str()));
        for resource in &resources_a {
            client_a.unshare_resource(&group.id, &resource.key.resource_id).await.unwrap();
        }
        let review = a.review_sharing(&set_a, &group.id).await.unwrap();
        let group_before = client_a.group_access_snapshot(&group.id).await.unwrap();
        assert!(resources_a.iter().all(|resource| !group_before.group.resources.contains(&resource.key)));
        let config_before = read_config(&config_b);
        let error = b.apply_sharing(&review).await.unwrap_err();
        assert!(matches!(error, Error::Centeral(ref message)
            if message == "This sharing review belongs to a different application. Review sharing from this application."),
            "wrong cross-application review rejection: {error}");
        assert_eq!(client_a.group_access_snapshot(&group.id).await.unwrap(), group_before);
        assert_eq!(read_config(&config_b), config_before);
        // After any rejected application obtain a fresh review/confirmation.
        // The positive original-app path also proves this is a usable group fixture.
        let fresh_review = a.review_sharing(&set_a, &group.id).await.unwrap();
        a.apply_sharing(&fresh_review).await.unwrap();
        let granted = client_a.group_access_snapshot(&group.id).await.unwrap();
        assert!(resources_a.iter().all(|resource| granted.group.resources.contains(&resource.key)));
        assert!(resources_b.iter().all(|resource| granted.group.resources.contains(&resource.key)));
    }).await;
}
