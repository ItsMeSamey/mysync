//! Process-lifetime ownership for explicitly claimed local host publications.
use super::*;
use centeral_sdk::protocol::{PreparedTunnelPublication, TunnelRegistration};
use centeral_sdk::publication_lease::{
    MAX_PUBLICATION_ADMISSION_MS, PublicationLeaseMessage, write_publication_lease_message,
};

pub(in crate::service) struct PublicationOwner {
    pub(in crate::service) app_id: String,
    pub(in crate::service) tunnel_id: String,
    pub(in crate::service) generation: String,
    pub(in crate::service) endpoint: HostEndpoint,
    abort: watch::Sender<bool>,
    finished: watch::Sender<Option<Result<(), String>>>,
}

impl PublicationOwner {
    fn new(app_id: String, tunnel_id: String, endpoint: HostEndpoint) -> Arc<Self> {
        Arc::new(Self {
            app_id,
            tunnel_id,
            generation: new_id(),
            endpoint,
            abort: watch::channel(false).0,
            finished: watch::channel(None).0,
        })
    }

    pub(in crate::service) fn cancel(&self) {
        self.abort.send_replace(true);
    }

    pub(in crate::service) fn is_cancelled(&self) -> bool {
        *self.abort.borrow()
    }

    pub(in crate::service) async fn wait_finished(&self) -> Result<(), String> {
        let mut finished = self.finished.subscribe();
        loop {
            if let Some(result) = finished.borrow().clone() {
                return result;
            }
            finished
                .changed()
                .await
                .map_err(|_| "Publication lifetime worker stopped without a result".to_owned())?;
        }
    }
}

struct PublicationCompletion {
    runtime: Arc<Runtime>,
    owner: Arc<PublicationOwner>,
    completed: bool,
}

impl PublicationCompletion {
    fn finish(mut self, result: Result<(), String>) {
        self.owner.cancel();
        self.runtime.release_publication_owner(
            &self.owner.app_id,
            &self.owner.tunnel_id,
            &self.owner.generation,
        );
        self.runtime.finish_publication_task(&self.owner, result);
        self.completed = true;
    }
}

impl Drop for PublicationCompletion {
    fn drop(&mut self) {
        if !self.completed {
            // Drop cannot await durable removal. Cancel before releasing the
            // exact runtime owner so an in-flight metadata update cannot revive it.
            self.owner.cancel();
            self.runtime.release_publication_owner(
                &self.owner.app_id,
                &self.owner.tunnel_id,
                &self.owner.generation,
            );
            self.runtime.finish_publication_task(
                &self.owner,
                Err("Publication lifetime worker ended before cleanup completed".into()),
            );
        }
    }
}

impl Runtime {
    fn insert_publication_task(&self, owner: Arc<PublicationOwner>) -> Result<(), String> {
        let mut tables = self.tables();
        if tables.stopped {
            return Err("Provider is stopping".into());
        }
        if tables.publication_tasks.len() >= MAX_ACCOUNT_TUNNELS {
            return Err("Publication lifetime limit reached".into());
        }
        if tables.publication_tasks.contains_key(&owner.generation) {
            return Err("Publication lifetime already exists".into());
        }
        tables
            .publication_tasks
            .insert(owner.generation.clone(), owner);
        Ok(())
    }

    fn finish_publication_task(&self, owner: &PublicationOwner, result: Result<(), String>) {
        let mut tables = self.tables();
        owner.finished.send_replace(Some(result));
        tables.publication_tasks.remove(&owner.generation);
    }

    pub(in crate::service) fn publication_lease_owner(
        &self,
        app_id: &str,
        tunnel_id: &str,
        generation: &str,
    ) -> Option<Arc<PublicationOwner>> {
        self.tables()
            .publication_tasks
            .get(generation)
            .filter(|owner| owner.app_id == app_id && owner.tunnel_id == tunnel_id)
            .cloned()
    }

    pub(in crate::service) fn is_stopping(&self) -> bool {
        self.tables().stopped
    }

    pub(in crate::service) fn publication_owner(
        &self,
        app_id: &str,
        tunnel_id: &str,
    ) -> Option<Arc<PublicationOwner>> {
        self.tables()
            .publications
            .get(&(app_id.into(), tunnel_id.into()))
            .and_then(|publication| publication.owner.clone())
    }

    pub(in crate::service) fn set_claimed_publication(
        &self,
        app_id: &str,
        tunnel_id: &str,
        endpoint: HostEndpoint,
        owner: Arc<PublicationOwner>,
    ) -> Result<(), String> {
        let mut tables = self.tables();
        if tables.stopped || owner.is_cancelled() {
            return Err("Publication lifetime has ended".into());
        }
        if owner.app_id != app_id || owner.tunnel_id != tunnel_id || owner.endpoint != endpoint {
            return Err("Publication lifetime does not match the host endpoint".into());
        }
        if !tables
            .publication_tasks
            .get(&owner.generation)
            .is_some_and(|active| Arc::ptr_eq(active, &owner))
        {
            return Err("Publication lifetime is no longer owned".into());
        }
        let key = (app_id.into(), tunnel_id.into());
        if tables
            .publications
            .get(&key)
            .and_then(|publication| publication.owner.as_ref())
            .is_some_and(|current| current.generation != owner.generation)
        {
            return Err("Another runtime owns this publication".into());
        }
        tables.publications.insert(
            key,
            Publication {
                endpoint,
                owner: Some(owner),
            },
        );
        Ok(())
    }

    pub(in crate::service) fn release_publication_owner(
        &self,
        app_id: &str,
        tunnel_id: &str,
        generation: &str,
    ) {
        let mut tables = self.tables();
        let key = (app_id.into(), tunnel_id.into());
        if tables
            .publications
            .get(&key)
            .and_then(|publication| publication.owner.as_ref())
            .is_some_and(|owner| owner.generation == generation)
            && let Some(publication) = tables.publications.remove(&key)
            && let Some(owner) = publication.owner
        {
            owner.cancel();
        }
    }
}

impl CenteralService {
    pub(in crate::service) async fn prepare_controlled_tunnel_publication(
        &self,
        app_id: &str,
        registration: TunnelRegistration,
    ) -> Response {
        if !validate_resource_id(&registration.id)
            || registration.display_name.trim().is_empty()
            || registration.display_name.trim().len() > MAX_DISPLAY_NAME_BYTES
            || registration.transport != TunnelTransport::Tcp
            || registration.host != "127.0.0.1"
            || registration.port == 0
        {
            return rejected(
                "tunnel",
                "A named controlled local TCP endpoint is required",
            );
        }
        let Some(control_capability) = registration.control_capability.clone() else {
            return rejected("tunnel", "A controlled host capability is required");
        };
        let deadline =
            Instant::now() + Duration::from_millis(u64::from(MAX_PUBLICATION_ADMISSION_MS));
        let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await {
            Ok(listener) => listener,
            Err(error) => return rejected("network", &error.to_string()),
        };
        let port = match listener.local_addr() {
            Ok(address) => address.port(),
            Err(error) => return rejected("network", &error.to_string()),
        };
        let capability = match ControlCapability::generate() {
            Ok(capability) => capability,
            Err(error) => return rejected("runtime", &error.to_string()),
        };
        let endpoint = HostEndpoint {
            port: registration.port,
            capability: control_capability,
        };
        let owner = PublicationOwner::new(app_id.into(), registration.id.clone(), endpoint);
        let prepared = PreparedTunnelPublication {
            generation: owner.generation.clone(),
            lease: HostEndpoint {
                port,
                capability: capability.clone(),
            },
            admission_timeout_ms: u32::try_from(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis(),
            )
            .unwrap_or(MAX_PUBLICATION_ADMISSION_MS)
            .clamp(1, MAX_PUBLICATION_ADMISSION_MS),
            tunnel: TunnelRecord {
                endpoint_protocol: TunnelEndpointProtocol::ControlledStreamV1,
                owner_app: app_id.into(),
                id: registration.id.clone(),
                display_name: registration.display_name.trim().into(),
                transport: TunnelTransport::Tcp,
                host: "127.0.0.1".into(),
                port: registration.port,
                allowed: Vec::new(),
            },
        };
        {
            let _registration = self.controlled.registration_gate.lock().await;
            let _state = self.state.lock().await;
            if let Err(error) = self.controlled.insert_publication_task(owner.clone()) {
                return rejected("publication_admission", &error);
            }
        }
        let completion = PublicationCompletion {
            runtime: self.controlled.clone(),
            owner: owner.clone(),
            completed: false,
        };
        let service = self.clone();
        if !self.controlled.tasks.spawn(async move {
            let result = service
                .run_publication_lease(owner, registration, listener, capability, deadline)
                .await;
            completion.finish(result);
        }) {
            // Rejected futures drop their completion guard as well.
            return rejected("runtime", "Provider is stopping");
        }
        Response::PreparedTunnelPublication(prepared)
    }

    async fn run_publication_lease(
        &self,
        owner: Arc<PublicationOwner>,
        registration: TunnelRegistration,
        listener: TcpListener,
        capability: ControlCapability,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut abort = owner.abort.subscribe();
        let authenticate = async {
            loop {
                let (mut socket, address) =
                    listener.accept().await.map_err(|error| error.to_string())?;
                if !address.ip().is_loopback() {
                    continue;
                }
                let mut token = [0u8; 32];
                if socket.read_exact(&mut token).await.is_err() {
                    continue;
                }
                if token == *capability.as_bytes() {
                    return Ok::<_, String>(socket);
                }
            }
        };
        let mut socket = tokio::select! {
            biased;
            // A prepared reservation has not published a host yet. Its owner's
            // explicit close only needs this listener and task to finish.
            _ = cancelled(&mut abort) => return Ok(()),
            result = tokio::time::timeout_at(deadline, authenticate) =>
                result.map_err(|_| "Publication lifetime attachment timed out".to_owned())??,
        };
        drop(listener);
        // Finish the transactional mutation even if cancellation arrives during it.
        let response = self
            .register_tunnel(&owner.app_id, registration, Some(owner.clone()))
            .await;
        let outcome = match response {
            Response::Tunnel(tunnel) => {
                let ready = PublicationLeaseMessage::Ready {
                    generation: owner.generation.clone(),
                    tunnel_id: tunnel.id,
                };
                let sent = tokio::select! {
                    biased;
                    _ = cancelled(&mut abort) => Ok(()),
                    result = tokio::time::timeout_at(deadline, write_publication_lease_message(&mut socket, &ready)) =>
                        result.map_err(|_| "Publication lifetime response timed out".to_owned())
                            .and_then(|result| result.map_err(|error| error.to_string())),
                };
                if sent.is_ok() {
                    let mut byte = [0u8; 1];
                    tokio::select! {
                        biased;
                        _ = cancelled(&mut abort) => {},
                        _ = socket.read(&mut byte) => {},
                    }
                }
                sent
            }
            Response::Error { code, .. }
                if code == "publication_cancelled" && owner.is_cancelled() =>
            {
                Ok(())
            }
            Response::Error { code, message } => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(1),
                    write_publication_lease_message(
                        &mut socket,
                        &PublicationLeaseMessage::Failed {
                            code,
                            message: message.clone(),
                        },
                    ),
                )
                .await;
                return Err(message);
            }
            _ => return Err("Publication admission returned an unexpected response".into()),
        };
        drop(socket);
        owner.cancel();
        let retirement = self
            .retire_tunnel_publication(
                &owner.app_id,
                &owner.tunnel_id,
                owner.endpoint.capability.clone(),
                &owner.generation,
                None,
            )
            .await;
        // A storage failure must not leave a dead host routable or occupy the
        // live claim. The persisted controlled record remains for reconciliation.
        let no_longer_owned = {
            let _registration = self.controlled.registration_gate.lock().await;
            let no_longer_owned = self
                .controlled
                .publication_owner(&owner.app_id, &owner.tunnel_id)
                .is_none_or(|current| current.generation != owner.generation);
            self.controlled.release_publication_owner(
                &owner.app_id,
                &owner.tunnel_id,
                &owner.generation,
            );
            no_longer_owned
        };
        match retirement {
            Response::Applied => outcome,
            // An explicit close may already have retired this generation and
            // admitted its successor before the lifetime worker reaches here.
            Response::Error { code, .. } if code == "publication_replaced" && no_longer_owned => {
                outcome
            }
            Response::Error { code, message } => {
                tracing::warn!(%code, %message, "Publication lifetime cleanup was not persisted");
                Err(format!("Publication cleanup failed ({code}): {message}"))
            }
            _ => Err("Publication cleanup returned an unexpected response".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> HostEndpoint {
        HostEndpoint {
            port: 43391,
            capability: ControlCapability::generate().unwrap(),
        }
    }

    #[tokio::test]
    async fn superseded_worker_drop_preserves_same_endpoint_successor() {
        let runtime = Arc::new(Runtime::default());
        let endpoint = endpoint();
        let first = PublicationOwner::new("own.app".into(), "shell".into(), endpoint.clone());
        let second = PublicationOwner::new("own.app".into(), "shell".into(), endpoint.clone());
        runtime.insert_publication_task(first.clone()).unwrap();
        runtime.insert_publication_task(second.clone()).unwrap();
        runtime
            .set_claimed_publication("own.app", "shell", endpoint.clone(), first.clone())
            .unwrap();
        let old_task = PublicationCompletion {
            runtime: runtime.clone(),
            owner: first.clone(),
            completed: false,
        };
        first.cancel();
        runtime.release_publication_owner("own.app", "shell", &first.generation);
        runtime
            .set_claimed_publication("own.app", "shell", endpoint.clone(), second.clone())
            .unwrap();

        drop(old_task);
        assert!(first.wait_finished().await.is_err());
        assert!(Arc::ptr_eq(
            &runtime.publication_owner("own.app", "shell").unwrap(),
            &second,
        ));
        assert_eq!(runtime.publication("own.app", "shell"), Some(endpoint));
        assert!(!second.is_cancelled());
        assert!(
            runtime
                .publication_lease_owner("own.app", "shell", &first.generation)
                .is_none()
        );

        runtime.stop();
        runtime.finish_publication_task(&second, Ok(()));
        runtime.join().await;
    }

    #[tokio::test]
    async fn shutdown_cancels_live_and_unattached_publication_owners() {
        let runtime = Arc::new(Runtime::default());
        let live = PublicationOwner::new("own.app".into(), "live".into(), endpoint());
        let pending = PublicationOwner::new("own.app".into(), "pending".into(), endpoint());
        runtime.insert_publication_task(live.clone()).unwrap();
        runtime.insert_publication_task(pending.clone()).unwrap();
        runtime
            .set_claimed_publication("own.app", "live", live.endpoint.clone(), live.clone())
            .unwrap();
        runtime.set_publication("own.app", "live", Some(live.endpoint.clone()));
        assert!(Arc::ptr_eq(
            &runtime.publication_owner("own.app", "live").unwrap(),
            &live,
        ));

        runtime.stop();
        assert!(live.is_cancelled());
        assert!(pending.is_cancelled());
        assert!(runtime.publication("own.app", "live").is_none());
        assert!(
            runtime
                .set_claimed_publication("own.app", "live", live.endpoint.clone(), live.clone())
                .is_err()
        );
        let later = PublicationOwner::new("own.app".into(), "later".into(), endpoint());
        assert!(runtime.insert_publication_task(later).is_err());

        runtime.finish_publication_task(&live, Ok(()));
        runtime.finish_publication_task(&pending, Ok(()));
        runtime.join().await;
    }

    #[tokio::test]
    async fn rejected_owned_task_signals_completion_and_releases_pending_identity() {
        let runtime = Arc::new(Runtime::default());
        runtime.tasks.join().await;
        let owner = PublicationOwner::new("own.app".into(), "shell".into(), endpoint());
        runtime.insert_publication_task(owner.clone()).unwrap();
        let completion = PublicationCompletion {
            runtime: runtime.clone(),
            owner: owner.clone(),
            completed: false,
        };
        assert!(!runtime.tasks.spawn(async move {
            completion.finish(Ok(()));
        }));
        assert!(owner.wait_finished().await.is_err());
        assert!(owner.is_cancelled());
        assert!(
            runtime
                .publication_lease_owner("own.app", "shell", &owner.generation)
                .is_none()
        );
        assert!(runtime.publication("own.app", "shell").is_none());
        runtime.join().await;
    }
}
