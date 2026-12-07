//! Prepare and release a candidate on the existing authenticated generation.
use super::{CenteralService, PeerFrame};
use crate::net::late_lan::{Attempt, OutboundRoute, RefreshPath, RefreshWire, Session, WINDOW};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, sync::Arc};

#[derive(Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub(super) enum Control {
    Prepare {
        id: Attempt,
        source: SocketAddr,
        destination: SocketAddr,
    },
    Ready {
        id: Attempt,
    },
    ProposePath {
        id: Attempt,
        source: SocketAddr,
        destination: SocketAddr,
        cookie: [u8; 16],
    },
    PathArmed {
        id: Attempt,
        cookie: [u8; 16],
    },
    PathReceipt {
        id: Attempt,
        from_initiator: bool,
        secret: [u8; 32],
    },
    Cancel {
        id: Attempt,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub(super) enum RefreshControl {
    Request {
        id: Attempt,
        candidates: RefreshWire,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supersedes: Option<Attempt>,
    },
    Reply {
        id: Attempt,
        candidates: RefreshWire,
    },
    Proof {
        control: Control,
    },
}

struct ProofPath<'a> {
    peer: [u8; 32],
    generation: u64,
    lane: &'a Session,
    id: Attempt,
    deadline: tokio::time::Instant,
    local: SocketAddr,
    remote: SocketAddr,
    offered_cookie: Option<[u8; 16]>,
    refresh: Option<&'a RefreshPath>,
}

async fn next_offer<T>(
    queue: &mut std::collections::VecDeque<T>,
    slots: Arc<tokio::sync::Semaphore>,
) -> Option<(T, tokio::sync::OwnedSemaphorePermit)> {
    let slot = slots.acquire_owned().await.ok()?;
    Some((queue.pop_front()?, slot))
}

impl CenteralService {
    async fn send_lan_control(
        &self,
        peer: [u8; 32],
        generation: u64,
        lane: &Session,
        control: Control,
    ) -> bool {
        let Some(network) = &self.network else {
            return false;
        };
        let binding = match control {
            Control::Prepare { id, .. } => Some((id, true)),
            Control::Ready { id } => Some((id, false)),
            Control::Cancel { .. } => None,
            _ => return false,
        };
        let Ok(bytes) = serde_json::to_vec(&PeerFrame::LateLanPrepareV1 { control }) else {
            return false;
        };
        let Ok(reserved) = network
            .reserve_shared(peer, Some(generation), bytes.into())
            .await
        else {
            return false;
        };
        let receipt = {
            let state = self.state.lock().await;
            if !self.lan_peer_authorized(peer, &state) {
                return false;
            }
            match binding {
                Some((id, outbound)) => lane.publish(id, outbound, reserved),
                None => reserved.commit().ok(),
            }
        };
        match receipt {
            Some(receipt) => receipt.wait().await.is_ok(),
            None => false,
        }
    }

    async fn send_proof_frame(
        &self,
        path: &ProofPath<'_>,
        outbound: bool,
        frame: Control,
        is_current: impl Fn() -> bool + Send + Sync,
    ) -> bool {
        let ProofPath {
            peer,
            generation,
            lane,
            id,
            ..
        } = *path;
        let Some(network) = &self.network else {
            return false;
        };
        let refreshed = path.refresh.is_some();
        let frame = if refreshed {
            PeerFrame::LateLanRefreshV1 {
                control: RefreshControl::Proof { control: frame },
            }
        } else {
            PeerFrame::LateLanPrepareV1 { control: frame }
        };
        let Ok(bytes) = serde_json::to_vec(&frame) else {
            return false;
        };
        let Ok(reserved) = network
            .reserve_shared(peer, Some(generation), bytes.into())
            .await
        else {
            return false;
        };
        let queued = {
            let state = self.state.lock().await;
            if !self.lan_peer_authorized(peer, &state) {
                return false;
            }
            lane.with_proof(id, outbound, refreshed, || {
                if !is_current() {
                    return None;
                }
                match path.refresh {
                    Some(refresh) => reserved.commit_lan_refresh(&refresh.local).ok(),
                    None => reserved.commit().ok(),
                }
            })
        };
        match queued {
            Some(ticket) => ticket.wait().await.is_ok(),
            None => false,
        }
    }

    async fn prove_lan_path(&self, path: ProofPath<'_>) {
        let ProofPath {
            peer,
            generation,
            lane,
            id,
            deadline,
            local,
            remote,
            offered_cookie,
            refresh,
        } = path;
        let outbound = offered_cookie.is_none();
        let refreshed = refresh.is_some();
        let Some(inputs) = lane.proof_inputs(id, outbound, refreshed) else {
            return;
        };
        let work = async {
            // An older canceled worker must drop its guard before this stage can register.
            let _serial = lane.staging.acquire().await.ok()?;
            let cookie = rand::random();
            let stage = match refresh {
                Some(path) => {
                    lane.transport
                        .stage_refreshed_with_cookie(
                            &path.local,
                            &path.remote,
                            local,
                            remote,
                            cookie,
                        )
                        .await?
                }
                None => {
                    lane.transport
                        .stage_with_cookie(local, remote, cookie)
                        .await?
                }
            };
            let frame = match offered_cookie {
                None => Control::ProposePath {
                    id,
                    source: local,
                    destination: remote,
                    cookie,
                },
                Some(_) => Control::PathArmed { id, cookie },
            };
            if !self
                .send_proof_frame(&path, outbound, frame, || stage.is_current())
                .await
            {
                return None;
            }
            let peer_cookie = match offered_cookie {
                Some(cookie) => cookie,
                None => inputs.ready.await.ok()?,
            };
            let observed = stage.observe(peer_cookie).await?;
            let frame = Control::PathReceipt {
                id,
                from_initiator: outbound,
                secret: observed.receipt(),
            };
            if !self
                .send_proof_frame(&path, outbound, frame, || observed.is_current())
                .await
            {
                return None;
            }
            let authorized = observed.verify(inputs.receipt.await.ok()?)?;
            let state = self.state.lock().await;
            if !self.lan_peer_authorized(peer, &state) {
                return None;
            }
            let network = self.network.as_ref()?;
            lane.with_proof(id, outbound, refreshed, || {
                network
                    .commit_lan_route(peer, generation, authorized)
                    .then_some(())
            })
        };
        tokio::select! { biased; _ = inputs.cancel => {}, _ = tokio::time::sleep_until(deadline) => {}, _ = work => {} }
    }

    fn lan_peer_authorized(&self, peer: [u8; 32], state: &super::ServiceState) -> bool {
        let accounts = self.peer_accounts.read().unwrap_or_else(|e| e.into_inner());
        accounts
            .get(&peer)
            .is_some_and(|account| super::trusted_peer_in_state(state, peer, account))
    }

    async fn start_lan_offer(
        &self,
        peer: [u8; 32],
        generation: u64,
        epoch: u64,
        lane: Arc<Session>,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) {
        let slot = Arc::new(slot);
        let id = Attempt {
            epoch,
            nonce: rand::random(),
        };
        match lane.outbound_route() {
            Some(OutboundRoute::RefreshAdvertisement) => {
                self.start_refresh(peer, generation, id, &lane, slot).await;
                return;
            }
            Some(OutboundRoute::ExistingAdvertisement) => {}
            None => return,
        }
        let Some(deadline) = lane.reserve(id, true, false, false, slot.clone()) else {
            return;
        };
        let work = async {
            if !self.peer_is_trusted(peer).await {
                return false;
            }
            let Some((source, destination)) = lane.offer().await else {
                return false;
            };
            if lane.activates() {
                self.prove_lan_path(ProofPath {
                    peer,
                    generation,
                    lane: &lane,
                    id,
                    deadline,
                    local: source,
                    remote: destination,
                    offered_cookie: None,
                    refresh: None,
                })
                .await;
                lane.finish(id, true, false);
                return true;
            }
            lane.stage(id, true, deadline, source, destination).await
                && self
                    .send_lan_control(
                        peer,
                        generation,
                        &lane,
                        Control::Prepare {
                            id,
                            source,
                            destination,
                        },
                    )
                    .await
        };
        if !matches!(tokio::time::timeout_at(deadline, work).await, Ok(true)) {
            lane.finish(id, true, false);
        }
        drop(slot);
    }

    async fn send_refresh_advertisement(
        &self,
        peer: [u8; 32],
        generation: u64,
        lane: &Session,
        id: Attempt,
        outbound: bool,
        snapshot: &peeroxide::LateLanRefreshSnapshot,
    ) -> Option<()> {
        let candidates = snapshot.candidates();
        let control = if outbound {
            RefreshControl::Request {
                id,
                candidates,
                supersedes: lane.superseded_inbound(id),
            }
        } else {
            RefreshControl::Reply { id, candidates }
        };
        let bytes = serde_json::to_vec(&PeerFrame::LateLanRefreshV1 { control }).ok()?;
        let network = self.network.as_ref()?;
        let reserved = network
            .reserve_shared(peer, Some(generation), bytes.into())
            .await
            .ok()?;
        #[cfg(test)]
        if !outbound {
            lane.pause_refresh_reply(id).await;
        }
        let ticket = {
            let state = self.state.lock().await;
            if !self.lan_peer_authorized(peer, &state) {
                return None;
            }
            lane.with_refresh(id, outbound, || reserved.commit_lan_refresh(snapshot).ok())?
        };
        ticket.wait().await.ok()
    }

    async fn start_refresh(
        &self,
        peer: [u8; 32],
        generation: u64,
        id: Attempt,
        lane: &Session,
        slot: Arc<tokio::sync::OwnedSemaphorePermit>,
    ) {
        let Some(deadline) = lane.reserve(id, true, false, true, slot.clone()) else {
            return;
        };
        let work = async {
            if !self.peer_is_trusted(peer).await {
                return None;
            }
            let local = lane.transport.refresh_snapshot().await?;
            if local.network_epoch() != id.epoch {
                return None;
            }
            let reply = lane.expect_refresh_reply(id)?;
            self.send_refresh_advertisement(peer, generation, lane, id, true, &local)
                .await?;
            let remote = reply.await.ok()?;
            let (source, destination) = lane.transport.select_refreshed(&local, &remote).await?;
            let path = RefreshPath { local, remote };
            self.prove_lan_path(ProofPath {
                peer,
                generation,
                lane,
                id,
                deadline,
                local: source,
                remote: destination,
                offered_cookie: None,
                refresh: Some(&path),
            })
            .await;
            Some(())
        };
        let _ = tokio::time::timeout_at(deadline, work).await;
        lane.finish(id, true, true);
        drop(slot);
    }

    pub(super) async fn receive_lan_refresh(&self, peer: [u8; 32], control: &RefreshControl) {
        let Some(generation) = self.tcp_v2_current_event_generation(peer) else {
            return;
        };
        let Some(network) = self.network.as_ref() else {
            return;
        };
        let Some(lane) = network.late_lan_session(&peer, generation) else {
            return;
        };
        if !lane.negotiated(true) || !self.peer_is_trusted(peer).await {
            return;
        }
        match *control {
            RefreshControl::Request {
                id,
                candidates,
                supersedes,
            } => {
                if candidates[0].is_none() {
                    return;
                }
                let Ok(slot) = self.late_lan_inbound.clone().try_acquire_owned() else {
                    return;
                };
                let prefer_remote = peer < network.local_public_key();
                let slot = Arc::new(slot);
                let Some(deadline) =
                    lane.reserve_refresh_request(id, prefer_remote, supersedes, slot.clone())
                else {
                    return;
                };
                let owner = self.clone();
                let worker = lane.clone();
                if !self.relay_tasks.spawn(async move {
                    let work = async {
                        let local = worker.transport.refresh_snapshot().await?;
                        // Do not disclose a fresh list when there is no supported subnet match.
                        worker
                            .transport
                            .select_refreshed(&local, &candidates)
                            .await?;
                        let path = Arc::new(RefreshPath {
                            local,
                            remote: candidates,
                        });
                        if !worker.keep_refresh_path(id, path.clone()) {
                            return None;
                        }
                        owner
                            .send_refresh_advertisement(
                                peer,
                                generation,
                                &worker,
                                id,
                                false,
                                &path.local,
                            )
                            .await
                    };
                    if !matches!(tokio::time::timeout_at(deadline, work).await, Ok(Some(()))) {
                        worker.finish(id, false, true);
                    }
                    drop(slot);
                }) {
                    lane.finish(id, false, true);
                }
            }
            RefreshControl::Reply { id, candidates } => lane.receive_refresh_reply(id, candidates),
            RefreshControl::Proof { ref control } => match *control {
                Control::ProposePath {
                    id,
                    source,
                    destination,
                    cookie,
                } => {
                    let Some((deadline, path, slot)) = lane.take_refresh_path(id) else {
                        return;
                    };
                    let owner = self.clone();
                    let worker = lane.clone();
                    if !self.relay_tasks.spawn(async move {
                        owner
                            .prove_lan_path(ProofPath {
                                peer,
                                generation,
                                lane: &worker,
                                id,
                                deadline,
                                local: destination,
                                remote: source,
                                offered_cookie: Some(cookie),
                                refresh: Some(&path),
                            })
                            .await;
                        worker.finish(id, false, true);
                        drop(slot);
                    }) {
                        lane.finish(id, false, true);
                    }
                }
                Control::PathArmed { id, cookie } => lane.ready(id, true, cookie),
                Control::PathReceipt {
                    id,
                    from_initiator,
                    secret,
                } => {
                    lane.receipt(id, !from_initiator, true, secret);
                }
                _ => {}
            },
        }
    }

    pub(super) async fn watch_lan_changes(&self, network: &crate::net::Swarm) {
        let mut changes = network.network_changes();
        let mut last = 0;
        let mut jobs = tokio::task::JoinSet::new();
        let mut queued = std::collections::VecDeque::new();
        loop {
            tokio::select! {
                biased;
                _ = jobs.join_next(), if !jobs.is_empty() => {},
                changed = changes.recv() => {
                    let epoch = match changed {
                        Ok(epoch) if epoch > last => epoch,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    };
                    last = epoch;
                    queued.clear();
                    for peer in network.connected_keys() {
                        let Some(generation) = network.connection_generation(&peer) else { continue };
                        let Some(lane) = network.late_lan_session(&peer, generation) else { continue };
                        if lane.network_changed(epoch) { queued.push_back((peer, generation, epoch, lane)); }
                    }
                }
                // Keep the newest generation queued until a real outbound slot is
                // released. Inbound preparations have a separate bounded budget.
                Some(((peer, generation, epoch, lane), slot)) = next_offer(&mut queued, self.late_lan_outbound.clone()),
                    if !queued.is_empty() && jobs.len() < 16 => {
                    let owner = self.clone();
                    jobs.spawn(async move { owner.start_lan_offer(peer, generation, epoch, lane, slot).await; });
                }
            }
        }
    }

    pub(super) async fn receive_lan_control(&self, peer: [u8; 32], control: &Control) {
        let Some(generation) = self.tcp_v2_current_event_generation(peer) else {
            return;
        };
        let Some(lane) = self
            .network
            .as_ref()
            .and_then(|n| n.late_lan_session(&peer, generation))
        else {
            return;
        };
        if !lane.negotiated(false) || !self.peer_is_trusted(peer).await {
            return;
        }
        match *control {
            Control::ProposePath {
                id,
                source,
                destination,
                cookie,
            } => {
                if !lane.activates() {
                    return;
                }
                let Ok(slot) = self.late_lan_inbound.clone().try_acquire_owned() else {
                    return;
                };
                let prefer_remote = self
                    .network
                    .as_ref()
                    .is_some_and(|n| peer < n.local_public_key());
                let slot = Arc::new(slot);
                let Some(deadline) = lane.reserve(id, false, prefer_remote, false, slot.clone())
                else {
                    return;
                };
                let owner = self.clone();
                let worker = lane.clone();
                if !self.relay_tasks.spawn(async move {
                    owner
                        .prove_lan_path(ProofPath {
                            peer,
                            generation,
                            lane: &worker,
                            id,
                            deadline,
                            local: destination,
                            remote: source,
                            offered_cookie: Some(cookie),
                            refresh: None,
                        })
                        .await;
                    worker.finish(id, false, false);
                    drop(slot);
                }) {
                    lane.finish(id, false, false);
                }
            }
            Control::PathArmed { id, cookie } => lane.ready(id, false, cookie),
            Control::PathReceipt {
                id,
                from_initiator,
                secret,
            } => lane.receipt(id, !from_initiator, false, secret),
            Control::Prepare {
                id,
                source,
                destination,
            } => {
                if lane.activates() {
                    return;
                }
                let Ok(slot) = self.late_lan_inbound.clone().try_acquire_owned() else {
                    return;
                };
                let slot = Arc::new(slot);
                let prefer_remote = self
                    .network
                    .as_ref()
                    .is_some_and(|network| peer < network.local_public_key());
                let Some(deadline) = lane.reserve(id, false, prefer_remote, false, slot.clone())
                else {
                    return;
                };
                let owner = self.clone();
                let worker = lane.clone();
                if !self.relay_tasks.spawn(async move {
                    let work = async {
                        worker.stage(id, false, deadline, destination, source).await
                            && owner
                                .send_lan_control(peer, generation, &worker, Control::Ready { id })
                                .await
                    };
                    if !matches!(tokio::time::timeout_at(deadline, work).await, Ok(true)) {
                        worker.finish(id, false, false);
                    }
                    drop(slot);
                }) {
                    lane.finish(id, false, false);
                }
            }
            Control::Ready { id } => {
                // Preparation alone does not authorize changing the sender. Release both
                // temporary registrations while the active relay keeps carrying the stream.
                if !lane.activates()
                    && lane.finish(id, true, false)
                    && let Ok(slot) = self.late_lan_outbound.clone().try_acquire_owned()
                {
                    let owner = self.clone();
                    self.relay_tasks.spawn(async move {
                        let send =
                            owner.send_lan_control(peer, generation, &lane, Control::Cancel { id });
                        let _ = tokio::time::timeout(WINDOW, send).await;
                        drop(slot);
                    });
                }
            }
            Control::Cancel { id } => {
                if !lane.activates() {
                    lane.finish(id, false, false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::loopback_goodput::OwnedGoodputPair;
    use centeral_sdk::protocol::{Event, Target};
    use std::time::Duration;

    #[tokio::test]
    async fn saturated_refresh_waits_and_serves_the_newest_generation_once() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let held = slots.clone().acquire_owned().await.unwrap();
        let mut queue = std::collections::VecDeque::from([(1u8, 2u64)]);
        {
            let oldest = next_offer(&mut queue, slots.clone());
            tokio::pin!(oldest);
            tokio::select! { biased; _ = &mut oldest => panic!("a saturated slot was assigned"), _ = std::future::ready(()) => {} }
        }
        assert_eq!(queue.front(), Some(&(1, 2)));
        // The watcher coalesces a later real epoch before releasing the occupied slot.
        queue.clear();
        queue.extend([(1, 3), (2, 3)]);
        drop(held);
        for expected in [(1, 3), (2, 3)] {
            let (peer_epoch, permit) = next_offer(&mut queue, slots.clone()).await.unwrap();
            assert_eq!(expected, peer_epoch);
            drop(permit);
        }
        assert!(queue.is_empty());
    }

    async fn direct_pair(fixture: &mut OwnedGoodputPair) -> Result<(), String> {
        fixture.setup().await?;
        let a = fixture.service(0)?;
        let b = fixture.service(1)?;
        let network = a.network.as_ref().ok_or("missing network")?;
        let peer = b
            .network
            .as_ref()
            .ok_or("missing peer network")?
            .local_public_key();
        let generation = network
            .connection_generation(&peer)
            .ok_or("missing live peer")?;
        if !a.peer_is_trusted(peer).await || network.late_lan_session(&peer, generation).is_some() {
            return Err("expected ordinary approved direct connection".into());
        }
        let mut notifications = network.network_changes();
        network.change_network_for_test().await?;
        notifications.recv().await.map_err(|e| e.to_string())?;
        let sender = fixture.client(0, "owned.goodput.control").await?;
        let receiver = fixture.client(1, "owned.goodput.control").await?;
        let payload = b"same direct connection after network refresh".to_vec();
        sender
            .send_message(
                Target::Account {
                    public_key: fixture.side(1)?.account_id,
                },
                "owned.goodput.v1",
                payload.clone(),
            )
            .await
            .map_err(|e| e.to_string())?;
        let mut cursor = 0;
        loop {
            let rows = receiver
                .wait_events(cursor, 32, Duration::from_millis(250))
                .await
                .map_err(|e| e.to_string())?;
            for row in rows {
                cursor = row.sequence;
                if matches!(row.event, Event::Message { payload: bytes, .. } if bytes == payload) {
                    return network
                        .is_current_generation(&peer, generation)
                        .then_some(())
                        .ok_or_else(|| "network refresh replaced the original generation".into());
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "owned two-provider encrypted loopback transport; selected qualification"]
    async fn ordinary_direct_peer_keeps_transport_and_messages_after_network_refresh() {
        let mut fixture = OwnedGoodputPair::new().unwrap();
        let exercised =
            tokio::time::timeout(Duration::from_secs(120), direct_pair(&mut fixture)).await;
        let cleanup = tokio::time::timeout(Duration::from_secs(60), fixture.cleanup()).await;
        let remaining = fixture.owned_remaining();
        if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
            std::mem::forget(fixture);
        }
        assert!(
            matches!(cleanup, Ok(Ok(()))) && remaining.is_empty(),
            "{cleanup:?}, {remaining:?}"
        );
        assert!(matches!(exercised, Ok(Ok(()))), "{exercised:?}");
    }
}
