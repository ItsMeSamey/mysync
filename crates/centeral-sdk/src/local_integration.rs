//! Limited cleanup receipts for package-scoped clients after permission revocation.
//!
//! These are not substitutes for full resource/session records. They deliberately
//! omit metadata, endpoint addresses, intent bundles and arbitrary error strings.
//! A missing receipt is not a cancellation fence or proof of worker closure.

use crate::managed_sync::{
    ManagedSyncMode, ManagedSyncOperationId, ManagedSyncRequestRecord, ManagedSyncStatus,
};
use crate::protocol::*;
use crate::{Client, Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCleanupRecord {
    pub id: String,
    pub owner_app: String,
    pub transport: SessionTransport,
    pub status: SessionStatus,
    pub created_at: u64,
}
impl From<SessionRecord> for SessionCleanupRecord {
    fn from(r: SessionRecord) -> Self {
        Self {
            id: r.id,
            owner_app: r.owner_app,
            transport: r.transport,
            status: r.status,
            created_at: r.created_at,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardCleanupRecord {
    pub id: String,
    pub state: PersistentForwardState,
    pub active_connections: u32,
    pub accepted_connections: u64,
    pub pending_cleanup_connections: u32,
    pub untracked_cleanup_connections: u32,
    pub has_error: bool,
}
impl From<PersistentForwardRecord> for ForwardCleanupRecord {
    fn from(r: PersistentForwardRecord) -> Self {
        Self {
            id: r.id,
            state: r.state,
            active_connections: r.active_connections,
            accepted_connections: r.accepted_connections,
            pending_cleanup_connections: r.pending_cleanup_connections,
            untracked_cleanup_connections: r.untracked_cleanup_connections,
            has_error: r.last_error.is_some(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardCloseCleanupRecord {
    pub forward_id: String,
    pub local_closed: bool,
    pub remote_confirmed: bool,
    pub pending_connections: Vec<PersistentForwardPendingConnection>,
    pub untracked_cleanup_connections: u32,
    pub has_error: bool,
}
impl From<PersistentForwardCloseOutcome> for ForwardCloseCleanupRecord {
    fn from(r: PersistentForwardCloseOutcome) -> Self {
        Self {
            forward_id: r.forward_id,
            local_closed: r.local_closed,
            remote_confirmed: r.remote_confirmed,
            pending_connections: r.pending_connections,
            untracked_cleanup_connections: r.untracked_cleanup_connections,
            has_error: r.last_error.is_some(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardOperationCleanupRecord {
    pub operation_id: SessionOperationId,
    pub account_public_key: String,
    pub provider_instance: String,
    pub provider_current: bool,
    pub phase: PersistentForwardOperationPhase,
    pub forward: Option<ForwardCleanupRecord>,
    pub close: Option<ForwardCloseCleanupRecord>,
    pub has_error: bool,
}
impl From<PersistentForwardOperationRecord> for ForwardOperationCleanupRecord {
    fn from(r: PersistentForwardOperationRecord) -> Self {
        Self {
            operation_id: r.operation_id,
            account_public_key: r.account_public_key,
            provider_instance: r.provider_instance,
            provider_current: r.provider_current,
            phase: r.phase,
            forward: r.forward.map(Into::into),
            close: r.close.map(Into::into),
            has_error: r.error.is_some(),
        }
    }
}
/// Restricted transport-explicit cleanup: no request, host or error payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransportForwardOperationCleanupRecord {
    pub transport: TunnelTransport,
    pub operation: ForwardOperationCleanupRecord,
    pub udp_close: Option<UdpForwardCloseCleanupRecord>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpForwardCloseCleanupRecord {
    pub forward_id: String,
    pub local_listener_joined: bool,
    pub local_workers_joined: bool,
    pub local_session_closes_accepted: bool,
    pub rejected_admissions: u64,
    pub remote_socket_join: UdpRemoteSocketJoin,
    pub pending_associations: Vec<UdpForwardPendingAssociation>,
    pub untracked_cleanup_associations: u32,
    pub has_error: bool,
}
impl From<UdpForwardCloseOutcome> for UdpForwardCloseCleanupRecord {
    fn from(r: UdpForwardCloseOutcome) -> Self {
        Self {
            forward_id: r.forward_id,
            local_listener_joined: r.local_listener_joined,
            local_workers_joined: r.local_workers_joined,
            local_session_closes_accepted: r.local_session_closes_accepted,
            rejected_admissions: r.rejected_admissions,
            remote_socket_join: r.remote_socket_join,
            pending_associations: r.pending_associations,
            untracked_cleanup_associations: r.untracked_cleanup_associations,
            has_error: r.last_error.is_some(),
        }
    }
}
impl From<TransportForwardOperationRecord> for TransportForwardOperationCleanupRecord {
    fn from(r: TransportForwardOperationRecord) -> Self {
        Self {
            transport: r.transport,
            operation: r.operation.into(),
            udp_close: r.udp_close.map(Into::into),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedCleanupRecord {
    pub app_id: String,
    pub operation_id: ManagedSyncOperationId,
    pub revision: u64,
    pub status: ManagedSyncStatus,
    pub attachment_id: Option<String>,
    pub selected_mode: Option<ManagedSyncMode>,
}
impl From<ManagedSyncRequestRecord> for ManagedCleanupRecord {
    fn from(r: ManagedSyncRequestRecord) -> Self {
        Self {
            app_id: r.app_id,
            operation_id: r.operation_id,
            revision: r.revision,
            status: r.status,
            attachment_id: r.attachment_id,
            selected_mode: r.selected_mode,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "receipt",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LocalCleanupReceipt {
    Session(SessionCleanupRecord),
    SessionOperation(Option<SessionCleanupRecord>),
    PersistentForward(ForwardCleanupRecord),
    PersistentForwards(Vec<ForwardCleanupRecord>),
    PersistentForwardOperation(Option<ForwardOperationCleanupRecord>),
    ForwardOperation(Option<TransportForwardOperationCleanupRecord>),
    ManagedFolderSync(ManagedCleanupRecord),
    ManagedFolderSyncOperation(Option<ManagedCleanupRecord>),
}
impl LocalCleanupReceipt {
    /// Project an authorized full response or parse a limited response using the
    /// same closed typed shape. Unexpected replies never include their payload.
    pub fn from_response(response: Response) -> Result<Self> {
        match response {
            Response::LocalIntegrationCleanup(r) => Ok(r),
            Response::Session(r) => Ok(Self::Session(r.into())),
            Response::SessionOperation(r) => Ok(Self::SessionOperation(r.map(Into::into))),
            Response::PersistentForward(r) => Ok(Self::PersistentForward(r.into())),
            Response::PersistentForwards(r) => Ok(Self::PersistentForwards(
                r.into_iter().map(Into::into).collect(),
            )),
            Response::PersistentForwardOperation(r) => {
                Ok(Self::PersistentForwardOperation(r.map(Into::into)))
            }
            Response::ForwardOperation(r) => Ok(Self::ForwardOperation(r.map(Into::into))),
            Response::ManagedFolderSync(r) => Ok(Self::ManagedFolderSync(r.into())),
            Response::ManagedFolderSyncOperation(r) => {
                Ok(Self::ManagedFolderSyncOperation(r.map(Into::into)))
            }
            Response::Error { code, message } => Err(Error::Rejected { code, message }),
            _ => Err(Error::Protocol(
                "unexpected response for limited cleanup query".into(),
            )),
        }
    }
}

impl Client {
    /// Limited read of this exact transport operation after scope withdrawal.
    pub async fn transport_forward_cleanup_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
        transport: TunnelTransport,
    ) -> Result<Option<TransportForwardOperationCleanupRecord>> {
        if !operation_id.is_valid() {
            return Err(Error::Protocol("invalid forward operation identity".into()));
        }
        let response = self
            .request(Request::GetPersistentForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
                transport,
            })
            .await?;
        match LocalCleanupReceipt::from_response(response)? {
            LocalCleanupReceipt::ForwardOperation(record)
                if record.as_ref().is_none_or(|r| {
                    r.transport == transport
                        && r.operation.operation_id == operation_id
                        && r.operation.account_public_key == expected_account
                }) =>
            {
                Ok(record)
            }
            _ => Err(Error::Protocol("cleanup query binding mismatch".into())),
        }
    }

    /// Cleanup-only same-ID close. This never grants data/endpoint read access.
    pub async fn close_transport_forward_cleanup_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
        transport: TunnelTransport,
    ) -> Result<TransportForwardOperationCleanupRecord> {
        if !operation_id.is_valid() {
            return Err(Error::Protocol("invalid forward operation identity".into()));
        }
        let response = self
            .request(Request::ClosePersistentForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
                transport,
            })
            .await?;
        match LocalCleanupReceipt::from_response(response)? {
            LocalCleanupReceipt::ForwardOperation(Some(record))
                if record.transport == transport
                    && record.operation.operation_id == operation_id
                    && record.operation.account_public_key == expected_account =>
            {
                Ok(record)
            }
            _ => Err(Error::Protocol("cleanup close binding mismatch".into())),
        }
    }

    /// Cancel the original operation without requiring its metadata read grant.
    /// Stopping is not Stopped; retain the returned revision until actual drain.
    pub async fn cancel_managed_folder_cleanup(
        &self,
        operation_id: ManagedSyncOperationId,
        expected_revision: u64,
    ) -> Result<ManagedCleanupRecord> {
        if !operation_id.is_valid() || expected_revision == 0 {
            return Err(Error::Protocol(
                "invalid managed cancellation identity or revision".into(),
            ));
        }
        let response = self
            .request(Request::CancelManagedFolderSync {
                operation_id: operation_id.clone(),
                expected_revision,
            })
            .await?;
        match LocalCleanupReceipt::from_response(response)? {
            LocalCleanupReceipt::ManagedFolderSync(record)
                if record.operation_id == operation_id && record.revision >= expected_revision =>
            {
                Ok(record)
            }
            _ => Err(Error::Protocol(
                "cleanup cancellation binding mismatch".into(),
            )),
        }
    }
    /// Close only the existing original operation; this never admits a new one.
    pub async fn close_persistent_forward_cleanup_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
    ) -> Result<ForwardOperationCleanupRecord> {
        if !operation_id.is_valid() {
            return Err(Error::Protocol(
                "invalid persistent operation identity".into(),
            ));
        }
        let response = self
            .request(Request::ClosePersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
            })
            .await?;
        match LocalCleanupReceipt::from_response(response)? {
            LocalCleanupReceipt::PersistentForwardOperation(Some(record))
                if record.operation_id == operation_id
                    && record.account_public_key == expected_account =>
            {
                Ok(record)
            }
            _ => Err(Error::Protocol("cleanup close binding mismatch".into())),
        }
    }
    /// Explicit limited query. Use the returned exact ID with close_session;
    /// do not allocate/reopen an operation after a missing or uncertain receipt.
    pub async fn session_cleanup_operation(
        &self,
        operation: SessionOperationId,
    ) -> Result<Option<SessionCleanupRecord>> {
        if !operation.is_valid() {
            return Err(Error::Protocol("invalid session operation identity".into()));
        }
        match LocalCleanupReceipt::from_response(
            self.request(Request::GetSessionOperation { operation })
                .await?,
        )? {
            LocalCleanupReceipt::SessionOperation(r) => Ok(r),
            _ => Err(Error::Protocol("unexpected cleanup receipt kind".into())),
        }
    }
    pub async fn persistent_forward_cleanup_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
    ) -> Result<Option<ForwardOperationCleanupRecord>> {
        if !operation_id.is_valid() {
            return Err(Error::Protocol(
                "invalid persistent operation identity".into(),
            ));
        }
        let response = self
            .request(Request::GetPersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
            })
            .await?;
        match LocalCleanupReceipt::from_response(response)? {
            LocalCleanupReceipt::PersistentForwardOperation(r)
                if r.as_ref().is_none_or(|r| {
                    r.operation_id == operation_id && r.account_public_key == expected_account
                }) =>
            {
                Ok(r)
            }
            _ => Err(Error::Protocol("cleanup operation binding mismatch".into())),
        }
    }
    pub async fn managed_folder_cleanup_operation(
        &self,
        operation: ManagedSyncOperationId,
    ) -> Result<Option<ManagedCleanupRecord>> {
        if !operation.is_valid() {
            return Err(Error::Protocol("invalid managed operation identity".into()));
        }
        let response = self
            .request(Request::GetManagedFolderSync {
                operation_id: operation.clone(),
            })
            .await?;
        match LocalCleanupReceipt::from_response(response)? {
            LocalCleanupReceipt::ManagedFolderSyncOperation(r)
                if r.as_ref().is_none_or(|r| r.operation_id == operation) =>
            {
                Ok(r)
            }
            _ => Err(Error::Protocol("cleanup operation binding mismatch".into())),
        }
    }
    pub async fn persistent_forward_cleanup_status(&self) -> Result<Vec<ForwardCleanupRecord>> {
        match LocalCleanupReceipt::from_response(
            self.request(Request::ListPersistentTcpForwards).await?,
        )? {
            LocalCleanupReceipt::PersistentForwards(r) => Ok(r),
            _ => Err(Error::Protocol("unexpected cleanup receipt kind".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    #[derive(Clone)]
    struct CleanupHandler(Arc<Mutex<Vec<String>>>);
    impl crate::Handler for CleanupHandler {
        async fn handle(&self, app: &str, request: Request) -> Response {
            if app != "owned.cleanup" {
                return Response::Error {
                    code: "owner".into(),
                    message: "wrong fixture owner".into(),
                };
            }
            match request {
                Request::Ping => Response::Pong,
                Request::GetSessionOperation { operation }
                    if operation.namespace == "a1".repeat(16) && operation.sequence == 1 =>
                {
                    Response::LocalIntegrationCleanup(LocalCleanupReceipt::SessionOperation(Some(
                        SessionCleanupRecord {
                            id: "retained-session".into(),
                            owner_app: app.into(),
                            transport: SessionTransport::ReliableStream,
                            status: SessionStatus::Open,
                            created_at: 0,
                        },
                    )))
                }
                Request::CloseSession { session_id } if session_id == "retained-session" => {
                    self.0.lock().unwrap().push(session_id);
                    Response::Applied
                }
                _ => Response::Error {
                    code: "unapproved".into(),
                    message: "fixture rejects new work".into(),
                },
            }
        }
    }
    #[tokio::test]
    async fn limited_receipt_query_then_exact_close_uses_existing_client_wire() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("endpoint.json");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let server = crate::Server::bind(&path, CleanupHandler(calls.clone()))
            .await
            .unwrap();
        let (stop, receive) = tokio::sync::oneshot::channel();
        let mut task = tokio::spawn(server.run_until(async {
            let _ = receive.await;
        }));
        let result: Result<()> = async {
            let client = Client::connect_to("owned.cleanup", &path).await?;
            let receipt = client
                .session_cleanup_operation(SessionOperationId {
                    namespace: "a1".repeat(16),
                    sequence: 1,
                })
                .await?
                .ok_or_else(|| Error::Protocol("fixture receipt absent".into()))?;
            client.close_session(&receipt.id).await
        }
        .await;
        let _ = stop.send(());
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), &mut task).await;
        if !matches!(&joined, Ok(Ok(Ok(())))) {
            let retained = directory.keep();
            panic!(
                "cleanup fixture closure unresolved; state retained at {}",
                retained.display()
            );
        }
        assert!(result.is_ok());
        assert_eq!(*calls.lock().unwrap(), vec!["retained-session"]);
    }
    #[test]
    fn limited_record_rejects_full_metadata_and_unknown_cleanup_kind() {
        let full = serde_json::json!({"kind":"session_operation","receipt":{"id":"id","owner_app":"app","transport":"reliable_stream","status":"open","created_at":1,"metadata":{"private":"SENTINEL"}}});
        assert!(serde_json::from_value::<LocalCleanupReceipt>(full).is_err());
        assert!(
            serde_json::from_value::<LocalCleanupReceipt>(
                serde_json::json!({"kind":"future_authority","receipt":{}})
            )
            .is_err()
        );
        let missing=serde_json::from_value::<Response>(serde_json::json!({"result":"local_integration_cleanup","data":{"kind":"session_operation","receipt":null}})).unwrap();
        assert!(matches!(
            LocalCleanupReceipt::from_response(missing).unwrap(),
            LocalCleanupReceipt::SessionOperation(None)
        ));
    }
}

#[cfg(test)]
#[path = "udp_cleanup_tests.rs"]
mod udp_cleanup_tests;
