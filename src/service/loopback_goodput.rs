//! Explicit opt-in software-loopback measurement fixture. Merely compiling or
//! listing the ignored tests starts no peers, IPC listeners or data sockets.
//! No external bootstrap, privilege, namespace or real saved identity is used.
use super::*;
use centeral_sdk::{Client, Endpoint};
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const CONTROL_APP: &str = "owned.goodput.control";

type SwarmStartupResult = Result<(Arc<crate::net::Swarm>, u16), String>;
type ConfigurationIdentities = ([[u8; 32]; 2], [[u8; 32]; 2]);

struct SwarmStartupOwner {
    task_id: String,
    task: Option<JoinHandle<SwarmStartupResult>>,
    result: Option<Result<u16, String>>,
}

enum BoundProvider {
    Server(Box<Server<CenteralService>>),
    Runtime(ServiceRuntime),
}
type IpcBindResult = Result<BoundProvider, String>;

struct IpcBindOwner {
    endpoint_path: PathBuf,
    task_id: Option<String>,
    task: Option<JoinHandle<IpcBindResult>>,
    result: Option<Result<(), String>>,
}

#[derive(Clone)]
pub(crate) struct GoodputSide {
    pub(crate) account_id: String,
    pub(crate) device_id: String,
    pub(crate) endpoint: Endpoint,
}

/// Retains every created owner before the next cancellable await. Cleanup is
/// explicit; dropping this fixture is not a successful cleanup receipt. The
/// owned directory is always kept so failures and journals are not erased.
pub(crate) struct OwnedGoodputPair {
    root: PathBuf,
    swarms: Vec<Arc<crate::net::Swarm>>,
    startups: Vec<SwarmStartupOwner>,
    binds: Vec<IpcBindOwner>,
    services: Vec<CenteralService>,
    runtimes: Vec<(usize, ServiceRuntime)>,
    runtime_mode: bool,
    relay_fixture: bool,
    fresh_relay: Option<(bool, bool)>,
    relay_gate: Option<peeroxide_dht::hyperdht::OwnedProofGate>,
    relay_close: Option<JoinHandle<()>>,
    sides: Vec<GoodputSide>,
    server_stops: Vec<oneshot::Sender<()>>,
    servers: Vec<JoinHandle<Result<(), String>>>,
    peer_stops: Vec<oneshot::Sender<()>>,
    drivers: Vec<JoinHandle<()>>,
    shutdown_started: bool,
    closing_swarms: Vec<crate::net::Swarm>,
    cleanup_failures: Vec<String>,
    // Test-only retained identities; never serialized in evidence or logs.
    configuration_identities: Option<ConfigurationIdentities>,
}

impl OwnedGoodputPair {
    pub(crate) fn new() -> Result<Self, String> {
        let root = tempfile::Builder::new()
            .prefix("centeral-owned-goodput-")
            .tempdir()
            .map_err(|e| e.to_string())?
            .keep();
        Ok(Self {
            root,
            swarms: Vec::new(),
            startups: Vec::new(),
            binds: Vec::new(),
            services: Vec::new(),
            runtimes: Vec::new(),
            runtime_mode: false,
            relay_fixture: false,
            fresh_relay: None,
            relay_gate: None,
            relay_close: None,
            sides: Vec::new(),
            server_stops: Vec::new(),
            servers: Vec::new(),
            peer_stops: Vec::new(),
            drivers: Vec::new(),
            shutdown_started: false,
            closing_swarms: Vec::new(),
            cleanup_failures: Vec::new(),
            configuration_identities: None,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn service(&self, index: usize) -> Result<CenteralService, String> {
        self.services
            .get(index)
            .cloned()
            .ok_or_else(|| "owned Provider not ready".into())
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) fn runtime(&self, index: usize) -> Result<ServiceRuntime, String> {
        self.runtimes
            .iter()
            .find(|(side, _)| *side == index)
            .map(|(_, runtime)| runtime.clone())
            .ok_or_else(|| "owned Provider runtime not ready".into())
    }

    pub(crate) fn side(&self, index: usize) -> Result<GoodputSide, String> {
        self.sides
            .get(index)
            .cloned()
            .ok_or_else(|| "owned side not ready".into())
    }

    pub(crate) async fn client(&self, index: usize, app: &str) -> Result<Client, String> {
        Client::connect_to_endpoint(app, self.side(index)?.endpoint)
            .await
            .map_err(|e| e.to_string())
    }

    async fn start_swarm(
        &mut self,
        bootstrap: Vec<String>,
        seed: [u8; 32],
        account: [u8; 32],
    ) -> Result<u16, String> {
        let mut config = peeroxide::SwarmConfig::default();
        config.key_pair = Some(peeroxide::KeyPair::from_seed(seed));
        config.dht.dht.bootstrap = bootstrap;
        config.dht.dht.nodes.clear();
        config.dht.dht.host = "127.0.0.1".into();
        config.dht.dht.port = 0;
        config.dht.dht.filter_node = None;
        config.dht.dht.ephemeral = Some(false);
        config.dht.dht.firewalled = false;
        config.dht.network_watch_interval = None;
        config.local_connection = false;
        // This owner is installed synchronously before awaiting its original
        // result. A setup timeout drops only the borrowed wait, not startup.
        let task = tokio::spawn(async move {
            crate::net::start_owned_loopback_for_test(config, account).await
        });
        let index = self.startups.len();
        self.startups.push(SwarmStartupOwner {
            task_id: task.id().to_string(),
            task: Some(task),
            result: None,
        });
        self.reap_startup(index).await
    }

    async fn reap_startup(&mut self, index: usize) -> Result<u16, String> {
        if let Some(result) = &self.startups[index].result {
            return result.clone();
        }
        let joined = self.startups[index]
            .task
            .as_mut()
            .ok_or("original startup owner missing")?
            .await;
        // No await or fallible operation before a returned Swarm is retained.
        self.startups[index].task.take();
        let result = match joined {
            Ok(Ok((swarm, port))) => {
                self.swarms.push(swarm);
                Ok(port)
            }
            Ok(Err(error)) => Err(format!(
                "upstream startup error; internal cleanup unproven: {error}"
            )),
            Err(error) => Err(format!(
                "startup task join error; internal cleanup unproven: {error}"
            )),
        };
        if let Err(error) = &result {
            self.cleanup_failures
                .push(format!("startup {}: {error}", self.startups[index].task_id));
        }
        self.startups[index].result = Some(result.clone());
        result
    }

    async fn bind_server(
        &mut self,
        endpoint_path: PathBuf,
        service: CenteralService,
    ) -> Result<(), String> {
        let index = self.binds.len();
        // Record every attempted endpoint before dispatch, including a bind that
        // never returns a Server or a side before setup times out.
        self.binds.push(IpcBindOwner {
            endpoint_path: endpoint_path.clone(),
            task_id: None,
            task: None,
            result: None,
        });
        let runtime_mode = self.runtime_mode;
        let task = tokio::spawn(async move {
            if runtime_mode {
                bind_service_with_retirement_barrier(service, endpoint_path, None)
                    .await
                    .map(BoundProvider::Runtime)
            } else {
                Server::bind(endpoint_path, service)
                    .await
                    .map(|server| BoundProvider::Server(Box::new(server)))
                    .map_err(|error| error.to_string())
            }
        });
        self.binds[index].task_id = Some(task.id().to_string());
        self.binds[index].task = Some(task);
        self.reap_bind(index).await
    }

    async fn reap_bind(&mut self, index: usize) -> Result<(), String> {
        if let Some(result) = &self.binds[index].result {
            return result.clone();
        }
        let joined = self.binds[index]
            .task
            .as_mut()
            .ok_or("original IPC bind owner missing")?
            .await;
        self.binds[index].task.take();
        let result = match joined {
            Ok(Ok(BoundProvider::Runtime(runtime))) => {
                // The actual constructor owns IPC and peer tasks. Retain its
                // original retirement handle before returning to the caller.
                self.runtimes.push((index, runtime));
                Ok(())
            }
            Ok(Ok(BoundProvider::Server(server))) => {
                // Retain the late Server immediately, before any endpoint read
                // or further await. Normal run_until owns its endpoint cleanup.
                let (stop, stopped) = oneshot::channel();
                self.server_stops.push(stop);
                self.servers.push(tokio::spawn(async move {
                    server
                        .run_until(async {
                            let _ = stopped.await;
                        })
                        .await
                        .map_err(|error| error.to_string())
                }));
                Ok(())
            }
            Ok(Err(error)) => Err(format!(
                "IPC bind error; endpoint cleanup unproven: {error}"
            )),
            Err(error) => Err(format!(
                "IPC bind task join error; endpoint cleanup unproven: {error}"
            )),
        };
        if let Err(error) = &result {
            self.cleanup_failures.push(format!(
                "bind {}: {error}",
                self.binds[index].endpoint_path.display()
            ));
        }
        self.binds[index].result = Some(result.clone());
        result
    }

    pub(crate) async fn setup_relay(&mut self) -> Result<(), String> {
        self.relay_fixture = true;
        self.setup_mode(false).await
    }

    pub(crate) async fn setup_fresh_relay(
        &mut self,
        responder_shares: bool,
        stale_rankable: bool,
    ) -> Result<(), String> {
        self.fresh_relay = Some((responder_shares, stale_rankable));
        self.setup_relay().await
    }

    pub(crate) fn proof_gate(&self) -> Result<&peeroxide_dht::hyperdht::OwnedProofGate, String> {
        self.relay_gate
            .as_ref()
            .ok_or_else(|| "missing owned proof gate".into())
    }

    pub(crate) async fn setup(&mut self) -> Result<(), String> {
        self.setup_mode(false).await
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) async fn setup_with_runtimes(&mut self) -> Result<(), String> {
        self.setup_mode(true).await
    }

    async fn setup_mode(&mut self, runtime_mode: bool) -> Result<(), String> {
        if !self.startups.is_empty() || !self.swarms.is_empty() || self.shutdown_started {
            return Err("fixture setup is single-use".into());
        }
        self.runtime_mode = runtime_mode;
        let seeds: [[u8; 32]; 2] = [rand::random(), rand::random()];
        let devices: [[u8; 32]; 2] = [rand::random(), rand::random()];
        self.configuration_identities = Some((seeds, devices));
        let accounts = seeds.map(|seed| peeroxide::KeyPair::from_seed(seed).public_key);
        let bootstrap_seed: [u8; 32] = rand::random();
        let port = self
            .start_swarm(
                Vec::new(),
                bootstrap_seed,
                peeroxide::KeyPair::from_seed(bootstrap_seed).public_key,
            )
            .await?;
        let bootstrap = vec![format!("127.0.0.1:{port}")];
        let bootstrap = if self.relay_fixture {
            Vec::new()
        } else {
            bootstrap
        };
        self.start_swarm(bootstrap.clone(), devices[0], accounts[0])
            .await?;
        let destination_port = self.start_swarm(bootstrap, devices[1], accounts[1]).await?;
        for index in 0..2 {
            let peer = self.swarms[index + 1].local_public_key();
            let service = CenteralService::open(self.root.join(format!("provider-{index}")))?
                .with_network(self.swarms[index + 1].clone())
                .with_pairing_seed(Some(seeds[index]));
            self.services.push(service);
            self.services[index]
                .set_local_public_key(hex::encode(accounts[index]))
                .await?;
            self.services[index]
                .set_current_device_identity(hex::encode(peer))
                .await?;
            let endpoint_path = self.root.join(format!("ipc-{index}/endpoint.json"));
            self.bind_server(endpoint_path.clone(), self.services[index].clone())
                .await?;
            // Read only our just-written endpoint. Never serialize its bearer in
            // measurements or logs. All clients subsequently pin this exact value.
            let endpoint: Endpoint =
                serde_json::from_slice(&std::fs::read(&endpoint_path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            self.sides.push(GoodputSide {
                account_id: hex::encode(accounts[index]),
                device_id: hex::encode(peer),
                endpoint,
            });
            if !runtime_mode {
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
        let source = self.client(0, CONTROL_APP).await?;
        let destination = self.client(1, CONTROL_APP).await?;
        for client in [&source, &destination] {
            client
                .register_app("Owned goodput fixture", vec!["owned.goodput.v1".into()])
                .await
                .map_err(|e| e.to_string())?;
        }
        source
            .connect_account(
                self.sides[1].account_id.clone(),
                Some("Owned software-loopback measurement".into()),
            )
            .await
            .map_err(|e| e.to_string())?;
        if self.relay_fixture {
            let keys = devices
                .each_ref()
                .map(peeroxide_dht::noise::keypair_from_seed);
            let [a, b] = keys;
            let left = self.swarms[1].owned_fixture_handle();
            let right = self.swarms[2].owned_fixture_handle();
            let (a, b, gate) = match self.fresh_relay {
                Some((shares, stale_rankable)) => {
                    peeroxide_dht::hyperdht::owned_fresh_relay_pair(
                        a,
                        b,
                        left.dht(),
                        right.dht(),
                        shares,
                        stale_rankable,
                    )
                    .await
                }
                None => {
                    peeroxide_dht::hyperdht::owned_relay_pair(a, b, left.dht(), right.dht()).await
                }
            };
            self.relay_gate = Some(gate);
            let (accepted_a, accepted_b) = tokio::join!(
                left.admit_owned_relay(a, true),
                right.admit_owned_relay(b, false)
            );
            accepted_a.map_err(|e| e.to_string())?;
            accepted_b.map_err(|e| e.to_string())?;
        }
        // Exact endpoint of our retained peer only; this initiates transport,
        // not trust. Account approval below is an ordinary SDK operation.
        if !self.relay_fixture {
            self.swarms[1]
                .connect_peer_at(
                    self.swarms[2].local_public_key(),
                    &[format!("127.0.0.1:{destination_port}")],
                )
                .await?;
        }
        let request = loop {
            self.check_drivers()?;
            if let Some(request) = destination
                .connection_requests()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|r| r.incoming && r.public_key == self.sides[0].account_id)
            {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        destination
            .respond_to_connection(&request.id, true)
            .await
            .map_err(|e| e.to_string())?;
        loop {
            self.check_drivers()?;
            let mut ready = true;
            for index in 0..2 {
                let peer = self.swarms[2 - index].local_public_key();
                let mapped = self.services[index]
                    .peer_accounts
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&peer)
                    .cloned();
                let supported = self.services[index].tcp_v2.observed_capability(&peer);
                ready &= mapped.as_deref() == Some(self.sides[1 - index].account_id.as_str())
                    && supported.is_some_and(|(generation, yes)| {
                        yes && self.swarms[index + 1].is_current_generation(&peer, generation)
                    });
                let state = self.services[index].state.lock().await;
                ready &= state.people.iter().any(|person| {
                    person.public_key == self.sides[1 - index].account_id
                        && person.status == ConnectionStatus::Connected
                });
            }
            if ready {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn check_drivers(&self) -> Result<(), String> {
        if self.drivers.iter().any(JoinHandle::is_finished)
            || self.servers.iter().any(JoinHandle::is_finished)
            || self
                .runtimes
                .iter()
                .any(|(_, runtime)| runtime.is_ipc_finished())
        {
            Err("owned peer/IPC task ended during setup".into())
        } else {
            Ok(())
        }
    }

    pub(crate) fn owned_remaining(&self) -> Vec<String> {
        let mut result = Vec::new();
        if self.relay_gate.is_some() || self.relay_close.is_some() {
            result.push("owned relay gate and relay workers".into());
        }
        for startup in &self.startups {
            if startup.task.is_some() {
                result.push(format!("swarm-startup:{}:unjoined", startup.task_id));
            } else if let Some(Err(error)) = &startup.result {
                // Upstream Err may already have dropped private startup owners.
                // A joined wrapper task is not proof that those owners joined.
                result.push(format!(
                    "swarm-startup:{}:unproven-cleanup:{error}",
                    startup.task_id
                ));
            }
        }
        for bind in &self.binds {
            let task_id = bind.task_id.as_deref().unwrap_or("dispatch-unconfirmed");
            if bind.result.is_none() {
                result.push(format!(
                    "sdk-bind:{task_id}:{}:unjoined",
                    bind.endpoint_path.display()
                ));
            } else if let Some(Err(error)) = &bind.result {
                result.push(format!(
                    "sdk-bind:{task_id}:{}:unproven-cleanup:{error}",
                    bind.endpoint_path.display()
                ));
            }
        }
        for (index, task) in self.servers.iter().enumerate() {
            result.push(format!("sdk-server-{index}:{}:unjoined", task.id()));
        }
        for (index, task) in self.drivers.iter().enumerate() {
            result.push(format!("peer-driver-{index}:{}:unjoined", task.id()));
        }
        for (side, runtime) in &self.runtimes {
            result.push(format!(
                "provider-runtime-{side}:{}:{:?}",
                runtime.retirement_id(),
                runtime.retirement_status()
            ));
        }
        for service in &self.services {
            result.push(format!(
                "service-owner:{}",
                service.persistent_forward_instance
            ));
        }
        for swarm in &self.swarms {
            result.push(format!(
                "swarm-owner:{}",
                hex::encode(swarm.local_public_key())
            ));
        }
        for swarm in &self.closing_swarms {
            result.push(format!(
                "closing-swarm-owner:{}",
                hex::encode(swarm.local_public_key())
            ));
        }
        result
    }

    /// Call only after application engines have completed shutdown and SDK
    /// Close returned actual durable socket joins. On error owners stay retained
    /// as unresolved evidence; cancellation never consumes a JoinHandle being awaited.
    /// A partial underlying shutdown is not blindly replayed by these tests.
    pub(crate) async fn cleanup(&mut self) -> Result<(), String> {
        self.shutdown_started = true;
        // First settle every original startup owner. Do not destroy an existing
        // peer while a pending startup could still return another live Swarm.
        for index in 0..self.startups.len() {
            // Any error is cached as permanent unproven startup cleanup above.
            // Continue cleaning the successfully retained known owners.
            let _ = self.reap_startup(index).await;
        }
        // A bind can return a live Server after setup stopped waiting. Collect
        // every such result before closing known services or network peers.
        for index in 0..self.binds.len() {
            let _ = self.reap_bind(index).await; // Failed results remain explicit debt.
        }
        for service in &self.services {
            service.folder_reads.stop();
            #[cfg(all(target_os = "linux", feature = "desktop"))]
            service.folder_linux.stop();
            service.tcp_v2.stop_all();
        }
        let mut errors = Vec::new();
        for service in &self.services {
            if let Err(error) = service.folder_reads.join().await {
                errors.push(error);
            }
            #[cfg(all(target_os = "linux", feature = "desktop"))]
            if let Err(error) = service.folder_linux.join().await {
                errors.push(error);
            }
        }
        for service in &self.services {
            let report = service.tcp_v2.join_all_for_service(service).await;
            if report.has_pending() {
                errors.push(format!(
                    "TCP cleanup pending: {} sessions, {} errors",
                    report.pending_sessions.len(),
                    report.cleanup_errors.len()
                ));
            }
        }
        if !errors.is_empty() {
            self.cleanup_failures.extend(errors);
            return Err(self.cleanup_failures.join("; "));
        }
        for stop in self.server_stops.drain(..) {
            let _ = stop.send(());
        }
        while let Some(task) = self.servers.last_mut() {
            let result = task.await;
            self.servers.pop();
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    self.cleanup_failures.push(e.clone());
                    errors.push(e);
                }
                Err(e) => {
                    let message = format!("SDK server join: {e}");
                    self.cleanup_failures.push(message.clone());
                    errors.push(message);
                }
            }
        }
        // Keep both actual Provider consumers alive while normal destruction
        // lets the accept task drain its connection children and publish their
        // final Disconnected events. Keep the owned bootstrap alive until the
        // two peers finish ordinary unannouncement/destruction.
        for index in (1..self.swarms.len()).chain(0..self.swarms.len().min(1)) {
            if let Err(error) = self.swarms[index].request_orderly_shutdown_for_test().await {
                self.cleanup_failures.push(error);
                return Err(self.cleanup_failures.join("; "));
            }
        }
        // No shutdown signal is sent here. Incoming closes naturally after all
        // connection workers drain; Provider then joins its own event/replay jobs.
        while let Some(task) = self.drivers.last_mut() {
            let result = task.await;
            self.drivers.pop();
            if let Err(e) = result {
                let message = format!("peer driver join: {e}");
                self.cleanup_failures.push(message.clone());
                errors.push(message);
            }
        }
        self.peer_stops.clear(); // Receivers are already normally joined.
        // Runtime mode uses the original production task/retirement owner;
        // there are no separately spawned Server or peer-driver owners. Keep
        // it retained across cancellation until actual retirement completes.
        while let Some((_, runtime)) = self.runtimes.last() {
            runtime.clone().shutdown().await;
            self.runtimes.pop();
        }
        for bind in &self.binds {
            if bind.endpoint_path.exists() {
                let error = format!(
                    "attempted SDK endpoint {} remains after server joins",
                    bind.endpoint_path.display()
                );
                self.cleanup_failures.push(error.clone());
                errors.push(error);
            }
        }
        for service in &self.services {
            if self.runtime_mode {
                continue;
            } // Actual runtime already joined these owners.
            service.controlled.stop();
            service.controlled.join().await;
            service.relay_tasks.shutdown().await;
            service.pairing_invite_tasks.shutdown().await;
            if let Err(e) = service.backends.shutdown().await {
                self.cleanup_failures.push(e.clone());
                errors.push(e);
            }
        }
        if !errors.is_empty() {
            self.cleanup_failures.extend(errors);
            return Err(self.cleanup_failures.join("; "));
        }
        self.services.clear();
        while let Some(swarm) = self.swarms.pop() {
            match Arc::try_unwrap(swarm) {
                Ok(swarm) => self.closing_swarms.push(swarm),
                Err(swarm) => {
                    self.swarms.push(swarm);
                    errors.push("owned swarm still referenced after service joins".into());
                    break;
                }
            }
        }
        while let Some(swarm) = self.closing_swarms.last_mut() {
            // Ownership stays in this fixture across cancellation. Remove only
            // after the original normal shutdown future reports completion.
            match swarm.shutdown_owned_orderly_for_test().await {
                Ok(()) => {
                    self.closing_swarms.pop();
                }
                Err(e) => {
                    errors.push(e);
                    break;
                }
            }
        }
        {
            if let Some(gate) = self.relay_gate.take() {
                self.relay_close = Some(tokio::spawn(gate.close()));
            }
            if let Some(close) = self.relay_close.as_mut() {
                if let Err(error) = close.await {
                    errors.push(format!("relay fixture close failed: {error}"));
                }
                self.relay_close = None;
            }
        }
        self.cleanup_failures.extend(errors);
        if self.cleanup_failures.is_empty() {
            Ok(())
        } else {
            Err(self.cleanup_failures.join("; "))
        }
    }
}

#[path = "loopback_goodput_tcp.rs"]
mod tcp;

#[path = "loopback_goodput_reopen.rs"]
mod configuration_reopen;

#[cfg(all(feature = "mesh-core", any(target_os = "linux", target_os = "android")))]
#[path = "mesh_paired_fixture.rs"]
pub(crate) mod paired_fixture;

#[path = "file_chunk_boundary_tests.rs"]
mod file_chunk_boundary_tests;

#[cfg(test)]
mod startup_owner_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_startup_wait_retains_original_job_and_error_cleanup_debt() {
        let mut fixture = OwnedGoodputPair::new().unwrap();
        let (release, blocked) = oneshot::channel();
        let task = tokio::spawn(async {
            blocked
                .await
                .map_err(|_| "synthetic startup release lost".to_string())?;
            Err("synthetic upstream startup error".to_string())
        });
        let original = task.id().to_string();
        fixture.startups.push(SwarmStartupOwner {
            task_id: original.clone(),
            task: Some(task),
            result: None,
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(1), fixture.reap_startup(0))
                .await
                .is_err()
        );
        assert!(fixture.startups[0].task.is_some());
        assert!(fixture.startups[0].result.is_none());
        assert!(
            fixture
                .owned_remaining()
                .iter()
                .any(|owner| owner == &format!("swarm-startup:{original}:unjoined"))
        );
        release.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), fixture.reap_startup(0))
                .await
                .unwrap()
                .is_err()
        );
        assert!(fixture.startups[0].task.is_none());
        let cached = fixture.startups[0].result.clone();
        assert!(fixture.reap_startup(0).await.is_err());
        assert_eq!(fixture.startups[0].result, cached);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), fixture.cleanup())
                .await
                .unwrap()
                .is_err()
        );
        assert!(fixture.owned_remaining().iter().any(|owner| owner.contains(&format!("swarm-startup:{original}:unproven-cleanup:"))));
    }

    #[tokio::test]
    async fn startup_join_failure_remains_unproven_even_after_wrapper_join() {
        let mut fixture = OwnedGoodputPair::new().unwrap();
        let task = tokio::spawn(async {
            panic!("synthetic owned startup panic");
        });
        fixture.startups.push(SwarmStartupOwner {
            task_id: task.id().to_string(),
            task: Some(task),
            result: None,
        });
        assert!(fixture.reap_startup(0).await.is_err());
        assert!(fixture.startups[0].task.is_none());
        assert!(
            fixture
                .owned_remaining()
                .iter()
                .any(|owner| owner.contains(":unproven-cleanup:"))
        );
        assert!(!fixture.cleanup_failures.is_empty());
    }
}

#[cfg(test)]
mod bind_owner_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_bind_wait_retains_attempted_endpoint_and_late_error_debt() {
        let mut fixture = OwnedGoodputPair::new().unwrap();
        let endpoint_path = fixture.root().join("synthetic-attempted-endpoint.json");
        let written = endpoint_path.clone();
        let (release, blocked) = oneshot::channel();
        // State-level ownership fixture, not an SDK bind/rename implementation.
        // Models a late task result with an artifact even though no side exists.
        let task = tokio::spawn(async {
            blocked
                .await
                .map_err(|_| "synthetic bind release lost".to_string())?;
            std::fs::write(written, b"owned synthetic endpoint artifact")
                .map_err(|error| error.to_string())?;
            Err("synthetic bind error after artifact write".to_string())
        });
        let task_id = task.id().to_string();
        fixture.binds.push(IpcBindOwner {
            endpoint_path: endpoint_path.clone(),
            task_id: Some(task_id.clone()),
            task: Some(task),
            result: None,
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(1), fixture.reap_bind(0))
                .await
                .is_err()
        );
        assert!(fixture.binds[0].task.is_some());
        assert!(fixture.sides.is_empty());
        release.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), fixture.cleanup())
                .await
                .unwrap()
                .is_err()
        );
        assert!(fixture.binds[0].task.is_none());
        assert!(endpoint_path.exists());
        assert!(
            fixture
                .cleanup_failures
                .iter()
                .any(|error| error.contains("attempted SDK endpoint"))
        );
        assert!(
            fixture
                .owned_remaining()
                .iter()
                .any(|owner| owner.contains(&task_id) && owner.contains(":unproven-cleanup:"))
        );
    }

    #[tokio::test]
    async fn bind_task_failure_remains_unproven_with_no_returned_side_or_endpoint() {
        let mut fixture = OwnedGoodputPair::new().unwrap();
        let endpoint_path = fixture.root().join("not-returned-endpoint.json");
        let task = tokio::spawn(async {
            panic!("synthetic owned bind task panic");
        });
        fixture.binds.push(IpcBindOwner {
            endpoint_path,
            task_id: Some(task.id().to_string()),
            task: Some(task),
            result: None,
        });
        assert!(fixture.reap_bind(0).await.is_err());
        let original = fixture.binds[0].result.clone();
        assert!(fixture.reap_bind(0).await.is_err());
        assert_eq!(fixture.binds[0].result, original);
        assert!(fixture.sides.is_empty());
        assert!(fixture.owned_remaining().iter().any(|owner| owner.starts_with("sdk-bind:") && owner.contains(":unproven-cleanup:")));
    }
}

mod vpn_host_availability_tests {
    use super::*;
    use centeral_sdk::vpn::{HostAvailability, HostAvailabilityObservation};
    use std::future::Future;

    const APP: &str = "com.smallthingz.centeral.network.qa";

    async fn generation(client: &Client, remote: &GoodputSide) -> Result<u64, String> {
        let rows = client
            .connection_metrics()
            .await
            .map_err(|e| e.to_string())?;
        let mut exact = rows.iter().filter(|row| {
            row.account_public_key == remote.account_id && row.device_id == remote.device_id
        });
        let value = exact
            .next()
            .ok_or("owned peer has no current transport")?
            .generation;
        if exact.next().is_some() {
            return Err("owned peer has ambiguous transport generations".into());
        }
        Ok(value)
    }

    async fn report(
        client: &Client,
        local: &GoodputSide,
        remote: &GoodputSide,
        expected_generation: u64,
        expected: HostAvailability,
    ) -> Result<HostAvailabilityObservation, String> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if generation(client, remote).await? != expected_generation {
                    return Err("original authenticated connection changed".into());
                }
                let observed = client
                    .observe_vpn_host_availability(
                        &local.account_id,
                        &local.device_id,
                        remote.account_id.clone(),
                        remote.device_id.clone(),
                    )
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or("original peer is no longer observable")?;
                if observed.generation != expected_generation
                    || generation(client, remote).await? != expected_generation
                {
                    return Err("status was not bound to the original live generation".into());
                }
                // A positive lifetime distinguishes an actual authenticated Unknown
                // report from the initial empty pending observation.
                if observed.availability == expected && observed.valid_for_millis > 0 {
                    if observed.valid_for_millis > 2_000 {
                        return Err("remote report exceeds the bounded advisory lifetime".into());
                    }
                    return Ok(observed);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| format!("did not receive expected authenticated {expected:?} report"))?
    }

    async fn exercise(
        fixture: &mut OwnedGoodputPair,
        observed: &mut Vec<HostAvailabilityObservation>,
    ) -> Result<(), String> {
        fixture.setup().await?;
        let observer = fixture.client(0, APP).await?;
        let host = fixture.client(1, APP).await?;
        let local = fixture.side(0)?;
        let remote = fixture.side(1)?;
        for client in [&observer, &host] {
            client
                .register_app(
                    "Owned Internet status test",
                    vec![centeral_sdk::vpn::PROTOCOL.into()],
                )
                .await
                .map_err(|e| e.to_string())?;
        }
        let expected_generation = generation(&observer, &remote).await?;
        observed.push(
            report(
                &observer,
                &local,
                &remote,
                expected_generation,
                HostAvailability::Unknown,
            )
            .await?,
        );
        host.set_vpn_host_availability(&remote.account_id, &remote.device_id, true)
            .await
            .map_err(|e| e.to_string())?;
        observed.push(
            report(
                &observer,
                &local,
                &remote,
                expected_generation,
                HostAvailability::Accepting,
            )
            .await?,
        );
        host.set_vpn_host_availability(&remote.account_id, &remote.device_id, false)
            .await
            .map_err(|e| e.to_string())?;
        observed.push(
            report(
                &observer,
                &local,
                &remote,
                expected_generation,
                HostAvailability::NotAccepting,
            )
            .await?,
        );
        // Same-millisecond on cannot undo off. A genuinely later request can.
        tokio::time::sleep(Duration::from_millis(2)).await;
        host.set_vpn_host_availability(&remote.account_id, &remote.device_id, true)
            .await
            .map_err(|e| e.to_string())?;
        observed.push(
            report(
                &observer,
                &local,
                &remote,
                expected_generation,
                HostAvailability::Accepting,
            )
            .await?,
        );
        // Stop heartbeats without closing transport or fabricating cache state.
        // This proves expiry, not loss of a withdrawal packet or remote Stop ACK.
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        observed.push(
            report(
                &observer,
                &local,
                &remote,
                expected_generation,
                HostAvailability::Unknown,
            )
            .await?,
        );
        if generation(&observer, &remote).await? != expected_generation {
            return Err("peer disconnected during heartbeat expiry".into());
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "owned encrypted-loopback Internet status exchange; coordinator dispatch only"]
    async fn sdk_host_status_roundtrip_withdrawal_and_expiry_keep_exact_live_peer() {
        let mut fixture = OwnedGoodputPair::new().expect("create retained owned fixture");
        let root = fixture.root().to_path_buf();
        eprintln!("owned Internet status fixture: {}", root.display());
        let mut observed = Vec::new();
        let exercise = {
            let future = exercise(&mut fixture, &mut observed);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(value) => value,
                    Err(_) => std::task::Poll::Ready(Err(
                        "Internet status fixture panicked; owners retained".into(),
                    )),
                }
            });
            tokio::time::timeout(Duration::from_secs(120), guarded).await
        };
        let cleanup = tokio::time::timeout(Duration::from_secs(60), fixture.cleanup()).await;
        let remaining = fixture.owned_remaining();
        let passed =
            matches!(exercise, Ok(Ok(()))) && matches!(cleanup, Ok(Ok(()))) && remaining.is_empty();
        let receipt = serde_json::json!({
            "passed": passed, "exercise": format!("{exercise:?}"), "cleanup": format!("{cleanup:?}"),
            "observations": observed, "owned_remaining": remaining,
            "scope": "Pinned SDK IPC and authenticated encrypted peer status exchange; actual withdrawal and heartbeat expiry on the same live connection",
            "lost_withdrawal_delivery_qualified": false, "native_routes": false, "physical_lan": false,
        });
        let path = root.join("vpn-host-availability-result.json");
        let saved = serde_json::to_vec_pretty(&receipt)
            .map_err(|e| e.to_string())
            .and_then(|bytes| std::fs::write(&path, bytes).map_err(|e| e.to_string()));
        if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
            std::mem::forget(fixture);
        }
        assert!(
            passed && saved.is_ok(),
            "owned Internet status fixture {}: {receipt}; receipt write: {saved:?}",
            path.display()
        );
    }
}

#[path = "owned_late_lan_tests.rs"]
mod owned_late_lan_tests;
