//! Shared Provider adapter for the bounded local UDP owner.
use super::persistent_operations::UdpChildAuthority;
use super::persistent_udp::{AdmittedSession, Ingress, LocalClose, Runner, Work};
use super::*;

struct ServiceRunner {
    service: CenteralService,
    app: String,
    account: String,
    provider: String,
    target: Target,
    tunnel: String,
    forward: String,
}
fn response_error(response: &Response) -> String {
    match response {
        Response::Error { code, .. } => format!("UDP Provider request rejected: {code}"),
        _ => "unexpected UDP Provider response".into(),
    }
}
impl ServiceRunner {
    async fn authority(
        &self,
        operation: &centeral_sdk::protocol::SessionOperationId,
    ) -> Result<UdpChildAuthority, String> {
        self.service
            .udp_child_authority(
                &self.app,
                &self.account,
                &self.provider,
                &self.forward,
                operation,
            )
            .await
    }
}
impl Runner for ServiceRunner {
    fn admission_open(&self) -> bool {
        // Captured original package owner; lock-free even when registry/state
        // locks are already held by a background replay admission check.
        local_integration::owned_udp_admission_open(&self.service)
    }

    fn reserve<'a>(
        &'a self,
        association: &'a str,
    ) -> Work<'a, Result<centeral_sdk::protocol::SessionOperationId, String>> {
        Box::pin(async move {
            self.service
                .reserve_udp_forward_child(
                    &self.app,
                    &self.account,
                    &self.provider,
                    &self.forward,
                    association,
                )
                .await
                .map(|authority| authority.operation_id)
        })
    }
    fn admit<'a>(
        &'a self,
        operation: &'a centeral_sdk::protocol::SessionOperationId,
        input: Ingress,
    ) -> Work<'a, Result<AdmittedSession, String>> {
        Box::pin(async move {
            let authority = self.authority(operation).await?;
            let request = Request::OpenSessionIdempotent {
                operation: operation.clone(),
                target: self.target.clone(),
                protocol: "centeral.tunnel.udp".into(),
                transport: SessionTransport::Datagram,
                metadata: BTreeMap::from([("tunnel_id".into(), self.tunnel.clone())]),
            };
            let response =
                match local_integration::prepare_owned_udp_session(&self.service, request).await {
                    Ok(Request::OpenSessionIdempotent {
                        operation,
                        target,
                        protocol,
                        transport,
                        metadata,
                    }) => {
                        self.service
                            .open_session_idempotent_for_udp(
                                &self.app, operation, target, protocol, transport, metadata,
                                &authority,
                            )
                            .await
                    }
                    Ok(_) => return Err("UDP admission preparation changed request kind".into()),
                    Err(response) => *response,
                };
            self.service
                .finish_udp_child_admission(&self.app, &authority, &response)
                .await?;
            let Response::Session(admitted) = response else {
                return Err(response_error(&response));
            };
            // The original call has returned before input ownership is published.
            // Keep state locked through registration; Stop can see or reject it.
            let state = self.service.state.lock().await;
            self.service
                .validate_udp_child_authority(&state, &self.app, &authority, false)?;
            if !self
                .service
                .persistent_udp
                .is_admitting(&self.app, &self.forward)
                || !local_integration::owned_udp_admission_open(&self.service)
            {
                return Err("UDP listener stopped before child activation".into());
            }
            let current = state
                .sessions
                .iter()
                .find(|value| value.id == admitted.id && value.owner_app == self.app)
                .filter(|value| CenteralService::same_session_identity(value, &admitted))
                .ok_or("original UDP session changed before activation")?;
            if !matches!(
                current.status,
                SessionStatus::Requested | SessionStatus::Open
            ) {
                return Err("UDP session was not accepted".into());
            }
            let (sender, status) = watch::channel(current.status);
            let mut inputs = self.service.udp_forward_inputs.lock().await;
            let mut statuses = self.service.tunnel_status.lock().await;
            if inputs.contains_key(&admitted.id) || statuses.contains_key(&admitted.id) {
                return Err("UDP session already has a local input owner".into());
            }
            inputs.insert(admitted.id.clone(), input);
            statuses.insert(admitted.id.clone(), sender);
            Ok(AdmittedSession {
                id: admitted.id,
                status,
            })
        })
    }
    fn send<'a>(&'a self, session_id: &'a str, payload: &'a [u8]) -> Work<'a, Result<(), String>> {
        Box::pin(async move {
            if payload.len() > MAX_DATAGRAM {
                return Err("UDP datagram exceeds limit".into());
            }
            {
                let state = self.service.state.lock().await;
                if state.local_public_key != self.account
                    || self.provider != self.service.persistent_forward_instance
                    || !self
                        .service
                        .persistent_udp
                        .is_admitting(&self.app, &self.forward)
                    || !local_integration::owned_udp_admission_open(&self.service)
                    || !self.service.udp_session_belongs_to_forward(
                        &state,
                        &self.app,
                        &self.account,
                        &self.provider,
                        &self.forward,
                        session_id,
                    )
                {
                    return Err("original UDP owner no longer admits data".into());
                }
                CenteralService::validate_target(&state, &self.target)
                    .map_err(|_| "UDP target is no longer authorized".to_string())?;
            }
            // Existing session dispatch rechecks exact status, transport and
            // accepted peer routes. No alternate device or session is selected.
            let response = self
                .service
                .send_session_payload(&self.app, session_id.into(), payload.to_vec(), true)
                .await;
            if response == Response::Applied {
                Ok(())
            } else {
                Err(response_error(&response))
            }
        })
    }
    fn close<'a>(
        &'a self,
        operation: &'a centeral_sdk::protocol::SessionOperationId,
        known: Option<&'a str>,
        admission_attempted: bool,
    ) -> Work<'a, Result<LocalClose, String>> {
        Box::pin(async move {
            let authority = self.authority(operation).await?;
            let (actual, rejected_without_session) = self
                .service
                .query_udp_forward_child(&self.app, &authority)
                .await?;
            let Some(actual) = actual else {
                if known.is_some() || (admission_attempted && !rejected_without_session) {
                    return Err("UDP child admission remains unresolved".into());
                }
                self.service
                    .acknowledge_udp_child_close(&self.app, &authority, None, admission_attempted)
                    .await?;
                return Ok(LocalClose::Accepted { session_id: None });
            };
            if known.is_some_and(|id| id != actual.id) {
                return Err("original UDP session identity changed".into());
            }
            if actual.status == SessionStatus::Rejected {
                self.service
                    .acknowledge_udp_child_rejection(&self.app, &authority, &actual.id)
                    .await?;
                return Ok(LocalClose::Rejected {
                    session_id: actual.id,
                });
            }
            let response = self
                .service
                .change_session_for_udp(
                    &self.app,
                    &actual.id,
                    SessionStatus::Closed,
                    Some(&authority),
                )
                .await;
            if response != Response::Applied {
                return Err(response_error(&response));
            }
            self.service
                .acknowledge_udp_child_close(
                    &self.app,
                    &authority,
                    Some(&actual.id),
                    admission_attempted,
                )
                .await?;
            Ok(LocalClose::Accepted {
                session_id: Some(actual.id),
            })
        })
    }
    fn joined<'a>(
        &'a self,
        operation: &'a centeral_sdk::protocol::SessionOperationId,
    ) -> Work<'a, Result<(), String>> {
        Box::pin(async move {
            self.service
                .join_udp_forward_child(
                    &self.app,
                    &self.account,
                    &self.provider,
                    &self.forward,
                    operation,
                )
                .await
        })
    }
}

impl CenteralService {
    /// Called with registration and service state locked, after durable parent
    /// intent. No asynchronous call or peer operation occurs during local bind.
    pub(super) fn open_identified_persistent_udp_forward_locked(
        &self,
        app: &str,
        expected_account: &str,
        target: Target,
        tunnel_id: String,
        local_port: u16,
        forward_id: String,
    ) -> Result<centeral_sdk::protocol::PersistentForwardRecord, String> {
        if !matches!(target, Target::Device { .. } | Target::AccountDevice { .. })
            || !validate_resource_id(&tunnel_id)
        {
            return Err("UDP forwarding requires one exact device and valid tunnel".into());
        }
        let permit = self.tcp_v2.listeners.reserve_listener_permit()?;
        let runner = Arc::new(ServiceRunner {
            service: self.clone(),
            app: app.into(),
            account: expected_account.into(),
            provider: self.persistent_forward_instance.clone(),
            target: target.clone(),
            tunnel: tunnel_id.clone(),
            forward: forward_id.clone(),
        });
        self.persistent_udp.open_identified(
            app.into(),
            target,
            tunnel_id,
            local_port,
            runner,
            forward_id,
            permit,
        )
    }
}
