//! One-shot selected keyboard owner, using existing exact TCP-v2 transport.
//! No generic Request, persistent listener or raw fallback. Production Android
//! selection remains unavailable until the separately reviewed Binder bridge.
use super::super::local_integration::{
    KeyboardAdmission, KeyboardCallFence, Proof, capture_keyboard_admission, keyboard_forward_grant,
};
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const ACCEPT_LIMIT: Duration = Duration::from_secs(30);
const WAKE_LIMIT: Duration = Duration::from_secs(12);

pub(in crate::service) struct KeyboardOpenResult {
    pub(in crate::service) port: u16,
    pub(in crate::service) proof: Proof,
}
// This receipt never leaves the verified installed service exchange. It has
// no serializable address, port, caller id or alternate transport. The original
// native descriptor is handed off once after the in-band proof was written.
#[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
pub(in crate::service) struct KeyboardDescriptorReady {
    pub(in crate::service) proof: Proof,
    pub(in crate::service) handoff: oneshot::Sender<super::super::retained_local_fd::RetainedLocalFdDuplex>,
    pub(in crate::service) finished: oneshot::Receiver<Result<(), String>>,
}
#[derive(Clone,Copy)]
enum OpenTransport {
    Loopback,
    #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
    Descriptor,
}
enum Reply {
    Open(KeyboardOpenResult),
    Wake,
    #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
    Descriptor(KeyboardDescriptorReady),
}
type ReplySender = oneshot::Sender<Result<Reply, String>>;

// Before a caller receives disclosure/wake result, cancellation must retire
// the original owned task. After a successful handoff, dropping the call
// future must not cancel the independently retained one-shot socket.
struct CancelCall(Option<oneshot::Sender<()>>);
impl CancelCall {
    fn disarm(&mut self) {
        self.0.take();
    }
}
impl Drop for CancelCall {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}
async fn cancelled_call(receiver: oneshot::Receiver<()>) {
    if receiver.await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
pub(super) struct DisclosureGate {
    reached: Notify,
    release: Notify,
}
#[cfg(test)]
impl DisclosureGate {
    fn new() -> Self {
        Self {
            reached: Notify::new(),
            release: Notify::new(),
        }
    }
}

impl CenteralService {
    pub(in crate::service) fn keyboard_v2_supported(
        &self,
        peer: [u8; 32],
        generation: u64,
    ) -> bool {
        self.tcp_v2.capabilities.supports(&peer, generation)
            && self
                .network
                .as_ref()
                .is_some_and(|n| n.is_current_generation(&peer, generation))
    }
    #[cfg(test)]
    pub(in crate::service) async fn open_keyboard_forward(
        &self,
    ) -> Result<KeyboardOpenResult, String> {
        match self.keyboard_call("mykb", None, OpenTransport::Loopback).await? {
            Reply::Open(result) => Ok(result),
            _ => Err("keyboard result mismatch".into()),
        }
    }
    #[cfg(test)]
    pub(in crate::service) async fn wake_keyboard_forward(&self) -> Result<(), String> {
        match self.keyboard_call("mykb-wake", None, OpenTransport::Loopback).await? {
            Reply::Wake => Ok(()),
            _ => Err("keyboard result mismatch".into()),
        }
    }
    pub(in crate::service) async fn open_keyboard_forward_for(
        &self,
        fence: KeyboardCallFence,
    ) -> Result<KeyboardOpenResult, String> {
        match self.keyboard_call("mykb", Some(fence), OpenTransport::Loopback).await? {
            Reply::Open(result) => Ok(result),
            _ => Err("keyboard result mismatch".into()),
        }
    }
    pub(in crate::service) async fn wake_keyboard_forward_for(
        &self,
        fence: KeyboardCallFence,
    ) -> Result<(), String> {
        match self.keyboard_call("mykb-wake", Some(fence), OpenTransport::Loopback).await? {
            Reply::Wake => Ok(()),
            _ => Err("keyboard result mismatch".into()),
        }
    }
    #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
    pub(in crate::service) async fn prepare_keyboard_descriptor_for(
        &self,
        fence: KeyboardCallFence,
    ) -> Result<KeyboardDescriptorReady, String> {
        match self.keyboard_call("mykb", Some(fence), OpenTransport::Descriptor).await? {
            Reply::Descriptor(result) => Ok(result),
            _ => Err("keyboard result mismatch".into()),
        }
    }
    async fn keyboard_call(
        &self,
        tunnel: &str,
        fence: Option<KeyboardCallFence>,
        transport: OpenTransport,
    ) -> Result<Reply, String> {
        let permit = self
            .active_tunnel_relays
            .clone()
            .try_acquire_owned()
            .map_err(|_| "keyboard relay capacity reached")?;
        let admission = capture_keyboard_admission(self, tunnel, fence.as_ref()).await?;
        let (reply, receive) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        let mut call = CancelCall(Some(cancel));
        let service = self.clone();
        if !admission.spawn(move |admission| async move {
            let _permit = permit;
            service
                .run_keyboard_owned(admission, reply, cancelled, transport)
                .await;
        }) {
            return Err("keyboard owner retired before startup".into());
        }
        let result = receive
            .await
            .map_err(|_| "keyboard operation owner stopped")?;
        call.disarm();
        result
    }

    async fn run_keyboard_owned(
        &self,
        mut admission: KeyboardAdmission,
        reply: ReplySender,
        cancelled: oneshot::Receiver<()>,
        transport: OpenTransport,
    ) {
        let expected = admission.expected.clone();
        let mut proof = admission.take_proof();
        let mut reply = Some(reply);
        let mut retirement = admission.retirement();
        let peer = expected.peer();
        let binding = Binding {
            peer,
            generation: expected.generation(),
        };
        let device = hex::encode(peer);
        let wake = expected.tunnel() == "mykb-wake";
        let stored = Stored {
            session: SessionRecord {
                id: new_id(),
                owner_app: "dev.mykb".into(),
                target: Target::Device {
                    device_id: device.clone(),
                },
                protocol: PROTOCOL.into(),
                transport: SessionTransport::ReliableStream,
                status: SessionStatus::Requested,
                created_at: unix_millis(),
                metadata: BTreeMap::from([("tunnel_id".into(), expected.tunnel().into())]),
            },
            generation: new_id(),
            forward_id: None,
            account: expected.account().into(),
            device,
            initiated_here: true,
            keyboard_owner: Some(expected.clone()),
            remote_may_own_socket: false,
            peer_received_local_join: false,
            listener_released: false,
            local: None,
            remote: None,
        };
        let (owner, incoming) = Owner::new(stored, binding, None);
        // Exact generation liveness callback only signals this retained owner.
        let generation_guard = self
            .network
            .as_ref()
            .ok_or("keyboard network unavailable")
            .and_then(|network| {
                let stopped_owner = owner.clone();
                network
                    .watch_connection_generation(peer, binding.generation, move || {
                        stopped_owner.stop()
                    })
                    .map_err(|_| "keyboard peer generation retired")
            });
        let mut stored = false;
        #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
        let mut descriptor_finished = None::<oneshot::Sender<Result<(), String>>>;
        let completed = {
            let work = async {
                let _generation_guard = generation_guard?;
                self.tcp_v2_store_keyboard(&owner).await?;
                stored = true;
                self.tcp_v2_commit_keyboard_request(&owner).await?;
                self.keyboard_wait_ready(&owner).await?;
                if wake {
                    let (mut local, remote) = tokio::io::duplex(16);
                    let exchange = async {
                        let ack = tokio::time::timeout(WAKE_LIMIT, async {
                            local.write_all(&[1]).await?;
                            local.shutdown().await?;
                            let mut first = [0u8; 1];
                            local.read_exact(&mut first).await?;
                            let mut extra = [0u8; 1];
                            let eof = local.read(&mut extra).await? == 0;
                            Ok::<_, std::io::Error>(first == [1] && eof)
                        })
                        .await;
                        let success = matches!(ack, Ok(Ok(true)));
                        drop(local);
                        if !success {
                            owner.stop();
                        }
                        success
                    };
                    let (outcome, ack) = tokio::join!(
                        self.tcp_v2_keyboard_duplex(owner.clone(), remote, incoming),
                        exchange
                    );
                    Ok::<_, String>((outcome, ack))
                } else {
                    // Test-only deterministic real Ready/selection turnover
                    // boundary; a stopped owner is never held at this gate.
                    #[cfg(test)]
                    self.keyboard_test_disclosure_gate(&owner).await?;
                    #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
                    if matches!(transport, OpenTransport::Descriptor) {
                        // No local socket is created or accepted here. The
                        // owner-verified original PFD is already retained by
                        // the shared service exchange and is handed to this
                        // exact actor once after authenticated peer Ready.
                        let (handoff, received) = oneshot::channel();
                        let (done, finished) = oneshot::channel();
                        {
                            let state = self.state.lock().await;
                            let _grant = keyboard_forward_grant(self, &state, &expected)?;
                            if !self.keyboard_live_ready(&state, &owner) {
                                return Err("keyboard owner retired before descriptor disclosure".into());
                            }
                            let proof = proof.take().ok_or("keyboard offer unavailable")?;
                            let sender = reply.take().ok_or("keyboard caller unavailable")?;
                            sender.send(Ok(Reply::Descriptor(KeyboardDescriptorReady {
                                proof, handoff, finished,
                            }))).map_err(|_| "keyboard caller retired")?;
                            descriptor_finished = Some(done);
                        }
                        let socket = self.keyboard_receive_descriptor(&owner, received).await?;
                        let outcome = self.tcp_v2_keyboard_duplex(owner.clone(), socket, incoming).await;
                        return Ok((outcome, false));
                    }
                    // Keep the existing reviewed loopback actor unchanged
                    // until the actual installed descriptor exchange is qualified.
                    let _ = transport;
                    // Do not even create a local listener before authenticated
                    // remote Ready. Recheck grant again after actual bind and
                    // immediately before disclosing the one port/proof.
                    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                        .await
                        .map_err(|_| "keyboard listener bind failed")?;
                    let port = listener
                        .local_addr()
                        .map_err(|_| "keyboard listener unavailable")?
                        .port();
                    {
                        let state = self.state.lock().await;
                        let _grant = keyboard_forward_grant(self, &state, &expected)?;
                        if !self.keyboard_live_ready(&state, &owner) {
                            return Err("keyboard owner retired before disclosure".into());
                        }
                        let proof = proof.take().ok_or("keyboard offer unavailable")?;
                        let sender = reply.take().ok_or("keyboard caller unavailable")?;
                        sender
                            .send(Ok(Reply::Open(KeyboardOpenResult { port, proof })))
                            .map_err(|_| "keyboard caller retired")?;
                    }
                    let socket = self.keyboard_accept(&owner, &listener).await?;
                    drop(listener); // no second accept, no persistent listener
                    let outcome = self.tcp_v2_socket(owner.clone(), socket, incoming).await;
                    Ok((outcome, false))
                }
            };
            tokio::pin!(work);
            tokio::select! {biased;
                _=retirement.wait()=>{owner.stop();work.await},
                _=cancelled_call(cancelled)=>{owner.stop();work.await},
                result=&mut work=>result,
            }
        };
        // The work future and all its listener/socket/duplex/queue resources
        // are gone here. Actual pump result is preserved; pre-pump paths had
        // no retained local socket or task and the original inner future ended.
        let (outcome, wake_ack) = match completed {
            Ok(result) => result,
            Err(_) => (
                closed(true, Some("keyboard operation retired".into())),
                false,
            ),
        };
        let local_joined = outcome.confirms_join();
        let local_ok = local_joined && outcome.io_error.is_none();
        #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
        let descriptor_ok = local_ok && !outcome.cancelled;
        let mut settled = false;
        if stored && local_joined {
            self.tcp_v2_finish(&owner, outcome).await;
            if owner.request_attempted.load(Ordering::Acquire) && !owner.confirmed() {
                let _ = self.tcp_v2_abort_and_wait(&owner).await;
            }
            if owner.confirmed() {
                settled = self.tcp_v2_release_listener_proof(&owner).await.is_ok();
            }
        }
        if !local_joined {
            // A lost local join is not turned into a successful retired owner.
            admission.retain_local_debt();
        }
        // Actual local resources and settlement attempt are complete. Release
        // the original one-operation slot before reporting Wake/failure, so
        // a caller can immediately start the next operation without a race.
        drop(admission);
        #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
        if let Some(sender) = descriptor_finished {
            // This is only transport completion; the app-level TLS data ACK
            // remains the caller's own authenticated protocol. Never report
            // success after partial join, retirement or unresolved debt.
            let result = if descriptor_ok && settled {
                let state = self.state.lock().await;
                keyboard_forward_grant(self, &state, &expected)
                    .map(|_| ()).map_err(|_| "keyboard owner retired".into())
            } else {
                Err("keyboard descriptor operation unavailable or cleanup pending".into())
            };
            let _ = sender.send(result);
        }
        if let Some(sender) = reply {
            let result = if wake && wake_ack && local_ok && settled {
                // No successful wake return to a revoked/replaced selection.
                let state = self.state.lock().await;
                match keyboard_forward_grant(self, &state, &expected) {
                    Ok(_grant) => {
                        let _ = sender.send(Ok(Reply::Wake));
                        return;
                    }
                    Err(_) => Err("keyboard owner retired".into()),
                }
            } else {
                Err("keyboard operation unavailable or cleanup pending".into())
            };
            let _ = sender.send(result);
        }
    }

    #[cfg(test)]
    async fn keyboard_test_disclosure_gate(&self, owner: &Arc<Owner>) -> Result<(), String> {
        let gate = self
            .tcp_v2
            .keyboard_disclosure_gate
            .lock()
            .map_err(|_| "owned disclosure gate unavailable")?
            .take();
        if let Some(gate) = gate {
            gate.reached.notify_one();
            let mut stop = owner.stop.subscribe();
            tokio::select! {biased;
                _=stopped(&mut stop)=>return Err("keyboard owner retired before listener".into()),
                _=gate.release.notified()=>{},
            }
        }
        Ok(())
    }
    async fn keyboard_wait_ready(&self, owner: &Arc<Owner>) -> Result<(), String> {
        let mut ready = owner.ready.subscribe();
        let mut stop = owner.stop.subscribe();
        let mut remote = owner.remote.subscribe();
        tokio::time::timeout(ADMISSION,async{
            loop{
                if *stop.borrow()||remote.borrow().is_some(){return Err("keyboard peer retired".into());}
                if let Some(result)=ready.borrow().as_ref(){return result.as_ref().map(|_|()).map_err(|_|"keyboard peer rejected".into());}
                tokio::select!{biased;
                    _=stopped(&mut stop)=>return Err("keyboard owner retired".into()),
                    changed=remote.changed()=>if changed.is_err(){return Err("keyboard remote owner stopped".into());},
                    changed=ready.changed()=>if changed.is_err(){return Err("keyboard readiness unavailable".into());},
                }
            }
        }).await.map_err(|_|"keyboard readiness timed out".to_string())?
    }
    #[cfg(all(any(target_os = "linux", target_os = "android"), feature = "android-owned-data", feature = "typed-keyboard-broker"))]
    async fn keyboard_receive_descriptor(
        &self,
        owner: &Arc<Owner>,
        received: oneshot::Receiver<super::super::retained_local_fd::RetainedLocalFdDuplex>,
    ) -> Result<super::super::retained_local_fd::RetainedLocalFdDuplex, String> {
        let mut stop = owner.stop.subscribe();
        let mut remote = owner.remote.subscribe();
        let socket = tokio::time::timeout(ACCEPT_LIMIT, async {
            if *stop.borrow() || remote.borrow().is_some() {
                return Err("keyboard owner retired before descriptor".to_owned());
            }
            tokio::select! { biased;
                _=stopped(&mut stop)=>Err("keyboard owner retired before descriptor".into()),
                _=remote.changed()=>Err("keyboard peer retired before descriptor".into()),
                result=received=>result.map_err(|_|"keyboard original descriptor not transferred".into()),
            }
        }).await.map_err(|_| "keyboard descriptor handoff timed out")??;
        let expected = owner.stored.keyboard_owner.as_ref().ok_or("keyboard owner unavailable")?;
        let state = self.state.lock().await;
        let _grant = keyboard_forward_grant(self, &state, expected)?;
        if !self.keyboard_live_ready(&state, owner) {
            return Err("keyboard owner retired after descriptor handoff".into());
        }
        socket.check_live().map_err(|_| "keyboard original descriptor retired")?;
        Ok(socket)
    }
    async fn keyboard_accept(
        &self,
        owner: &Arc<Owner>,
        listener: &TcpListener,
    ) -> Result<TcpStream, String> {
        let mut stop = owner.stop.subscribe();
        let mut remote = owner.remote.subscribe();
        let socket=tokio::time::timeout(ACCEPT_LIMIT,async{
            if *stop.borrow()||remote.borrow().is_some(){return Err("keyboard owner retired".to_string());}
            tokio::select!{biased;
                _=stopped(&mut stop)=>Err("keyboard owner retired".to_string()),
                _=remote.changed()=>Err("keyboard peer retired".to_string()),
                result=listener.accept()=>result.map(|(socket,_)|socket).map_err(|_|"keyboard local accept failed".to_string()),
            }
        }).await.map_err(|_|"keyboard client did not connect")??;
        let expected = owner
            .stored
            .keyboard_owner
            .as_ref()
            .ok_or("keyboard owner unavailable")?;
        let state = self.state.lock().await;
        let _grant = keyboard_forward_grant(self, &state, expected)?;
        if !self.keyboard_live_ready(&state, owner) {
            return Err("keyboard owner retired after accept".into());
        }
        Ok(socket)
    }
}

#[cfg(all(
    test,
    feature = "mesh-core",
    any(target_os = "linux", target_os = "android")
))]
mod lifecycle_pair_tests {
    use super::super::super::local_integration::{
        test_revoke_keyboard_forward, test_select_keyboard_forward, test_wait_keyboard_idle,
    };
    use super::*;
    use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
    use centeral_sdk::Client;

    const APP: &str = "dev.mykb";
    const OFFER: &str = "mykb.sync";
    const BARRIER: &str = "fixture.barrier";
    fn check(ok: bool) -> Result<(), String> {
        if ok {
            Ok(())
        } else {
            Err("owned keyboard lifecycle assertion failed".into())
        }
    }
    fn err(_: impl std::fmt::Debug) -> String {
        "owned keyboard lifecycle operation failed".into()
    }

    async fn offer(
        sender: &Client,
        local: &Client,
        source_device: &str,
        peer_device: &str,
        id: u8,
    ) -> Result<(), String> {
        let target = Target::Device {
            device_id: source_device.into(),
        };
        sender
            .send_message(
                target.clone(),
                OFFER,
                format!("{}:{}", peer_device, "e".repeat(128)).into_bytes(),
            )
            .await
            .map_err(err)?;
        sender
            .send_message(target, BARRIER, vec![id])
            .await
            .map_err(err)?;
        loop {
            let rows = local.poll_events(0, 128).await.map_err(err)?;
            check(
                !rows
                    .iter()
                    .any(|row| matches!(&row.event,Event::Message{protocol,..} if protocol==OFFER)),
            )?;
            if rows.iter().any(|row|matches!(&row.event,Event::Message{protocol,payload,..} if protocol==BARRIER && payload==&vec![id])){return Ok(());}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    async fn current(source: &CenteralService, peer: [u8; 32]) -> Result<u64, String> {
        loop {
            if let Some((g, true)) = source.tcp_v2.observed_capability(&peer)
                && source
                    .network
                    .as_ref()
                    .is_some_and(|n| n.is_current_generation(&peer, g))
            {
                return Ok(g);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    async fn active_id(source: &CenteralService, tunnel: &str) -> Result<String, String> {
        let state = source.state.lock().await;
        let ids: Vec<_> = state
            .tcp_v2_sessions
            .values()
            .filter(|r| {
                r.keyboard_owner.is_some()
                    && !r.listener_released
                    && r.session
                        .metadata
                        .get("tunnel_id")
                        .is_some_and(|t| t == tunnel)
            })
            .map(|r| r.session.id.clone())
            .collect();
        if let [id] = ids.as_slice() {
            Ok(id.clone())
        } else {
            Err("owned keyboard active identity ambiguous".into())
        }
    }
    async fn settled(source: &CenteralService, id: &str) -> Result<(), String> {
        loop {
            let state = source.state.lock().await;
            if state
                .tcp_v2_sessions
                .get(id)
                .is_some_and(|r| r.confirmed() && r.listener_released)
            {
                return Ok(());
            }
            drop(state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    async fn eof(socket: &mut TcpStream) -> Result<(), String> {
        // Exact owned stream after graceful closure or explicit cancellation.
        let mut byte = [0u8; 1];
        match socket.read(&mut byte).await {
            Ok(0) => Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                Ok(())
            }
            _ => Err("owned stream remained active".into()),
        }
    }
    async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
        pair.setup().await?;
        let source = pair.service(0)?;
        let left = pair.pair().side(0)?;
        let right = pair.pair().side(1)?;
        let peer = decode_public_key(&right.device_id)?;
        let original_generation = current(&source, peer).await?;
        let local = pair.pair().client(0, APP).await?;
        let remote = pair.pair().client(1, APP).await?;
        for client in [&local, &remote] {
            client
                .register_app(
                    "owned keyboard lifecycle",
                    vec![OFFER.into(), BARRIER.into()],
                )
                .await
                .map_err(err)?;
        }
        let wake_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(err)?;
        let open_listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(err)?;
        remote
            .register_tunnel(
                "mykb-wake",
                "owned wake",
                TunnelTransport::Tcp,
                "127.0.0.1",
                wake_listener.local_addr().map_err(err)?.port(),
            )
            .await
            .map_err(err)?;
        remote
            .register_tunnel(
                "mykb",
                "owned open",
                TunnelTransport::Tcp,
                "127.0.0.1",
                open_listener.local_addr().map_err(err)?.port(),
            )
            .await
            .map_err(err)?;
        test_select_keyboard_forward(&source, peer, original_generation, "mykb-wake").await?;
        // Real private Wake byte and ACK+EOF; no caller-visible port.
        let responder = async {
            let (mut socket, _) = wake_listener.accept().await.map_err(err)?;
            let mut byte = [0];
            socket.read_exact(&mut byte).await.map_err(err)?;
            check(byte == [1])?;
            eof(&mut socket).await?;
            socket.write_all(&[1]).await.map_err(err)?;
            socket.shutdown().await.map_err(err)?;
            Ok::<_, String>(())
        };
        let (wake, host) = tokio::join!(source.wake_keyboard_forward(), responder);
        wake?;
        host?;
        // Wrong ACK cannot be accepted as successful Wake.
        let responder = async {
            let (mut socket, _) = wake_listener.accept().await.map_err(err)?;
            let mut byte = [0];
            socket.read_exact(&mut byte).await.map_err(err)?;
            socket.write_all(&[2]).await.map_err(err)?;
            socket.shutdown().await.map_err(err)?;
            Ok::<_, String>(())
        };
        let (wake, host) = tokio::join!(source.wake_keyboard_forward(), responder);
        check(wake.is_err())?;
        host?;

        // Actual remote Ready, but selected owner retired at deterministic
        // gate before local listener bind/disclosure. The real remote socket
        // must close and original durable owner settle, no port returned.
        offer(&remote, &local, &left.device_id, &right.device_id, 1).await?;
        let gate = Arc::new(DisclosureGate::new());
        *source.tcp_v2.keyboard_disclosure_gate.lock().map_err(err)? = Some(gate.clone());
        let retire = async {
            gate.reached.notified().await;
            let id = active_id(&source, "mykb").await?;
            let (mut host, _) = open_listener.accept().await.map_err(err)?;
            test_select_keyboard_forward(&source, peer, original_generation, "mykb").await?;
            eof(&mut host).await?;
            drop(host);
            settled(&source, &id).await?;
            test_wait_keyboard_idle(&source).await?;
            Ok::<_, String>(())
        };
        let (open, retired) = tokio::join!(source.open_keyboard_forward(), retire);
        check(open.is_err())?;
        retired?;

        // Real authenticated live offer; one Open disclosure consumes it.
        offer(&remote, &local, &left.device_id, &right.device_id, 2).await?;
        let disclosed = source.open_keyboard_forward().await?;
        check(disclosed.proof.as_ascii() == &[b'e'; 128])?;
        let id = active_id(&source, "mykb").await?;
        let mut client = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, disclosed.port))
            .await
            .map_err(err)?;
        let (mut host, _) = open_listener.accept().await.map_err(err)?;
        let bytes = b"owned keyboard fixture";
        let a = async {
            client.write_all(bytes).await.map_err(err)?;
            client.shutdown().await.map_err(err)?;
            let mut got = vec![0; bytes.len()];
            client.read_exact(&mut got).await.map_err(err)?;
            check(got == bytes)?;
            eof(&mut client).await
        };
        let b = async {
            let mut got = vec![0; bytes.len()];
            host.read_exact(&mut got).await.map_err(err)?;
            check(got == bytes)?;
            // Host sees local half-close before delivering delayed reverse data.
            eof(&mut host).await?;
            host.write_all(bytes).await.map_err(err)?;
            host.shutdown().await.map_err(err)?;
            Ok::<_, String>(())
        };
        let (a, b) = tokio::join!(a, b);
        a?;
        b?;
        drop((client, host));
        settled(&source, &id).await?;
        test_wait_keyboard_idle(&source).await?;
        check(
            TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, disclosed.port))
                .await
                .is_err(),
        )?;
        check(source.open_keyboard_forward().await.is_err())?;

        // Replacement while actual local and remote sockets are alive.
        offer(&remote, &local, &left.device_id, &right.device_id, 3).await?;
        let disclosed = source.open_keyboard_forward().await?;
        let id = active_id(&source, "mykb").await?;
        let mut client = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, disclosed.port))
            .await
            .map_err(err)?;
        let (mut host, _) = open_listener.accept().await.map_err(err)?;
        client.write_all(&[7]).await.map_err(err)?;
        let mut byte = [0];
        host.read_exact(&mut byte).await.map_err(err)?;
        check(byte == [7])?;
        pair.replace_keyboard_test_transport().await?;
        eof(&mut client).await?;
        eof(&mut host).await?;
        drop((client, host));
        check(current(&source, peer).await? != original_generation)?;
        check(
            TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, disclosed.port))
                .await
                .is_err(),
        )?;
        check(
            tokio::time::timeout(Duration::from_millis(100), open_listener.accept())
                .await
                .is_err(),
        )?;
        // Cleanup-only same original device/session receipt may settle after replacement.
        settled(&source, &id).await?;
        test_wait_keyboard_idle(&source).await?;

        // Selected-owner revoke after Ready/disclosure but before local accept.
        let newgen = current(&source, peer).await?;
        test_select_keyboard_forward(&source, peer, newgen, "mykb").await?;
        offer(&remote, &local, &left.device_id, &right.device_id, 4).await?;
        let disclosed = source.open_keyboard_forward().await?;
        let id = active_id(&source, "mykb").await?;
        let (mut host, _) = open_listener.accept().await.map_err(err)?;
        test_revoke_keyboard_forward(&source).await?;
        eof(&mut host).await?;
        drop(host);
        settled(&source, &id).await?;
        check(
            TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, disclosed.port))
                .await
                .is_err(),
        )?;
        check(source.open_keyboard_forward().await.is_err())?;
        check(source.wake_keyboard_forward().await.is_err())?;
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "owned actual paired keyboard wake/open/retirement; no external endpoint"]
    async fn exact_native_wake_open_half_close_replace_and_revoke() {
        let mut pair = OwnedMeshPair::new().expect("owned pair");
        let result = {
            let future = exercise(&mut pair);
            tokio::pin!(future);
            let guarded = std::future::poll_fn(|cx| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    future.as_mut().poll(cx)
                })) {
                    Ok(r) => r,
                    Err(_) => std::task::Poll::Ready(Err("owned lifecycle fixture panic".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(120), guarded).await
        };
        let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
        assert!(
            matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
            "owned paired cleanup incomplete"
        );
        assert!(
            matches!(result, Ok(Ok(()))),
            "owned native keyboard lifecycle failed"
        );
    }
    #[cfg(all(feature="android-owned-data",feature="typed-keyboard-broker"))]
    async fn owned_descriptor_pair() -> Result<
        (tokio::net::UnixStream, super::super::super::retained_local_fd::RetainedLocalFdDuplex,
         Arc<super::super::super::retained_local_fd::LocalFdRetirement>), String
    > {
        use super::super::super::retained_local_fd::RetainedLocalFd;
        let (client, server) = std::os::unix::net::UnixStream::pair().map_err(err)?;
        client.set_nonblocking(true).map_err(err)?;
        let client = tokio::net::UnixStream::from_std(client).map_err(err)?;
        let fd = RetainedLocalFd::new(server).map_err(err)?;
        let token = fd.retirement();
        let duplex = fd.into_keyboard_duplex().map_err(err)?;
        Ok((client, duplex, token))
    }

    #[cfg(all(feature="android-owned-data",feature="typed-keyboard-broker"))]
    async fn descriptor_eof(local: &mut tokio::net::UnixStream) -> Result<(),String> {
        let mut b=[0];
        match local.read(&mut b).await {
            Ok(0)=>Ok(()),
            Err(e) if matches!(e.kind(),std::io::ErrorKind::ConnectionReset|std::io::ErrorKind::BrokenPipe)=>Ok(()),
            _=>Err("owned descriptor remained active".into()),
        }
    }

    #[cfg(all(feature="android-owned-data",feature="typed-keyboard-broker"))]
    async fn exercise_descriptor(pair:&mut OwnedMeshPair)->Result<(),String>{
        pair.setup().await?;
        let source=pair.service(0)?;
        let left=pair.pair().side(0)?;
        let right=pair.pair().side(1)?;
        let peer=decode_public_key(&right.device_id)?;
        let generation=current(&source,peer).await?;
        let local=pair.pair().client(0,APP).await?;
        let remote=pair.pair().client(1,APP).await?;
        for client in [&local,&remote] {
            client.register_app("owned descriptor fixture",vec![OFFER.into(),BARRIER.into()]).await.map_err(err)?;
        }
        let listener=TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,0)).await.map_err(err)?;
        remote.register_tunnel("mykb","owned descriptor peer",TunnelTransport::Tcp,"127.0.0.1",
            listener.local_addr().map_err(err)?.port()).await.map_err(err)?;
        let selected=test_select_keyboard_forward(&source,peer,generation,"mykb").await?;
        let fence=selected.test_call_fence();
        offer(&remote,&local,&left.device_id,&right.device_id,11).await?;

        // Actual current owner differs by exactly one authority fact. A denied
        // call must not consume the real current selected owner's offer.
        let mut wrong=fence.clone();wrong.lease=0;
        check(source.prepare_keyboard_descriptor_for(wrong).await.is_err())?;
        let mut wrong=fence.clone();wrong.revision=wrong.revision.checked_add(1).ok_or("test revision exhausted")?;
        check(source.prepare_keyboard_descriptor_for(wrong).await.is_err())?;
        let mut wrong=fence.clone();wrong.principal.uid=wrong.principal.uid.checked_add(1).ok_or("test UID exhausted")?;
        check(source.prepare_keyboard_descriptor_for(wrong).await.is_err())?;
        let mut wrong=fence.clone();wrong.principal.signer_sha256=vec!["f".repeat(64)];
        check(source.prepare_keyboard_descriptor_for(wrong).await.is_err())?;
        let mut wrong=fence.clone();wrong.account=if wrong.account=="0".repeat(64) {"1".repeat(64)}else{"0".repeat(64)};
        check(source.prepare_keyboard_descriptor_for(wrong).await.is_err())?;
        check(tokio::time::timeout(Duration::from_millis(100),listener.accept()).await.is_err())?;

        // Exact production fenced operation, actual peer Ready and one owned
        // AF_UNIX descriptor. No local TCP listener for the keyboard actor.
        let ready=source.prepare_keyboard_descriptor_for(fence.clone()).await?;
        check(ready.proof.as_ascii()==&[b'e';128])?;
        let id=active_id(&source,"mykb").await?;
        let(mut client,duplex,token)=owned_descriptor_pair().await?;
        check(token.is_live())?;
        ready.handoff.send(duplex).map_err(|_|"owned descriptor handoff failed".to_string())?;
        let(mut host,_)=listener.accept().await.map_err(err)?;
        let sent=b"owned original descriptor";
        let reverse=b"delayed independent reverse";
        let a=async{
            client.write_all(sent).await.map_err(err)?;
            client.shutdown().await.map_err(err)?;
            let mut got=vec![0;reverse.len()];
            client.read_exact(&mut got).await.map_err(err)?;
            check(got==reverse)?;
            descriptor_eof(&mut client).await
        };
        let b=async{
            let mut got=vec![0;sent.len()];host.read_exact(&mut got).await.map_err(err)?;
            check(got==sent)?;eof(&mut host).await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
            host.write_all(reverse).await.map_err(err)?;
            host.shutdown().await.map_err(err)?;
            Ok::<_,String>(())
        };
        let(a,b)=tokio::join!(a,b);a?;b?;
        check(matches!(ready.finished.await,Ok(Ok(()))))?;
        drop((client,host));
        check(!token.is_live())?;
        settled(&source,&id).await?;test_wait_keyboard_idle(&source).await?;
        check(source.prepare_keyboard_descriptor_for(fence.clone()).await.is_err())?;

        // After Ready but before actual descriptor ownership transfer, replace
        // selected A by a new exact selection. Stale handoff must close only
        // its original fd; no successful receipt and no replay.
        offer(&remote,&local,&left.device_id,&right.device_id,12).await?;
        let ready=source.prepare_keyboard_descriptor_for(fence.clone()).await?;
        let id=active_id(&source,"mykb").await?;
        let(mut host,_)=listener.accept().await.map_err(err)?;
        let(mut client,duplex,token)=owned_descriptor_pair().await?;
        let successor=test_select_keyboard_forward(&source,peer,generation,"mykb").await?;
        drop(ready.handoff.send(duplex));
        descriptor_eof(&mut client).await?;eof(&mut host).await?;
        drop((client,host));
        check(matches!(ready.finished.await,Ok(Err(_))))?;check(!token.is_live())?;
        settled(&source,&id).await?;test_wait_keyboard_idle(&source).await?;
        check(source.prepare_keyboard_descriptor_for(fence.clone()).await.is_err())?;
        let fence=successor.test_call_fence();

        // Original native token retirement while both actual sockets live.
        // A joined cancellation (no I/O error) is not a success.
        offer(&remote,&local,&left.device_id,&right.device_id,13).await?;
        let ready=source.prepare_keyboard_descriptor_for(fence.clone()).await?;
        let id=active_id(&source,"mykb").await?;
        let(mut client,duplex,token)=owned_descriptor_pair().await?;
        ready.handoff.send(duplex).map_err(|_|"owned descriptor handoff failed".to_string())?;
        let(mut host,_)=listener.accept().await.map_err(err)?;
        client.write_all(&[42]).await.map_err(err)?;
        let mut b=[0];host.read_exact(&mut b).await.map_err(err)?;check(b==[42])?;
        token.retire();
        descriptor_eof(&mut client).await?;eof(&mut host).await?;
        drop((client,host));
        check(matches!(ready.finished.await,Ok(Err(_))))?;
        settled(&source,&id).await?;test_wait_keyboard_idle(&source).await?;
        check(source.prepare_keyboard_descriptor_for(fence.clone()).await.is_err())?;

        // Caller drops its exact one-shot handoff following real peer Ready.
        // No original descriptor is created, no local listener, no success.
        offer(&remote,&local,&left.device_id,&right.device_id,14).await?;
        let ready=source.prepare_keyboard_descriptor_for(fence.clone()).await?;
        let id=active_id(&source,"mykb").await?;
        let(mut host,_)=listener.accept().await.map_err(err)?;
        drop(ready.handoff);
        eof(&mut host).await?;drop(host);
        check(matches!(ready.finished.await,Ok(Err(_))))?;
        settled(&source,&id).await?;test_wait_keyboard_idle(&source).await?;
        check(source.prepare_keyboard_descriptor_for(fence).await.is_err())?;
        Ok(())
    }

    #[cfg(all(feature="android-owned-data",feature="typed-keyboard-broker"))]
    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    #[ignore="owned real paired selected descriptor half-close/retirement; no external endpoint"]
    async fn exact_native_descriptor_half_close_original_cancel_and_stale_fence(){
        let mut pair=OwnedMeshPair::new().expect("owned descriptor pair");
        let result={
            let future=exercise_descriptor(&mut pair);tokio::pin!(future);
            let guarded=std::future::poll_fn(|cx|{
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||future.as_mut().poll(cx))){
                    Ok(r)=>r,
                    Err(_)=>std::task::Poll::Ready(Err("owned descriptor fixture panic".into())),
                }
            });
            tokio::time::timeout(Duration::from_secs(120),guarded).await
        };
        let cleanup=tokio::time::timeout(Duration::from_secs(60),pair.cleanup()).await;
        assert!(matches!(cleanup,Ok(Ok(())))&&pair.owned_remaining().is_empty(),"owned descriptor cleanup incomplete");
        assert!(matches!(result,Ok(Ok(()))),"owned native keyboard descriptor lifecycle failed");
    }

}
