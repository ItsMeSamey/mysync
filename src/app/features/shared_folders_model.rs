//! Exact controller projection and intent types shared by the desktop UI and
//! the real-owner integration fixture. These values confer no execution authority.

use centeral_sdk::live_folder::{FolderEntry, FolderReadFailure};
use centeral_sdk::live_folder_policy::{
    FolderEffectiveRights, FolderPolicy, FolderPolicyState, FolderPrincipal,
};
use centeral_sdk::protocol::{ConnectionStatus, GroupRecord, ResourceKey};
use iced_winit::accessibility::OpaqueId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Scope {
    pub controller: OpaqueId,
    pub account_id: String,
    pub generation: u64,
}

/// Exact public identity. Display labels and paths are never lookup authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShareKey {
    pub export_id: String,
    pub revision: u64,
    pub account_id: String,
    pub device_id: String,
    pub app_id: String,
    pub resource: ResourceKey,
    pub public_key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Issue {
    Unavailable,
    PermissionLost,
    Changed,
    RegistrationChanged,
    Unsupported,
    Io,
    Cancelled,
}

impl From<FolderReadFailure> for Issue {
    fn from(value: FolderReadFailure) -> Self {
        match value {
            FolderReadFailure::Unavailable => Self::Unavailable,
            FolderReadFailure::PermissionLost => Self::PermissionLost,
            FolderReadFailure::Changed => Self::Changed,
            FolderReadFailure::Unsupported => Self::Unsupported,
            FolderReadFailure::Io => Self::Io,
            FolderReadFailure::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CatalogState {
    Loading,
    Ready,
    Failed(Issue),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExportPhase {
    Opening,
    Ready,
    Sharing,
    Stopping,
    Stopped,
    Failed(Issue),
}

/// Presentation of one original-host observation, never authority to publish or
/// change access. Only the mapper may mark a checked policy snapshot Current.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AccessSummary {
    Checking,
    Unavailable(Issue),
    Current(AccessSnapshot),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccessSnapshot {
    /// True for a retained review: these rights apply only after its exact Start.
    pub prospective: bool,
    pub policy_revision: u64,
    pub accounts: Vec<AccessAccount>,
    /// Same-snapshot provenance, not an exhaustive inventory of remote devices.
    pub linked_devices: Vec<AccessDevice>,
    pub groups: Vec<GroupRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccessAccount {
    pub rights: FolderEffectiveRights,
    pub display_name: Option<String>,
    pub is_local: bool,
    /// Account connection status does not confer folder permission.
    pub status: Option<ConnectionStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccessDevice {
    pub id: String,
    pub name: String,
}

/// Separate additions projection from the original upload authorization snapshot.
/// Readonly effective.write is never interpreted as permission to add files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdditionsLimits {
    pub max_file_bytes: u64,
    pub max_receiving_bytes: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdditionsAccount {
    pub account: String,
    pub can_add_new_files: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdditionsAudience {
    pub policy: FolderPolicyState,
    pub linked_devices: Vec<AccessDevice>,
    pub prospective: bool,
    pub current: bool,
    pub armed: bool,
    pub new_file_only: bool,
    pub accounts: Vec<AdditionsAccount>,
    pub limits: AdditionsLimits,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AdditionsPreparation {
    Available {
        policy_revision: u64,
        prepare_available: bool,
    },
    Preparing {
        policy_revision: u64,
    },
    Prepared {
        confirmation: OpaqueId,
        policy: FolderPolicy,
        audience: Box<AdditionsAudience>,
        start_available: bool,
    },
    Unavailable(Issue),
}
/// Original host cleanup observation. Empty receipts alone do not prove retirement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UploadCleanup {
    pub storage_entered: bool,
    pub staging_retired: bool,
    pub recovery_locator: Option<String>,
    pub retained_receipts: usize,
    pub cleanup_pending: bool,
    /// An explicitly retained cold recovery record, not inferred from action availability.
    pub retained_recovery: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnShare {
    pub key: ShareKey,
    pub name: String,
    pub local_path: String,
    pub recipients: AccessSummary,
    pub phase: ExportPhase,
    /// Actual owner observation, distinct from Provider output settlement.
    pub cleanup_pending: bool,
    pub io_joined: bool,
    pub provider_outputs_settled: bool,
    pub notification_pending: bool,
    /// Last initial announcement of this exact share was incomplete; not a retry queue.
    pub announcement_incomplete: bool,
    /// Presentation eligibility only; Stop consumes the original retained owner.
    pub stop_available: bool,
    pub manage_access_available: bool,
    pub additions: Option<AdditionsAudience>,
    pub upload_cleanup: Option<UploadCleanup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AvailableShare {
    pub key: ShareKey,
    pub name: String,
    pub device_name: String,
    /// None means no current failure was reported, not a proven online device.
    pub issue: Option<Issue>,
    pub browse_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReviewPurpose {
    StartSharing,
    /// A new read-only inspection; never an original cleanup capability.
    InspectRecovery {
        report: Option<RecoveryInspection>,
    },
    ManageAccess {
        /// Stable original editor identity across Preview, recovery and Reload.
        editor: OpaqueId,
        preview: Option<OpaqueId>,
        recovery: bool,
        /// Actual retained update admission, not inferred from preview presence.
        apply_available: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecoveryInspection {
    pub saved_operations: usize,
    pub unresolved_operations: usize,
    /// Presentation only; the actual cleanup owner and typed proofs authorize IO.
    pub empty_cleanup: Option<EmptyRecoveryState>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmptyRecoveryState {
    Eligible,
    Retiring,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccessChoices {
    /// Preserve exact existing grants until an explicit local edit and Preview.
    pub policy: FolderPolicy,
    pub options: Vec<AccessOption>,
    pub preview_available: bool,
    /// Existing requested write rights remain exact even while file editing is unsupported.
    pub requested_write_retained: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccessOption {
    pub principal: FolderPrincipal,
    pub display_name: Option<String>,
    pub is_local: bool,
    /// A selected stale grant remains removable even when it cannot be re-added.
    pub add_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Review {
    pub id: OpaqueId,
    pub key: ShareKey,
    pub name: String,
    pub local_path: String,
    pub recipients: AccessSummary,
    pub purpose: ReviewPurpose,
    pub access: Option<AccessChoices>,
    pub additions: Option<AdditionsPreparation>,
    pub phase: ExportPhase,
    pub start_available: bool,
    pub cancel_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Listing {
    pub id: OpaqueId,
    pub share: ShareKey,
    pub name: String,
    pub device_name: String,
    pub directory_handle: String,
    pub parent: Option<(String, String)>,
    pub state: CatalogState,
    pub entries: Vec<FolderEntry>,
    pub next_cursor: Option<String>,
    /// False until the original copy/session owner can leave without hiding cleanup.
    pub back_available: bool,
    pub refresh_available: bool,
    pub browse_available: bool,
    /// False until the original-session requester and destination owner exist.
    pub save_copy_available: bool,
    pub copy: Option<CopyPresentation>,
}

/// Supplied only by the actual copy owner. A FolderReadTicket cannot construct a
/// committed destination receipt; the later integration must perform that mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyPresentation {
    pub id: OpaqueId,
    pub file_name: String,
    pub phase: CopyPhase,
    pub cleanup_pending: bool,
    pub cancel_available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyPhase {
    ChoosingDestination,
    Receiving {
        bytes: u64,
        total: Option<u64>,
    },
    Verifying,
    Committed {
        destination: String,
        bytes: u64,
        sha256: String,
    },
    Cancelling,
    Failed(Issue),
}

/// Display-only snapshot from the original upload-session and source owners.
/// Directory and confirmation tokens are never reconstructed from labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AddFile {
    pub id: OpaqueId,
    pub key: ShareKey,
    pub name: String,
    pub device_name: String,
    pub directory: Option<String>,
    pub source: Option<AddFileSource>,
    pub confirmation: Option<OpaqueId>,
    pub max_file_bytes: u64,
    pub phase: AddFilePhase,
    pub choose_available: bool,
    pub add_available: bool,
    pub get_available: bool,
    pub cancel_available: bool,
    pub close_available: bool,
    pub cleanup_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AddFileSource {
    pub name: String,
    pub display_path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AddFilePhase {
    Checking,
    Choosing,
    Capturing,
    Ready,
    Sending { bytes: u64, total: u64 },
    Verifying,
    Added { bytes: u64 },
    Cancelling,
    Cancelled,
    Conflict,
    Failed(AddFileIssue),
    RecoveryRequired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddFileIssue {
    PermissionLost,
    Changed,
    Capacity,
    Unavailable,
    Io,
}

/// A saved original journal record, not a live upload or a retry capability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdditionRecovery {
    pub key: ShareKey,
    pub name: String,
    pub size: u64,
    pub committed: bool,
    /// Empty local staging debt; no remote upload was admitted.
    pub local_source_cleanup: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    Overview,
    Review(Review),
    Browse(Listing),
    AddFile(AddFile),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Projection {
    pub scope: Scope,
    /// Monotonic controller observation; stale async snapshots are ignored.
    pub revision: u64,
    pub catalog: CatalogState,
    pub own: Vec<OwnShare>,
    pub available: Vec<AvailableShare>,
    pub addition_recovery: Vec<AdditionRecovery>,
    pub pending_notifications: usize,
    pub choose_available: bool,
    pub refresh_available: bool,
    pub screen: Screen,
}

/// An exact UI request, not an execution capability. The original controller must
/// match scope/revision and its retained token, then perform authoritative admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Intent {
    pub scope: Scope,
    pub projection_revision: u64,
    pub operation: Operation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    ChooseFolder,
    InspectRecovery(ShareKey),
    RetireEmptyRecovery {
        review: OpaqueId,
        share: ShareKey,
    },
    Refresh,
    Browse(ShareKey),
    CheckAdditions(ShareKey),
    ChooseUpload {
        upload: OpaqueId,
        share: ShareKey,
    },
    AddFile {
        upload: OpaqueId,
        share: ShareKey,
        confirmation: OpaqueId,
    },
    GetUpload {
        upload: OpaqueId,
        share: ShareKey,
    },
    CancelUpload {
        upload: OpaqueId,
        share: ShareKey,
    },
    CloseUpload {
        upload: OpaqueId,
        share: ShareKey,
    },
    Stop(ShareKey),
    ManageAccess(ShareKey),
    PreviewAccess {
        review: OpaqueId,
        share: ShareKey,
        policy: FolderPolicy,
    },
    ApplyAccess {
        review: OpaqueId,
        share: ShareKey,
        preview: OpaqueId,
    },
    CancelAccess {
        review: OpaqueId,
        /// An admitted cancellation follows this editor, never a replacement.
        editor: OpaqueId,
        share: ShareKey,
    },
    ReloadAccess {
        review: OpaqueId,
        share: ShareKey,
    },
    PrepareAdditions {
        review: OpaqueId,
        share: ShareKey,
        policy: FolderPolicy,
    },
    StartAdditions {
        review: OpaqueId,
        share: ShareKey,
        confirmation: OpaqueId,
    },
    Start {
        review: OpaqueId,
        share: ShareKey,
    },
    CancelReview {
        review: OpaqueId,
        share: ShareKey,
    },
    LeaveBrowser {
        listing: OpaqueId,
        share: ShareKey,
    },
    List {
        listing: OpaqueId,
        share: ShareKey,
        directory: String,
        cursor: Option<String>,
    },
    SaveCopy {
        listing: OpaqueId,
        share: ShareKey,
        item: FolderEntry,
    },
    CancelCopy {
        listing: OpaqueId,
        copy: OpaqueId,
        share: ShareKey,
    },
}
