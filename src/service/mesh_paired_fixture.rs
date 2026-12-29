//! Private test child of service::loopback_goodput. No public bootstrap, injected
//! account proof, SessionRecord or linked-device registry row. Merely including
//! this module creates no runtime. Caller bounds setup/cleanup by borrowed waits
//! and retains this owner if either remains uncertain; kept fixture data is never
//! recursively removed. Coordinator owners must retire before cleanup is called.
use super::*;
use crate::service::{ServiceRuntime, bind_service_with_retirement_barrier};

struct ApprovedPairing {
    account_seed: [u8; 32],
    devices: Vec<DeviceRecord>,
}

pub(crate) struct OwnedMeshPair {
    private_enrollment_fixture: bool,
    control_file_fixture: bool,
    pair: OwnedGoodputPair,
    temporary_started: bool,
    temporary_index: usize,
    runtime_backed: bool,
    first_runtime_barrier: Option<crate::service::runtime_retirement::Cleanup>,
    runtime_binds: Vec<Option<JoinHandle<Result<ServiceRuntime, String>>>>,
    runtimes: Vec<Option<ServiceRuntime>>,
    runtime_endpoints: Vec<std::path::PathBuf>,
    runtime_failures: Vec<String>,
    runtime_closed: Vec<bool>,
    runtime_uncertain_services: Vec<(usize, CenteralService)>,
    runtime_network_stop: usize,
    runtime_network_job: Option<JoinHandle<Result<(), String>>>,
    temporary_stop: Option<JoinHandle<Result<(), String>>>,
    temporary_stop_result: Option<Result<(), String>>,
    pairing_task: Option<JoinHandle<Result<(), String>>>,
    approval: Option<oneshot::Receiver<Result<ApprovedPairing, String>>>,
    pairing_failures: Vec<String>,
}

impl OwnedMeshPair {
    pub(crate) fn new() -> Result<Self, String> {
        Ok(Self {
            pair: OwnedGoodputPair::new()?,
            private_enrollment_fixture: false,
            control_file_fixture: false,
            temporary_started: false,
            temporary_index: 2,
            runtime_backed: false,
            first_runtime_barrier: None,
            runtime_binds: Vec::new(),
            runtimes: Vec::new(),
            runtime_endpoints: Vec::new(),
            runtime_failures: Vec::new(),
            runtime_closed: Vec::new(),
            runtime_uncertain_services: Vec::new(),
            runtime_network_stop: 0,
            runtime_network_job: None,
            temporary_stop: None,
            temporary_stop_result: None,
            pairing_task: None,
            approval: None,
            pairing_failures: Vec::new(),
        })
    }

    /// Actual fixture-only capability on both original Providers before
    /// their first encrypted Hello. All other pair setups keep it disabled.
    pub(crate) fn enable_enrollment_fixture(&mut self) -> Result<(), String> {
        if !self.pair.startups.is_empty() || self.pair.shutdown_started || self.private_enrollment_fixture {
            return Err("enrollment fixture must be selected before setup".into());
        }
        self.private_enrollment_fixture = true;
        Ok(())
    }
    /// Test-only actual provider directory layout for the native Control
    /// actor. The original enrolled inviter still owns the real account.
    pub(crate) fn enable_control_file_fixture(&mut self) -> Result<(), String> {
        if !self.pair.startups.is_empty() || self.pair.shutdown_started || self.control_file_fixture {
            return Err("Control file fixture must be selected before setup".into());
        }
        self.control_file_fixture = true;
        Ok(())
    }
    pub(crate) fn pair(&self) -> &OwnedGoodputPair {
        &self.pair
    }
    pub(crate) fn service(&self, index: usize) -> Result<CenteralService, String> {
        self.pair
            .services
            .get(index)
            .cloned()
            .ok_or_else(|| "mesh fixture service unavailable".into())
    }

    pub(crate) fn owned_remaining(&self) -> Vec<String> {
        let mut owners = self.pair.owned_remaining();
        for (index, task) in self.runtime_binds.iter().enumerate() {
            if let Some(task) = task {
                owners.push(format!("mesh-runtime-bind-{index}:{}:unjoined", task.id()));
            }
        }
        for (index, runtime) in self.runtimes.iter().enumerate() {
            if runtime.is_some() {
                owners.push(format!("mesh-runtime-{index}:retained"));
            }
        }
        if let Some(task) = &self.runtime_network_job {
            owners.push(format!("mesh-network-stop:{}:unjoined", task.id()));
        }
        for (index, _) in &self.runtime_uncertain_services {
            owners.push(format!(
                "mesh-service-{index}:runtime-or-backend-closure-unconfirmed"
            ));
        }
        owners.extend(
            self.runtime_failures
                .iter()
                .map(|e| format!("mesh-runtime-debt:{e}")),
        );
        if let Some(task) = &self.pairing_task {
            owners.push(format!("pairing-consumer:{}:unjoined", task.id()));
        }
        if let Some(task) = &self.temporary_stop {
            owners.push(format!("pairing-network-stop:{}:unjoined", task.id()));
        }
        owners.extend(
            self.pairing_failures
                .iter()
                .map(|error| format!("pairing-cleanup-debt:{error}")),
        );
        owners
    }

    async fn install_provider(&mut self, index: usize, seed: [u8; 32]) -> Result<(), String> {
        let network = self
            .pair
            .swarms
            .get(index + 1)
            .ok_or("mesh fixture network missing")?
            .clone();
        let device_id = hex::encode(network.local_public_key());
        let account_id = hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
        let mut provider_root = self.pair.root.join(format!("provider-{index}"));
        if self.control_file_fixture && index == 0 {
            provider_root = provider_root.join("accounts").join(&account_id);
        }
        let service = CenteralService::open_with_state_key(
            provider_root,
            Some(derive_state_key(&seed)),
        )?
        .with_network(network)
        .with_pairing_seed(Some(seed));
        if self.private_enrollment_fixture {
            service.enrollment_control.enable_private_fixture();
        }
        // Retain the actual service before setters or IPC bind can fail.
        self.pair.services.push(service);
        self.pair.services[index]
            .set_local_public_key(account_id.clone())
            .await?;
        self.pair.services[index]
            .set_current_device_identity(device_id.clone())
            .await?;
        let endpoint_path = self.pair.root.join(format!("ipc-{index}/endpoint.json"));
        if self.runtime_backed {
            let service = self.pair.services[index].clone();
            let path = endpoint_path.clone();
            let barrier = if index == 0 {
                self.first_runtime_barrier.clone()
            } else {
                None
            };
            self.runtime_endpoints.push(endpoint_path.clone());
            self.runtimes.push(None);
            self.runtime_closed.push(false);
            self.runtime_binds.push(Some(tokio::spawn(async move {
                bind_service_with_retirement_barrier(service, path, barrier).await
            })));
            self.reap_runtime(index).await?;
        } else {
            self.pair
                .bind_server(endpoint_path.clone(), self.pair.services[index].clone())
                .await?;
        }
        let endpoint: Endpoint =
            serde_json::from_slice(&std::fs::read(endpoint_path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        self.pair.sides.push(GoodputSide {
            account_id,
            device_id,
            endpoint,
        });
        if self.runtime_backed {
            return Ok(());
        }
        let service = self.pair.services[index].clone();
        let (stop, stopped) = oneshot::channel();
        self.pair.peer_stops.push(stop);
        self.pair.drivers.push(tokio::spawn(async move {
            service
                .run_peer_events_until(async {
                    let _ = stopped.await;
                })
                .await;
        }));
        Ok(())
    }

    fn start_pairing_consumer(
        &mut self,
        inviter: [u8; 32],
        account: [u8; 32],
        code: String,
    ) -> Result<(), String> {
        if self.pairing_task.is_some() {
            return Err("pairing consumer already owned".into());
        }
        let network = self
            .pair
            .swarms
            .get(self.temporary_index)
            .ok_or("temporary pairing network missing")?
            .clone();
        let (approved, receiver) = oneshot::channel();
        self.approval = Some(receiver);
        self.pairing_task = Some(tokio::spawn(async move {
            let mut approved = Some(approved);
            let mut failure = None;
            while let Some(event) = network.receive().await {
                match event {
                    crate::net::NetworkEvent::Connected { peer, .. }
                        if peer == inviter && approved.is_some() =>
                    {
                        let request = PeerFrame::DevicePairRequest {
                            code: code.clone(),
                            device_name: "Owned mesh second device".into(),
                            platform: "linux".into(),
                        };
                        let result = match encode_peer_frame(&request) {
                            Ok(bytes) => network.send(peer, bytes).await,
                            Err(error) => Err(error),
                        };
                        if let Err(error) = result {
                            failure = Some(error.clone());
                            if let Some(sender) = approved.take() {
                                let _ = sender.send(Err(error));
                            }
                        }
                    }
                    crate::net::NetworkEvent::Frame { peer, bytes, .. }
                        if peer == inviter && approved.is_some() =>
                    {
                        let result = if bytes.len() > crate::net::MAX_PEER_FRAME_SIZE {
                            Some(Err("pairing response exceeds bound".to_string()))
                        } else {
                            match serde_json::from_slice::<PeerFrame>(&bytes) {
                                Ok(PeerFrame::DevicePairApproved { seed, devices }) => {
                                    Some((|| {
                                        let account_seed: [u8; 32] =
                                            seed.try_into().map_err(|_| {
                                                "approved account seed has wrong length".to_string()
                                            })?;
                                        if peeroxide::KeyPair::from_seed(account_seed).public_key
                                            != account
                                            || !valid_device_records(&devices)
                                        {
                                            return Err("approved enrollment identity or device list invalid".into());
                                        }
                                        Ok(ApprovedPairing {
                                            account_seed,
                                            devices,
                                        })
                                    })())
                                }
                                Ok(PeerFrame::DevicePairDenied { reason }) => Some(Err(reason)),
                                _ => None,
                            }
                        };
                        if let Some(result) = result {
                            if let Err(error) = &result {
                                failure = Some(error.clone());
                            }
                            if let Some(sender) = approved.take() {
                                let _ = sender.send(result);
                            }
                        }
                    }
                    _ => {}
                }
                // After approval/error keep draining until normal network shutdown.
                // No consumer handoff races with a new Provider on this Swarm.
            }
            if let Some(sender) = approved {
                let _ = sender.send(Err("pairing connection closed before approval".into()));
            }
            failure.map_or(Ok(()), Err)
        }));
        Ok(())
    }

    async fn retire_temporary(&mut self) -> Result<(), String> {
        if !self.temporary_started {
            return Ok(());
        }
        // Setup cancellation may leave the original startup task still running.
        // Reconcile its retained result before looking for the temporary Swarm.
        for index in 0..self.pair.startups.len() {
            let _ = self.pair.reap_startup(index).await;
        }
        if self.pair.swarms.len() > self.temporary_index {
            if self.pair.swarms.len() != self.temporary_index + 1 {
                return Err("temporary pairing owner is not the last retained Swarm".into());
            }
            if self.temporary_stop_result.is_none() {
                if self.temporary_stop.is_none() {
                    let network = self.pair.swarms[self.temporary_index].clone();
                    self.temporary_stop = Some(tokio::spawn(async move {
                        network.request_orderly_shutdown_for_test().await
                    }));
                }
                let joined = self
                    .temporary_stop
                    .as_mut()
                    .ok_or("temporary stop owner missing")?
                    .await;
                self.temporary_stop.take();
                self.temporary_stop_result = Some(match joined {
                    Ok(result) => result,
                    Err(error) => Err(format!("temporary stop task join: {error}")),
                });
            }
            self.temporary_stop_result
                .as_ref()
                .ok_or("temporary stop result missing")?
                .clone()?;

            if let Some(task) = self.pairing_task.as_mut() {
                let joined = task.await;
                self.pairing_task.take();
                match joined {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => self.pairing_failures.push(error),
                    Err(error) => self
                        .pairing_failures
                        .push(format!("pairing consumer join: {error}")),
                }
            }
            self.approval.take();
            let network = self
                .pair
                .swarms
                .pop()
                .ok_or("temporary network owner disappeared")?;
            match Arc::try_unwrap(network) {
                Ok(network) => self.pair.closing_swarms.push(network),
                Err(network) => {
                    self.pair.swarms.push(network);
                    return Err("temporary pairing network retains unexpected owner".into());
                }
            }
        }
        while let Some(network) = self.pair.closing_swarms.last_mut() {
            network.shutdown_owned_orderly_for_test().await?;
            self.pair.closing_swarms.pop();
        }
        self.temporary_started = false;
        if self.pairing_failures.is_empty() {
            Ok(())
        } else {
            Err(self.pairing_failures.join("; "))
        }
    }

    async fn reap_runtime(&mut self, index: usize) -> Result<(), String> {
        if self.runtimes[index].is_some() {
            return Ok(());
        }
        let Some(task) = self.runtime_binds[index].as_mut() else {
            return Err("runtime bind has no successful retained result".into());
        };
        let joined = task.await;
        self.runtime_binds[index].take();
        match joined {
            Ok(Ok(runtime)) => {
                self.runtimes[index] = Some(runtime);
                Ok(())
            }
            other => {
                let error = match other {
                    Ok(Err(error)) => error,
                    Err(error) => format!("runtime bind task: {error}"),
                    Ok(Ok(_)) => unreachable!(),
                };
                self.runtime_failures.push(error.clone());
                Err(error)
            }
        }
    }

    pub(crate) fn android_upload_test_runtime(&self,index:usize) -> Result<ServiceRuntime,String> {
        self.runtimes.get(index).and_then(Option::as_ref).cloned()
            .ok_or_else(|| "Original owned runtime unavailable".into())
    }

    pub(crate) fn controller(
        &self,
        index: usize,
    ) -> Result<crate::service::DeviceMeshController, String> {
        Ok(self
            .runtimes
            .get(index)
            .and_then(Option::as_ref)
            .ok_or("original runtime unavailable")?
            .device_mesh_controller())
    }

    /// Optional original-runtime cleanup barrier for lifecycle assertions. It
    /// must be selected before startup and never replaces an existing owner.
    pub(crate) fn set_first_runtime_retirement_barrier(
        &mut self,
        barrier: crate::service::runtime_retirement::Cleanup,
    ) -> Result<(), String> {
        if !self.pair.startups.is_empty() || self.first_runtime_barrier.is_some() {
            return Err("Original runtime fixture is already selected".into());
        }
        self.first_runtime_barrier = Some(barrier);
        Ok(())
    }

    /// Two linked devices using each original Runtime's sole peer consumer and
    /// retained shutdown. The service-only setup remains unchanged for its callers.
    pub(crate) async fn setup_runtime_pair(&mut self) -> Result<(), String> {
        if !self.pair.startups.is_empty() {
            return Err("fixture already started".into());
        }
        self.runtime_backed = true;
        self.setup().await
    }

    /// Three actual linked devices, one owned bootstrap, no injected account proof.
    pub(crate) async fn setup_three(&mut self) -> Result<(), String> {
        self.setup_runtime_pair().await?;
        let (seeds, _) = self
            .pair
            .configuration_identities
            .as_ref()
            .ok_or("original approved identity absent")?;
        let account_seed = seeds[0];
        // Once this opt-in third enrollment begins, two-element restart data
        // must no longer describe this fixture, even if later setup fails.
        self.pair.configuration_identities = None;
        let account = peeroxide::KeyPair::from_seed(account_seed).public_key;
        let device_seed: [u8; 32] = rand::random();
        let peer = peeroxide::KeyPair::from_seed(device_seed).public_key;
        let inviter = self.pair.swarms[1].local_public_key();
        let inviter_port = self.pair.startups[1]
            .result
            .clone()
            .ok_or("inviter startup receipt missing")??;
        let bootstrap = vec![format!(
            "127.0.0.1:{}",
            self.pair.startups[0]
                .result
                .clone()
                .ok_or("bootstrap startup receipt missing")??
        )];
        let client = self.pair.client(0, CONTROL_APP).await?;
        let invite = client
            .create_device_invite(Duration::from_secs(120))
            .await
            .map_err(|e| e.to_string())?;
        if invite.account_public_key != hex::encode(account)
            || invite.device_public_key != hex::encode(inviter)
        {
            return Err("third-device actual invite binding differs".into());
        }
        self.temporary_index = 3;
        self.temporary_stop_result = None;
        self.temporary_started = true;
        self.pair
            .start_swarm(bootstrap.clone(), device_seed, peer)
            .await?;
        self.start_pairing_consumer(inviter, account, invite.code)?;
        self.pair.swarms[3]
            .connect_peer_at(inviter, &[format!("127.0.0.1:{inviter_port}")])
            .await?;
        let request_id = loop {
            self.pair.check_drivers()?;
            let state = self.pair.services[0].state.lock().await;
            let found = state
                .device_pairing_requests
                .iter()
                .find(|r| r.id == hex::encode(peer))
                .map(|r| r.id.clone());
            drop(state);
            if let Some(id) = found {
                break id;
            }
            if self
                .pairing_task
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
            {
                return Err("third pairing consumer ended before request".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        client
            .respond_to_device_pairing(&request_id, true)
            .await
            .map_err(|e| e.to_string())?;
        let enrollment = self
            .approval
            .as_mut()
            .ok_or("third approval receiver absent")?
            .await
            .map_err(|_| "third approval sender disappeared".to_string())??;
        self.approval.take();
        import_paired_devices(
            &self.pair.root.join("provider-2"),
            &enrollment.account_seed,
            hex::encode(peer),
            "Owned mesh third device".into(),
            "linux".into(),
            enrollment.devices,
        )?;
        self.pair.swarms[3]
            .send(inviter, encode_peer_frame(&PeerFrame::DevicePairCommitted)?)
            .await?;
        self.retire_temporary().await?;
        let port = self
            .pair
            .start_swarm(bootstrap, device_seed, account)
            .await?;
        self.install_provider(2, enrollment.account_seed).await?;
        self.pair.swarms[1]
            .connect_peer_at(peer, &[format!("127.0.0.1:{port}")])
            .await?;
        loop {
            self.pair.check_drivers()?;
            let mut ready = true;
            for (index, remote) in [(0, peer), (2, inviter)] {
                let service = &self.pair.services[index];
                ready &= service
                    .peer_accounts
                    .read()
                    .map_err(|_| "account proof poisoned")?
                    .get(&remote)
                    .is_some_and(|value| value == &hex::encode(account));
                let state = service.state.lock().await;
                ready &= state
                    .devices
                    .iter()
                    .any(|d| d.id == hex::encode(remote) && !d.revoked);
                ready &= state.current_device_id
                    == hex::encode(self.pair.swarms[index + 1].local_public_key());
                drop(state);
                ready &= self.pair.swarms[index + 1]
                    .connection_generation(&remote)
                    .is_some();
            }
            if ready {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn cleanup_runtimes(&mut self) -> Result<(), String> {
        for index in 0..self.runtime_binds.len() {
            if self.runtime_binds[index].is_some() {
                let _ = self.reap_runtime(index).await;
            }
        }
        // Original consumers stay alive until all owned networks have accepted
        // ordinary shutdown. A failed request is retained as debt, not replayed.
        let order: Vec<usize> = (1..self.pair.swarms.len())
            .chain(0..self.pair.swarms.len().min(1))
            .collect();
        while self.runtime_network_stop < order.len() {
            let index = order[self.runtime_network_stop];
            if self.runtime_network_job.is_none() {
                let network = self.pair.swarms[index].clone();
                self.runtime_network_job = Some(tokio::spawn(async move {
                    network.request_orderly_shutdown_for_test().await
                }));
            }
            let result = self
                .runtime_network_job
                .as_mut()
                .ok_or("original network stop absent")?
                .await;
            self.runtime_network_job.take();
            self.runtime_network_stop += 1;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.runtime_failures.push(error),
                Err(error) => self
                    .runtime_failures
                    .push(format!("runtime network stop join: {error}")),
            }
        }
        for (index, runtime) in self.runtimes.iter_mut().enumerate() {
            if let Some(owner) = runtime.as_ref() {
                owner.clone().shutdown().await;
                runtime.take();
                self.runtime_closed[index] = true;
            }
        }
        if self.runtime_endpoints.iter().any(|path| path.exists()) {
            self.runtime_failures
                .push("runtime endpoint remains after shutdown".into());
        }
        // A service can fail a setter before its runtime bind was ever
        // dispatched. No retirement task owns that service: use the existing
        // ordinary backend cleanup for that exact known owner, retaining it
        // through every await. A failed dispatched bind is different: its
        // internal Runtime may already be retiring, so do not race guessed
        // duplicate cleanup or claim that the outer Err joined it.
        let mut service_closed = self.runtime_closed.clone();
        service_closed.resize(self.pair.services.len(), false);
        for (index, closed) in service_closed
            .iter_mut()
            .enumerate()
            .skip(self.runtime_binds.len())
        {
            let service = &self.pair.services[index];
            service.tcp_v2.stop_all();
            let report = service.tcp_v2.join_all_for_service(service).await;
            service.controlled.stop();
            service.controlled.join().await;
            service.relay_tasks.shutdown().await;
            service.pairing_invite_tasks.shutdown().await;
            let backends = service.backends.shutdown().await;
            if report.has_pending() {
                self.runtime_failures
                    .push(format!("unbound service {index} retains TCP cleanup"));
            }
            match backends {
                Ok(()) if !report.has_pending() => *closed = true,
                Ok(()) => {}
                Err(error) => self
                    .runtime_failures
                    .push(format!("unbound service {index}: {error}")),
            }
        }
        for (index, service) in self.pair.services.drain(..).enumerate() {
            if !service_closed[index] {
                self.runtime_uncertain_services.push((index, service));
            }
        }
        // Do not let one known failure block unrelated actual joins. Cached
        // startup results contain only ports; all original Swarm Arcs are here,
        // in retained stop jobs, or in the exact retained service/runtime above.
        let mut uncertain = Vec::new();
        while let Some(network) = self.pair.swarms.pop() {
            match Arc::try_unwrap(network) {
                Ok(network) => self.pair.closing_swarms.push(network),
                Err(network) => {
                    self.runtime_failures.push(format!(
                        "original swarm {} retains an unconfirmed owner",
                        hex::encode(network.local_public_key())
                    ));
                    uncertain.push(network);
                }
            }
        }
        self.pair.swarms.extend(uncertain.into_iter().rev());
        let mut index = 0;
        while index < self.pair.closing_swarms.len() {
            // Borrow the exact owner across await. An error leaves this object
            // retained, while other independent objects still receive their join.
            match self.pair.closing_swarms[index]
                .shutdown_owned_orderly_for_test()
                .await
            {
                Ok(()) => {
                    self.pair.closing_swarms.remove(index);
                }
                Err(error) => {
                    self.runtime_failures
                        .push(format!("original owned swarm join: {error}"));
                    index += 1;
                }
            }
        }
        if self.runtime_failures.is_empty() && self.runtime_uncertain_services.is_empty() {
            Ok(())
        } else {
            Err(self.runtime_failures.join("; "))
        }
    }

    pub(crate) async fn setup(&mut self) -> Result<(), String> {
        self.setup_before_pairing(|_| async { Ok(()) }).await
    }

    /// Test-only hook after the first original Provider is installed and
    /// before any recipient pairing/transport exists. Reuse this actual
    /// fixture and its retained cleanup; historical records can be created
    /// without fabricating ingress or adding a second network implementation.
    pub(crate) async fn setup_before_pairing<T, F, Fut>(&mut self, before: F) -> Result<T, String>
    where
        F: FnOnce(CenteralService) -> Fut,
        Fut: std::future::Future<Output = Result<T, String>>,
    {
        if !self.pair.startups.is_empty() || self.pair.shutdown_started {
            return Err("mesh fixture setup is single-use".into());
        }
        let account_seed: [u8; 32] = rand::random();
        let account = peeroxide::KeyPair::from_seed(account_seed).public_key;
        let device_seeds: [[u8; 32]; 2] = [rand::random(), rand::random()];
        let peers = device_seeds.map(|seed| peeroxide::KeyPair::from_seed(seed).public_key);
        let bootstrap_seed: [u8; 32] = rand::random();
        let bootstrap_port = self
            .pair
            .start_swarm(
                Vec::new(),
                bootstrap_seed,
                peeroxide::KeyPair::from_seed(bootstrap_seed).public_key,
            )
            .await?;
        let bootstrap = vec![format!("127.0.0.1:{bootstrap_port}")];
        let inviter_port = self
            .pair
            .start_swarm(bootstrap.clone(), device_seeds[0], account)
            .await?;
        self.install_provider(0, account_seed).await?;
        let before_result = before(self.service(0)?).await?;
        let client = self.pair.client(0, CONTROL_APP).await?;
        let invite = client
            .create_device_invite(Duration::from_secs(120))
            .await
            .map_err(|e| e.to_string())?;
        if invite.account_public_key != hex::encode(account)
            || invite.device_public_key != hex::encode(peers[0])
        {
            return Err("actual invite binding differs from owned inviter".into());
        }
        self.temporary_started = true;
        self.pair
            .start_swarm(bootstrap.clone(), device_seeds[1], peers[1])
            .await?;
        self.start_pairing_consumer(peers[0], account, invite.code)?;
        self.pair.swarms[2]
            .connect_peer_at(peers[0], &[format!("127.0.0.1:{inviter_port}")])
            .await?;
        let request_id = loop {
            self.pair.check_drivers()?;
            let state = self.pair.services[0].state.lock().await;
            let found = state
                .device_pairing_requests
                .iter()
                .find(|r| r.id == hex::encode(peers[1]))
                .map(|r| r.id.clone());
            drop(state);
            if let Some(id) = found {
                break id;
            }
            if self
                .pairing_task
                .as_ref()
                .is_some_and(JoinHandle::is_finished)
            {
                return Err("pairing consumer ended before pending request".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        client
            .respond_to_device_pairing(&request_id, true)
            .await
            .map_err(|e| e.to_string())?;
        let enrollment = self
            .approval
            .as_mut()
            .ok_or("pairing approval receiver missing")?
            .await
            .map_err(|_| "pairing approval sender disappeared".to_string())??;
        self.approval.take();
        import_paired_devices(
            &self.pair.root.join("provider-1"),
            &enrollment.account_seed,
            hex::encode(peers[1]),
            "Owned mesh second device".into(),
            "linux".into(),
            enrollment.devices,
        )?;
        self.pair.swarms[2]
            .send(
                peers[0],
                encode_peer_frame(&PeerFrame::DevicePairCommitted)?,
            )
            .await?;
        self.retire_temporary().await?;
        // The imported seed was checked against the actual invite; only this
        // approved identity is used to construct the second Provider.
        let destination_port = self
            .pair
            .start_swarm(bootstrap, device_seeds[1], account)
            .await?;
        self.install_provider(1, enrollment.account_seed).await?;
        self.pair.configuration_identities =
            Some(([account_seed, enrollment.account_seed], device_seeds));
        self.pair.swarms[1]
            .connect_peer_at(peers[1], &[format!("127.0.0.1:{destination_port}")])
            .await?;
        loop {
            self.pair.check_drivers()?;
            let mut ready = true;
            for index in 0..2 {
                let peer = peers[1 - index];
                let service = &self.pair.services[index];
                let mapped = service
                    .peer_accounts
                    .read()
                    .map_err(|_| "account proof map poisoned")?
                    .get(&peer)
                    .cloned();
                ready &= mapped.as_deref() == Some(self.pair.sides[index].account_id.as_str());
                let state = service.state.lock().await;
                ready &= state
                    .devices
                    .iter()
                    .any(|d| d.id == hex::encode(peer) && !d.revoked);
                ready &= state.current_device_id == hex::encode(peers[index]);
                drop(state);
                ready &= self.pair.swarms[index + 1]
                    .connection_generation(&peer)
                    .is_some();
            }
            if ready {
                return Ok(before_result);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // Test-only actual signed same-account fresh transport. Deliberately no
    // invite, roster injection or fabricated peer event: user policy now
    // auto-enrolls it from real account proof on the live encrypted connection.
    // Return only after both original authenticated account routes/generations.
    pub(crate) async fn auto_enroll_keyboard_test_peer(&mut self, receiver: usize) -> Result<[u8;32],String> {
        if receiver > 1 || self.temporary_started || self.pair.swarms.len()!=3 || self.pair.sides.len()!=2 {
            return Err("owned auto-enrollment fixture not ready".into());
        }
        let account_seed=self.pair.configuration_identities.as_ref().ok_or("owned account absent")?.0[0];
        self.pair.configuration_identities=None;
        let account=peeroxide::KeyPair::from_seed(account_seed).public_key;
        let fresh_seed:[u8;32]=rand::random();
        let fresh=peeroxide::KeyPair::from_seed(fresh_seed).public_key;
        let old=self.pair.swarms[receiver+1].local_public_key();
        let fresh_id=hex::encode(fresh);
        if self.pair.services[receiver].state.lock().await.devices.iter().any(|d|d.id==fresh_id) {
            return Err("fresh fixture device already enrolled".into());
        }
        let bootstrap=vec![format!("127.0.0.1:{}",self.pair.startups[0].result.clone().ok_or("owned bootstrap port absent")??)];
        let old_port=self.pair.startups[receiver+1].result.clone().ok_or("owned receiver port absent")??;
        let fresh_port=self.pair.start_swarm(bootstrap,fresh_seed,account).await?;
        self.install_provider(2,account_seed).await?;
        if old>fresh {
            self.pair.swarms[receiver+1].connect_peer_at(fresh,&[format!("127.0.0.1:{fresh_port}")]).await?;
        } else {
            self.pair.swarms[3].connect_peer_at(old,&[format!("127.0.0.1:{old_port}")]).await?;
        }
        loop {
            self.pair.check_drivers()?;
            let mut ready=true;
            for (i,remote) in [(receiver,fresh),(2,old)] {
                let service=&self.pair.services[i];
                let g=self.pair.swarms[i+1].connection_generation(&remote);
                ready &= g.is_some_and(|generation|service.tcp_v2.observed_capability(&remote)==Some((generation,true)));
                ready &= service.peer_accounts.read().map_err(|_|"owned account route poisoned")?
                    .get(&remote).is_some_and(|v|v==&hex::encode(account));
                let state=service.state.lock().await;
                ready &= state.devices.iter().any(|d|d.id==hex::encode(remote)&&!d.revoked);
            }
            if ready { return Ok(fresh); }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// An additional real encrypted transport holding this *owned test* account
    /// seed, without an explicit device invite or folder grant. The ordinary
    /// signed AccountHello path must enroll the unknown identity on both sides.
    pub(crate) async fn add_auto_enrolled_folder_test_peer(&mut self) -> Result<[u8; 32], String> {
        if self.temporary_started || self.pair.swarms.len() != 3 || self.pair.sides.len() != 2 {
            return Err("owned auto-enrollment fixture not ready".into());
        }
        let (seeds, _) = self
            .pair
            .configuration_identities
            .as_ref()
            .ok_or("owned paired account identity unavailable")?;
        let account_seed = seeds[0];
        if seeds[1] != account_seed {
            return Err("owned paired account identity differs".into());
        }
        let account = peeroxide::KeyPair::from_seed(account_seed).public_key;
        let account_id = hex::encode(account);
        let device_seed: [u8; 32] = rand::random();
        let peer = peeroxide::KeyPair::from_seed(device_seed).public_key;
        let device_id = hex::encode(peer);
        let inviter = self.pair.swarms[1].local_public_key();
        {
            let state = self.pair.services[0].state.lock().await;
            if state.devices.iter().any(|d| d.id == device_id) {
                return Err("fresh owned transport already enrolled".into());
            }
        }
        let bootstrap_port = self.pair.startups[0]
            .result
            .clone()
            .ok_or("owned bootstrap receipt absent")??;
        let inviter_port = self.pair.startups[1]
            .result
            .clone()
            .ok_or("owned inviter receipt absent")??;
        // Any third peer, even if setup fails, invalidates restart receipts
        // describing exactly two providers. Retain its actual owners as usual.
        self.pair.configuration_identities = None;
        self.pair
            .start_swarm(
                vec![format!("127.0.0.1:{bootstrap_port}")],
                device_seed,
                account,
            )
            .await?;
        self.install_provider(2, account_seed).await?;
        self.pair.swarms[3]
            .connect_peer_at(inviter, &[format!("127.0.0.1:{inviter_port}")])
            .await?;
        loop {
            self.pair.check_drivers()?;
            let mut ready = true;
            for (index, other) in [(0, peer), (2, inviter)] {
                let service = &self.pair.services[index];
                let state = service.state.lock().await;
                ready &= state
                    .devices
                    .iter()
                    .any(|d| d.id == hex::encode(other) && !d.current && !d.revoked);
                ready &= service
                    .own_device_route(&state, other)
                    .is_some_and(|r| r.account == account_id);
            }
            if ready {
                return Ok(peer);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // Owned loopback fixture only: replace the exact two already-paired
    // transports using their retained original bootstrap/listener evidence.
    // No external endpoint or injected account proof.
    pub(crate) async fn replace_keyboard_test_transport(&self) -> Result<(), String> {
        if self.temporary_started || self.pair.swarms.len() != 3 || self.pair.sides.len() != 2 {
            return Err("owned replacement fixture not ready".into());
        }
        let peers = [
            decode_public_key(&self.pair.sides[0].device_id)?,
            decode_public_key(&self.pair.sides[1].device_id)?,
        ];
        let left = &self.pair.swarms[1];
        let right = &self.pair.swarms[2];
        let old = [
            left.connection_generation(&peers[1])
                .ok_or("left generation missing")?,
            right
                .connection_generation(&peers[0])
                .ok_or("right generation missing")?,
        ];
        let left_port = self
            .pair
            .startups
            .get(1)
            .and_then(|s| s.result.as_ref())
            .and_then(|r| r.as_ref().ok())
            .copied()
            .ok_or("left port missing")?;
        let right_port = self
            .pair
            .startups
            .last()
            .and_then(|s| s.result.as_ref())
            .and_then(|r| r.as_ref().ok())
            .copied()
            .ok_or("right port missing")?;
        left.disconnect_generation(peers[1], old[0]);
        right.disconnect_generation(peers[0], old[1]);
        // Preserve the normal preferred direction to avoid racing duplicate
        // arbitration on the test's deliberately replaced generation.
        if peers[0] > peers[1] {
            left.connect_peer_at(peers[1], &[format!("127.0.0.1:{right_port}")])
                .await?;
        } else {
            right
                .connect_peer_at(peers[0], &[format!("127.0.0.1:{left_port}")])
                .await?;
        }
        loop {
            self.pair.check_drivers()?;
            let mut ready = true;
            for i in 0..2 {
                let service = &self.pair.services[i];
                let peer = peers[1 - i];
                let generation = self.pair.swarms[i + 1].connection_generation(&peer);
                ready &= generation.is_some_and(|g| {
                    g != old[i] && service.tcp_v2.observed_capability(&peer) == Some((g, true))
                });
                ready &= service
                    .peer_accounts
                    .read()
                    .map_err(|_| "owned account proof unavailable")?
                    .get(&peer)
                    == Some(&self.pair.sides[i].account_id);
            }
            if ready {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn cleanup(&mut self) -> Result<(), String> {
        // Caller must first retire any coordinator/mesh owners it created. This
        // helper does not manufacture successful mesh retirement or force a task.
        let temporary = self.retire_temporary().await;
        if self.temporary_started || self.pairing_task.is_some() {
            return temporary;
        }
        if self.runtime_backed {
            self.cleanup_runtimes().await?;
        }
        let ordinary = self.pair.cleanup().await;
        match (temporary, ordinary) {
            (Ok(()), Ok(())) if self.pairing_failures.is_empty() => Ok(()),
            (a, b) => Err(format!(
                "temporary={a:?}; providers={b:?}; pairing={:?}",
                self.pairing_failures
            )),
        }
    }
}
