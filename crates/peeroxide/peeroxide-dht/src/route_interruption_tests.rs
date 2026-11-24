//! Owned loopback characterization; no interface selection, physical LAN or repair claim.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, oneshot};

const STEP: Duration = Duration::from_secs(10);
struct Node {
    handle: HyperDhtHandle,
    task: JoinHandle<Result<(), HyperDhtError>>,
}
struct Forwarder {
    address: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
    joined: bool,
}
impl Forwarder {
    async fn start(target: SocketAddr) -> std::io::Result<Self> {
        let socket = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let address = socket.local_addr()?;
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut client = None;
            let mut buffer = vec![0; 65536];
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => return Ok(()),
                    received = socket.recv_from(&mut buffer) => {
                        let (length, from) = received?;
                        if from == target {
                            if let Some(client) = client {
                                socket.send_to(&buffer[..length], client).await?;
                            }
                        } else {
                            if client.is_some_and(|known| known != from) {
                                return Err(std::io::Error::other("unexpected fixture sender"));
                            }
                            client = Some(from);
                            socket.send_to(&buffer[..length], target).await?;
                        }
                    }
                }
            }
        });
        Ok(Self {
            address,
            stop: Some(stop),
            task,
            joined: false,
        })
    }
    async fn close(&mut self) -> Result<(), String> {
        if self.joined {
            return Ok(());
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let result = tokio::time::timeout(STEP, &mut self.task)
            .await
            .map_err(|_| "forwarder close timed out; original task retained".to_owned())?;
        self.joined = true;
        result
            .map_err(|e| format!("forwarder task: {e}"))?
            .map_err(|e| format!("forwarder I/O: {e}"))
    }
}
struct Fixture {
    runtime: UdxRuntime,
    nodes: Vec<Node>,
    servers: Vec<HyperDhtServer>,
    controls: Arc<Mutex<Vec<libudx::UdxStreamControl>>>,
    forwarder: Option<Forwarder>,
}
impl Fixture {
    async fn node(&mut self, seed: u8) -> Result<HyperDhtHandle, String> {
        let mut config = HyperDhtConfig::isolated();
        config.dht.host = "127.0.0.1".into();
        config.dht.ephemeral = Some(true);
        config.network_watch_interval = None;
        config.seed = Some([seed; 32]);
        if !config.dht.bootstrap.is_empty() {
            return Err("unexpected bootstrap".into());
        }
        let (task, handle, events) = spawn(&self.runtime, config)
            .await
            .map_err(|e| e.to_string())?;
        drop(events);
        self.nodes.push(Node {
            handle: handle.clone(),
            task,
        });
        Ok(handle)
    }
    fn retain(&self, connection: &PeerConnection) {
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(connection.transport_control());
    }
    async fn cleanup(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        if let Some(forwarder) = &mut self.forwarder {
            if let Err(error) = forwarder.close().await {
                errors.push(error);
            }
        }
        let controls = self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for control in &controls {
            control.destroy();
        }
        for control in &controls {
            if tokio::time::timeout(STEP, control.closed()).await.is_err() {
                errors.push("owned UDX control did not close".into());
            }
        }
        for server in &self.servers {
            match tokio::time::timeout(STEP, server.close()).await {
                Ok(Ok(())) => {}
                outcome => errors.push(format!("owned server close: {outcome:?}")),
            }
        }
        for node in &mut self.nodes {
            match tokio::time::timeout(STEP, node.handle.destroy()).await {
                Ok(Ok(())) => {}
                outcome => errors.push(format!("owned DHT destroy: {outcome:?}")),
            }
            match tokio::time::timeout(STEP, &mut node.task).await {
                Ok(Ok(Ok(()))) => {}
                outcome => errors.push(format!("owned DHT task join: {outcome:?}")),
            }
        }
        errors
    }
}
struct Route {
    transport: ConnectResult,
    preferred: bool,
    dropped: Arc<AtomicUsize>,
}
impl Drop for Route {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
fn capturing_factory(controls: Arc<Mutex<Vec<libudx::UdxStreamControl>>>) -> SecretStreamFactory {
    Arc::new(move |raw, params| {
        controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(raw.control());
        Box::pin(async move {
            Ok(SecretStream::from_session(
                params.is_initiator,
                raw,
                params.tx,
                params.rx,
                params.handshake_hash,
                params.remote_public_key,
            )
            .await?)
        })
    })
}
async fn exercise(fixture: &mut Fixture) -> Result<(), String> {
    let server_dht = fixture.node(0xd1).await?;
    let client_dht = fixture.node(0xd2).await?;
    let identity = KeyPair::from_seed([0xd3; 32]);
    let client_key = client_dht.default_key_pair().clone();
    fixture
        .servers
        .push(server_dht.create_server(HyperDhtServerOptions {
            create_secret_stream: Some(capturing_factory(fixture.controls.clone())),
            ..HyperDhtServerOptions::default()
        }));
    let server = &fixture.servers[0];
    server
        .listen_with_key_pair(identity.clone())
        .await
        .map_err(|e| e.to_string())?;
    let address = server.address().ok_or("missing owned server address")?;
    let ordinary = SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), address.port);
    let relay = Ipv4Peer {
        host: ordinary.ip().to_string(),
        port: ordinary.port(),
    };
    let baseline_options = ConnectOpts {
        create_secret_stream: Some(capturing_factory(fixture.controls.clone())),
        ..ConnectOpts::default()
    };
    // A separate real encrypted session proves the ordinary endpoint is viable.
    // It does not prove that a session with uncertain delivery can be reused.
    let (outgoing, incoming) = tokio::join!(
        client_dht.connect_through_node(
            &client_key,
            &identity.public_key,
            &relay,
            &fixture.runtime,
            &baseline_options,
            None
        ),
        server.accept(),
    );
    let mut outgoing = outgoing.map_err(|e| e.to_string())?;
    fixture.retain(&outgoing);
    let mut incoming =
        incoming.ok_or("owned server closed before encrypted baseline acceptance")?;
    fixture.retain(&incoming);
    if outgoing.remote_public_key != identity.public_key
        || incoming.remote_public_key != client_key.public_key
    {
        return Err("ordinary encrypted peer identity mismatch".into());
    }
    outgoing
        .stream
        .write(b"owned ordinary request")
        .await
        .map_err(|e| e.to_string())?;
    if incoming
        .stream
        .read()
        .await
        .map_err(|e| e.to_string())?
        .as_deref()
        != Some(b"owned ordinary request".as_slice())
    {
        return Err("ordinary encrypted request mismatch".into());
    }
    incoming
        .stream
        .write(b"owned ordinary reply")
        .await
        .map_err(|e| e.to_string())?;
    if outgoing
        .stream
        .read()
        .await
        .map_err(|e| e.to_string())?
        .as_deref()
        != Some(b"owned ordinary reply".as_slice())
    {
        return Err("ordinary encrypted reply mismatch".into());
    }
    outgoing.transport_control().destroy();
    incoming.transport_control().destroy();
    outgoing.transport_control().closed().await;
    incoming.transport_control().closed().await;
    drop(outgoing);
    drop(incoming);
    let attempt = client_dht
        .handshake_through_node(
            &client_key,
            &identity.public_key,
            &relay,
            &ConnectOpts::default(),
            None,
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    if attempt.noise.remote_public_key != identity.public_key {
        return Err("Noise peer mismatch".into());
    }
    let ordinary_route = ConnectResult {
        remote_public_key: attempt.noise.remote_public_key,
        server_address: relay,
        client_address: attempt.handshake.client_address.clone(),
        is_relayed: false,
        noise: attempt.noise.clone(),
        local_stream_id: attempt.local_stream_id,
        remote_udx: attempt.remote_payload.udx.clone(),
        udx_socket: attempt.preferred_socket.clone(),
    };
    // An owned alias forwards only to this same server socket. Both route
    // descriptors below retain the exact one authenticated Noise/UDX session.
    // This tests the handoff boundary, not signed address advertisement/ranking.
    fixture.forwarder = Some(
        Forwarder::start(ordinary)
            .await
            .map_err(|e| e.to_string())?,
    );
    let forwarder = fixture.forwarder.as_mut().ok_or("missing forwarder")?;
    let preferred_address = forwarder.address;
    client_dht
        .dht
        .ping(
            &preferred_address.ip().to_string(),
            preferred_address.port(),
        )
        .await
        .map_err(|e| e.to_string())?;
    forwarder.close().await?;
    let mut preferred_route = ordinary_route.clone();
    preferred_route.server_address = Ipv4Peer {
        host: preferred_address.ip().to_string(),
        port: preferred_address.port(),
    };
    let ordinary_drops = Arc::new(AtomicUsize::new(0));
    let preferred_drops = Arc::new(AtomicUsize::new(0));
    let fallback_ready = Notify::new();
    let selected = crate::lan_preference::prefer_candidate(
        async {
            fallback_ready.notified().await;
            Ok::<_, HyperDhtError>(Route {
                transport: preferred_route,
                preferred: true,
                dropped: preferred_drops.clone(),
            })
        },
        async {
            fallback_ready.notify_one();
            Ok(Route {
                transport: ordinary_route,
                preferred: false,
                dropped: ordinary_drops.clone(),
            })
        },
        Duration::from_millis(250),
        |route| route.preferred,
    )
    .await
    .map_err(|e| e.to_string())?;
    if !selected.preferred || ordinary_drops.load(Ordering::SeqCst) != 1 {
        return Err("selector no longer exhibits the characterized premature handoff".into());
    }
    let selected_calls = Arc::new(AtomicUsize::new(0));
    let selected_counter = selected_calls.clone();
    let captured_factory = capturing_factory(fixture.controls.clone());
    let factory: SecretStreamFactory = Arc::new(move |raw, params| {
        selected_counter.fetch_add(1, Ordering::SeqCst);
        captured_factory(raw, params)
    });
    let establishment = tokio::time::timeout(
        Duration::from_millis(750),
        establish_stream_with_socket_factory(
            &selected.transport,
            &fixture.runtime,
            selected.transport.udx_socket.clone(),
            Some(&factory),
            None,
        ),
    )
    .await;
    let interruption = match establishment {
        Err(error) => format!("observation_timeout: {error}"),
        Ok(Err(HyperDhtError::SecretStream(SecretStreamError::UnexpectedEof))) => {
            "transport_eof_during_handshake".to_owned()
        }
        Ok(Err(HyperDhtError::SecretStream(SecretStreamError::Io(error))))
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            format!("transport_io {:?}: {error}", error.kind())
        }
        Ok(Err(error)) => {
            return Err(format!(
                "unexpected establishment error, not interruption evidence: {error}"
            ));
        }
        Ok(Ok(connection)) => {
            fixture.retain(&connection);
            return Err("closed candidate unexpectedly established encrypted traffic".into());
        }
    };
    if selected_calls.load(Ordering::SeqCst) != 1 {
        return Err("failed before actual SecretStream construction; evidence incomplete".into());
    }
    // Do not retry this Noise session or infer responder reusability.
    drop(selected);
    drop(attempt);
    if preferred_drops.load(Ordering::SeqCst) != 1 {
        return Err("route drop count".into());
    }
    println!(
        "ordinary_encrypted_roundtrip=true same_attempt_descriptors=true ping=true alias_closed_joined=true fallback_discarded_before_secretstream=true physical_lan=false recovery=false interruption={interruption}"
    );
    Ok(())
}
#[tokio::test]
async fn owned_ping_success_then_endpoint_close_exposes_establishment_handoff_gap() {
    let runtime = UdxRuntime::new().expect("owned runtime");
    let weak = Arc::downgrade(&runtime.handle());
    let mut fixture = Fixture {
        runtime,
        nodes: Vec::new(),
        servers: Vec::new(),
        controls: Arc::new(Mutex::new(Vec::new())),
        forwarder: None,
    };
    let outcome = tokio::time::timeout(Duration::from_secs(45), exercise(&mut fixture)).await;
    let cleanup = fixture.cleanup().await;
    if !cleanup.is_empty() {
        // Keep original handles instead of calling a timed-out owner joined.
        std::mem::forget(fixture);
        panic!("exercise={outcome:?}; retained owned cleanup debt={cleanup:?}");
    }
    drop(fixture);
    let released = tokio::time::timeout(STEP, async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        released.is_ok(),
        "owned runtime still retained after DHT joins"
    );
    assert!(
        matches!(outcome, Ok(Ok(()))),
        "characterization failed: {outcome:?}"
    );
}
