//! Isolated qualification worker. Test-only, never part of the application API.
use super::*;
use centeral_sdk::{Client, protocol::Request};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
#[ignore = "requires the isolated network qualification orchestrator"]
fn namespace_peer() {
    let _ = tracing::subscriber::set_global_default(QaLog);
    let config_path = std::env::var("CENTERAL_QA_CONFIG").expect("QA config required");
    let cfg: Value = serde_json::from_slice(&std::fs::read(config_path).unwrap()).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let seed: [u8; 32] = hex::decode(cfg["seed"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let identity = peeroxide::KeyPair::from_seed(seed);
    let device_public = identity.public_key;
    // Qualification fixtures may model linked devices without making pairing
    // itself part of this routing test. Defaults preserve the original worker.
    let account_seed: [u8; 32] = cfg["account_seed"]
        .as_str()
        .map(|encoded| hex::decode(encoded).unwrap().try_into().unwrap())
        .unwrap_or(seed);
    let public = peeroxide::KeyPair::from_seed(account_seed).public_key;
    let mut config = SwarmConfig::default();
    config.key_pair = Some(identity);
    config.dht.dht.bootstrap = cfg["bootstrap"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    config.dht.dht.port = cfg["port"].as_u64().unwrap_or(0) as u16;
    config.dht.dht.host = cfg["host"].as_str().unwrap_or("0.0.0.0").into();
    config.dht.dht.filter_node = None;
    config.local_connection = false;
    config.dht.dht.ephemeral = Some(cfg["ephemeral"].as_bool().unwrap_or(true));
    config.dht.dht.firewalled = cfg["ephemeral"].as_bool().unwrap_or(true);
    config.dht.network_watch_interval = Some(std::time::Duration::from_secs(1));
    if let Some(key) = cfg["relay_key"].as_str() {
        let relay_key = hex::decode(key).unwrap().try_into().unwrap();
        config.relay_through = Some(relay_key);
        if cfg["force_relay"].as_bool().unwrap_or(false) {
            config.relay_through_policy = Some(Arc::new(move |_, _| Some(relay_key)));
        }
        config.relay_address = Some(cfg["relay_address"].as_str().unwrap().parse().unwrap());
    }
    let swarm = rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(45),
            start_with_config(config, public),
        )
        .await
    });
    let swarm = swarm
        .expect("swarm bootstrap timeout")
        .expect("swarm bootstrap failed");
    let base = std::path::PathBuf::from(cfg["data"].as_str().unwrap());
    std::fs::create_dir_all(&base).unwrap();
    let endpoint = base.join("endpoint.json");
    if let Some(device_seeds) = cfg["fixture_device_seeds"].as_array() {
        let devices = device_seeds
            .iter()
            .enumerate()
            .map(|(index, encoded)| {
                let seed = hex::decode(encoded.as_str().unwrap())
                    .unwrap()
                    .try_into()
                    .unwrap();
                centeral_sdk::protocol::DeviceRecord {
                    id: hex::encode(peeroxide::KeyPair::from_seed(seed).public_key),
                    name: format!("Owned QA device {index}"),
                    platform: "qualification".into(),
                    added_at: 1,
                    last_seen_at: 1,
                    current: false,
                    revoked: false,
                }
            })
            .collect();
        crate::service::import_paired_devices(
            &base.join("state"),
            &account_seed,
            hex::encode(device_public),
            "Owned QA device".into(),
            "qualification".into(),
            devices,
        )
        .unwrap();
    }
    let provider = rt
        .block_on(crate::service::start_with_pairing_identity_at(
            base.join("state"),
            Some(swarm.clone()),
            Some(hex::encode(public)),
            Some(account_seed),
            &endpoint,
        ))
        .unwrap();
    let client = rt
        .block_on(Client::connect_to("com.centeral.qa", &endpoint))
        .unwrap();
    let tcp = rt
        .block_on(tokio::net::TcpListener::bind((
            "127.0.0.1",
            cfg["tcp_port"].as_u64().unwrap_or(0) as u16,
        )))
        .unwrap();
    let tcp_port = tcp.local_addr().unwrap().port();
    let tcp_prefix = if cfg["tcp_identity_prefix"].as_bool().unwrap_or(false) {
        format!("centeral-qa-device:{}\n", hex::encode(device_public))
    } else {
        String::new()
    };
    let udp = rt
        .block_on(tokio::net::UdpSocket::bind("127.0.0.1:0"))
        .unwrap();
    let udp_port = udp.local_addr().unwrap().port();
    let echoes = rt.block_on(async { EchoTasks::start(tcp, udp, tcp_prefix) });
    println!(
        "QA {}",
        json!({"ready":true,"key":hex::encode(public),"device_id":hex::encode(device_public),"tcp_port":tcp_port,"udp_port":udp_port,"dht_port":rt.block_on(swarm.handle.dht().local_port()).unwrap()})
    );
    std::io::stdout().flush().unwrap();
    let mut jobs = PayloadJobs::default();
    for line in std::io::stdin().lock().lines() {
        let command: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if command["action"] == "stop" {
            break;
        }
        let result: Result<Value,String> = rt.block_on(async {
            match command["action"].as_str().unwrap() {
                "request" => { let request: Request=serde_json::from_value(command["request"].clone()).map_err(|e|e.to_string())?; let response=client.request(request).await.map_err(|e|e.to_string())?; if let centeral_sdk::protocol::Response::Error { code, message } = response { Err(format!("{code}: {message}")) } else { serde_json::to_value(response).map_err(|e|e.to_string()) } },
                "status" => {
                    let records = swarm.connections.lock().unwrap().iter().map(|(key, entry)| json!({"key":hex::encode(key),"generation":entry.generation,"closing":entry.stop.is_none(),"queued":entry.sender.max_capacity()-entry.sender.capacity()})).collect::<Vec<_>>();
                    let routes = swarm.handle.connections().snapshot().await.map_err(|e|e.to_string())?.iter().map(|c|json!({"key":hex::encode(c.public_key),"connected":c.connected(),"remote":c.remote_addr().map(|a|a.to_string())})).collect::<Vec<_>>();
                    let peers = swarm.handle.peers().snapshot().await.map_err(|e|e.to_string())?;
                    let peer_details = peers.iter().map(|p| json!({
                        "key":hex::encode(p.public_key),
                        "attempts":p.attempts,
                        "priority":format!("{:?}", p.priority),
                        "queued":p.queued,
                        "connecting":p.connecting,
                        "client":p.client,
                        "proven":p.proven,
                        "explicit":p.explicit,
                        "waiting":p.is_waiting(),
                        "force_relaying":p.force_relaying,
                    })).collect::<Vec<_>>();
                    Ok(json!({"peers":swarm.connected_keys().iter().map(hex::encode).collect::<Vec<_>>(),"connections":records,"routes":routes,"tracked":peers.len(),"peer_details":peer_details,"forced":peers.iter().filter(|p|p.force_relaying).count(),"tasks":tokio::runtime::Handle::current().metrics().num_alive_tasks(),"fds":std::fs::read_dir("/proc/self/fd").map(|d|d.count()).ok()}))
                },
                "suspend" => swarm.handle.suspend().await.map(|_|json!(true)).map_err(|e|e.to_string()),
                "resume" => swarm.handle.resume().await.map(|_|json!(true)).map_err(|e|e.to_string()),
                "file_put" => { let bytes=vec![command["tag"].as_u64().unwrap() as u8;command["size"].as_u64().unwrap() as usize]; client.file_put("drive",command["path"].as_str().unwrap(),bytes).await.map(|_|json!(true)).map_err(|e|e.to_string()) },
                "file_check" => { let bytes=client.file_get("drive",command["path"].as_str().unwrap()).await.map_err(|e|e.to_string())?; Ok(json!(bytes.is_some_and(|bytes|bytes.len()==command["size"].as_u64().unwrap() as usize && bytes.iter().all(|&b|b==command["tag"].as_u64().unwrap() as u8)))) },
                "tcp_roundtrip" => tcp_roundtrip(&command).await,
                "tcp_start" => {
                    let id = command["id"].as_str().unwrap().to_owned();
                    if jobs.active.contains_key(&id) { return Err("duplicate job".into()); }
                    let command = command.clone();
                    jobs.active.insert(id, OwnedTask::new(tokio::spawn(async move { tcp_roundtrip(&command).await })));
                    Ok(json!(true))
                },
                "tcp_pending" => Ok(json!(jobs.active.get(command["id"].as_str().unwrap()).is_some_and(|job| !job.handle.is_finished()))),
                "tcp_finish" => {
                    jobs.finish(command["id"].as_str().unwrap()).await
                },
                _ => Err("unknown QA action".into())
            }
        });
        println!(
            "QA {}",
            match result {
                Ok(value) => json!({"ok":value}),
                Err(error) => json!({"error":error}),
            }
        );
        std::io::stdout().flush().unwrap();
    }
    drop(client);
    let mut cleanup = WorkerCleanup {
        swarm,
        provider: Some(provider),
        jobs,
        echoes,
    };
    let completion = rt
        .block_on(cleanup.shutdown())
        .expect("owned qualification cleanup failed");
    println!("QA {}", completion);
    std::io::stdout().flush().unwrap();
}

// These owners stay outside cleanup futures. Cancelling a waiter never drops
// an original task or converts an earlier panic/error into a completion receipt.
struct OwnedTask<T> {
    handle: tokio::task::JoinHandle<Result<T, String>>,
    result: Option<Result<T, String>>,
}

impl<T: Clone> OwnedTask<T> {
    fn new(handle: tokio::task::JoinHandle<Result<T, String>>) -> Self {
        Self {
            handle,
            result: None,
        }
    }

    async fn join(&mut self) -> Result<T, String> {
        if self.result.is_none() {
            let result = (&mut self.handle)
                .await
                .map_err(|error| format!("owned fixture task failed: {error}"))
                .and_then(|result| result);
            // No await between the real join and caching its result.
            self.result = Some(result);
        }
        self.result
            .as_ref()
            .expect("joined result retained")
            .clone()
    }
}

#[derive(Default)]
struct PayloadJobs {
    active: std::collections::HashMap<String, OwnedTask<Value>>,
    first_failure: Option<String>,
}

impl PayloadJobs {
    async fn finish(&mut self, id: &str) -> Result<Value, String> {
        let task = self.active.get_mut(id).ok_or("unknown job")?;
        let result = task.join().await;
        // No await between the actual join, failure latch and removal. A
        // cancelled waiter retains the original active task; completed handles
        // need not accumulate when later cases reuse this logical job id.
        if let Err(error) = &result {
            self.first_failure.get_or_insert_with(|| error.clone());
        }
        drop(self.active.remove(id).expect("original joined job"));
        result
    }

    async fn join_all(&mut self) -> Result<(), String> {
        for task in self.active.values_mut() {
            if let Err(error) = task.join().await {
                self.first_failure.get_or_insert(error);
            }
        }
        self.first_failure.clone().map_or(Ok(()), Err)
    }
}

async fn fixture_stopped(mut stopped: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *stopped.borrow_and_update() {
            return;
        }
        if stopped.changed().await.is_err() {
            return;
        }
    }
}

struct EchoTasks {
    stop: tokio::sync::watch::Sender<bool>,
    tcp: OwnedTask<()>,
    udp: OwnedTask<()>,
}

// The current matrix opens at most a few echo streams concurrently. Bound the
// private fixture even if a later scenario opens more; this is not a product cap.
const MAX_ECHO_CONNECTIONS: usize = 32;

impl EchoTasks {
    fn start(tcp: tokio::net::TcpListener, udp: tokio::net::UdpSocket, prefix: String) -> Self {
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let tcp_stopped = stopped.clone();
        let tcp_stop = stop.clone();
        let tcp = OwnedTask::new(tokio::spawn(async move {
            let mut children: tokio::task::JoinSet<Result<(), String>> =
                tokio::task::JoinSet::new();
            let mut errors = Vec::new();
            loop {
                tokio::select! {
                    biased;
                    () = fixture_stopped(tcp_stopped.clone()) => break,
                    // Reap completed children before admitting another socket:
                    // an always-ready accept queue cannot starve their joins.
                    Some(result) = children.join_next(), if !children.is_empty() => {
                        if let Err(error) = result.map_err(|error| error.to_string()).and_then(|result| result) {
                            errors.push(error);
                        }
                    }
                    accepted = tcp.accept(), if children.len() < MAX_ECHO_CONNECTIONS => {
                        let (socket, _) = match accepted {
                            Ok(accepted) => accepted,
                            Err(error) => {
                                errors.push(error.to_string());
                                tcp_stop.send_replace(true);
                                break;
                            }
                        };
                        let prefix = prefix.clone();
                        let stopped = tcp_stopped.clone();
                        children.spawn(async move {
                            let (mut reader, mut writer) = socket.into_split();
                            tokio::select! {
                                biased;
                                // Explicit owned-fixture stop is expected; it
                                // closes the socket and still returns via join.
                                () = fixture_stopped(stopped) => Ok(()),
                                result = async {
                                    writer.write_all(prefix.as_bytes()).await?;
                                    tokio::io::copy(&mut reader, &mut writer).await?;
                                    Ok::<(), std::io::Error>(())
                                // Every matrix payload case is positive. No
                                // reset/broken-pipe exception is assumed from
                                // merely being in an outage/restart topology.
                                } => result.map_err(|error| format!("TCP echo I/O ({:?}): {error}", error.kind())),
                            }
                        });
                    }
                }
            }
            // Stop closes these fixture sockets cooperatively. JoinSet::shutdown
            // would abort children and is deliberately not a success path.
            while let Some(result) = children.join_next().await {
                if let Err(error) = result
                    .map_err(|error| error.to_string())
                    .and_then(|result| result)
                {
                    errors.push(error);
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        }));
        let udp = OwnedTask::new(tokio::spawn(async move {
            // Stop owns the whole fixture operation, including a pending send.
            // Observing stop only around recv_from could strand its actual join.
            tokio::select! {
                biased;
                () = fixture_stopped(stopped) => Ok(()),
                result = async {
                    let mut bytes = vec![0; 65536];
                    loop {
                        let (size, address) = udp.recv_from(&mut bytes).await
                            .map_err(|error| error.to_string())?;
                        udp.send_to(&bytes[..size], address).await
                            .map_err(|error| error.to_string())?;
                    }
                } => result,
            }
        }));
        Self { stop, tcp, udp }
    }

    async fn shutdown(&mut self) -> Result<(), String> {
        self.stop.send_replace(true);
        let tcp = self.tcp.join().await;
        let udp = self.udp.join().await;
        let errors = [tcp, udp]
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

async fn retire_provider(provider: &mut Option<crate::service::ServiceRuntime>) {
    if let Some(runtime) = provider.as_ref() {
        // shutdown consumes a handle. Retain the original across cancellation;
        // the existing retirement supervisor owns cleanup and its real join.
        runtime.clone().shutdown().await;
    }
    // The retained ServiceRuntimeTasks contain service/network Arcs. Drop them
    // only after retirement, before requesting exclusive access to the Swarm.
    drop(provider.take());
}

struct WorkerCleanup {
    swarm: Arc<Swarm>,
    provider: Option<crate::service::ServiceRuntime>,
    jobs: PayloadJobs,
    echoes: EchoTasks,
}

impl WorkerCleanup {
    async fn shutdown(&mut self) -> Result<Value, String> {
        // Payload tasks must finish before stopping their echo destinations.
        // Still retire independent owners if a completed payload/echo failed.
        let payloads = self.jobs.join_all().await;
        let echoes = self.echoes.shutdown().await;
        // The real Provider must keep consuming accepted frames and final
        // Disconnected events until ordinary network destruction is ready.
        self.swarm.prepare_qualification_shutdown().await?;
        retire_provider(&mut self.provider).await;
        let exclusive = Arc::get_mut(&mut self.swarm).ok_or(
            "qualification Swarm retains another strong or weak owner after Provider retirement",
        )?;
        exclusive.join_qualification_shutdown().await?;
        let errors = [payloads, echoes]
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        Ok(
            json!({"complete":true,"payload_jobs_joined":true,"echo_tasks_joined":true,
            "provider_retired":true,"network_tasks_joined":true}),
        )
    }
}

struct QaLog;
impl tracing::Subscriber for QaLog {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        *m.level()
            <= if m.target().starts_with("libudx") {
                tracing::Level::WARN
            } else {
                tracing::Level::DEBUG
            }
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        let mut v = Fields(String::new());
        e.record(&mut v);
        eprintln!("TRACE {} {}", e.metadata().target(), v.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
struct Fields(String);
impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={:?} ", f.name(), v);
    }
}

async fn tcp_roundtrip(command: &Value) -> Result<Value, String> {
    use sha2::{Digest, Sha256};
    let port = command["port"].as_u64().unwrap() as u16;
    let size = command["size"].as_u64().unwrap() as usize;
    let tag = command["tag"].as_u64().unwrap_or(71) as usize;
    let paced = command["paced"].as_bool().unwrap_or(false);
    let expected = (0..size)
        .map(|i| ((i.wrapping_mul(131) ^ (i >> 8) ^ tag) & 255) as u8)
        .collect::<Vec<_>>();
    let socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let (mut reader, mut writer) = socket.into_split();
    let mut received = vec![0; size];
    let transfer = async {
        let prefix = command["expect_prefix"].as_str().unwrap_or("");
        let mut received_prefix = vec![0; prefix.len()];
        reader
            .read_exact(&mut received_prefix)
            .await
            .map_err(|e| e.to_string())?;
        if received_prefix != prefix.as_bytes() {
            return Err("TCP destination identity marker mismatch".into());
        }
        let send = async {
            for chunk in expected.chunks(16 * 1024) {
                writer.write_all(chunk).await?;
                if paced {
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
            }
            Ok::<(), std::io::Error>(())
        };
        let (send, receive) = tokio::join!(send, reader.read_exact(&mut received));
        send.map_err(|e| e.to_string())?;
        receive.map_err(|e| e.to_string())?;
        if received != expected {
            return Err("TCP payload integrity mismatch".into());
        }
        Ok(
            json!({"bytes":size,"sha256":hex::encode(Sha256::digest(&received)),"verified_prefix":prefix}),
        )
    };
    tokio::time::timeout(std::time::Duration::from_secs(100), transfer)
        .await
        .map_err(|_| "TCP transfer timeout".to_owned())?
}

#[path = "qualification_worker_tests.rs"]
mod completion_tests;
