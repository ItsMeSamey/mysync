//! One rollback-only registration on one authenticated physical relay connection.
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::sync::{Notify, OwnedSemaphorePermit};
use tokio::time::Instant;

pub(crate) type RefreshWire = [Option<SocketAddrV4>; 8];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutboundRoute {
    ExistingAdvertisement,
    RefreshAdvertisement,
}

pub(crate) struct RefreshPath {
    pub(crate) local: peeroxide::LateLanRefreshSnapshot,
    pub(crate) remote: RefreshWire,
}

pub(crate) const WINDOW: Duration = Duration::from_secs(5);
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Attempt {
    pub(crate) epoch: u64,
    pub(crate) nonce: [u8; 16],
}

pub(crate) struct Session {
    pub(crate) transport: peeroxide::LateLanRearm,
    state: Mutex<State>,
    changed: Notify,
    #[cfg(test)]
    refresh_reply_pause: Mutex<Option<RefreshReplyPause>>,
    pub(crate) staging: tokio::sync::Semaphore,
}

#[derive(Default)]
struct State {
    closed: bool,
    sent: bool,
    activate_sent: bool,
    activate_received: bool,
    refresh_sent: bool,
    refresh_received: bool,
    received: bool,
    last_offer: u64,
    network_epoch: u64,
    pending: Option<Reservation>,
    superseded_inbound: Option<(Attempt, Instant)>,
}

#[cfg(test)]
struct RefreshReplyPause {
    entered: oneshot::Sender<(Attempt, Instant)>,
    resume: oneshot::Receiver<()>,
}

struct Reservation {
    id: Attempt,
    outbound: bool,
    refreshed: bool,
    deadline: Instant,
    refresh_reply: Option<oneshot::Sender<RefreshWire>>,
    refresh_path: Option<Arc<RefreshPath>>,
    stage: Option<peeroxide::LateLanStage>,
    signals: Option<ProofSignals>,
    _slot: Arc<OwnedSemaphorePermit>,
}

impl Reservation {
    fn matches_refresh(&self, id: Attempt, outbound: bool) -> bool {
        self.refreshed
            && self.id == id
            && self.outbound == outbound
            && Instant::now() < self.deadline
    }
}

struct ProofSignals {
    ready: Option<tokio::sync::oneshot::Sender<[u8; 16]>>,
    receipt: Option<tokio::sync::oneshot::Sender<[u8; 32]>>,
    _cancel: tokio::sync::oneshot::Sender<()>,
}

pub(crate) struct ProofInputs {
    pub(crate) ready: tokio::sync::oneshot::Receiver<[u8; 16]>,
    pub(crate) receipt: tokio::sync::oneshot::Receiver<[u8; 32]>,
    pub(crate) cancel: tokio::sync::oneshot::Receiver<()>,
}

impl State {
    fn negotiated(&self, refreshed: bool) -> bool {
        !self.closed
            && if refreshed {
                self.refresh_sent && self.refresh_received
            } else {
                self.sent && self.received
            }
    }

    fn outbound_route(&self) -> Option<OutboundRoute> {
        if self.negotiated(true) {
            Some(OutboundRoute::RefreshAdvertisement)
        } else if self.negotiated(false) {
            Some(OutboundRoute::ExistingAdvertisement)
        } else {
            None
        }
    }

    fn activates(&self, refreshed: bool) -> bool {
        self.negotiated(refreshed) && (refreshed || (self.activate_sent && self.activate_received))
    }

    fn reserve(
        &mut self,
        id: Attempt,
        outbound: bool,
        accept_crossed: bool,
        refreshed: bool,
        supersedes: Option<Attempt>,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Option<Instant> {
        if self.closed
            || !self.negotiated(refreshed)
            || (outbound && id.epoch != self.network_epoch)
            || (!outbound && id.epoch <= self.last_offer)
        {
            return None;
        }
        if !outbound {
            self.last_offer = id.epoch;
        }
        if let Some(pending) = &self.pending {
            let exact_supersession = refreshed
                && !outbound
                && pending.refreshed
                && pending.outbound
                && supersedes == Some(pending.id);
            if !exact_supersession && !(accept_crossed && !outbound && pending.outbound) {
                return None;
            }
        }
        // Both peers may refresh at once. The smaller authenticated transport key's
        // outgoing proposal wins. Dropping the other registration keeps its relay live.

        let deadline = Instant::now() + WINDOW;
        self.pending = Some(Reservation {
            id,
            outbound,
            refreshed,
            deadline,
            refresh_reply: None,
            refresh_path: None,
            stage: None,
            signals: None,
            _slot: slot,
        });
        Some(deadline)
    }
}

impl Session {
    pub(super) fn new(transport: peeroxide::LateLanRearm) -> Arc<Self> {
        Arc::new(Self {
            transport,
            state: Mutex::default(),
            changed: Notify::new(),
            #[cfg(test)]
            refresh_reply_pause: Mutex::default(),
            staging: tokio::sync::Semaphore::new(1),
        })
    }

    pub(crate) fn hello(&self, sent: bool, enabled: bool, activate: bool, refresh: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if sent {
            state.sent = enabled;
            state.activate_sent = activate;
            state.refresh_sent = refresh;
        } else {
            state.received = enabled;
            state.activate_received = activate;
            state.refresh_received = refresh;
        }
        if state.pending.as_ref().is_some_and(|p| {
            !state.negotiated(p.refreshed) || (p.signals.is_some() && !state.activates(p.refreshed))
        }) {
            state.pending.take();
        }
    }

    pub(crate) fn network_changed(&self, epoch: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if epoch <= state.network_epoch {
            return false;
        }
        state.network_epoch = epoch;
        state
            .superseded_inbound
            .take_if(|(_, deadline)| *deadline <= Instant::now());
        if let Some(pending) = state.pending.take()
            && pending.refreshed
            && !pending.outbound
            && pending.deadline > Instant::now()
        {
            state.superseded_inbound = Some((pending.id, pending.deadline));
        }
        state.outbound_route().is_some()
    }

    pub(crate) fn outbound_route(&self) -> Option<OutboundRoute> {
        self.state.lock().ok()?.outbound_route()
    }

    #[cfg(test)]
    pub(crate) fn arm_refresh_reply_pause(
        &self,
    ) -> (oneshot::Receiver<(Attempt, Instant)>, oneshot::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let mut pause = self.refresh_reply_pause.lock().unwrap();
        assert!(
            pause
                .replace(RefreshReplyPause { entered, resume })
                .is_none()
        );
        (observed, release)
    }

    #[cfg(test)]
    pub(crate) async fn pause_refresh_reply(&self, id: Attempt) {
        let pause = self.refresh_reply_pause.lock().unwrap().take();
        if let Some(RefreshReplyPause { entered, resume }) = pause {
            let _ = entered.send((id, Instant::now()));
            let _ = resume.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn refresh_attempt_deadline(&self, id: Attempt, outbound: bool) -> Option<Instant> {
        self.state
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .filter(|pending| pending.matches_refresh(id, outbound))
            .map(|pending| pending.deadline)
    }

    #[cfg(test)]
    pub(crate) fn refresh_in_progress(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .is_some_and(|p| p.refreshed)
    }

    #[cfg(test)]
    pub(crate) fn observed_network_epoch(&self) -> u64 {
        self.state.lock().unwrap().network_epoch
    }

    pub(crate) fn negotiated(&self, refreshed: bool) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.negotiated(refreshed))
    }

    pub(crate) fn activates(&self) -> bool {
        self.state.lock().is_ok_and(|state| state.activates(false))
    }

    pub(crate) fn superseded_inbound(&self, id: Attempt) -> Option<Attempt> {
        let state = self.state.lock().ok()?;
        if !state.pending.as_ref()?.matches_refresh(id, true) {
            return None;
        }
        let (stale, deadline) = state.superseded_inbound?;
        (Instant::now() < deadline).then_some(stale)
    }

    pub(crate) fn reserve_refresh_request(
        &self,
        id: Attempt,
        accept_crossed: bool,
        supersedes: Option<Attempt>,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Option<Instant> {
        let mut state = self.state.lock().ok()?;
        let deadline = state.reserve(id, false, accept_crossed, true, supersedes, slot)?;
        self.changed.notify_one();
        Some(deadline)
    }

    pub(crate) fn expect_refresh_reply(
        &self,
        id: Attempt,
    ) -> Option<oneshot::Receiver<RefreshWire>> {
        let mut state = self.state.lock().ok()?;
        let pending = state
            .pending
            .as_mut()
            .filter(|p| p.matches_refresh(id, true))?;
        let (reply, received) = oneshot::channel();
        pending.refresh_reply = Some(reply);
        Some(received)
    }

    pub(crate) fn receive_refresh_reply(&self, id: Attempt, candidates: RefreshWire) {
        if let Ok(mut state) = self.state.lock()
            && let Some(reply) = state
                .pending
                .as_mut()
                .filter(|p| p.matches_refresh(id, true))
                .and_then(|p| p.refresh_reply.take())
        {
            let _ = reply.send(candidates);
        }
    }

    pub(crate) fn keep_refresh_path(&self, id: Attempt, path: Arc<RefreshPath>) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(pending) = state
            .pending
            .as_mut()
            .filter(|p| p.matches_refresh(id, false))
        else {
            return false;
        };
        pending.refresh_path = Some(path);
        true
    }

    pub(crate) fn take_refresh_path(
        &self,
        id: Attempt,
    ) -> Option<(Instant, Arc<RefreshPath>, Arc<OwnedSemaphorePermit>)> {
        let mut state = self.state.lock().ok()?;
        let pending = state
            .pending
            .as_mut()
            .filter(|p| p.matches_refresh(id, false))?;
        Some((
            pending.deadline,
            pending.refresh_path.take()?,
            pending._slot.clone(),
        ))
    }

    pub(crate) fn with_refresh<T>(
        &self,
        id: Attempt,
        outbound: bool,
        op: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let state = self.state.lock().ok()?;
        if !state.negotiated(true) || !state.pending.as_ref()?.matches_refresh(id, outbound) {
            return None;
        }
        op()
    }

    pub(crate) fn proof_inputs(
        &self,
        id: Attempt,
        outbound: bool,
        refreshed: bool,
    ) -> Option<ProofInputs> {
        let mut state = self.state.lock().ok()?;
        if !state.activates(refreshed) {
            return None;
        }
        let p = state.pending.as_mut().filter(|p| {
            p.id == id && p.outbound == outbound && p.refreshed == refreshed && p.signals.is_none()
        })?;
        let (ready_tx, ready) = tokio::sync::oneshot::channel();
        let (receipt_tx, receipt) = tokio::sync::oneshot::channel();
        let (cancel_tx, cancel) = tokio::sync::oneshot::channel();
        p.signals = Some(ProofSignals {
            ready: Some(ready_tx),
            receipt: Some(receipt_tx),
            _cancel: cancel_tx,
        });
        Some(ProofInputs {
            ready,
            receipt,
            cancel,
        })
    }

    pub(crate) fn ready(&self, id: Attempt, refreshed: bool, cookie: [u8; 16]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = state
            .pending
            .as_mut()
            .filter(|p| p.id == id && p.outbound && p.refreshed == refreshed)
            .and_then(|p| p.signals.as_mut()?.ready.take())
        {
            let _ = tx.send(cookie);
        }
    }

    pub(crate) fn receipt(&self, id: Attempt, outbound: bool, refreshed: bool, secret: [u8; 32]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = state
            .pending
            .as_mut()
            .filter(|p| p.id == id && p.outbound == outbound && p.refreshed == refreshed)
            .and_then(|p| p.signals.as_mut()?.receipt.take())
        {
            let _ = tx.send(secret);
        }
    }

    pub(crate) fn with_proof<T>(
        &self,
        id: Attempt,
        outbound: bool,
        refreshed: bool,
        op: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let state = self.state.lock().ok()?;
        let p = state.pending.as_ref()?;
        if !state.activates(refreshed)
            || p.refreshed != refreshed
            || p.id != id
            || p.outbound != outbound
            || p.signals.is_none()
            || p.deadline <= Instant::now()
        {
            return None;
        }
        op()
    }

    pub(crate) async fn offer(&self) -> Option<(SocketAddr, SocketAddr)> {
        if !self.negotiated(false) {
            return None;
        }
        self.transport.select().await
    }

    pub(crate) fn reserve(
        &self,
        id: Attempt,
        outbound: bool,
        accept_crossed: bool,
        refreshed: bool,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Option<Instant> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = state.reserve(id, outbound, accept_crossed, refreshed, None, slot)?;
        self.changed.notify_one();
        Some(deadline)
    }

    pub(crate) async fn stage(
        &self,
        id: Attempt,
        outbound: bool,
        deadline: Instant,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> bool {
        let Ok(_turn) = self.staging.acquire().await else {
            return false;
        };
        let valid = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .as_ref()
            .is_some_and(|p| {
                p.id == id && p.outbound == outbound && !p.refreshed && p.deadline == deadline
            });
        if !valid || Instant::now() >= deadline {
            return false;
        }
        let Some(stage) = self.transport.stage(local, remote).await else {
            return false;
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = state.pending.as_mut()
            && p.id == id
            && p.outbound == outbound
            && !p.refreshed
            && p.deadline == deadline
            && Instant::now() < deadline
        {
            p.stage = Some(stage);
            return true;
        }
        false
    }

    pub(crate) fn publish(
        &self,
        id: Attempt,
        outbound: bool,
        send: super::ReservedPeerFrame,
    ) -> Option<super::PendingPeerFrame> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let p = state.pending.as_ref()?;
        if p.id != id
            || p.outbound != outbound
            || p.refreshed
            || !p
                .stage
                .as_ref()
                .is_some_and(peeroxide::LateLanStage::is_current)
            || p.deadline <= Instant::now()
        {
            return None;
        }
        send.commit().ok()
    }

    pub(crate) fn finish(&self, id: Attempt, outbound: bool, refreshed: bool) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .take_if(|p| p.id == id && p.outbound == outbound && p.refreshed == refreshed)
            .is_some()
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.pending.take();
        state.superseded_inbound.take();
        self.changed.notify_one();
    }

    pub(super) async fn expire(&self) {
        loop {
            let deadline = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.pending.take_if(|p| p.deadline <= Instant::now());
                state.pending.as_ref().map(|p| p.deadline)
            };
            match deadline {
                Some(at) => {
                    tokio::select! { _ = tokio::time::sleep_until(at) => {}, _ = self.changed.notified() => {} }
                }
                None => self.changed.notified().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilateral_refresh_bypasses_legacy_even_when_both_advertised_originals() {
        let mut state = State {
            sent: true,
            received: true,
            ..State::default()
        };
        assert_eq!(
            state.outbound_route(),
            Some(OutboundRoute::ExistingAdvertisement)
        );
        state.refresh_sent = true;
        assert_eq!(
            state.outbound_route(),
            Some(OutboundRoute::ExistingAdvertisement)
        );
        state.refresh_received = true;
        assert_eq!(
            state.outbound_route(),
            Some(OutboundRoute::RefreshAdvertisement)
        );
    }

    #[test]
    fn fresh_exchange_requires_bilateral_hello_and_rejects_stale_epochs() {
        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = || Arc::new(permits.clone().try_acquire_owned().unwrap());
        let mut state = State {
            refresh_sent: true,
            network_epoch: 9,
            ..State::default()
        };
        let current = Attempt {
            epoch: 9,
            nonce: [1; 16],
        };
        let stale = Attempt {
            epoch: 8,
            nonce: [2; 16],
        };
        assert!(
            state
                .reserve(current, true, false, true, None, slot())
                .is_none()
        );
        state.refresh_received = true;
        assert!(
            state
                .reserve(stale, true, false, true, None, slot())
                .is_none()
        );
        assert!(
            state
                .reserve(current, true, false, false, None, slot())
                .is_none()
        );
        assert!(
            state
                .reserve(current, true, false, true, None, slot())
                .is_some()
        );
        assert!(
            state
                .pending
                .as_ref()
                .unwrap()
                .matches_refresh(current, true)
        );
        assert!(
            !state
                .pending
                .as_ref()
                .unwrap()
                .matches_refresh(current, false)
        );
        assert!(!state.pending.as_ref().unwrap().matches_refresh(stale, true));
        state.pending.take();
        assert_eq!(permits.available_permits(), 1);
    }

    #[test]
    fn newer_refresh_supersedes_only_the_exact_outbound_attempt() {
        let permits = Arc::new(tokio::sync::Semaphore::new(4));
        let slot = || Arc::new(permits.clone().try_acquire_owned().unwrap());
        let own = Attempt {
            epoch: 7,
            nonce: [1; 16],
        };
        let other = Attempt {
            epoch: 7,
            nonce: [2; 16],
        };
        let request = Attempt {
            epoch: 4,
            nonce: [3; 16],
        };
        let replay = Attempt {
            epoch: 3,
            nonce: [4; 16],
        };
        let mut state = State {
            refresh_sent: true,
            refresh_received: true,
            network_epoch: own.epoch,
            last_offer: replay.epoch,
            ..State::default()
        };
        assert!(
            state
                .reserve(own, true, false, true, None, slot())
                .is_some()
        );
        assert!(
            state
                .reserve(replay, false, false, true, Some(own), slot())
                .is_none()
        );
        assert!(
            state
                .reserve(request, false, false, true, Some(other), slot())
                .is_none()
        );
        assert!(
            state
                .pending
                .as_ref()
                .is_some_and(|p| p.matches_refresh(own, true))
        );
        let later = Attempt {
            epoch: 5,
            nonce: [5; 16],
        };
        assert!(
            state
                .reserve(later, false, false, true, Some(own), slot())
                .is_some()
        );
        assert!(
            state
                .pending
                .as_ref()
                .is_some_and(|p| p.matches_refresh(later, false))
        );
        state.pending.take();
        assert_eq!(permits.available_permits(), 4);
    }

    #[test]
    fn crossed_network_refreshes_keep_one_offer_and_reject_a_delayed_duplicate() {
        let permits = Arc::new(tokio::sync::Semaphore::new(4));
        let slot = || Arc::new(permits.clone().try_acquire_owned().unwrap());
        let state = || State {
            sent: true,
            received: true,
            network_epoch: 2,
            ..State::default()
        };
        let (mut smaller, mut larger) = (state(), state());
        let first = Attempt {
            epoch: 2,
            nonce: [1; 16],
        };
        let second = Attempt {
            epoch: 2,
            nonce: [2; 16],
        };
        assert!(
            smaller
                .reserve(first, true, false, false, None, slot())
                .is_some()
        );
        assert!(
            larger
                .reserve(second, true, false, false, None, slot())
                .is_some()
        );
        assert!(
            smaller
                .reserve(second, false, false, false, None, slot())
                .is_none()
        );
        assert!(
            larger
                .reserve(first, false, true, false, None, slot())
                .is_some()
        );
        assert!(
            smaller
                .pending
                .as_ref()
                .is_some_and(|p| p.id == first && p.outbound)
        );
        assert!(
            larger
                .pending
                .as_ref()
                .is_some_and(|p| p.id == first && !p.outbound)
        );
        smaller.pending.take();
        larger.pending.take();
        assert!(
            larger
                .reserve(first, false, true, false, None, slot())
                .is_none()
        );
        assert_eq!(permits.available_permits(), 4);
    }
}
