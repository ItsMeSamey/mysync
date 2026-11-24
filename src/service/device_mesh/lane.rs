//! Internal exact-session mesh sender/receiver. No native routes or TUN ownership.
use super::super::{
    negotiation::{Control, Local, Negotiation},
    wire,
};
use super::*;
use std::{
    collections::VecDeque,
    sync::Weak,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;

const QUEUE: usize = 32;
struct Count(Arc<Gate>);
struct CloseAdmission(Arc<Gate>);
impl Drop for CloseAdmission {
    fn drop(&mut self) {
        self.0.close();
    }
}
impl Drop for Count {
    fn drop(&mut self) {
        self.0.leave();
    }
}
struct Work {
    bytes: Arc<[u8]>,
    control: Option<Control>,
    _count: Count,
}
#[derive(Default)]
struct Worker {
    join: Option<JoinHandle<Result<()>>>,
    result: Option<Result<()>>,
}
pub(super) struct Lane {
    machine: Mutex<Negotiation>,
    outgoing: mpsc::Sender<Work>,
    incoming: Mutex<VecDeque<Vec<u8>>>,
    worker: AsyncMutex<Worker>,
    error: Mutex<Option<String>>,
}
impl Lane {
    pub(super) fn permits_size(&self, length: usize) -> Result<bool> {
        Ok(self
            .machine
            .lock()
            .map_err(|_| "mesh negotiation lock poisoned")?
            .ready()
            .is_some_and(|a| length <= usize::from(a.mtu)))
    }
    fn fail(&self, peer: &Peer, error: String) {
        *self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
        peer.gate.close();
        self.incoming
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
    pub(super) async fn join(&self) -> Result<()> {
        let mut worker = self.worker.lock().await;
        if let Some(result) = &worker.result {
            return result.clone();
        }
        let result = match &mut worker.join {
            Some(join) => match join.await {
                // An operation failure is retained in Lane.error. The worker
                // returns only after all its admitted local writes settle.
                Ok(_) => Ok(()),
                Err(error) => Err(format!("mesh sender ownership unresolved: {error}")),
            },
            None => Ok(()),
        };
        worker.join = None;
        worker.result = Some(result.clone());
        result
    }
    fn enqueue(&self, peer: &Peer, bytes: Vec<u8>, control: Option<Control>) -> Result<()> {
        peer.gate.enter()?;
        let work = Work {
            bytes: Arc::from(bytes),
            control,
            _count: Count(peer.gate.clone()),
        };
        self.outgoing.try_send(work).map_err(|_| {
            let error = "mesh outgoing queue closed or full".to_owned();
            self.fail(peer, error.clone());
            error
        })
    }
}
pub(super) fn account_proof(service: &CenteralService, key: [u8; 32], account: [u8; 32]) -> bool {
    service.peer_accounts.read().is_ok_and(|proofs| {
        proofs
            .get(&key)
            .and_then(|value| crate::service::decode_public_key(value).ok())
            == Some(account)
    })
}
fn live(
    owner: &Owner,
    service: &CenteralService,
    state: &ServiceState,
    inner: &Inner,
    peer: &Peer,
) -> Result<()> {
    owner.current(service, state)?;
    if inner.stopped
        || inner.debt.is_some()
        || peer.gate.value.load(Ordering::Acquire) & CLOSED != 0
    {
        return Err("mesh admission closed".into());
    }
    registry_peer(state, owner.account, &peer.app, &peer.session, peer.key)?;
    let book = inner.store.book()?;
    if !book.enabled()
        || book.revision() != peer.policy.revision()
        || book.account() != owner.account
    {
        return Err("mesh policy changed".into());
    }
    if !account_proof(service, peer.key, owner.account)
        || service
            .network
            .as_ref()
            .is_none_or(|n| !n.is_current_generation(&peer.key, peer.generation))
    {
        return Err("mesh authenticated generation changed".into());
    }
    peer.validate_native_route()?;
    Ok(())
}
impl PeerHandle {
    pub(in crate::service::device_mesh) fn lane_failure(&self) -> Option<String> {
        let inner = self.owner.inner.lock().ok()?;
        let peer = inner.peers.get(&self.id)?;
        peer.lane.get()?.error.lock().ok()?.clone()
    }
    pub(in crate::service::device_mesh) async fn agreement(
        &self,
        service: &CenteralService,
    ) -> Result<Option<super::super::negotiation::Agreement>> {
        let state = service.state.lock().await;
        let inner = self
            .owner
            .inner
            .lock()
            .map_err(|_| "mesh owner lock poisoned")?;
        let peer = inner.peers.get(&self.id).ok_or("mesh enrollment retired")?;
        live(&self.owner, service, &state, &inner, peer)?;
        let lane = peer.lane.get().ok_or("mesh lane absent")?;
        let machine = lane
            .machine
            .lock()
            .map_err(|_| "mesh negotiation lock poisoned")?;
        Ok(machine.ready().cloned())
    }

    /// Explicit native-owner enrollment only. Both endpoints must call this for
    /// the same fresh Open mesh session; neither incoming bytes nor saved state
    /// can create an enrollment. The sole handle must outlive local use.
    pub(in crate::service::device_mesh) async fn start_lane(
        &self,
        service: &CenteralService,
        mtu: u16,
    ) -> Result<()> {
        let state = service.state.lock().await;
        let inner = self
            .owner
            .inner
            .lock()
            .map_err(|_| "mesh owner lock poisoned")?;
        let peer = inner
            .peers
            .get(&self.id)
            .ok_or("mesh enrollment retired")?
            .clone();
        live(&self.owner, service, &state, &inner, &peer)?;
        if peer.lane.get().is_some() {
            return Err("mesh lane already started".into());
        }
        let book = inner.store.book()?;
        let local = Local {
            account: self.owner.account,
            local: self.owner.local,
            remote: peer.key,
            local_address: book.address(self.owner.local).map_err(debug)?,
            remote_address: book.address(peer.key).map_err(debug)?,
            initiated_here: state
                .session_routes
                .get(&peer.session)
                .and_then(|r| r.first())
                .ok_or("mesh route missing")?
                .initiated_by_local,
            mtu,
        };
        let mut machine = Negotiation::new(local, rand::random(), Instant::now())?;
        let initial = machine.initial();
        let (outgoing, receiver) = mpsc::channel(QUEUE);
        let lane = Arc::new(Lane {
            machine: Mutex::new(machine),
            outgoing,
            incoming: Mutex::new(VecDeque::new()),
            worker: AsyncMutex::new(Worker::default()),
            error: Mutex::new(None),
        });
        // Install actual ownership before spawn. No await or fallible operation
        // exists between spawning and storing the actual JoinHandle.
        peer.lane
            .set(lane.clone())
            .map_err(|_| "mesh lane already started")?;
        if let Some(control) = initial
            && let Err(error) = wire::control(&peer.app, &peer.session, &control)
                .and_then(|bytes| lane.enqueue(&peer, bytes, Some(control)))
        {
            lane.fail(&peer, error.clone());
            return Err(error);
        }
        let mut worker = lane
            .worker
            .try_lock()
            .map_err(|_| "new mesh worker unexpectedly locked")?;
        let weak = Arc::downgrade(&self.owner);
        let service = service.clone();
        let owned_peer = peer.clone();
        let owned_lane = lane.clone();
        // Construct before spawn: even cancellation before first task poll or
        // panic closes this exact admission. JoinError still retains debt.
        let close_admission = CloseAdmission(peer.gate.clone());
        worker.join = Some(tokio::spawn(async move {
            let _close_admission = close_admission;
            run(weak, service, owned_peer, owned_lane, receiver).await
        }));
        Ok(())
    }
    /// Success means bounded local queue admission, not delivery. lane_failure
    /// exposes later operation failure; retire proves local worker/count drain.
    pub(in crate::service::device_mesh) async fn send_packet(
        &self,
        service: &CenteralService,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let state = service.state.lock().await;
        let inner = self
            .owner
            .inner
            .lock()
            .map_err(|_| "mesh owner lock poisoned")?;
        let peer = inner.peers.get(&self.id).ok_or("mesh enrollment retired")?;
        live(&self.owner, service, &state, &inner, peer)?;
        let lane = peer.lane.get().ok_or("mesh lane absent")?;
        let machine = lane
            .machine
            .lock()
            .map_err(|_| "mesh negotiation lock poisoned")?;
        let agreement = machine.ready().ok_or("mesh negotiation pending")?;
        if bytes.len() > usize::from(agreement.mtu) {
            return Err("mesh packet exceeds agreed MTU".into());
        }
        peer.policy.validate(&bytes, false).map_err(debug)?;
        let encoded = wire::packet(
            &peer.app,
            &peer.session,
            agreement.initiator_nonce,
            agreement.responder_nonce,
            &bytes,
        )?;
        lane.enqueue(peer, encoded, None)
    }
    /// Queued bytes are revalidated on native dequeue. A raw queue entry carries
    /// no permission and no owner-retaining Packet cycle.
    pub(in crate::service::device_mesh) async fn receive_packet(
        &self,
        service: &CenteralService,
    ) -> Result<Option<Packet>> {
        let bytes = {
            let inner = self
                .owner
                .inner
                .lock()
                .map_err(|_| "mesh owner lock poisoned")?;
            let peer = inner.peers.get(&self.id).ok_or("mesh enrollment retired")?;
            let lane = peer.lane.get().ok_or("mesh lane absent")?;
            if lane
                .machine
                .lock()
                .map_err(|_| "mesh negotiation lock poisoned")?
                .ready()
                .is_none()
            {
                return Ok(None);
            }
            lane.incoming
                .lock()
                .map_err(|_| "mesh receive lock poisoned")?
                .pop_front()
        };
        match bytes {
            Some(bytes) => self.packet(service, bytes, true).await.map(Some),
            None => Ok(None),
        }
    }
}
impl Owner {
    pub(super) async fn reap_closed_lanes(&self) -> Result<()> {
        let closed = {
            let inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
            inner
                .peers
                .iter()
                .filter(|(_, peer)| {
                    peer.gate.value.load(Ordering::Acquire) & CLOSED != 0 && peer.gate.count() == 0
                })
                .map(|(id, peer)| (*id, peer.clone()))
                .collect::<Vec<_>>()
        };
        for (id, peer) in closed {
            if let Some(lane) = peer.lane.get() {
                lane.join().await?;
            }
            let mut inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
            if inner
                .peers
                .get(&id)
                .is_some_and(|same| Arc::ptr_eq(same, &peer))
                && peer.gate.count() == 0
            {
                inner.peers.remove(&id);
            }
        }
        Ok(())
    }
    pub(in crate::service::device_mesh) async fn receive_mesh(
        &self,
        service: &CenteralService,
        key: [u8; 32],
        generation: u64,
        bytes: &[u8],
    ) -> Result<()> {
        let frame = wire::decode(bytes)?;
        let state = service.state.lock().await;
        let inner = self.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
        let peer = inner
            .peers
            .values()
            .find(|p| {
                p.key == key
                    && p.generation == generation
                    && p.app == frame.app
                    && p.session == frame.session
            })
            .ok_or("mesh enrollment absent")?;
        live(self, service, &state, &inner, peer)?;
        let lane = peer.lane.get().ok_or("mesh lane absent")?;
        let result: Result<()> = (|| {
            let mut machine = lane
                .machine
                .lock()
                .map_err(|_| "mesh negotiation lock poisoned")?;
            match frame.body {
                wire::Body::Control(control) => {
                    if let Some(reply) = machine.receive(control, Instant::now())? {
                        lane.enqueue(
                            peer,
                            wire::control(&peer.app, &peer.session, &reply)?,
                            Some(reply),
                        )?;
                    }
                    if machine.ready().is_some() {
                        peer.negotiated.store(true, Ordering::Release);
                    }
                }
                wire::Body::Packet {
                    first,
                    second,
                    bytes,
                } => {
                    let agreement = machine
                        .incoming_agreement()
                        .ok_or("mesh negotiation pending")?;
                    if first != agreement.initiator_nonce
                        || second != agreement.responder_nonce
                        || bytes.len() > usize::from(agreement.mtu)
                    {
                        return Err("mesh datagram agreement mismatch".into());
                    }
                    peer.policy.validate(bytes, true).map_err(debug)?;
                    let mut incoming = lane
                        .incoming
                        .lock()
                        .map_err(|_| "mesh receive lock poisoned")?;
                    if incoming.len() >= QUEUE {
                        return Err("mesh receive queue full".into());
                    }
                    incoming.push_back(bytes.to_vec());
                }
            }
            Ok(())
        })();
        if let Err(error) = &result {
            lane.fail(peer, error.clone());
        }
        result
    }
}

async fn closed(gate: &Gate) {
    loop {
        let changed = gate.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if gate.value.load(Ordering::Acquire) & CLOSED != 0 {
            return;
        }
        changed.await;
    }
}
async fn run(
    owner: Weak<Owner>,
    service: CenteralService,
    peer: Arc<Peer>,
    lane: Arc<Lane>,
    mut receiver: mpsc::Receiver<Work>,
) -> Result<()> {
    let result = run_inner(owner, &service, &peer, &lane, &mut receiver).await;
    receiver.close();
    while receiver.try_recv().is_ok() {}
    lane.incoming
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    if let Err(error) = &result {
        lane.fail(&peer, error.clone());
    }
    result
}
async fn run_inner(
    owner: Weak<Owner>,
    service: &CenteralService,
    peer: &Peer,
    lane: &Lane,
    receiver: &mut mpsc::Receiver<Work>,
) -> Result<()> {
    let mut retry = tokio::time::interval(Duration::from_secs(1));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let (deadline, ready) = {
            let machine = lane
                .machine
                .lock()
                .map_err(|_| "mesh negotiation lock poisoned")?;
            (machine.deadline(), machine.ready().is_some())
        };
        let work = tokio::select! {
            biased;
            _=closed(&peer.gate)=>return Ok(()),
            _=tokio::time::sleep_until(deadline.into()),if !ready=>{
                if lane.machine.lock().map_err(|_| "mesh negotiation lock poisoned")?.ready().is_some() { continue; }
                return Err("mesh negotiation deadline elapsed".into());
            },
            work=receiver.recv()=>match work {Some(work)=>work,None=>return Ok(())},
            _=retry.tick(),if !ready=>{
                let control=lane.machine.lock().map_err(|_|"mesh negotiation lock poisoned")?.replay();
                let Some(control)=control else {continue;};
                let bytes=Arc::from(wire::control(&peer.app,&peer.session,&control)?);
                peer.gate.enter()?;
                Work{bytes,control:Some(control),_count:Count(peer.gate.clone())}
            }
        };
        let network = service.network.as_ref().ok_or("mesh network absent")?;
        let reservation =
            network.reserve_shared(peer.key, Some(peer.generation), work.bytes.clone());
        tokio::pin!(reservation);
        let mut enforce_deadline = !ready;
        let reservation = loop {
            tokio::select! {
                biased;
                _ = closed(&peer.gate) => return Ok(()),
                _ = tokio::time::sleep_until(deadline.into()), if enforce_deadline => {
                    if lane.machine.lock().map_err(|_| "mesh negotiation lock poisoned")?.ready().is_some() {
                        enforce_deadline = false;
                        continue;
                    }
                    return Err("mesh negotiation deadline elapsed".into());
                },
                result = &mut reservation => break result,
            }
        };
        let reserved = match reservation {
            Ok(reserved) => reserved,
            Err(_) if peer.gate.value.load(Ordering::Acquire) & CLOSED != 0 => return Ok(()),
            Err(error) => return Err(error),
        };
        let mut pending = {
            let state = service.state.lock().await;
            let owner = owner.upgrade().ok_or("mesh owner ended")?;
            let inner = owner.inner.lock().map_err(|_| "mesh owner lock poisoned")?;
            if peer.gate.value.load(Ordering::Acquire) & CLOSED != 0 {
                return Ok(());
            }
            live(&owner, service, &state, &inner, peer)?;
            {
                let machine = lane
                    .machine
                    .lock()
                    .map_err(|_| "mesh negotiation lock poisoned")?;
                if machine.ready().is_none() && Instant::now() >= machine.deadline() {
                    return Err("mesh negotiation deadline elapsed".into());
                }
            }
            // Exact generation validation/enqueue is synchronous while current
            // local policy is held; no intervening authorization await.
            reserved.commit()?.retain()
        };
        // Never select cancellation/deadline against committed sender settlement.
        // The original retained worker and count survive a cancelled join waiter.
        pending.settle().await?;
        if let Some(control) = &work.control {
            let mut machine = lane
                .machine
                .lock()
                .map_err(|_| "mesh negotiation lock poisoned")?;
            machine.written(control, Instant::now())?;
            if machine.ready().is_some() {
                peer.negotiated.store(true, Ordering::Release);
            }
        }
        drop(work);
    }
}

#[cfg(test)]
#[path = "lane_tests.rs"]
mod tests;
