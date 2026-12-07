// Test body for an approved, already relayed OwnedGoodputPair. The relay fixture
// owns the candidate gate, both provider lifetimes and orderly cleanup.
use crate::net::NetworkRoute;
use crate::service::loopback_goodput::OwnedGoodputPair;
use centeral_sdk::protocol::{Event, Target};
use std::time::Duration;

async fn exercise(fixture: &mut OwnedGoodputPair) -> Result<(), String> {
    fixture.setup_relay().await?;
    let gate = fixture.proof_gate()?;
    let services = [fixture.service(0)?, fixture.service(1)?];
    let nets = [
        services[0].network.as_ref().ok_or("missing first swarm")?,
        services[1].network.as_ref().ok_or("missing second swarm")?,
    ];
    let sample = |side: usize| {
        nets[side]
            .connection_observations()
            .into_iter()
            .find(|row| row.peer == nets[1 - side].local_public_key())
            .ok_or("missing connected observation")
    };
    let old = [sample(0)?, sample(1)?];
    for (side, row) in old.iter().enumerate() {
        if row.route != NetworkRoute::Relayed
            || row.route_revision.is_none()
            || row.selected_local_candidate.is_some()
            || !services[side].peer_is_trusted(row.peer).await
            || !nets[side]
                .late_lan_session(&row.peer, row.generation)
                .is_some_and(|lane| lane.activates())
        {
            return Err("fixture needs two authorized, activation-capable active relays".into());
        }
    }
    let sender = fixture.client(0, "owned.goodput.control").await?;
    let receiver = fixture.client(1, "owned.goodput.control").await?;
    let target = fixture.side(1)?.account_id;
    let send = async |seq: u8| {
        let mut payload = b"owned-route-order/".to_vec();
        payload.push(seq);
        sender
            .send_message(
                Target::Account {
                    public_key: target.clone(),
                },
                "owned.goodput.v1",
                payload,
            )
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    };
    let mut cursor = 0;
    let mut next = 0u8;
    let mut receive_through = async |last: u8| -> Result<(), String> {
        while next <= last {
            let events = receiver
                .wait_events(cursor, 32, Duration::from_millis(100))
                .await
                .map_err(|e| e.to_string())?;
            for row in events {
                cursor = row.sequence;
                if let Event::Message { payload, .. } = row.event
                    && let Some(sequence) = payload.strip_prefix(b"owned-route-order/")
                {
                    if sequence != [next] {
                        return Err("missing, duplicate or reordered application bytes".into());
                    }
                    next += 1;
                }
            }
        }
        Ok(())
    };
    send(0).await?;
    receive_through(0).await?;
    let mut refresh = nets[0].network_changes();
    nets[0].change_network_for_test().await?;
    refresh.recv().await.map_err(|err| err.to_string())?;
    gate.wait_at_proof().await;
    send(1).await?;
    receive_through(1).await?;
    for (side, before) in old.iter().enumerate() {
        let current = sample(side)?;
        if current.route != NetworkRoute::Relayed
            || current.selected_local_candidate.is_some()
            || current.generation != before.generation
            || current.route_revision != before.route_revision
        {
            return Err("route moved before candidate proof".into());
        }
    }
    gate.release();
    loop {
        let rows = [sample(0)?, sample(1)?];
        if rows
            .iter()
            .zip(old.iter())
            .any(|(a, b)| a.generation != b.generation)
        {
            return Err("encrypted generation replaced".into());
        }
        if rows.iter().zip(old.iter()).all(|(a, b)| {
            a.route == NetworkRoute::Direct
                && a.selected_local_candidate.is_some_and(|e| {
                    a.remote_addr == Some(e.endpoint)
                        && a.route_revision == Some(e.revision)
                        && Some(e.revision) == b.route_revision.and_then(|r| r.checked_add(1))
                })
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    send(2).await?;
    receive_through(2).await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum FreshCase {
    FirstAdvertisement,
    StaleOriginal,
    SharingDenied,
    ProofTimeout,
    StaggeredEpochs,
}

async fn exercise_fresh(fixture: &mut OwnedGoodputPair, case: FreshCase) -> Result<(), String> {
    let shares = !matches!(case, FreshCase::SharingDenied);
    let stale_rankable = matches!(case, FreshCase::StaleOriginal);
    let timeout = matches!(case, FreshCase::ProofTimeout);
    fixture.setup_fresh_relay(shares, stale_rankable).await?;
    let gate = fixture.proof_gate()?;
    let services = [fixture.service(0)?, fixture.service(1)?];
    let nets = [
        services[0].network.as_ref().ok_or("missing first swarm")?,
        services[1].network.as_ref().ok_or("missing second swarm")?,
    ];
    let sample = |side: usize| {
        nets[side]
            .connection_observations()
            .into_iter()
            .find(|row| row.peer == nets[1 - side].local_public_key())
            .ok_or("missing connected observation")
    };
    let original = [sample(0)?, sample(1)?];
    let left_lane = nets[0]
        .late_lan_session(&original[0].peer, original[0].generation)
        .ok_or("missing refresh-only lane")?;
    for (side, row) in original.iter().enumerate() {
        if row.route != NetworkRoute::Relayed
            || row.selected_local_candidate.is_some()
            || !services[side].peer_is_trusted(row.peer).await
        {
            return Err("original trusted path was not relayed".into());
        }
    }
    if left_lane.negotiated(false) != stale_rankable || left_lane.negotiated(true) != shares {
        return Err("wrong initial bilateral refresh capability".into());
    }
    let old_pair = left_lane.transport.select().await;
    if old_pair.is_some() != stale_rankable {
        return Err("wrong original candidate availability".into());
    }
    let clients = [
        fixture.client(0, "owned.goodput.control").await?,
        fixture.client(1, "owned.goodput.control").await?,
    ];
    let accounts = [fixture.side(0)?.account_id, fixture.side(1)?.account_id];
    let mut cursors = [0; 2];
    let mut exchange = async |phase: u8| -> Result<(), String> {
        for side in 0..2 {
            let destination = 1 - side;
            let mut bytes = b"fresh-lan-order/".to_vec();
            bytes.extend([side as u8, phase]);
            clients[side]
                .send_message(
                    Target::Account {
                        public_key: accounts[destination].clone(),
                    },
                    "owned.goodput.v1",
                    bytes.clone(),
                )
                .await
                .map_err(|e| e.to_string())?;
            'receive: loop {
                for record in clients[destination]
                    .wait_events(cursors[destination], 32, Duration::from_millis(100))
                    .await
                    .map_err(|e| e.to_string())?
                {
                    cursors[destination] = record.sequence;
                    if let Event::Message { payload, .. } = record.event
                        && payload.starts_with(b"fresh-lan-order/")
                    {
                        if payload != bytes {
                            return Err("fresh LAN message reordered or duplicated".into());
                        }
                        break 'receive;
                    }
                }
            }
        }
        Ok(())
    };
    let check_relay = || -> Result<(), String> {
        for (side, before) in original.iter().enumerate() {
            let row = sample(side)?;
            if row.route != NetworkRoute::Relayed
                || row.generation != before.generation
                || row.route_revision != before.route_revision
                || row.selected_local_candidate.is_some()
            {
                return Err("relay replaced before authenticated fresh proof".into());
            }
        }
        Ok(())
    };
    exchange(0).await?;
    let epoch;
    if matches!(case, FreshCase::StaggeredEpochs) {
        // Choose A as the lower transport key. Its still-pending outbound request
        // wins ordinary crossed arbitration until B withdraws the invalidated inbound.
        let first = if nets[1].local_public_key() < nets[0].local_public_key() {
            1
        } else {
            0
        };
        let second = 1 - first;
        let first_lane = nets[first]
            .late_lan_session(&original[first].peer, original[first].generation)
            .ok_or("missing initial refresh lane")?;
        let second_lane = nets[second]
            .late_lan_session(&original[second].peer, original[second].generation)
            .ok_or("missing responding refresh lane")?;
        let (accepted, release_reply) = second_lane.arm_refresh_reply_pause();
        nets[first].change_network_for_test().await?;
        let (id, _) = accepted
            .await
            .map_err(|e| format!("reply pause was not reached: {e}"))?;
        let deadline = first_lane
            .refresh_attempt_deadline(id, true)
            .ok_or("the original outbound attempt was not live")?;
        if second_lane.refresh_attempt_deadline(id, false).is_none() {
            return Err("the original inbound attempt was not live".into());
        }
        let (accepted_later, release_later) = first_lane.arm_refresh_reply_pause();
        check_relay()?;
        let mut notification = nets[second].network_changes();
        nets[second].change_network_for_test().await?;
        epoch = notification.recv().await.map_err(|e| e.to_string())?;
        while second_lane.observed_network_epoch() < epoch {
            tokio::task::yield_now().await;
        }
        if second_lane.refresh_attempt_deadline(id, false).is_some() {
            return Err("responder epoch did not invalidate its accepted inbound refresh".into());
        }
        // The old worker's reserved Reply now fails validation. B's new request
        // must be ordered after the authenticated withdrawal instead.
        let _ = release_reply.send(());
        let (later, later_admitted_at) = tokio::time::timeout_at(deadline, accepted_later)
            .await
            .map_err(|_| {
                "stale crossed Request was not replaced while it was still live".to_owned()
            })?
            .map_err(|e| e.to_string())?;
        if later_admitted_at >= deadline
            || later == id
            || first_lane.refresh_attempt_deadline(later, false).is_none()
            || second_lane.refresh_attempt_deadline(later, true).is_none()
        {
            return Err("the later epoch did not own a distinct, shared live attempt".into());
        }
        let _ = release_later.send(());
        tokio::time::timeout(
            crate::net::late_lan::WINDOW + Duration::from_secs(2),
            gate.wait_at_proof(),
        )
        .await
        .map_err(|_| "stale crossed Request blocked the later network epoch".to_owned())?;
    } else {
        let mut notification = nets[0].network_changes();
        nets[0].change_network_for_test().await?;
        epoch = notification.recv().await.map_err(|e| e.to_string())?;
    }
    if shares {
        gate.wait_at_proof().await;
    } else {
        while left_lane.observed_network_epoch() < epoch {
            tokio::task::yield_now().await;
        }
    }
    exchange(1).await?;
    check_relay()?;
    if timeout {
        let right_lane = nets[1]
            .late_lan_session(&original[1].peer, original[1].generation)
            .ok_or("missing responder refresh lane")?;
        while left_lane.refresh_in_progress() || right_lane.refresh_in_progress() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        gate.release();
    } else if shares {
        gate.release();
        loop {
            let rows = [sample(0)?, sample(1)?];
            if rows
                .iter()
                .zip(&original)
                .any(|(row, before)| row.generation != before.generation)
            {
                return Err("candidate changed the original generation".into());
            }
            if rows.iter().zip(&original).all(|(row, before)| {
                row.route == NetworkRoute::Direct
                    && row.selected_local_candidate.is_some_and(|candidate| {
                        row.remote_addr == Some(candidate.endpoint)
                            && row.route_revision == Some(candidate.revision)
                            && Some(candidate.revision)
                                == before
                                    .route_revision
                                    .and_then(|revision| revision.checked_add(1))
                    })
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    exchange(2).await?;
    if !shares || timeout {
        check_relay()?;
    }
    if let Some((_, obsolete_remote)) = old_pair
        && sample(0)?.remote_addr == Some(obsolete_remote)
    {
        return Err("fresh promotion reused the obsolete original address".into());
    }
    Ok(())
}

async fn finish_fresh_fixture(case: FreshCase) {
    let mut pair = OwnedGoodputPair::new().unwrap();
    let result =
        tokio::time::timeout(Duration::from_secs(120), exercise_fresh(&mut pair, case)).await;
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    let remaining = pair.owned_remaining();
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        matches!(cleanup, Ok(Ok(()))) && remaining.is_empty(),
        "{cleanup:?}, {remaining:?}"
    );
    assert!(matches!(result, Ok(Ok(()))), "{result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted two-service relay, selected serially"]
async fn refresh_advertises_addresses_absent_from_noise_on_the_same_generation() {
    finish_fresh_fixture(FreshCase::FirstAdvertisement).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted two-service relay, selected serially"]
async fn rankable_stale_noise_candidate_does_not_preempt_fresh_promotion() {
    finish_fresh_fixture(FreshCase::StaleOriginal).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted two-service relay, selected serially"]
async fn refresh_disabled_by_responder_preserves_the_original_relay() {
    finish_fresh_fixture(FreshCase::SharingDenied).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted two-service relay, selected serially"]
async fn timed_out_fresh_path_keeps_the_original_authenticated_relay() {
    finish_fresh_fixture(FreshCase::ProofTimeout).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted two-service relay, selected serially"]
async fn staggered_network_epochs_replace_an_invalidated_inbound_attempt() {
    finish_fresh_fixture(FreshCase::StaggeredEpochs).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "owned encrypted two-service relay, selected serially"]
async fn network_refresh_promotes_authenticated_relay_without_reordering_messages() {
    let mut pair = OwnedGoodputPair::new().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(120), exercise(&mut pair)).await;
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    let remaining = pair.owned_remaining();
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        matches!(cleanup, Ok(Ok(()))) && remaining.is_empty(),
        "{cleanup:?}, {remaining:?}"
    );
    assert!(matches!(result, Ok(Ok(()))), "{result:?}");
}
