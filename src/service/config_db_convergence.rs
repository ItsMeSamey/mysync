//! Explicitly scheduled real-SDK configuration convergence over owned loopback peers.
//! This does not force equal counters, simulate a partition, or measure physical LAN throughput.
use super::loopback_goodput::OwnedGoodputPair;
use centeral_sdk::Client;
use centeral_sdk::protocol::{GroupRole, ResourceKind};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

const APP: &str = "owned.configuration.convergence";
const RESOURCE: &str = "extension-settings";
const DISTINCT_LEFT: &str = "extensions/alpha/theme";
const DISTINCT_RIGHT: &str = "extensions/beta/privacy";
const SHARED: &str = "extensions/common/toolbar";
const LEFT_ONLY: &[u8] = b"dark";
const RIGHT_ONLY: &[u8] = b"strict";
const LEFT_SHARED: &[u8] = b"compact";
const RIGHT_SHARED: &[u8] = b"spacious";
const RESTORED: &[u8] = b"restored-after-observed-tombstone";

async fn bounded_stage(
    seconds: u64,
    phase: &str,
    work: impl Future<Output = Result<(), String>>,
) -> Option<String> {
    // The borrowed fixture lives outside this future, retaining startup/bind owners
    // if a timeout or poll panic interrupts setup. Cleanup is still attempted once.
    let mut timed = Box::pin(tokio::time::timeout(Duration::from_secs(seconds), work));
    let result = std::future::poll_fn(|context| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            timed.as_mut().poll(context)
        })) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(result)) => std::task::Poll::Ready(Ok(result)),
            Err(_) => std::task::Poll::Ready(Err(())),
        }
    })
    .await;
    match result {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(error))) => Some(format!("{phase}: {error}")),
        Ok(Err(_)) => Some(format!("{phase}: timeout; completion not established")),
        Err(()) => Some(format!("{phase}: panic; completion not established")),
    }
}

fn save_receipt(path: &Path, receipt: &serde_json::Value) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|error| error.to_string())?;
    file.write_all(&serde_json::to_vec_pretty(receipt).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    #[cfg(unix)]
    std::fs::File::open(path.parent().ok_or("receipt parent missing")?)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn read_values(client: &Client) -> Result<[Option<Vec<u8>>; 3], String> {
    let mut values = [None, None, None];
    for (index, key) in [DISTINCT_LEFT, DISTINCT_RIGHT, SHARED]
        .into_iter()
        .enumerate()
    {
        values[index] = client
            .kv_get(RESOURCE, key)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(values)
}

async fn wait_shared(
    left: &Client,
    right: &Client,
    expected_shared: Option<&[u8]>,
    accept_either_submitted_value: bool,
) -> Result<[Option<Vec<u8>>; 3], String> {
    let mut previous = None;
    let mut consecutive = 0;
    loop {
        let (left_values, right_values) = tokio::join!(read_values(left), read_values(right));
        // Inspect both actual outcomes; never cancel one read because its peer failed.
        let (left_values, right_values) = match (left_values, right_values) {
            (Ok(left), Ok(right)) => (left, right),
            (left, right) => {
                return Err(format!(
                    "SDK convergence reads: left={}, right={}",
                    left.err().unwrap_or_else(|| "read completed".into()),
                    right.err().unwrap_or_else(|| "read completed".into())
                ));
            }
        };
        let shared_ok = if accept_either_submitted_value {
            matches!(left_values[2].as_deref(), Some(value) if value == LEFT_SHARED || value == RIGHT_SHARED)
        } else {
            left_values[2].as_deref() == expected_shared
        };
        let matching = left_values == right_values
            && left_values[0].as_deref() == Some(LEFT_ONLY)
            && left_values[1].as_deref() == Some(RIGHT_ONLY)
            && shared_ok;
        if matching {
            if previous.as_ref() == Some(&left_values) {
                consecutive += 1;
            } else {
                consecutive = 1;
            }
            previous = Some(left_values.clone());
            // Repeated real reads expose a transient mismatch without claiming
            // that a fixed interval proves arbitrary future network quiescence.
            if consecutive == 3 {
                return Ok(left_values);
            }
        } else {
            previous = None;
            consecutive = 0;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn writes_joined(
    left: centeral_sdk::Result<()>,
    right: centeral_sdk::Result<()>,
) -> Result<(), String> {
    match (left, right) {
        (Ok(()), Ok(())) => Ok(()),
        (left, right) => Err(format!(
            "concurrent SDK writes: left={}, right={}",
            left.err()
                .map_or_else(|| "applied".into(), |error| error.to_string()),
            right
                .err()
                .map_or_else(|| "applied".into(), |error| error.to_string()),
        )),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit real-SDK configuration convergence; uses retained owned loopback fixture; root schedules"]
async fn sdk_owned_peers_configuration_converges_after_concurrent_writes_and_delete() {
    let mut fixture =
        OwnedGoodputPair::new().expect("create retained synthetic configuration fixture");
    eprintln!(
        "owned configuration convergence fixture: {}",
        fixture.root().display()
    );
    let mut observations = Vec::new();
    let mut errors = Vec::new();
    let mut cleanup_errors = Vec::new();
    let mut shared_resource = None;
    let mut shared_group = None;
    if let Some(error) = bounded_stage(90, "setup", fixture.setup()).await {
        errors.push(error);
    }
    if errors.is_empty() {
        let exercise = bounded_stage(60, "configuration_convergence", async {
            let left = fixture.client(0, APP).await?;
            let right = fixture.client(1, APP).await?;
            let right_account = fixture.side(1)?.account_id;
            for client in [&left, &right] {
                client.register_app("Owned browser extension settings regression", Vec::new())
                    .await.map_err(|error| error.to_string())?;
            }
            let resource = left.register_resource(RESOURCE, "Owned extension settings", ResourceKind::KeyValue,
                BTreeMap::from([("purpose".into(), "isolated-convergence-regression".into())]))
                .await.map_err(|error| error.to_string())?;
            shared_resource = Some(resource.clone());
            let group = left.create_group("Owned settings writers").await.map_err(|error| error.to_string())?;
            shared_group = Some(group.id.clone());
            left.add_group_member(&group.id, &right_account, GroupRole::Member)
                .await.map_err(|error| error.to_string())?;
            left.share_resource_if_current(&group.id, RESOURCE, &resource.public_key)
                .await.map_err(|error| error.to_string())?;
            loop {
                let resources = right.list_resources().await.map_err(|error| error.to_string())?;
                if resources.iter().any(|current| current == &resource) {
                    let access = right.resource_access(RESOURCE, &resource.public_key)
                        .await.map_err(|error| error.to_string())?;
                    if access.can_read && access.can_write { break; }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            observations.push(serde_json::json!({"phase":"ordinary_member_write_access_confirmed"}));
            let (left_write, right_write) = tokio::join!(
                left.kv_put(RESOURCE, DISTINCT_LEFT, LEFT_ONLY.to_vec()),
                right.kv_put(RESOURCE, DISTINCT_RIGHT, RIGHT_ONLY.to_vec()),
            );
            writes_joined(left_write, right_write)?;
            observations.push(serde_json::json!({"phase":"distinct_key_sdk_writes_both_applied"}));
            let (left_write, right_write) = tokio::join!(
                left.kv_put(RESOURCE, SHARED, LEFT_SHARED.to_vec()),
                right.kv_put(RESOURCE, SHARED, RIGHT_SHARED.to_vec()),
            );
            writes_joined(left_write, right_write)?;
            observations.push(serde_json::json!({"phase":"same_key_sdk_writes_both_applied", "equal_revision_counter_claim":false}));
            let converged = wait_shared(&left, &right, None, true).await?;
            observations.push(serde_json::json!({"phase":"both_peers_converged", "values":converged}));
            left.kv_delete(RESOURCE, SHARED).await.map_err(|error| error.to_string())?;
            let deleted = wait_shared(&left, &right, None, false).await?;
            observations.push(serde_json::json!({"phase":"tombstone_visible_on_both", "values":deleted}));
            right.kv_put(RESOURCE, SHARED, RESTORED.to_vec()).await.map_err(|error| error.to_string())?;
            let restored = wait_shared(&left, &right, Some(RESTORED), false).await?;
            observations.push(serde_json::json!({"phase":"opposite_peer_update_after_tombstone_converged", "values":restored}));
            Ok(())
        }).await;
        if let Some(error) = exercise {
            errors.push(error);
        }
    }
    // No resource/group removal: retained synthetic stores are failure evidence.
    // Drop completed exercise clients, then join the real owners through the same fixture.
    if let Some(error) = bounded_stage(45, "fixture_cleanup", fixture.cleanup()).await {
        cleanup_errors.push(error);
    }
    let remaining = fixture.owned_remaining();
    let passed = errors.is_empty() && cleanup_errors.is_empty() && remaining.is_empty();
    let receipt = serde_json::json!({
        "test":"sdk_owned_peers_configuration_converges_after_concurrent_writes_and_delete",
        "status":if !cleanup_errors.is_empty() || !remaining.is_empty() {"FAILED_UNJOINED"} else if passed {"PASSED_SCOPED_CONVERGENCE"} else {"FAILED_WITH_JOINED_FIXTURE"},
        "app_id":APP, "resource":shared_resource, "group_id":shared_group,
        "observations":observations, "errors":errors, "cleanup_errors":cleanup_errors, "owned_remaining":remaining,
        "retained_fixture_path":fixture.root(),
        "scope":"real public SDK with two synthetic accounts and the existing fixture's three owned loopback nodes (one seed node plus two peers)",
        "same_key_contract":"both peers repeatedly return the same submitted value; concurrent polling does not guarantee equal logical counters",
        "multi_key_transaction_claim":false, "partition_or_reconnect_test":false, "forced_writer_tie_test":false,
        "physical_network_or_performance_test":false,
        "source_artifact_and_outer_process_binding":"external root wrapper required",
        "failure_containment":"Any later test runtime/process teardown is separate containment, never normal owner-join evidence"
    });
    let path = fixture.root().join("configuration-convergence-result.json");
    let saved = save_receipt(&path, &receipt);
    eprintln!(
        "owned configuration convergence receipt: {}",
        path.display()
    );
    assert!(
        saved.is_ok(),
        "could not preserve configuration receipt: {saved:?}"
    );
    assert!(
        passed,
        "configuration convergence or normal cleanup incomplete; see {}",
        path.display()
    );
}

#[path = "config_db_reconnect.rs"]
mod reconnect;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit real-SDK configuration write-revocation regression; root schedules owned loopback fixture"]
async fn sdk_configuration_write_is_denied_after_member_becomes_read_only() {
    exercise_configuration_revocation(AccessCase::Downgrade).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit real-SDK total resource withdrawal on two owned Providers"]
async fn sdk_configuration_unshare_denies_fresh_read_and_write() {
    exercise_configuration_revocation(AccessCase::Withdraw).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit configuration regrant on two owned Providers"]
async fn sdk_configuration_regrant_recovers_owner_update_as_spectator() {
    exercise_configuration_revocation(AccessCase::Regrant).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccessCase {
    Downgrade,
    Withdraw,
    Regrant,
}

async fn exercise_configuration_revocation(case: AccessCase) {
    let unshare = case != AccessCase::Downgrade;
    const KEY: &str = "extensions/example/revoked-write";
    const BEFORE: &[u8] = b"accepted-member-setting";
    const DENIED: &[u8] = b"must-not-be-appended";
    let mut fixture = OwnedGoodputPair::new().expect("create owned configuration fixture");
    eprintln!(
        "owned configuration revocation fixture: {}",
        fixture.root().display()
    );
    let mut observations = Vec::new();
    let mut errors = Vec::new();
    let mut cleanup_errors = Vec::new();
    if let Some(error) = bounded_stage(90, "setup", fixture.setup()).await {
        errors.push(error);
    }
    if errors.is_empty() {
        let exercise = bounded_stage(60, "configuration_write_revocation", async {
            let owner = fixture.client(0, APP).await?;
            let member = fixture.client(1, APP).await?;
            let member_account = fixture.side(1)?.account_id;
            for client in [&owner, &member] {
                client.register_app("Owned settings revocation regression", Vec::new())
                    .await.map_err(|error| error.to_string())?;
            }
            let resource = owner.register_resource(RESOURCE, "Owned extension settings", ResourceKind::KeyValue,
                BTreeMap::from([("purpose".into(), "isolated-write-revocation-regression".into())]))
                .await.map_err(|error| error.to_string())?;
            let group = owner.create_group("Owned settings access").await.map_err(|error| error.to_string())?;
            owner.add_group_member(&group.id, &member_account, GroupRole::Member)
                .await.map_err(|error| error.to_string())?;
            owner.share_resource_if_current(&group.id, RESOURCE, &resource.public_key)
                .await.map_err(|error| error.to_string())?;
            loop {
                if member.list_resources().await.map_err(|error| error.to_string())?.contains(&resource) {
                    let access = member.resource_access(RESOURCE, &resource.public_key)
                        .await.map_err(|error| error.to_string())?;
                    if access.can_read && access.can_write { break; }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            // Positive control: this same account, client, resource and key can write.
            member.kv_put(RESOURCE, KEY, BEFORE.to_vec()).await.map_err(|error| error.to_string())?;
            let baseline_history = loop {
                let left = fixture.configuration_history(0, APP, RESOURCE).await?;
                let right = fixture.configuration_history(1, APP, RESOURCE).await?;
                if left == right && left.len() == 1
                    && owner.kv_get(RESOURCE, KEY).await.map_err(|error| error.to_string())?.as_deref() == Some(BEFORE)
                    && member.kv_get(RESOURCE, KEY).await.map_err(|error| error.to_string())?.as_deref() == Some(BEFORE)
                { break left; }
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            observations.push(serde_json::json!({"phase":"member_write_accepted_and_replicated", "history":baseline_history}));
            if unshare {
                owner.unshare_resource_if_current(&group.id, RESOURCE, &resource.public_key)
                    .await.map_err(|error| error.to_string())?;
                // Wait for the new group state on the member, independently of the data requests.
                loop {
                    let groups = member.groups().await.map_err(|error| error.to_string())?;
                    if groups.iter().any(|current| current.id == group.id
                        && current.members.iter().any(|entry| entry.public_key == member_account)
                        && !current.resources.contains(&resource.key)) { break; }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                let fresh = fixture.client(1, APP).await?;
                let expected_code = match fresh.resource_access(RESOURCE, &resource.public_key).await {
                    Ok(access) if !access.can_read && !access.can_write && access.grants.is_empty() => "permission_denied",
                    Err(centeral_sdk::Error::Rejected { code, .. }) if code == "not_found" => "not_found",
                    other => return Err(format!("unexpected capability for withdrawn resource: {other:?}")),
                };
                // Both calls cross ordinary SDK IPC, including when the member has a previously read copy.
                let read = fresh.kv_get(RESOURCE, KEY).await;
                let write = fresh.kv_put(RESOURCE, KEY, DENIED.to_vec()).await;
                let owner_value = owner.kv_get(RESOURCE, KEY).await.map_err(|error| error.to_string())?;
                let owner_history = fixture.configuration_history(0, APP, RESOURCE).await?;
                let read_code = match &read { Err(centeral_sdk::Error::Rejected { code, .. }) => Some(code.as_str()), _ => None };
                let write_code = match &write { Err(centeral_sdk::Error::Rejected { code, .. }) => Some(code.as_str()), _ => None };
                observations.push(serde_json::json!({"phase":"fresh_sdk_requests_after_unshare", "expected_code":expected_code,
                    "read_code":read_code, "write_code":write_code, "owner_value_preserved":owner_value.as_deref()==Some(BEFORE),
                    "owner_history_preserved":owner_history==baseline_history}));
                if read_code != Some(expected_code) || write_code != Some(expected_code) {
                    return Err(format!("withdrawal expected {expected_code} from both operations; read={read:?}, write={write:?}"));
                }
                if owner_value.as_deref() != Some(BEFORE) || owner_history != baseline_history {
                    return Err("owner configuration changed after withdrawal".into());
                }
                if case == AccessCase::Regrant {
                    const MARKER: &[u8] = b"owner-update-while-resource-withdrawn";
                    owner.kv_put(RESOURCE, KEY, MARKER.to_vec()).await.map_err(|e| e.to_string())?;
                    let updated = fixture.configuration_history(0, APP, RESOURCE).await?;
                    let [first, second] = updated.as_slice() else { return Err("unexpected owner history length".into()) };
                    if first != &baseline_history[0] || second.key != KEY || second.value.as_deref() != Some(MARKER)
                        || hex::encode(second.revision.writer) != fixture.side(0)?.device_id {
                        return Err("owner update was not the sole new operation".into());
                    }
                    observations.push(serde_json::json!({"phase":"owner_appended_marker_while_withdrawn", "operation":second}));
                    owner.set_group_role(&group.id, &member_account, GroupRole::Spectator)
                        .await.map_err(|e| e.to_string())?;
                    owner.share_resource_if_current(&group.id, RESOURCE, &resource.public_key)
                        .await.map_err(|e| e.to_string())?;
                    let reader = fixture.client(1, APP).await?;
                    loop {
                        let groups = reader.groups().await.map_err(|e| e.to_string())?;
                        if groups.iter().any(|g| g.id == group.id && g.resources.contains(&resource.key)
                            && g.members.iter().any(|m| m.public_key == member_account && m.role == GroupRole::Spectator))
                            && reader.list_resources().await.map_err(|e| e.to_string())?.contains(&resource)
                        {
                            let access = reader.resource_access(RESOURCE, &resource.public_key).await.map_err(|e| e.to_string())?;
                            if access.key == resource.key && access.public_key == resource.public_key
                                && access.can_read && !access.can_write
                                && matches!(access.grants.as_slice(), [centeral_sdk::protocol::ResourceAccessGrant::Group { group_id, role: GroupRole::Spectator }] if group_id == &group.id)
                                && reader.kv_get(RESOURCE, KEY).await.map_err(|e| e.to_string())?.as_deref() == Some(MARKER)
                                && fixture.configuration_history(1, APP, RESOURCE).await? == updated { break; }
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    match reader.kv_put(RESOURCE, KEY, DENIED.to_vec()).await {
                        Err(centeral_sdk::Error::Rejected { code, .. }) if code == "permission_denied" => {}
                        response => return Err(format!("expected read-only Provider denial: {response:?}")),
                    }
                    if fixture.configuration_history(0, APP, RESOURCE).await? != updated
                        || fixture.configuration_history(1, APP, RESOURCE).await? != updated
                        || owner.kv_get(RESOURCE, KEY).await.map_err(|e| e.to_string())?.as_deref() != Some(MARKER) {
                        return Err("configuration changed after spectator write denial".into());
                    }
                    observations.push(serde_json::json!({"phase":"same_group_resource_restored_read_only", "group":group.id,
                        "resource_public_key":resource.public_key,"fresh_read_marker":true,"write_code":"permission_denied", "history":updated}));
                }
                return Ok(());
            }
            owner.set_group_role(&group.id, &member_account, GroupRole::Spectator)
                .await.map_err(|error| error.to_string())?;
            loop {
                let groups = member.groups().await.map_err(|error| error.to_string())?;
                let role_received = groups.iter().any(|current| current.id == group.id
                    && current.members.iter().any(|entry| entry.public_key == member_account
                        && entry.role == GroupRole::Spectator));
                let access = member.resource_access(RESOURCE, &resource.public_key)
                    .await.map_err(|error| error.to_string())?;
                if role_received && access.can_read && !access.can_write { break; }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            observations.push(serde_json::json!({"phase":"spectator_revision_received_read_allowed_write_revoked", "group_id":group.id}));
            // Deliberately send the ordinary SDK request after revocation. The SDK
            // does not preflight kv_put: only an explicit Provider rejection passes.
            match member.kv_put(RESOURCE, KEY, DENIED.to_vec()).await {
                Err(centeral_sdk::Error::Rejected { code, .. }) if code == "permission_denied" => {
                    observations.push(serde_json::json!({"phase":"post_revocation_sdk_write_rejected", "code":code}));
                }
                Ok(()) => return Err("post-revocation write was accepted".into()),
                Err(error) => return Err(format!("expected Provider permission_denied, received {error}")),
            }
            // Both real stores must remain at the accepted mutation. Read-only
            // fixture history inspection detects an append even if values agree.
            for index in 0..2 {
                let client = if index == 0 { &owner } else { &member };
                if client.kv_get(RESOURCE, KEY).await.map_err(|error| error.to_string())?.as_deref() != Some(BEFORE)
                    || fixture.configuration_history(index, APP, RESOURCE).await? != baseline_history
                { return Err(format!("peer {index} changed after the denied write")); }
            }
            let access = member.resource_access(RESOURCE, &resource.public_key)
                .await.map_err(|error| error.to_string())?;
            if !access.can_read || access.can_write {
                return Err("read-only access changed during denial verification".into());
            }
            observations.push(serde_json::json!({"phase":"both_values_and_histories_unchanged_read_only_access_preserved"}));
            Ok(())
        }).await;
        if let Some(error) = exercise {
            errors.push(error);
        }
    }
    // Retain synthetic stores as evidence; always attempt ordinary owner joins.
    if let Some(error) = bounded_stage(45, "fixture_cleanup", fixture.cleanup()).await {
        cleanup_errors.push(error);
    }
    let remaining = fixture.owned_remaining();
    let passed = errors.is_empty() && cleanup_errors.is_empty() && remaining.is_empty();
    let path = fixture.root().join(if case == AccessCase::Regrant {
        "configuration-regrant-result.json"
    } else if unshare {
        "configuration-total-access-removal-result.json"
    } else {
        "configuration-write-revocation-result.json"
    });
    let saved = save_receipt(
        &path,
        &serde_json::json!({
            "test":if case == AccessCase::Regrant { "sdk_configuration_regrant_recovers_owner_update_as_spectator" } else if unshare { "sdk_configuration_unshare_denies_fresh_read_and_write" } else { "sdk_configuration_write_is_denied_after_member_becomes_read_only" },
            "passed":passed, "observations":observations, "errors":errors,
            "cleanup_errors":cleanup_errors, "owned_remaining":remaining,
            "retained_fixture_path":fixture.root(),
            "scope":"real public SDK and production account/resource ACLs on two owned synthetic loopback peers",
            "android_binder_uid_or_hostile_same_user_app_isolation_qualified":false,
            "physical_network_or_performance_test":false,
            "source_artifact_and_outer_process_binding":"external root wrapper required",
            "failure_containment":"later runtime teardown is not normal owner-join evidence"
        }),
    );
    eprintln!("owned configuration revocation receipt: {}", path.display());
    assert!(
        saved.is_ok(),
        "could not preserve revocation receipt: {saved:?}"
    );
    assert!(
        passed,
        "configuration revocation or cleanup incomplete; see {}",
        path.display()
    );
}
