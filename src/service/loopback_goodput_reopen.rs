//! Reopen the existing owned fixture only after its normal owners have joined.
//! Offline means no Swarm, peer consumer, or network attachment, not paused delivery.
use super::*;

impl OwnedGoodputPair {
    pub(crate) async fn configuration_clock(
        &self,
        index: usize,
        app: &str,
        resource: &str,
    ) -> Result<u64, String> {
        let service = self
            .services
            .get(index)
            .ok_or("configuration service missing")?;
        let storage = storage_id(&ResourceKey {
            app_id: app.into(),
            resource_id: resource.into(),
        });
        let state = service.state.lock().await;
        state
            .kv_revision_sequences
            .get(&storage)
            .copied()
            .ok_or_else(|| "configuration clock missing".into())
    }

    /// Decode only the tiny owned test history; never alter clocks or operations.
    pub(crate) async fn configuration_history(
        &self,
        index: usize,
        app: &str,
        resource: &str,
    ) -> Result<Vec<centeral_core::kv::KvOp>, String> {
        let service = self
            .services
            .get(index)
            .ok_or("configuration service missing")?;
        let key = ResourceKey {
            app_id: app.into(),
            resource_id: resource.into(),
        };
        let blocks = service
            .backends
            .blocks(service.resource_path(&key), 0, 17)
            .await?;
        if blocks.len() > 16 {
            return Err("owned configuration history exceeded test bound".into());
        }
        blocks
            .iter()
            .enumerate()
            .map(|(offset, block)| {
                let (_, payload) = decode_core_entry_ref(&key, offset as u64, block);
                centeral_core::kv::KvOp::decode(payload).map_err(|error| error.to_string())
            })
            .collect()
    }

    pub(crate) fn configuration_is_offline(&self) -> bool {
        self.swarms.is_empty()
            && self.closing_swarms.is_empty()
            && self.drivers.is_empty()
            && self.services.len() == 2
            && self
                .services
                .iter()
                .all(|service| service.network.is_none())
    }

    pub(crate) async fn reopen_configuration(&mut self, online: bool) -> Result<(), String> {
        if !self.shutdown_started
            || !self.owned_remaining().is_empty()
            || !self.cleanup_failures.is_empty()
            || self.binds.iter().any(|bind| bind.endpoint_path.exists())
        {
            return Err("reopen requires actual completed fixture shutdown with no debt".into());
        }
        let (seeds, devices) = self
            .configuration_identities
            .ok_or("original fixture identities missing")?;
        if self.sides.len() != 2 {
            return Err("original fixture sides missing".into());
        }
        let expected = self.sides.clone();
        let accounts = seeds.map(|seed| peeroxide::KeyPair::from_seed(seed).public_key);
        let peers = devices.map(|seed| peeroxide::KeyPair::from_seed(seed).public_key);
        for index in 0..2 {
            if expected[index].account_id != hex::encode(accounts[index])
                || expected[index].device_id != hex::encode(peers[index])
            {
                return Err("retained fixture identity mismatch".into());
            }
        }
        // Keep all old startup/bind receipts. Errors remain permanent debt; no
        // failure history is cleared to admit this phase.
        self.shutdown_started = false;
        self.sides.clear();
        let mut destination_port = None;
        if online {
            let seed: [u8; 32] = rand::random();
            let port = self
                .start_swarm(
                    Vec::new(),
                    seed,
                    peeroxide::KeyPair::from_seed(seed).public_key,
                )
                .await?;
            let bootstrap = vec![format!("127.0.0.1:{port}")];
            self.start_swarm(bootstrap.clone(), devices[0], accounts[0])
                .await?;
            destination_port = Some(self.start_swarm(bootstrap, devices[1], accounts[1]).await?);
        }
        for index in 0..2 {
            let mut service = CenteralService::open(self.root.join(format!("provider-{index}")))?
                .with_pairing_seed(Some(seeds[index]));
            if online {
                service = service.with_network(self.swarms[index + 1].clone());
            }
            self.services.push(service);
            // Read actual persisted bindings, never rewrite identities or trust
            // to make a reopened fixture agree with the expected values.
            {
                let state = self.services[index].state.lock().await;
                if state.local_public_key != expected[index].account_id
                    || state.current_device_id != expected[index].device_id
                {
                    return Err("reopened profile changed account or device binding".into());
                }
            }
            let endpoint_path = self.root.join(format!("ipc-{index}/endpoint.json"));
            self.bind_server(endpoint_path.clone(), self.services[index].clone())
                .await?;
            let endpoint: Endpoint = serde_json::from_slice(
                &std::fs::read(&endpoint_path).map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
            self.sides.push(GoodputSide {
                account_id: expected[index].account_id.clone(),
                device_id: expected[index].device_id.clone(),
                endpoint,
            });
            if online {
                let service = self.services[index].clone();
                let (stop, stopped) = oneshot::channel();
                self.peer_stops.push(stop);
                self.drivers.push(tokio::spawn(async move {
                    service
                        .run_peer_events_until(async {
                            let _ = stopped.await;
                        })
                        .await;
                }));
            }
        }
        if !online {
            if !self.configuration_is_offline() {
                return Err("offline configuration phase unexpectedly owns network actors".into());
            }
            return Ok(());
        }
        self.swarms[1]
            .connect_peer_at(
                peers[1],
                &[format!(
                    "127.0.0.1:{}",
                    destination_port.ok_or("destination port missing")?
                )],
            )
            .await?;
        // Ordinary signed Hello and persisted trust authorize replay. No new
        // Connect/approval, injected network event, or direct apply is used.
        loop {
            self.check_drivers()?;
            let mut ready = true;
            for index in 0..2 {
                let peer = peers[1 - index];
                let mapped = self.services[index]
                    .peer_accounts
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&peer)
                    .cloned();
                let supported = self.services[index].tcp_v2.observed_capability(&peer);
                ready &= mapped.as_deref() == Some(expected[1 - index].account_id.as_str())
                    && supported.is_some_and(|(generation, yes)| {
                        yes && self.swarms[index + 1].is_current_generation(&peer, generation)
                    });
                let state = self.services[index].state.lock().await;
                ready &= state.people.iter().any(|person| {
                    person.public_key == expected[1 - index].account_id
                        && person.status == ConnectionStatus::Connected
                });
            }
            if ready {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
