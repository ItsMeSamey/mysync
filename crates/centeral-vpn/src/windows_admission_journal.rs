//! Durable Windows VPN admission records. A pending operation blocks new
//! admission even when its Provider is gone or its Open response was lost.

use crate::client::{Failure, Request, WindowsAdmissionRecord, WindowsProviderBinding};
use centeral_sdk::protocol::{SessionOperationId, SessionRecord};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, Failure>;
const MAX_IMAGE_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
enum Format {
    #[serde(rename = "centeral.vpn.windows.journal.v1")]
    V1,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    account: String,
    app: String,
}

impl Scope {
    fn for_provider(provider: &WindowsProviderBinding) -> Self {
        Self {
            account: provider.identity().account_id.to_ascii_lowercase(),
            app: provider.app_id().to_owned(),
        }
    }

    #[cfg(windows)]
    fn for_inspection(account: &str, app: &str) -> Result<Self> {
        if account.len() != 64
            || !account.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !matches!(
                app,
                "com.smallthingz.centeral.network" | "com.smallthingz.centeral.network.qa"
            )
        {
            return Err(Failure::Journal);
        }
        Ok(Self {
            account: account.to_ascii_lowercase(),
            app: app.to_owned(),
        })
    }

    fn matches(&self, record: &WindowsAdmissionRecord) -> bool {
        *self == Self::for_provider(record.provider())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Image {
    format: Format,
    scope: Scope,
    namespace: String,
    revision: u64,
    predecessor: Option<[u8; 32]>,
    next_sequence: u64,
    pending: Option<WindowsAdmissionRecord>,
    last_retired: Option<WindowsAdmissionRecord>,
}

impl Image {
    fn decode(bytes: &[u8], scope: &Scope) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
            return Err(Failure::Journal);
        }
        let image: Self = serde_json::from_slice(bytes).map_err(|_| Failure::Journal)?;
        image.validate(scope)?;
        Ok(image)
    }

    fn encode(&self) -> Result<Vec<u8>> {
        self.validate(&self.scope)?;
        let bytes = serde_json::to_vec(self).map_err(|_| Failure::Journal)?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(Failure::Journal);
        }
        Ok(bytes)
    }

    fn validate(&self, scope: &Scope) -> Result<()> {
        if &self.scope != scope
            || self.revision == 0
            || self.next_sequence < 2
            || (self.revision == 1) != self.predecessor.is_none()
            || !SessionOperationId::valid_namespace(&self.namespace)
        {
            return Err(Failure::Journal);
        }
        let issued = self.next_sequence - 1;
        if let Some(pending) = &self.pending {
            self.validate_record(pending, issued)?;
        }
        let retired_sequence = issued - self.pending.is_some() as u64;
        match &self.last_retired {
            Some(record) if retired_sequence != 0 => {
                self.validate_record(record, retired_sequence)?
            }
            None if retired_sequence == 0 => {}
            _ => return Err(Failure::Journal),
        }
        // Each issue writes once. Each retirement writes once, and each
        // operation can bind at most one returned session in between.
        let pending_bound = self
            .pending
            .as_ref()
            .is_some_and(|r| r.session_id().is_some()) as u64;
        let minimum = issued
            .checked_add(retired_sequence)
            .and_then(|n| n.checked_add(pending_bound))
            .ok_or(Failure::Journal)?;
        let maximum = minimum.saturating_add(retired_sequence);
        if !(minimum..=maximum).contains(&self.revision) {
            return Err(Failure::Journal);
        }
        Ok(())
    }

    fn validate_record(&self, record: &WindowsAdmissionRecord, sequence: u64) -> Result<()> {
        let operation = record.intent()?.operation;
        if !self.scope.matches(record)
            || operation.namespace != self.namespace
            || operation.sequence != sequence
        {
            return Err(Failure::Journal);
        }
        record.encode()?;
        Ok(())
    }

    fn verify_successor(&self, live: Option<(&Self, &[u8])>) -> Result<()> {
        let Some((old, bytes)) = live else {
            return (self.revision == 1
                && self.next_sequence == 2
                && self.predecessor.is_none()
                && self
                    .pending
                    .as_ref()
                    .is_some_and(|record| record.session_id().is_none()))
            .then_some(())
            .ok_or(Failure::Journal);
        };
        if self.scope != old.scope
            || self.namespace != old.namespace
            || old.revision.checked_add(1) != Some(self.revision)
            || self.predecessor != Some(Sha256::digest(bytes).into())
        {
            return Err(Failure::Journal);
        }
        let unchanged_counter = self.next_sequence == old.next_sequence;
        let unchanged_retired = self.last_retired == old.last_retired;
        let valid = match (&old.pending, &self.pending) {
            (None, Some(new)) => {
                unchanged_retired
                    && new.session_id().is_none()
                    && old.next_sequence.checked_add(1) == Some(self.next_sequence)
            }
            (Some(previous), Some(new)) if unchanged_counter && unchanged_retired => {
                if let (None, Some(session)) = (previous.session_id(), new.session_id()) {
                    let mut expected = previous.clone();
                    let operation = expected.intent()?.operation;
                    expected.bind_session(&operation, session)?;
                    expected == *new
                } else {
                    false
                }
            }
            (Some(previous), None) => {
                unchanged_counter && self.last_retired.as_ref() == Some(previous)
            }
            _ => false,
        };
        valid.then_some(()).ok_or(Failure::Journal)
    }

    fn advance(&mut self, live: Option<&[u8]>) -> Result<()> {
        self.revision = self.revision.checked_add(1).ok_or(Failure::Journal)?;
        self.predecessor = live.map(|bytes| Sha256::digest(bytes).into());
        Ok(())
    }

    fn allocate(
        &mut self,
        request: &Request,
        provider: &WindowsProviderBinding,
    ) -> Result<WindowsAdmissionRecord> {
        if self.pending.is_some() {
            return Err(Failure::CleanupPending);
        }
        if self.scope != Scope::for_provider(provider) {
            return Err(Failure::OwnerChanged);
        }
        let operation = SessionOperationId {
            namespace: self.namespace.clone(),
            sequence: self.next_sequence,
        };
        let record = WindowsAdmissionRecord::new(operation, request, provider)?;
        self.next_sequence = self.next_sequence.checked_add(1).ok_or(Failure::Journal)?;
        self.pending = Some(record.clone());
        Ok(record)
    }

    fn bind_session(
        &mut self,
        provider: &WindowsProviderBinding,
        operation: &SessionOperationId,
        session: &str,
    ) -> Result<bool> {
        let pending = self.pending.as_mut().ok_or(Failure::Journal)?;
        if pending.provider() != provider {
            return Err(Failure::OwnerChanged);
        }
        let changed = pending.session_id().is_none();
        pending.bind_session(operation, session)?;
        Ok(changed)
    }

    fn retire(
        &mut self,
        provider: &WindowsProviderBinding,
        operation: &SessionOperationId,
    ) -> Result<bool> {
        if let Some(retired) = &self.last_retired
            && retired.intent()?.operation == *operation
        {
            return if retired.provider() == provider {
                Ok(false)
            } else {
                Err(Failure::OwnerChanged)
            };
        }
        let pending = self.pending.as_ref().ok_or(Failure::Journal)?;
        if pending.provider() != provider {
            return Err(Failure::OwnerChanged);
        }
        if pending.intent()?.operation != *operation {
            return Err(Failure::Journal);
        }
        self.last_retired = self.pending.take();
        Ok(true)
    }
}

fn reconcile(scope: &Scope, live: Option<&[u8]>, next: Option<&[u8]>) -> Result<Option<Image>> {
    let previous = live.map(|bytes| Image::decode(bytes, scope)).transpose()?;
    let Some(bytes) = next else {
        return Ok(previous);
    };
    let candidate = Image::decode(bytes, scope)?;
    candidate.verify_successor(previous.as_ref().zip(live))?;
    Ok(Some(candidate))
}

// A prepared retire is still pending until its original owner durably commits it.
fn pending_projection(
    scope: &Scope,
    live: Option<&[u8]>,
    next: Option<&[u8]>,
) -> Result<Option<WindowsAdmissionRecord>> {
    let candidate = reconcile(scope, live, next)?;
    if let Some(pending) = candidate.and_then(|image| image.pending) {
        return Ok(Some(pending));
    }
    Ok(live
        .map(|bytes| Image::decode(bytes, scope))
        .transpose()?
        .and_then(|image| image.pending))
}

/// Read-only local inspection of the account/app journal for one profile.
#[derive(Debug, PartialEq, Eq)]
pub enum LocalAdmissionInspection {
    Absent,
    /// Artifacts exist, but the original lock is missing. The artifacts were
    /// never read as trusted pending records.
    MissingGuardWithArtifacts,
    Guarded {
        pending: Option<Box<WindowsAdmissionRecord>>,
        draft: AdmissionDraftStatus,
        issued: IssuedStagingStatus,
    },
}

/// A pre-issue draft has never authorized dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionDraftStatus {
    Absent,
    Reclaimable,
    Blocked,
}

/// Status of an issued, not yet committed revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssuedStagingStatus {
    Absent,
    Verified,
    Blocked,
}

fn inspect_guarded(
    scope: &Scope,
    live: Option<&[u8]>,
    next: Option<&[u8]>,
    draft: AdmissionDraftStatus,
    issued_next_blocked: bool,
) -> Result<LocalAdmissionInspection> {
    let previous = live.map(|bytes| Image::decode(bytes, scope)).transpose()?;
    let mut pending = previous.as_ref().and_then(|image| image.pending.clone());
    let issued = if issued_next_blocked {
        IssuedStagingStatus::Blocked
    } else if let Some(bytes) = next {
        match Image::decode(bytes, scope).and_then(|candidate| {
            candidate.verify_successor(previous.as_ref().zip(live))?;
            Ok(candidate)
        }) {
            Ok(candidate) => {
                // A verified staged retire still leaves committed debt until
                // its original owner durably publishes the retirement.
                pending = candidate.pending.or(pending);
                IssuedStagingStatus::Verified
            }
            Err(_) => IssuedStagingStatus::Blocked,
        }
    } else {
        IssuedStagingStatus::Absent
    };
    Ok(LocalAdmissionInspection::Guarded {
        pending: pending.map(Box::new),
        draft,
        issued,
    })
}

fn require_retired(observation: centeral_sdk::Result<Option<SessionRecord>>) -> Result<()> {
    match observation {
        Err(centeral_sdk::Error::Rejected { code, .. }) if code == "operation_retired" => Ok(()),
        _ => Err(Failure::CleanupPending),
    }
}

#[cfg(windows)]
#[path = "windows_journal_files.rs"]
mod journal_files;

#[cfg(windows)]
mod windows {
    use super::journal_files::{DraftStatus, JournalDiagnostic, JournalFiles};
    use super::*;
    use crate::client::{AdmissionJournal, Intent, windows_recovery_scope::validate_session};
    use centeral_sdk::Client;
    use std::{
        fmt::Write,
        path::Path,
        sync::{Arc, Mutex},
    };

    /// Holds the original profile journal lock for the lifetime of the owner.
    /// An operation already submitted to the storage worker runs to completion
    /// even if its initiating waiter is cancelled.
    pub struct WindowsAdmissionJournal {
        storage: Arc<Mutex<JournalFiles>>,
        original: WindowsProviderBinding,
        provider: Arc<Client>,
    }

    impl WindowsAdmissionJournal {
        pub(crate) fn original_provider(&self) -> &WindowsProviderBinding {
            &self.original
        }

        /// Open storage scoped to this existing application profile and the exact
        /// pinned Provider client used for admission. Prior pending debt may be read
        /// as data even when its authenticated Provider has changed.
        pub async fn open(
            profile: &Path,
            provider: Arc<Client>,
            request: &Request,
        ) -> Result<Self> {
            let original = WindowsProviderBinding::read_pinned(&provider, request).await?;
            let profile = profile.to_path_buf();
            let scope = Scope::for_provider(&original);
            let storage = tokio::task::spawn_blocking(move || {
                JournalFiles::for_profile(&profile, &scope.account, &scope.app)
            })
            .await
            .map_err(|_| Failure::Journal)?
            .map_err(|_| Failure::Journal)?;
            let owner = Self {
                storage: Arc::new(Mutex::new(storage)),
                original,
                provider,
            };
            owner.pending().await?;
            owner.original.verify_original(&owner.provider).await?;
            Ok(owner)
        }

        /// Inspect a pre-existing journal locally without SDK requests, publishing
        /// a staged revision, or creating any storage. An unavailable lock is an error.
        pub async fn inspect_local(
            profile: &Path,
            account: &str,
            app: &str,
        ) -> Result<LocalAdmissionInspection> {
            let profile = profile.to_path_buf();
            let scope = Scope::for_inspection(account, app)?;
            tokio::task::spawn_blocking(move || {
                match JournalFiles::diagnose_profile(&profile, &scope.account, &scope.app)
                    .map_err(|_| Failure::Journal)?
                {
                    JournalDiagnostic::Absent => Ok(LocalAdmissionInspection::Absent),
                    JournalDiagnostic::MissingGuardWithArtifacts => {
                        Ok(LocalAdmissionInspection::MissingGuardWithArtifacts)
                    }
                    JournalDiagnostic::Guarded {
                        snapshot,
                        draft,
                        issued_next_blocked,
                    } => {
                        let draft = match draft {
                            DraftStatus::Absent => AdmissionDraftStatus::Absent,
                            DraftStatus::Reclaimable => AdmissionDraftStatus::Reclaimable,
                            DraftStatus::Blocked => AdmissionDraftStatus::Blocked,
                        };
                        inspect_guarded(
                            &scope,
                            snapshot.live.as_deref(),
                            snapshot.next.as_deref(),
                            draft,
                            issued_next_blocked,
                        )
                    }
                }
            })
            .await
            .map_err(|_| Failure::Journal)?
        }

        pub async fn pending(&self) -> Result<Option<WindowsAdmissionRecord>> {
            self.with_storage(|files, scope| {
                let snapshot = files.snapshot().map_err(|_| Failure::Journal)?;
                pending_projection(scope, snapshot.live.as_deref(), snapshot.next.as_deref())
            })
            .await
        }

        async fn exact_record(
            &self,
            operation: &SessionOperationId,
            include_last_retired: bool,
        ) -> Result<WindowsAdmissionRecord> {
            let operation = operation.clone();
            let original = self.original.clone();
            self.with_storage(move |files, scope| {
                let snapshot = files.snapshot().map_err(|_| Failure::Journal)?;
                let image = reconcile(scope, snapshot.live.as_deref(), snapshot.next.as_deref())?
                    .ok_or(Failure::Journal)?;
                for record in image
                    .pending
                    .into_iter()
                    .chain(image.last_retired.filter(|_| include_last_retired))
                {
                    if record.intent()?.operation == operation {
                        if record.provider() != &original {
                            return Err(Failure::OwnerChanged);
                        }
                        return Ok(record);
                    }
                }
                Err(Failure::Journal)
            })
            .await
        }

        async fn with_storage<T: Send + 'static>(
            &self,
            work: impl FnOnce(&mut JournalFiles, &Scope) -> Result<T> + Send + 'static,
        ) -> Result<T> {
            let owner = Arc::clone(&self.storage);
            let scope = Scope::for_provider(&self.original);
            tokio::task::spawn_blocking(move || {
                let mut files = owner.lock().map_err(|_| Failure::Journal)?;
                work(&mut files, &scope)
            })
            .await
            .map_err(|_| Failure::Journal)?
        }
    }

    fn recover(
        files: &mut JournalFiles,
        scope: &Scope,
        original: &WindowsProviderBinding,
    ) -> Result<(Option<Vec<u8>>, Option<Image>)> {
        let snapshot = files.snapshot().map_err(|_| Failure::Journal)?;
        let image = reconcile(scope, snapshot.live.as_deref(), snapshot.next.as_deref())?;
        let live = match snapshot.next {
            Some(bytes) => {
                let candidate = image.as_ref().ok_or(Failure::Journal)?;
                let touched = candidate
                    .pending
                    .as_ref()
                    .or(candidate.last_retired.as_ref())
                    .ok_or(Failure::Journal)?;
                if touched.provider() != original {
                    return Err(Failure::CleanupPending);
                }
                files
                    .publish_staged(snapshot.live.as_deref(), &bytes)
                    .map_err(|_| Failure::Journal)?;
                Some(bytes)
            }
            None => snapshot.live,
        };
        Ok((live, image))
    }

    fn publish(files: &mut JournalFiles, live: Option<&[u8]>, image: &mut Image) -> Result<()> {
        image.advance(live)?;
        let next = image.encode()?;
        reconcile(&image.scope, live, Some(&next))?;
        files.stage(live, &next).map_err(|_| Failure::Journal)?;
        files
            .publish_staged(live, &next)
            .map_err(|_| Failure::Journal)
    }

    fn new_image(scope: &Scope) -> Result<Image> {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|_| Failure::Journal)?;
        let mut namespace = String::with_capacity(32);
        for byte in random {
            write!(&mut namespace, "{byte:02x}").map_err(|_| Failure::Journal)?;
        }
        Ok(Image {
            format: Format::V1,
            scope: scope.clone(),
            namespace,
            revision: 0,
            predecessor: None,
            next_sequence: 1,
            pending: None,
            last_retired: None,
        })
    }

    impl AdmissionJournal for WindowsAdmissionJournal {
        async fn allocate(&self, _: &Request) -> Result<Intent> {
            Err(Failure::Journal)
        }

        async fn allocate_windows_bound(
            &self,
            request: &Request,
            provider: &WindowsProviderBinding,
        ) -> Result<WindowsAdmissionRecord> {
            if provider != &self.original {
                return Err(Failure::OwnerChanged);
            }
            self.original.verify_original(&self.provider).await?;
            let request = request.clone();
            let provider = provider.clone();
            self.with_storage(move |files, scope| {
                let (live, recovered) = recover(files, scope, &provider)?;
                let mut image = match recovered {
                    Some(image) => image,
                    None => new_image(scope)?,
                };
                let record = image.allocate(&request, &provider)?;
                publish(files, live.as_deref(), &mut image)?;
                Ok(record)
            })
            .await
        }

        async fn session_returned(
            &self,
            operation: &SessionOperationId,
            session: &str,
        ) -> Result<()> {
            if !operation.is_valid()
                || session.is_empty()
                || session.len() > 1024
                || session.chars().any(char::is_control)
            {
                return Err(Failure::Journal);
            }
            let record = self.exact_record(operation, false).await?;
            self.original.verify_original(&self.provider).await?;
            let reported = self
                .provider
                .session_operation(operation.clone())
                .await
                .map_err(|_| Failure::Provider)?
                .ok_or(Failure::Protocol)?;
            validate_session(
                self.original.app_id(),
                Some(session),
                &record.intent()?.request,
                &reported,
            )?;
            if record
                .session_id()
                .is_some_and(|stored| stored != reported.id.as_str())
            {
                return Err(Failure::Protocol);
            }
            self.original.verify_original(&self.provider).await?;
            let provider = self.original.clone();
            let operation = operation.clone();
            let session = session.to_owned();
            self.with_storage(move |files, scope| {
                let (live, image) = recover(files, scope, &provider)?;
                let mut image = image.ok_or(Failure::Journal)?;
                if image.bind_session(&provider, &operation, &session)? {
                    publish(files, live.as_deref(), &mut image)?;
                }
                Ok(())
            })
            .await
        }

        async fn retired(&self, operation: &SessionOperationId) -> Result<()> {
            if !operation.is_valid() {
                return Err(Failure::Journal);
            }
            self.exact_record(operation, true).await?;
            self.original.verify_original(&self.provider).await?;
            require_retired(self.provider.session_operation(operation.clone()).await)?;
            self.original.verify_original(&self.provider).await?;
            let provider = self.original.clone();
            let operation = operation.clone();
            self.with_storage(move |files, scope| {
                let (live, image) = recover(files, scope, &provider)?;
                let mut image = image.ok_or(Failure::Journal)?;
                if image.retire(&provider, &operation)? {
                    publish(files, live.as_deref(), &mut image)?;
                }
                Ok(())
            })
            .await
        }
    }
}

#[cfg(windows)]
pub use windows::WindowsAdmissionJournal;

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::{
        underlay::{WindowsProcessStamp, WindowsUnderlayProviderIdentity},
        vpn::ExitDestinationPolicy,
    };

    fn fixture() -> (Request, WindowsProviderBinding, Scope, Image) {
        let request = Request {
            own_account: "aa".repeat(32),
            owner_epoch: 17,
            exit_account: "bb".repeat(32),
            exit_device: "original-exit".into(),
            access: ExitDestinationPolicy::InternetOnly,
            system_dns: None,
        };
        let identity = WindowsUnderlayProviderIdentity {
            provider_instance_id: "cc".repeat(32),
            provider_generation: 19,
            account_id: request.own_account.clone(),
            process: WindowsProcessStamp {
                pid: 23,
                creation_filetime: 29,
                user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 20, 0, 0, 0],
            },
        };
        let provider = binding(&identity);
        let scope = Scope::for_provider(&provider);
        let image = Image {
            format: Format::V1,
            scope: scope.clone(),
            namespace: "de".repeat(16),
            revision: 0,
            predecessor: None,
            next_sequence: 1,
            pending: None,
            last_retired: None,
        };
        (request, provider, scope, image)
    }

    fn binding(identity: &WindowsUnderlayProviderIdentity) -> WindowsProviderBinding {
        serde_json::from_value(serde_json::json!({
            "app_id": "com.smallthingz.centeral.network", "identity": identity,
        }))
        .unwrap()
    }

    fn next(image: &mut Image, prior: Option<&[u8]>) -> Vec<u8> {
        image.advance(prior).unwrap();
        image.encode().unwrap()
    }

    #[test]
    fn offline_projection_reports_blocked_draft_without_inventing_or_dropping_debt() {
        let (request, provider, scope, mut image) = fixture();
        assert_eq!(
            inspect_guarded(&scope, None, None, AdmissionDraftStatus::Blocked, false).unwrap(),
            LocalAdmissionInspection::Guarded {
                pending: None,
                draft: AdmissionDraftStatus::Blocked,
                issued: IssuedStagingStatus::Absent
            }
        );

        let pending = image.allocate(&request, &provider).unwrap();
        let live = next(&mut image, None);
        for draft in [
            AdmissionDraftStatus::Absent,
            AdmissionDraftStatus::Reclaimable,
            AdmissionDraftStatus::Blocked,
        ] {
            assert_eq!(
                inspect_guarded(&scope, Some(&live), None, draft, false).unwrap(),
                LocalAdmissionInspection::Guarded {
                    pending: Some(Box::new(pending.clone())),
                    draft,
                    issued: IssuedStagingStatus::Absent
                }
            );
        }
    }

    #[test]
    fn offline_projection_retains_committed_pending_when_issued_bytes_are_blocked() {
        let (request, provider, scope, mut image) = fixture();
        let pending = image.allocate(&request, &provider).unwrap();
        let live = next(&mut image, None);
        let operation = pending.intent().unwrap().operation;
        assert!(image.retire(&provider, &operation).unwrap());
        let staged = next(&mut image, Some(&live));
        let truncated = &staged[..staged.len() / 2];
        for (bytes, native_blocked) in [(Some(truncated), false), (None, true)] {
            assert_eq!(
                inspect_guarded(
                    &scope,
                    Some(&live),
                    bytes,
                    AdmissionDraftStatus::Blocked,
                    native_blocked
                )
                .unwrap(),
                LocalAdmissionInspection::Guarded {
                    pending: Some(Box::new(pending.clone())),
                    draft: AdmissionDraftStatus::Blocked,
                    issued: IssuedStagingStatus::Blocked
                }
            );
        }
        assert_eq!(
            inspect_guarded(
                &scope,
                Some(&live),
                Some(&staged),
                AdmissionDraftStatus::Absent,
                false
            )
            .unwrap(),
            LocalAdmissionInspection::Guarded {
                pending: Some(Box::new(pending)),
                draft: AdmissionDraftStatus::Absent,
                issued: IssuedStagingStatus::Verified
            }
        );
    }

    #[test]
    fn only_authenticated_retirement_code_can_release_local_debt() {
        let error = |code: &str| centeral_sdk::Error::Rejected {
            code: code.into(),
            message: String::new(),
        };
        assert_eq!(require_retired(Ok(None)), Err(Failure::CleanupPending));
        assert_eq!(
            require_retired(Err(error("operation_not_found"))),
            Err(Failure::CleanupPending)
        );
        assert_eq!(require_retired(Err(error("operation_retired"))), Ok(()));
    }

    #[test]
    fn staged_first_allocation_survives_a_lost_reply_and_blocks_second_open() {
        let (request, provider, scope, mut image) = fixture();
        let record = image.allocate(&request, &provider).unwrap();
        let staged = next(&mut image, None);
        assert_eq!(
            pending_projection(&scope, None, Some(&staged)).unwrap(),
            Some(record)
        );
        let mut recovered = reconcile(&scope, None, Some(&staged)).unwrap().unwrap();
        assert!(matches!(
            recovered.allocate(&request, &provider),
            Err(Failure::CleanupPending)
        ));
        assert!(reconcile(&scope, None, Some(&staged[..staged.len() / 2])).is_err());
    }

    #[test]
    fn only_exact_original_session_and_provider_can_advance_the_pending_operation() {
        let (request, provider, scope, mut image) = fixture();
        let record = image.allocate(&request, &provider).unwrap();
        let operation = record.intent().unwrap().operation;
        let opened = next(&mut image, None);
        let mut replacement = provider.identity().clone();
        replacement.process.creation_filetime += 1;
        let replacement = binding(&replacement);
        assert!(matches!(
            image.bind_session(&replacement, &operation, "session"),
            Err(Failure::OwnerChanged)
        ));
        assert!(matches!(
            image.retire(&replacement, &operation),
            Err(Failure::OwnerChanged)
        ));
        assert!(
            image
                .bind_session(&provider, &operation, "session")
                .unwrap()
        );
        assert!(
            !image
                .bind_session(&provider, &operation, "session")
                .unwrap()
        );
        assert!(
            image
                .bind_session(&provider, &operation, "different")
                .is_err()
        );
        let bound = next(&mut image, Some(&opened));
        assert_eq!(
            pending_projection(&scope, Some(&opened), Some(&bound))
                .unwrap()
                .unwrap()
                .session_id(),
            Some("session")
        );
        let mut altered = opened.clone();
        altered.push(b' ');
        assert!(reconcile(&scope, Some(&altered), Some(&bound)).is_err());
        let mut other_scope = scope.clone();
        other_scope.app.push_str(".qa");
        assert!(reconcile(&other_scope, Some(&opened), None).is_err());
    }

    #[test]
    fn staged_retirement_keeps_pending_visible_until_committed_and_never_clears_a_successor() {
        let (request, provider, scope, mut image) = fixture();
        let original = image.allocate(&request, &provider).unwrap();
        let operation = original.intent().unwrap().operation;
        let opened = next(&mut image, None);
        assert!(image.retire(&provider, &operation).unwrap());
        let retired = next(&mut image, Some(&opened));
        assert_eq!(
            pending_projection(&scope, Some(&opened), Some(&retired)).unwrap(),
            Some(original)
        );
        assert_eq!(
            pending_projection(&scope, Some(&retired), None).unwrap(),
            None
        );
        let mut recovered = reconcile(&scope, Some(&opened), Some(&retired))
            .unwrap()
            .unwrap();
        let successor = recovered.allocate(&request, &provider).unwrap();
        assert_eq!(
            successor.intent().unwrap().operation.sequence,
            operation.sequence + 1
        );
        assert!(!recovered.retire(&provider, &operation).unwrap());
        assert_eq!(recovered.pending, Some(successor));
    }
}
