//! Retained local setup ownership; private HyperDHT integration candidate.
//!
//! This module does not choose a route, authorize a retry, or own the DHT socket.
//! Every entry is reserved before raw stream creation. Dropping a constructor
//! requests ordinary stream destruction, while the registry retains its actual
//! processor handle until a later borrowed join completes.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use libudx::{UdxAsyncStream, UdxRuntime, UdxSetupCleanup, UdxSocket, UdxStream, UdxStreamControl};
use tokio::sync::Mutex as AsyncMutex;

use super::HyperDhtError;
use super::forwarding_retirement::{ForwardingGroup, ForwardingGuard};

fn ownership_error(message: &str) -> HyperDhtError {
    HyperDhtError::StreamEstablishment(message.to_owned())
}

#[derive(Default)]
struct RegistryState {
    closed: bool,
    entries: Vec<Arc<Entry>>,
    forwarding: Vec<Arc<ForwardingGroup>>,
}

pub(super) struct SetupRegistry {
    state: Mutex<RegistryState>,
    active_connections: Arc<Mutex<Vec<UdxStreamControl>>>,
    #[cfg(test)]
    observation: Mutex<Option<Vec<SetupObservation>>>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(super) enum SetupObservation {
    Selected {
        preferred: bool,
        endpoint: SocketAddr,
        peer: [u8; 32],
        stream_id: u32,
        transcript: [u8; 64],
    },
    Failed {
        stream_id: u32,
        cleanup_confirmed: bool,
        transport_interrupted: bool,
    },
    Overflow,
}

#[derive(Default)]
struct Resources {
    raw: Option<UdxStream>,
    cleanup: Option<UdxSetupCleanup>,
    connect_started: bool,
    connect_finished: bool,
    connect_succeeded: bool,
    retired: bool,
    ownership_debt: Option<String>,
    // Borrowed shared socket: keep it alive, never close it from setup cleanup.
    socket: Option<UdxSocket>,
}

struct Entry {
    resources: AsyncMutex<Resources>,
    control: Mutex<Option<UdxStreamControl>>,
    cancelled: AtomicBool,
    producer_finished: AtomicBool,
}

impl Entry {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(control) = self
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            control.destroy();
        }
    }

    fn finish_producer(&self) {
        self.producer_finished.store(true, Ordering::Release);
    }

    async fn join(&self) -> Result<(), HyperDhtError> {
        if !self.cancelled.load(Ordering::Acquire) {
            return Err(ownership_error(
                "setup retirement requires closed admission",
            ));
        }
        // create_stream and raw connect currently never yield internally. The
        // resource mutex covers every started processor. A reservation whose
        // caller was never polled is empty and needs no caller cooperation;
        // a later caller poll observes cancellation before starting anything.
        let mut resources = self.resources.lock().await;
        if resources.retired {
            return Ok(());
        }
        if let Some(debt) = &resources.ownership_debt {
            return Err(ownership_error(debt));
        }
        let connect_unfinished = resources.connect_started && !resources.connect_finished;
        // Recover the retained raw builder before deciding its ownership
        // outcome, including an unwind after processor creation.
        if let Some(raw) = resources.raw.take() {
            let mut stream = raw.into_async_stream();
            resources.cleanup = stream.take_setup_cleanup();
            stream.control().destroy();
            drop(stream);
            if (resources.connect_succeeded || connect_unfinished) && resources.cleanup.is_none() {
                resources.ownership_debt =
                    Some("started setup processor ownership unavailable".into());
                return Err(ownership_error(
                    "started setup processor ownership unavailable",
                ));
            }
        }
        if connect_unfinished && resources.cleanup.is_none() {
            resources.ownership_debt =
                Some("unfinished raw connect has no recoverable processor owner".into());
            return Err(ownership_error(
                "unfinished raw connect has no recoverable processor owner",
            ));
        }
        if let Some(cleanup) = resources.cleanup.as_mut() {
            cleanup.destroy_and_join().await.map_err(|error| {
                ownership_error(&format!("local setup cleanup remains unresolved: {error}"))
            })?;
        }
        resources.cleanup.take();
        resources.socket.take();
        resources.retired = true;
        Ok(())
    }
}

pub(super) struct SetupGuard {
    registry: Arc<SetupRegistry>,
    entry: Arc<Entry>,
    settled: bool,
}

impl SetupRegistry {
    pub(super) fn new(active_connections: Arc<Mutex<Vec<UdxStreamControl>>>) -> Self {
        Self {
            state: Mutex::new(RegistryState::default()),
            active_connections,
            #[cfg(test)]
            observation: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(super) fn enable_observation(&self) {
        *self.observation.lock().unwrap() = Some(Vec::new());
    }

    #[cfg(test)]
    pub(super) fn observations(&self) -> Vec<SetupObservation> {
        self.observation.lock().unwrap().clone().unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn observe(&self, event: SetupObservation) {
        if let Some(events) = self.observation.lock().unwrap().as_mut() {
            if events.len() < 32 {
                events.push(event);
            } else if !matches!(events.last(), Some(SetupObservation::Overflow)) {
                events.push(SetupObservation::Overflow);
            }
        }
    }

    pub(super) fn reserve(self: &Arc<Self>) -> Result<SetupGuard, HyperDhtError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ownership_error("setup registry ownership unavailable"))?;
        if state.closed {
            return Err(HyperDhtError::Destroyed);
        }
        let entry = Arc::new(Entry {
            resources: AsyncMutex::new(Resources::default()),
            control: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            producer_finished: AtomicBool::new(false),
        });
        state.entries.push(Arc::clone(&entry));
        Ok(SetupGuard {
            registry: Arc::clone(self),
            entry,
            settled: false,
        })
    }

    pub(super) fn begin_forwarding(&self) -> Result<ForwardingGuard, HyperDhtError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ownership_error("setup registry ownership unavailable"))?;
        if state.closed {
            return Err(HyperDhtError::Destroyed);
        }
        let group = Arc::new(ForwardingGroup::default());
        state.forwarding.push(Arc::clone(&group));
        Ok(ForwardingGuard::new(group))
    }

    fn remove_forwarding(&self, group: &Arc<ForwardingGroup>) -> Result<(), HyperDhtError> {
        self.state
            .lock()
            .map_err(|_| ownership_error("setup registry ownership unavailable"))?
            .forwarding
            .retain(|current| !Arc::ptr_eq(current, group));
        Ok(())
    }

    fn remove(&self, entry: &Arc<Entry>) -> Result<(), HyperDhtError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ownership_error("setup registry ownership unavailable"))?;
        state.entries.retain(|current| !Arc::ptr_eq(current, entry));
        Ok(())
    }

    /// Poll abandoned cleanup once; active setup and pending cleanup stay owned.
    pub(super) async fn reap(&self) -> Result<(), HyperDhtError> {
        let forwarding = self
            .state
            .lock()
            .map_err(|_| ownership_error("setup registry ownership unavailable"))?
            .forwarding
            .iter()
            .filter(|group| group.is_closed())
            .cloned()
            .collect::<Vec<_>>();
        let entries = self
            .state
            .lock()
            .map_err(|_| ownership_error("setup registry ownership unavailable"))?
            .entries
            .iter()
            .filter(|entry| {
                entry.producer_finished.load(Ordering::Acquire)
                    && entry.cancelled.load(Ordering::Acquire)
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut first_error = None;
        for group in forwarding {
            let joined = std::future::poll_fn(|cx| {
                let mut join = Box::pin(group.join());
                Poll::Ready(match join.as_mut().poll(cx) {
                    Poll::Ready(result) => Some(result),
                    Poll::Pending => None,
                })
            })
            .await;
            match joined {
                Some(Ok(())) => {
                    if let Err(error) = self.remove_forwarding(&group) {
                        first_error.get_or_insert(error);
                    }
                }
                Some(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                None => {}
            }
        }
        for entry in entries {
            let joined = std::future::poll_fn(|cx| {
                let mut join = Box::pin(entry.join());
                Poll::Ready(match join.as_mut().poll(cx) {
                    Poll::Ready(result) => Some(result),
                    Poll::Pending => None,
                })
            })
            .await;
            match joined {
                Some(Ok(())) => {
                    if let Err(error) = self.remove(&entry) {
                        first_error.get_or_insert(error);
                    }
                }
                Some(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                None => {}
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Close admission and join all reserved producers and local processors.
    /// A cancelled waiter leaves the same entries and handles retained.
    pub(super) async fn close(&self) -> Result<(), HyperDhtError> {
        let (entries, forwarding) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| ownership_error("setup registry ownership unavailable"))?;
            state.closed = true;
            (state.entries.clone(), state.forwarding.clone())
        };
        for group in &forwarding {
            group.close();
        }
        for entry in &entries {
            entry.cancel();
        }
        let mut first_error = None;
        for group in forwarding {
            match group.join().await {
                Ok(()) => {
                    if let Err(error) = self.remove_forwarding(&group) {
                        first_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        for entry in entries {
            match entry.join().await {
                Ok(()) => {
                    if let Err(error) = self.remove(&entry) {
                        first_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl SetupGuard {
    pub(super) async fn connect_raw(
        &mut self,
        runtime: &UdxRuntime,
        socket: &UdxSocket,
        local_id: u32,
        remote_id: u32,
        address: SocketAddr,
    ) -> Result<UdxAsyncStream, HyperDhtError> {
        if self.entry.cancelled.load(Ordering::Acquire) {
            return Err(HyperDhtError::Destroyed);
        }
        let mut raw = runtime.create_stream(local_id).await?;
        raw.set_framed(true);
        // No processor exists before this lock: only connect starts it.
        let mut resources = self.entry.resources.lock().await;
        if self.entry.cancelled.load(Ordering::Acquire) {
            return Err(HyperDhtError::Destroyed);
        }
        *self.entry.control.lock().unwrap_or_else(|e| e.into_inner()) = Some(raw.control());
        resources.socket = Some(socket.clone());
        resources.raw = Some(raw);
        resources.connect_started = true;
        let connected = resources
            .raw
            .as_ref()
            .expect("retained raw stream")
            .connect(socket, remote_id, address)
            .await;
        resources.connect_finished = true;
        resources.connect_succeeded = connected.is_ok();
        connected?;
        let mut stream = resources
            .raw
            .take()
            .expect("retained raw stream")
            .into_async_stream();
        resources.cleanup = stream.take_setup_cleanup();
        if resources.cleanup.is_none() {
            stream.control().destroy();
            resources.ownership_debt = Some("started setup processor ownership unavailable".into());
            return Err(ownership_error(
                "started setup processor ownership unavailable",
            ));
        }
        if self.entry.cancelled.load(Ordering::Acquire) {
            stream.control().destroy();
            return Err(HyperDhtError::Destroyed);
        }
        // No further raw processor can be created by this reservation. Shutdown
        // can now join it even if the caller stops polling its protocol future.
        self.entry.finish_producer();
        Ok(stream)
    }

    /// Retain a responder's listening processor before encrypted header setup.
    pub(super) async fn listen_raw(
        &mut self,
        runtime: &UdxRuntime,
        socket: &UdxSocket,
        local_id: u32,
        remote_id: u32,
    ) -> Result<UdxAsyncStream, HyperDhtError> {
        if self.entry.cancelled.load(Ordering::Acquire) {
            return Err(HyperDhtError::Destroyed);
        }
        let mut raw = runtime.create_stream(local_id).await?;
        raw.set_framed(true);
        let mut resources = self.entry.resources.lock().await;
        if self.entry.cancelled.load(Ordering::Acquire) {
            return Err(HyperDhtError::Destroyed);
        }
        *self.entry.control.lock().unwrap_or_else(|e| e.into_inner()) = Some(raw.control());
        resources.socket = Some(socket.clone());
        resources.raw = Some(raw);
        resources.connect_started = true;
        // This existing operation is synchronous: it installs the processor
        // handle before returning. Keep the raw owner through errors/unwind.
        let listening = resources
            .raw
            .as_ref()
            .expect("retained responder stream")
            .set_firewall_hook(socket, remote_id, |_, _, _| true);
        resources.connect_finished = true;
        resources.connect_succeeded = listening.is_ok();
        listening?;
        let mut stream = resources
            .raw
            .take()
            .expect("retained responder stream")
            .into_async_stream();
        resources.cleanup = stream.take_setup_cleanup();
        if resources.cleanup.is_none() {
            stream.control().destroy();
            resources.ownership_debt =
                Some("started responder processor ownership unavailable".into());
            return Err(ownership_error(
                "started responder processor ownership unavailable",
            ));
        }
        if self.entry.cancelled.load(Ordering::Acquire) {
            stream.control().destroy();
            return Err(HyperDhtError::Destroyed);
        }
        self.entry.finish_producer();
        Ok(stream)
    }

    pub(super) async fn failed(&mut self) -> Result<(), HyperDhtError> {
        self.entry.cancel();
        self.entry.finish_producer();
        self.entry.join().await?;
        self.registry.remove(&self.entry)?;
        self.settled = true;
        Ok(())
    }

    /// Must be called immediately before returning the connection, with no await
    /// between this publication decision and returning the owned result.
    pub(super) fn publish(&mut self) -> Result<(), HyperDhtError> {
        let mut state = self
            .registry
            .state
            .lock()
            .map_err(|_| ownership_error("setup registry ownership unavailable"))?;
        if state.closed || self.entry.cancelled.load(Ordering::Acquire) {
            return Err(HyperDhtError::Destroyed);
        }
        let mut resources = self
            .entry
            .resources
            .try_lock()
            .map_err(|_| ownership_error("setup publication still has a resource owner"))?;
        let mut active = self
            .registry
            .active_connections
            .lock()
            .map_err(|_| ownership_error("active connection ownership unavailable"))?;
        let control = self
            .entry
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| ownership_error("setup publication has no stream control"))?;
        let cleanup = resources
            .cleanup
            .take()
            .ok_or_else(|| ownership_error("setup publication has no processor owner"))?;
        active.retain(UdxStreamControl::is_connected);
        active.push(control);
        cleanup.release();
        resources.socket.take();
        state
            .entries
            .retain(|current| !Arc::ptr_eq(current, &self.entry));
        self.entry.finish_producer();
        self.settled = true;
        Ok(())
    }
}

impl Drop for SetupGuard {
    fn drop(&mut self) {
        if !self.settled {
            self.entry.cancel();
            self.entry.finish_producer();
        }
    }
}

#[cfg(test)]
#[path = "setup_retirement_tests.rs"]
mod tests;
