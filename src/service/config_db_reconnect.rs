//! A real offline interval plus deterministic equal-counter replay, using only
//! public SDK mutations. History/clock inspection is read-only test evidence.
use super::*;
use centeral_core::kv::KvOp;

const PUT_WINS: &str = "extensions/example/put-wins";
const DELETE_WINS: &str = "extensions/example/delete-wins";
const BASELINE: &[u8] = b"baseline";
const WINNING_PUT: &[u8] = b"higher-writer-put";
const LOSING_PUT: &[u8] = b"lower-writer-put";

async fn two_values(client: &Client) -> Result<[Option<Vec<u8>>; 2], String> {
    Ok([
        client
            .kv_get(RESOURCE, PUT_WINS)
            .await
            .map_err(|e| e.to_string())?,
        client
            .kv_get(RESOURCE, DELETE_WINS)
            .await
            .map_err(|e| e.to_string())?,
    ])
}

fn last_key(history: &[KvOp], key: &str) -> Result<KvOp, String> {
    history
        .iter()
        .rev()
        .find(|operation| operation.key == key)
        .cloned()
        .ok_or_else(|| format!("missing actual SDK operation for {key}"))
}

async fn close_epoch(
    fixture: &mut OwnedGoodputPair,
    name: &str,
    observations: &mut Vec<serde_json::Value>,
    cleanup_incomplete: &mut bool,
) -> Result<(), String> {
    *cleanup_incomplete = true;
    let error = bounded_stage(45, name, fixture.cleanup()).await;
    let remaining = fixture.owned_remaining();
    observations.push(serde_json::json!({
        "phase":name,"cleanup_error":error,"owned_remaining":remaining
    }));
    if error.is_some() || !remaining.is_empty() {
        return Err(format!("{name}: normal owned cleanup incomplete"));
    }
    *cleanup_incomplete = false;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit real-SDK offline/reconnect equal-counter regression; root schedules owned loopback fixture"]
async fn sdk_configuration_offline_equal_counters_converge_after_reopen() {
    let mut fixture = OwnedGoodputPair::new().expect("create retained owned configuration fixture");
    eprintln!(
        "owned offline configuration fixture: {}",
        fixture.root().display()
    );
    let mut observations = Vec::new();
    let mut errors = Vec::new();
    let mut cleanup_errors = Vec::new();
    let mut cleanup_incomplete = false;
    // No client/endpoint survives an epoch. Every failed epoch stops the flow;
    // the final cleanup retains the existing failure/debt evidence.
    let exercise = bounded_stage(240, "offline_configuration", async {
        if let Some(error) = bounded_stage(90, "initial_setup", fixture.setup()).await {
            return Err(error);
        }
        let original = [fixture.side(0)?, fixture.side(1)?];
        let writers: [[u8; 32]; 2] = [
            hex::decode(&original[0].device_id).map_err(|e| e.to_string())?
                .try_into().map_err(|_| "invalid first writer")?,
            hex::decode(&original[1].device_id).map_err(|e| e.to_string())?
                .try_into().map_err(|_| "invalid second writer")?,
        ];
        if writers[0] == writers[1] { return Err("fixture writers must differ".into()); }
        let higher = usize::from(writers[1] > writers[0]);
        let (resource, grants, baseline_clock) = {
            let left = fixture.client(0, APP).await?;
            let right = fixture.client(1, APP).await?;
            for client in [&left, &right] {
                client.register_app("Owned offline settings regression", Vec::new()).await
                    .map_err(|e| e.to_string())?;
            }
            let resource = left.register_resource(RESOURCE, "Owned offline settings", ResourceKind::KeyValue,
                BTreeMap::from([("purpose".into(), "isolated-offline-tie-regression".into())]))
                .await.map_err(|e| e.to_string())?;
            let group = left.create_group("Owned offline writers").await.map_err(|e| e.to_string())?;
            left.add_group_member(&group.id, &original[1].account_id, GroupRole::Member).await
                .map_err(|e| e.to_string())?;
            left.share_resource_if_current(&group.id, RESOURCE, &resource.public_key).await
                .map_err(|e| e.to_string())?;
            loop {
                if right.list_resources().await.map_err(|e| e.to_string())?.contains(&resource) {
                    let access = right.resource_access(RESOURCE, &resource.public_key).await.map_err(|e| e.to_string())?;
                    if access.can_read && access.can_write { break; }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            for key in [PUT_WINS, DELETE_WINS] {
                left.kv_put(RESOURCE, key, BASELINE.to_vec()).await.map_err(|e| e.to_string())?;
            }
            let clock = loop {
                let left_clock = fixture.configuration_clock(0, APP, RESOURCE).await?;
                let right_clock = fixture.configuration_clock(1, APP, RESOURCE).await;
                if right_clock.as_ref().ok() == Some(&left_clock)
                    && two_values(&left).await? == [Some(BASELINE.to_vec()), Some(BASELINE.to_vec())]
                    && two_values(&right).await? == [Some(BASELINE.to_vec()), Some(BASELINE.to_vec())]
                { break left_clock; }
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            let grants = [left.groups().await.map_err(|e| e.to_string())?, right.groups().await.map_err(|e| e.to_string())?];
            (resource, grants, clock)
        };
        close_epoch(&mut fixture, "online_baseline_joined", &mut observations, &mut cleanup_incomplete).await?;
        fixture.reopen_configuration(false).await?;
        if !fixture.configuration_is_offline() { return Err("offline phase has transport".into()); }
        let histories = {
            let clients = [fixture.client(0, APP).await?, fixture.client(1, APP).await?];
            for (index, client) in clients.iter().enumerate() {
                if fixture.configuration_clock(index, APP, RESOURCE).await? != baseline_clock
                    || two_values(client).await? != [Some(BASELINE.to_vec()), Some(BASELINE.to_vec())]
                { return Err("offline reopen changed baseline or clock".into()); }
                let is_higher = index == higher;
                client.kv_put(RESOURCE, PUT_WINS,
                    if is_higher { WINNING_PUT } else { LOSING_PUT }.to_vec()).await.map_err(|e| e.to_string())?;
                if is_higher {
                    client.kv_delete(RESOURCE, DELETE_WINS).await.map_err(|e| e.to_string())?;
                } else {
                    client.kv_put(RESOURCE, DELETE_WINS, LOSING_PUT.to_vec()).await.map_err(|e| e.to_string())?;
                }
                let expected = if is_higher {
                    [Some(WINNING_PUT.to_vec()), None]
                } else { [Some(LOSING_PUT.to_vec()), Some(LOSING_PUT.to_vec())] };
                if two_values(client).await? != expected {
                    return Err("own offline SDK operations were not locally visible".into());
                }
            }
            [fixture.configuration_history(0, APP, RESOURCE).await?,
                fixture.configuration_history(1, APP, RESOURCE).await?]
        };
        let mut operations = Vec::new();
        for (round, key) in [PUT_WINS, DELETE_WINS].into_iter().enumerate() {
            let pair = [last_key(&histories[0], key)?, last_key(&histories[1], key)?];
            let expected_counter = baseline_clock.checked_add(round as u64 + 1).ok_or("counter overflow")?;
            for index in 0..2 {
                if pair[index].revision.counter != expected_counter || pair[index].revision.writer != writers[index] {
                    return Err("actual SDK history did not produce the expected equal counter/device writer".into());
                }
            }
            observations.push(serde_json::json!({"phase":"offline_equal_counter_operations", "operations":pair}));
            operations.push(pair);
        }
        close_epoch(&mut fixture, "offline_writes_joined", &mut observations, &mut cleanup_incomplete).await?;
        fixture.reopen_configuration(true).await?;
        let clients = [fixture.client(0, APP).await?, fixture.client(1, APP).await?];
        loop {
            let mut ready = true;
            for index in 0..2 {
                let side = fixture.side(index)?;
                if side.account_id != original[index].account_id || side.device_id != original[index].device_id {
                    return Err("reconnect changed original identity".into());
                }
                if clients[index].groups().await.map_err(|e| e.to_string())? != grants[index]
                    || !clients[index].list_resources().await.map_err(|e| e.to_string())?.contains(&resource)
                { return Err("reconnect changed grants or resource identity".into()); }
                let history = fixture.configuration_history(index, APP, RESOURCE).await?;
                for pair in &operations {
                    let own = history.iter().position(|op| op == &pair[index]);
                    let remote = history.iter().position(|op| op == &pair[1 - index]);
                    match (own, remote) {
                        (Some(own), Some(remote)) if own < remote => {}
                        (Some(_), None) => ready = false,
                        _ => return Err("persisted local-before-remote arrival order not preserved".into()),
                    }
                }
                ready &= two_values(&clients[index]).await? == [Some(WINNING_PUT.to_vec()), None];
            }
            if ready { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        observations.push(serde_json::json!({"phase":"both_actual_arrival_orders_converged", "winning_writer":hex::encode(writers[higher])}));
        Ok(())
    }).await;
    if let Some(error) = exercise {
        errors.push(error);
    }
    if cleanup_incomplete {
        cleanup_errors.push("an earlier cleanup did not return success; no replay of its uncertain/failing shutdown".into());
    } else if let Some(error) = bounded_stage(45, "final_cleanup", fixture.cleanup()).await {
        cleanup_errors.push(error);
    }
    let remaining = fixture.owned_remaining();
    let passed = errors.is_empty() && cleanup_errors.is_empty() && remaining.is_empty();
    let receipt = serde_json::json!({
        "test":"sdk_configuration_offline_equal_counters_converge_after_reopen",
        "passed":passed,"observations":observations,"errors":errors,"cleanup_errors":cleanup_errors,"owned_remaining":remaining,
        "scope":"two owned synthetic account/device profiles; normal shutdown, offline public SDK writes, ordinary authenticated loopback reconnect/replay",
        "same_key_semantics":"lexicographic (counter, device-writer) winner; deterministic but lossy, not application-semantic conflict freedom",
        "multi_key_transaction_claim":false,"abrupt_network_partition_claim":false,
        "cross_device_or_performance_claim":false,"retained_fixture_path":fixture.root(),
        "source_artifact_and_outer_process_binding":"external root wrapper required"
    });
    let path = fixture.root().join("configuration-offline-tie-result.json");
    let saved = save_receipt(&path, &receipt);
    eprintln!("owned offline configuration receipt: {}", path.display());
    assert!(saved.is_ok(), "receipt not saved: {saved:?}");
    assert!(
        passed,
        "offline configuration or cleanup failed; see {}",
        path.display()
    );
}
