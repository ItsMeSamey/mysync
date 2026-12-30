//! Local ownership of a connection episode's queued handshake requests.
//! A terminal actor reply does not prove that remote packets were recalled.

use std::sync::{Arc, Mutex};

use libudx::UdxSocket;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use super::{HyperDhtError, Ipv4Peer};
use crate::rpc::{DhtHandle, HandshakeRequestCompletion, ResponseData, UserRequestParams};

fn debt(message: &str) -> HyperDhtError {
    HyperDhtError::StreamEstablishment(message.to_owned())
}

#[derive(Default)]
struct GroupState {
    closed: bool,
    requests: Vec<Arc<RequestEntry>>,
}

#[derive(Default)]
pub(super) struct ForwardingGroup {
    state: Mutex<GroupState>,
}

struct RequestState {
    task: Option<JoinHandle<HandshakeRequestCompletion>>,
    completion: Option<HandshakeRequestCompletion>,
    settled: bool,
    followup_allowed: bool,
    error: Option<String>,
}

struct RequestEntry {
    state: AsyncMutex<RequestState>,
}

impl RequestEntry {
    async fn join(&self) -> Result<(), HyperDhtError> {
        let mut state = self.state.lock().await;
        if let Some(error) = &state.error {
            return Err(debt(error));
        }
        if let Some(task) = state.task.as_mut() {
            let outcome = task.await;
            state.task.take();
            match outcome {
                Ok(completion) => {
                    state.settled = completion.settled;
                    state.followup_allowed = completion.followup_allowed;
                    state.completion = Some(completion);
                    if !state.settled {
                        state.error =
                            Some("handshake request lost its actor completion receipt".into());
                    }
                }
                Err(error) => {
                    state.error = Some(format!(
                        "handshake request worker did not complete normally: {error}"
                    ));
                }
            }
        }
        if let Some(error) = &state.error {
            Err(debt(error))
        } else if state.settled {
            Ok(())
        } else {
            Err(debt("handshake request has no retained completion"))
        }
    }

    async fn response(&self) -> Result<ResponseData, HyperDhtError> {
        self.join().await?;
        self.state
            .lock()
            .await
            .completion
            .take()
            .ok_or_else(|| debt("handshake response already consumed"))?
            .response
            .map_err(HyperDhtError::from)
    }
}

impl ForwardingGroup {
    pub(super) fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .closed = true;
    }

    pub(super) fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .closed
    }

    pub(super) async fn request(
        &self,
        dht: DhtHandle,
        params: UserRequestParams,
        relay: Ipv4Peer,
        socket: Option<UdxSocket>,
    ) -> Result<ResponseData, HyperDhtError> {
        let entry = self.enroll(async move {
            dht.request_handshake_settled(params, &relay.host, relay.port, socket)
                .await
        })?;
        entry.response().await
    }

    fn enroll(
        &self,
        request: impl std::future::Future<Output = HandshakeRequestCompletion> + Send + 'static,
    ) -> Result<Arc<RequestEntry>, HyperDhtError> {
        let mut group = self
            .state
            .lock()
            .map_err(|_| debt("handshake request enrollment unavailable"))?;
        if group.closed {
            return Err(HyperDhtError::Destroyed);
        }
        // No await between spawning and retained enrollment. Closing the
        // group uses this same mutex, so cannot miss an admitted worker.
        let task = tokio::spawn(request);
        let entry = Arc::new(RequestEntry {
            state: AsyncMutex::new(RequestState {
                task: Some(task),
                completion: None,
                settled: false,
                followup_allowed: false,
                error: None,
            }),
        });
        group.requests.push(Arc::clone(&entry));
        Ok(entry)
    }

    /// Borrow every exact worker after closing enrollment. Cancellation leaves
    /// both handles and observed terminal results in this group.
    pub(super) async fn join(&self) -> Result<(), HyperDhtError> {
        let entries = {
            let group = self
                .state
                .lock()
                .map_err(|_| debt("handshake request ownership unavailable"))?;
            if !group.closed {
                return Err(debt("handshake request enrollment remains open"));
            }
            group.requests.clone()
        };
        let mut first_error = None;
        for entry in entries {
            if let Err(error) = entry.join().await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(super) async fn finish_for_retry(&self) -> Result<(), HyperDhtError> {
        self.close();
        self.join().await?;
        if !self.followup_allowed().await? {
            return Err(debt("handshake actor rejected further connection work"));
        }
        Ok(())
    }

    // Called only after closing/joining this exact group. A false answer is
    // an observed terminal actor refusal, not missing local ownership.
    pub(super) async fn followup_allowed(&self) -> Result<bool, HyperDhtError> {
        let entries = {
            let group = self
                .state
                .lock()
                .map_err(|_| debt("handshake request ownership unavailable"))?;
            if !group.closed {
                return Err(debt("handshake request enrollment remains open"));
            }
            group.requests.clone()
        };
        for entry in entries {
            let state = entry.state.lock().await;
            if !state.settled || state.task.is_some() || state.error.is_some() {
                return Err(debt(
                    "handshake request has no retained terminal owner receipt",
                ));
            }
            if !state.followup_allowed {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The operation owns enrollment; the registry separately owns retirement.
/// Route task clones use the group Arc, not this guard.
pub(super) struct ForwardingGuard {
    group: Arc<ForwardingGroup>,
}

impl ForwardingGuard {
    pub(super) fn new(group: Arc<ForwardingGroup>) -> Self {
        Self { group }
    }
    pub(super) fn group(&self) -> Arc<ForwardingGroup> {
        Arc::clone(&self.group)
    }
}

impl Drop for ForwardingGuard {
    fn drop(&mut self) {
        self.group.close();
    }
}

#[cfg(test)]
#[path = "forwarding_retirement_tests.rs"]
mod tests;
