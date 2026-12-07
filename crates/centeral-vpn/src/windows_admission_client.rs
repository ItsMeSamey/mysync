//! Local durable owner for one Windows VPN client profile. Opening this owner
//! does not open an exit session or enter any helper, route or DNS operation.
use super::{
    ClientRouteBackend, Completion, ExclusionAuthority, Failure, LifecycleSignals, Request, Result,
    WindowsAdmissionRecord,
};
use crate::windows_admission_journal::WindowsAdmissionJournal;
pub use crate::windows_admission_journal::{
    AdmissionDraftStatus, IssuedStagingStatus, LocalAdmissionInspection,
};
use centeral_sdk::{Client, Error, protocol::SessionStatus};
use std::{path::Path, sync::Arc, time::Duration};

pub struct WindowsAdmissionClient {
    provider: Arc<Client>,
    journal: Arc<WindowsAdmissionJournal>,
}

/// An original Provider session observation. Underlay and route closure require
/// their own evidence and cannot be inferred from any of these variants.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionObservation {
    NotObserved,
    ProviderRetiredOperation,
    Original { id: String, status: SessionStatus },
}

impl WindowsAdmissionClient {
    /// Cold inspection has no Provider client and does not initialize new storage.
    pub async fn inspect_local(
        profile: &Path,
        account: &str,
        app: &str,
    ) -> Result<LocalAdmissionInspection> {
        WindowsAdmissionJournal::inspect_local(profile, account, app).await
    }

    pub async fn open(profile: &Path, source: &Client, request: &Request) -> Result<Self> {
        request.validate()?;
        let provider = Arc::new(
            source
                .pin_provider_generation()
                .await
                .map_err(|_| Failure::Provider)?,
        );
        let journal = WindowsAdmissionJournal::open(profile, provider.clone(), request).await?;
        Ok(Self {
            provider,
            journal: Arc::new(journal),
        })
    }

    /// All run and cleanup transitions use the same durable admission owner.
    /// The caller supplies its real route backend and exclusion authority.
    pub async fn run<B: ClientRouteBackend, A: ExclusionAuthority>(
        &self,
        request: Request,
        authority: A,
        backend: B,
        signals: LifecycleSignals,
    ) -> Result<Completion<B::Lease, WindowsAdmissionJournal>> {
        super::run(
            &self.provider,
            request,
            self.journal.clone(),
            authority,
            backend,
            signals,
        )
        .await
    }

    /// Review the user's selected DNS policy against the negotiated network and original Provider.
    /// The retained client lifecycle owns session cleanup if the policy is unavailable.
    pub async fn run_reviewed<B: ClientRouteBackend, A: super::WindowsReviewedActivation>(
        &self,
        request: Request,
        policy: centeral_sdk::vpn::ClientDnsPolicy,
        expires_at: u64,
        activation: A,
        backend: B,
        signals: LifecycleSignals,
    ) -> Result<Completion<B::Lease, WindowsAdmissionJournal>> {
        let authority = super::windows_connect_review::WindowsConnectReview::with_activation(
            request.access,
            policy,
            expires_at,
            activation,
        )
        .bind_original(self.journal.original_provider())
        .with_signals(&signals);
        self.run(request, authority, backend, signals).await
    }

    /// Read the durable record even if the original Provider can no longer be reached.
    pub async fn pending_record(&self) -> Result<Option<WindowsAdmissionRecord>> {
        self.journal.pending().await
    }

    /// Inspect an interrupted admission through the original pinned Provider.
    /// A missing or already-retired session never removes the local record.
    pub async fn observe_pending_session(
        &self,
    ) -> Result<Option<(WindowsAdmissionRecord, SessionObservation)>> {
        let Some(record) = self.journal.pending().await? else {
            return Ok(None);
        };
        let intent = record.intent()?;
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            record.provider().verify_original(&self.provider).await?;
            let observed = match self
                .provider
                .session_operation(intent.operation.clone())
                .await
            {
                Ok(None) => SessionObservation::NotObserved,
                Ok(Some(session)) => {
                    super::windows_recovery_scope::validate_session(
                        record.provider().app_id(),
                        record.session_id(),
                        &intent.request,
                        &session,
                    )?;
                    if session.status == SessionStatus::Open {
                        let peer = self
                            .provider
                            .session_peer(&session.id)
                            .await
                            .map_err(|_| Failure::Provider)?;
                        if !intent.request.matches(&peer, &session.id) {
                            return Err(Failure::PeerChanged);
                        }
                    }
                    SessionObservation::Original {
                        id: session.id,
                        status: session.status,
                    }
                }
                Err(Error::Rejected { code, .. }) if code == "operation_retired" => {
                    SessionObservation::ProviderRetiredOperation
                }
                Err(_) => return Err(Failure::Provider),
            };
            record.provider().verify_original(&self.provider).await?;
            Ok(observed)
        })
        .await
        .map_err(|_| Failure::Provider)??;
        if self.journal.pending().await?.as_ref() != Some(&record) {
            return Err(Failure::OwnerChanged);
        }
        Ok(Some((record, observed)))
    }
}
