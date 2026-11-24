//! Actual main Net generation/bytes companion; source-only until selected/run.
//! Same-host owned-interface evidence, not physical LAN, Provider ACL, or latency.
//! The dependency's private route-selection/failed-setup trace is not available
//! here; the separate DHT regression establishes those narrower assertions.

use super::*;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::task::JoinHandle;

#[path = "owned_alias.rs"]
mod owned_alias;
use owned_alias::{AliasEvent, AliasMode, OwnedAlias, PacketKind};

const STEP: Duration = Duration::from_secs(10);
const MAX_EVENTS: usize = 128;

fn classify(bytes: &[u8]) -> PacketKind {
    use peeroxide_dht::messages::{Command, Message, decode_message};
    match decode_message(bytes) {
        Ok(Message::Request(request))
            if request.internal && request.command == Command::Ping as u64 =>
        {
            PacketKind::PingRequest { tid: request.tid }
        }
        Ok(Message::Request(request))
            if !request.internal
                && request.command == peeroxide_dht::hyperdht_messages::PEER_HANDSHAKE =>
        {
            request
                .value
                .as_deref()
                .and_then(|value| {
                    peeroxide_dht::hyperdht_messages::decode_handshake_from_bytes(value).ok()
                })
                .map(|handshake| PacketKind::Handshake {
                    tid: request.tid,
                    noise: peeroxide_dht::crypto::hash(&handshake.noise),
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

#[derive(Clone, Debug)]
enum Seen {
    Connected([u8; 32], u64),
    Disconnected([u8; 32], u64),
    Frame([u8; 32], u64, Vec<u8>),
}
#[derive(Default)]
struct EventLog {
    events: Vec<Seen>,
    error: Option<String>,
    ended: bool,
}

fn snapshot(log: &Arc<Mutex<EventLog>>) -> Result<Vec<Seen>, String> {
    let log = log.lock().map_err(|_| "event log poisoned")?;
    if let Some(error) = &log.error {
        return Err(error.clone());
    }
    Ok(log.events.clone())
}

async fn consume(swarm: Arc<Swarm>, log: Arc<Mutex<EventLog>>) -> Result<(), String> {
    while let Some(event) = swarm.receive().await {
        let event = match event {
            NetworkEvent::Connected { peer, generation } => Seen::Connected(peer, generation),
            NetworkEvent::Disconnected { peer, generation } => Seen::Disconnected(peer, generation),
            NetworkEvent::Frame {
                peer,
                generation,
                bytes,
                ..
            } => {
                if bytes.len() > 4096 {
                    let mut log = log.lock().map_err(|_| "event log poisoned")?;
                    log.error
                        .get_or_insert("unexpected fixture frame exceeds bounded capture".into());
                    continue;
                }
                Seen::Frame(peer, generation, bytes)
            }
        };
        let mut log = log.lock().map_err(|_| "event log poisoned")?;
        if log.events.len() < MAX_EVENTS {
            log.events.push(event);
        } else {
            log.error.get_or_insert("fixture event log overflow".into());
        }
        // Frames' transport permits are released; the consumer keeps draining
        // through ordinary shutdown even after a recorded assertion failure.
    }
    let mut log = log.lock().map_err(|_| "event log poisoned")?;
    log.ended = true;
    match &log.error {
        Some(error) => Err(error.clone()),
        None => Ok(()),
    }
}

struct Node {
    startup: Option<JoinHandle<Result<Arc<Swarm>, String>>>,
    startup_failure: Option<String>,
    swarm: Option<Arc<Swarm>>,
    exclusive: Option<Swarm>,
    consumer: Option<JoinHandle<Result<(), String>>>,
    log: Arc<Mutex<EventLog>>,
}
impl Node {
    fn begin(seed: u8, account_seed: u8) -> Self {
        let key = peeroxide::KeyPair::from_seed([seed; 32]);
        let account = peeroxide::KeyPair::from_seed([account_seed; 32]).public_key;
        let mut config = SwarmConfig::default();
        config.key_pair = Some(key);
        config.dht.dht.bootstrap.clear();
        config.dht.dht.port = 0;
        config.dht.dht.host = "127.0.0.1".into();
        config.dht.dht.ephemeral = Some(false);
        config.dht.dht.firewalled = false;
        config.dht.dht.filter_node = None;
        config.dht.network_watch_interval = None;
        // Directly retain start_with_config's returned Arc before the fallible
        // local_port query. The existing helper would drop it on query failure.
        let startup = tokio::spawn(start_with_config(config, account));
        Self {
            startup: Some(startup),
            startup_failure: None,
            swarm: None,
            exclusive: None,
            consumer: None,
            log: Arc::new(Mutex::new(EventLog::default())),
        }
    }
    async fn collect_startup(&mut self) -> Result<(), String> {
        let Some(task) = self.startup.as_mut() else {
            return match &self.startup_failure {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            };
        };
        let outcome = task.await;
        self.startup.take();
        let startup_result = match outcome {
            Ok(result) => result.map_err(|error| {
                format!("owned startup failed; internal cleanup unqualified: {error}")
            }),
            Err(error) => Err(format!(
                "owned startup task failed; internal cleanup unqualified: {error}"
            )),
        };
        let swarm = match startup_result {
            Ok(swarm) => swarm,
            Err(error) => {
                self.startup_failure = Some(error.clone());
                return Err(error);
            }
        };
        self.swarm = Some(Arc::clone(&swarm));
        self.consumer = Some(tokio::spawn(consume(swarm, Arc::clone(&self.log))));
        Ok(())
    }
    fn live(&self) -> Result<&Arc<Swarm>, String> {
        self.swarm
            .as_ref()
            .ok_or_else(|| "owned startup has no returned Swarm".into())
    }
}

#[derive(Default)]
struct Fixture {
    nodes: Vec<Node>,
    aliases: Vec<OwnedAlias>,
}
struct RetainUntilClosed(Option<Fixture>);
impl Drop for RetainUntilClosed {
    fn drop(&mut self) {
        if let Some(fixture) = self.0.take() {
            std::mem::forget(fixture);
        }
    }
}

async fn endpoint(swarm: &Swarm, listener: bool) -> Result<SocketAddrV4, String> {
    let socket = if listener {
        swarm.handle.dht().listen_socket().await
    } else {
        swarm.handle.dht().server_socket().await
    }
    .map_err(|error| error.to_string())?
    .ok_or("actual owned DHT socket unavailable")?;
    match socket
        .local_addr()
        .await
        .map_err(|error| error.to_string())?
    {
        SocketAddr::V4(address) if address.ip().is_loopback() && address.port() != 0 => Ok(address),
        other => Err(format!(
            "owned endpoint is not exact loopback IPv4: {other}"
        )),
    }
}

// Choose only where to bind our fixture sockets. The transport still chooses
// its own route, and must deliver a successful ping to the chosen alias.
fn fixture_alias_ip(
    advertised: impl Iterator<Item = (Ipv4Addr, u16)>,
    port: u16,
    interfaces: &[(IpAddr, IpAddr, bool)],
) -> Option<Ipv4Addr> {
    advertised
        .filter(|(ip, hinted_port)| {
            *hinted_port == port
                && ip.is_private()
                && interfaces.iter().any(|&(address, netmask, internal)| {
                    !internal
                        && address == IpAddr::V4(*ip)
                        && matches!(netmask, IpAddr::V4(mask) if u32::from(mask) != 0
                            && (!u32::from(mask)).wrapping_add(1).is_power_of_two())
                })
        })
        .map(|(ip, _)| ip)
        .min()
}

#[test]
fn multihomed_alias_selection_uses_the_lowest_eligible_owned_address() {
    let first = Ipv4Addr::new(172, 26, 91, 245);
    let second = Ipv4Addr::new(172, 31, 0, 94);
    let internal = Ipv4Addr::new(10, 0, 0, 1);
    let wrong_port = Ipv4Addr::new(10, 0, 1, 1);
    let unowned = Ipv4Addr::new(10, 0, 2, 1);
    let mask = IpAddr::V4(Ipv4Addr::new(255, 255, 255, 0));
    let mut interfaces = [
        (second.into(), mask, false),
        (internal.into(), mask, true),
        (wrong_port.into(), mask, false),
        (first.into(), mask, false),
    ];
    let hints = [
        (second, 7),
        (internal, 7),
        (wrong_port, 8),
        (unowned, 7),
        (first, 7),
    ];
    assert_eq!(
        fixture_alias_ip(hints.into_iter(), 7, &interfaces),
        Some(first)
    );
    interfaces.reverse();
    assert_eq!(
        fixture_alias_ip(hints.into_iter().rev(), 7, &interfaces),
        Some(first)
    );
    assert_eq!(fixture_alias_ip(hints.into_iter(), 9, &interfaces), None);
}

impl Fixture {
    async fn exercise(&mut self) -> Result<(), String> {
        self.nodes.push(Node::begin(0xd1, 0xf1));
        self.nodes[0].collect_startup().await?;
        self.nodes.push(Node::begin(0xd2, 0xf2));
        self.nodes[1].collect_startup().await?;
        let server = self.nodes[0].live()?;
        let client = self.nodes[1].live()?;
        let server_key = server.local_public_key();
        let client_key = client.local_public_key();
        if server_key == client_key {
            return Err("fixture transport identities collided".into());
        }
        let server_address = endpoint(server, false).await?;
        let listen_address = endpoint(server, true).await?;
        let advertised_port = server
            .handle
            .dht()
            .local_port()
            .await
            .map_err(|e| e.to_string())?;
        if server_address != listen_address || advertised_port != server_address.port() {
            return Err(
                "server primary/listener/advertised endpoint equality prerequisite unavailable"
                    .into(),
            );
        }
        let client_address = endpoint(client, false).await?;
        let interfaces = client
            .handle
            .dht()
            .shared_runtime()
            .network_interfaces()
            .map_err(|e| e.to_string())?;
        // Public noise_addresses4 provides connecting-side candidate hints,
        // not a captured authenticated server advertisement. Actual preferred
        // probing is observed below; dependency-private selection is separate.
        let candidate_hints = server.handle.dht().noise_addresses4(advertised_port).await;
        let local_interfaces = interfaces
            .iter()
            .map(|interface| (interface.address, interface.netmask, interface.internal))
            .collect::<Vec<_>>();
        let ip = fixture_alias_ip(
            candidate_hints
                .iter()
                .filter_map(|address| Some((address.host.parse().ok()?, address.port))),
            advertised_port,
            &local_interfaces,
        )
        .ok_or("no eligible advertised private-interface address for owned fixture aliases")?;
        // Reserve the fixed preferred port first; a prior ephemeral alias could
        // otherwise consume the same free private-interface port itself.
        self.aliases.push(
            OwnedAlias::bind(
                SocketAddrV4::new(ip, server_address.port()),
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
        let ordinary = self.aliases[0].local_addr();
        let delayed = self.aliases[2].local_addr();
        client
            .connect_peer_at(server_key, &[ordinary.to_string(), delayed.to_string()])
            .await?;
        let generations = loop {
            if let (Some(server_generation), Some(client_generation)) = (
                server.connection_generation(&client_key),
                client.connection_generation(&server_key),
            ) {
                let server_seen = snapshot(&self.nodes[0].log)?.iter().any(|event|
                    matches!(event, Seen::Connected(peer, generation) if *peer == client_key && *generation == server_generation));
                let client_seen = snapshot(&self.nodes[1].log)?.iter().any(|event|
                    matches!(event, Seen::Connected(peer, generation) if *peer == server_key && *generation == client_generation));
                if server_seen && client_seen {
                    break (server_generation, client_generation);
                }
            }
            snapshot(&self.nodes[0].log)?;
            snapshot(&self.nodes[1].log)?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let ordinary_report = self.aliases[0].events().map_err(|e| e.to_string())?;
        let mut handshakes = Vec::new();
        for event in &ordinary_report.events {
            if let AliasEvent::HandshakeForwarded { noise, .. } = event
                && !handshakes.contains(noise)
            {
                handshakes.push(*noise);
            }
        }
        if handshakes.len() != 2 {
            return Err(format!(
                "expected exactly two actual ordinary handshake digests, got {}",
                handshakes.len()
            ));
        }
        let preferred = self.aliases[1].close_and_join().await?;
        if !preferred
            .events
            .iter()
            .any(|event| matches!(event, AliasEvent::ClosedAfterPing { .. }))
        {
            return Err("preferred alias did not close after matched successful ping".into());
        }
        self.check_generations(client_key, server_key, generations)?;
        self.exchange(
            client_key,
            server_key,
            generations,
            b"main fresh request",
            b"main fresh reply",
        )
        .await?;
        let held = self.aliases[2].events().map_err(|e| e.to_string())?;
        let (held_tid, held_digest) = held
            .events
            .iter()
            .find_map(|event| match event {
                AliasEvent::HandshakeHeld { tid, noise } => Some((*tid, *noise)),
                _ => None,
            })
            .ok_or("no actual old handshake was held")?;
        if !held.held || held_digest != handshakes[0] || handshakes[0] == handshakes[1] {
            return Err(
                "held request does not match the first original handshake before the fresh attempt"
                    .into(),
            );
        }
        self.aliases[2]
            .release_held_once()
            .map_err(|e| e.to_string())?;
        loop {
            let report = self.aliases[2].events().map_err(|e| e.to_string())?;
            let released = report.events.iter().any(|event|
                matches!(event, AliasEvent::HandshakeReleased { tid, .. } if *tid == held_tid));
            let replied = report.events.iter().any(|event|
                matches!(event, AliasEvent::HandshakeReplyForwarded { tid, .. } if *tid == held_tid));
            if released && replied {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.exchange(
            client_key,
            server_key,
            generations,
            b"after old main request",
            b"same main generation reply",
        )
        .await?;
        self.check_generations(client_key, server_key, generations)?;
        eprintln!(
            "main_owned_recovery generations={generations:?} ordinary_handshake_digests={} physical_lan=false provider_acl=false dependency_setup_trace=false",
            handshakes.len()
        );
        Ok(())
    }

    fn check_generations(
        &self,
        client_key: [u8; 32],
        server_key: [u8; 32],
        generations: (u64, u64),
    ) -> Result<(), String> {
        for (index, peer, generation) in [
            (0, client_key, generations.0),
            (1, server_key, generations.1),
        ] {
            let swarm = self.nodes[index].live()?;
            if swarm.connection_count() != 1
                || swarm.connection_generation(&peer) != Some(generation)
            {
                return Err(format!(
                    "main connection generation/count changed at node {index}"
                ));
            }
            let log = snapshot(&self.nodes[index].log)?;
            let connected = log.iter().filter(|event| matches!(event, Seen::Connected(key, current) if *key == peer && *current == generation)).count();
            if connected != 1 || log.iter().any(|event| matches!(event, Seen::Disconnected(key, current) if *key == peer && *current == generation)) {
                return Err(format!("main consumer did not observe one stable generation at node {index}"));
            }
        }
        Ok(())
    }

    async fn exchange(
        &self,
        client_key: [u8; 32],
        server_key: [u8; 32],
        generations: (u64, u64),
        request: &[u8],
        reply: &[u8],
    ) -> Result<(), String> {
        self.nodes[1]
            .live()?
            .send(server_key, request.to_vec())
            .await?;
        wait_frame(&self.nodes[0].log, client_key, generations.0, request).await?;
        self.nodes[0]
            .live()?
            .send(client_key, reply.to_vec())
            .await?;
        wait_frame(&self.nodes[1].log, server_key, generations.1, reply).await
    }

    async fn cleanup(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        for node in &mut self.nodes {
            if node.startup.is_some() {
                match tokio::time::timeout(STEP, node.collect_startup()).await {
                    Ok(Ok(())) => {}
                    other => errors.push(format!("startup ownership unresolved: {other:?}")),
                }
            } else if let Some(error) = &node.startup_failure {
                // Outer task completion cannot prove that existing startup error
                // handling joined its internally hidden owners.
                errors.push(error.clone());
            }
        }
        // Consumers remain alive and release transport permits during destruction.
        for node in &self.nodes {
            if let Some(swarm) = &node.swarm {
                match tokio::time::timeout(STEP, swarm.request_orderly_shutdown_for_test()).await {
                    Ok(Ok(())) => {}
                    other => errors.push(format!("ordinary Swarm destroy unresolved: {other:?}")),
                }
            }
        }
        for node in &mut self.nodes {
            if let Some(consumer) = node.consumer.as_mut() {
                match tokio::time::timeout(STEP, consumer).await {
                    Ok(outcome) => {
                        node.consumer.take();
                        if !matches!(outcome, Ok(Ok(()))) {
                            errors.push(format!("event consumer failed: {outcome:?}"));
                        }
                    }
                    Err(_) => errors.push("event consumer did not end; exact task retained".into()),
                }
            }
            if node.consumer.is_none()
                && let Some(swarm) = node.swarm.take()
            {
                match Arc::try_unwrap(swarm) {
                    Ok(swarm) => node.exclusive = Some(swarm),
                    Err(swarm) => {
                        node.swarm = Some(swarm);
                        errors.push("Swarm still has another actual owner".into());
                    }
                }
            }
            if let Some(swarm) = node.exclusive.as_mut() {
                match tokio::time::timeout(STEP, swarm.shutdown_owned_orderly_for_test()).await {
                    Ok(Ok(())) => {}
                    other => errors.push(format!(
                        "original Swarm tasks did not join normally: {other:?}"
                    )),
                }
            }
        }
        for alias in &mut self.aliases {
            match tokio::time::timeout(STEP, alias.close_and_join()).await {
                Ok(Ok(_)) => {}
                other => errors.push(format!("alias cleanup unresolved: {other:?}")),
            }
        }
        errors
    }
}

async fn wait_frame(
    log: &Arc<Mutex<EventLog>>,
    peer: [u8; 32],
    generation: u64,
    expected: &[u8],
) -> Result<(), String> {
    loop {
        let events = snapshot(log)?;
        if events.iter().any(|event| matches!(event, Seen::Disconnected(key, current) if *key == peer && *current == generation)) {
            return Err("main generation disconnected before expected frame".into());
        }
        let matches = events
            .iter()
            .filter(|event| {
                matches!(event, Seen::Frame(key, current, bytes)
            if *key == peer && *current == generation && bytes.as_slice() == expected)
            })
            .count();
        if matches == 1 {
            return Ok(());
        }
        if matches > 1 {
            return Err("duplicate actual fixture frame".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn main_generation_survives_preferred_interruption_and_delayed_old_handshake() {
    let mut owner = RetainUntilClosed(Some(Fixture::default()));
    let exercise = tokio::time::timeout(
        Duration::from_secs(90),
        owner.0.as_mut().unwrap().exercise(),
    )
    .await;
    let cleanup = owner.0.as_mut().unwrap().cleanup().await;
    if cleanup.is_empty() {
        drop(owner.0.take());
    }
    assert!(
        cleanup.is_empty(),
        "owned cleanup unresolved (owners retained): {cleanup:?}; exercise={exercise:?}"
    );
    assert!(
        matches!(exercise, Ok(Ok(()))),
        "actual main recovery failed: {exercise:?}"
    );
}
