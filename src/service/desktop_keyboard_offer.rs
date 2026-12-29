//! The desktop MyKB endpoint is selected by the original kernel peer lease,
//! not by an app-id in the wire request. The local dialogue carries only a
//! short-lived application proof; the existing encrypted message and typed
//! Android keyboard tunnel remain the data transport.
use super::*;
use centeral_sdk::{
    protocol::TunnelEndpointProtocol,
    resource_exchange::{self, Reply},
};
use local_integration::PasswordsTransport;

const APP: &str = "dev.mykb";
const PROTOCOL: &str = "mykb.sync";
const DISPLAY: &str = "mykb";
const TUNNELS: [(&str, u16); 2] = [("mykb-wake", 41658), ("mykb", 41657)];
const PROOF_BYTES: usize = 128;

fn lower_hex(bytes: &[u8], length: usize) -> bool {
    bytes.len() == length
        && bytes
            .iter()
            .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn proof(input: &mut impl Read) -> Result<[u8; PROOF_BYTES], String> {
    let mut data = [0; PROOF_BYTES];
    input
        .read_exact(&mut data)
        .map_err(|_| "Incomplete keyboard offer")?;
    if !lower_hex(&data, PROOF_BYTES) {
        return Err("Invalid keyboard offer".into());
    }
    // Half-close is part of the one-operation local contract. No trailing
    // request bytes may turn a valid prefix into an authorized effect.
    let mut extra = [0];
    if input
        .read(&mut extra)
        .map_err(|_| "Incomplete keyboard offer")?
        != 0
    {
        return Err("Unexpected keyboard offer bytes".into());
    }
    Ok(data)
}

struct Context {
    account: String,
    local: String,
}
impl Context {
    fn capture(state: &ServiceState) -> Result<Self, String> {
        let value = Self {
            account: state.local_public_key.clone(),
            local: state.current_device_id.clone(),
        };
        value.verify(state)?;
        Ok(value)
    }
    fn verify(&self, state: &ServiceState) -> Result<(), String> {
        if !lower_hex(self.account.as_bytes(), 64)
            || !lower_hex(self.local.as_bytes(), 64)
            || state.local_public_key != self.account
            || state.current_device_id != self.local
            || state.devices.len() > MAX_ACCOUNT_DEVICES
        {
            return Err("Original keyboard account or device changed".into());
        }
        let mut current = state.devices.iter().filter(|d| d.current && !d.revoked);
        if !current.next().is_some_and(|d| d.id == self.local) || current.next().is_some() {
            return Err("Original keyboard device unavailable".into());
        }
        Ok(())
    }
}
fn exact_app(app: &AppRecord) -> bool {
    app.id == APP && app.display_name == DISPLAY && app.protocols.as_slice() == [PROTOCOL]
}
fn exact_tunnel(tunnel: &TunnelRecord, id: &str, port: u16) -> bool {
    tunnel.owner_app == APP
        && tunnel.id == id
        && tunnel.display_name == DISPLAY
        && tunnel.endpoint_protocol == TunnelEndpointProtocol::Raw
        && tunnel.transport == TunnelTransport::Tcp
        && tunnel.host == "127.0.0.1"
        && tunnel.port == port
        && tunnel.allowed.is_empty()
}
struct Missing {
    app: bool,
    tunnels: [bool; TUNNELS.len()],
}
impl Missing {
    fn any_tunnel(&self) -> bool {
        self.tunnels.into_iter().any(|value| value)
    }
}
fn missing(state: &ServiceState) -> Result<Missing, String> {
    let mut apps = state.apps.iter().filter(|app| app.id == APP);
    let app = match apps.next() {
        None => true,
        Some(record) if exact_app(record) && apps.next().is_none() => false,
        _ => return Err("Original keyboard application registration changed".into()),
    };
    if state
        .tunnels
        .iter()
        .filter(|tunnel| tunnel.owner_app == APP)
        .any(|tunnel| {
            !TUNNELS
                .iter()
                .any(|(id, port)| exact_tunnel(tunnel, id, *port))
        })
    {
        return Err("Original keyboard tunnel registration changed".into());
    }
    let mut tunnels = [false; TUNNELS.len()];
    for (index, (id, _)) in TUNNELS.into_iter().enumerate() {
        let mut matches = state
            .tunnels
            .iter()
            .filter(|row| row.owner_app == APP && row.id == id);
        match matches.next() {
            None => tunnels[index] = true,
            Some(_) if matches.next().is_none() => {}
            _ => return Err("Original keyboard tunnel registration duplicated".into()),
        }
    }
    if (app && state.apps.len() >= MAX_ACCOUNT_APPS)
        || state
            .tunnels
            .len()
            .saturating_add(tunnels.into_iter().filter(|v| *v).count())
            > MAX_ACCOUNT_TUNNELS
    {
        return Err("Keyboard registration capacity unavailable".into());
    }
    Ok(Missing { app, tunnels })
}
fn registration_current(service: &CenteralService, state: &ServiceState) -> bool {
    // Do not accept a controlled/publication claim for the fixed raw port.
    !service.controlled.is_stopping()
        && TUNNELS.iter().all(|(id, _)| {
            service.controlled.publication(APP, id).is_none()
                && service.controlled.publication_owner(APP, id).is_none()
        })
        && missing(state).is_ok_and(|plan| !plan.app && !plan.any_tunnel())
}
fn still_live(io: &mut impl PasswordsTransport) -> Result<(), String> {
    io.check_live()
        .map_err(|_| "Original keyboard application retired".into())
}

/// Install only missing exact registrations, never replace another owner's
/// invocations, routes or grant list. Both fixed raw tunnels and the app are
/// published in one durable account revision. No write when already exact.
async fn ensure_registration(
    service: &CenteralService,
    context: &Context,
    io: &mut impl PasswordsTransport,
) -> Result<(), String> {
    let _gate = service.controlled.registration_gate.lock().await;
    let mut state = service.state.lock().await;
    context.verify(&state)?;
    still_live(io)?;
    if service.controlled.is_stopping()
        || TUNNELS.iter().any(|(id, _)| {
            service.controlled.publication(APP, id).is_some()
                || service.controlled.publication_owner(APP, id).is_some()
        })
    {
        return Err("Original keyboard tunnel runtime unavailable".into());
    }
    let plan = missing(&state)?;
    let changed = plan.app || plan.any_tunnel();
    if changed {
        let mask = AccountStateSyncChangeMask {
            apps: plan.app,
            tunnels: plan.any_tunnel(),
            ..Default::default()
        };
        let mut revisions = AccountRevisionRollback::snapshot(&state, mask);
        let app_len = state.apps.len();
        let tunnel_len = state.tunnels.len();
        let mut events = Vec::new();
        if plan.app {
            state.apps.push(AppRecord {
                id: APP.into(),
                display_name: DISPLAY.into(),
                protocols: vec![PROTOCOL.into()],
            });
        }
        for ((id, port), missing) in TUNNELS.into_iter().zip(plan.tunnels) {
            if !missing {
                continue;
            }
            let tunnel = TunnelRecord {
                owner_app: APP.into(),
                id: id.into(),
                display_name: DISPLAY.into(),
                endpoint_protocol: TunnelEndpointProtocol::Raw,
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port,
                allowed: vec![],
            };
            state.tunnels.push(tunnel.clone());
            events.push(push_event_with_rollback(
                &mut state,
                APP,
                Event::TunnelChanged(tunnel),
            ));
        }
        let result = prepare_account_state_revision_scoped(&mut state, &mut revisions, mask)
            .and_then(|_| still_live(io))
            .and_then(|_| service.persist(&state));
        if let Err(error) = result {
            for event in events.into_iter().rev() {
                restore_app_event_push(&mut state, event);
            }
            state.apps.truncate(app_len);
            state.tunnels.truncate(tunnel_len);
            revisions.restore(&mut state);
            return Err(error);
        }
    }
    service.tcp_v2.allow_app(APP);
    service.persistent_udp.allow_app(APP);
    drop(state);
    drop(_gate);
    if changed {
        service.broadcast_current_account_state().await;
    }
    Ok(())
}

fn current_android(device: &DeviceRecord) -> bool {
    !device.current && !device.revoked && device.platform.to_ascii_lowercase().contains("android")
}
fn exact_android_recipient(state: &ServiceState, peer: [u8; 32]) -> bool {
    let id = hex::encode(peer);
    let mut rows = state.devices.iter().filter(|d| d.id == id);
    rows.next().is_some_and(current_android) && rows.next().is_none()
}
fn android_routes(
    service: &CenteralService,
    state: &ServiceState,
) -> Result<Vec<PeerReplayRequest>, String> {
    let mut seen = BTreeSet::new();
    let mut routes = Vec::new();
    for row in &state.devices {
        if !lower_hex(row.id.as_bytes(), 64) || !seen.insert(row.id.as_str()) {
            return Err("Original keyboard device roster invalid".into());
        }
        if current_android(row)
            && let Ok(peer) = decode_public_key(&row.id)
            && let Some(route) = service.own_device_route(state, peer)
        {
            routes.push(route);
        }
    }
    Ok(routes)
}

/// Reuse the normal MessageFrame and existing guarded own-device sender.
/// Each destination is rechecked under the actual commit lock after its
/// reserved queue capacity becomes available. No durable clipboard payload,
/// caller-provided target or new peer channel is involved.
async fn send(
    service: &CenteralService,
    context: &Context,
    io: &mut impl PasswordsTransport,
    proof: &[u8; PROOF_BYTES],
) -> Result<Reply, String> {
    let routes = {
        let state = service.state.lock().await;
        context.verify(&state)?;
        still_live(io)?;
        if !registration_current(service, &state) {
            return Err("Original keyboard registration changed".into());
        }
        android_routes(service, &state)?
    };
    let mut payload = Vec::with_capacity(64 + 1 + PROOF_BYTES);
    payload.extend_from_slice(context.local.as_bytes());
    payload.push(b':');
    payload.extend_from_slice(proof);
    let mut accepted = false;
    let mut uncertain = false;
    for route in routes {
        still_live(io)?;
        let target = Target::Device {
            device_id: hex::encode(route.peer),
        };
        let (bytes, _budget) = match service
            .serialize_peer_value(
                &MessageFrameRef {
                    frame: "message",
                    app_id: APP,
                    target: &target,
                    protocol: PROTOCOL,
                    payload: &payload,
                },
                "Keyboard offer exceeds peer frame limit",
            )
            .await
        {
            Ok(value) => value,
            Err(_) => continue, // Nothing queued.
        };
        // The guard is evaluated after reserving queue/buffer capacity, not
        // earlier when the caller first captured the provider identity.
        let sent = service
            .send_own_device_bytes_with_admission(&route, bytes, false, |state| {
                still_live(io)?;
                context.verify(state)?;
                if !registration_current(service, state)
                    || !exact_android_recipient(state, route.peer)
                {
                    return Err("Original keyboard recipient or registration changed".into());
                }
                Ok(())
            })
            .await;
        match sent {
            Ok(()) => accepted = true,
            Err((committed, _)) => uncertain |= committed,
        }
    }
    if accepted {
        Ok(Reply::Applied)
    } else if uncertain {
        Ok(Reply::Unknown)
    } else {
        Ok(Reply::Absent)
    }
}

/// Private single-use local ORE1 role; only the dispatcher holding the
/// verified installed /usr/bin/mykb kernel peer may invoke this function.
pub(super) async fn serve(
    service: CenteralService,
    io: &mut impl PasswordsTransport,
) -> Result<(), String> {
    let context = {
        let state = service.state.lock().await;
        still_live(io)?;
        Context::capture(&state)?
    };
    resource_exchange::write_identity(io, &context.account, &context.local)?;
    if !resource_exchange::read_confirmation_checked(
        io,
        resource_exchange::KEYBOARD_OFFER,
        &context.account,
        |original| original.check_live().map_err(|_| "Resource exchange closed"),
    )? {
        return Ok(());
    }
    let proof = match proof(io) {
        Ok(value) => value,
        Err(_) => {
            still_live(io)?;
            resource_exchange::write_reply(io, &Reply::Rejected)?;
            return Ok(());
        }
    };
    still_live(io)?;
    let outcome = match ensure_registration(&service, &context, io).await {
        Ok(()) => send(&service, &context, io, &proof).await?,
        Err(_) => Reply::Rejected,
    };
    still_live(io)?;
    {
        let state = service.state.lock().await;
        context.verify(&state)?;
    }
    // No terminal success or rejection after a possibly committed send with
    // lost settlement. Closing the original socket communicates unknown.
    resource_exchange::write_reply(io, &outcome)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use std::{
        io::{self, Read, Write},
        os::unix::net::UnixStream,
        panic::AssertUnwindSafe,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    struct Socket {
        stream: UnixStream,
        live: Arc<AtomicBool>,
    }
    impl Read for Socket {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.stream.read(bytes)
        }
    }
    impl Write for Socket {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.stream.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }
    impl PasswordsTransport for Socket {
        fn check_live(&mut self) -> io::Result<()> {
            if self.live.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "owned fixture retired",
                ))
            }
        }
    }
    async fn exchange(
        service: &CenteralService,
        mode: u8,
        body: Vec<u8>,
        retire: bool,
    ) -> (Vec<u8>, Result<(), String>) {
        let expected = {
            let state = service.state.lock().await;
            Context::capture(&state).unwrap()
        };
        let (mut client, server) = UnixStream::pair().unwrap();
        for stream in [&client, &server] {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        let live = Arc::new(AtomicBool::new(true));
        let owner = Socket {
            stream: server,
            live: live.clone(),
        };
        let runtime = tokio::runtime::Handle::current();
        let service = service.clone();
        let worker = tokio::task::spawn_blocking(move || {
            let mut owner = owner;
            runtime.block_on(serve(service, &mut owner))
        });
        let peer = tokio::task::spawn_blocking(move || {
            let identity = resource_exchange::read_identity(&mut client).unwrap();
            assert_eq!(identity.account, expected.account);
            assert_eq!(identity.local_device, expected.local);
            if retire {
                live.store(false, Ordering::Release);
            }
            resource_exchange::write_confirmation(
                &mut client,
                mode,
                (mode != resource_exchange::IDENTITY_ONLY).then_some(identity.account.as_str()),
            )
            .unwrap();
            client.write_all(&body).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let mut bytes = Vec::new();
            match client.read_to_end(&mut bytes) {
                Ok(_) => {}
                Err(error) => {
                    assert!(bytes.is_empty() && error.kind() == io::ErrorKind::ConnectionReset)
                }
            }
            bytes
        });
        (peer.await.unwrap(), worker.await.unwrap())
    }
    fn device(id: char, platform: &str, current: bool, revoked: bool) -> DeviceRecord {
        DeviceRecord {
            id: id.to_string().repeat(64),
            name: "Owned fixture".into(),
            platform: platform.into(),
            added_at: 1,
            last_seen_at: 1,
            current,
            revoked,
        }
    }

    #[test]
    fn exact_proof_and_recipient_selection() {
        for (data, valid) in [
            (vec![b'a'; PROOF_BYTES], true),
            (vec![b'A'; PROOF_BYTES], false),
            (vec![b'a'; PROOF_BYTES + 1], false),
            (vec![b'a'; PROOF_BYTES - 1], false),
        ] {
            assert_eq!(proof(&mut data.as_slice()).is_ok(), valid);
        }
        assert!(current_android(&device('c', "android", false, false)));
        assert!(!current_android(&device('c', "linux", false, false)));
        assert!(!current_android(&device('c', "Android", true, false)));
        assert!(!current_android(&device('c', "Android", false, true)));
        let mut state = ServiceState::default();
        state.devices = vec![device('c', "android", false, false)];
        assert!(exact_android_recipient(&state, [0xcc; 32]));
        state.devices.push(device('c', "android", false, false));
        assert!(!exact_android_recipient(&state, [0xcc; 32]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn desktop_keyboard_exact_fd_idempotent_registration_and_retirement() {
        let directory = tempfile::tempdir().unwrap();
        let service =
            CenteralService::open_with_state_key(directory.path().to_path_buf(), Some([7; 32]))
                .unwrap();
        let checked = AssertUnwindSafe(async {
            service.set_local_public_key("a".repeat(64)).await.unwrap();
            {
                let mut state = service.state.lock().await;
                state.current_device_id = "b".repeat(64);
                state.devices = vec![
                    device('b', "linux", true, false),
                    device('c', "android", false, false),
                ];
                service.persist(&state).unwrap();
            }
            let valid = vec![b'a'; PROOF_BYTES];
            let (out, result) =
                exchange(&service, resource_exchange::IDENTITY_ONLY, vec![], false).await;
            assert!(out.is_empty() && result.is_ok());
            let mut trailing = valid.clone();
            trailing.push(0);
            let (out, result) =
                exchange(&service, resource_exchange::KEYBOARD_OFFER, trailing, false).await;
            assert_eq!(out, [0]);
            assert!(result.is_ok());
            let (out, result) = exchange(
                &service,
                resource_exchange::KEYBOARD_OFFER,
                valid.clone(),
                true,
            )
            .await;
            assert!(out.is_empty() && result.is_err());
            assert!(service.state.lock().await.apps.is_empty());
            assert!(service.state.lock().await.tunnels.is_empty());

            // No real peer socket. The durable fixed registration exists, but
            // offline Android roster must never be reported as accepted.
            let (out, result) = exchange(
                &service,
                resource_exchange::KEYBOARD_OFFER,
                valid.clone(),
                false,
            )
            .await;
            assert_eq!(out, [3]);
            assert!(result.is_ok());
            let receipt = {
                let state = service.state.lock().await;
                assert!(registration_current(&service, &state));
                assert_eq!(state.apps.len(), 1);
                assert_eq!(state.tunnels.len(), 2);
                (
                    state.account_state_revision.clone(),
                    state.next_event_sequence,
                    state.next_mutation_sequence,
                )
            };
            let (out, result) = exchange(
                &service,
                resource_exchange::KEYBOARD_OFFER,
                valid.clone(),
                false,
            )
            .await;
            assert_eq!(out, [3]);
            assert!(result.is_ok());
            {
                let mut state = service.state.lock().await;
                assert_eq!(
                    receipt,
                    (
                        state.account_state_revision.clone(),
                        state.next_event_sequence,
                        state.next_mutation_sequence
                    )
                );
                state.tunnels[0].port = 1; // Simulated exact conflicting ownership.
                service.persist(&state).unwrap();
            }
            let (out, result) =
                exchange(&service, resource_exchange::KEYBOARD_OFFER, valid, false).await;
            assert_eq!(out, [0]);
            assert!(result.is_ok());
            assert_eq!(service.state.lock().await.tunnels[0].port, 1);
        })
        .catch_unwind()
        .await;
        service.local_integrations.shutdown().await.unwrap();
        service.controlled.stop();
        service.relay_tasks.close();
        service.pairing_invite_tasks.close();
        service.controlled.join().await;
        service.relay_tasks.shutdown().await;
        service.pairing_invite_tasks.shutdown().await;
        service.backends.shutdown().await.unwrap();
        if let Err(error) = checked {
            std::panic::resume_unwind(error);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "owned paired encrypted transport and native keyboard lease only"]
    async fn desktop_keyboard_offer_reaches_original_reviewed_peer_once_without_event_replay() {
        use crate::service::local_integration::{
            capture_keyboard_admission, test_select_keyboard_forward,
        };
        use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;

        async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
            pair.setup().await?;
            let source = pair.service(0)?;
            let dest = pair.service(1)?;
            let source_id = pair.pair().side(0)?.device_id.clone();
            let dest_id = pair.pair().side(1)?.device_id.clone();
            let source_peer = decode_public_key(&source_id)?;
            // The generic pairing fixture advertises Linux. Represent a
            // synthetic phone by its display platform, without inventing a
            // linked-device ID, account proof, route or connection generation.
            {
                let mut state = source.state.lock().await;
                let row = state
                    .devices
                    .iter_mut()
                    .find(|d| d.id == dest_id)
                    .ok_or("owned paired destination unavailable")?;
                row.platform = "Android".into();
                source.persist(&state)?;
            }
            let generation = dest
                .network
                .as_ref()
                .and_then(|n| n.connection_generation(&source_peer))
                .ok_or("owned peer generation unavailable")?;
            if !matches!(
                dest.handle(
                    APP,
                    Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                        display_name: DISPLAY.into(),
                        protocols: vec![PROTOCOL.into()],
                    })
                )
                .await,
                Response::App(_)
            ) {
                return Err("owned test keyboard app registration unavailable".into());
            }
            test_select_keyboard_forward(&dest, source_peer, generation, "mykb").await?;
            let synthetic = vec![b'c'; PROOF_BYTES];
            let (out, result) = exchange(
                &source,
                resource_exchange::KEYBOARD_OFFER,
                synthetic.clone(),
                false,
            )
            .await;
            result?;
            if out != [1] {
                return Err("owned keyboard offer not accepted".into());
            }
            // Wait on the real recipient's volatile offered proof, through
            // the existing selected-keyboard lease and authenticated route.
            let mut admission = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(admission) = capture_keyboard_admission(&dest, "mykb", None).await {
                        return admission;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| "owned selected keyboard proof unavailable")?;
            let original = admission
                .take_proof()
                .ok_or("owned selected keyboard proof missing")?;
            if original.as_ascii().as_slice() != synthetic.as_slice() {
                return Err("owned keyboard proof changed".into());
            }
            drop(admission);
            if capture_keyboard_admission(&dest, "mykb", None)
                .await
                .is_ok()
            {
                return Err("owned keyboard proof replayed".into());
            }
            let state = dest.state.lock().await;
            if state.events.get(APP).is_some_and(|events| {
                events.iter().any(|record|
                matches!(&*record.event, Event::Message {protocol, ..} if protocol == PROTOCOL)
            )
            }) {
                return Err("owned keyboard proof was persisted as a generic event".into());
            }
            Ok(())
        }
        let mut pair = OwnedMeshPair::new().expect("owned paired fixture");
        let result = {
            let future = exercise(&mut pair);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    std::future::Future::poll(future.as_mut(), cx)
                })) {
                    Ok(result) => result,
                    Err(_) => std::task::Poll::Ready(Err("owned keyboard fixture panic".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(90), guarded).await
        };
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned keyboard fixture cleanup incomplete"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned encrypted keyboard offer qualification failed"
        );
    }
}
