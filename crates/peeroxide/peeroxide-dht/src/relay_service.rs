//! Standalone entry point that runs a blind-relay server on top of a
//! [`crate::hyperdht::HyperDhtHandle`].
//!
//! This module wires the protocol-only engine in [`crate::blind_relay`] to
//! real transport: it accepts incoming `PEER_HANDSHAKE` requests (via
//! [`crate::hyperdht::ServerEvent`]), finalizes each into an encrypted
//! connection, opens a `"blind-relay"` Protomux channel on it, and drives a
//! [`crate::blind_relay::BlindRelaySession`] against a shared
//! [`crate::blind_relay::BlindRelayServer`]. When a pairing matches, it
//! creates the two raw UDX data-plane streams and bridges them with
//! [`libudx::UdxStream::relay_to`] (packet-level, blind — peeroxide never
//! decrypts relayed application data).
//!
//! `run_relay_server` also self-announces `hash(public_key)` through
//! [`crate::hyperdht::HyperDhtHandle::announce_self`] at startup and then on a
//! five-minute refresh loop, mirroring Node's `Server.listen()`
//! announcer. That announce record is what Node.js `hyperdht` clients discover
//! during `dht.connect()`/`findPeer`; `register_server` alone only makes the
//! local node *answer* handshakes once they arrive.
//!
//! The service additionally runs periodic maintenance around the shared
//! pairing table: it sweeps expired pending pairings, closes sessions idle past
//! `idle_session_timeout`, and tears down bridged data-plane streams when an
//! active token is unpaired or either session closes. See
//! [`crate::blind_relay`] for the protocol-level pairing/session lifecycle.
//!
//! Deliberately independent of `peeroxide::Swarm`: a relay has no topics,
//! no peer discovery, and no retry bookkeeping. It still reuses the shared
//! [`crate::hyperdht::HyperDhtServerEngine`] so its control connections get
//! the same direct/LAN/holepunch behavior as every other HyperDHT server.

use std::sync::Arc;
use std::time::Duration;

use libudx::{RuntimeHandle, UdxRuntime, UdxSocket, UdxStream};
use tokio::sync::mpsc;

use crate::blind_relay::{
    BlindRelayServer, BlindRelayServerConfig, BlindRelaySession, MatchedPairing, SessionOutbound,
};
use crate::hyperdht::{
    HyperDhtError, HyperDhtHandle, HyperDhtServerEngine, KeyPair, ServerEvent, ServerRouteEvent,
    next_stream_id,
};
use crate::hyperdht_messages::{
    ERROR_NONE, FIREWALL_OPEN, FIREWALL_UNKNOWN, HandshakeMessage, HolepunchInfo, NoisePayload,
    SecretStreamInfo, UdxInfo,
};
use crate::protomux::Mux;
use crate::secret_stream::SecretStream;

struct AbortBackground(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortBackground {
    fn drop(&mut self) {
        for task in self.0.drain(..) {
            task.abort();
        }
    }
}

struct ServerRegistrationGuard {
    dht: HyperDhtHandle,
    key_pair: KeyPair,
    target: [u8; 32],
    active: bool,
}

impl ServerRegistrationGuard {
    async fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.dht.unregister_server(&self.target);
        let _ = self.dht.unannounce(self.target, &self.key_pair).await;
    }
}

impl Drop for ServerRegistrationGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.dht.unregister_server(&self.target);

        // A caller may abort the returned service task rather than close the
        // server-event channel. Abort drops this guard, so issue the matching
        // unannounce from a detached cleanup task when a runtime is still
        // available. The synchronous local registration is always removed.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let dht = self.dht.clone();
            let key_pair = self.key_pair.clone();
            let target = self.target;
            runtime.spawn(async move {
                let _ = dht.unannounce(target, &key_pair).await;
            });
        }
    }
}

const DEFAULT_MAX_RELAY_SESSIONS: usize = 10_000;
const DEFAULT_MAX_PAIRINGS_PER_SESSION: usize = 256;
const DEFAULT_PAIRING_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_IDLE_SESSION_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_PENDING_BRIDGE_SETUPS: usize = 256;
const MAX_CONCURRENT_BRIDGE_SETUPS: usize = 256;

fn production_relay_defaults() -> BlindRelayServerConfig {
    BlindRelayServerConfig {
        max_sessions: DEFAULT_MAX_RELAY_SESSIONS,
        max_pairings_per_session: DEFAULT_MAX_PAIRINGS_PER_SESSION,
        pairing_timeout: DEFAULT_PAIRING_TIMEOUT,
        idle_session_timeout: DEFAULT_IDLE_SESSION_TIMEOUT,
    }
}

fn nonzero_sweep_interval(interval: Duration) -> Duration {
    if interval.is_zero() {
        Duration::from_millis(1)
    } else {
        interval
    }
}

/// Configuration for [`run_relay_server`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RelayServiceConfig {
    /// Limits/timeouts for the shared [`BlindRelayServer`] engine.
    pub relay: BlindRelayServerConfig,
    /// How often to sweep expired (timed-out) pending pairings.
    pub sweep_interval: Duration,
    /// Firewall state advertised to connecting peers in the noise reply.
    /// A relay is expected to run reachably, so this defaults to
    /// `FIREWALL_UNKNOWN` (matches Node's default — the relay doesn't
    /// participate in NAT classification for its own control connections).
    pub firewall: u64,
}

impl Default for RelayServiceConfig {
    fn default() -> Self {
        Self {
            relay: production_relay_defaults(),
            sweep_interval: Duration::from_secs(30),
            firewall: FIREWALL_UNKNOWN,
        }
    }
}

/// Errors from running the relay service.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RelayServiceError {
    /// The DHT server-event channel closed unexpectedly.
    #[error("DHT server-event channel closed")]
    ChannelClosed,
}

/// Run a blind-relay server against an already-spawned [`HyperDhtHandle`].
///
/// Consumes `server_rx` (the `ServerEvent` receiver returned by
/// `hyperdht::spawn`) until it closes or the returned `shutdown_rx` fires.
/// Returns the shared [`BlindRelayServer`] handle (for stats/inspection —
/// e.g. periodic logging) alongside the driving task.
pub fn run_relay_server(
    runtime_handle: Arc<RuntimeHandle>,
    dht: HyperDhtHandle,
    key_pair: KeyPair,
    mut server_rx: mpsc::UnboundedReceiver<ServerEvent>,
    config: RelayServiceConfig,
) -> (BlindRelayServer, tokio::task::JoinHandle<()>) {
    let relay = BlindRelayServer::new(config.relay.clone());

    // Register our own identity so the DHT layer's handshake router treats
    // inbound `PEER_HANDSHAKE` requests targeting `hash(public_key)` as
    // "handle locally" instead of replying CLOSER_NODES (mirrors
    // `peeroxide::swarm`'s `do_join(server: true)` — without this, nothing
    // ever reaches this module's handshake handler at all).
    let self_target = crate::crypto::hash(&key_pair.public_key);
    if let Err(err) = dht.try_register_server(&self_target) {
        return (
            relay,
            tokio::spawn(async move {
                tracing::error!(%err, "blind relay server registration failed");
            }),
        );
    }

    // Self-announce our identity (`hash(public_key)`) to the DHT, matching
    // Node's `Server.listen()` which internally starts an `Announcer` for
    // the server's own target. Without this, `register_server` only makes
    // *this* node answer PEER_HANDSHAKE locally once a request arrives —
    // but nothing tells the rest of the network we exist, so a remote
    // client's `dht.connect(pubkey)`/`findPeer` walk (which is a
    // LOOKUP-style query for an announced record on `hash(pubkey)`, not a
    // raw closest-node walk) never surfaces us as a candidate at all and
    // fails with PEER_NOT_FOUND — confirmed empirically against Node's
    // reference `hyperdht` client. Mirrors
    // `peeroxide::peer_discovery::do_refresh`'s "self_announce" pattern.
    let announce_dht = dht.clone();
    let announce_key_pair = key_pair.clone();
    let announce_task = tokio::spawn(async move {
        const LIVENESS_INTERVAL: Duration = Duration::from_secs(3);
        const FULL_REFRESH_ROUNDS: usize = 100;

        loop {
            match announce_dht.announce_self(&announce_key_pair).await {
                Ok(r) => {
                    tracing::debug!(
                        closest = r.closest_nodes.len(),
                        "relay: self-announce complete"
                    );
                }
                Err(e) => {
                    tracing::warn!(err = %e, "relay: self-announce failed");
                }
            }

            for _ in 0..FULL_REFRESH_ROUNDS {
                let relays = announce_dht.current_relays();
                let expected = relays.len().min(3);
                if expected != 0 {
                    let mut pings = tokio::task::JoinSet::new();
                    for relay in relays {
                        let dht = announce_dht.clone();
                        pings.spawn(async move { dht.ping_relay(&relay).await });
                    }

                    let mut active = 0usize;
                    while let Some(result) = pings.join_next().await {
                        if matches!(result, Ok(Ok(()))) {
                            active += 1;
                        }
                    }
                    if active < expected {
                        tracing::debug!(
                            active,
                            expected,
                            "relay: forwarding-node liveness dropped; refreshing"
                        );
                        break;
                    }
                }

                tokio::time::sleep(LIVENESS_INTERVAL).await;
            }
        }
    });

    let relay_for_task = relay.clone();

    let (matched_tx, matched_rx) = mpsc::channel::<MatchedPairing>(MAX_PENDING_BRIDGE_SETUPS);

    // Background task: wires the raw UDX data-plane streams for every
    // matched pairing and bridges them bidirectionally.
    let bridge_runtime_handle = Arc::clone(&runtime_handle);
    let bridge_dht = dht.clone();
    let bridge_relay = relay.clone();
    let bridge_task = tokio::spawn(bridge_matched_pairings(
        bridge_runtime_handle,
        bridge_dht,
        bridge_relay,
        matched_rx,
    ));

    // Background task: periodically sweep pending pairings that timed out
    // and sessions idle past `idle_session_timeout` (peeroxide-only — see
    // BlindRelayServerConfig::idle_session_timeout).
    let sweep_relay = relay.clone();
    // `tokio::time::interval(Duration::ZERO)` panics. The service config is a
    // public struct, so a zero supplied by a caller must not take down the
    // process. Treat it as an eager sweep instead.
    let sweep_interval = nonzero_sweep_interval(config.sweep_interval);
    let sweep_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(sweep_interval);
        ticker.tick().await; // skip immediate first tick
        loop {
            ticker.tick().await;
            sweep_relay.sweep_expired_pairings();
            sweep_relay.sweep_idle_sessions();
        }
    });

    let firewall = config.firewall;
    let task = tokio::spawn(async move {
        let _background = AbortBackground(vec![announce_task, bridge_task, sweep_task]);
        let mut sessions = AbortBackground(Vec::new());
        let mut registration = ServerRegistrationGuard {
            dht: dht.clone(),
            key_pair: key_pair.clone(),
            target: self_target,
            active: true,
        };
        let server_runtime = UdxRuntime::shared(Arc::clone(&runtime_handle));
        let mut server_engine = HyperDhtServerEngine::new(key_pair.clone(), &dht, &server_runtime);
        let (route_tx, mut route_rx) = mpsc::unbounded_channel::<ServerRouteEvent>();

        loop {
            tokio::select! {
                route = route_rx.recv() => {
                    let Some(route) = route else { break; };
                    match route {
                        ServerRouteEvent::DirectReady { id, addr, path } => {
                            match server_engine
                                .resolve_direct_candidate(id, addr, path, true, route_tx.clone())
                                .await
                            {
                                Ok(Some((remote_pk, conn, runtime))) => {
                                    if let Some(task) = spawn_relay_session_from_connection(
                                        relay_for_task.clone(),
                                        conn,
                                        remote_pk,
                                        matched_tx.clone(),
                                        runtime,
                                    ) {
                                        sessions.0.retain(|task| !task.is_finished());
                                        sessions.0.push(task);
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    tracing::debug!(id, %err, "relay: passive direct route failed");
                                    server_engine.remove_passive_holepunch(id);
                                }
                            }
                        }
                        ServerRouteEvent::RelayReady { id, conn, .. } => {
                            // The standalone relay service does not request a relay for its
                            // own control connections. Reject any unexpected relay candidate.
                            conn.transport_control().destroy();
                            server_engine.remove_passive_holepunch(id);
                        }
                        ServerRouteEvent::Upgraded { id } | ServerRouteEvent::Abort { id } => {
                            server_engine.remove_passive_holepunch(id);
                        }
                    }
                }
                event = server_rx.recv() => {
                    let Some(event) = event else { break; };
                    match event {
                        ServerEvent::PeerHandshake {
                            msg,
                            from,
                            peer_address,
                            target: _,
                            reply_tx,
                        } => {
                            if let Some(session_task) = handle_handshake(
                                &runtime_handle,
                                &dht,
                                &mut server_engine,
                                route_tx.clone(),
                                firewall,
                                &relay_for_task,
                                &matched_tx,
                                msg,
                                from,
                                peer_address,
                                None,
                                reply_tx,
                            )
                            .await
                            {
                                sessions.0.retain(|task| !task.is_finished());
                                sessions.0.push(session_task);
                            }
                        }
                        ServerEvent::PeerHandshakeOnSocket {
                            msg,
                            from,
                            peer_address,
                            target: _,
                            socket,
                            reply_tx,
                        } => {
                            if let Some(session_task) = handle_handshake(
                                &runtime_handle,
                                &dht,
                                &mut server_engine,
                                route_tx.clone(),
                                firewall,
                                &relay_for_task,
                                &matched_tx,
                                msg,
                                from,
                                peer_address,
                                Some(socket),
                                reply_tx,
                            )
                            .await
                            {
                                sessions.0.retain(|task| !task.is_finished());
                                sessions.0.push(session_task);
                            }
                        }
                        ServerEvent::PeerHolepunch {
                            msg,
                            from,
                            peer_address,
                            target: _,
                            reply_tx,
                        } => {
                            let is_server_relay = dht
                                .current_relays()
                                .iter()
                                .any(|relay| relay.relay_address == from);
                            let reply = server_engine
                                .handle_passive_holepunch(
                                    &msg,
                                    &peer_address,
                                    is_server_relay,
                                    route_tx.clone(),
                                )
                                .await
                                .ok()
                                .flatten();
                            if let Err(unsent) = reply_tx.send(reply) {
                                if let Some(reply_value) = unsent.as_ref() {
                                    server_engine.clear_reply_socket(reply_value);
                                }
                            }
                        }
                        ServerEvent::PeerHolepunchOnSocket {
                            msg,
                            from,
                            peer_address,
                            target: _,
                            socket: _,
                            reply_tx,
                        } => {
                            let is_server_relay = dht
                                .current_relays()
                                .iter()
                                .any(|relay| relay.relay_address == from);
                            let reply = server_engine
                                .handle_passive_holepunch(
                                    &msg,
                                    &peer_address,
                                    is_server_relay,
                                    route_tx.clone(),
                                )
                                .await
                                .ok()
                                .flatten();
                            if let Err(unsent) = reply_tx.send(reply) {
                                if let Some(reply_value) = unsent.as_ref() {
                                    server_engine.clear_reply_socket(reply_value);
                                }
                            }
                        }
                    }
                }
            }
        }

        server_engine.clear_passive_holepunches();
        registration.cleanup().await;
    });

    (relay, task)
}

#[allow(clippy::too_many_arguments)]
async fn handle_handshake(
    runtime_handle: &Arc<RuntimeHandle>,
    dht: &HyperDhtHandle,
    server_engine: &mut HyperDhtServerEngine,
    route_tx: mpsc::UnboundedSender<ServerRouteEvent>,
    configured_firewall: u64,
    relay: &BlindRelayServer,
    matched_tx: &mpsc::Sender<MatchedPairing>,
    msg: HandshakeMessage,
    from: crate::messages::Ipv4Peer,
    peer_address: Option<crate::messages::Ipv4Peer>,
    request_socket: Option<UdxSocket>,
    reply_tx: tokio::sync::oneshot::Sender<Option<Vec<u8>>>,
) -> Option<tokio::task::JoinHandle<()>> {
    tracing::debug!(
        mode = msg.mode,
        noise_len = msg.noise.len(),
        "relay: received handshake request"
    );

    let handshake = match server_engine.begin_handshake(&msg, &from, peer_address.as_ref()) {
        Ok(handshake) => handshake,
        Err(err) => {
            tracing::debug!(%err, "relay handshake: noise recv failed");
            let _ = reply_tx.send(None);
            return None;
        }
    };
    if handshake.remote_payload().error != ERROR_NONE {
        tracing::debug!(
            error = handshake.remote_payload().error,
            "relay handshake: remote reported error"
        );
        let _ = reply_tx.send(None);
        return None;
    }

    let remote_payload = handshake.remote_payload().clone();
    let remote_pk = handshake.remote_public_key();
    let local_stream_id = handshake.local_stream_id();
    let reply_error = handshake.protocol_error();

    // Node HyperDHT advertises OPEN whenever the DHT has a stable reflexive
    // address. Otherwise the server advertises UNKNOWN and stages the same
    // passive holepunch machinery used by Hyperswarm.
    let has_remote_address = dht.remote_address().await.ok().flatten().is_some();
    let reply_firewall = if has_remote_address {
        FIREWALL_OPEN
    } else {
        configured_firewall
    };

    let staged_holepunch =
        if reply_error == ERROR_NONE && peer_address.is_some() && reply_firewall != FIREWALL_OPEN {
            match remote_payload.udx.as_ref() {
                Some(remote_udx) => match server_engine
                    .stage_passive_holepunch(
                        remote_pk,
                        remote_payload.firewall,
                        local_stream_id,
                        remote_udx,
                        route_tx.clone(),
                    )
                    .await
                {
                    Ok(id) => Some(id),
                    Err(err) => {
                        tracing::debug!(%err, "relay: passive holepunch setup failed");
                        None
                    }
                },
                None => None,
            }
        } else {
            None
        };

    let listen_port = dht.local_port().await.unwrap_or(0);
    let addresses4 = server_engine
        .server_noise_addresses4(listen_port, true)
        .await;
    let reply_payload = NoisePayload {
        version: 1,
        error: reply_error,
        firewall: reply_firewall,
        holepunch: staged_holepunch.map(|id| HolepunchInfo {
            id,
            relays: dht.current_relays(),
        }),
        addresses4,
        addresses6: vec![],
        udx: Some(UdxInfo {
            version: 1,
            reusable_socket: true,
            id: if reply_error == ERROR_NONE {
                u64::from(local_stream_id)
            } else {
                0
            },
            seq: 0,
        }),
        secret_stream: Some(SecretStreamInfo { version: 1 }),
        relay_through: None,
        relay_addresses: None,
    };

    let (reply_bytes, nw_result) = match handshake.finish(&reply_payload) {
        Ok(result) => result,
        Err(err) => {
            tracing::debug!(%err, "relay handshake: noise send failed");
            if let Some(id) = staged_holepunch {
                server_engine.remove_passive_holepunch(id);
            }
            let _ = reply_tx.send(None);
            return None;
        }
    };

    if let Some(id) = staged_holepunch {
        server_engine.set_passive_handshake_reply_socket(id, &reply_bytes);
    }
    if let Err(unsent) = reply_tx.send(Some(reply_bytes)) {
        if let Some(reply_value) = unsent.as_ref() {
            server_engine.clear_reply_socket(reply_value);
        }
        if let Some(id) = staged_holepunch {
            server_engine.remove_passive_holepunch(id);
        }
        return None;
    }

    if reply_error != ERROR_NONE {
        if let Some(id) = staged_holepunch {
            server_engine.remove_passive_holepunch(id);
        }
        return None;
    }

    if let Some(id) = staged_holepunch {
        if let Err(err) = server_engine.commit_passive_holepunch(id, &nw_result) {
            tracing::debug!(id, %err, "relay: passive holepunch commit failed");
            server_engine.remove_passive_holepunch(id);
        }
        // The staged server engine owns the raw streams. A DirectReady event
        // will materialize the encrypted connection and start the relay
        // Protomux session once the punch/LAN route lands.
        return None;
    }

    let Some(remote_udx) = remote_payload.udx else {
        tracing::debug!("relay: connecting peer advertised no UDX info");
        return None;
    };

    let runtime_handle = Arc::clone(runtime_handle);
    let dht = dht.clone();
    let relay = relay.clone();
    let matched_tx = matched_tx.clone();

    Some(tokio::spawn(async move {
        match finalize_relay_connection(
            runtime_handle,
            &dht,
            request_socket,
            local_stream_id,
            &remote_udx,
            &nw_result,
        )
        .await
        {
            Ok(mux) => run_relay_session(relay, mux, remote_pk, matched_tx).await,
            Err(err) => tracing::debug!(%err, "relay: connection finalize failed"),
        }
    }))
}

fn spawn_relay_session_from_connection(
    relay: BlindRelayServer,
    conn: crate::hyperdht::PeerConnection,
    remote_public_key: [u8; 32],
    matched_tx: mpsc::Sender<MatchedPairing>,
    runtime: UdxRuntime,
) -> Option<tokio::task::JoinHandle<()>> {
    let (stream, socket) = match conn.into_direct_stream() {
        Ok(parts) => parts,
        Err(err) => {
            tracing::debug!(%err, "relay: refused non-direct passive connection");
            return None;
        }
    };

    Some(tokio::spawn(async move {
        // Keep both the UDX runtime lease and route socket alive for the full
        // Protomux session lifetime.
        let _runtime = runtime;
        let _socket = socket;
        let (mux, run) = Mux::new(stream);
        let mux_task = tokio::spawn(run);
        run_relay_session(relay, mux, remote_public_key, matched_tx).await;
        mux_task.abort();
    }))
}

/// Finalize the accepted control connection: bind the raw UDX stream the
/// client dialed into, complete the Noise/SecretStream handshake, and wrap
/// the result in a Protomux [`Mux`] ready for a `"blind-relay"` channel.
///
/// Mirrors `peeroxide::swarm::create_server_connection` (kept independent —
/// see module docs).
async fn finalize_relay_connection(
    runtime_handle: Arc<RuntimeHandle>,
    dht: &HyperDhtHandle,
    request_socket: Option<UdxSocket>,
    local_stream_id: u32,
    remote_udx: &UdxInfo,
    noise_result: &crate::noise_wrap::NoiseWrapResult,
) -> Result<Mux, HyperDhtError> {
    let runtime = UdxRuntime::shared(runtime_handle);

    let remote_id = u32::try_from(remote_udx.id)
        .map_err(|_| HyperDhtError::StreamEstablishment("remote UDX id out of u32 range".into()))?;

    let socket = match request_socket {
        Some(socket) => socket,
        None => dht.server_socket().await?.ok_or_else(|| {
            HyperDhtError::StreamEstablishment("DHT server socket not available".into())
        })?,
    };

    let mut stream = runtime.create_stream(local_stream_id).await?;
    stream.set_framed(true);
    stream.set_firewall_hook(&socket, remote_id, |_, _, _| true)?;

    let async_stream = stream.into_async_stream();
    let ss = SecretStream::from_session(
        false,
        async_stream,
        noise_result.tx,
        noise_result.rx,
        noise_result.handshake_hash,
        noise_result.remote_public_key,
    )
    .await
    .map_err(HyperDhtError::SecretStream)?;

    let (mux, run) = Mux::new(ss);
    tokio::spawn(run);
    Ok(mux)
}

async fn run_relay_session(
    relay: BlindRelayServer,
    mux: Mux,
    remote_public_key: [u8; 32],
    matched_tx: mpsc::Sender<MatchedPairing>,
) {
    let channel = match mux
        .create_channel(
            crate::blind_relay::PROTOCOL_NAME,
            Some(remote_public_key.to_vec()),
            None,
        )
        .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(err = %e, "relay: failed to open blind-relay channel");
            return;
        }
    };

    let Some(mut session) = BlindRelaySession::new(relay, channel) else {
        tracing::warn!("relay: rejecting session — at max_sessions capacity");
        return;
    };

    if session.wait_opened().await.is_err() {
        return;
    }

    session.run_bounded(&matched_tx).await;
}

/// Consume matched pairings, creating and bridging the two raw UDX
/// data-plane streams for each (mirrors Node's `createStream()` +
/// `stream.relayTo(remote.stream)`, both directions).
///
/// Bridged streams are kept in `active`, keyed by token, until an explicit
/// teardown signal arrives (from `BlindRelayServer::unpair` on an active
/// pairing, or `release_session` when either side's session closes —
/// both registered via `BlindRelayServer::mark_active`). Dropping a
/// `UdxStream` aborts its packet-forwarding task (confirmed earlier this
/// session), so removing an entry here is enough to stop forwarding and
/// free the resources.
async fn bridge_matched_pairings(
    runtime_handle: Arc<RuntimeHandle>,
    dht: HyperDhtHandle,
    relay: BlindRelayServer,
    mut matched_rx: mpsc::Receiver<MatchedPairing>,
) {
    let mut pair_tasks = tokio::task::JoinSet::new();

    while let Some(matched) = {
        while pair_tasks.len() >= MAX_CONCURRENT_BRIDGE_SETUPS {
            if pair_tasks.join_next().await.is_none() {
                break;
            }
        }
        matched_rx.recv().await
    } {
        while pair_tasks.try_join_next().is_some() {}

        let runtime_handle = Arc::clone(&runtime_handle);
        let dht = dht.clone();
        let relay = relay.clone();
        pair_tasks.spawn(async move {
            let token = matched.token;
            let mut cancel_rx = matched.cancel_rx.clone();
            let bridge = bridge_one_pairing(runtime_handle, &dht, &matched);
            tokio::pin!(bridge);
            let result = tokio::select! {
                biased;
                _ = cancel_rx.wait_for(|cancelled| *cancelled) => return,
                result = &mut bridge => result,
            };
            match result {
                Ok((mut first_stream, mut second_stream, first_local_id, second_local_id)) => {
                    let (teardown_tx, mut teardown_rx) = mpsc::unbounded_channel::<()>();
                    if !relay.attach_matched_active(&matched, teardown_tx) {
                        return;
                    }

                    let mut first_close = first_stream.take_close_receiver();
                    let mut second_close = second_stream.take_close_receiver();

                    let _ = matched
                        .first
                        .outbound_tx
                        .send(SessionOutbound::PairMatched {
                            token,
                            is_initiator: matched.first.is_initiator,
                            local_stream_id: u64::from(first_local_id),
                        });
                    let _ = matched
                        .second
                        .outbound_tx
                        .send(SessionOutbound::PairMatched {
                            token,
                            is_initiator: matched.second.is_initiator,
                            local_stream_id: u64::from(second_local_id),
                        });

                    // Keep the streams owned by this exact bridge task. The
                    // control-plane token may be reused before an older bridge
                    // finishes tearing down, so token-keyed shared storage would
                    // let stale teardown remove the replacement streams.
                    let _streams = (first_stream, second_stream);

                    // A natural close must release the active-token bookkeeping
                    // too. Otherwise a relayed DESTROY removes the raw stream's
                    // processor but leaves the token/quota occupied forever.
                    tokio::select! {
                        _ = teardown_rx.recv() => {},
                        _ = async {
                            if let Some(rx) = first_close.as_mut() {
                                let _ = rx.await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {},
                        _ = async {
                            if let Some(rx) = second_close.as_mut() {
                                let _ = rx.await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {},
                    }
                    relay.abort_matched_active(&matched);
                }
                Err(e) => {
                    relay.abort_matched_active(&matched);
                    tracing::debug!(err = %e, "relay: failed to bridge matched pairing");
                }
            }
        });
    }

    pair_tasks.abort_all();
    while pair_tasks.join_next().await.is_some() {}
}

async fn bridge_one_pairing(
    runtime_handle: Arc<RuntimeHandle>,
    dht: &HyperDhtHandle,
    matched: &MatchedPairing,
) -> Result<(UdxStream, UdxStream, u32, u32), HyperDhtError> {
    let runtime = UdxRuntime::shared(runtime_handle);
    let socket = dht.server_socket().await?.ok_or_else(|| {
        HyperDhtError::StreamEstablishment("DHT server socket not available".into())
    })?;

    let first_local_id = next_stream_id();
    let second_local_id = next_stream_id();

    let first_remote_id = u32::try_from(matched.first.client_stream_id)
        .map_err(|_| HyperDhtError::StreamEstablishment("client stream id out of range".into()))?;
    let second_remote_id = u32::try_from(matched.second.client_stream_id)
        .map_err(|_| HyperDhtError::StreamEstablishment("client stream id out of range".into()))?;

    let mut first_stream = runtime.create_stream(first_local_id).await?;
    first_stream.set_framed(true);
    first_stream.set_firewall_hook(&socket, first_remote_id, |_, _, _| true)?;

    let mut second_stream = runtime.create_stream(second_local_id).await?;
    second_stream.set_framed(true);
    second_stream.set_firewall_hook(&socket, second_remote_id, |_, _, _| true)?;

    // Blind, bidirectional packet-level forwarding — peeroxide never reads
    // or decrypts the relayed application data. Safe to wire up before
    // either side's first packet arrives: `UdxStream::process_incoming`
    // runs the firewall-hook gate (single-fire 4-tuple adoption) *before*
    // checking `relay_target`, so the packet that fires a stream's hook
    // still gets forwarded on this same pass rather than being absorbed
    // into normal (unread) stream processing — see the ordering comment
    // in `libudx::native::stream::process_incoming`.
    first_stream.relay_to(&second_stream)?;
    second_stream.relay_to(&first_stream)?;

    Ok((first_stream, second_stream, first_local_id, second_local_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_defaults_bound_relay_state() {
        let config = RelayServiceConfig::default();
        assert_eq!(config.relay.max_sessions, 10_000);
        assert_eq!(config.relay.max_pairings_per_session, 256);
        assert_eq!(config.relay.pairing_timeout, Duration::from_secs(300));
        assert_eq!(config.relay.idle_session_timeout, Duration::from_secs(600));
    }

    #[test]
    fn zero_relay_sweep_interval_is_safe() {
        assert_eq!(
            nonzero_sweep_interval(Duration::ZERO),
            Duration::from_millis(1)
        );
        assert_eq!(
            nonzero_sweep_interval(Duration::from_secs(2)),
            Duration::from_secs(2)
        );
    }
}
