//! Same-host owned-interface regression, not physical LAN or performance proof.
use super::*;
use setup_retirement::SetupObservation;
use std::net::{Ipv4Addr, SocketAddrV4};

#[path = "owned_alias.rs"]
mod owned_alias;
use owned_alias::{AliasEvent, AliasMode, OwnedAlias, PacketKind};

const STEP: Duration = Duration::from_secs(10);

fn classify(bytes: &[u8]) -> PacketKind {
    use crate::messages::{Command, Message, decode_message};
    match decode_message(bytes) {
        Ok(Message::Request(request))
            if request.internal && request.command == Command::Ping as u64 =>
        {
            PacketKind::PingRequest { tid: request.tid }
        }
        Ok(Message::Request(request)) if !request.internal && request.command == PEER_HANDSHAKE => {
            request
                .value
                .as_deref()
                .and_then(|value| crate::hyperdht_messages::decode_handshake_from_bytes(value).ok())
                .map(|handshake| PacketKind::Handshake {
                    tid: request.tid,
                    noise: hash(&handshake.noise),
                })
                .unwrap_or(PacketKind::Other)
        }
        Ok(Message::Response(response)) => PacketKind::Response {
            tid: response.tid,
            error: response.error,
        },
        _ => PacketKind::Other,
    }
}

struct Node {
    handle: HyperDhtHandle,
    task: Option<JoinHandle<Result<(), HyperDhtError>>>,
    _events: tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
}

struct Fixture {
    runtime: UdxRuntime,
    nodes: Vec<Node>,
    server: Option<HyperDhtServer>,
    server_task: Option<JoinHandle<()>>,
    aliases: Vec<OwnedAlias>,
    connections: Vec<PeerConnection>,
}

// Dropping a timed-out exercise must not detach its exact fixture jobs or remove
// their ownership evidence. The outer test reports failure, not normal closure.
struct RetainUntilJoined(Option<Fixture>);
impl Drop for RetainUntilJoined {
    fn drop(&mut self) {
        if let Some(fixture) = self.0.take() {
            std::mem::forget(fixture);
        }
    }
}

impl Fixture {
    async fn node(&mut self, seed: u8) -> Result<HyperDhtHandle, String> {
        let mut config = HyperDhtConfig::isolated();
        config.seed = Some([seed; 32]);
        config.dht.host = "127.0.0.1".into();
        config.dht.ephemeral = Some(true);
        config.network_watch_interval = None;
        if !config.dht.bootstrap.is_empty() {
            return Err("fixture has unexpected bootstrap".into());
        }
        let (task, handle, events) = spawn(&self.runtime, config)
            .await
            .map_err(|e| e.to_string())?;
        self.nodes.push(Node {
            handle: handle.clone(),
            task: Some(task),
            _events: events,
        });
        Ok(handle)
    }

    async fn socket_address(handle: &HyperDhtHandle) -> Result<SocketAddrV4, String> {
        let socket = handle
            .server_socket()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("owned DHT socket missing")?;
        match socket.local_addr().await.map_err(|e| e.to_string())? {
            SocketAddr::V4(address) if address.ip().is_loopback() && address.port() != 0 => {
                Ok(address)
            }
            other => Err(format!(
                "fixture expected exact owned loopback socket, got {other}"
            )),
        }
    }

    async fn exercise(&mut self, delayed: bool) -> Result<(), String> {
        let server_dht = self.node(0xe1).await?;
        let client_dht = self.node(0xe2).await?;
        let identity = KeyPair::from_seed([0xe3; 32]);
        let client_identity = client_dht.default_key_pair().clone();
        self.server = Some(server_dht.create_server(HyperDhtServerOptions::default()));
        let server = self.server.as_ref().unwrap();
        let listen = server.listen_with_key_pair(identity.clone()).await;
        self.server_task = server
            .task
            .lock()
            .map_err(|_| "server task lock poisoned")?
            .take();
        listen.map_err(|e| e.to_string())?;
        if self.server_task.is_none() {
            return Err("owned server task missing".into());
        }
        let server_address = Self::socket_address(&server_dht).await?;
        let client_address = Self::socket_address(&client_dht).await?;
        let listener = server_dht
            .listen_socket()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("owned listener socket prerequisite unavailable")?;
        let listener_address = listener.local_addr().await.map_err(|e| e.to_string())?;
        let advertised_port = server.address().map(|address| address.port);
        let actual_listen_port = server_dht.local_port().await.map_err(|e| e.to_string())?;
        eprintln!(
            "owned endpoints: outgoing_primary={server_address} listener={listener_address} advertised_port={advertised_port:?} local_port={actual_listen_port}"
        );
        // An isolated firewalled DHT intentionally uses a distinct outgoing
        // client socket. Noise advertises its bound listener port; the owned
        // alias must use that actual port while forwarding to the same primary.
        if !listener_address.ip().is_loopback()
            || listener_address.port() == 0
            || advertised_port != Some(listener_address.port())
            || actual_listen_port != listener_address.port()
        {
            return Err(format!(
                "owned advertised listener mismatch: primary={server_address}, listener={listener_address}, advertised={advertised_port:?}, local_port={actual_listen_port}; no alternate route substituted"
            ));
        }
        let advertised_port = actual_listen_port;
        let interfaces = self
            .runtime
            .network_interfaces()
            .map_err(|e| e.to_string())?;
        let advertised = crate::holepuncher::Holepuncher::local_addresses(advertised_port);
        let (candidate, evidence) = mask_ranked_local_candidate(&advertised, &interfaces)
            .ok_or("ordinary owned private IPv4 interface prerequisite unavailable")?;
        let evidence = evidence.ok_or("actual local interface mask prerequisite unavailable")?;
        let ip: Ipv4Addr = candidate
            .host
            .parse()
            .map_err(|e| format!("local IPv4: {e}"))?;
        if !ip.is_private()
            || evidence.endpoint != SocketAddr::V4(SocketAddrV4::new(ip, advertised_port))
        {
            return Err(
                "fixture needs an actual private IPv4 interface; loopback is not LAN evidence"
                    .into(),
            );
        }
        // Two ordinary sockets are necessary: direct loopback handshake replies
        // intentionally bypass LAN preference in production. Neither rewrites a
        // packet or supplies fabricated authenticated route metadata.
        // Reserve the advertised port before the ephemeral alias can claim it.
        self.aliases.push(
            OwnedAlias::bind(
                SocketAddrV4::new(ip, advertised_port),
                client_address,
                server_address,
                AliasMode::CloseAfterSuccessfulPing,
                classify,
            )
            .await
            .map_err(|e| e.to_string())?,
        );
        self.aliases.push(
            OwnedAlias::bind(
                SocketAddrV4::new(ip, 0),
                client_address,
                server_address,
                AliasMode::Stable,
                classify,
            )
            .await
            .map_err(|e| e.to_string())?,
        );
        self.aliases.swap(0, 1);
        let ordinary = self.aliases[0].local_addr();
        let preferred = self.aliases[1].local_addr();
        let mut relays = vec![Ipv4Peer {
            host: ordinary.ip().to_string(),
            port: ordinary.port(),
        }];
        if delayed {
            self.aliases.push(
                OwnedAlias::bind(
                    SocketAddrV4::new(ip, 0),
                    client_address,
                    server_address,
                    AliasMode::HoldFirstHandshake,
                    classify,
                )
                .await
                .map_err(|e| e.to_string())?,
            );
            let held = self.aliases[2].local_addr();
            relays.push(Ipv4Peer {
                host: held.ip().to_string(),
                port: held.port(),
            });
        }
        client_dht.setup_registry.enable_observation();
        let started = tokio::time::Instant::now();
        let connected = client_dht.connect_with_options(
            &client_identity,
            identity.public_key,
            &relays,
            &self.runtime,
            ConnectOpts::default(),
        );
        tokio::pin!(connected);
        let outgoing = loop {
            tokio::select! {
                result = &mut connected => break result.map_err(|e| format!("default connect failed: {e}; selected={:?}", client_dht.setup_registry.observations()))?,
                incoming = server.accept() => {
                    let incoming = incoming.ok_or("owned server closed during default connection")?;
                    if incoming.remote_public_key != client_identity.public_key {
                        self.connections.push(incoming);
                        return Err("server accepted unexpected owned peer identity".into());
                    }
                    self.connections.push(incoming);
                }
            }
        };
        let elapsed = started.elapsed();
        let transcript = *outgoing.stream.handshake_hash();
        if outgoing.remote_public_key != identity.public_key {
            self.connections.push(outgoing);
            return Err("returned connection changed intended peer identity".into());
        }
        let outgoing_index = self.connections.len();
        self.connections.push(outgoing);
        let incoming_index = loop {
            if let Some(index) =
                self.connections
                    .iter()
                    .enumerate()
                    .find_map(|(index, connection)| {
                        (index != outgoing_index
                            && connection.stream.handshake_hash() == &transcript)
                            .then_some(index)
                    })
            {
                break index;
            }
            let incoming = server
                .accept()
                .await
                .ok_or("owned server closed before matching encrypted session")?;
            self.connections.push(incoming);
        };
        let observations = client_dht.setup_registry.observations();
        let mut old = None;
        let mut cleanup = false;
        let mut fresh = None;
        for event in &observations {
            match event {
                SetupObservation::Selected {
                    preferred: true,
                    endpoint,
                    peer,
                    stream_id,
                    transcript,
                } if *endpoint == SocketAddr::V4(preferred)
                    && *peer == identity.public_key
                    && old.is_none() =>
                {
                    old = Some((*stream_id, *transcript));
                }
                SetupObservation::Failed {
                    stream_id,
                    cleanup_confirmed,
                    transport_interrupted,
                } if old.is_some_and(|(old, _)| old == *stream_id) => {
                    cleanup = *cleanup_confirmed && *transport_interrupted;
                }
                SetupObservation::Selected {
                    preferred: false,
                    endpoint,
                    peer,
                    stream_id,
                    transcript,
                } if cleanup
                    && *endpoint == SocketAddr::V4(ordinary)
                    && *peer == identity.public_key =>
                {
                    fresh = Some((*stream_id, *transcript));
                }
                SetupObservation::Overflow => return Err("actual setup trace overflowed".into()),
                _ => {}
            }
        }
        let (old_id, old_transcript) = old.ok_or_else(|| {
            format!("normal preferred route was not actually selected: {observations:?}")
        })?;
        let (fresh_id, fresh_transcript) = fresh.ok_or_else(|| {
            format!("no fresh ordinary setup after confirmed failed setup: {observations:?}")
        })?;
        if old_id == fresh_id
            || old_transcript == fresh_transcript
            || transcript != fresh_transcript
        {
            return Err("fresh attempt did not use distinct stream and Noise transcript".into());
        }
        let preferred_report = tokio::time::timeout(STEP, self.aliases[1].close_and_join())
            .await
            .map_err(|_| "preferred alias did not join; exact owner retained")??;
        if !preferred_report
            .events
            .iter()
            .any(|event| matches!(event, AliasEvent::ClosedAfterPing { .. }))
        {
            return Err("preferred alias did not close after actual successful ping".into());
        }
        Self::exchange(
            &mut self.connections,
            outgoing_index,
            incoming_index,
            b"fresh request",
            b"fresh reply",
        )
        .await?;
        if delayed {
            let before = self.aliases[2].events().map_err(|e| e.to_string())?;
            if !before.held
                || !before
                    .events
                    .iter()
                    .any(|e| matches!(e, AliasEvent::HandshakeHeld { .. }))
            {
                return Err(
                    "normal candidate race did not produce an actually held owned handshake".into(),
                );
            }
            let held_tid = before
                .events
                .iter()
                .find_map(|event| match event {
                    AliasEvent::HandshakeHeld { tid, .. } => Some(*tid),
                    _ => None,
                })
                .ok_or("missing held handshake identity")?;
            self.aliases[2]
                .release_held_once()
                .map_err(|e| e.to_string())?;
            tokio::time::timeout(STEP, async {
                loop {
                    let events = self.aliases[2].events().map_err(|e| e.to_string())?.events;
                    let released = events.iter().any(|e| {
                        matches!(e,
                        AliasEvent::HandshakeReleased { tid, .. } if *tid == held_tid)
                    });
                    let replied = events.iter().any(|e| {
                        matches!(e,
                        AliasEvent::HandshakeReplyForwarded { tid, .. } if *tid == held_tid)
                    });
                    if released && replied {
                        return Ok::<_, String>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| "delayed owned handshake has no actual responder reply")??;
            // This asserts the established encrypted pair survives the released
            // old request. It does not prohibit ordinary sequential raw accepts.
            Self::exchange(
                &mut self.connections,
                outgoing_index,
                incoming_index,
                b"after old request",
                b"still fresh reply",
            )
            .await?;
        }
        eprintln!(
            "owned_default_recovery: delayed={delayed} elapsed_ms={} old_stream={old_id} fresh_stream={fresh_id} preferred={preferred} ordinary={ordinary} physical_lan=false",
            elapsed.as_millis()
        );
        Ok(())
    }

    async fn exchange(
        connections: &mut [PeerConnection],
        outgoing: usize,
        incoming: usize,
        request: &[u8],
        response: &[u8],
    ) -> Result<(), String> {
        connections[outgoing]
            .stream
            .write(request)
            .await
            .map_err(|e| e.to_string())?;
        if connections[incoming]
            .stream
            .read()
            .await
            .map_err(|e| e.to_string())?
            .as_deref()
            != Some(request)
        {
            return Err("actual encrypted request bytes differ".into());
        }
        connections[incoming]
            .stream
            .write(response)
            .await
            .map_err(|e| e.to_string())?;
        if connections[outgoing]
            .stream
            .read()
            .await
            .map_err(|e| e.to_string())?
            .as_deref()
            != Some(response)
        {
            return Err("actual encrypted response bytes differ".into());
        }
        Ok(())
    }

    async fn cleanup(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        let controls = self
            .connections
            .iter()
            .map(PeerConnection::transport_control)
            .collect::<Vec<_>>();
        for control in &controls {
            control.destroy();
        }
        for control in &controls {
            if tokio::time::timeout(STEP, control.closed()).await.is_err() {
                errors.push("published connection control did not close".into());
            }
        }
        if controls.iter().all(libudx::UdxStreamControl::is_closed) {
            self.connections.clear();
        }
        if let Some(server) = &self.server {
            if self.server_task.is_none() {
                match server.task.lock() {
                    Ok(mut slot) => self.server_task = slot.take(),
                    Err(_) => errors.push("server task ownership poisoned".into()),
                }
            }
            match tokio::time::timeout(STEP, server.close()).await {
                Ok(Ok(())) => {}
                other => errors.push(format!("owned server close unresolved: {other:?}")),
            }
        }
        for node in &mut self.nodes {
            match tokio::time::timeout(STEP, node.handle.destroy()).await {
                Ok(Ok(())) => {}
                other => errors.push(format!("owned DHT shutdown unresolved: {other:?}")),
            }
            if let Some(task) = node.task.as_mut() {
                match tokio::time::timeout(STEP, task).await {
                    Ok(result) => {
                        node.task.take();
                        if !matches!(result, Ok(Ok(()))) {
                            errors.push(format!("owned DHT join failed: {result:?}"));
                        }
                    }
                    Err(_) => errors.push("owned DHT join timed out; handle retained".into()),
                }
            }
        }
        if let Some(task) = self.server_task.as_mut() {
            match tokio::time::timeout(STEP, task).await {
                Ok(result) => {
                    self.server_task.take();
                    if let Err(error) = result {
                        errors.push(format!("owned server join failed: {error}"));
                    }
                }
                Err(_) => errors.push("owned server join timed out; handle retained".into()),
            }
        }
        for alias in &mut self.aliases {
            match tokio::time::timeout(STEP, alias.close_and_join()).await {
                Ok(Ok(_)) => {}
                other => errors.push(format!("owned alias closure unresolved: {other:?}")),
            }
        }
        errors
    }
}

async fn run(delayed: bool) {
    let runtime = UdxRuntime::new().expect("owned runtime");
    let mut owner = RetainUntilJoined(Some(Fixture {
        runtime,
        nodes: Vec::new(),
        server: None,
        server_task: None,
        aliases: Vec::new(),
        connections: Vec::new(),
    }));
    let exercise = tokio::time::timeout(
        Duration::from_secs(90),
        owner.0.as_mut().unwrap().exercise(delayed),
    )
    .await;
    let cleanup = owner.0.as_mut().unwrap().cleanup().await;
    if cleanup.is_empty() {
        drop(owner.0.take());
    }
    assert!(
        cleanup.is_empty(),
        "owned cleanup unresolved (fixture retained): {cleanup:?}; exercise={exercise:?}"
    );
    assert!(
        matches!(exercise, Ok(Ok(()))),
        "actual default recovery failed: {exercise:?}"
    );
}

#[tokio::test]
async fn owned_default_preferred_ping_then_close_recovers_with_fresh_encrypted_connection() {
    run(false).await;
}

#[tokio::test]
async fn owned_default_recovery_survives_delayed_original_handshake() {
    run(true).await;
}
