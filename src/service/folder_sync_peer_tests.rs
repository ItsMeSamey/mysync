//! Explicit owned two-Provider SyncEngine exercise. No saved user state or public
//! bootstrap is used. This is sampled local convergence, not global durability,
//! physical-LAN throughput, or a managed peer-report/remote-ACK qualification.
use super::loopback_goodput::OwnedGoodputPair;
use centeral_sdk::Client;
use centeral_sdk::protocol::{GroupRole, ResourceAccessGrant, ResourceRecord};
use centeralsync_core::{APP_ID, SyncEngine, SyncRunResult, SyncSet};
use futures_util::FutureExt;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

type Result<T> = std::result::Result<T, String>;

fn check(value: bool, message: &str) -> Result<()> {
    if value { Ok(()) } else { Err(message.into()) }
}

fn admitted(deadline: Instant) -> Result<()> {
    check(
        Instant::now() < deadline,
        "owned engine exercise deadline elapsed",
    )
}

// An expired observation never cancels its original test-owned future. The
// enclosing test runner still supplies its independent overall deadline.
async fn drain_owned<T>(
    mut work: std::pin::Pin<&mut impl std::future::Future<Output = T>>,
    deadline: Instant,
    on_expiration: impl FnOnce(),
) -> (bool, T) {
    match tokio::time::timeout_at(deadline, work.as_mut()).await {
        Ok(outcome) => (false, outcome),
        Err(_) => {
            on_expiration();
            (true, work.await)
        }
    }
}

fn bytes_at(path: &Path, expected: &[u8]) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    check(bytes == expected, "owned destination bytes differ")?;
    let actual = hex::encode(Sha256::digest(&bytes));
    check(
        actual == hex::encode(Sha256::digest(expected)),
        "owned destination SHA-256 differs",
    )?;
    Ok(actual)
}

async fn visible_bundle(
    client: &Client,
    expected: &[ResourceRecord],
    deadline: Instant,
) -> Result<()> {
    loop {
        admitted(deadline)?;
        let observed = client
            .list_resources()
            .await
            .map_err(|error| error.to_string())?;
        if expected.iter().all(|resource| observed.contains(resource)) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// Await ordinary replication of the finite records just produced by one actual
// engine run. This is not a forged ACK, cache mutation, or retry of sync work.
async fn observed_entries(
    source: &Client,
    target: &Client,
    set: &SyncSet,
    deadline: Instant,
) -> Result<()> {
    admitted(deadline)?;
    let resource = format!("sync/{}/entries", set.id);
    let expected = source
        .log_read(&resource, 0, 100)
        .await
        .map_err(|error| error.to_string())?;
    check(
        !expected.is_empty() && expected.len() < 100,
        "owned history is empty or outside finite fixture bound",
    )?;
    let expected: BTreeSet<_> = expected.into_iter().collect();
    loop {
        admitted(deadline)?;
        let observed = target
            .log_read(&resource, 0, 100)
            .await
            .map_err(|error| error.to_string())?;
        if observed.len() < 100 && observed.into_iter().collect::<BTreeSet<_>>() == expected {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// Entry history and file objects replicate independently. Observe the exact
// finite payloads through ordinary authorized reads before this success-only
// fixture runs an engine once; never retry sync or supply missing objects.
async fn observed_inputs(
    source: &Client,
    target: &Client,
    set: &SyncSet,
    inputs: &[(&str, &[u8])],
    deadline: Instant,
) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct PublishedEntry {
        path: String,
        entry: centeralsync_core::ManifestEntry,
    }

    observed_entries(source, target, set, deadline).await?;
    admitted(deadline)?;
    let blocks = source
        .log_read(&format!("sync/{}/entries", set.id), 0, 100)
        .await
        .map_err(|error| error.to_string())?;
    check(
        !blocks.is_empty() && blocks.len() < 100 && !inputs.is_empty(),
        "owned payload history is outside the finite fixture bound",
    )?;
    let records = blocks
        .iter()
        .map(|block| {
            serde_json::from_slice::<PublishedEntry>(block).map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>>>()?;
    let files = format!("sync/{}/files", set.id);
    for &(path, expected) in inputs {
        let hash = hex::encode(Sha256::digest(expected));
        let mut matches = records.iter().filter(|record| {
            record.path == path && !record.entry.deleted && record.entry.content_hash == hash
        });
        let entry = &matches.next().ok_or("exact published input absent")?.entry;
        check(
            matches.next().is_none()
                && entry.size == expected.len() as u64
                && (1..100).contains(&entry.chunks),
            "published input is ambiguous or outside the finite fixture bound",
        )?;
        let object = entry.object_key.as_ref().ok_or("published object absent")?;
        let mut bytes = Vec::with_capacity(expected.len());
        for index in 0..entry.chunks {
            let key = format!(".centeralsync/objects/{object}/{index:08}");
            loop {
                admitted(deadline).map_err(|error| format!("{error}: {path}, chunk {index}"))?;
                if let Some(chunk) = target
                    .file_get(&files, &key)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    check(
                        chunk.len() <= expected.len().saturating_sub(bytes.len()),
                        "replicated input exceeds its exact expected size",
                    )?;
                    bytes.extend_from_slice(&chunk);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        check(
            bytes == expected && hex::encode(Sha256::digest(&bytes)) == hash,
            "replicated input differs from its exact expected bytes and SHA-256",
        )?;
    }
    Ok(())
}

async fn run(engine: &mut SyncEngine, set: &SyncSet, deadline: Instant) -> Result<SyncRunResult> {
    admitted(deadline)?;
    let result = engine
        .sync_expected_observed_completion(set, &mut |_| {})
        .await
        .map_err(|error| error.to_string())?;
    check(
        result.completed.is_some(),
        "real enabled engine run produced no completion",
    )?;
    check(
        result.report.conflicts == 0,
        "sequential fixture unexpectedly conflicted",
    )?;
    Ok(result)
}

fn preserved_copy(
    root: &Path,
    result: &SyncRunResult,
    expected: &[u8],
) -> Result<std::path::PathBuf> {
    check(
        result.report.preserved_local.len() == 1,
        "expected exactly one original-byte preservation",
    )?;
    let relative = Path::new(&result.report.preserved_local[0]);
    check(
        relative.components().count() == 2
            && relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
        "owned preserved-copy location is not an exact relative child",
    )?;
    let path = root.join(relative);
    check(
        std::fs::symlink_metadata(&path)
            .map_err(|error| error.to_string())?
            .file_type()
            .is_file(),
        "owned preserved copy is not a regular file",
    )?;
    bytes_at(&path, expected)?;
    Ok(path)
}

fn same_view(first: &SyncRunResult, second: &SyncRunResult) -> Result<()> {
    let first = first
        .completed
        .as_ref()
        .ok_or("first local completion absent")?;
    let second = second
        .completed
        .as_ref()
        .ok_or("second local completion absent")?;
    check(
        first.bundle == second.bundle
            && first.checkpoint == second.checkpoint
            && first.logical_entries == second.logical_entries,
        "two completed local logical views differ",
    )
}

// Use ordinary storage probes without replacing the engine's legacy manifest key.
async fn write_folder_probe(
    client: &Client,
    set: &SyncSet,
    value: &[u8],
    writable: bool,
) -> Result<()> {
    let files = format!("sync/{}/files", set.id);
    let manifest = format!("sync/{}/manifest", set.id);
    let entries = format!("sync/{}/entries", set.id);
    let results = [
        (
            "files",
            client.file_put(&files, "acl-probe", value.to_vec()).await,
        ),
        (
            "manifest",
            client.kv_put(&manifest, "acl-probe", value.to_vec()).await,
        ),
        ("entries", client.log_append(&entries, value.to_vec()).await),
    ];
    for (family, result) in results {
        match result {
            Ok(()) if writable => (),
            Err(centeral_sdk::Error::Rejected { code, .. })
                if !writable && code == "permission_denied" => {}
            other => {
                return Err(format!(
                    "{} {family} expected writable={writable}: {other:?}",
                    set.name
                ));
            }
        }
    }
    Ok(())
}

async fn observe_folder_probe(
    client: &Client,
    set: &SyncSet,
    present: &[u8],
    denied: Option<&[u8]>,
    deadline: Instant,
) -> Result<()> {
    let files = format!("sync/{}/files", set.id);
    let manifest = format!("sync/{}/manifest", set.id);
    let entries = format!("sync/{}/entries", set.id);
    loop {
        admitted(deadline)?;
        let file = client
            .file_get(&files, "acl-probe")
            .await
            .map_err(|error| error.to_string())?;
        let value = client
            .kv_get(&manifest, "acl-probe")
            .await
            .map_err(|error| error.to_string())?;
        let log = client
            .log_read(&entries, 0, 100)
            .await
            .map_err(|error| error.to_string())?;
        check(
            log.len() < 100,
            "folder probe exceeded its finite log bound",
        )?;
        if let Some(denied) = denied {
            check(
                !log.iter().any(|block| block.as_slice() == denied),
                "denied entries probe was stored",
            )?;
        }
        if file.as_deref() == Some(present)
            && value.as_deref() == Some(present)
            && log
                .iter()
                .filter(|block| block.as_slice() == present)
                .count()
                == 1
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn observe_folder_role(
    client: &Client,
    bundle: &[ResourceRecord],
    group: &str,
    role: GroupRole,
    deadline: Instant,
) -> Result<()> {
    loop {
        admitted(deadline)?;
        let mut settled = true;
        for resource in bundle {
            let access = client
                .resource_access(&resource.key.resource_id, &resource.public_key)
                .await
                .map_err(|error| error.to_string())?;
            check(
                access.key == resource.key
                    && access.public_key == resource.public_key
                    && access.can_read,
                "shared folder resource lost its identity or read access",
            )?;
            settled &= access.can_write == role.can_write()
                && access.grants.as_slice()
                    == [ResourceAccessGrant::Group {
                        group_id: group.into(),
                        role,
                    }];
        }
        if settled {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned two-Provider real filesystem sync and normal closure"]
async fn two_owned_providers_sync_real_create_modify_delete_and_close() {
    let mut pair = OwnedGoodputPair::new().expect("owned engine pair");
    let root = pair.root().to_owned();
    let receipt = root.join("two-provider-engine-result.json");
    let marker = root.join("two-provider-engine-started.json");
    std::fs::write(
        &marker,
        serde_json::to_vec_pretty(&serde_json::json!({
            "status":"STARTED_NOT_QUALIFIED", "exercise_seconds":120, "cleanup_seconds":60,
            "retained_fixture":root, "receipt":receipt
        }))
        .expect("encode owned engine start marker"),
    )
    .expect("retain owned engine marker");
    eprintln!("two_provider_engine_fixture={}", root.display());
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut evidence = serde_json::json!({"actual_engine_work":false});
    // The original future owns both engines and all in-flight calls. A deadline
    // records failure and closes subsequent step admission, but never drops or
    // replaces the in-flight sync. Drain it before ordinary Provider cleanup.
    let mut exercise = Box::pin(AssertUnwindSafe(async {
        pair.setup_with_runtimes().await?;
        admitted(deadline)?;
        let first = pair.side(0)?;
        let second = pair.side(1)?;
        check(first.account_id != second.account_id && first.device_id != second.device_id
            && first.endpoint.port != second.endpoint.port && first.endpoint.token != second.endpoint.token,
            "fixture did not create two distinct authenticated Provider endpoints")?;
        let owner = pair.client(0, APP_ID).await?;
        let recipient = pair.client(1, APP_ID).await?;
        for client in [&owner, &recipient] {
            client.register_app("Owned filesystem sync", Vec::new()).await.map_err(|error| error.to_string())?;
        }
        let group = owner.create_group("Owned filesystem sync group").await.map_err(|error| error.to_string())?;
        let a_root = root.join("folder-a");
        let b_root = root.join("folder-b");
        let sentinel = root.join("unrelated-owned-sentinel.txt");
        std::fs::create_dir(&a_root).map_err(|error| error.to_string())?;
        std::fs::create_dir(&b_root).map_err(|error| error.to_string())?;
        std::fs::write(&sentinel, b"outside both sync roots").map_err(|error| error.to_string())?;
        let initial: Vec<u8> = (0..32_785).map(|index| (index % 251) as u8).collect();
        let changed: Vec<u8> = (0..32_798).map(|index| ((index + 43) % 239) as u8).collect();
        std::fs::write(a_root.join("owned.bin"), &initial).map_err(|error| error.to_string())?;
        std::fs::write(a_root.join("keep.txt"), b"retained shared bytes").map_err(|error| error.to_string())?;
        let mut a = SyncEngine::open_with_provider_endpoint(root.join("sync-a"), first.endpoint)
            .map_err(|error| error.to_string())?;
        let mut b = SyncEngine::open_with_provider_endpoint(root.join("sync-b"), second.endpoint)
            .map_err(|error| error.to_string())?;
        // Configured groups require the ordinary exact sharing review before
        // this staged setup may become active. Review once, apply once, then
        // resume that same saved setup; never create another space or set flags.
        match a.add_set_for_account(&first.account_id, "Owned peer folder", a_root.clone(), vec![group.id.clone()]).await {
            Err(centeralsync_core::Error::SharingReviewRequired { group_id }) if group_id == group.id => {}
            Err(error) => return Err(error.to_string()),
            Ok(_) => return Err("configured group setup became active before sharing review".into()),
        }
        let pending = a.pending_creations().map_err(|error| error.to_string())?;
        check(pending.len() == 1 && a.sets().is_empty(), "sharing review did not retain one inactive setup")?;
        let pending = pending.into_iter().next().ok_or("original pending setup absent")?;
        check(pending.ready_for_sharing() && pending.creates_new_space()
            && pending.set.account_id.as_deref() == Some(first.account_id.as_str())
            && pending.set.local_root == a_root && pending.set.name == "Owned peer folder"
            && pending.set.group_ids == [group.id.clone()],
            "pending sharing setup does not match the exact owned request")?;
        admitted(deadline)?;
        let sharing = a.review_pending_sharing(&pending, &group.id).await.map_err(|error| error.to_string())?;
        let description = sharing.description();
        let expected_roles: BTreeSet<_> = ["files", "manifest", "entries"].into_iter()
            .map(|role| format!("sync/{}/{role}", pending.set.id)).collect();
        check(sharing.pending_creation() == Some(&pending) && !sharing.is_revocation()
            && description.expected_set == pending.set && description.group.group.id == group.id
            && !description.group.revision.is_empty() && description.bundle.len() == 3
            && description.bundle.iter().map(|resource| resource.resource_id.clone()).collect::<BTreeSet<_>>() == expected_roles,
            "review does not bind the exact pending setup, group revision and three-resource scope")?;
        admitted(deadline)?;
        a.apply_sharing(&sharing).await.map_err(|error| error.to_string())?;
        check(a.sets().is_empty() && a.pending_creations().map_err(|error| error.to_string())? == [pending.clone()],
            "sharing approval silently activated or replaced the original setup")?;
        admitted(deadline)?;
        let a_set = a.retry_creation(&pending).await.map_err(|error| error.to_string())?;
        check(a_set.id == pending.set.id && a_set.local_root == a_root
            && a_set.account_id == pending.set.account_id && a_set.group_ids == pending.set.group_ids
            && a.pending_creations().map_err(|error| error.to_string())?.is_empty(),
            "resumed setup did not retain its exact folder and resource identity")?;
        let resources: Vec<_> = owner.list_resources().await.map_err(|error| error.to_string())?
            .into_iter().filter(|resource| resource.metadata.get("centeralsync.set_id") == Some(&a_set.id)).collect();
        check(resources.len() == 3, "created sync space did not contain exactly three resources")?;
        let unavailable = recipient.list_resources().await.map_err(|error| error.to_string())?;
        check(resources.iter().all(|resource| !unavailable.iter().any(|other| other.key == resource.key)),
            "ungranted second account could already see the owned sync resources")?;
        let uploaded = run(&mut a, &a_set, deadline).await?;
        check(uploaded.report.uploaded == 2 && uploaded.report.preserved_local.is_empty(),
            "initial engine did not upload both actual files without replacements")?;
        admitted(deadline)?;
        owner.add_group_member(&group.id, &second.account_id, GroupRole::Member).await
            .map_err(|error| error.to_string())?;
        visible_bundle(&recipient, &resources, deadline).await?;
        for resource in &resources {
            let access = recipient.resource_access(&resource.key.resource_id, &resource.public_key).await
                .map_err(|error| error.to_string())?;
            check(access.key == resource.key && access.public_key == resource.public_key
                && access.can_read && access.can_write
                && access.grants.iter().any(|grant| matches!(grant, ResourceAccessGrant::Group { group_id, role }
                    if group_id == &group.id && *role == GroupRole::Member)),
                "second account lacks the exact granted read/write resource identity")?;
        }
        admitted(deadline)?;
        let discovery = b.discover().await.map_err(|error| error.to_string())?;
        check(discovery.account_id == second.account_id, "recipient engine rebound to the wrong account")?;
        let available = discovery.available.iter().find(|set| set.id == a_set.id)
            .ok_or("authorized sync set absent from actual discovery")?;
        let b_set = b.attach_set_for_account(available, "Owned peer folder", b_root.clone(), Vec::new())
            .await.map_err(|error| error.to_string())?;
        observed_inputs(&owner, &recipient, &a_set,
            &[("keep.txt", b"retained shared bytes"), ("owned.bin", initial.as_slice())], deadline).await?;
        let downloaded = run(&mut b, &b_set, deadline).await?;
        check(downloaded.report.downloaded == 2 && downloaded.report.preserved_local.is_empty(),
            "recipient engine did not apply both new files without replacements")?;
        let initial_sha = bytes_at(&b_root.join("owned.bin"), &initial)?;
        bytes_at(&b_root.join("keep.txt"), b"retained shared bytes")?;
        same_view(&uploaded, &downloaded)?;
        evidence = serde_json::json!({"actual_engine_work":true,"two_distinct_provider_endpoints":true,
            "resources_hidden_before_grant":true,"exact_member_grants_verified":true,
            "create_applied_on_second_peer":true,"initial_sha256":initial_sha});

        admitted(deadline)?;
        std::fs::write(b_root.join("owned.bin"), &changed).map_err(|error| error.to_string())?;
        let edited = run(&mut b, &b_set, deadline).await?;
        check(edited.report.uploaded == 1 && edited.report.preserved_local.is_empty(),
            "second engine did not publish its actual edit")?;
        observed_inputs(&recipient, &owner, &a_set, &[("owned.bin", changed.as_slice())], deadline).await?;
        let received = run(&mut a, &a_set, deadline).await?;
        check(received.report.downloaded == 1, "first engine did not apply the reverse edit")?;
        let changed_sha = bytes_at(&a_root.join("owned.bin"), &changed)?;
        bytes_at(&b_root.join("owned.bin"), &changed)?;
        let replacement_backup = preserved_copy(&a_root, &received, &initial)?;
        same_view(&edited, &received)?;
        evidence["reverse_edit_applied"] = true.into();
        evidence["changed_sha256"] = changed_sha.into();

        admitted(deadline)?;
        std::fs::remove_file(a_root.join("owned.bin")).map_err(|error| error.to_string())?;
        let deleted = run(&mut a, &a_set, deadline).await?;
        check(deleted.report.deleted_remote == 1 && deleted.report.preserved_local.is_empty(),
            "first engine did not publish the actual deletion")?;
        observed_entries(&owner, &recipient, &a_set, deadline).await?;
        let removed = run(&mut b, &b_set, deadline).await?;
        check(removed.report.deleted_local == 1 && !b_root.join("owned.bin").exists(),
            "second engine did not apply the deletion")?;
        let deletion_backup = preserved_copy(&b_root, &removed, &changed)?;
        same_view(&deleted, &removed)?;
        let settled_a = run(&mut a, &a_set, deadline).await?;
        let settled_b = run(&mut b, &b_set, deadline).await?;
        check(settled_a.report.changed() == 0 && settled_b.report.changed() == 0
            && settled_a.report.preserved_local.is_empty() && settled_b.report.preserved_local.is_empty(),
            "final unchanged passes still performed file changes")?;
        same_view(&settled_a, &settled_b)?;
        for (folder, backup) in [(&a_root, &replacement_backup), (&b_root, &deletion_backup)] {
            let names: BTreeSet<_> = std::fs::read_dir(folder).map_err(|error| error.to_string())?
                .map(|entry| entry.map(|entry| entry.file_name()).map_err(|error| error.to_string()))
                .collect::<Result<_>>()?;
            let backup_directory = backup.parent().and_then(Path::file_name).ok_or("owned backup parent absent")?;
            check(names == BTreeSet::from([std::ffi::OsString::from("keep.txt"), backup_directory.to_os_string()]),
                "final owned tree contains an unexpected file or staging entry")?;
            bytes_at(&folder.join("keep.txt"), b"retained shared bytes")?;
        }
        bytes_at(&sentinel, b"outside both sync roots")?;
        admitted(deadline)?;
        a.remove_set_expected(&a_set).map_err(|error| error.to_string())?;
        b.remove_set_expected(&b_set).map_err(|error| error.to_string())?;
        check(a.sets().is_empty() && b.sets().is_empty(), "ordinary local detach did not settle")?;
        for folder in [&a_root, &b_root] { bytes_at(&folder.join("keep.txt"), b"retained shared bytes")?; }
        bytes_at(&replacement_backup, &initial)?;
        bytes_at(&deletion_backup, &changed)?;
        evidence["deletion_applied"] = true.into();
        evidence["final_no_change_passes"] = true.into();
        evidence["matching_sampled_local_checkpoints"] = true.into();
        evidence["ordinary_detach_kept_bytes"] = true.into();
        evidence["replacement_and_deletion_original_bytes_preserved"] = true.into();
        evidence["unrelated_sentinel_unchanged"] = true.into();
        Ok::<(), String>(())
    }).catch_unwind());
    let (deadline_exceeded, outcome) = drain_owned(exercise.as_mut(), deadline, || {
        let _ = std::fs::write(
            root.join("engine-drain-pending.json"),
            b"{\"status\":\"ORIGINAL_ENGINE_CALL_STILL_OWNED\"}",
        );
    })
    .await;
    drop(exercise);
    let mut errors = Vec::new();
    if deadline_exceeded {
        errors.push(
            "120s exercise deadline exceeded; original engine call drained before cleanup".into(),
        );
    }
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => errors.push(error),
        Err(_) => {
            errors.push("owned engine exercise panicked; local recovery evidence retained".into())
        }
    }
    // The engine future is terminal before cleanup. Keep the same actual pair
    // and drain its original cleanup future even if the observation budget ends.
    let mut cleanup = Box::pin(AssertUnwindSafe(pair.cleanup()).catch_unwind());
    let (cleanup_deadline_exceeded, cleanup_outcome) = drain_owned(
        cleanup.as_mut(),
        Instant::now() + Duration::from_secs(60),
        || {
            let _ = std::fs::write(
                root.join("pair-cleanup-pending.json"),
                b"{\"status\":\"ORIGINAL_PAIR_CLEANUP_STILL_OWNED\"}",
            );
        },
    )
    .await;
    drop(cleanup);
    let cleanup_ok = matches!(cleanup_outcome, Ok(Ok(())));
    if cleanup_deadline_exceeded {
        errors.push("60s cleanup deadline exceeded; original cleanup retained and drained".into());
    }
    match cleanup_outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => errors.push(error),
        Err(_) => {
            errors.push("original pair cleanup panicked; owner disposition unresolved".into())
        }
    }
    let remaining = pair.owned_remaining();
    let endpoints_absent =
        !(0..2).any(|index| root.join(format!("ipc-{index}/endpoint.json")).exists());
    let pass = errors.is_empty() && cleanup_ok && remaining.is_empty() && endpoints_absent;
    let saved = serde_json::to_vec_pretty(&serde_json::json!({
        "pass":pass,"evidence":evidence,"cleanup_completed":cleanup_ok,
        "remaining_original_owners":remaining,"endpoints_absent":endpoints_absent,"errors":errors,
        "exercise_seconds":120,"cleanup_seconds":60,"retained_fixture":root,
        "scope":"Two owned software-loopback Providers and real local filesystem engines; sampled file/checkpoint agreement only.",
        "physical_lan":false,"global_durability":false,"managed_peer_report_acceptance":false
    })).map_err(|error| error.to_string()).and_then(|bytes| std::fs::write(&receipt, bytes).map_err(|error| error.to_string()));
    if !cleanup_ok || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        pass && saved.is_ok(),
        "owned two-Provider engine result: {receipt:?}; receipt {saved:?}"
    );
}

async fn add_acl_fixture_folder(
    engine: &mut SyncEngine,
    owner: &Client,
    recipient: &Client,
    accounts: (&str, &str),
    folder: (&Path, &str),
    role: GroupRole,
    deadline: Instant,
) -> Result<(SyncSet, String, Vec<ResourceRecord>)> {
    admitted(deadline)?;
    let (folder, name) = folder;
    std::fs::create_dir(folder).map_err(|error| error.to_string())?;
    let set = engine
        .add_set_for_account(accounts.0, name, folder.to_path_buf(), Vec::new())
        .await
        .map_err(|error| error.to_string())?;
    let group = owner
        .create_group(name)
        .await
        .map_err(|error| error.to_string())?;
    owner
        .add_group_member(&group.id, accounts.1, role)
        .await
        .map_err(|error| error.to_string())?;
    let review = engine
        .review_group_sharing(&set, &group.id)
        .await
        .map_err(|error| error.to_string())?;
    engine
        .apply_sharing(&review)
        .await
        .map_err(|error| error.to_string())?;
    let bundle: Vec<_> = owner
        .list_resources()
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|resource| resource.metadata.get("centeralsync.set_id") == Some(&set.id))
        .collect();
    check(
        bundle.len() == 3,
        "ACL fixture folder lacks the exact three-resource bundle",
    )?;
    visible_bundle(recipient, &bundle, deadline).await?;
    Ok((set, group.id, bundle))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned two-Provider folder resource permission exercise"]
async fn one_peer_has_independent_rights_to_two_sync_folders() {
    let mut pair = OwnedGoodputPair::new().expect("owned folder ACL pair");
    let root = pair.root().to_owned();
    eprintln!("two_provider_folder_acl_fixture={}", root.display());
    let deadline = Instant::now() + Duration::from_secs(120);
    // Drain the original work and cleanup futures even if their observation
    // budgets expire. The enclosing test runner retains its existing outer bound.
    let mut exercise = Box::pin(
        AssertUnwindSafe(async {
            pair.setup_with_runtimes().await?;
            let owner_side = pair.side(0)?;
            let recipient_side = pair.side(1)?;
            let accounts = (
                owner_side.account_id.as_str(),
                recipient_side.account_id.as_str(),
            );
            check(
                accounts.0 != accounts.1 && owner_side.device_id != recipient_side.device_id,
                "ACL fixture requires two distinct accounts and devices",
            )?;
            let owner = pair.client(0, APP_ID).await?;
            let recipient = pair.client(1, APP_ID).await?;
            for client in [&owner, &recipient] {
                client
                    .register_app("Owned folder ACL", Vec::new())
                    .await
                    .map_err(|error| error.to_string())?;
            }
            let mut engine = SyncEngine::open_with_provider_endpoint(
                root.join("sync-owner"),
                owner_side.endpoint,
            )
            .map_err(|error| error.to_string())?;
            let (read_only, read_only_group, read_only_bundle) = add_acl_fixture_folder(
                &mut engine,
                &owner,
                &recipient,
                accounts,
                (
                    &root.join("folder-read-only"),
                    "Owned initially read-only folder",
                ),
                GroupRole::Spectator,
                deadline,
            )
            .await?;
            let (writable, writable_group, writable_bundle) = add_acl_fixture_folder(
                &mut engine,
                &owner,
                &recipient,
                accounts,
                (&root.join("folder-writable"), "Owned writable folder"),
                GroupRole::Member,
                deadline,
            )
            .await?;
            write_folder_probe(&owner, &read_only, b"owner baseline", true).await?;
            observe_folder_role(
                &recipient,
                &read_only_bundle,
                &read_only_group,
                GroupRole::Spectator,
                deadline,
            )
            .await?;
            observe_folder_role(
                &recipient,
                &writable_bundle,
                &writable_group,
                GroupRole::Member,
                deadline,
            )
            .await?;
            observe_folder_probe(&recipient, &read_only, b"owner baseline", None, deadline).await?;
            write_folder_probe(&recipient, &read_only, b"denied probe", false).await?;
            observe_folder_probe(
                &recipient,
                &read_only,
                b"owner baseline",
                Some(b"denied probe"),
                deadline,
            )
            .await?;
            observe_folder_probe(
                &owner,
                &read_only,
                b"owner baseline",
                Some(b"denied probe"),
                deadline,
            )
            .await?;
            write_folder_probe(
                &recipient,
                &writable,
                b"writable group before role change",
                true,
            )
            .await?;
            observe_folder_probe(
                &recipient,
                &writable,
                b"writable group before role change",
                None,
                deadline,
            )
            .await?;
            observe_folder_probe(
                &owner,
                &writable,
                b"writable group before role change",
                None,
                deadline,
            )
            .await?;

            admitted(deadline)?;
            owner
                .set_group_role(&read_only_group, accounts.1, GroupRole::Member)
                .await
                .map_err(|error| error.to_string())?;
            observe_folder_role(
                &recipient,
                &read_only_bundle,
                &read_only_group,
                GroupRole::Member,
                deadline,
            )
            .await?;
            observe_folder_role(
                &recipient,
                &writable_bundle,
                &writable_group,
                GroupRole::Member,
                deadline,
            )
            .await?;
            observe_folder_probe(
                &recipient,
                &read_only,
                b"owner baseline",
                Some(b"denied probe"),
                deadline,
            )
            .await?;
            observe_folder_probe(
                &recipient,
                &writable,
                b"writable group before role change",
                None,
                deadline,
            )
            .await?;
            write_folder_probe(
                &recipient,
                &read_only,
                b"promoted folder after role change",
                true,
            )
            .await?;
            write_folder_probe(
                &recipient,
                &writable,
                b"writable group after role change",
                true,
            )
            .await?;
            observe_folder_probe(
                &recipient,
                &read_only,
                b"promoted folder after role change",
                Some(b"denied probe"),
                deadline,
            )
            .await?;
            observe_folder_probe(
                &owner,
                &read_only,
                b"promoted folder after role change",
                Some(b"denied probe"),
                deadline,
            )
            .await?;
            observe_folder_probe(
                &recipient,
                &writable,
                b"writable group after role change",
                None,
                deadline,
            )
            .await?;
            observe_folder_probe(
                &owner,
                &writable,
                b"writable group after role change",
                None,
                deadline,
            )
            .await?;
            engine
                .remove_set_expected(&read_only)
                .map_err(|error| error.to_string())?;
            engine
                .remove_set_expected(&writable)
                .map_err(|error| error.to_string())?;
            check(
                engine.sets().is_empty(),
                "ACL fixture local detaches did not settle",
            )?;
            owner
                .delete_group(&read_only_group)
                .await
                .map_err(|error| error.to_string())?;
            owner
                .delete_group(&writable_group)
                .await
                .map_err(|error| error.to_string())?;
            Ok::<(), String>(())
        })
        .catch_unwind(),
    );
    let (exercise_expired, exercise_outcome) = drain_owned(exercise.as_mut(), deadline, || {
        eprintln!("ACL exercise expired; draining its original future");
    })
    .await;
    drop(exercise);
    let mut cleanup = Box::pin(AssertUnwindSafe(pair.cleanup()).catch_unwind());
    let (cleanup_expired, cleanup_outcome) = drain_owned(
        cleanup.as_mut(),
        Instant::now() + Duration::from_secs(60),
        || {
            eprintln!("ACL cleanup expired; draining its original future");
        },
    )
    .await;
    drop(cleanup);
    let remaining = pair.owned_remaining();
    let endpoints_absent =
        !(0..2).any(|index| root.join(format!("ipc-{index}/endpoint.json")).exists());
    let cleanup_ok = matches!(cleanup_outcome, Ok(Ok(())));
    let exercise_ok = matches!(exercise_outcome, Ok(Ok(())));
    let pass = exercise_ok
        && cleanup_ok
        && !exercise_expired
        && !cleanup_expired
        && remaining.is_empty()
        && endpoints_absent;
    let report = serde_json::json!({
        "pass": pass,
        "actual_acl_exercise_completed": exercise_ok,
        "exercise_outcome": format!("{exercise_outcome:?}"),
        "exercise_deadline_elapsed": exercise_expired,
        "cleanup_completed": cleanup_ok,
        "cleanup_outcome": format!("{cleanup_outcome:?}"),
        "cleanup_deadline_elapsed": cleanup_expired,
        "remaining_original_owners": remaining,
        "endpoints_absent": endpoints_absent,
        "storage_families": ["files", "manifest", "entries"],
        "scope": "SDK folder resource access on one isolated software-loopback Provider pair"
    });
    let receipt = root.join("two-provider-folder-acl-result.json");
    let saved = std::fs::write(
        &receipt,
        serde_json::to_vec_pretty(&report).expect("encode ACL result"),
    );
    if !cleanup_ok || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        pass && saved.is_ok(),
        "owned two-Provider ACL result: {receipt:?}; receipt {saved:?}; {report}"
    );
}

/// Existing owned loopback fixture, genuine ordinary discovery/attachment and
/// actual engine runs. No unscoped content polling precedes the comparison.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned native enrollment and completed-view transport exercise"]
async fn native_completed_views_follow_real_engine_and_legacy_activity() {
    use centeral_sdk::folder_run::{
        CompletedFolderView, CompletedViewComparison, FolderRunBundle, NativeFolderBinding,
        compare_completed_views,
    };
    use centeral_sdk::managed_sync::ManagedSyncMode;
    use centeral_sdk::native_folder_session::{NativeCompletedPeerState, NativeFolderSession};
    use centeral_sdk::protocol::{Request, Response};
    use std::sync::Arc;
    use tokio::sync::Mutex;
    const OLD_PRIMARY: &[u8] = b"first completed view";
    const OLD_SECONDARY: &[u8] = b"stable companion file";
    const REVISION_TWO: &[u8] = b"second completed view";
    const LATEST_PRIMARY: &[u8] = b"third completed view";
    const LATEST_SECONDARY: &[u8] = b"changed companion file";
    let mut pair = OwnedGoodputPair::new().expect("owned native completed-view pair");
    let root = pair.root().to_owned();
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut evidence = serde_json::Value::Null;
    let mut work = Box::pin(AssertUnwindSafe(async {
        pair.setup_with_runtimes().await?;
        let first = pair.side(0)?;
        let second = pair.side(1)?;
        let owner = pair.client(0, APP_ID).await?;
        let recipient = pair.client(1, APP_ID).await?;
        for client in [&owner, &recipient] { client.register_app("Owned native completed views", Vec::new()).await.map_err(|e| e.to_string())?; }
        let ar = root.join("native-completed-a"); let br = root.join("native-completed-b");
        std::fs::create_dir(&ar).map_err(|e| e.to_string())?;
        std::fs::create_dir(&br).map_err(|e| e.to_string())?;
        std::fs::write(ar.join("owned.txt"), OLD_PRIMARY).map_err(|e| e.to_string())?;
        std::fs::write(ar.join("companion.txt"), OLD_SECONDARY).map_err(|e| e.to_string())?;
        let mut a = SyncEngine::open_with_provider_endpoint(root.join("native-store-a"), first.endpoint).map_err(|e| e.to_string())?;
        let mut b = SyncEngine::open_with_provider_endpoint(root.join("native-store-b"), second.endpoint).map_err(|e| e.to_string())?;
        let aset = a.add_set_for_account(&first.account_id, "Owned native view", ar.clone(), Vec::new()).await.map_err(|e| e.to_string())?;
        let resources: Vec<_> = owner.list_resources().await.map_err(|e| e.to_string())?.into_iter()
            .filter(|r| r.metadata.get("centeralsync.set_id") == Some(&aset.id)).collect();
        let bundle = FolderRunBundle::from_resources(APP_ID, &aset.id, &resources).ok_or("exact native bundle absent")?;
        let group = owner.create_group("Owned native completed-view sharing").await.map_err(|e| e.to_string())?;
        owner.add_group_member(&group.id, &second.account_id, GroupRole::Member).await.map_err(|e| e.to_string())?;
        let review = a.review_group_sharing(&aset, &group.id).await.map_err(|e| e.to_string())?;
        a.apply_sharing(&review).await.map_err(|e| e.to_string())?;
        visible_bundle(&recipient, &resources, deadline).await?;
        // These ordinary discovery/access calls must not create a legacy-data latch.
        let discovery = b.discover().await.map_err(|e| e.to_string())?;
        let available = discovery.available.iter().find(|s| s.id == aset.id).ok_or("ordinary native discovery absent")?;
        let bset = b.attach_set_for_account(available, "Owned native view", br.clone(), Vec::new()).await.map_err(|e| e.to_string())?;
        async fn session(client: &Client, bundle: &FolderRunBundle, attachment: &str) -> Result<(Arc<Mutex<NativeFolderSession>>, NativeFolderBinding)> {
            let context = client.native_folder_provider_identity().await.map_err(|e| e.to_string())?;
            let mut session = client.open_native_folder_session_with_actions(context.account_public_key.clone(), context.provider_instance.clone()).await.map_err(|e| e.to_string())?;
            let binding = NativeFolderBinding { account_public_key: context.account_public_key,
                provider_instance: context.provider_instance, attachment_incarnation: attachment.into(),
                bundle: bundle.clone(), mode: ManagedSyncMode::SendReceive };
            session.attach(binding.clone()).await.map_err(|e| e.to_string())?;
            Ok((Arc::new(Mutex::new(session)), binding))
        }
        async fn native_run(engine: &mut SyncEngine, set: &SyncSet, session: &Arc<Mutex<NativeFolderSession>>, attachment: &str, deadline: Instant) -> Result<SyncRunResult> {
            admitted(deadline)?;
            session.lock().await.begin(attachment).await.map_err(|e| e.to_string())?;
            engine.set_native_folder_session(session.clone(), attachment.into());
            let result = run(engine, set, deadline).await;
            let completion = result.as_ref().ok().and_then(|result| result.completed.clone());
            // This test has no additional outer worker after the original engine future.
            session.lock().await.complete(attachment, completion).await.map_err(|e| e.to_string())?;
            result
        }
        let (sa, _) = session(&owner, &bundle, "native-test-a").await?;
        let (sb, b_binding) = session(&recipient, &bundle, "native-test-b").await?;
        native_run(&mut a, &aset, &sa, "native-test-a", deadline).await?;
        loop {
            native_run(&mut b, &bset, &sb, "native-test-b", deadline).await?;
            if bytes_at(&br.join("owned.txt"), OLD_PRIMARY).is_ok()
                && bytes_at(&br.join("companion.txt"), OLD_SECONDARY).is_ok() { break; }
            admitted(deadline)?; tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let targets = sa.lock().await.targets("native-test-a").await.map_err(|e| e.to_string())?;
        let target = targets.into_iter().find(|t| t.account_public_key == second.account_id && t.device_id == second.device_id)
            .ok_or("actual authorized connected native target absent")?;
        let matched = sa.lock().await.check("native-test-a", target.clone()).await.map_err(|e| e.to_string())?;
        let NativeCompletedPeerState::Completed { view: remote, .. } = &matched.peer else { return Err(format!("peer has no actual Completed view: {:?}", matched.peer)); };
        check(compare_completed_views(matched.local.as_ref(), Some(remote)) == CompletedViewComparison::Match,
            "actual native completed views did not match")?;
        // A commits revision two while B still has the first revision.
        let path_a = ar.join("owned.txt");
        let path_b = br.join("owned.txt");
        std::fs::write(&path_a, REVISION_TWO).map_err(|e| e.to_string())?;
        let second_a = native_run(&mut a, &aset, &sa, "native-test-a", deadline).await?;
        check(second_a.report.uploaded == 1, "A did not publish the second revision")?;
        let local = CompletedFolderView::from(second_a.completed.as_ref().ok_or("A did not complete revision two")?);
        let a_sha = bytes_at(&path_a, REVISION_TWO)?;
        let differed = sa.lock().await.check("native-test-a", target.clone()).await.map_err(|e| e.to_string())?;
        let NativeCompletedPeerState::Completed { view: remote, .. } = &differed.peer else { return Err("peer's prior idle completed view disappeared".into()); };
        check(differed.local.as_ref() == Some(&local)
            && compare_completed_views(differed.local.as_ref(), Some(remote)) == CompletedViewComparison::Differ,
            "different real completed views were not distinguished")?;
        admitted(deadline)?;
        sb.lock().await.begin("native-test-b").await.map_err(|e| e.to_string())?;
        // Probe only B's active exact native attachment for replicated data.
        async fn await_revisions(session: &Arc<Mutex<NativeFolderSession>>, set: &SyncSet,
            revisions: &[(&str, &[u8])], deadline: Instant) -> Result<()> {
            let entries_id = format!("sync/{}/entries", set.id);
            let files_id = format!("sync/{}/files", set.id);
            let hashes: Vec<_> = revisions.iter().map(|(_, bytes)| hex::encode(Sha256::digest(bytes))).collect();
            loop {
                admitted(deadline)?;
                let mut session = session.lock().await;
                let Response::Blocks(blocks) = session.request("native-test-b", Request::LogRead {
                    resource_id: entries_id.clone(), start: 0, limit: 100,
                }).await.map_err(|e| e.to_string())? else { return Err("unexpected scoped entries response".into()); };
                check(blocks.len() < 100, "owned entries exceeded the test bound")?;
                let mut ready = BTreeSet::new();
                for block in blocks {
                    let record: serde_json::Value = serde_json::from_slice(&block).map_err(|e| e.to_string())?;
                    let entry = &record["entry"];
                    for ((path, expected), hash) in revisions.iter().zip(&hashes) {
                        if record["path"].as_str() != Some(*path) || entry["content_hash"].as_str() != Some(hash.as_str()) { continue; }
                        let key = entry["object_key"].as_str().ok_or("revision has no immutable object key")?;
                        let Response::Value(bytes) = session.request("native-test-b", Request::FileGet {
                            resource_id: files_id.clone(), path: format!(".centeralsync/objects/{key}/00000000"),
                        }).await.map_err(|e| e.to_string())? else { return Err("unexpected scoped object response".into()); };
                        if let Some(bytes) = bytes {
                            check(bytes.as_slice() == *expected, "replicated object bytes differ")?;
                            ready.insert(*path);
                        }
                    }
                }
                if ready.len() == revisions.len() { return Ok(()); }
                drop(session);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let ready = await_revisions(&sb, &bset, &[("owned.txt", REVISION_TWO)], deadline).await;
        if let Err(error) = ready {
            sb.lock().await.complete("native-test-b", None).await.map_err(|e| e.to_string())?;
            return Err(error);
        }
        b.set_native_folder_session(sb.clone(), "native-test-b".into());
        let mut original = Box::pin(run(&mut b, &bset, deadline));
        let (sample, original_result) = match futures::poll!(original.as_mut()) {
            std::task::Poll::Pending => {
                // Capture exact old bytes on both sides of the authenticated sample
                // while this same engine future is suspended. Then drain the run.
                let sample = async {
                    let before = bytes_at(&path_b, OLD_PRIMARY)?;
                    let during = sa.lock().await.check("native-test-a", target.clone()).await.map_err(|e| e.to_string())?;
                    let after = bytes_at(&path_b, OLD_PRIMARY)?;
                    Ok::<_, String>((during, before, after))
                }.await;
                (sample, original.as_mut().await)
            }
            std::task::Poll::Ready(result) => (Err("could not sample the real engine while it was pending".into()), result),
        };
        drop(original);
        let completion = original_result.as_ref().ok().and_then(|result| result.completed.clone());
        sb.lock().await.complete("native-test-b", completion).await.map_err(|e| e.to_string())?;
        let second_b = original_result?;
        let (during, b_before, b_after) = sample?;
        check(during.target == target && during.bundle == bundle
            && during.attachment_incarnation == "native-test-a" && during.local.as_ref() == Some(&local)
            && matches!(during.peer, NativeCompletedPeerState::Running { .. }),
            "the chosen peer did not report its original running engine alongside A's second completion")?;
        check(second_b.report.downloaded == 1 && second_b.report.changed() == 1,
            "B did not apply exactly the second revision")?;
        let b_sha = bytes_at(&path_b, REVISION_TWO)?;
        let final_a_sha = bytes_at(&path_a, REVISION_TWO)?;
        let finished = sa.lock().await.check("native-test-a", target.clone()).await.map_err(|e| e.to_string())?;
        let NativeCompletedPeerState::Completed { view: remote, .. } = &finished.peer else { return Err("peer did not report completion of its original run".into()); };
        check(finished.target == target && finished.bundle == bundle
            && finished.attachment_incarnation == during.attachment_incarnation
            && finished.local.as_ref() == Some(&local)
            && second_b.completed.as_ref().map(CompletedFolderView::from).as_ref() == Some(remote)
            && compare_completed_views(finished.local.as_ref(), Some(remote)) == CompletedViewComparison::Match,
            "the original peer's final completed view did not match A's second revision")?;
        evidence = serde_json::json!({
            "second_revision_a_sha256": a_sha, "pre_run_peer_report": differed,
            "running_peer_report": during, "b_sha256_before_running_report": b_before,
            "b_sha256_after_running_report": b_after, "final_a_sha256": final_a_sha,
            "final_b_sha256": b_sha, "b_applied_changes": second_b.report.downloaded,
            "final_peer_report": finished,
        });
        std::fs::write(&path_a, LATEST_PRIMARY).map_err(|e| e.to_string())?;
        let companion_a = ar.join("companion.txt");
        let companion_b = br.join("companion.txt");
        std::fs::write(&companion_a, LATEST_SECONDARY).map_err(|e| e.to_string())?;
        let latest_a = native_run(&mut a, &aset, &sa, "native-test-a", deadline).await?;
        check(latest_a.report.uploaded == 2 && latest_a.report.changed() == 2,
            "A did not complete both revisions")?;
        let latest_local = CompletedFolderView::from(latest_a.completed.as_ref().ok_or("A has no new completed view")?);
        bytes_at(&path_b, REVISION_TWO)?;
        bytes_at(&companion_b, OLD_SECONDARY)?;

        let b_provider = pair.service(1)?;
        let key = sb.lock().await.begin_with_actions("native-test-b").await.map_err(|e| e.to_string())?;
        let admission = async {
            let key = key.ok_or("ordinary opted B begin did not issue a publisher key")?;
            let publisher = b_provider.native_folder_action_publisher(&b_binding, &key).await
                .ok_or("the original B Provider did not admit an action publisher")?;
            await_revisions(&sb, &bset, &[("owned.txt", LATEST_PRIMARY), ("companion.txt", LATEST_SECONDARY)], deadline).await?;
            Ok::<_, String>(publisher)
        }.await;
        let publisher = match admission {
            Ok(publisher) => publisher,
            Err(error) => {
                sb.lock().await.complete("native-test-b", None).await.map_err(|e| e.to_string())?;
                return Err(error);
            }
        };
        drop(b_provider);
        b.set_native_folder_session_with_action_publisher(sb.clone(), "native-test-b".into(), Some(publisher));
        let (at_half, half) = tokio::sync::oneshot::channel();
        let (resume, hold) = std::sync::mpsc::channel();
        let worker_set = bset.clone();
        let engine_task = tokio::spawn(async move {
            let mut gate = Some((at_half, hold));
            let mut hold_failed = false;
            let result = b.sync_expected_observed_completion(&worker_set, &mut |observation| {
                if observation.progress.completed_changes == 1 && observation.progress.planned_changes == Some(2)
                    && let Some((signal, hold)) = gate.take()
                    && signal.send(()).is_ok()
                {
                    // The engine publishes its handled count before this callback.
                    // The next download waits on a bounded latch while A samples B.
                    hold_failed = tokio::task::block_in_place(move || {
                        hold.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    }).is_err();
                }
            }).await.map_err(|e| e.to_string());
            (b, result, hold_failed)
        });
        let mixed_files = || {
            let primary = std::fs::read(&path_b).map_err(|e| e.to_string())?;
            let companion = std::fs::read(&companion_b).map_err(|e| e.to_string())?;
            check((primary == LATEST_PRIMARY && companion == OLD_SECONDARY)
                || (primary == REVISION_TWO && companion == LATEST_SECONDARY),
                "B was not exactly one successful revision ahead of its baseline")?;
            Ok::<_, String>([hex::encode(Sha256::digest(primary)), hex::encode(Sha256::digest(companion))])
        };
        let captured = AssertUnwindSafe(async {
            tokio::time::timeout_at(deadline, half).await.map_err(|_| "B's real halfway action was not observed")?
                .map_err(|_| "B completed without the halfway action")?;
            let before = mixed_files()?;
            let upgraded = sa.lock().await.check_with_actions("native-test-a", target.clone()).await.map_err(|e| e.to_string())?;
            let legacy = sa.lock().await.check("native-test-a", target.clone()).await.map_err(|e| e.to_string())?;
            let after = mixed_files()?;
            check(before == after, "B changed on disk while halfway gate was held")?;
            Ok::<_, String>((upgraded, legacy, before, after))
        }).catch_unwind().await;
        // An unsuccessful sample (including a panic) still releases and joins the original B worker.
        let resumed = resume.send(()).is_ok();
        let joined = engine_task.await;
        let completion = joined.as_ref().ok().and_then(|(_, result, _)| result.as_ref().ok())
            .and_then(|result| result.completed.clone());
        sb.lock().await.complete("native-test-b", completion).await.map_err(|e| e.to_string())?;
        let (b_joined, latest_b, hold_failed) = joined.map_err(|e| e.to_string())?;
        b = b_joined;
        let latest_b = latest_b?;
        let (upgraded, legacy, before, after) = captured.map_err(|_| "halfway sampler panicked")??;
        check(resumed && !hold_failed, "B's original progress gate expired")?;
        for report in [&upgraded.report, &legacy] {
            check(report.target == target && report.bundle == bundle && report.attachment_incarnation == "native-test-a"
                && report.local.as_ref() == Some(&latest_local) && matches!(report.peer, NativeCompletedPeerState::Running { .. }),
                "authenticated upgraded or legacy sample differs from the original running B and completed A")?;
        }
        let counts = upgraded.action_counts.ok_or("upgraded report lacks the worker's actual counts")?;
        check(counts.handled == 1 && counts.planned == 2, "upgraded report did not carry actual 1/2")?;
        check(latest_b.report.downloaded == 2 && latest_b.report.changed() == 2 && latest_b.report.conflicts == 0,
            "the original B engine did not complete exactly both downloads")?;
        let a_final = [bytes_at(&path_a, LATEST_PRIMARY)?, bytes_at(&companion_a, LATEST_SECONDARY)?];
        let b_final = [bytes_at(&path_b, LATEST_PRIMARY)?, bytes_at(&companion_b, LATEST_SECONDARY)?];
        let terminal = sa.lock().await.check_with_actions("native-test-a", target.clone()).await.map_err(|e| e.to_string())?;
        let NativeCompletedPeerState::Completed { view, .. } = &terminal.report.peer else { return Err("B did not publish a terminal completed report".into()); };
        check(terminal.action_counts.is_none() && terminal.report.target == target && terminal.report.bundle == bundle
            && terminal.report.attachment_incarnation == upgraded.report.attachment_incarnation
            && terminal.report.local.as_ref() == Some(&latest_local)
            && latest_b.completed.as_ref().map(CompletedFolderView::from).as_ref() == Some(view)
            && compare_completed_views(Some(&latest_local), Some(view)) == CompletedViewComparison::Match,
            "B terminal report kept live counts or did not match the original completed A/B views")?;
        evidence["two_action_progress"] = serde_json::json!({
            "upgraded_report": upgraded.report, "handled": counts.handled, "planned": counts.planned,
            "legacy_age_only_report": legacy, "b_sha256_before": before, "b_sha256_after": after,
            "final_a_sha256": a_final, "final_b_sha256": b_final, "final_upgraded_report": terminal.report,
        });
        // A raw legacy content read is an explicit non-enrolled occupancy. It
        // remains unknown; another Begin/Complete or enrollment cannot erase it.
        owner.log_read(&format!("sync/{}/entries", aset.id), 0, 1).await.map_err(|e| e.to_string())?;
        let unavailable = sa.lock().await.check("native-test-a", target).await.map_err(|e| e.to_string())?;
        check(unavailable.local.is_none(), "legacy data activity was erased by a current native owner")?;
        a.clear_native_folder_session(); b.clear_native_folder_session(); drop(a); drop(b);
        Arc::try_unwrap(sa).map_err(|_| "original first session still owned")?.into_inner().close().await.map_err(|e| e.to_string())?;
        Arc::try_unwrap(sb).map_err(|_| "original second session still owned")?.into_inner().close().await.map_err(|e| e.to_string())?;
        Ok::<(), String>(())
    }).catch_unwind());
    let wait = tokio::time::timeout_at(deadline, work.as_mut()).await;
    let timed_out = wait.is_err();
    let result = match wait {
        Ok(result) => result,
        Err(_) => work.as_mut().await,
    };
    drop(work);
    // Drain original owned cleanup; a timeout never substitutes another pair.
    let cleanup = pair.cleanup().await;
    let remaining = pair.owned_remaining();
    if cleanup.is_err() || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    let pass =
        !timed_out && matches!(result, Ok(Ok(()))) && cleanup.is_ok() && remaining.is_empty();
    let receipt = serde_json::json!({ "pass": pass, "evidence": evidence,
        "exercise": format!("{result:?}"), "timed_out": timed_out,
        "cleanup": format!("{cleanup:?}"), "remaining_original_owners": remaining });
    let path = root.join("native-folder-second-revision-reports.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&receipt).unwrap())
        .expect("save native report result");
    assert!(pass, "{path:?}: {receipt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned two-Provider missing folder content recovery"]
async fn missing_folder_content_recovers_on_next_ordinary_sync() {
    use centeralsync_core::{Error, Manifest, ManifestEntry, SyncReport};
    const PATH: &str = "keep.txt";
    const ORIGINAL: &[u8] = b"original recipient bytes";
    const REPLACEMENT: &[u8] = b"later owner publication";
    let mut pair = OwnedGoodputPair::new().expect("owned folder recovery pair");
    let root = pair.root().to_owned();
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut evidence = serde_json::json!({});
    let mut exercise = Box::pin(
        AssertUnwindSafe(async {
            pair.setup_with_runtimes().await?;
            let a = pair.side(0)?;
            let b = pair.side(1)?;
            check(
                a.account_id != b.account_id && a.device_id != b.device_id,
                "expected distinct peers",
            )?;
            let owner = pair.client(0, APP_ID).await?;
            let recipient = pair.client(1, APP_ID).await?;
            for client in [&owner, &recipient] {
                client
                    .register_app("Owned folder recovery", Vec::new())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let mut publisher =
                SyncEngine::open_with_provider_endpoint(root.join("sync-a"), a.endpoint)
                    .map_err(|e| e.to_string())?;
            let (set, _, _) = add_acl_fixture_folder(
                &mut publisher,
                &owner,
                &recipient,
                (&a.account_id, &b.account_id),
                (&root.join("folder-a"), "Owned recovery folder"),
                GroupRole::Member,
                deadline,
            )
            .await?;
            let folder = root.join("folder-b");
            std::fs::create_dir(&folder).map_err(|e| e.to_string())?;
            let mut engine =
                SyncEngine::open_with_provider_endpoint(root.join("sync-b"), b.endpoint)
                    .map_err(|e| e.to_string())?;
            let discovery = engine.discover().await.map_err(|e| e.to_string())?;
            let space = discovery
                .available
                .iter()
                .find(|s| s.id == set.id)
                .ok_or("shared space absent")?;
            let attached = engine
                .attach_set_for_account(space, "Recovery", folder.clone(), Vec::new())
                .await
                .map_err(|e| e.to_string())?;
            let target = folder.join(PATH);
            std::fs::write(&target, ORIGINAL).map_err(|e| e.to_string())?;
            let seed = run(&mut engine, &attached, deadline).await?;
            check(
                seed.report.uploaded == 1,
                "recipient baseline was not uploaded",
            )?;
            observed_entries(&recipient, &owner, &set, deadline).await?;
            let state = root.join("sync-b/state").join(format!("{}.json", set.id));
            let baseline_bytes = std::fs::read(&state).map_err(|e| e.to_string())?;
            let baseline: Manifest =
                serde_json::from_slice(&baseline_bytes).map_err(|e| e.to_string())?;
            let prior = baseline
                .entries
                .get(PATH)
                .ok_or("baseline lacks original file")?;
            let hash = hex::encode(Sha256::digest(REPLACEMENT));
            let key = format!("{hash}-32768");
            let object = format!(".centeralsync/objects/{key}/00000000");
            let files = format!("sync/{}/files", set.id);
            let entries = format!("sync/{}/entries", set.id);
            let next = ManifestEntry {
                content_hash: hash,
                size: REPLACEMENT.len() as u64,
                modified_ms: prior
                    .modified_ms
                    .checked_add(1)
                    .ok_or("baseline timestamp overflow")?,
                deleted: false,
                origin: a.device_id,
                chunks: 1,
                object_key: Some(key),
            };
            let record = serde_json::json!({"path": PATH, "entry": next});
            // Intentionally expose the entry before this immutable object exists on either peer.
            owner
                .log_append(
                    &entries,
                    serde_json::to_vec(&record).map_err(|e| e.to_string())?,
                )
                .await
                .map_err(|e| e.to_string())?;
            observed_entries(&owner, &recipient, &set, deadline).await?;
            for client in [&owner, &recipient] {
                check(
                    client
                        .file_get(&files, &object)
                        .await
                        .map_err(|e| e.to_string())?
                        .is_none(),
                    "controlled chunk already exists",
                )?;
            }
            admitted(deadline)?;
            match engine
                .sync_expected_observed_completion(&attached, &mut |_| {})
                .await
            {
                Err(error @ Error::FolderContentUnavailable { .. }) => {
                    check(
                        matches!(&error, Error::FolderContentUnavailable { path } if path == PATH),
                        "wrong missing path",
                    )?;
                    evidence["first_error"] = error.to_string().into();
                }
                Err(other) => return Err(other.to_string()),
                Ok(_) => return Err("missing content produced a completed sync".into()),
            }
            evidence["first_failure_original_sha256"] = bytes_at(&target, ORIGINAL)?.into();
            check(
                std::fs::read(&state).map_err(|e| e.to_string())? == baseline_bytes,
                "failed sync advanced the recipient baseline",
            )?;
            evidence["first_failure_baseline_sha256"] =
                hex::encode(Sha256::digest(&baseline_bytes)).into();
            admitted(deadline)?;
            owner
                .file_put(&files, &object, REPLACEMENT.to_vec())
                .await
                .map_err(|e| e.to_string())?;
            loop {
                admitted(deadline)?;
                if let Some(bytes) = recipient
                    .file_get(&files, &object)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    check(
                        bytes == REPLACEMENT,
                        "recipient observed incorrect chunk bytes",
                    )?;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let recovered = run(&mut engine, &attached, deadline).await?;
            check(
                recovered.report.downloaded == 1 && recovered.report.changed() == 1,
                "ordinary retry did not apply the single replacement",
            )?;
            preserved_copy(&folder, &recovered, ORIGINAL)?;
            evidence["recovered_sha256"] = bytes_at(&target, REPLACEMENT)?.into();
            let saved: Manifest =
                serde_json::from_slice(&std::fs::read(&state).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            check(
                saved.entries.len() == 1 && saved.entries.get(PATH) == Some(&next),
                "wrong saved revision",
            )?;
            let settled = run(&mut engine, &attached, deadline).await?;
            check(
                settled.report == SyncReport::default(),
                "settled recipient repeated work",
            )?;
            same_view(&recovered, &settled)?;
            Ok::<(), String>(())
        })
        .catch_unwind(),
    );
    let (expired, outcome) = drain_owned(exercise.as_mut(), deadline, || {
        eprintln!("draining folder recovery exercise")
    })
    .await;
    drop(exercise);
    let mut cleanup = Box::pin(AssertUnwindSafe(pair.cleanup()).catch_unwind());
    let (cleanup_expired, cleaned) = drain_owned(
        cleanup.as_mut(),
        Instant::now() + Duration::from_secs(60),
        || eprintln!("draining folder recovery cleanup"),
    )
    .await;
    drop(cleanup);
    let remaining = pair.owned_remaining();
    let endpoints_absent = !(0..2).any(|i| root.join(format!("ipc-{i}/endpoint.json")).exists());
    let cleanup_ok = matches!(cleaned, Ok(Ok(())));
    let pass = matches!(outcome, Ok(Ok(())))
        && !expired
        && cleanup_ok
        && !cleanup_expired
        && remaining.is_empty()
        && endpoints_absent;
    let receipt = serde_json::json!({"pass": pass, "evidence": evidence, "exercise": format!("{outcome:?}"),
        "exercise_expired": expired, "cleanup": format!("{cleaned:?}"), "cleanup_expired": cleanup_expired,
        "remaining_original_owners": remaining, "endpoints_absent": endpoints_absent});
    if !cleanup_ok || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    let path = root.join("two-provider-missing-content-recovery.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&receipt).unwrap())
        .expect("save recovery result");
    assert!(pass, "{path:?}: {receipt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned two-Provider nested folder conflict exercise"]
async fn nested_concurrent_file_conflict_preserves_the_losing_local_bytes_after_reopen() {
    const PATH: &str = "Finance/November/report.txt";
    const BASELINE: &[u8] = b"shared baseline before either edit";
    const LEFT: &[u8] = b"different left local edit";
    const RIGHT: &[u8] = b"independent right local edit before exchange";

    async fn await_input(
        source: &Client,
        destination: &Client,
        set: &SyncSet,
        expected: &[u8],
        deadline: Instant,
    ) -> Result<()> {
        observed_entries(source, destination, set, deadline).await?;
        let expected_hash = hex::encode(Sha256::digest(expected));
        let entries = source
            .log_read(&format!("sync/{}/entries", set.id), 0, 100)
            .await
            .map_err(|error| error.to_string())?;
        let mut object = None;
        for block in entries {
            let record: serde_json::Value =
                serde_json::from_slice(&block).map_err(|error| error.to_string())?;
            if record["path"].as_str() == Some(PATH)
                && record["entry"]["content_hash"].as_str() == Some(expected_hash.as_str())
            {
                object = record["entry"]["object_key"].as_str().map(str::to_owned);
            }
        }
        let object = object.ok_or("actual nested revision has no published object")?;
        let key = format!(".centeralsync/objects/{object}/00000000");
        let files = format!("sync/{}/files", set.id);
        loop {
            admitted(deadline)?;
            if let Some(bytes) = destination
                .file_get(&files, &key)
                .await
                .map_err(|error| error.to_string())?
            {
                return check(
                    bytes == expected,
                    "replicated nested input differs from submitted bytes",
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    let mut pair = OwnedGoodputPair::new().expect("owned nested conflict pair");
    let root = pair.root().to_owned();
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut evidence = serde_json::json!({});
    let mut exercise = Box::pin(AssertUnwindSafe(async {
        pair.setup_with_runtimes().await?;
        let left = pair.side(0)?;
        let right = pair.side(1)?;
        check(left.account_id != right.account_id && left.device_id != right.device_id,
            "expected two independent fixture peers")?;
        let owner = pair.client(0, APP_ID).await?;
        let recipient = pair.client(1, APP_ID).await?;
        for client in [&owner, &recipient] {
            client.register_app("Owned nested conflict", Vec::new()).await.map_err(|error| error.to_string())?;
        }
        let roots = [root.join("left-folder"), root.join("right-folder")];
        let stores = [root.join("left-store"), root.join("right-store")];
        let mut a = SyncEngine::open_with_provider_endpoint(stores[0].clone(), left.endpoint.clone())
            .map_err(|error| error.to_string())?;
        let (aset, _, _) = add_acl_fixture_folder(&mut a, &owner, &recipient,
            (&left.account_id, &right.account_id), (&roots[0], "Owned nested conflict"),
            GroupRole::Member, deadline).await?;
        let paths = [roots[0].join(PATH), roots[1].join(PATH)];
        std::fs::create_dir_all(paths[0].parent().unwrap()).map_err(|error| error.to_string())?;
        std::fs::create_dir(&roots[1]).map_err(|error| error.to_string())?;
        std::fs::write(&paths[0], BASELINE).map_err(|error| error.to_string())?;
        let mut b = SyncEngine::open_with_provider_endpoint(stores[1].clone(), right.endpoint.clone())
            .map_err(|error| error.to_string())?;
        let discover = b.discover().await.map_err(|error| error.to_string())?;
        let available = discover.available.iter().find(|set| set.id == aset.id).ok_or("owned folder missing")?;
        let bset = b.attach_set_for_account(available, "Owned nested conflict", roots[1].clone(), Vec::new())
            .await.map_err(|error| error.to_string())?;
        let initial_a = run(&mut a, &aset, deadline).await?;
        await_input(&owner, &recipient, &aset, BASELINE, deadline).await?;
        let initial_b = run(&mut b, &bset, deadline).await?;
        same_view(&initial_a, &initial_b)?;
        let baseline_sha256 = [bytes_at(&paths[0], BASELINE)?, bytes_at(&paths[1], BASELINE)?];
        check(a.sets()[0].preserved_copies.is_empty() && b.sets()[0].preserved_copies.is_empty(),
            "fixture did not begin with empty copy records")?;

        // Both files are edited before either edit is submitted by Sync.
        std::fs::write(&paths[0], LEFT).map_err(|error| error.to_string())?;
        std::fs::write(&paths[1], RIGHT).map_err(|error| error.to_string())?;
        let edited_sha256 = [bytes_at(&paths[0], LEFT)?, bytes_at(&paths[1], RIGHT)?];
        run(&mut a, &aset, deadline).await?;
        await_input(&owner, &recipient, &aset, LEFT, deadline).await?;
        admitted(deadline)?;
        let compared_b = b.sync_expected_observed_completion(&bset, &mut |_| {}).await
            .map_err(|error| error.to_string())?;
        check(compared_b.report.conflicts == 1, "the two real edits did not produce one conflict")?;
        let winner = std::fs::read(&paths[1]).map_err(|error| error.to_string())?;
        let (loser, losing_bytes, endpoint) = match winner.as_slice() {
            LEFT => (1, RIGHT, right.endpoint),
            RIGHT => {
                await_input(&recipient, &owner, &aset, RIGHT, deadline).await?;
                (0, LEFT, left.endpoint)
            }
            _ => return Err("winner was not one of the two submitted edits".into()),
        };
        let compared_a = run(&mut a, &aset, deadline).await?;
        same_view(&compared_a, &compared_b)?;
        let winner_sha256 = [bytes_at(&paths[0], &winner)?, bytes_at(&paths[1], &winner)?];
        let (report, saved) = if loser == 0 { (&compared_a.report, &a.sets()[0]) }
            else { (&compared_b.report, &b.sets()[0]) };
        let [recorded] = report.preserved_local.as_slice() else {
            return Err("losing peer did not report exactly one copy".into());
        };
        check(saved.preserved_copies.as_slice() == std::slice::from_ref(recorded),
            "stored copy location differs from the real sync report")?;
        let relative = Path::new(recorded);
        check(relative.starts_with("Finance/November") && relative != Path::new(PATH)
            && relative.components().all(|part| matches!(part, std::path::Component::Normal(_))),
            "copy record is not a distinct root-relative path under the original nested folder")?;
        let copy = roots[loser].join(relative);
        check(std::fs::symlink_metadata(&copy).map_err(|error| error.to_string())?.is_file(),
            "reported preserved path is not a regular file")?;
        let preserved_sha256 = bytes_at(&copy, losing_bytes)?;
        let recorded = recorded.clone();
        drop((a, b));
        let reopened = SyncEngine::open_with_provider_endpoint(stores[loser].clone(), endpoint)
            .map_err(|error| error.to_string())?;
        let reloaded = reopened.sets().iter().find(|set| set.id == aset.id).ok_or("original attachment missing on reopen")?;
        check(reloaded.local_root == roots[loser] && reloaded.preserved_copies.as_slice() == std::slice::from_ref(&recorded),
            "reopened attachment did not retain the exact reported copy")?;
        let reopened_sha256 = bytes_at(&copy, losing_bytes)?;
        evidence = serde_json::json!({"original_relative_path": PATH, "preserved_relative_path": recorded,
            "losing_side": loser, "baseline_sha256": baseline_sha256, "edit_sha256": edited_sha256,
            "winner_sha256": winner_sha256, "preserved_sha256": preserved_sha256,
            "preserved_after_reopen_sha256": reopened_sha256, "conflict_count": compared_b.report.conflicts});
        Ok::<(), String>(())
    }).catch_unwind());
    let (expired, outcome) = drain_owned(exercise.as_mut(), deadline, || {
        eprintln!("draining nested conflict exercise")
    })
    .await;
    drop(exercise);
    let mut cleanup = Box::pin(AssertUnwindSafe(pair.cleanup()).catch_unwind());
    let (cleanup_expired, cleaned) = drain_owned(
        cleanup.as_mut(),
        Instant::now() + Duration::from_secs(60),
        || eprintln!("draining nested conflict cleanup"),
    )
    .await;
    drop(cleanup);
    let remaining = pair.owned_remaining();
    let endpoints_absent = !(0..2).any(|i| root.join(format!("ipc-{i}/endpoint.json")).exists());
    let cleanup_ok = matches!(cleaned, Ok(Ok(())));
    let pass = matches!(outcome, Ok(Ok(())))
        && !expired
        && cleanup_ok
        && !cleanup_expired
        && remaining.is_empty()
        && endpoints_absent;
    let receipt = serde_json::json!({"pass": pass, "evidence": evidence, "exercise": format!("{outcome:?}"),
        "exercise_expired": expired, "cleanup": format!("{cleaned:?}"), "cleanup_expired": cleanup_expired,
        "remaining_original_owners": remaining, "endpoints_absent": endpoints_absent});
    if !cleanup_ok || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    let path = root.join("two-provider-nested-file-conflict.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&receipt).unwrap())
        .expect("save nested conflict result");
    assert!(pass, "{path:?}: {receipt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit owned folder demotion and unsent edit preservation"]
async fn demoted_member_keeps_unsent_edit_and_original_checkpoint() {
    use centeralsync_core::{Error, SyncMode};
    const PATH: &str = "report.txt";
    const BASE: &[u8] = b"agreed original report";
    const LOCAL: &[u8] = b"unpublished local corrections";
    const REMOTE: &[u8] = b"new approved owner revision";

    async fn wait_content(
        owner: &Client,
        peer: &Client,
        set: &SyncSet,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<Vec<Vec<u8>>> {
        observed_entries(owner, peer, set, deadline).await?;
        let history = owner
            .log_read(&format!("sync/{}/entries", set.id), 0, 100)
            .await
            .map_err(|e| e.to_string())?;
        let digest = hex::encode(Sha256::digest(bytes));
        let mut object = None;
        for block in &history {
            let record: serde_json::Value =
                serde_json::from_slice(block).map_err(|e| e.to_string())?;
            if record["path"] == PATH && record["entry"]["content_hash"] == digest {
                object = record["entry"]["object_key"].as_str().map(str::to_owned);
            }
        }
        let object = object.ok_or("owner history lacks exact report version")?;
        let chunk = format!(".centeralsync/objects/{object}/00000000");
        loop {
            admitted(deadline)?;
            if let Some(value) = peer
                .file_get(&format!("sync/{}/files", set.id), &chunk)
                .await
                .map_err(|e| e.to_string())?
            {
                check(
                    value == bytes,
                    "replicated object differs from actual owner bytes",
                )?;
                return Ok(history);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    let mut pair = OwnedGoodputPair::new().expect("owned demotion fixture");
    let root = pair.root().to_owned();
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut evidence = serde_json::json!({});
    let mut exercise = Box::pin(AssertUnwindSafe(async {
        pair.setup_with_runtimes().await?;
        let left = pair.side(0)?;
        let right = pair.side(1)?;
        check(left.account_id != right.account_id && left.device_id != right.device_id, "expected independent peers")?;
        let owner = pair.client(0, APP_ID).await?;
        let peer = pair.client(1, APP_ID).await?;
        for client in [&owner, &peer] {
            client.register_app("Owned demotion", Vec::new()).await.map_err(|e| e.to_string())?;
        }
        let left_root = root.join("owner-folder");
        let right_root = root.join("peer-folder");
        let peer_store = root.join("peer-store");
        let mut a = SyncEngine::open_with_provider_endpoint(root.join("owner-store"), left.endpoint).map_err(|e| e.to_string())?;
        let (aset, group, bundle) = add_acl_fixture_folder(&mut a, &owner, &peer, (&left.account_id, &right.account_id), (&left_root, "Reports"), GroupRole::Member, deadline).await?;
        observe_folder_role(&peer, &bundle, &group, GroupRole::Member, deadline).await?;
        std::fs::create_dir(&right_root).map_err(|e| e.to_string())?;
        let open_peer = || SyncEngine::open_with_provider_endpoint(peer_store.clone(), right.endpoint.clone()).map_err(|e| e.to_string());
        let mut b = open_peer()?;
        let list = b.discover().await.map_err(|e| e.to_string())?;
        let offered = list.available.iter().find(|s| s.id == aset.id).ok_or("missing original offer")?;
        let bset = b.attach_set_for_account(offered, "Reports", right_root.clone(), Vec::new()).await.map_err(|e| e.to_string())?;
        check(bset.mode == SyncMode::SendReceive, "peer was not attached as SendReceive")?;
        let local_file = right_root.join(PATH);
        let remote_file = left_root.join(PATH);
        std::fs::write(&remote_file, BASE).map_err(|e| e.to_string())?;
        let owner_initial = run(&mut a, &aset, deadline).await?;
        wait_content(&owner, &peer, &aset, BASE, deadline).await?;
        let peer_initial = run(&mut b, &bset, deadline).await?;
        same_view(&owner_initial, &peer_initial)?;
        bytes_at(&local_file, BASE)?;
        let saved = b.sets()[0].clone();
        let manifest_path = peer_store.join("state").join(format!("{}.json", saved.id));
        let checkpoint = std::fs::read(&manifest_path).map_err(|e| e.to_string())?;
        check(!checkpoint.is_empty() && saved.last_sync_ms.is_some(), "peer has no committed baseline")?;
        drop(b);
        std::fs::write(&local_file, LOCAL).map_err(|e| e.to_string())?;
        owner.set_group_role(&group, &right.account_id, GroupRole::Spectator).await.map_err(|e| e.to_string())?;
        observe_folder_role(&peer, &bundle, &group, GroupRole::Spectator, deadline).await?;
        std::fs::write(&remote_file, REMOTE).map_err(|e| e.to_string())?;
        run(&mut a, &aset, deadline).await?;
        let history = wait_content(&owner, &peer, &aset, REMOTE, deadline).await?;
        let mut b = open_peer()?;
        let denied = b.sync_expected_observed_completion(&saved, &mut |_| {}).await;
        check(matches!(denied, Err(Error::Centeral(ref why)) if why.contains("read-only for this account")), "expected actual write-authority denial")?;
        drop(b);
        let mut b = open_peer()?;
        check(b.sets() == std::slice::from_ref(&saved), "denied operation changed durable attachment")?;
        bytes_at(&local_file, LOCAL)?;
        bytes_at(&manifest_path, &checkpoint)?;
        let changed = b.set_mode_expected(&saved, SyncMode::ReceiveOnly).await.map_err(|e| e.to_string())?;
        let conflict = b.sync_expected_observed_completion(&changed, &mut |_| {}).await;
        check(matches!(conflict, Err(Error::SyncModeConflict { mode: SyncMode::ReceiveOnly, ref path }) if path == PATH), "expected distinct local divergence after explicitly choosing Receive only")?;
        drop(b);
        let b = open_peer()?;
        check(b.sets() == std::slice::from_ref(&changed), "conflict changed durable attachment or progress")?;
        let local_hash = bytes_at(&local_file, LOCAL)?;
        let remote_hash = bytes_at(&remote_file, REMOTE)?;
        let checkpoint_hash = bytes_at(&manifest_path, &checkpoint)?;
        for client in [&owner, &peer] {
            let actual = client.log_read(&format!("sync/{}/entries", aset.id), 0, 100).await.map_err(|e| e.to_string())?;
            check(actual == history, "denial or receive conflict changed actual revision history")?;
        }
        evidence = serde_json::json!({"set": aset.id, "group": group, "local_sha256": local_hash,
            "owner_sha256": remote_hash, "checkpoint_sha256": checkpoint_hash, "history_blocks": history.len(),
            "send_receive": "read-only access denial", "receive_only": "local conflict; no data applied"});
        Ok::<(), String>(())
    }).catch_unwind());
    let (expired, outcome) = drain_owned(exercise.as_mut(), deadline, || {
        eprintln!("draining demotion exercise")
    })
    .await;
    drop(exercise);
    let mut cleanup = Box::pin(AssertUnwindSafe(pair.cleanup()).catch_unwind());
    let (cleanup_expired, cleaned) = drain_owned(
        cleanup.as_mut(),
        Instant::now() + Duration::from_secs(60),
        || eprintln!("draining demotion cleanup"),
    )
    .await;
    drop(cleanup);
    let remaining = pair.owned_remaining();
    let endpoints_absent = !(0..2).any(|i| root.join(format!("ipc-{i}/endpoint.json")).exists());
    let pass = matches!(outcome, Ok(Ok(())))
        && matches!(cleaned, Ok(Ok(())))
        && !expired
        && !cleanup_expired
        && remaining.is_empty()
        && endpoints_absent;
    let receipt = serde_json::json!({"pass": pass, "evidence": evidence, "exercise": format!("{outcome:?}"), "cleanup": format!("{cleaned:?}"), "remaining": remaining, "endpoints_absent": endpoints_absent});
    if !matches!(cleaned, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    let path = root.join("two-provider-demotion.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&receipt).unwrap())
        .expect("save demotion result");
    assert!(pass, "{path:?}: {receipt}");
}
