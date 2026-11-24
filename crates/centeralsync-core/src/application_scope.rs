//! Immutable application namespace and separate private attachment-store binding.
//! Desktop application IDs identify cooperative clients; they are not OS process
//! isolation or a substitute for the Provider's account/resource authorization.
use super::{Config, Error, Result, storage};
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};

pub(super) const OWNER_FILE: &str = "application-owner.json";
// Opaque SDK app IDs allow 1024 bytes. JSON control-character escaping can
// expand each byte to six bytes, plus the small fixed marker envelope.
const MAX_OWNER_BYTES: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationScope {
    app_id: String,
    display_name: String,
}

/// A discovered folder selection bound to its application and the three actual
/// public resource identities observed during normal access checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationAvailableSet {
    pub(super) app_id: String,
    pub(super) set: super::AvailableSet,
    pub(super) bundle: Vec<centeral_sdk::protocol::ResourceRecord>,
}

impl ApplicationAvailableSet {
    pub fn app_id(&self) -> &str {
        &self.app_id
    }
    pub fn bundle(&self) -> &[centeral_sdk::protocol::ResourceRecord] {
        &self.bundle
    }
    pub fn set(&self) -> &super::AvailableSet {
        &self.set
    }
}

#[derive(Clone, Debug)]
pub struct ApplicationDiscovery {
    pub account_id: String,
    pub groups: Vec<centeral_sdk::protocol::GroupRecord>,
    pub available: Vec<ApplicationAvailableSet>,
}

pub(super) fn scoped_selection_required() -> Error {
    Error::Centeral("Use discover_for_application and its application-bound folder selection before attaching an application-owned folder.".into())
}

impl super::SyncEngine {
    /// Returns only complete, currently readable bundles in this engine's app.
    /// Descriptor identity is retained; this does not grant access or attach it.
    pub async fn discover_for_application(&self) -> Result<ApplicationDiscovery> {
        if self.application.is_none() {
            return Err(scoped_selection_required());
        }
        let discovered = self.discover_inner().await?;
        let client = self.checked_client(&discovered.account_id).await?;
        let mut available = Vec::new();
        for set in discovered.available {
            let binding = super::SyncSet {
                id: set.id.clone(),
                name: set.name.clone(),
                local_root: std::path::PathBuf::new(),
                account_id: Some(set.account_id.clone()),
                group_ids: Vec::new(),
                enabled: true,
                mode: super::SyncMode::ReceiveOnly,
                resource_creation_pending: false,
                last_sync_ms: None,
                preserved_copies: Vec::new(),
            };
            let bundle =
                super::inspect_sync_bundle(&client, &binding, super::SyncMode::ReceiveOnly).await?;
            available.push(ApplicationAvailableSet {
                app_id: self.application_id().into(),
                set,
                bundle,
            });
        }
        Ok(ApplicationDiscovery {
            account_id: discovered.account_id,
            groups: discovered.groups,
            available,
        })
    }

    pub async fn attach_application_set_for_account(
        &mut self,
        available: &ApplicationAvailableSet,
        name: impl Into<String>,
        local_root: std::path::PathBuf,
        group_ids: Vec<String>,
    ) -> Result<super::SyncSet> {
        self.attach_application_set_for_account_with_mode(
            available,
            name,
            local_root,
            group_ids,
            super::SyncMode::SendReceive,
        )
        .await
    }

    pub async fn attach_application_set_for_account_with_mode(
        &mut self,
        available: &ApplicationAvailableSet,
        name: impl Into<String>,
        local_root: std::path::PathBuf,
        group_ids: Vec<String>,
        mode: super::SyncMode,
    ) -> Result<super::SyncSet> {
        // Reject a foreign review before any SDK request or local state write.
        if self.application.is_none() || available.app_id != self.application_id() {
            return Err(scoped_selection_required());
        }
        self.attach_staged_for_account(
            &available.set,
            name.into(),
            local_root,
            group_ids,
            mode,
            Some(&available.bundle),
        )
        .await
    }
}

impl ApplicationScope {
    /// Opt in to an application-owned folder engine. Native CenteralSync Release
    /// and QA identities remain available only through the existing constructors.
    pub fn new(app_id: impl Into<String>, display_name: impl Into<String>) -> Result<Self> {
        let app_id = app_id.into();
        let display_name = display_name.into();
        if !centeral_sdk::protocol::validate_app_id(&app_id)
            || matches!(
                app_id.as_str(),
                "com.smallthingz.centeralsync" | "com.smallthingz.centeralsync.qa"
            )
        {
            return Err(Error::Centeral("Choose a valid application identity distinct from the native CenteralSync applications.".into()));
        }
        if display_name.trim().is_empty() || display_name.len() > 240 {
            return Err(Error::Centeral(
                "An application display name must contain 1 to 240 bytes.".into(),
            ));
        }
        Ok(Self {
            app_id,
            display_name,
        })
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }
    /// Presentation-only; a new engine may use a new name for the same app ID.
    pub fn display_name(&self) -> &str {
        &self.display_name
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreOwner {
    version: u8,
    app_id: String,
}

fn owner_error() -> Error {
    Error::Centeral("This folder-sync store belongs to a different application or has incomplete ownership metadata. Select the application's original private store or a new empty directory; existing data has been kept.".into())
}

fn read_owner(root: &Dir) -> Result<Option<StoreOwner>> {
    let Some((bytes, _)) = storage::read_optional_bounded(root, OWNER_FILE, MAX_OWNER_BYTES)?
    else {
        return Ok(None);
    };
    let owner: StoreOwner = serde_json::from_slice(&bytes).map_err(|_| owner_error())?;
    if owner.version != 1 || !centeral_sdk::protocol::validate_app_id(&owner.app_id) {
        return Err(owner_error());
    }
    Ok(Some(owner))
}

fn empty_except(root: &Dir, marker_allowed: bool) -> Result<()> {
    for entry in root.entries()? {
        let name = entry?.file_name();
        if name != "operation.lock" && !(marker_allowed && name == OWNER_FILE) {
            return Err(owner_error());
        }
    }
    Ok(())
}

/// The caller holds operation.lock across this and initial config publication.
/// A valid marker-only interrupted initialization may complete for the same app,
/// but any additional state/config/payload is never adopted or relabelled.
pub(super) fn prepare_store(root: &Dir, application: Option<&ApplicationScope>) -> Result<()> {
    let marker = read_owner(root)?;
    match (application, marker) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(owner_error()),
        (Some(application), Some(owner)) if owner.app_id == application.app_id => {
            if storage::read_optional(root, "config.json")?.is_none() {
                empty_except(root, true)?;
            }
            // Re-observing a marker after a prior publication/sync error must
            // establish directory durability before acknowledging new setup.
            #[cfg(unix)]
            storage::sync_directory(root)?;
            Ok(())
        }
        (Some(application), None) => {
            empty_except(root, false)?;
            let marker = StoreOwner {
                version: 1,
                app_id: application.app_id.clone(),
            };
            storage::atomic_write(root, OWNER_FILE, &serde_json::to_vec(&marker)?)
        }
        (Some(_), Some(_)) => Err(owner_error()),
    }
}

/// No initialization or mutation is allowed during a later identity check.
pub(super) fn check_marker(root: &Dir, application: Option<&ApplicationScope>) -> Result<()> {
    match (application, read_owner(root)?) {
        (None, None) => Ok(()),
        (Some(application), Some(owner)) if owner.app_id == application.app_id => Ok(()),
        _ => Err(owner_error()),
    }
}

/// Check before any preservation projection, recovery, or request admission.
/// The app ID is repeated in the config envelope so old native readers reject
/// the shape, and copying only an owner marker cannot relabel an existing store.
pub(super) fn check_config(config: &Config, application: Option<&ApplicationScope>) -> Result<()> {
    match (application, config.app_id.as_deref()) {
        (None, None) => Ok(()),
        (Some(application), Some(id)) if id == application.app_id && config.sets_version == 2 => {
            Ok(())
        }
        _ => Err(owner_error()),
    }
}
