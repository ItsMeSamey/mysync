use crate::app_unregister::{AppRegistrationBinding, AppUnregisterOperationRecord};
use crate::framing::read_json;
#[cfg(not(test))]
use crate::framing::write_json;
use crate::live_folder::{
    BeginFolderReadRequest, FolderReadAdmission, FolderReadOperation, FolderReadOutputRequest,
    FolderReadResult, FolderReadTicket, FolderReadTicketRequest, FolderReadsRetired,
    RetireFolderReadsRequest,
};
use crate::managed_sync::{ManagedSyncIntent, ManagedSyncOperationId, ManagedSyncRequestRecord};
use crate::protocol::{
    AccountRecord, AppRecord, AppRegistration, ConnectionPolicy, ConnectionRequestRecord,
    DeviceInvite, DeviceRecord, EventRecord, ExpectedResourceIdentity, FileEntry,
    GroupAccessSnapshot, GroupRecord, GroupRole, NotificationRequest, Request, ResourceKind,
    ResourceRecord, ResourceRegistration, Response, SessionOperationId, SessionPeerRecord,
    SessionRecord, SessionTransport, Target, TunnelRecord, TunnelRegistration, TunnelTransport,
    validate_app_id, validate_protocol, validate_resource_id,
};
use crate::underlay::{
    BindUnderlayHelper, LeaseBinding, PrepareUnderlay, PreparedUnderlay,
    RetireUnderlayOperationsThrough, UnderlayProviderIdentity, UnderlayQuery,
    UnderlayRetirementQuery, UnderlayStatus, VpnDnsServiceStatus, WindowsActivationReview,
    WindowsBindUnderlayHelper, WindowsBoundUnderlayHelper, WindowsPreparedUnderlay,
    WindowsUnderlayProviderIdentity, WindowsUnderlayRequest, WindowsUnderlayResponse,
};
use crate::{Endpoint, Error, Result, ValueRange, default_endpoint_path};
use std::collections::BTreeMap;
use std::path::Path;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

const DEFAULT_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const WAIT_EVENTS_TIMEOUT_SLACK: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_ENDPOINT_FILE_BYTES: u64 = 4 * 1024;

/// IPC client used by any local P2P application.
///
/// Each request uses a fresh connection. This makes requests cancellation-safe:
/// abandoning a response can never desynchronise a later request on the same
/// byte stream, and clients naturally recover after a daemon restart.
pub struct Client {
    app_id: String,
    endpoint_path: std::path::PathBuf,
    pinned_endpoint: Option<Endpoint>,
    // Only set by the authenticated Ping on this immutable pinned endpoint.
    compact_session_write: bool,
    guarded_compact_session_write: bool,
    #[cfg(test)]
    test_transport: crate::framing::TestTransportMode,
}

async fn read_endpoint(path: &Path) -> Result<Endpoint> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Error::NotRunning,
            _ => Error::Io(error),
        })?;
    if file.metadata().await?.len() > MAX_ENDPOINT_FILE_BYTES {
        return Err(Error::Protocol("invalid endpoint file".into()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ENDPOINT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > MAX_ENDPOINT_FILE_BYTES {
        return Err(Error::Protocol("invalid endpoint file".into()));
    }
    // Parser diagnostics can quote private record values; discard their cause.
    let endpoint: Endpoint = serde_json::from_slice(&bytes)
        .map_err(|_| Error::Protocol("invalid endpoint file".into()))?;
    if endpoint.port == 0
        || endpoint.token.len() != 64
        || !endpoint.token.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Error::Protocol("invalid endpoint file".into()));
    }
    Ok(endpoint)
}

impl Client {
    #[cfg(test)]
    pub(crate) fn with_test_transport(mut self, mode: crate::framing::TestTransportMode) -> Self {
        self.test_transport = mode;
        self
    }

    fn ensure_pinned_app_unregister_endpoint(&self) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol(
                "application unregister operations require a pinned Provider endpoint".into(),
            ));
        }
        Ok(())
    }

    /// Read this application's exact current registration binding without mutation.
    /// Keep the original pinned Provider generation when using the snapshot.
    pub async fn app_registration_binding(&self) -> Result<Option<AppRegistrationBinding>> {
        self.ensure_pinned_app_unregister_endpoint()?;
        match self.request(Request::GetAppRegistrationBinding).await? {
            Response::AppRegistrationBinding(binding) => Ok(binding),
            response => unexpected(response),
        }
    }

    /// Persist operation + expected snapshot before first dispatch. An exact retry
    /// returns the same durable decision. Applied means logical deletion and
    /// queued cleanup only; obtain physical closure evidence separately.
    pub async fn unregister_app_idempotent(
        &self,
        operation_id: SessionOperationId,
        expected: AppRegistrationBinding,
    ) -> Result<AppUnregisterOperationRecord> {
        self.ensure_pinned_app_unregister_endpoint()?;
        if !operation_id.is_valid() {
            return Err(Error::Protocol(
                "invalid application unregister operation identity".into(),
            ));
        }
        expected.validate_for(&self.app_id)?;
        match self
            .request(Request::UnregisterAppIdempotent {
                operation_id,
                expected,
            })
            .await?
        {
            Response::AppUnregisterOperation(Some(record)) => Ok(record),
            response => unexpected(response),
        }
    }

    /// Query only this caller's local operation history for the expected account.
    /// None is not proof a delayed request cannot arrive. An operation_retired
    /// Provider error remains Error::Rejected and is never converted to None.
    pub async fn app_unregister_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
    ) -> Result<Option<AppUnregisterOperationRecord>> {
        self.ensure_pinned_app_unregister_endpoint()?;
        if !operation_id.is_valid() || !AppRegistrationBinding::valid_account(expected_account) {
            return Err(Error::Protocol(
                "invalid application unregister query identity".into(),
            ));
        }
        match self
            .request(Request::GetAppUnregisterOperation {
                operation_id,
                expected_account: expected_account.into(),
            })
            .await?
        {
            Response::AppUnregisterOperation(record) => Ok(record),
            response => unexpected(response),
        }
    }

    /// Persist a cancellation fence even when the unregister request has not yet
    /// arrived. A previously recorded outcome is returned unchanged; this method
    /// cannot undo an already applied logical deletion.
    pub async fn cancel_app_unregister_operation(
        &self,
        operation_id: SessionOperationId,
        expected: AppRegistrationBinding,
    ) -> Result<AppUnregisterOperationRecord> {
        self.ensure_pinned_app_unregister_endpoint()?;
        if !operation_id.is_valid() {
            return Err(Error::Protocol(
                "invalid application unregister operation identity".into(),
            ));
        }
        expected.validate_for(&self.app_id)?;
        match self
            .request(Request::CancelAppUnregisterOperation {
                operation_id,
                expected,
            })
            .await?
        {
            Response::AppUnregisterOperation(Some(record)) => Ok(record),
            response => unexpected(response),
        }
    }

    /// Retire a durably acknowledged operation prefix, including unused holes.
    /// A watermark blocks late reuse; generic request errors are not receipts.
    pub async fn retire_app_unregister_through(
        &self,
        namespace: &str,
        through: u64,
        expected_account: &str,
    ) -> Result<()> {
        self.ensure_pinned_app_unregister_endpoint()?;
        if !SessionOperationId::valid_namespace(namespace)
            || through == 0
            || !AppRegistrationBinding::valid_account(expected_account)
        {
            return Err(Error::Protocol(
                "invalid application unregister retirement identity".into(),
            ));
        }
        self.expect_applied(Request::RetireAppUnregisterThrough {
            namespace: namespace.into(),
            through,
            expected_account: expected_account.into(),
        })
        .await
    }

    fn ensure_pinned_managed_sync_endpoint(&self) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol(
                "managed sync operations require a pinned Provider endpoint".into(),
            ));
        }
        Ok(())
    }

    /// Request user review for an existing folder bundle in the caller application namespace.
    /// Persist the operation and immutable intent before dispatch. An uncertain
    /// reply is recovered with that same operation, never a replacement ID.
    /// No local folder, permission or execution is selected by this request.
    pub async fn request_managed_folder_sync(
        &self,
        operation_id: ManagedSyncOperationId,
        intent: ManagedSyncIntent,
    ) -> Result<ManagedSyncRequestRecord> {
        self.ensure_pinned_managed_sync_endpoint()?;
        if !operation_id.is_valid() {
            return Err(Error::Protocol(
                "invalid managed sync operation identity".into(),
            ));
        }
        intent.validate_for(&self.app_id)?;
        match self
            .request(Request::RequestManagedFolderSync {
                operation_id,
                intent,
            })
            .await?
        {
            Response::ManagedFolderSync(record) => Ok(record),
            response => unexpected(response),
        }
    }

    /// Query this application's receipt in the original pinned local Provider.
    /// None does not prove an earlier request cannot arrive; reuse the same ID.
    pub async fn managed_folder_sync(
        &self,
        operation_id: ManagedSyncOperationId,
    ) -> Result<Option<ManagedSyncRequestRecord>> {
        self.ensure_pinned_managed_sync_endpoint()?;
        if !operation_id.is_valid() {
            return Err(Error::Protocol(
                "invalid managed sync operation identity".into(),
            ));
        }
        match self
            .request(Request::GetManagedFolderSync { operation_id })
            .await?
        {
            Response::ManagedFolderSyncOperation(record) => Ok(record),
            response => unexpected(response),
        }
    }

    /// List only the caller application's retained managed-sync requests.
    pub async fn managed_folder_syncs(&self) -> Result<Vec<ManagedSyncRequestRecord>> {
        self.ensure_pinned_managed_sync_endpoint()?;
        match self.request(Request::ListManagedFolderSync).await? {
            Response::ManagedFolderSyncs(records) => Ok(records),
            response => unexpected(response),
        }
    }

    /// Cancel this caller's exact current revision. Active work can first enter
    /// Stopping; only the trusted runtime publishes Stopped after draining it.
    /// A terminal receipt is returned without reopening or starting work.
    pub async fn cancel_managed_folder_sync(
        &self,
        operation_id: ManagedSyncOperationId,
        expected_revision: u64,
    ) -> Result<ManagedSyncRequestRecord> {
        self.ensure_pinned_managed_sync_endpoint()?;
        if !operation_id.is_valid() || expected_revision == 0 {
            return Err(Error::Protocol(
                "invalid managed sync cancellation identity or revision".into(),
            ));
        }
        match self
            .request(Request::CancelManagedFolderSync {
                operation_id,
                expected_revision,
            })
            .await?
        {
            Response::ManagedFolderSync(record) => Ok(record),
            response => unexpected(response),
        }
    }

    /// Retire a terminal prefix only after the caller durably acknowledges it.
    /// The Provider keeps a high-water mark, including unused holes, so delayed
    /// requests cannot reuse retired operations. This does not cancel live work.
    pub async fn retire_managed_folder_sync_through(
        &self,
        namespace: &str,
        through: u64,
    ) -> Result<()> {
        self.ensure_pinned_managed_sync_endpoint()?;
        if !ManagedSyncOperationId::valid_namespace(namespace) || through == 0 {
            return Err(Error::Protocol(
                "invalid managed sync retirement prefix".into(),
            ));
        }
        self.expect_applied(Request::RetireManagedFolderSyncThrough {
            namespace: namespace.into(),
            through,
        })
        .await
    }

    fn ensure_pinned_underlay_endpoint(&self) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol(
                "underlay operations require a pinned Provider endpoint".into(),
            ));
        }
        Ok(())
    }

    /// Read from the original pinned authenticated Provider before persisting Prepare.
    /// This public instance ID is independent of the IPC bearer credential.
    pub async fn underlay_provider_identity(&self) -> Result<UnderlayProviderIdentity> {
        self.ensure_pinned_underlay_endpoint()?;
        match self.request(Request::GetUnderlayProviderIdentity).await? {
            Response::UnderlayProviderIdentity(identity) => Ok(identity),
            response => unexpected(response),
        }
    }

    /// Read host DNS discovery from the original pinned Provider before exit-node
    /// registration. This query does not change the selected policy or grant access.
    pub async fn vpn_dns_service_status(&self) -> Result<VpnDnsServiceStatus> {
        self.ensure_pinned_underlay_endpoint()?;
        match self.request(Request::GetVpnDnsServiceStatus).await? {
            Response::VpnDnsServiceStatus(status) => Ok(status),
            response => unexpected(response),
        }
    }

    /// Recover the same Provider-owned preparation after an uncertain response. This
    /// operation ledger is separate from session admission/retirement history.
    pub async fn prepare_underlay(&self, intent: PrepareUnderlay) -> Result<PreparedUnderlay> {
        self.ensure_pinned_underlay_endpoint()?;
        if !intent.operation_id.is_valid() || !(1..=120).contains(&intent.attach_timeout_secs) {
            return Err(Error::Protocol("invalid underlay preparation".into()));
        }
        match self
            .request(Request::PrepareUnderlay {
                intent: intent.clone(),
            })
            .await?
        {
            Response::UnderlayPrepared(prepared) => {
                let binding = &prepared.binding;
                if !binding.is_valid()
                    || binding.owner_app_id != self.app_id
                    || binding.provider_instance_id != intent.provider_instance_id
                    || binding.provider_generation != intent.provider_generation
                    || binding.account_id != intent.account_id
                    || binding.session_id != intent.session_id
                    || binding.peer_account_id != intent.peer_account_id
                    || binding.peer_id != intent.peer_id
                    || binding.operation_id != intent.operation_id
                    || binding.config_digest != intent.config_digest
                    || prepared.attach_timeout_secs != intent.attach_timeout_secs
                {
                    return Err(Error::Protocol(
                        "underlay preparation returned a different binding".into(),
                    ));
                }
                Ok(prepared)
            }
            response => unexpected(response),
        }
    }

    pub async fn bind_underlay_helper(&self, helper: BindUnderlayHelper) -> Result<UnderlayStatus> {
        self.ensure_pinned_underlay_endpoint()?;
        if !helper.binding.is_valid()
            || helper.binding.owner_app_id != self.app_id
            || helper.retained_child_pid == 0
        {
            return Err(Error::Protocol("invalid underlay helper binding".into()));
        }
        let expected = helper.binding.clone();
        match self.request(Request::BindUnderlayHelper { helper }).await? {
            Response::UnderlayStatus(Some(status)) if status.binding == expected => Ok(status),
            Response::UnderlayStatus(Some(_)) => {
                Err(Error::Protocol("underlay helper binding changed".into()))
            }
            response => unexpected(response),
        }
    }

    /// None is not proof that a prior Prepare request cannot arrive. Retry Prepare
    /// using the same operation_id and immutable arguments; never launch a second helper.
    pub async fn underlay_status(&self, query: UnderlayQuery) -> Result<Option<UnderlayStatus>> {
        self.ensure_pinned_underlay_endpoint()?;
        if !query.operation_id.is_valid() {
            return Err(Error::Protocol(
                "invalid underlay operation identity".into(),
            ));
        }
        match self
            .request(Request::GetUnderlayStatus {
                query: query.clone(),
            })
            .await?
        {
            Response::UnderlayStatus(Some(status))
                if !status.binding.is_valid()
                    || status.binding.owner_app_id != self.app_id
                    || status.binding.provider_instance_id != query.provider_instance_id
                    || status.binding.provider_generation != query.provider_generation
                    || status.binding.operation_id != query.operation_id =>
            {
                Err(Error::Protocol(
                    "underlay status belongs to a different operation".into(),
                ))
            }
            Response::UnderlayStatus(status) => Ok(status),
            response => unexpected(response),
        }
    }

    /// Requests revocation and retained cleanup. Success acknowledges the request;
    /// only a later Closed status confirms route/DNS/mark/runtime cleanup completed.
    pub async fn stop_underlay(&self, binding: LeaseBinding) -> Result<UnderlayStatus> {
        self.ensure_pinned_underlay_endpoint()?;
        if !binding.is_valid() || binding.owner_app_id != self.app_id {
            return Err(Error::Protocol("invalid underlay binding".into()));
        }
        match self
            .request(Request::StopUnderlay {
                binding: binding.clone(),
            })
            .await?
        {
            Response::UnderlayStatus(Some(status)) if status.binding == binding => Ok(status),
            Response::UnderlayStatus(Some(_)) => {
                Err(Error::Protocol("underlay stop binding changed".into()))
            }
            response => unexpected(response),
        }
    }

    /// Retire only after original underlay Closed and original SDK session terminal.
    /// Repeat the same prefix after an uncertain reply; unused holes are retired too.
    pub async fn retire_underlay_operations_through(
        &self,
        retirement: RetireUnderlayOperationsThrough,
    ) -> Result<()> {
        self.ensure_pinned_underlay_endpoint()?;
        if !SessionOperationId::valid_namespace(&retirement.namespace) || retirement.through == 0 {
            return Err(Error::Protocol("invalid underlay retirement prefix".into()));
        }
        self.expect_applied(Request::RetireUnderlayOperationsThrough { retirement })
            .await
    }

    pub async fn underlay_retired_through(&self, query: UnderlayRetirementQuery) -> Result<u64> {
        self.ensure_pinned_underlay_endpoint()?;
        if !SessionOperationId::valid_namespace(&query.namespace) {
            return Err(Error::Protocol(
                "invalid underlay retirement namespace".into(),
            ));
        }
        match self
            .request(Request::GetUnderlayRetiredThrough { query })
            .await?
        {
            Response::UnderlayRetiredThrough(through) => Ok(through),
            response => unexpected(response),
        }
    }

    async fn request_windows_underlay(
        &self,
        request: WindowsUnderlayRequest,
    ) -> Result<WindowsUnderlayResponse> {
        match self.request(Request::WindowsUnderlay { request }).await? {
            Response::WindowsUnderlay(response) => Ok(response),
            response => unexpected(response),
        }
    }

    pub async fn windows_underlay_provider_identity(
        &self,
    ) -> Result<WindowsUnderlayProviderIdentity> {
        let valid_id =
            |id: &str| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control);
        match self
            .request_windows_underlay(WindowsUnderlayRequest::Identity)
            .await?
        {
            WindowsUnderlayResponse::Identity(identity)
                if identity.process.is_well_formed()
                    && identity.provider_generation != 0
                    && valid_id(&identity.provider_instance_id)
                    && valid_id(&identity.account_id) =>
            {
                Ok(identity)
            }
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    /// Review full activation on the original endpoint after the exit has
    /// authenticated the negotiated configuration. This allocates no underlay
    /// operation and cannot launch a helper or change routes or DNS.
    pub async fn review_windows_activation(
        &self,
        intent: PrepareUnderlay,
    ) -> Result<WindowsActivationReview> {
        if !intent.operation_id.is_valid()
            || !(1..=120).contains(&intent.attach_timeout_secs)
            || intent.configuration.digest().ok().as_ref() != Some(&intent.config_digest)
        {
            return Err(Error::Protocol("invalid Windows activation review".into()));
        }
        match self
            .request_windows_underlay(WindowsUnderlayRequest::ReviewActivation {
                intent: intent.clone(),
            })
            .await?
        {
            WindowsUnderlayResponse::ActivationCanAttempt {
                owner_app_id,
                intent: echoed,
            } if owner_app_id == self.app_id && echoed == intent => {
                Ok(WindowsActivationReview::CanAttempt)
            }
            WindowsUnderlayResponse::ActivationUnavailable {
                owner_app_id,
                intent: echoed,
                reason,
            } if owner_app_id == self.app_id && echoed == intent => {
                Ok(WindowsActivationReview::Unavailable(reason))
            }
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    /// Retry the same immutable intent after an uncertain response. The original
    /// Provider replays the retained binding and handoff ticket for that intent.
    pub async fn prepare_windows_underlay(
        &self,
        intent: PrepareUnderlay,
    ) -> Result<WindowsPreparedUnderlay> {
        if !intent.operation_id.is_valid() || !(1..=120).contains(&intent.attach_timeout_secs) {
            return Err(Error::Protocol(
                "invalid Windows underlay preparation".into(),
            ));
        }
        match self
            .request_windows_underlay(WindowsUnderlayRequest::Prepare {
                intent: intent.clone(),
            })
            .await?
        {
            WindowsUnderlayResponse::Prepared(prepared) => {
                let binding = &prepared.binding;
                if binding.is_valid()
                    && binding.owner_app_id == self.app_id
                    && binding.provider_instance_id == intent.provider_instance_id
                    && binding.provider_generation == intent.provider_generation
                    && binding.operation_id == intent.operation_id
                    && binding.account_id == intent.account_id
                    && binding.session_id == intent.session_id
                    && binding.peer_account_id == intent.peer_account_id
                    && binding.peer_id == intent.peer_id
                    && binding.config_digest == intent.config_digest
                    && prepared.attach_timeout_secs == intent.attach_timeout_secs
                    && prepared.ticket.0 != [0; 32]
                {
                    Ok(prepared)
                } else {
                    Err(invalid_windows_underlay_response())
                }
            }
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    pub async fn bind_windows_underlay_helper(
        &self,
        helper: WindowsBindUnderlayHelper,
    ) -> Result<WindowsBoundUnderlayHelper> {
        if !helper.binding.is_valid()
            || helper.binding.owner_app_id != self.app_id
            || !helper.child.is_well_formed()
        {
            return Err(Error::Protocol("invalid Windows helper binding".into()));
        }
        match self
            .request_windows_underlay(WindowsUnderlayRequest::Bind {
                helper: helper.clone(),
            })
            .await?
        {
            WindowsUnderlayResponse::Bound(bound)
                if bound.status.binding == helper.binding
                    && bound.child == helper.child
                    && bound.pipe.nonce != [0; 32] =>
            {
                Ok(bound)
            }
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    pub async fn windows_underlay_status(
        &self,
        query: UnderlayQuery,
    ) -> Result<Option<UnderlayStatus>> {
        if !query.operation_id.is_valid() {
            return Err(Error::Protocol("invalid Windows underlay operation".into()));
        }
        match self
            .request_windows_underlay(WindowsUnderlayRequest::Get {
                query: query.clone(),
            })
            .await?
        {
            WindowsUnderlayResponse::Status {
                owner_app_id,
                query: echo,
                status,
            } if owner_app_id == self.app_id
                && echo == query
                && status.as_ref().is_none_or(|status| {
                    status.binding.is_valid()
                        && status.binding.owner_app_id == self.app_id
                        && status.binding.provider_instance_id == query.provider_instance_id
                        && status.binding.provider_generation == query.provider_generation
                        && status.binding.operation_id == query.operation_id
                }) =>
            {
                Ok(status)
            }
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    /// Requests cleanup. Only Closed confirms that the retained operation finished.
    pub async fn stop_windows_underlay(&self, binding: LeaseBinding) -> Result<UnderlayStatus> {
        if !binding.is_valid() || binding.owner_app_id != self.app_id {
            return Err(Error::Protocol("invalid Windows underlay binding".into()));
        }
        match self
            .request_windows_underlay(WindowsUnderlayRequest::Stop {
                binding: binding.clone(),
            })
            .await?
        {
            WindowsUnderlayResponse::Stopped(status) if status.binding == binding => Ok(status),
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    pub async fn retire_windows_underlay_operations_through(
        &self,
        retirement: RetireUnderlayOperationsThrough,
    ) -> Result<()> {
        if !SessionOperationId::valid_namespace(&retirement.namespace) || retirement.through == 0 {
            return Err(Error::Protocol(
                "invalid Windows underlay retirement prefix".into(),
            ));
        }
        match self
            .request_windows_underlay(WindowsUnderlayRequest::Retire {
                retirement: retirement.clone(),
            })
            .await?
        {
            WindowsUnderlayResponse::Retired {
                owner_app_id,
                retirement: echo,
            } if owner_app_id == self.app_id && echo == retirement => Ok(()),
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    pub async fn windows_underlay_retired_through(
        &self,
        query: UnderlayRetirementQuery,
    ) -> Result<u64> {
        if !SessionOperationId::valid_namespace(&query.namespace) {
            return Err(Error::Protocol(
                "invalid Windows underlay retirement namespace".into(),
            ));
        }
        match self
            .request_windows_underlay(WindowsUnderlayRequest::RetiredThrough {
                query: query.clone(),
            })
            .await?
        {
            WindowsUnderlayResponse::RetiredThrough {
                owner_app_id,
                query: echo,
                through,
            } if owner_app_id == self.app_id && echo == query => Ok(through),
            _ => Err(invalid_windows_underlay_response()),
        }
    }

    /// Discovers the running Centeral provider for the current OS user.
    pub async fn connect(app_id: impl Into<String>) -> Result<Self> {
        Self::connect_to(app_id, default_endpoint_path()).await
    }

    pub async fn connect_to(
        app_id: impl Into<String>,
        endpoint_path: impl AsRef<Path>,
    ) -> Result<Self> {
        let app_id = app_id.into();
        if !validate_app_id(&app_id) {
            return Err(Error::InvalidAppId(app_id));
        }
        let endpoint_path = endpoint_path.as_ref().to_path_buf();
        let client = Self {
            app_id,
            endpoint_path,
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: None,
        };
        match client.request(Request::Ping).await? {
            Response::Pong => Ok(client),
            response => unexpected(response),
        }
    }

    /// Bind an already approved incoming grant; this is not a user approval API.
    /// On an uncertain reply, query this exact session/grant tuple before any retry.
    pub async fn register_incoming_vpn_packet_grant(
        &self,
        approval: crate::vpn_packet_lane::IncomingVpnPacketApproval,
    ) -> Result<crate::vpn_packet_lane::IncomingVpnPacketAdmission> {
        self.ensure_pinned_underlay_endpoint()?;
        approval.validate()?;
        match self
            .request(Request::RegisterIncomingVpnPacketGrant { approval })
            .await?
        {
            Response::IncomingVpnPacketAdmission(Some(admission)) => Ok(admission),
            response => unexpected(response),
        }
    }
    pub async fn incoming_vpn_packet_grant(
        &self,
        session_id: &str,
        grant_id: &str,
    ) -> Result<Option<crate::vpn_packet_lane::IncomingVpnPacketAdmission>> {
        self.ensure_pinned_underlay_endpoint()?;
        match self
            .request(Request::GetIncomingVpnPacketGrant {
                session_id: session_id.into(),
                grant_id: grant_id.into(),
            })
            .await?
        {
            Response::IncomingVpnPacketAdmission(admission) => Ok(admission),
            response => unexpected(response),
        }
    }
    pub async fn revoke_incoming_vpn_packet_grant(
        &self,
        admission: &crate::vpn_packet_lane::IncomingVpnPacketAdmission,
    ) -> Result<()> {
        self.ensure_pinned_underlay_endpoint()?;
        match self
            .request(Request::RevokeIncomingVpnPacketGrant {
                session_id: admission.approval.session_id.clone(),
                grant_id: admission.approval.grant.grant_id.clone(),
                admission_id: admission.admission_id.clone(),
            })
            .await?
        {
            Response::Applied => Ok(()),
            response => unexpected(response),
        }
    }
    /// Attach the bounded packet consumer to this original pinned Provider only.
    pub async fn connect_vpn_packet_lane(
        &self,
        binding: crate::vpn_packet_lane::VpnPacketBinding,
    ) -> Result<crate::vpn_packet_lane::VpnPacketLane> {
        let endpoint = self.pinned_endpoint.as_ref().ok_or_else(|| {
            Error::Protocol("VPN packet lane requires the original pinned Provider".into())
        })?;
        crate::vpn_packet_lane::VpnPacketLane::connect(
            endpoint.clone(),
            self.app_id.clone(),
            binding,
        )
        .await
    }

    pub async fn connect_incoming_vpn_packet_lane(
        &self,
        binding: crate::vpn_packet_lane::IncomingVpnPacketBinding,
    ) -> Result<crate::vpn_packet_lane::VpnPacketLane> {
        let endpoint = self.pinned_endpoint.as_ref().ok_or_else(|| {
            Error::Protocol("incoming VPN packet lane requires the original pinned Provider".into())
        })?;
        crate::vpn_packet_lane::VpnPacketLane::connect_incoming(
            endpoint.clone(),
            self.app_id.clone(),
            binding,
        )
        .await
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// Refresh the original Provider's short-lived host report for one exact device.
    /// None means this account/device has no current authenticated connection.
    pub async fn observe_vpn_host_availability(
        &self,
        expected_account: &str,
        expected_device: &str,
        account: String,
        device: String,
    ) -> Result<Option<crate::vpn::HostAvailabilityObservation>> {
        self.ensure_pinned_underlay_endpoint()?;
        match self
            .request(Request::ObserveVpnHostAvailability {
                expected_account: expected_account.into(),
                expected_device: expected_device.into(),
                account,
                device,
            })
            .await?
        {
            Response::VpnHostAvailability(value) => Ok(value),
            response => unexpected(response),
        }
    }

    /// Refresh (or withdraw) advisory presence; not a session or route grant.
    pub async fn set_vpn_host_availability(
        &self,
        expected_account: &str,
        expected_device: &str,
        accepting: bool,
    ) -> Result<()> {
        self.ensure_pinned_underlay_endpoint()?;
        let issued_at_unix_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Error::Protocol("Local clock is unavailable".into()))?
            .as_millis()
            .try_into()
            .map_err(|_| Error::Protocol("Local clock is out of range".into()))?;
        self.expect_applied(Request::SetVpnHostAvailability {
            expected_account: expected_account.into(),
            expected_device: expected_device.into(),
            accepting,
            issued_at_unix_millis,
        })
        .await
    }

    pub async fn connection_metrics(&self) -> Result<Vec<crate::protocol::ConnectionMetricRecord>> {
        match self.request(Request::GetConnectionMetrics).await? {
            Response::ConnectionMetrics(metrics) => Ok(metrics),
            response => unexpected(response),
        }
    }

    /// Validates and pins credentials without connecting or sending a Ping.
    ///
    /// This does not verify Provider readiness, authentication or authorization.
    /// Each subsequent request authenticates its own fresh connection against
    /// this exact endpoint and app ID. It never discovers another endpoint or
    /// automatically retries a request, including after a lost response.
    pub fn from_pinned_endpoint(app_id: impl Into<String>, endpoint: Endpoint) -> Result<Self> {
        let app_id = app_id.into();
        if !validate_app_id(&app_id) {
            return Err(Error::InvalidAppId(app_id));
        }
        if endpoint.port == 0
            || endpoint.token.len() != 64
            || !endpoint.token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Error::Protocol("invalid endpoint".into()));
        }
        Ok(Self {
            app_id,
            endpoint_path: Default::default(),
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: Some(endpoint),
        })
    }

    /// Connects to one provider generation using immutable bearer credentials.
    /// Requests never read an endpoint file, including after a provider restart.
    /// Unlike `from_pinned_endpoint`, this verifies responsiveness with a Ping.
    pub async fn connect_to_endpoint(
        app_id: impl Into<String>,
        endpoint: Endpoint,
    ) -> Result<Self> {
        let mut client = Self::from_pinned_endpoint(app_id, endpoint)?;
        let capabilities = client.probe_compact_session_write().await?;
        client.compact_session_write = capabilities.session_write_compact_v1;
        client.guarded_compact_session_write = capabilities.guarded_session_write_compact_v1;
        Ok(client)
    }

    async fn probe_compact_session_write(&self) -> Result<crate::compact_session_write::Capabilities> {
        let endpoint = self
            .pinned_endpoint
            .as_ref()
            .expect("probe requires pinned endpoint");
        let operation = async {
            let envelope = crate::compact_wait::WireEnvelope {
                accept_events_compact_v1: false,
                offer_session_write_compact_v1: true,
                offer_guarded_session_write_compact_v1: true,
                offer_native_folder_actions_v1: false,
                token: endpoint.token.clone(),
                app_id: self.app_id.clone(),
                request: Request::Ping,
            };
            let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port))
                .await
                .map_err(|_| Error::NotRunning)?;
            #[cfg(test)]
            if self.test_transport == crate::framing::TestTransportMode::NoDelay {
                stream.set_nodelay(true)?;
            }
            #[cfg(not(test))]
            write_json(&mut stream, &envelope).await?;
            #[cfg(test)]
            crate::framing::write_json_test(&mut stream, &envelope, self.test_transport).await?;
            let reply = crate::framing::read_message(&mut stream).await?;
            match serde_json::from_slice(&reply)? {
                Response::Pong => Ok(serde_json::from_slice(&reply)?),
                Response::Error { code, message } => Err(Error::Rejected { code, message }),
                response => unexpected(response),
            }
        };
        tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, operation)
            .await
            .map_err(|_| Error::Protocol("IPC request timed out".into()))?
    }

    /// Creates another client handle suitable for a blocking `wait_events` loop.
    pub async fn event_client(&self) -> Result<Self> {
        match &self.pinned_endpoint {
            Some(endpoint) => {
                Self::connect_to_endpoint(self.app_id.clone(), endpoint.clone()).await
            }
            None => Self::connect_to(self.app_id.clone(), &self.endpoint_path).await,
        }
    }

    /// Read the actual native executor epoch on the original Provider. This is
    /// an observation, not enrollment or permission to publish a completion.
    pub async fn native_folder_provider_identity(
        &self,
    ) -> Result<crate::native_folder_session::NativeFolderSessionContext> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol(
                "native folder identity requires a pinned Provider endpoint".into(),
            ));
        }
        match self
            .request(Request::GetNativeFolderProviderIdentity)
            .await?
        {
            Response::NativeFolderProviderIdentity(identity) => Ok(identity),
            response => unexpected(response),
        }
    }

    /// Probe only before attempting a retained session. ReportingUnavailable
    /// permits no operation by itself: an ordinary sync still needs the same
    /// pinned Provider's original identity and resource ACL checks. Never use
    /// this as fallback after an uncertain session open, Begin or data request.
    pub async fn native_folder_capability(
        &self,
    ) -> Result<crate::native_folder_session::NativeFolderCapability> {
        crate::native_folder_session::capability_probe_result(
            self.native_folder_provider_identity().await,
        )
    }

    /// Retain one actual native controller on the original pinned Provider.
    /// Unlike ordinary requests, this socket does not rediscover an endpoint.
    pub async fn open_native_folder_session(
        &self,
        account_public_key: String,
        provider_instance: String,
    ) -> Result<crate::native_folder_session::NativeFolderSession> {
        let endpoint = self.pinned_endpoint.clone().ok_or_else(|| {
            Error::Protocol("native folder execution requires a pinned Provider endpoint".into())
        })?;
        crate::native_folder_session::NativeFolderSession::open(
            self.app_id.clone(),
            endpoint,
            crate::native_folder_session::NativeFolderSessionContext {
                account_public_key,
                provider_instance,
            },
            false,
        )
        .await
    }

    /// Offer action reports in the opening envelope. Old Providers ignore the optional field
    /// and return their ordinary Applied acknowledgement on this same authenticated socket.
    pub async fn open_native_folder_session_with_actions(
        &self,
        account_public_key: String,
        provider_instance: String,
    ) -> Result<crate::native_folder_session::NativeFolderSession> {
        let endpoint = self.pinned_endpoint.clone().ok_or_else(|| {
            Error::Protocol("native folder execution requires a pinned Provider endpoint".into())
        })?;
        crate::native_folder_session::NativeFolderSession::open(
            self.app_id.clone(),
            endpoint,
            crate::native_folder_session::NativeFolderSessionContext {
                account_public_key,
                provider_instance,
            },
            true,
        )
        .await
    }

    pub async fn request(&self, request: Request) -> Result<Response> {
        self.request_wire(request, false).await
    }

    async fn request_wire(&self, request: Request, compact_wait: bool) -> Result<Response> {
        if matches!(&request,Request::EnrollmentControlV1{..}|Request::OwnedRecordV1{..})&&self.pinned_endpoint.is_none(){
            return Err(Error::Protocol("enrollment control requires a pinned Provider client".into()));
        }
        if let Request::KvGetSnapshotRangeIfCurrent { expected, .. } | Request::KvGetSnapshotIfCurrent { expected, .. } = &request {
            self.ensure_pinned_conditional_kv_endpoint()?;
            expected.validate_for(&self.app_id)?;
        }
        if let Request::KvMutateIfCurrent { expected, mutation } = &request {
            self.ensure_pinned_conditional_kv_endpoint()?;
            expected.validate_for(&self.app_id)?;
            mutation.validate()?;
        }
        // These owners belong to the original Provider; never rediscover a replacement endpoint.
        match &request {
            Request::ListFolderExports | Request::ListFolderUploadOffers { .. }
                | Request::ListAndroidUploadOnlyOffers{..}|Request::OpenAndroidUploadOnlySelected{..}
                | Request::WriteOwnAccountFolderIfCurrent{..}|Request::CloseOwnAccountFolderIfCurrent{..} => {
                self.ensure_pinned_folder_endpoint()?
            }
            Request::CheckOwnAccountFolderReadIfCurrent{selected,..}
                | Request::WriteOwnAccountFolderReadIfCurrent{selected,..} => {
                self.ensure_pinned_folder_endpoint()?;
                selected.validate()?;
            }
            Request::GetFolderPolicy(value) => {
                self.ensure_pinned_folder_endpoint()?;
                value.validate()?;
            }
            Request::PreviewFolderPolicy(value) => {
                self.ensure_pinned_folder_endpoint()?;
                value.validate()?;
            }
            Request::UpdateFolderPolicy(value) => {
                self.ensure_pinned_folder_endpoint()?;
                value.validate()?;
            }
            Request::BeginFolderRead(value) => {
                self.ensure_pinned_folder_endpoint()?;
                value.validate()?;
            }
            Request::FolderReadOutput(value) => {
                self.ensure_pinned_folder_endpoint()?;
                value.validate()?;
            }
            Request::GetFolderRead(value) | Request::CloseFolderRead(value) => {
                self.ensure_pinned_folder_endpoint()?;
                value.validate()?;
            }
            Request::RetireFolderReads(value) => {
                self.ensure_pinned_folder_endpoint()?;
                value.validate()?;
            }
            _ => {}
        }
        if matches!(
            &request,
            Request::GetAppRegistrationBinding
                | Request::UnregisterAppIdempotent { .. }
                | Request::GetAppUnregisterOperation { .. }
                | Request::CancelAppUnregisterOperation { .. }
                | Request::RetireAppUnregisterThrough { .. }
        ) {
            self.ensure_pinned_app_unregister_endpoint()?;
        }
        if matches!(
            &request,
            Request::RequestManagedFolderSync { .. }
                | Request::GetManagedFolderSync { .. }
                | Request::ListManagedFolderSync
                | Request::CancelManagedFolderSync { .. }
                | Request::RetireManagedFolderSyncThrough { .. }
        ) {
            self.ensure_pinned_managed_sync_endpoint()?;
        }
        if matches!(
            &request,
            Request::OpenPersistentTcpForward { .. }
                | Request::ListPersistentTcpForwards
                | Request::ClosePersistentTcpForward { .. }
                | Request::OpenPersistentTcpForwardOperation { .. }
                | Request::GetPersistentTcpForwardOperation { .. }
                | Request::ClosePersistentTcpForwardOperation { .. }
                | Request::RetirePersistentTcpForwardOperationsThrough { .. }
                | Request::OpenPersistentForwardOperation { .. }
                | Request::GetPersistentForwardOperation { .. }
                | Request::ClosePersistentForwardOperation { .. }
                | Request::RetirePersistentForwardOperationsThrough { .. }
        ) {
            self.require_persistent_provider_pin()?;
        }
        if matches!(
            &request,
            Request::RegisterIncomingVpnPacketGrant { .. }
                | Request::GetIncomingVpnPacketGrant { .. }
                | Request::RevokeIncomingVpnPacketGrant { .. }
                | Request::BindIncomingVpnPacketLane { .. }
                | Request::WindowsUnderlay { .. }
                | Request::GetUnderlayProviderIdentity
                | Request::GetVpnDnsServiceStatus
                | Request::SetVpnHostAvailability { .. }
                | Request::ObserveVpnHostAvailability { .. }
                | Request::PrepareUnderlay { .. }
                | Request::BindUnderlayHelper { .. }
                | Request::GetUnderlayStatus { .. }
                | Request::StopUnderlay { .. }
                | Request::RetireUnderlayOperationsThrough { .. }
                | Request::GetUnderlayRetiredThrough { .. }
        ) {
            self.ensure_pinned_underlay_endpoint()?;
        }
        let request_timeout = match &request {
            Request::WaitEvents { timeout_ms, .. }
            | Request::WaitDesktopStatusRevision { timeout_ms, .. } => {
                std::time::Duration::from_millis((*timeout_ms).min(30_000))
                    .saturating_add(WAIT_EVENTS_TIMEOUT_SLACK)
            }
            _ => DEFAULT_REQUEST_TIMEOUT,
        };
        let operation = async {
            let endpoint = match &self.pinned_endpoint {
                Some(endpoint) => endpoint.clone(),
                None => read_endpoint(&self.endpoint_path).await?,
            };
            let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port))
                .await
                .map_err(|_| Error::NotRunning)?;
            #[cfg(test)]
            if self.test_transport == crate::framing::TestTransportMode::NoDelay {
                stream.set_nodelay(true)?;
            }
            if self.compact_session_write
                && let Request::SessionWrite {
                    session_id,
                    payload,
                } = &request
                && crate::compact_session_write::eligible(
                    &endpoint.token,
                    &self.app_id,
                    session_id,
                    payload,
                )
            {
                crate::compact_session_write::write(
                    &mut stream,
                    &endpoint.token,
                    &self.app_id,
                    session_id,
                    payload,
                )
                .await?;
            } else if self.guarded_compact_session_write
                && let Request::SessionWriteIfCurrent { context, payload } = &request
                && let Some(metadata) = crate::compact_session_write::guarded_metadata(
                    &endpoint.token,
                    &self.app_id,
                    context,
                    payload,
                )
            {
                // A write attempt has uncertain completion on transport failure.
                // Never reconnect, repin, refresh context or retry in JSON.
                crate::compact_session_write::write_guarded(
                    &mut stream,
                    &endpoint.token,
                    &self.app_id,
                    &metadata,
                    payload,
                )
                .await?;
            } else {
                let envelope = crate::compact_wait::WireEnvelope {
                    accept_events_compact_v1: compact_wait,
                    offer_session_write_compact_v1: false,
                    offer_guarded_session_write_compact_v1: false,
                    offer_native_folder_actions_v1: false,
                    token: endpoint.token,
                    app_id: self.app_id.clone(),
                    request,
                };
                #[cfg(not(test))]
                write_json(&mut stream, &envelope).await?;
                #[cfg(test)]
                crate::framing::write_json_test(&mut stream, &envelope, self.test_transport)
                    .await?;
            }
            let response = if compact_wait {
                let bytes = crate::framing::read_message(&mut stream).await?;
                crate::compact_wait::decode_reply(&bytes)?
            } else {
                read_json(&mut stream).await?
            };
            match response {
                Response::Error { code, message } => Err(Error::Rejected { code, message }),
                response => Ok(response),
            }
        };
        tokio::time::timeout(request_timeout, operation)
            .await
            .map_err(|_| Error::Protocol("IPC request timed out".into()))?
    }

    pub(crate) fn ensure_pinned_folder_endpoint(&self) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol(
                "live folder reads require the original pinned Provider".into(),
            ));
        }
        Ok(())
    }

    /// Reserve a bounded read on an already accepted original hosted session.
    /// After an uncertain response retain this exact immutable request; never create a new ID as retry.
    pub async fn begin_folder_read(
        &self,
        export_id: &str,
        export_revision: u64,
        session_id: &str,
        request_id: u64,
        operation: FolderReadOperation,
    ) -> Result<FolderReadTicket> {
        let request = BeginFolderReadRequest {
            export_id: export_id.into(),
            export_revision,
            session_id: session_id.into(),
            request_id,
            operation,
        };
        match self
            .request(Request::BeginFolderRead(request.clone()))
            .await?
        {
            Response::FolderRead(ticket) => {
                ticket.validate()?;
                if ticket.export_id != request.export_id
                    || ticket.export_revision != request.export_revision
                    || ticket.session_id != request.session_id
                    || ticket.request_id != request.request_id
                    || ticket.operation != request.operation
                {
                    return Err(Error::Protocol(
                        "live folder admission identity changed".into(),
                    ));
                }
                Ok(ticket)
            }
            response => unexpected(response),
        }
    }

    /// Commit one bounded typed output. Lost IPC results require Get, not output replay.
    /// A receipt records Provider commitment/settlement, not remote file receipt or worker join.
    pub async fn folder_read_output(
        &self,
        ticket: &str,
        sequence: u64,
        result: FolderReadResult,
    ) -> Result<FolderReadTicket> {
        match self
            .request(Request::FolderReadOutput(FolderReadOutputRequest {
                ticket: ticket.into(),
                sequence,
                result,
            }))
            .await?
        {
            Response::FolderRead(record) => {
                record.validate()?;
                if record.id != ticket
                    || !record
                        .outputs
                        .iter()
                        .any(|output| output.sequence == sequence)
                {
                    return Err(Error::Protocol(
                        "live folder output receipt does not match request".into(),
                    ));
                }
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Observe the original read and output outcomes without admitting new IO or returning file bytes.
    pub async fn get_folder_read(&self, ticket: &str) -> Result<FolderReadTicket> {
        match self
            .request(Request::GetFolderRead(FolderReadTicketRequest {
                ticket: ticket.into(),
            }))
            .await?
        {
            Response::FolderRead(record) => {
                record.validate()?;
                if record.id != ticket {
                    return Err(Error::Protocol(
                        "live folder status identity changed".into(),
                    ));
                }
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Close new admission; pending output settlement and filesystem-worker closure remain distinct.
    pub async fn close_folder_read(&self, ticket: &str) -> Result<FolderReadTicket> {
        match self
            .request(Request::CloseFolderRead(FolderReadTicketRequest {
                ticket: ticket.into(),
            }))
            .await?
        {
            Response::FolderRead(record) => {
                record.validate()?;
                if record.id != ticket || record.admission != FolderReadAdmission::Closed {
                    return Err(Error::Protocol(
                        "live folder close did not close the original ticket".into(),
                    ));
                }
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Explicitly acknowledge a terminal settled prefix; unused holes are retired as well.
    pub async fn retire_folder_reads(
        &self,
        export_id: &str,
        export_revision: u64,
        session_id: &str,
        through_request: u64,
    ) -> Result<FolderReadsRetired> {
        match self
            .request(Request::RetireFolderReads(RetireFolderReadsRequest {
                export_id: export_id.into(),
                export_revision,
                session_id: session_id.into(),
                through_request,
            }))
            .await?
        {
            Response::FolderReadsRetired(retired) => {
                retired.validate()?;
                if retired.export_id != export_id
                    || retired.export_revision != export_revision
                    || retired.session_id != session_id
                    || retired.through_request < through_request
                {
                    return Err(Error::Protocol(
                        "live folder retirement does not cover the requested prefix".into(),
                    ));
                }
                Ok(retired)
            }
            response => unexpected(response),
        }
    }

    /// Read-only routing hints from this original Provider. Every session and
    /// file operation must still authorize the current resource and exact peer.
    pub async fn folder_exports(
        &self,
    ) -> Result<Vec<crate::live_folder_catalog::FolderCatalogEntry>> {
        match self.request(Request::ListFolderExports).await? {
            Response::FolderExports(entries) => {
                for entry in &entries {
                    entry.validate()?;
                }
                Ok(entries)
            }
            response => unexpected(response),
        }
    }

    /// Current support hints only; the original session must confirm these limits.
    pub async fn folder_upload_offers(
        &self,
    ) -> Result<Vec<crate::live_folder_upload::FolderUploadOffer>> {
        self.folder_upload_offers_checked(None, None).await
    }

    /// Explicit supported chunk ceiling, never a request to widen an approval.
    /// Old Providers ignore this additive field and return their exact old profiles.
    pub async fn folder_upload_offers_with_chunk_limit(
        &self,
        max_chunk_bytes: u32,
    ) -> Result<Vec<crate::live_folder_upload::FolderUploadOffer>> {
        crate::live_folder_upload::validate_chunk_limit(max_chunk_bytes)?;
        self.folder_upload_offers_checked(Some(max_chunk_bytes), None)
            .await
    }

    /// Explicit optional alternate. Old Providers ignore the extra query field
    /// and return their exact8/32KiB base offers; no post-Open fallback is implied.
    pub async fn folder_upload_offers_with_large_chunks(
        &self,
    ) -> Result<Vec<crate::live_folder_upload::FolderUploadOffer>> {
        self.folder_upload_offers_checked(
            Some(crate::live_folder_upload::STREAM_CHUNK_BYTES),
            Some(true),
        )
        .await
    }

    async fn folder_upload_offers_checked(
        &self,
        supported_max_chunk_bytes: Option<u32>,
        include_large_chunks: Option<bool>,
    ) -> Result<Vec<crate::live_folder_upload::FolderUploadOffer>> {
        let ceiling =
            supported_max_chunk_bytes.unwrap_or(crate::live_folder::MAX_CHUNK_BYTES as u32);
        match self
            .request(Request::ListFolderUploadOffers {
                supported_max_chunk_bytes,
                include_large_chunks,
            })
            .await?
        {
            Response::FolderUploadOffers(entries) => {
                let mut identities = std::collections::BTreeSet::new();
                for entry in &entries {
                    entry.validate()?;
                    if entry.profile.limits().max_chunk_bytes > ceiling
                        && !(include_large_chunks == Some(true)
                            && entry.profile
                                == crate::live_folder_upload::UploadProfile::large_chunks())
                    {
                        return Err(Error::Protocol("unsupported folder upload offer".into()));
                    }
                    if !identities.insert((
                        &entry.resource.key.app_id,
                        &entry.resource.key.resource_id,
                        &entry.resource.public_key,
                        &entry.descriptor.host_account,
                        &entry.descriptor.host_device,
                        &entry.descriptor.export_id,
                        entry.descriptor.export_revision,
                    )) {
                        return Err(Error::Protocol("duplicate folder upload offer".into()));
                    }
                }
                Ok(entries)
            }
            response => unexpected(response),
        }
    }

    /// Owner-only policy status. The target identifies an existing approval; it cannot create one.
    pub async fn folder_policy(
        &self,
        target: crate::live_folder_policy::FolderPolicyTarget,
    ) -> Result<crate::live_folder_policy::FolderPolicyState> {
        match self
            .request(Request::GetFolderPolicy(target.clone()))
            .await?
        {
            Response::FolderPolicy(value) => {
                value.validate()?;
                if value.scope.target != target {
                    return Err(Error::Protocol("folder policy target changed".into()));
                }
                Ok(value)
            }
            response => unexpected(response),
        }
    }
    /// Computes requested versus currently effective rights without changing permissions.
    pub async fn preview_folder_policy(
        &self,
        request: crate::live_folder_policy::FolderPolicyPreviewRequest,
    ) -> Result<crate::live_folder_policy::FolderPolicyPreview> {
        match self
            .request(Request::PreviewFolderPolicy(request.clone()))
            .await?
        {
            Response::FolderPolicyPreview(value) => {
                value.validate()?;
                if value.update.scope.target != request.target
                    || value.update.policy != request.policy
                {
                    return Err(Error::Protocol("folder policy preview changed".into()));
                }
                Ok(value)
            }
            response => unexpected(response),
        }
    }
    /// Commit an exact reviewed original-root policy. A changed audience or revision requires fresh review.
    pub async fn update_folder_policy(
        &self,
        update: crate::live_folder_policy::FolderPolicyUpdate,
    ) -> Result<crate::live_folder_policy::FolderPolicyState> {
        let expected = update
            .expected_revision
            .checked_add(1)
            .ok_or_else(|| Error::Protocol("folder policy revision exhausted".into()))?;
        match self
            .request(Request::UpdateFolderPolicy(update.clone()))
            .await?
        {
            Response::FolderPolicy(value) => {
                value.validate()?;
                if value.scope != update.scope
                    || value.revision != expected
                    || value.policy.as_ref() != Some(&update.policy)
                    || value.mode != crate::live_folder_policy::FolderPolicyMode::Explicit
                {
                    return Err(Error::Protocol(
                        "folder policy update identity changed".into(),
                    ));
                }
                Ok(value)
            }
            response => unexpected(response),
        }
    }

    pub async fn register_app(
        &self,
        display_name: impl Into<String>,
        protocols: Vec<String>,
    ) -> Result<AppRecord> {
        for protocol in &protocols {
            ensure_protocol(protocol)?;
        }
        match self
            .request(Request::RegisterApp(AppRegistration {
                display_name: display_name.into(),
                protocols,
            }))
            .await?
        {
            Response::App(app) => Ok(app),
            response => unexpected(response),
        }
    }

    /// Removes this application's registration and all provider-owned resources
    /// and tunnel registrations belonging to it.
    pub async fn unregister_app(&self) -> Result<()> {
        self.expect_applied(Request::UnregisterApp).await
    }

    pub async fn register_resource(
        &self,
        id: impl Into<String>,
        display_name: impl Into<String>,
        kind: ResourceKind,
        metadata: BTreeMap<String, String>,
    ) -> Result<ResourceRecord> {
        let id = id.into();
        if !validate_resource_id(&id) {
            return Err(Error::InvalidResourceId(id));
        }
        match self
            .request(Request::RegisterResource(ResourceRegistration {
                id,
                display_name: display_name.into(),
                kind,
                metadata,
            }))
            .await?
        {
            Response::Resource(resource) => Ok(resource),
            response => unexpected(response),
        }
    }

    pub async fn list_resources(&self) -> Result<Vec<ResourceRecord>> {
        match self.request(Request::ListResources).await? {
            Response::Resources(resources) => Ok(resources),
            response => unexpected(response),
        }
    }

    pub async fn identity(&self) -> Result<(String, ConnectionPolicy)> {
        match self.request(Request::GetIdentity).await? {
            Response::Identity {
                public_key,
                connection_policy,
            } => Ok((public_key, connection_policy)),
            response => unexpected(response),
        }
    }

    pub async fn connection_policy(&self) -> Result<ConnectionPolicy> {
        match self.request(Request::GetConnectionPolicy).await? {
            Response::ConnectionPolicy(policy) => Ok(policy),
            response => unexpected(response),
        }
    }

    pub async fn set_connection_policy(&self, policy: ConnectionPolicy) -> Result<()> {
        self.expect_applied(Request::SetConnectionPolicy { policy })
            .await
    }

    pub async fn people(&self) -> Result<Vec<AccountRecord>> {
        match self.request(Request::ListPeople).await? {
            Response::People(people) => Ok(people),
            response => unexpected(response),
        }
    }

    pub async fn connection_requests(&self) -> Result<Vec<ConnectionRequestRecord>> {
        match self.request(Request::ListConnectionRequests).await? {
            Response::ConnectionRequests(requests) => Ok(requests),
            response => unexpected(response),
        }
    }

    pub async fn connect_account(
        &self,
        public_key: impl Into<String>,
        message: Option<String>,
    ) -> Result<()> {
        self.expect_applied(Request::Connect {
            public_key: public_key.into(),
            message,
        })
        .await
    }

    pub async fn respond_to_connection(&self, request_id: &str, accept: bool) -> Result<()> {
        self.expect_applied(Request::RespondToConnection {
            request_id: request_id.into(),
            accept,
        })
        .await
    }

    pub async fn disconnect_account(&self, public_key: &str) -> Result<()> {
        self.expect_applied(Request::Disconnect {
            public_key: public_key.into(),
        })
        .await
    }

    /// Lists every linked device on the account, including revoked devices.
    pub async fn devices(&self) -> Result<Vec<DeviceRecord>> {
        match self.request(Request::ListDevices).await? {
            Response::Devices(devices) => Ok(devices),
            response => unexpected(response),
        }
    }

    /// Creates a short-lived, single-use code for linking another device.
    pub async fn create_device_invite(
        &self,
        expires_in: std::time::Duration,
    ) -> Result<DeviceInvite> {
        match self
            .request(Request::CreateDeviceInvite {
                expires_in_ms: expires_in.as_millis().try_into().unwrap_or(u64::MAX),
            })
            .await?
        {
            Response::DeviceInvite(invite) => Ok(invite),
            response => unexpected(response),
        }
    }

    /// Read exact immutable pairing review receipts on this pinned Provider.
    pub async fn device_pairing_reviews(&self, expected_account: &str, expected_device: &str) -> Result<crate::protocol::DevicePairingReviews> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol("device pairing review requires a pinned Provider".into()));
        }
        match self.request(Request::ListDevicePairingReviews {
            expected_account: expected_account.into(), expected_device: expected_device.into(),
        }).await? {
            Response::DevicePairingReviews(review) => Ok(review),
            response => unexpected(response),
        }
    }

    /// Create an invite only if the same owner remains current at admission.
    pub async fn create_device_invite_exact(&self, expected_account: &str, expected_device: &str, expires_in: std::time::Duration) -> Result<DeviceInvite> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol("device invite requires a pinned Provider".into()));
        }
        match self.request(Request::CreateDeviceInviteExact {
            expected_account: expected_account.into(), expected_device: expected_device.into(),
            expires_in_ms: expires_in.as_millis().try_into().unwrap_or(u64::MAX),
        }).await? {
            Response::DeviceInvite(invite) => Ok(invite),
            response => unexpected(response),
        }
    }

    /// Apply the exact opaque review, never retarget another pending request.
    pub async fn respond_to_device_pairing_exact(&self, review: crate::protocol::DevicePairingReview, accept: bool) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol("device pairing response requires a pinned Provider".into()));
        }
        self.expect_applied(Request::RespondToDevicePairingExact { review, accept }).await
    }

    /// Accepts or rejects a device that redeemed a pairing invite.
    pub async fn respond_to_device_pairing(&self, request_id: &str, accept: bool) -> Result<()> {
        self.expect_applied(Request::RespondToDevicePairing {
            request_id: request_id.into(),
            accept,
        })
        .await
    }

    pub async fn rename_device(&self, device_id: &str, name: impl Into<String>) -> Result<()> {
        self.expect_applied(Request::RenameDevice {
            device_id: device_id.into(),
            name: name.into(),
        })
        .await
    }

    pub async fn revoke_device(&self, device_id: &str) -> Result<()> {
        self.expect_applied(Request::RevokeDevice {
            device_id: device_id.into(),
        })
        .await
    }

    pub async fn groups(&self) -> Result<Vec<GroupRecord>> {
        match self.request(Request::ListGroups).await? {
            Response::Groups(groups) => Ok(groups),
            response => unexpected(response),
        }
    }

    /// Reads the group and its opaque revision atomically, without mutating legacy state.
    pub async fn group_access_snapshot(&self, group_id: &str) -> Result<GroupAccessSnapshot> {
        match self
            .request(Request::GetGroupAccessSnapshot {
                group_id: group_id.into(),
            })
            .await?
        {
            Response::GroupAccessSnapshot(snapshot) => Ok(snapshot),
            response => unexpected(response),
        }
    }

    pub async fn create_group(&self, name: impl Into<String>) -> Result<GroupRecord> {
        match self
            .request(Request::CreateGroup { name: name.into() })
            .await?
        {
            Response::Group(group) => Ok(group),
            response => unexpected(response),
        }
    }

    pub async fn delete_group(&self, group_id: &str) -> Result<()> {
        self.expect_applied(Request::DeleteGroup {
            group_id: group_id.into(),
        })
        .await
    }

    pub async fn add_group_member(
        &self,
        group_id: &str,
        public_key: &str,
        role: GroupRole,
    ) -> Result<()> {
        self.expect_applied(Request::AddGroupMember {
            group_id: group_id.into(),
            public_key: public_key.into(),
            role,
        })
        .await
    }

    pub async fn remove_group_member(&self, group_id: &str, public_key: &str) -> Result<()> {
        self.expect_applied(Request::RemoveGroupMember {
            group_id: group_id.into(),
            public_key: public_key.into(),
        })
        .await
    }

    pub async fn set_group_role(
        &self,
        group_id: &str,
        public_key: &str,
        role: GroupRole,
    ) -> Result<()> {
        self.expect_applied(Request::SetGroupRole {
            group_id: group_id.into(),
            public_key: public_key.into(),
            role,
        })
        .await
    }

    /// Queries current access only for the exact resource identity reviewed by the caller.
    /// A grant snapshot is not a lease; reads and writes still reauthorize access.
    pub async fn resource_access(
        &self,
        resource_id: &str,
        expected_public_key: &str,
    ) -> Result<crate::protocol::ResourceAccessRecord> {
        if !validate_resource_id(resource_id) {
            return Err(Error::Protocol("invalid resource id".into()));
        }
        match self
            .request(Request::GetResourceAccess {
                resource_id: resource_id.into(),
                expected_public_key: expected_public_key.into(),
            })
            .await?
        {
            Response::ResourceAccess(access) => Ok(access),
            response => unexpected(response),
        }
    }

    /// Shares one resource owned by this application with a group.
    pub async fn share_resource(&self, group_id: &str, resource_id: &str) -> Result<()> {
        self.expect_applied(Request::ShareResource {
            group_id: group_id.into(),
            resource_id: resource_id.into(),
        })
        .await
    }

    pub async fn unshare_resource(&self, group_id: &str, resource_id: &str) -> Result<()> {
        self.expect_applied(Request::UnshareResource {
            group_id: group_id.into(),
            resource_id: resource_id.into(),
        })
        .await
    }

    /// Shares only if the current public key equals the identity the caller reviewed.
    /// A changed/missing resource is rejected; inspect it again before a new request.
    pub async fn share_resource_if_current(
        &self,
        group_id: &str,
        resource_id: &str,
        expected_public_key: &str,
    ) -> Result<()> {
        self.expect_applied(Request::ShareResourceIfCurrent {
            group_id: group_id.into(),
            resource_id: resource_id.into(),
            expected_public_key: expected_public_key.into(),
        })
        .await
    }

    /// Unshares only the reviewed identity. For an unavailable resource's stale grant,
    /// use `unshare_resource` explicitly after reviewing the group and resource ID.
    pub async fn unshare_resource_if_current(
        &self,
        group_id: &str,
        resource_id: &str,
        expected_public_key: &str,
    ) -> Result<()> {
        self.expect_applied(Request::UnshareResourceIfCurrent {
            group_id: group_id.into(),
            resource_id: resource_id.into(),
            expected_public_key: expected_public_key.into(),
        })
        .await
    }

    /// Atomically grants a reviewed bundle in this app's namespace. Group roles
    /// continue to apply to every group resource; this creates no per-resource role.
    pub async fn share_resources_if_current(
        &self,
        group_id: &str,
        expected_group_revision: &str,
        resources: &[ExpectedResourceIdentity],
    ) -> Result<()> {
        self.expect_applied(Request::ShareResourcesIfCurrent {
            group_id: group_id.into(),
            expected_group_revision: expected_group_revision.into(),
            resources: resources.to_vec(),
        })
        .await
    }

    /// Atomically revokes only still-present, reviewed resource identities.
    /// Never automatically retry with refreshed identities or a refreshed revision.
    pub async fn unshare_resources_if_current(
        &self,
        group_id: &str,
        expected_group_revision: &str,
        resources: &[ExpectedResourceIdentity],
    ) -> Result<()> {
        self.expect_applied(Request::UnshareResourcesIfCurrent {
            group_id: group_id.into(),
            expected_group_revision: expected_group_revision.into(),
            resources: resources.to_vec(),
        })
        .await
    }

    fn ensure_pinned_conditional_kv_endpoint(&self) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol(
                "Conditional KV operations require the original pinned Provider".into(),
            ));
        }
        Ok(())
    }

    /// Reads only the exact current target, with original guards retained through storage.
    pub async fn kv_get_snapshot_range_if_current(
        &self,
        expected: &crate::conditional_kv::KvMutationTarget,
        key: &str,
        offset: u64,
        length: u32,
        expected_hash: Option<&str>,
    ) -> Result<ValueRange> {
        match self
            .request(Request::KvGetSnapshotRangeIfCurrent {
                expected: expected.clone(),
                key: key.into(),
                offset,
                length,
                expected_hash: expected_hash.map(str::to_owned),
            })
            .await?
        {
            Response::ValueRange(value) => Ok(value),
            response => unexpected(response),
        }
    }

    /// Read one bounded complete value from the original pinned Provider.
    /// No legacy fallback; the bytes, hash and size must describe the same value.
    pub async fn kv_get_snapshot_if_current(
        &self,
        expected: &crate::conditional_kv::KvMutationTarget,
        key: &str,
    ) -> Result<ValueRange> {
        match self.request(Request::KvGetSnapshotIfCurrent {
            expected: expected.clone(),
            key: key.into(),
        }).await? {
            Response::ValueRange(value) => {
                crate::conditional_kv::validate_full_snapshot(&value)?;
                Ok(value)
            }
            response => unexpected(response),
        }
    }

    /// Mutate only the exact reviewed registration and resource snapshot.
    /// Local validation fails before dispatch. After dispatch, transport/protocol
    /// uncertainty is Unknown, never rejection or permission to retry. No endpoint
    /// rediscovery, retry, refreshed target or legacy fallback is performed.
    pub async fn kv_mutate_if_current(
        &self,
        expected: &crate::conditional_kv::KvMutationTarget,
        mutation: crate::conditional_kv::KvMutation,
    ) -> Result<crate::conditional_kv::KvMutationOutcome> {
        use crate::conditional_kv::KvMutationOutcome;
        self.ensure_pinned_conditional_kv_endpoint()?;
        expected.validate_for(&self.app_id)?;
        mutation.validate()?;
        Ok(
            match self
                .request(Request::KvMutateIfCurrent {
                    expected: expected.clone(),
                    mutation,
                })
                .await
            {
                Ok(Response::KvMutation(outcome)) if outcome.valid_reply() => outcome,
                _ => KvMutationOutcome::Unknown,
            },
        )
    }

    pub async fn kv_put(&self, resource_id: &str, key: &str, value: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::KvPut {
            resource_id: resource_id.into(),
            key: key.into(),
            value,
        })
        .await
    }

    pub async fn kv_get(&self, resource_id: &str, key: &str) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::KvGet {
                resource_id: resource_id.into(),
                key: key.into(),
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => unexpected(response),
        }
    }

    pub async fn kv_delete(&self, resource_id: &str, key: &str) -> Result<()> {
        self.expect_applied(Request::KvDelete {
            resource_id: resource_id.into(),
            key: key.into(),
        })
        .await
    }

    /// Reads at most 32 KiB of a value; an offset past EOF is rejected.
    pub async fn kv_get_range(
        &self,
        resource_id: &str,
        key: &str,
        offset: u64,
        length: u32,
    ) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::KvGetRange {
                resource_id: resource_id.into(),
                key: key.into(),
                offset,
                length,
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => unexpected(response),
        }
    }

    /// Reads a bounded coherent page; changed or missing pinned content is rejected.
    pub async fn kv_get_snapshot_range(
        &self,
        resource_id: &str,
        key: &str,
        offset: u64,
        length: u32,
        expected_hash: Option<&str>,
    ) -> Result<ValueRange> {
        match self
            .request(Request::KvGetSnapshotRange {
                resource_id: resource_id.into(),
                key: key.into(),
                offset,
                length,
                expected_hash: expected_hash.map(str::to_owned),
            })
            .await?
        {
            Response::ValueRange(value) => Ok(value),
            response => unexpected(response),
        }
    }

    pub async fn log_append(&self, resource_id: &str, block: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::LogAppend {
            resource_id: resource_id.into(),
            block,
        })
        .await
    }

    pub async fn log_read(
        &self,
        resource_id: &str,
        start: u64,
        limit: u32,
    ) -> Result<Vec<Vec<u8>>> {
        match self
            .request(Request::LogRead {
                resource_id: resource_id.into(),
                start,
                limit,
            })
            .await?
        {
            Response::Blocks(blocks) => Ok(blocks),
            response => unexpected(response),
        }
    }

    pub async fn file_put(&self, resource_id: &str, path: &str, bytes: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::FilePut {
            resource_id: resource_id.into(),
            path: path.into(),
            bytes,
        })
        .await
    }

    pub async fn file_get(&self, resource_id: &str, path: &str) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::FileGet {
                resource_id: resource_id.into(),
                path: path.into(),
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => unexpected(response),
        }
    }

    /// Reads at most 32 KiB from a file without transferring its entire contents.
    /// An offset past EOF is rejected; an offset at EOF returns an empty value.
    pub async fn file_get_range(
        &self,
        resource_id: &str,
        path: &str,
        offset: u64,
        length: u32,
    ) -> Result<Option<Vec<u8>>> {
        match self
            .request(Request::FileGetRange {
                resource_id: resource_id.into(),
                path: path.into(),
                offset,
                length,
            })
            .await?
        {
            Response::Value(value) => Ok(value),
            response => unexpected(response),
        }
    }

    /// Enumerates files without transferring their contents.
    pub async fn file_list(&self, resource_id: &str, prefix: &str) -> Result<Vec<FileEntry>> {
        match self
            .request(Request::FileList {
                resource_id: resource_id.into(),
                prefix: prefix.into(),
            })
            .await?
        {
            Response::Files(files) => Ok(files),
            response => unexpected(response),
        }
    }

    pub async fn file_delete(&self, resource_id: &str, path: &str) -> Result<()> {
        self.expect_applied(Request::FileDelete {
            resource_id: resource_id.into(),
            path: path.into(),
        })
        .await
    }

    /// Sends one application-defined reliable message to an account or group.
    pub async fn send_message(
        &self,
        target: Target,
        protocol: impl Into<String>,
        payload: Vec<u8>,
    ) -> Result<()> {
        let protocol = protocol.into();
        ensure_protocol(&protocol)?;
        self.expect_applied(Request::SendMessage {
            target,
            protocol,
            payload,
        })
        .await
    }

    /// Opens a generic stream or datagram session for calls, SSH, remote
    /// desktop, live collaboration, or any app-defined protocol.
    pub async fn open_session(
        &self,
        target: Target,
        protocol: impl Into<String>,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord> {
        let protocol = protocol.into();
        ensure_protocol(&protocol)?;
        match self
            .request(Request::OpenSession {
                target,
                protocol,
                transport,
                metadata,
            })
            .await?
        {
            Response::Session(session) => Ok(session),
            response => unexpected(response),
        }
    }

    /// Opens or recovers one durable admission operation without duplicating its session.
    /// Persist the operation before dispatch, and repeat the same immutable arguments
    /// after an uncertain response. A retired operation is never admitted again.
    /// Direct selected own-device upload-only offers. Requires current pinned
    /// native Provider and never falls back to read/go-through generic catalog.
    pub async fn list_android_upload_only_offers(&self,device_id:&str)->Result<Vec<crate::android_upload_only::DiscoveredOffer>>{
        self.ensure_pinned_folder_endpoint()?;
        match self.request(Request::ListAndroidUploadOnlyOffers{device_id:device_id.into()}).await?{
            Response::AndroidUploadOnlyOffers(offers)=>{
                if offers.len()>crate::live_folder::MAX_EXPORTS{return Err(Error::Protocol("Too many original upload-only offers".into()));}
                for offer in &offers{offer.validate()?;}
                Ok(offers)
            }
            other=>Err(Error::Protocol(format!("Unexpected original upload-only catalog response: {}",response_kind(&other)))),
        }
    }
    pub async fn open_android_upload_only_selected(&self,selection:&str,operation:SessionOperationId)->Result<SessionRecord>{
        self.ensure_pinned_folder_endpoint()?;
        match self.request(Request::OpenAndroidUploadOnlySelected{selection:selection.into(),operation}).await?{
            Response::Session(session)=>Ok(session),
            other=>Err(Error::Protocol(format!("Unexpected original upload-only Open response: {}",response_kind(&other)))),
        }
    }
    pub async fn open_session_idempotent(
        &self,
        operation: SessionOperationId,
        target: Target,
        protocol: impl Into<String>,
        transport: SessionTransport,
        metadata: BTreeMap<String, String>,
    ) -> Result<SessionRecord> {
        let protocol = protocol.into();
        ensure_protocol(&protocol)?;
        if !operation.is_valid() {
            return Err(Error::Protocol("invalid session operation identity".into()));
        }
        match self
            .request(Request::OpenSessionIdempotent {
                operation,
                target,
                protocol,
                transport,
                metadata,
            })
            .await?
        {
            Response::Session(session) => Ok(session),
            response => unexpected(response),
        }
    }

    /// Queries local durable admission history. None is not evidence that an
    /// earlier request cannot still arrive: retry only through the same operation.
    pub async fn session_operation(
        &self,
        operation: SessionOperationId,
    ) -> Result<Option<SessionRecord>> {
        if !operation.is_valid() {
            return Err(Error::Protocol("invalid session operation identity".into()));
        }
        match self
            .request(Request::GetSessionOperation { operation })
            .await?
        {
            Response::SessionOperation(session) => Ok(session),
            response => unexpected(response),
        }
    }

    /// Permanently retires a sequence prefix after the caller durably records
    /// completion. All known sessions in the prefix must be Closed or Rejected.
    /// Unused holes are retired too; old or delayed admission can never reuse them.
    pub async fn retire_session_operations_through(
        &self,
        namespace: &str,
        through: u64,
    ) -> Result<()> {
        if !SessionOperationId::valid_namespace(namespace) || through == 0 {
            return Err(Error::Protocol(
                "invalid session operation retirement prefix".into(),
            ));
        }
        self.expect_applied(Request::RetireSessionOperationsThrough {
            namespace: namespace.into(),
            through,
        })
        .await
    }

    /// Reads one current app-owned session. Only an exact not-found response is
    /// absence; transport, unsupported-query and permission errors remain errors.
    pub async fn current_session(&self, session_id: &str) -> Result<Option<SessionRecord>> {
        match self
            .request(Request::GetSession {
                session_id: session_id.into(),
            })
            .await
        {
            Ok(Response::Session(session)) => Ok(Some(session)),
            Ok(response) => unexpected(response),
            Err(Error::Rejected { code, .. }) if code == "not_found" => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Returns one exact Provider-authenticated peer, or rejects an ambiguous route.
    pub async fn session_peer(&self, session_id: &str) -> Result<SessionPeerRecord> {
        match self
            .request(Request::GetSessionPeer {
                session_id: session_id.into(),
            })
            .await?
        {
            Response::SessionPeer(peer) => Ok(peer),
            response => unexpected(response),
        }
    }

    pub async fn accept_session(&self, session_id: &str) -> Result<()> {
        self.expect_applied(Request::AcceptSession {
            session_id: session_id.into(),
        })
        .await
    }

    pub async fn reject_session(&self, session_id: &str) -> Result<()> {
        self.expect_applied(Request::RejectSession {
            session_id: session_id.into(),
        })
        .await
    }

    /// Review the exact own-account destination on an explicitly pinned local
    /// provider. A new provider or peer generation requires fresh user/app review.
    pub async fn session_write_context(&self, session_id: &str) -> Result<crate::protocol::SessionWriteContext> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol("session write context requires pin_provider_generation()".into()));
        }
        match self.request(Request::GetSessionWriteContext { session_id: session_id.into() }).await? {
            Response::SessionWriteContext(context) => Ok(context),
            response => unexpected(response),
        }
    }

    /// Send exactly once under the retained purpose-bound context. Never fall
    /// back to the older unguarded SessionWrite or re-pin a replacement provider.
    pub async fn session_write_if_current(&self, context: crate::protocol::SessionWriteContext, payload: Vec<u8>) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol("session write context requires pin_provider_generation()".into()));
        }
        self.expect_applied(Request::SessionWriteIfCurrent { context, payload }).await
    }

    /// Typed own-account folder path, no old generic fallback.
    pub async fn write_own_account_folder_if_current(&self,context:crate::protocol::OwnAccountFolderContext,payload:Vec<u8>)->Result<()> {
        if self.pinned_endpoint.is_none(){return Err(Error::Protocol("guarded folder requires pinned Provider".into()))}
        self.expect_applied(Request::WriteOwnAccountFolderIfCurrent{context,payload}).await
    }
    /// No-effect, atomic native observation of the exact original route and
    /// selected catalog/resource READ ACL. Never obtains a new guard.
    pub async fn check_own_account_folder_read_if_current(&self,context:crate::protocol::OwnAccountFolderContext,selected:crate::live_folder_catalog::ReadSelection)->Result<()> {
        self.expect_applied(Request::CheckOwnAccountFolderReadIfCurrent{context,selected}).await
    }
    /// Read-only protocol request under the exact original selected scope;
    /// native rechecks selection/access at actual reserved queue commit.
    pub async fn write_own_account_folder_read_if_current(&self,context:crate::protocol::OwnAccountFolderContext,selected:crate::live_folder_catalog::ReadSelection,payload:Vec<u8>)->Result<()> {
        self.expect_applied(Request::WriteOwnAccountFolderReadIfCurrent{context,selected,payload}).await
    }
    pub async fn close_own_account_folder_if_current(&self,context:crate::protocol::OwnAccountFolderContext)->Result<()> {
        if self.pinned_endpoint.is_none(){return Err(Error::Protocol("guarded folder requires pinned Provider".into()))}
        self.expect_applied(Request::CloseOwnAccountFolderIfCurrent{context}).await
    }

    pub async fn session_write(&self, session_id: &str, payload: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::SessionWrite {
            session_id: session_id.into(),
            payload,
        })
        .await
    }

    pub async fn session_send_datagram(&self, session_id: &str, payload: Vec<u8>) -> Result<()> {
        self.expect_applied(Request::SessionSendDatagram {
            session_id: session_id.into(),
            payload,
        })
        .await
    }

    pub async fn close_session(&self, session_id: &str) -> Result<()> {
        self.expect_applied(Request::CloseSession {
            session_id: session_id.into(),
        })
        .await
    }

    pub async fn register_tunnel(
        &self,
        id: impl Into<String>,
        display_name: impl Into<String>,
        transport: TunnelTransport,
        host: impl Into<String>,
        port: u16,
    ) -> Result<TunnelRecord> {
        match self
            .request(Request::RegisterTunnel(TunnelRegistration {
                id: id.into(),
                display_name: display_name.into(),
                transport,
                host: host.into(),
                port,
                control_capability: None,
            }))
            .await?
        {
            Response::Tunnel(tunnel) => Ok(tunnel),
            response => unexpected(response),
        }
    }

    /// Check support without creating a tunnel or opening a remote session.
    pub async fn stream_control_version(&self) -> Result<u16> {
        match self.request(Request::GetStreamControlVersion).await? {
            Response::StreamControlVersion { version } => Ok(version),
            response => unexpected(response),
        }
    }

    /// Only for an independently approved application channel. Never refresh
    /// the endpoint or fall back to general session writes after uncertainty.
    pub async fn owned_record_v1(&self,receipt:crate::protocol::EnrollmentReceiptV1,
        action:crate::protocol::OwnedRecordActionV1)->Result<crate::protocol::OwnedRecordStatusV1>{
        match self.request(Request::OwnedRecordV1{receipt:Box::new(receipt),action:Box::new(action)}).await?{
            Response::OwnedRecordV1(status)=>Ok(*status),
            response=>unexpected(response),
        }
    }

    /// Dedicated metadata-only enrollment control; unavailable on providers
    /// without the qualified capability. No fall back to generic session
    /// operations and no automatic retry or refresh after uncertainty.
    pub async fn enrollment_control_v1(&self,control:crate::protocol::EnrollmentControlRequestV1)
        ->Result<crate::protocol::EnrollmentControlResponseV1>{
        match self.request(Request::EnrollmentControlV1{control}).await?{
            Response::EnrollmentControlV1(reply)=>Ok(reply),
            response=>unexpected(response),
        }
    }

    /// Pins all future requests to the current Provider endpoint generation.
    /// Retain this client through resource cleanup; it never follows file replacement.
    pub async fn pin_provider_generation(&self) -> Result<Self> {
        let endpoint = match &self.pinned_endpoint {
            Some(endpoint) => endpoint.clone(),
            None => read_endpoint(&self.endpoint_path).await?,
        };
        Self::connect_to_endpoint(self.app_id.clone(), endpoint).await
    }

    /// Compares immutable Provider generations without exposing their credentials.
    /// Unpinned handles have no fixed generation and never compare equal here.
    pub fn shares_pinned_provider_generation(&self, other: &Self) -> bool {
        match (&self.pinned_endpoint, &other.pinned_endpoint) {
            (Some(left), Some(right)) => left.port == right.port && left.token == right.token,
            _ => false,
        }
    }

    async fn require_stream_control_version(&self) -> Result<()> {
        match self.stream_control_version().await {
            Ok(crate::host_control::CONTROL_VERSION) => Ok(()),
            Ok(version) => Err(Error::UnsupportedTerminalVersion { version }),
            Err(source) => Err(Error::TerminalSupportUnavailable {
                source: Box::new(source),
            }),
        }
    }

    /// Register a managed local endpoint after side-effect-free version negotiation.
    /// Its secret capability is local runtime state, never a published host record.
    pub async fn register_controlled_tcp_tunnel(
        &self,
        id: impl Into<String>,
        display_name: impl Into<String>,
        host: impl Into<String>,
        endpoint: crate::host_control::HostEndpoint,
    ) -> Result<TunnelRecord> {
        let pinned = self.pin_provider_generation().await.map_err(|source| {
            Error::TerminalSupportUnavailable {
                source: Box::new(source),
            }
        })?;
        pinned.require_stream_control_version().await?;
        let id = id.into();
        match pinned
            .request(Request::RegisterTunnel(TunnelRegistration {
                id: id.clone(),
                display_name: display_name.into(),
                transport: TunnelTransport::Tcp,
                host: host.into(),
                port: endpoint.port,
                control_capability: Some(endpoint.capability.clone()),
            }))
            .await?
        {
            Response::Tunnel(tunnel)
                if tunnel.endpoint_protocol
                    == crate::protocol::TunnelEndpointProtocol::ControlledStreamV1 =>
            {
                Ok(tunnel)
            }
            Response::Tunnel(_) => {
                let cleanup = pinned
                    .remove_controlled_tcp_tunnel(&id, &endpoint.capability, None)
                    .await;
                let detail = cleanup
                    .err()
                    .map(|error| format!("; could not remove unconfirmed registration: {error}"))
                    .unwrap_or_default();
                Err(Error::Protocol(format!(
                    "Provider did not confirm the controlled endpoint{detail}"
                )))
            }
            response => unexpected(response),
        }
    }

    /// Claim a managed endpoint for this owned runtime. The lifetime socket
    /// releases the claim when the host exits; unsupported Providers fail closed.
    /// The returned record is a registration receipt, not an ACL snapshot.
    pub async fn claim_controlled_tcp_tunnel(
        &self,
        id: impl Into<String>,
        display_name: impl Into<String>,
        host: impl Into<String>,
        endpoint: crate::host_control::HostEndpoint,
    ) -> Result<crate::publication_lease::OwnedTunnelPublication> {
        let pinned = self.pin_provider_generation().await.map_err(|source| {
            Error::TerminalSupportUnavailable {
                source: Box::new(source),
            }
        })?;
        pinned.require_stream_control_version().await?;
        let registration = TunnelRegistration {
            id: id.into(),
            display_name: display_name.into(),
            transport: TunnelTransport::Tcp,
            host: host.into(),
            port: endpoint.port,
            control_capability: Some(endpoint.capability.clone()),
        };
        let prepared = match pinned
            .request(Request::PrepareControlledTunnelPublication(
                registration.clone(),
            ))
            .await?
        {
            Response::PreparedTunnelPublication(prepared) => prepared,
            response => return unexpected(response),
        };
        let receipt = &prepared.tunnel;
        if receipt.owner_app != pinned.app_id
            || receipt.id != registration.id
            || receipt.display_name != registration.display_name.trim()
            || receipt.transport != TunnelTransport::Tcp
            || receipt.endpoint_protocol
                != crate::protocol::TunnelEndpointProtocol::ControlledStreamV1
            || receipt.host != registration.host
            || receipt.port != registration.port
            || !receipt.allowed.is_empty()
        {
            // An unattached reservation expires without publishing. Do not
            // remove another publication based on an unconfirmed response.
            return Err(Error::Protocol(
                "Provider returned a mismatched publication reservation".into(),
            ));
        }
        crate::publication_lease::OwnedTunnelPublication::attach(
            pinned,
            prepared,
            endpoint.capability,
        )
        .await
    }

    /// Retire a unique owned lease, preserving even same-endpoint successors.
    pub async fn retire_tunnel_publication(
        &self,
        tunnel_id: &str,
        control_capability: crate::host_control::ControlCapability,
        generation: &str,
        retirement: Option<crate::protocol::TunnelRetirement>,
    ) -> Result<()> {
        self.expect_applied(Request::RetireTunnelPublication {
            tunnel_id: tunnel_id.into(),
            control_capability,
            generation: generation.into(),
            retirement,
        })
        .await
    }

    /// Retire only this runtime publication. A replacement capability produces
    /// publication_replaced; no newer tunnel or public resource is modified.
    pub async fn remove_controlled_tcp_tunnel(
        &self,
        tunnel_id: &str,
        capability: &crate::host_control::ControlCapability,
        retirement: Option<crate::protocol::TunnelRetirement>,
    ) -> Result<()> {
        self.expect_applied(Request::RemoveControlledTunnel {
            tunnel_id: tunnel_id.into(),
            control_capability: capability.clone(),
            retirement,
        })
        .await
    }

    pub async fn tunnels(&self) -> Result<Vec<TunnelRecord>> {
        match self.request(Request::ListTunnels).await? {
            Response::Tunnels(tunnels) => Ok(tunnels),
            response => unexpected(response),
        }
    }

    pub async fn set_tunnel_access(
        &self,
        tunnel_id: &str,
        target: Target,
        allowed: bool,
    ) -> Result<()> {
        self.expect_applied(Request::SetTunnelAccess {
            tunnel_id: tunnel_id.into(),
            target,
            allowed,
        })
        .await
    }

    pub async fn remove_tunnel(&self, tunnel_id: &str) -> Result<()> {
        self.expect_applied(Request::RemoveTunnel {
            tunnel_id: tunnel_id.into(),
        })
        .await
    }

    pub async fn open_tunnel(
        &self,
        target: Target,
        tunnel_id: &str,
        transport: TunnelTransport,
    ) -> Result<SessionRecord> {
        match self
            .request(Request::OpenTunnel {
                target,
                tunnel_id: tunnel_id.into(),
                transport,
            })
            .await?
        {
            Response::Session(session) => Ok(session),
            response => unexpected(response),
        }
    }

    /// Opens a single-use loopback TCP port backed by a remote Centeral
    /// tunnel. This lets unmodified clients such as OpenSSH use Centeral.
    pub async fn open_local_tcp_forward(
        &self,
        target: Target,
        tunnel_id: &str,
    ) -> Result<crate::protocol::LocalForwardRecord> {
        match self
            .request(Request::OpenLocalTcpForward {
                target,
                tunnel_id: tunnel_id.into(),
                require_stream_control: false,
            })
            .await?
        {
            Response::LocalForward(forward) => Ok(forward),
            response => unexpected(response),
        }
    }

    /// Open a persistent loopback listener. Use a Client returned by
    /// pin_provider_generation(), and retain that same Client to list/close.
    /// A listener waits for local clients; each connection repeats remote ACL
    /// checks and requires TCP stream v2. Unsupported peers never fall back to
    /// the legacy single-use relay. Port 0 chooses an ephemeral local port.
    /// If the reply is lost, inspect list_persistent_tcp_forwards() through this
    /// same pinned Client before acting again. Open has no idempotency key:
    /// blindly retrying it can create a second listener.
    pub async fn open_persistent_tcp_forward(
        &self,
        target: Target,
        tunnel_id: &str,
        local_port: u16,
    ) -> Result<crate::protocol::PersistentForwardRecord> {
        self.require_persistent_provider_pin()?;
        match self
            .request(Request::OpenPersistentTcpForward {
                target,
                tunnel_id: tunnel_id.into(),
                local_port,
            })
            .await?
        {
            Response::PersistentForward(record) => Ok(record),
            response => unexpected(response),
        }
    }

    /// Lists only this caller application's forwards in the pinned Provider.
    pub async fn list_persistent_tcp_forwards(
        &self,
    ) -> Result<Vec<crate::protocol::PersistentForwardRecord>> {
        self.require_persistent_provider_pin()?;
        match self.request(Request::ListPersistentTcpForwards).await? {
            Response::PersistentForwards(records) => Ok(records),
            response => unexpected(response),
        }
    }

    /// Stop admission and join every locally owned stream. Inspect both result
    /// flags; retry this same ID when remote settlement is pending. Neither
    /// local close nor a lost IPC response proves remote cleanup.
    /// A successful Close removes the listener. If its reply is lost, a later
    /// retry can return not-found; that error does not prove either cleanup flag.
    pub async fn close_persistent_tcp_forward(
        &self,
        forward_id: &str,
    ) -> Result<crate::protocol::PersistentForwardCloseOutcome> {
        self.require_persistent_provider_pin()?;
        match self
            .request(Request::ClosePersistentTcpForward {
                forward_id: forward_id.into(),
            })
            .await?
        {
            Response::PersistentForwardClosed(outcome) => Ok(outcome),
            response => unexpected(response),
        }
    }

    /// Open or reconcile one caller-persisted listener operation in this pinned
    /// Provider. Persist the ID, account and full request before dispatch; an
    /// uncertain reply must reuse them. This method never rediscovers a Provider
    /// or retries automatically. Inspect phase/provider_current before use.
    pub async fn open_persistent_tcp_forward_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
        target: Target,
        tunnel_id: &str,
        local_port: u16,
    ) -> Result<crate::protocol::PersistentForwardOperationRecord> {
        self.require_persistent_provider_pin()?;
        let specification = crate::protocol::PersistentForwardOperationRequest {
            target: target.clone(),
            tunnel_id: tunnel_id.into(),
            local_port,
        };
        match self
            .request(Request::OpenPersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
                target,
                tunnel_id: tunnel_id.into(),
                local_port,
            })
            .await?
        {
            Response::PersistentForwardOperation(Some(record)) => {
                validate_persistent_operation_record(&record, &operation_id, expected_account)?;
                if record.request.as_ref() != Some(&specification)
                    && !(record.request.is_none()
                        && record.phase
                            == crate::protocol::PersistentForwardOperationPhase::Cancelled)
                {
                    return Err(Error::Protocol(
                        "persistent TCP operation request changed".into(),
                    ));
                }
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Read this application's exact operation without opening or reconnecting.
    /// None is not proof that an earlier request cannot still be delivered.
    pub async fn get_persistent_tcp_forward_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
    ) -> Result<Option<crate::protocol::PersistentForwardOperationRecord>> {
        self.require_persistent_provider_pin()?;
        match self
            .request(Request::GetPersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
            })
            .await?
        {
            Response::PersistentForwardOperation(record) => {
                if let Some(record) = &record {
                    validate_persistent_operation_record(record, &operation_id, expected_account)?;
                }
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Stop this exact operation or durably fence an Open not yet admitted.
    /// Repeat the same ID after a lost reply. Only a returned actual close
    /// outcome proves socket cleanup; Cancelled means no socket was admitted.
    pub async fn close_persistent_tcp_forward_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
    ) -> Result<crate::protocol::PersistentForwardOperationRecord> {
        self.require_persistent_provider_pin()?;
        match self
            .request(Request::ClosePersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
            })
            .await?
        {
            Response::PersistentForwardOperation(Some(record)) => {
                validate_persistent_operation_record(&record, &operation_id, expected_account)?;
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Retire terminal receipts only after saving their outcomes locally. The
    /// namespace high-water mark prevents late requests from recreating them.
    pub async fn retire_persistent_tcp_forward_operations_through(
        &self,
        namespace: &str,
        through: u64,
        expected_account: &str,
    ) -> Result<()> {
        self.require_persistent_provider_pin()?;
        self.expect_applied(Request::RetirePersistentTcpForwardOperationsThrough {
            namespace: namespace.into(),
            through,
            expected_account: expected_account.into(),
        })
        .await
    }

    /// Open one explicit transport operation without rediscovery or retries.
    /// Save the exact ID/specification first. UDP Stop proves local cleanup only.
    pub async fn open_persistent_forward_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
        target: Target,
        tunnel_id: &str,
        local_port: u16,
        transport: TunnelTransport,
    ) -> Result<crate::protocol::TransportForwardOperationRecord> {
        self.require_persistent_provider_pin()?;
        if transport == TunnelTransport::Udp
            && !matches!(
                &target,
                Target::Device { .. } | Target::AccountDevice { .. }
            )
        {
            return Err(Error::Protocol(
                "UDP forwarding requires one exact device".into(),
            ));
        }
        let specification = crate::protocol::PersistentForwardOperationRequest {
            target: target.clone(),
            tunnel_id: tunnel_id.into(),
            local_port,
        };
        match self
            .request(Request::OpenPersistentForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
                target,
                tunnel_id: tunnel_id.into(),
                local_port,
                transport,
            })
            .await?
        {
            Response::ForwardOperation(Some(record)) => {
                validate_transport_operation_record(
                    &record,
                    &operation_id,
                    expected_account,
                    transport,
                )?;
                if record.operation.request.as_ref() != Some(&specification)
                    && !(record.operation.request.is_none()
                        && record.operation.phase
                            == crate::protocol::PersistentForwardOperationPhase::Cancelled)
                {
                    return Err(Error::Protocol("forward operation request changed".into()));
                }
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Query only the exact original operation. Absence does not fence late Open.
    pub async fn get_persistent_forward_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
        transport: TunnelTransport,
    ) -> Result<Option<crate::protocol::TransportForwardOperationRecord>> {
        self.require_persistent_provider_pin()?;
        match self
            .request(Request::GetPersistentForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
                transport,
            })
            .await?
        {
            Response::ForwardOperation(record) => {
                if let Some(value) = &record {
                    validate_transport_operation_record(
                        value,
                        &operation_id,
                        expected_account,
                        transport,
                    )?;
                }
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Stop/fence the same operation. UDP's outcome never proves a remote join.
    pub async fn close_persistent_forward_operation(
        &self,
        operation_id: SessionOperationId,
        expected_account: &str,
        transport: TunnelTransport,
    ) -> Result<crate::protocol::TransportForwardOperationRecord> {
        self.require_persistent_provider_pin()?;
        match self
            .request(Request::ClosePersistentForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.into(),
                transport,
            })
            .await?
        {
            Response::ForwardOperation(Some(record)) => {
                validate_transport_operation_record(
                    &record,
                    &operation_id,
                    expected_account,
                    transport,
                )?;
                Ok(record)
            }
            response => unexpected(response),
        }
    }

    /// Retire a mixed prefix only after its actual terminal outcomes are saved.
    pub async fn retire_persistent_forward_operations_through(
        &self,
        namespace: &str,
        through: u64,
        expected_account: &str,
    ) -> Result<()> {
        self.require_persistent_provider_pin()?;
        self.expect_applied(Request::RetirePersistentForwardOperationsThrough {
            namespace: namespace.into(),
            through,
            expected_account: expected_account.into(),
        })
        .await
    }

    fn require_persistent_provider_pin(&self) -> Result<()> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol(
                "persistent TCP forwards require pin_provider_generation()".into(),
            ));
        }
        Ok(())
    }

    /// Admit a terminal with an independently owned lifetime lease. Dropping the
    /// returned owner requests cancellation; stdin half-close still drains output.
    pub async fn open_controlled_local_tcp_forward(
        &self,
        target: Target,
        tunnel_id: &str,
    ) -> Result<crate::OwnedLocalForward> {
        self.open_controlled_local_tcp_forward_with_local_echo(target, tunnel_id, false)
            .await
    }

    /// A locally edited terminal may ask its managed shell to avoid echoing input again.
    /// This does not change the forwarded bytes or enable remote terminal editing.
    pub async fn open_controlled_local_tcp_forward_with_local_echo(
        &self,
        target: Target,
        tunnel_id: &str,
        local_echo: bool,
    ) -> Result<crate::OwnedLocalForward> {
        let pinned = self.pin_provider_generation().await.map_err(|source| {
            Error::TerminalSupportUnavailable {
                source: Box::new(source),
            }
        })?;
        pinned.require_stream_control_version().await?;
        match pinned
            .request(Request::PrepareControlledLocalForward {
                target: target.clone(),
                tunnel_id: tunnel_id.into(),
                local_echo,
            })
            .await?
        {
            Response::PreparedLocalForward(prepared) => {
                crate::OwnedLocalForward::attach(pinned, prepared, target, tunnel_id).await
            }
            response => unexpected(response),
        }
    }

    pub async fn close_local_forward(&self, forward_id: &str) -> Result<()> {
        self.expect_applied(Request::CloseLocalForward {
            forward_id: forward_id.into(),
        })
        .await
    }

    pub async fn poll_events(&self, after_sequence: u64, limit: u32) -> Result<Vec<EventRecord>> {
        match self
            .request(Request::PollEvents {
                after_sequence,
                limit,
            })
            .await?
        {
            Response::Events(events) => Ok(events),
            response => unexpected(response),
        }
    }

    /// Query or await volatile desktop device status invalidation. The caller
    /// must retain the same authenticated Provider generation across query,
    /// coherent snapshot reads, and subsequent wait. There is no app registration.
    pub async fn desktop_status_revision(&self, after: Option<u64>, timeout: std::time::Duration) -> Result<(u64,u64)> {
        if self.pinned_endpoint.is_none() {
            return Err(Error::Protocol("desktop status revision requires pin_provider_generation()".into()));
        }
        match self.request(Request::WaitDesktopStatusRevision {
            after, timeout_ms: timeout.as_millis().min(30_000) as u64,
        }).await? {
            Response::DesktopStatusRevision { revision, owner_revision } => Ok((revision,owner_revision)),
            response => unexpected(response),
        }
    }

    /// Waits until an event is available or the timeout expires.
    pub async fn wait_events(
        &self,
        after_sequence: u64,
        limit: u32,
        timeout: std::time::Duration,
    ) -> Result<Vec<EventRecord>> {
        self.wait_events_wire(after_sequence, limit, timeout, false)
            .await
    }

    /// Waits for the same ordered events, allowing the Provider to encode session bytes compactly.
    pub async fn wait_events_compact(
        &self,
        after_sequence: u64,
        limit: u32,
        timeout: std::time::Duration,
    ) -> Result<Vec<EventRecord>> {
        self.wait_events_wire(after_sequence, limit, timeout, true)
            .await
    }

    async fn wait_events_wire(
        &self,
        after_sequence: u64,
        limit: u32,
        timeout: std::time::Duration,
        compact: bool,
    ) -> Result<Vec<EventRecord>> {
        match self
            .request_wire(
                Request::WaitEvents {
                    after_sequence,
                    limit,
                    timeout_ms: timeout.as_millis().min(30_000) as u64,
                },
                compact,
            )
            .await?
        {
            Response::Events(events) => Ok(events),
            response => unexpected(response),
        }
    }

    pub async fn notify(&self, notification: NotificationRequest) -> Result<()> {
        self.expect_applied(Request::Notify(notification)).await
    }

    async fn expect_applied(&self, request: Request) -> Result<()> {
        match self.request(request).await? {
            Response::Applied => Ok(()),
            response => unexpected(response),
        }
    }
}

fn response_kind(response: &Response) -> &'static str {
    match response {
        Response::EnrollmentControlV1(_) => "enrollment_control_v1",
        Response::OwnedRecordV1(_) => "owned_record_v1",
        Response::NativeFolderTargets(_) => "native_folder_targets",
        Response::NativeFolderActionCheck(_) => "native_folder_action_check",
        Response::NativeFolderActionKey(_) => "native_folder_action_key",
        Response::NativeFolderActionsReady => "native_folder_actions_ready",
        Response::NativeFolderCheck(_) => "native_folder_check",
        Response::NativeFolderProviderIdentity(_) => "native_folder_provider_identity",
        Response::AppRegistrationBinding(_) => "app_registration_binding",
        Response::AppUnregisterOperation(_) => "app_unregister_operation",
        Response::IncomingVpnPacketAdmission(_) => "incoming_vpn_packet_admission",
        Response::ManagedFolderSync(_) => "managed_folder_sync",
        Response::ManagedFolderSyncOperation(_) => "managed_folder_sync_operation",
        Response::ManagedFolderSyncs(_) => "managed_folder_syncs",
        Response::LocalIntegrationCleanup(_) => "local_integration_cleanup",
        Response::Pong => "pong",
        Response::WindowsUnderlay(_) => "windows_underlay",
        Response::UnderlayProviderIdentity(_) => "underlay_provider_identity",
        Response::VpnDnsServiceStatus(_) => "vpn_dns_service_status",
        Response::FolderRead(_) => "folder_read",
        Response::FolderExports(_) => "folder_exports",
        Response::FolderUploadOffers(_) => "folder_upload_offers",
        Response::AndroidUploadOnlyOffers(_) => "android_upload_only_offers",
        Response::FolderPolicy(_) => "folder_policy",
        Response::FolderPolicyPreview(_) => "folder_policy_preview",
        Response::FolderReadsRetired(_) => "folder_reads_retired",
        Response::UnderlayPrepared(_) => "underlay_prepared",
        Response::UnderlayStatus(_) => "underlay_status",
        Response::UnderlayRetiredThrough(_) => "underlay_retired_through",
        Response::StreamControlVersion { .. } => "stream_control_version",
        Response::Identity { .. } => "identity",
        Response::App(_) => "app",
        Response::Resource(_) => "resource",
        Response::Resources(_) => "resources",
        Response::ResourceAccess(_) => "resource_access",
        Response::ConnectionPolicy(_) => "connection_policy",
        Response::People(_) => "people",
        Response::ConnectionRequests(_) => "connection_requests",
        Response::Device(_) => "device",
        Response::Devices(_) => "devices",
        Response::DeviceInvite(_) => "device_invite",
        Response::DevicePairingReviews(_) => "device_pairing_reviews",
        Response::Group(_) => "group",
        Response::Groups(_) => "groups",
        Response::GroupAccessSnapshot(_) => "group_access_snapshot",
        Response::Session(_) => "session",
        Response::SessionPeer(_) => "session_peer",
        Response::SessionWriteContext(_) => "session_write_context",
        Response::SessionOperation(_) => "session_operation",
        Response::ConnectionMetrics(_) => "connection_metrics",
        Response::VpnHostAvailability(_) => "vpn_host_availability",
        Response::Tunnel(_) => "tunnel",
        Response::LocalForward(_) => "local_forward",
        Response::PersistentForward(_) => "persistent_forward",
        Response::PersistentForwards(_) => "persistent_forwards",
        Response::PersistentForwardClosed(_) => "persistent_forward_closed",
        Response::PersistentForwardOperation(_) => "persistent_forward_operation",
        Response::ForwardOperation(_) => "forward_operation",
        Response::PreparedLocalForward(_) => "prepared_local_forward",
        Response::PreparedTunnelPublication(_) => "prepared_tunnel_publication",
        Response::Tunnels(_) => "tunnels",
        Response::Events(_) => "events",
        Response::DesktopStatusRevision { .. } => "desktop_status_revision",
        Response::Value(_) => "value",
        Response::ValueRange(_) => "value_range",
        Response::KvMutation(_) => "kv_mutation",
        Response::Files(_) => "files",
        Response::Blocks(_) => "blocks",
        Response::Applied => "applied",
        Response::Error { .. } => "error",
    }
}

fn invalid_windows_underlay_response() -> Error {
    Error::Protocol("Windows underlay response does not match the request".into())
}

fn unexpected<T>(response: Response) -> Result<T> {
    Err(Error::Protocol(format!(
        "unexpected response type: {}",
        response_kind(&response)
    )))
}

fn validate_persistent_operation_record(
    record: &crate::protocol::PersistentForwardOperationRecord,
    operation_id: &SessionOperationId,
    expected_account: &str,
) -> Result<()> {
    if record.operation_id != *operation_id
        || record.account_public_key != expected_account
        || record.provider_instance.is_empty()
    {
        return Err(Error::Protocol(
            "persistent TCP operation identity changed".into(),
        ));
    }
    Ok(())
}

fn validate_transport_operation_record(
    record: &crate::protocol::TransportForwardOperationRecord,
    operation_id: &SessionOperationId,
    expected_account: &str,
    transport: TunnelTransport,
) -> Result<()> {
    use crate::protocol::PersistentForwardOperationPhase as Phase;
    if record.operation.operation_id != *operation_id
        || record.operation.account_public_key != expected_account
        || record.operation.provider_instance.is_empty()
    {
        return Err(Error::Protocol("forward operation identity changed".into()));
    }
    let invalid = || Error::Protocol("forward operation transport or outcome changed".into());
    if record.transport != transport {
        return Err(invalid());
    }
    match transport {
        TunnelTransport::Tcp if record.udp_close.is_some() => return Err(invalid()),
        TunnelTransport::Tcp => {}
        TunnelTransport::Udp => {
            if record.operation.close.is_some()
                || record.operation.request.as_ref().is_some_and(|request| {
                    !matches!(
                        &request.target,
                        Target::Device { .. } | Target::AccountDevice { .. }
                    )
                })
            {
                return Err(invalid());
            }
            if let Some(forward) = &record.operation.forward {
                let Some(request) = &record.operation.request else {
                    return Err(invalid());
                };
                if forward.id.is_empty()
                    || forward.target != request.target
                    || forward.tunnel_id != request.tunnel_id
                    || forward.host != "127.0.0.1"
                    || forward.port == 0
                    || (request.local_port != 0 && forward.port != request.local_port)
                {
                    return Err(invalid());
                }
            }
            if let Some(close) = &record.udp_close
                && (close.forward_id.is_empty()
                    || record
                        .operation
                        .forward
                        .as_ref()
                        .is_some_and(|forward| forward.id != close.forward_id)
                    || close.pending_associations.iter().any(|pending| {
                        pending.association_id.is_empty()
                            || !pending.operation_id.is_valid()
                            || pending.session_id.as_ref().is_some_and(String::is_empty)
                    })
                    || (close.local_session_closes_accepted
                        && (!close.pending_associations.is_empty()
                            || close.untracked_cleanup_associations != 0)))
            {
                return Err(invalid());
            }
            if (record.operation.phase == Phase::Closed
                && !record
                    .udp_close
                    .as_ref()
                    .is_some_and(|close| close.is_locally_closed()))
                || (matches!(record.operation.phase, Phase::Failed | Phase::Cancelled)
                    && record.udp_close.is_some())
            {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn ensure_protocol(protocol: &str) -> Result<()> {
    if validate_protocol(protocol) {
        Ok(())
    } else {
        Err(Error::Protocol("invalid application protocol id".into()))
    }
}

#[cfg(test)]
#[path = "client_pinned_endpoint_tests.rs"]
mod pinned_endpoint_tests;

#[cfg(test)]
#[path = "transport_forward_tests.rs"]
mod transport_forward_tests;

#[cfg(test)]
mod privacy_tests {
    use super::*;

    #[tokio::test]
    async fn malformed_endpoint_json_redacts_values_and_preserves_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("endpoint.json");
        assert!(matches!(read_endpoint(&path).await, Err(Error::NotRunning)));
        let marker = "benign-endpoint-parser-marker";
        let bytes = serde_json::to_vec(marker).unwrap();
        std::fs::write(&path, &bytes).unwrap();

        let Err(error) = read_endpoint(&path).await else {
            panic!("wrong-shaped endpoint must fail");
        };

        assert!(matches!(&error, Error::Protocol(message) if message == "invalid endpoint file"));
        assert_eq!(
            error.to_string(),
            "IPC protocol error: invalid endpoint file"
        );
        assert!(!format!("{error:?}").contains(marker));
        assert!(std::error::Error::source(&error).is_none());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn unexpected_session_write_context_diagnostic_redacts_context() {
        let marker = "synthetic-private-context-marker";
        let error = unexpected::<()>(Response::SessionWriteContext(crate::protocol::SessionWriteContext {
            provider_generation: marker.into(), local_policy_revision: Some(7),
            expected_account: "a".repeat(64), expected_local_device: "b".repeat(64),
            session_id: "synthetic-session".into(), session_created_at: 1,
            expected_peer_device: "c".repeat(64), expected_protocol: "synthetic/test".into(),
            expected_initiated_by_local: true, peer_transport_generation: 9,
        })).expect_err("mismatched response must fail");
        assert_eq!(error.to_string(), "IPC protocol error: unexpected response type: session_write_context");
        assert!(!format!("{error:?}").contains(marker));
    }

    #[test]
    fn unexpected_response_errors_do_not_echo_payloads() {
        let secret = "sensitive-response-value";
        let error = unexpected::<()>(Response::Value(Some(secret.as_bytes().to_vec())))
            .expect_err("mismatched response must fail");
        let message = error.to_string();

        assert_eq!(
            message,
            "IPC protocol error: unexpected response type: value"
        );
        assert!(!message.contains(secret));
    }
}

#[cfg(test)]
mod controlled_terminal_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct CapabilityHandler {
        supported: bool,
        swap_endpoint: Option<(std::path::PathBuf, Endpoint)>,
        mutations: Arc<Mutex<Vec<String>>>,
    }

    impl crate::Handler for CapabilityHandler {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            match request {
                Request::Ping => Response::Pong,
                Request::GetStreamControlVersion if self.supported => {
                    if let Some((path, endpoint)) = &self.swap_endpoint {
                        std::fs::write(path, serde_json::to_vec(endpoint).unwrap()).unwrap();
                    }
                    Response::StreamControlVersion {
                        version: crate::host_control::CONTROL_VERSION,
                    }
                }
                Request::GetStreamControlVersion => Response::Error {
                    code: "unsupported".into(),
                    message: "test provider has no terminal support".into(),
                },
                Request::RegisterTunnel(registration) => {
                    self.mutations
                        .lock()
                        .unwrap()
                        .push(format!("register:{}", registration.id));
                    Response::Tunnel(TunnelRecord {
                        endpoint_protocol: crate::protocol::TunnelEndpointProtocol::Raw,
                        owner_app: app_id.into(),
                        id: registration.id,
                        display_name: registration.display_name,
                        transport: registration.transport,
                        host: registration.host,
                        port: registration.port,
                        allowed: Vec::new(),
                    })
                }
                Request::PrepareControlledLocalForward {
                    tunnel_id,
                    local_echo,
                    ..
                } => {
                    self.mutations
                        .lock()
                        .unwrap()
                        .push(format!("prepare:{tunnel_id}:local_echo={local_echo}"));
                    // Invalid admission data must still release only this Provider's
                    // prepared forward, preserving the original admission failure.
                    Response::PreparedLocalForward(crate::protocol::PreparedLocalForward {
                        forward_id: "owned-forward".into(),
                        session_id: "owned-session".into(),
                        generation: "owned-generation".into(),
                        lease: crate::host_control::HostEndpoint {
                            port: 0,
                            ..endpoint()
                        },
                        admission_timeout_ms: 20_000,
                    })
                }
                Request::RemoveControlledTunnel {
                    tunnel_id,
                    control_capability,
                    retirement,
                } => {
                    assert_eq!(control_capability, endpoint().capability);
                    assert!(retirement.is_none());
                    self.mutations
                        .lock()
                        .unwrap()
                        .push(format!("remove:{tunnel_id}"));
                    Response::Applied
                }
                Request::CloseLocalForward { forward_id } => {
                    self.mutations
                        .lock()
                        .unwrap()
                        .push(format!("close:{forward_id}"));
                    Response::Applied
                }
                _ => Response::Applied,
            }
        }
    }

    fn endpoint() -> crate::host_control::HostEndpoint {
        crate::host_control::HostEndpoint {
            port: 12345,
            capability: crate::host_control::ControlCapability::from_hex(&"d5".repeat(32)).unwrap(),
        }
    }

    #[test]
    fn pinned_generation_comparison_rejects_replaced_credentials_and_unpinned_handles() {
        let client = |port, token: &str| Client {
            app_id: "owned.terminal".into(),
            endpoint_path: "unchanged-endpoint-path.json".into(),
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: Some(Endpoint {
                port,
                token: token.repeat(32),
            }),
        };
        let first = client(12345, "a1");
        assert!(first.shares_pinned_provider_generation(&client(12345, "a1")));
        // A restarted Provider can reuse the listening port, but not its bearer token.
        assert!(!first.shares_pinned_provider_generation(&client(12345, "b2")));
        assert!(!first.shares_pinned_provider_generation(&client(12346, "a1")));
        let mut unpinned = client(12345, "a1");
        unpinned.pinned_endpoint = None;
        assert!(!first.shares_pinned_provider_generation(&unpinned));
        assert!(!unpinned.shares_pinned_provider_generation(&first));
        assert!(!unpinned.shares_pinned_provider_generation(&unpinned));
    }

    #[tokio::test]
    async fn controlled_helpers_negotiate_before_creating_resources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("endpoint.json");
        let mutations = Arc::new(Mutex::new(Vec::new()));
        let server = crate::Server::bind(
            &path,
            CapabilityHandler {
                supported: false,
                swap_endpoint: None,
                mutations: mutations.clone(),
            },
        )
        .await
        .unwrap();
        let task = tokio::spawn(server.run());
        let client = Client::connect_to("owned.terminal", &path).await.unwrap();
        let registration = client
            .register_controlled_tcp_tunnel("owned-shell", "Shell", "127.0.0.1", endpoint())
            .await
            .unwrap_err();
        let forward = client
            .open_controlled_local_tcp_forward(Target::device("owned-device"), "owned-shell")
            .await
            .unwrap_err();
        for failure in [registration, forward] {
            match failure {
                Error::TerminalSupportUnavailable { source } => {
                    assert!(
                        matches!(*source, Error::Rejected { ref code, .. } if code == "unsupported")
                    );
                }
                failure => panic!("wrong capability failure: {failure:?}"),
            }
        }
        assert!(mutations.lock().unwrap().is_empty());
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn controlled_helpers_release_exact_unconfirmed_resources() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("endpoint.json");
        let mutations = Arc::new(Mutex::new(Vec::new()));
        let server = crate::Server::bind(
            &path,
            CapabilityHandler {
                supported: true,
                swap_endpoint: None,
                mutations: mutations.clone(),
            },
        )
        .await
        .unwrap();
        let task = tokio::spawn(server.run());
        let client = Client::connect_to("owned.terminal", &path).await.unwrap();
        assert!(
            client
                .register_controlled_tcp_tunnel("owned-shell", "Shell", "127.0.0.1", endpoint())
                .await
                .is_err()
        );
        assert!(
            client
                .open_controlled_local_tcp_forward(Target::device("owned-device"), "owned-shell")
                .await
                .is_err()
        );
        assert_eq!(
            *mutations.lock().unwrap(),
            [
                "register:owned-shell",
                "remove:owned-shell",
                "prepare:owned-shell:local_echo=false",
                "close:owned-forward"
            ]
        );
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn controlled_negotiation_and_cleanup_pin_one_provider_generation() {
        let dir = tempfile::tempdir().unwrap();
        let first_path = dir.path().join("first.json");
        let replacement_path = dir.path().join("replacement.json");
        let first_mutations = Arc::new(Mutex::new(Vec::new()));
        let replacement_mutations = Arc::new(Mutex::new(Vec::new()));
        let replacement = crate::Server::bind(
            &replacement_path,
            CapabilityHandler {
                supported: false,
                swap_endpoint: None,
                mutations: replacement_mutations.clone(),
            },
        )
        .await
        .unwrap();
        let replacement_endpoint = read_endpoint(&replacement_path).await.unwrap();
        let replacement_task = tokio::spawn(replacement.run());
        let first = crate::Server::bind(
            &first_path,
            CapabilityHandler {
                supported: true,
                swap_endpoint: Some((first_path.clone(), replacement_endpoint)),
                mutations: first_mutations.clone(),
            },
        )
        .await
        .unwrap();
        let first_endpoint = read_endpoint(&first_path).await.unwrap();
        let first_task = tokio::spawn(first.run());
        let client = Client::connect_to("owned.terminal", &first_path)
            .await
            .unwrap();
        assert!(
            client
                .register_controlled_tcp_tunnel("owned-shell", "Shell", "127.0.0.1", endpoint())
                .await
                .is_err()
        );
        // Repeat the interleaving independently for a forward and its cleanup.
        std::fs::write(&first_path, serde_json::to_vec(&first_endpoint).unwrap()).unwrap();
        assert!(
            client
                .open_controlled_local_tcp_forward_with_local_echo(
                    Target::device("owned-device"),
                    "owned-shell",
                    true,
                )
                .await
                .is_err()
        );
        assert_eq!(
            *first_mutations.lock().unwrap(),
            [
                "register:owned-shell",
                "remove:owned-shell",
                "prepare:owned-shell:local_echo=true",
                "close:owned-forward"
            ]
        );
        assert!(replacement_mutations.lock().unwrap().is_empty());
        first_task.abort();
        replacement_task.abort();
        let _ = first_task.await;
        let _ = replacement_task.await;
    }
}

#[cfg(test)]
mod publication_claim_client_tests {
    use super::*;
    use crate::host_control::{CONTROL_VERSION, ControlCapability, HostEndpoint};
    use crate::protocol::{PreparedTunnelPublication, TunnelEndpointProtocol, TunnelRetirement};
    use crate::publication_lease::{
        MAX_PUBLICATION_ADMISSION_MS, PublicationLeaseMessage, write_publication_lease_message,
    };
    use std::future::Future;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    const TEST_LIMIT: Duration = Duration::from_secs(5);
    const GENERATION: &str = "owned-publication-generation";

    #[derive(Clone, Copy)]
    enum Version {
        Supported,
        Other,
        Unavailable,
    }

    #[derive(Clone, Copy, Debug)]
    enum Receipt {
        Matching,
        OtherApp,
        OtherId,
        OtherName,
        OtherTransport,
        OtherProtocol,
        OtherHost,
        OtherPort,
        NonemptyGrants,
    }

    #[derive(Default)]
    struct Seen {
        requests: Mutex<Vec<Request>>,
        altered_existing: AtomicBool,
    }

    impl Seen {
        fn requests(&self) -> Vec<Request> {
            self.requests.lock().unwrap().clone()
        }
    }

    struct ClaimProvider {
        version: Version,
        receipt: Receipt,
        prepare_supported: bool,
        lease: HostEndpoint,
        swap: Option<(std::path::PathBuf, Endpoint)>,
        seen: Arc<Seen>,
    }

    impl crate::Handler for ClaimProvider {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            self.seen.requests.lock().unwrap().push(request.clone());
            match request {
                Request::GetStreamControlVersion => {
                    if let Some((path, endpoint)) = &self.swap {
                        std::fs::write(path, serde_json::to_vec(endpoint).unwrap()).unwrap();
                    }
                    match self.version {
                        Version::Supported => Response::StreamControlVersion {
                            version: CONTROL_VERSION,
                        },
                        Version::Other => Response::StreamControlVersion {
                            version: CONTROL_VERSION + 1,
                        },
                        Version::Unavailable => Response::Error {
                            code: "unsupported".into(),
                            message: "fixture has no terminal support".into(),
                        },
                    }
                }
                Request::PrepareControlledTunnelPublication(registration) => {
                    if !self.prepare_supported {
                        return Response::Error {
                            code: "unsupported".into(),
                            message: "fixture has no owned publication support".into(),
                        };
                    }
                    let mut tunnel = TunnelRecord {
                        endpoint_protocol: TunnelEndpointProtocol::ControlledStreamV1,
                        owner_app: app_id.into(),
                        id: registration.id,
                        display_name: registration.display_name.trim().into(),
                        transport: registration.transport,
                        host: registration.host,
                        port: registration.port,
                        allowed: Vec::new(),
                    };
                    match self.receipt {
                        Receipt::Matching => {}
                        Receipt::OtherApp => tunnel.owner_app = "other.app".into(),
                        Receipt::OtherId => tunnel.id = "other-shell".into(),
                        Receipt::OtherName => tunnel.display_name = "Other shell".into(),
                        Receipt::OtherTransport => tunnel.transport = TunnelTransport::Udp,
                        Receipt::OtherProtocol => {
                            tunnel.endpoint_protocol = TunnelEndpointProtocol::Raw
                        }
                        Receipt::OtherHost => tunnel.host = "127.0.0.2".into(),
                        Receipt::OtherPort => tunnel.port += 1,
                        Receipt::NonemptyGrants => {
                            tunnel.allowed.push(Target::device("owned-device"))
                        }
                    }
                    Response::PreparedTunnelPublication(PreparedTunnelPublication {
                        generation: GENERATION.into(),
                        lease: self.lease.clone(),
                        admission_timeout_ms: MAX_PUBLICATION_ADMISSION_MS,
                        tunnel,
                    })
                }
                Request::RetireTunnelPublication { .. }
                | Request::RemoveControlledTunnel { .. }
                | Request::RemoveTunnel { .. }
                | Request::RegisterTunnel(_) => {
                    self.seen.altered_existing.store(true, Ordering::Release);
                    Response::Applied
                }
                _ => Response::Error {
                    code: "unexpected".into(),
                    message: "unexpected fixture request".into(),
                },
            }
        }
    }

    fn host_endpoint() -> HostEndpoint {
        HostEndpoint {
            port: 23456,
            capability: ControlCapability::from_hex(&"c5".repeat(32)).unwrap(),
        }
    }

    fn lease_endpoint(port: u16) -> HostEndpoint {
        HostEndpoint {
            port,
            capability: ControlCapability::from_hex(&"e7".repeat(32)).unwrap(),
        }
    }

    struct Fixture {
        client: Client,
        lease: TcpListener,
        original: Arc<Seen>,
        replacement: Arc<Seen>,
        selected_path: std::path::PathBuf,
        replacement_endpoint: Endpoint,
    }

    // Observe scenario failure, then stop and join both isolated Providers.
    // Lease work stays inside the scenario; no lease task is detached on panic.
    async fn with_fixture<F, Fut>(
        version: Version,
        receipt: Receipt,
        prepare_supported: bool,
        swap: bool,
        scenario: F,
    ) where
        F: FnOnce(Fixture) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let directory = tempfile::tempdir().unwrap();
        let original_path = directory.path().join("original.json");
        let replacement_path = directory.path().join("replacement.json");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let lease = lease_endpoint(listener.local_addr().unwrap().port());
        let original_seen = Arc::new(Seen::default());
        let replacement_seen = Arc::new(Seen::default());
        let replacement = crate::Server::bind(
            &replacement_path,
            ClaimProvider {
                version: Version::Unavailable,
                receipt: Receipt::Matching,
                prepare_supported: false,
                lease: lease.clone(),
                swap: None,
                seen: Arc::clone(&replacement_seen),
            },
        )
        .await
        .unwrap();
        let replacement_endpoint = read_endpoint(&replacement_path).await.unwrap();
        let original = crate::Server::bind(
            &original_path,
            ClaimProvider {
                version,
                receipt,
                prepare_supported,
                lease,
                swap: swap.then(|| (original_path.clone(), replacement_endpoint.clone())),
                seen: Arc::clone(&original_seen),
            },
        )
        .await
        .unwrap();
        let (stop_original, original_stopped) = oneshot::channel();
        let (stop_replacement, replacement_stopped) = oneshot::channel();
        let original_task = tokio::spawn(original.run_until(async {
            let _ = original_stopped.await;
        }));
        let replacement_task = tokio::spawn(replacement.run_until(async {
            let _ = replacement_stopped.await;
        }));
        let mut exercise = tokio::spawn(async move {
            let client = Client::connect_to("owned.claim", &original_path)
                .await
                .unwrap();
            scenario(Fixture {
                client,
                lease: listener,
                original: original_seen,
                replacement: replacement_seen,
                selected_path: original_path,
                replacement_endpoint,
            })
            .await;
        });
        let outcome = match tokio::time::timeout(TEST_LIMIT, &mut exercise).await {
            Ok(result) => Some(result),
            Err(_) => {
                exercise.abort();
                let _ = exercise.await;
                None
            }
        };
        let _ = stop_original.send(());
        let _ = stop_replacement.send(());
        let mut cleanup = Vec::new();
        for mut task in [original_task, replacement_task] {
            cleanup.push(match tokio::time::timeout(TEST_LIMIT, &mut task).await {
                Ok(result) => Some(result),
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                    None
                }
            });
        }
        for result in cleanup {
            result
                .expect("fixture Provider cleanup timed out")
                .unwrap()
                .unwrap();
        }
        outcome
            .expect("publication claim scenario timed out")
            .unwrap();
    }

    // Respond if the method unexpectedly attaches; that exposes the unwanted
    // attachment without making a bad implementation fail only by timeout.
    async fn claim_observing_attachment(
        client: &Client,
        listener: TcpListener,
        ready_tunnel_id: &str,
    ) -> (Result<()>, bool) {
        let (stop, stopped) = oneshot::channel();
        let lease_work = async {
            let accepted = tokio::select! {
                biased;
                accepted = listener.accept() => Some(accepted.unwrap().0),
                _ = stopped => None,
            };
            let Some(mut stream) = accepted else {
                // Check the kernel backlog too, without depending on a reactor
                // readiness turn when claim completion and accept raced.
                return match listener.into_std().unwrap().accept() {
                    Ok((stream, _)) => {
                        drop(stream);
                        true
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
                    Err(error) => panic!("lease accept probe failed: {error}"),
                };
            };
            let mut token = [0; 32];
            stream.read_exact(&mut token).await.unwrap();
            assert_eq!(token, [0xe7; 32]);
            write_publication_lease_message(
                &mut stream,
                &PublicationLeaseMessage::Ready {
                    generation: GENERATION.into(),
                    tunnel_id: ready_tunnel_id.into(),
                },
            )
            .await
            .unwrap();
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
            true
        };
        let claim = async {
            let result = client
                .claim_controlled_tcp_tunnel(
                    "owned-shell",
                    "  Shell  ",
                    "127.0.0.1",
                    host_endpoint(),
                )
                .await
                .map(drop);
            let _ = stop.send(());
            result
        };
        let (observed, result) = tokio::join!(lease_work, claim);
        (result, observed)
    }

    #[tokio::test]
    async fn publication_claim_negotiates_before_preparing_or_mutating() {
        for version in [Version::Other, Version::Unavailable] {
            with_fixture(version, Receipt::Matching, true, false, move |fixture| async move {
                let (result, attached) =
                    claim_observing_attachment(&fixture.client, fixture.lease, "owned-shell").await;
                match version {
                    Version::Other => assert!(matches!(
                        result,
                        Err(Error::UnsupportedTerminalVersion { version })
                            if version == CONTROL_VERSION + 1
                    )),
                    Version::Unavailable => assert!(matches!(
                        result,
                        Err(Error::TerminalSupportUnavailable { source })
                            if matches!(*source, Error::Rejected { ref code, .. } if code == "unsupported")
                    )),
                    Version::Supported => unreachable!(),
                }
                assert!(!attached);
                assert_eq!(
                    fixture.original.requests(),
                    vec![Request::GetStreamControlVersion]
                );
                assert!(!fixture.original.altered_existing.load(Ordering::Acquire));
                assert!(fixture.replacement.requests().is_empty());
            })
            .await;
        }
    }

    #[tokio::test]
    async fn publication_claim_rejects_every_mismatched_receipt_before_attaching_or_removing() {
        for receipt in [
            Receipt::OtherApp,
            Receipt::OtherId,
            Receipt::OtherName,
            Receipt::OtherTransport,
            Receipt::OtherProtocol,
            Receipt::OtherHost,
            Receipt::OtherPort,
            Receipt::NonemptyGrants,
        ] {
            with_fixture(
                Version::Supported,
                receipt,
                true,
                false,
                move |fixture| async move {
                    let ready_id = if matches!(receipt, Receipt::OtherId) {
                        "other-shell"
                    } else {
                        "owned-shell"
                    };
                    let (result, attached) =
                        claim_observing_attachment(&fixture.client, fixture.lease, ready_id).await;
                    assert!(
                        matches!(result, Err(Error::Protocol(ref message))
                        if message == "Provider returned a mismatched publication reservation"),
                        "receipt {receipt:?} was not rejected before attachment: {result:?}"
                    );
                    assert!(!attached, "receipt {receipt:?} opened its lease");
                    let requests = fixture.original.requests();
                    assert_eq!(requests.len(), 2);
                    assert!(matches!(requests[0], Request::GetStreamControlVersion));
                    assert!(matches!(
                        requests[1],
                        Request::PrepareControlledTunnelPublication(_)
                    ));
                    assert!(!fixture.original.altered_existing.load(Ordering::Acquire));
                    assert!(fixture.replacement.requests().is_empty());
                },
            )
            .await;
        }
    }

    #[tokio::test]
    async fn publication_claim_does_not_fall_back_to_unowned_registration() {
        with_fixture(
            Version::Supported,
            Receipt::Matching,
            false,
            false,
            |fixture| async move {
                let (result, attached) =
                    claim_observing_attachment(&fixture.client, fixture.lease, "owned-shell").await;
                assert!(matches!(
                    result,
                    Err(Error::Rejected { code, .. }) if code == "unsupported"
                ));
                assert!(!attached);
                assert_eq!(fixture.original.requests().len(), 2);
                assert!(!fixture.original.altered_existing.load(Ordering::Acquire));
                assert!(fixture.replacement.requests().is_empty());
            },
        )
        .await;
    }

    #[tokio::test]
    async fn publication_claim_and_retirement_pin_the_negotiated_provider_generation() {
        with_fixture(
            Version::Supported,
            Receipt::Matching,
            true,
            true,
            |fixture| async move {
                let lease_work = async {
                    let (mut lease, _) = fixture.lease.accept().await.unwrap();
                    let mut token = [0; 32];
                    lease.read_exact(&mut token).await.unwrap();
                    assert_eq!(token, [0xe7; 32]);
                    write_publication_lease_message(
                        &mut lease,
                        &PublicationLeaseMessage::Ready {
                            generation: GENERATION.into(),
                            tunnel_id: "owned-shell".into(),
                        },
                    )
                    .await
                    .unwrap();
                    let mut byte = [0];
                    assert_eq!(lease.read(&mut byte).await.unwrap(), 0);
                };
                let claim = async {
                    let owner = fixture
                        .client
                        .claim_controlled_tcp_tunnel(
                            "owned-shell",
                            "  Shell  ",
                            "127.0.0.1",
                            host_endpoint(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(owner.record().display_name, "Shell");
                    assert_eq!(owner.record().owner_app, "owned.claim");
                    assert!(owner.record().allowed.is_empty());
                    let selected = read_endpoint(&fixture.selected_path).await.unwrap();
                    assert_eq!(selected.port, fixture.replacement_endpoint.port);
                    assert!(selected.token == fixture.replacement_endpoint.token);
                    owner
                        .close(Some(TunnelRetirement {
                            resource_id: "shells".into(),
                            key: "owned-shell".into(),
                            value: b"inactive".to_vec(),
                        }))
                        .await
                        .unwrap();
                    assert!(owner.is_closed());
                };
                tokio::join!(lease_work, claim);
                let requests = fixture.original.requests();
                assert_eq!(requests.len(), 3);
                assert!(matches!(requests[0], Request::GetStreamControlVersion));
                let Request::PrepareControlledTunnelPublication(registration) = &requests[1] else {
                    panic!("original Provider did not receive prepare");
                };
                assert_eq!(
                    registration.control_capability,
                    Some(host_endpoint().capability)
                );
                assert_eq!(registration.id, "owned-shell");
                assert_eq!(registration.display_name, "  Shell  ");
                assert_eq!(registration.host, "127.0.0.1");
                assert_eq!(registration.port, 23456);
                assert_eq!(
                    requests[2],
                    Request::RetireTunnelPublication {
                        tunnel_id: "owned-shell".into(),
                        control_capability: host_endpoint().capability,
                        generation: GENERATION.into(),
                        retirement: Some(TunnelRetirement {
                            resource_id: "shells".into(),
                            key: "owned-shell".into(),
                            value: b"inactive".to_vec(),
                        }),
                    }
                );
                assert!(fixture.replacement.requests().is_empty());
                assert!(!fixture.replacement.altered_existing.load(Ordering::Acquire));
            },
        )
        .await;
    }
}

#[cfg(test)]
mod underlay_endpoint_tests {
    use super::*;
    use crate::underlay::test_support::{
        binding, prepare, prepared, query, retirement, retirement_query,
    };

    #[tokio::test]
    async fn pinned_underlay_correlates_preparation_bind_status_and_stop() {
        use crate::protocol::Envelope;
        use crate::underlay::UnderlayPhase;
        use tokio::net::TcpListener;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = Client::from_pinned_endpoint(
            "vpn-test",
            Endpoint {
                port: listener.local_addr().unwrap().port(),
                token: "ab".repeat(32),
            },
        )
        .unwrap();
        let provider = async {
            for step in 0..10 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let envelope: Envelope = crate::framing::read_json(&mut stream).await.unwrap();
                assert_eq!(envelope.app_id, "vpn-test");
                let response = match envelope.request {
                    Request::PrepareUnderlay { .. } if step < 3 => {
                        let mut reply = prepared();
                        if step == 0 {
                            reply.binding.peer_id = "replacement".into();
                        }
                        if step == 1 {
                            reply.attach_timeout_secs -= 1;
                        }
                        Response::UnderlayPrepared(reply)
                    }
                    Request::BindUnderlayHelper { .. } if (3..5).contains(&step) => {
                        let mut original = binding();
                        if step == 3 {
                            original.underlay_epoch += 1;
                        }
                        Response::UnderlayStatus(Some(UnderlayStatus {
                            binding: original,
                            phase: UnderlayPhase::WaitingForHelper,
                            coverage_revision: 0,
                            helper_bound: false,
                            cleanup_pending: false,
                            diagnostics: vec![],
                        }))
                    }
                    Request::GetUnderlayStatus { .. } if (5..8).contains(&step) => {
                        let mut original = binding();
                        if step == 5 {
                            original.operation_id.sequence += 1;
                        }
                        if step == 6 {
                            original.owner_app_id = "vpn-foreign".into();
                        }
                        Response::UnderlayStatus(Some(UnderlayStatus {
                            binding: original,
                            phase: UnderlayPhase::Protecting,
                            coverage_revision: 0,
                            helper_bound: true,
                            cleanup_pending: false,
                            diagnostics: vec![],
                        }))
                    }
                    Request::StopUnderlay { .. } if step >= 8 => {
                        let mut original = binding();
                        if step == 8 {
                            original.lease_id = "replacement".into();
                        }
                        Response::UnderlayStatus(Some(UnderlayStatus {
                            binding: original,
                            phase: UnderlayPhase::Closed,
                            coverage_revision: 1,
                            helper_bound: true,
                            cleanup_pending: false,
                            diagnostics: vec![],
                        }))
                    }
                    _ => panic!("unexpected operation"),
                };
                crate::framing::write_json(&mut stream, &response)
                    .await
                    .unwrap();
            }
        };
        let caller = async {
            // Collect every normal method outcome before asserting. The RED
            // predecessor therefore exercises the same ten Provider exchanges.
            let foreign_peer = client.prepare_underlay(prepare()).await;
            let wrong_timeout = client.prepare_underlay(prepare()).await;
            let current_prepare = client.prepare_underlay(prepare()).await;
            let helper = BindUnderlayHelper {
                binding: binding(),
                retained_child_pid: 42,
            };
            let replaced_epoch = client.bind_underlay_helper(helper.clone()).await;
            let current_bind = client.bind_underlay_helper(helper).await;
            let replaced_operation = client.underlay_status(query()).await;
            let foreign_owner = client.underlay_status(query()).await;
            let current_status = client.underlay_status(query()).await;
            let replaced_lease = client.stop_underlay(binding()).await;
            let current_stop = client.stop_underlay(binding()).await;
            fn kind<T>(result: &Result<T>) -> &'static str {
                match result {
                    Ok(_) => "accepted",
                    Err(Error::Protocol(_)) => "protocol_rejected",
                    Err(_) => "other_error",
                }
            }
            for (case, outcome) in [
                ("prepare_peer", kind(&foreign_peer)),
                ("prepare_timeout", kind(&wrong_timeout)),
                ("bind_epoch", kind(&replaced_epoch)),
                ("status_operation", kind(&replaced_operation)),
                ("status_owner", kind(&foreign_owner)),
                ("stop_lease", kind(&replaced_lease)),
            ] {
                println!("underlay mismatch {case} outcome={outcome}");
            }
            let outcomes = [
                (
                    "prepare_peer",
                    matches!(foreign_peer, Err(Error::Protocol(_))),
                ),
                (
                    "prepare_timeout",
                    matches!(wrong_timeout, Err(Error::Protocol(_))),
                ),
                (
                    "prepare_current",
                    current_prepare.is_ok_and(|reply| reply == prepared()),
                ),
                (
                    "bind_epoch",
                    matches!(replaced_epoch, Err(Error::Protocol(_))),
                ),
                (
                    "bind_current",
                    current_bind.is_ok_and(|reply| {
                        reply.binding == binding() && reply.phase == UnderlayPhase::WaitingForHelper
                    }),
                ),
                (
                    "status_operation",
                    matches!(replaced_operation, Err(Error::Protocol(_))),
                ),
                (
                    "status_owner",
                    matches!(foreign_owner, Err(Error::Protocol(_))),
                ),
                (
                    "status_current",
                    current_status.is_ok_and(|reply| {
                        reply.is_some_and(|s| {
                            s.binding == binding() && s.phase == UnderlayPhase::Protecting
                        })
                    }),
                ),
                (
                    "stop_lease",
                    matches!(replaced_lease, Err(Error::Protocol(_))),
                ),
                (
                    "stop_current",
                    current_stop.is_ok_and(|reply| {
                        reply.binding == binding() && reply.phase == UnderlayPhase::Closed
                    }),
                ),
            ];
            for (case, matched) in &outcomes {
                println!("underlay case {case} matched={matched}");
            }
            assert!(
                outcomes.iter().all(|(_, matched)| *matched),
                "underlay response correlation mismatch"
            );
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(provider, caller);
        })
        .await
        .unwrap();
    }

    fn unpinned() -> Client {
        Client {
            app_id: "vpn-test".into(),
            endpoint_path: "underlay-must-not-discover-an-endpoint".into(),
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: None,
        }
    }

    fn assert_requires_pin<T>(result: Result<T>) {
        assert!(matches!(result, Err(Error::Protocol(message))
            if message == "underlay operations require a pinned Provider endpoint"));
    }

    #[tokio::test]
    async fn all_typed_underlay_methods_reject_endpoint_discovery() {
        let client = unpinned();
        assert_requires_pin(client.underlay_provider_identity().await);
        assert_requires_pin(client.vpn_dns_service_status().await);
        assert_requires_pin(
            client
                .set_vpn_host_availability("original-account", "original-device", true)
                .await,
        );
        assert_requires_pin(
            client
                .observe_vpn_host_availability(
                    "original-account",
                    "original-device",
                    "account".into(),
                    "device".into(),
                )
                .await,
        );
        assert_requires_pin(client.prepare_underlay(prepare()).await);
        assert_requires_pin(
            client
                .bind_underlay_helper(BindUnderlayHelper {
                    binding: binding(),
                    retained_child_pid: 42,
                })
                .await,
        );
        assert_requires_pin(client.underlay_status(query()).await);
        assert_requires_pin(client.stop_underlay(binding()).await);
        assert_requires_pin(
            client
                .retire_underlay_operations_through(retirement())
                .await,
        );
        assert_requires_pin(client.underlay_retired_through(retirement_query()).await);
    }

    #[tokio::test]
    async fn raw_underlay_requests_cannot_bypass_endpoint_pinning() {
        let client = unpinned();
        let requests = [
            Request::GetUnderlayProviderIdentity,
            Request::GetVpnDnsServiceStatus,
            Request::SetVpnHostAvailability {
                expected_account: "original-account".into(),
                expected_device: "original-device".into(),
                accepting: true,
                issued_at_unix_millis: 1,
            },
            Request::ObserveVpnHostAvailability {
                expected_account: "original-account".into(),
                expected_device: "original-device".into(),
                account: "account".into(),
                device: "device".into(),
            },
            Request::PrepareUnderlay { intent: prepare() },
            Request::BindUnderlayHelper {
                helper: BindUnderlayHelper {
                    binding: binding(),
                    retained_child_pid: 42,
                },
            },
            Request::GetUnderlayStatus { query: query() },
            Request::StopUnderlay { binding: binding() },
            Request::RetireUnderlayOperationsThrough {
                retirement: retirement(),
            },
            Request::GetUnderlayRetiredThrough {
                query: retirement_query(),
            },
        ];
        for request in requests {
            assert_requires_pin(client.request(request).await);
        }
    }

    #[tokio::test]
    async fn every_windows_underlay_request_requires_the_original_endpoint() {
        use WindowsUnderlayRequest as Operation;
        let client = unpinned();
        let helper = WindowsBindUnderlayHelper {
            binding: binding(),
            child: crate::underlay::WindowsProcessStamp {
                pid: 1234,
                creation_filetime: 15,
                user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0],
            },
        };
        assert_requires_pin(client.windows_underlay_provider_identity().await);
        assert_requires_pin(client.review_windows_activation(prepare()).await);
        assert_requires_pin(client.prepare_windows_underlay(prepare()).await);
        assert_requires_pin(client.bind_windows_underlay_helper(helper.clone()).await);
        assert_requires_pin(client.windows_underlay_status(query()).await);
        assert_requires_pin(client.stop_windows_underlay(binding()).await);
        assert_requires_pin(
            client
                .retire_windows_underlay_operations_through(retirement())
                .await,
        );
        assert_requires_pin(
            client
                .windows_underlay_retired_through(retirement_query())
                .await,
        );
        for request in [
            Operation::Identity,
            Operation::ReviewActivation { intent: prepare() },
            Operation::Prepare { intent: prepare() },
            Operation::Bind { helper },
            Operation::Get { query: query() },
            Operation::Stop { binding: binding() },
            Operation::Retire {
                retirement: retirement(),
            },
            Operation::RetiredThrough {
                query: retirement_query(),
            },
        ] {
            let request = Request::WindowsUnderlay { request };
            let wire = serde_json::to_value(&request).unwrap();
            assert_eq!(wire["operation"], "windows_underlay");
            assert_eq!(serde_json::from_value::<Request>(wire).unwrap(), request);
            assert_requires_pin(client.request(request).await);
        }
    }

    #[test]
    fn windows_underlay_response_mismatch_omits_ticket_and_pipe() {
        let prepared = prepared();
        let response =
            Response::WindowsUnderlay(WindowsUnderlayResponse::Prepared(WindowsPreparedUnderlay {
                binding: prepared.binding,
                ticket: prepared.ticket,
                attach_timeout_secs: prepared.attach_timeout_secs,
            }));
        let wire = serde_json::to_vec(&response).unwrap();
        assert_eq!(serde_json::from_slice::<Response>(&wire).unwrap(), response);
        assert!(!format!("{response:?}").contains("137"));
        let error = unexpected::<()>(response).unwrap_err();
        assert!(matches!(error, Error::Protocol(message)
            if message == "unexpected response type: windows_underlay"));
        let pipe = crate::underlay::WindowsPipeName { nonce: [137; 32] };
        assert_eq!(format!("{pipe:?}"), "WindowsPipeName([REDACTED])");
    }

    #[test]
    fn pinned_underlay_guard_accepts_the_original_endpoint_without_io() {
        let mut client = unpinned();
        client.pinned_endpoint = Some(Endpoint {
            port: 1,
            token: "a".repeat(64),
        });
        assert!(client.ensure_pinned_underlay_endpoint().is_ok());
    }

    #[test]
    fn underlay_response_mismatch_does_not_echo_the_handoff_ticket() {
        let error = unexpected::<()>(Response::UnderlayPrepared(prepared())).unwrap_err();
        assert!(matches!(error, Error::Protocol(message)
            if message == "unexpected response type: underlay_prepared"));
    }

    #[test]
    fn dns_status_response_mismatch_reports_only_the_variant() {
        let response = Response::VpnDnsServiceStatus(VpnDnsServiceStatus {
            provider_instance_id: "private-provider-binding".into(),
            provider_generation: 7,
            policy_revision: 19,
            capability: Some(crate::vpn::DnsServiceCapability {
                mode: Default::default(),
                resolver_addresses: vec!["192.168.44.1".parse().unwrap()],
            }),
            unavailable: None,
        });
        let error = unexpected::<()>(response).unwrap_err();
        assert!(matches!(error, Error::Protocol(message)
            if message == "unexpected response type: vpn_dns_service_status"));
    }
}

#[cfg(test)]
#[path = "windows_underlay_endpoint_tests.rs"]
mod windows_underlay_endpoint_tests;

#[cfg(test)]
mod persistent_tcp_endpoint_tests {
    use super::*;

    fn unpinned() -> Client {
        Client {
            app_id: "persistent-tcp-test".into(),
            endpoint_path: "persistent-tcp-must-not-discover-provider".into(),
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: None,
        }
    }

    fn requires_original_provider<T>(result: Result<T>) {
        assert!(matches!(result, Err(Error::Protocol(message))
            if message == "persistent TCP forwards require pin_provider_generation()"));
    }

    #[tokio::test]
    async fn persistent_operation_calls_do_not_rediscover_after_lost_reply() {
        let client = unpinned();
        let operation_id = SessionOperationId {
            namespace: "ea".repeat(16),
            sequence: 8,
        };
        let expected_account = "ab".repeat(32);
        let target = Target::device("owned-peer");
        requires_original_provider(
            client
                .open_persistent_tcp_forward_operation(
                    operation_id.clone(),
                    &expected_account,
                    target.clone(),
                    "owned-tcp",
                    0,
                )
                .await,
        );
        requires_original_provider(
            client
                .get_persistent_tcp_forward_operation(operation_id.clone(), &expected_account)
                .await,
        );
        requires_original_provider(
            client
                .close_persistent_tcp_forward_operation(operation_id.clone(), &expected_account)
                .await,
        );
        requires_original_provider(
            client
                .retire_persistent_tcp_forward_operations_through(
                    &operation_id.namespace,
                    operation_id.sequence,
                    &expected_account,
                )
                .await,
        );
        for request in [
            Request::OpenPersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.clone(),
                target,
                tunnel_id: "owned-tcp".into(),
                local_port: 0,
            },
            Request::GetPersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.clone(),
            },
            Request::ClosePersistentTcpForwardOperation {
                operation_id: operation_id.clone(),
                expected_account: expected_account.clone(),
            },
            Request::RetirePersistentTcpForwardOperationsThrough {
                namespace: operation_id.namespace.clone(),
                through: operation_id.sequence,
                expected_account,
            },
        ] {
            requires_original_provider(client.request(request).await);
        }
    }

    #[test]
    fn persistent_operation_receipts_keep_identity_and_redact_mismatches() {
        let operation_id = SessionOperationId {
            namespace: "cd".repeat(16),
            sequence: 4,
        };
        let expected_account = "ef".repeat(32);
        let mut record = crate::protocol::PersistentForwardOperationRecord {
            operation_id: operation_id.clone(),
            account_public_key: expected_account.clone(),
            provider_instance: "original-provider".into(),
            provider_current: false,
            request: None,
            phase: crate::protocol::PersistentForwardOperationPhase::Cancelled,
            forward: None,
            close: None,
            error: Some("private-response-marker".into()),
        };
        // Historical receipts are readable; the SDK must not relabel their
        // Provider, turn a cancellation into a socket join, or reconnect.
        assert!(
            validate_persistent_operation_record(&record, &operation_id, &expected_account).is_ok()
        );
        assert!(!record.provider_current && record.close.is_none());
        record.operation_id.sequence += 1;
        let error = validate_persistent_operation_record(&record, &operation_id, &expected_account)
            .unwrap_err();
        assert!(
            matches!(&error, Error::Protocol(message) if message == "persistent TCP operation identity changed")
        );
        assert!(!error.to_string().contains("private-response-marker"));
        record.operation_id = operation_id.clone();
        record.account_public_key = "other-account-marker".into();
        assert!(
            validate_persistent_operation_record(&record, &operation_id, &expected_account)
                .is_err()
        );
        record.account_public_key = expected_account.clone();
        record.provider_instance.clear();
        assert!(
            validate_persistent_operation_record(&record, &operation_id, &expected_account)
                .is_err()
        );
        let response_error =
            unexpected::<()>(Response::PersistentForwardOperation(Some(record))).unwrap_err();
        assert_eq!(
            response_error.to_string(),
            "IPC protocol error: unexpected response type: persistent_forward_operation"
        );
        assert!(
            !response_error
                .to_string()
                .contains("private-response-marker")
        );
    }

    #[tokio::test]
    async fn raw_and_typed_persistent_calls_reject_provider_rediscovery() {
        let client = unpinned();
        let target = Target::Account {
            public_key: "owned-test-account".into(),
        };
        requires_original_provider(
            client
                .open_persistent_tcp_forward(target.clone(), "tunnel", 0)
                .await,
        );
        requires_original_provider(client.list_persistent_tcp_forwards().await);
        requires_original_provider(client.close_persistent_tcp_forward("forward").await);
        for request in [
            Request::OpenPersistentTcpForward {
                target,
                tunnel_id: "tunnel".into(),
                local_port: 0,
            },
            Request::ListPersistentTcpForwards,
            Request::ClosePersistentTcpForward {
                forward_id: "forward".into(),
            },
        ] {
            requires_original_provider(client.request(request).await);
        }
    }

    #[test]
    fn persistent_pin_guard_accepts_original_endpoint_without_io() {
        let mut client = unpinned();
        client.pinned_endpoint = Some(Endpoint {
            port: 1,
            token: "a".repeat(64),
        });
        assert!(client.require_persistent_provider_pin().is_ok());
    }
}

#[cfg(test)]
mod managed_sync_endpoint_tests {
    use super::*;
    use crate::managed_sync::ManagedFolderDescriptor;

    #[tokio::test]
    async fn raw_managed_sync_requests_reject_endpoint_discovery_before_io() {
        let client = Client {
            app_id: "managed-sync-test".into(),
            endpoint_path: "managed-sync-must-not-discover-an-endpoint".into(),
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: None,
        };
        let operation_id = ManagedSyncOperationId {
            namespace: "1".repeat(32),
            sequence: 1,
        };
        let requests = [
            Request::RequestManagedFolderSync {
                operation_id: operation_id.clone(),
                intent: ManagedSyncIntent {
                    expected_account: "a".repeat(64),
                    descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
                        set_id: "b".repeat(32),
                        name: "Owned fixture".into(),
                    },
                    expected_bundle: vec![],
                    suggested_name: "Owned fixture".into(),
                },
            },
            Request::GetManagedFolderSync {
                operation_id: operation_id.clone(),
            },
            Request::ListManagedFolderSync,
            Request::CancelManagedFolderSync {
                operation_id,
                expected_revision: 1,
            },
            Request::RetireManagedFolderSyncThrough {
                namespace: "1".repeat(32),
                through: 1,
            },
        ];
        for request in requests {
            assert!(matches!(client.request(request).await,
                Err(Error::Protocol(message)) if message == "managed sync operations require a pinned Provider endpoint"));
        }
    }
}

#[cfg(test)]
mod app_unregister_endpoint_tests {
    use super::*;

    fn unpinned() -> Client {
        Client {
            app_id: "example.app".into(),
            endpoint_path: "app-unregister-must-not-discover-an-endpoint".into(),
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: None,
        }
    }

    fn binding() -> AppRegistrationBinding {
        AppRegistrationBinding {
            account_public_key: "a".repeat(64),
            provider_instance: "b".repeat(32),
            app: AppRecord {
                id: "example.app".into(),
                display_name: "Owned fixture".into(),
                protocols: vec![],
            },
            registration_revision: "legacy:opaque-revision".into(),
        }
    }

    fn operation() -> SessionOperationId {
        SessionOperationId {
            namespace: "c".repeat(32),
            sequence: 1,
        }
    }

    fn assert_requires_pin<T>(result: Result<T>) {
        assert!(matches!(result, Err(Error::Protocol(message))
            if message == "application unregister operations require a pinned Provider endpoint"));
    }

    #[tokio::test]
    async fn raw_unregister_operations_reject_discovery_before_endpoint_access() {
        let client = unpinned();
        for request in [
            Request::GetAppRegistrationBinding,
            Request::UnregisterAppIdempotent {
                operation_id: operation(),
                expected: binding(),
            },
            Request::GetAppUnregisterOperation {
                operation_id: operation(),
                expected_account: "a".repeat(64),
            },
            Request::CancelAppUnregisterOperation {
                operation_id: operation(),
                expected: binding(),
            },
            Request::RetireAppUnregisterThrough {
                namespace: "c".repeat(32),
                through: 1,
                expected_account: "a".repeat(64),
            },
        ] {
            assert_requires_pin(client.request(request).await);
        }
    }

    #[tokio::test]
    async fn typed_unregister_operations_require_the_original_provider_pin() {
        let client = unpinned();
        assert_requires_pin(client.app_registration_binding().await);
        assert_requires_pin(
            client
                .unregister_app_idempotent(operation(), binding())
                .await,
        );
        assert_requires_pin(
            client
                .app_unregister_operation(operation(), &"a".repeat(64))
                .await,
        );
        assert_requires_pin(
            client
                .cancel_app_unregister_operation(operation(), binding())
                .await,
        );
        assert_requires_pin(
            client
                .retire_app_unregister_through(&"c".repeat(32), 1, &"a".repeat(64))
                .await,
        );
    }
}

#[cfg(test)]
mod vpn_packet_endpoint_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn outgoing_packet_lane_rejects_endpoint_discovery_before_io() {
        tokio::time::timeout(Duration::from_secs(1), async {
            let client = Client {
                app_id: "com.smallthingz.centeral.network".into(),
                endpoint_path: "vpn-packet-must-not-discover-an-endpoint".into(),
                #[cfg(test)]
                test_transport: Default::default(),
                compact_session_write: false,
                guarded_compact_session_write: false,
                pinned_endpoint: None,
            };
            let binding = crate::vpn_packet_lane::VpnPacketBinding {
                version: crate::vpn_packet_lane::VERSION,
                account_public_key: "11".repeat(32),
                operation: SessionOperationId { namespace: "22".repeat(16), sequence: 1 },
                session_id: "original-session".into(),
                peer_account: "33".repeat(32), peer_device: "original-device".into(),
                network: crate::vpn::ExitNetwork {
                    mtu: 1280, ipv4: "100.90.0.2".parse().unwrap(), ipv6: None,
                    dns: vec!["1.1.1.1".parse().unwrap()], dns_service: None,
                },
                access: crate::vpn::ExitDestinationPolicy::InternetOnly,
                handshake_nonce: "44".repeat(16), after_sequence: 9,
            };
            binding.validate().unwrap();
            assert!(matches!(client.connect_vpn_packet_lane(binding).await,
                Err(Error::Protocol(message)) if message == "VPN packet lane requires the original pinned Provider"));
        }).await.expect("unpinned guard must not wait for I/O");
    }
}

#[cfg(test)]
mod live_folder_endpoint_tests {
    use super::*;
    use crate::protocol::ResourceKey;

    #[tokio::test]
    async fn raw_live_folder_operations_reject_discovery_before_any_io() {
        let client = Client {
            app_id: "live-folder-test".into(),
            endpoint_path: "live-folder-must-not-discover-endpoint".into(),
            #[cfg(test)]
            test_transport: Default::default(),
            compact_session_write: false,
            guarded_compact_session_write: false,
            pinned_endpoint: None,
        };
        use crate::live_folder_policy::*;
        let target = FolderPolicyTarget {
            provider_instance: "original-provider".into(),
            export_id: "root-1".into(),
            export_revision: 1,
        };
        let policy = FolderPolicy {
            version: 1,
            ceiling: FolderRights::default(),
            grants: vec![],
        };
        let requests = [
            Request::GetFolderPolicy(target.clone()),
            Request::PreviewFolderPolicy(FolderPolicyPreviewRequest {
                target: target.clone(),
                policy: policy.clone(),
            }),
            Request::UpdateFolderPolicy(FolderPolicyUpdate {
                scope: FolderPolicyScope {
                    target,
                    account: "a".repeat(64),
                    device: "b".repeat(64),
                    resource: ResourceKey {
                        app_id: "live-folder-test".into(),
                        resource_id: "folder".into(),
                    },
                    public_key: "c".repeat(64),
                    root_binding: "d".repeat(64),
                },
                expected_revision: 0,
                audience_fingerprint: "e".repeat(64),
                policy,
            }),
            Request::ListFolderExports,
            Request::ListFolderUploadOffers {
                supported_max_chunk_bytes: None,
                include_large_chunks: None,
            },
            Request::ListFolderUploadOffers {
                supported_max_chunk_bytes: Some(crate::live_folder_upload::STREAM_CHUNK_BYTES),
                include_large_chunks: None,
            },
            Request::ListFolderUploadOffers {
                supported_max_chunk_bytes: Some(crate::live_folder_upload::STREAM_CHUNK_BYTES),
                include_large_chunks: Some(true),
            },
            Request::BeginFolderRead(BeginFolderReadRequest {
                export_id: "export-1".into(),
                export_revision: 1,
                session_id: "session-1".into(),
                request_id: 1,
                operation: FolderReadOperation::Stat {
                    item: "root".into(),
                },
            }),
            Request::FolderReadOutput(FolderReadOutputRequest {
                ticket: "ticket-1".into(),
                sequence: 1,
                result: FolderReadResult::Failed {
                    code: crate::live_folder::FolderReadFailure::Cancelled,
                },
            }),
            Request::GetFolderRead(FolderReadTicketRequest {
                ticket: "ticket-1".into(),
            }),
            Request::CloseFolderRead(FolderReadTicketRequest {
                ticket: "ticket-1".into(),
            }),
            Request::RetireFolderReads(RetireFolderReadsRequest {
                export_id: "root-1".into(),
                export_revision: 1,
                session_id: "session-1".into(),
                through_request: 1,
            }),
        ];
        for request in requests {
            assert!(matches!(client.request(request).await,
                Err(Error::Protocol(message)) if message == "live folder reads require the original pinned Provider"));
        }
    }
}

#[cfg(test)]
mod conditional_kv_client_tests {
    use super::*;
    use crate::conditional_kv::{KvMutation, KvMutationOutcome, KvMutationRejection};
    use crate::framing::{read_json, write_json};
    use crate::protocol::Envelope;
    use std::time::Duration;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn conditional_kv_preserves_typed_rejection_and_never_retries_a_lost_reply() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected = crate::conditional_kv::tests::target();
        let server_target = expected.clone();
        let server = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(3), async move {
                let mut admitted = 0;
                for index in 0..3 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let envelope: Envelope = read_json(&mut stream).await.unwrap();
                    assert_eq!(envelope.app_id, "conditional.settings");
                    assert_eq!(envelope.token, "a".repeat(64));
                    let Request::KvMutateIfCurrent { expected, mutation } = envelope.request else {
                        panic!("typed mutation required; no legacy fallback");
                    };
                    assert_eq!(expected, server_target);
                    assert!(matches!(mutation, KvMutation::Put { ref key, .. } | KvMutation::Delete { ref key } if key == "theme"));
                    if index == 0 {
                        write_json(&mut stream, &Response::KvMutation(KvMutationOutcome::Rejected {
                            reason: KvMutationRejection::ResourceChanged,
                        })).await.unwrap();
                    } else {
                        admitted += 1;
                        if index == 1 {
                            write_json(&mut stream, &Response::KvMutation(KvMutationOutcome::Applied {
                                mutation_id: "1".repeat(160),
                            })).await.unwrap();
                        }
                        // Third request is accepted by this handler but loses its reply.
                        // The SDK must report uncertainty, never create a fourth attempt.
                    }
                }
                assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
                admitted
            }).await.unwrap()
        });
        let client = Client::from_pinned_endpoint(
            "conditional.settings",
            Endpoint {
                port,
                token: "a".repeat(64),
            },
        )
        .unwrap();
        let rejected = client
            .kv_mutate_if_current(
                &expected,
                KvMutation::Put {
                    key: "theme".into(),
                    value: b"dark".to_vec(),
                },
            )
            .await
            .unwrap();
        let applied = client
            .kv_mutate_if_current(
                &expected,
                KvMutation::Delete {
                    key: "theme".into(),
                },
            )
            .await
            .unwrap();
        let unknown = client
            .kv_mutate_if_current(
                &expected,
                KvMutation::Put {
                    key: "theme".into(),
                    value: b"light".to_vec(),
                },
            )
            .await
            .unwrap();
        let admitted = server.await.unwrap();
        assert_eq!(
            rejected,
            KvMutationOutcome::Rejected {
                reason: KvMutationRejection::ResourceChanged
            }
        );
        assert!(matches!(applied, KvMutationOutcome::Applied { .. }));
        assert_eq!(unknown, KvMutationOutcome::Unknown);
        assert_eq!(admitted, 2);
    }
}
