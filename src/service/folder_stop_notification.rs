//! Local withdrawal recovery only. A successful send is not a remote receipt.
use super::folder_read::ApprovedExport;
use super::*;
use centeral_sdk::live_folder_catalog::{ExportDescriptor, ExportState};

pub(super) type PendingMap = BTreeMap<String, BTreeMap<String, PendingWithdrawal>>;

/// Evidence retained in the original encrypted registry. This is not authority
/// to reopen a folder, approve a resource, or acknowledge a remote operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingWithdrawal {
    pub(super) resource: ResourceKey,
    pub(super) descriptor: ExportDescriptor,
    pub(super) token: String,
}
impl PendingWithdrawal {
    pub fn account(&self) -> &str {
        &self.descriptor.host_account
    }
    pub fn app(&self) -> &str {
        &self.resource.app_id
    }
    pub fn export_id(&self) -> &str {
        &self.descriptor.export_id
    }
    pub fn export_revision(&self) -> u64 {
        self.descriptor.export_revision
    }
    pub(super) fn matches(&self, approved: &ApprovedExport) -> bool {
        self.resource == approved.resource
            && self.descriptor.export_id == approved.id
            && self.descriptor.export_revision == approved.revision
            && self.descriptor.host_account == approved.account
            && self.descriptor.host_device == approved.device
            && self.descriptor.resource_public_key == approved.public_key
            && self.descriptor.state == ExportState::Stopped
    }
    fn validate(&self) -> Result<(), String> {
        self.descriptor
            .validate()
            .map_err(|_| "Invalid folder withdrawal identity")?;
        if self.descriptor.state != ExportState::Stopped
            || !centeral_sdk::protocol::validate_app_id(&self.resource.app_id)
            || !centeral_sdk::protocol::validate_resource_id(&self.resource.resource_id)
            || self.token.len() != 32
            || !self.token.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("Invalid folder withdrawal recovery".into());
        }
        Ok(())
    }
}

pub(super) fn deserialize_pending<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<PendingMap, D::Error> {
    let value = PendingMap::deserialize(deserializer)?;
    if value.len() > MAX_ACCOUNT_RESOURCES
        || value.iter().any(|(entity, hosts)| {
            hosts.len() > MAX_ACCOUNT_DEVICES
                || hosts.iter().any(|(device, pending)| {
                    pending.validate().is_err()
                        || *entity != resource_entity_id(&pending.resource)
                        || *device != pending.descriptor.host_device
                })
        })
    {
        return Err(serde::de::Error::custom(
            "Invalid bounded folder withdrawal recovery",
        ));
    }
    Ok(value)
}

/// Only the cleanup path consumes this result. Start keeps its strict result.
#[cfg(all(target_os = "linux", feature = "desktop"))]
#[derive(Clone, Debug)]
pub(super) enum WithdrawalOutcome {
    NotPublished,
    Published {
        pending: Option<Box<PendingWithdrawal>>,
    },
}
#[derive(Clone, Debug)]
pub(super) struct PublicationOutcome {
    pub(super) notified: bool,
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(super) published: bool,
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(super) withdrawal: Option<PendingWithdrawal>,
}
impl PublicationOutcome {
    pub(super) fn strict(self) -> Result<(), String> {
        if self.notified {
            Ok(())
        } else {
            Err("Folder advertisement saved locally; notification remains pending".into())
        }
    }
}

pub(super) fn current<'a>(
    state: &'a ServiceState,
    approved: &ApprovedExport,
) -> Option<&'a PendingWithdrawal> {
    state
        .folder_stop_notifications
        .get(&resource_entity_id(&approved.resource))
        .and_then(|hosts| hosts.get(&approved.device))
        .filter(|pending| pending.matches(approved))
}

/// Called inside the same state mutation and persist/rollback as Stopped.
pub(super) fn install(
    state: &mut ServiceState,
    approved: &ApprovedExport,
    descriptor: &ExportDescriptor,
) -> Result<PendingWithdrawal, String> {
    if let Some(pending) = current(state, approved) {
        return Ok(pending.clone());
    }
    let entity = resource_entity_id(&approved.resource);
    if !state.folder_stop_notifications.contains_key(&entity)
        && state.folder_stop_notifications.len() >= MAX_ACCOUNT_RESOURCES
    {
        return Err("Folder withdrawal recovery capacity is full".into());
    }
    if state
        .folder_stop_notifications
        .get(&entity)
        .is_some_and(|hosts| {
            !hosts.contains_key(&approved.device) && hosts.len() >= MAX_ACCOUNT_DEVICES
        })
    {
        return Err("Folder withdrawal device capacity is full".into());
    }
    let pending = PendingWithdrawal {
        resource: approved.resource.clone(),
        descriptor: descriptor.clone(),
        token: hex::encode(rand::random::<[u8; 16]>()),
    };
    pending.validate()?;
    if !pending.matches(approved) {
        return Err("Original folder withdrawal changed".into());
    }
    // A later exact local Stopped publication supersedes this device's older
    // recovery marker. Its distinct token prevents an old send from clearing it.
    state
        .folder_stop_notifications
        .entry(entity)
        .or_default()
        .insert(approved.device.clone(), pending.clone());
    Ok(pending)
}

#[derive(Clone)]
struct DeliveryBinding {
    pending: PendingWithdrawal,
    groups: Vec<String>,
    audience: Vec<u8>,
    has_recipients: bool,
}
impl CenteralService {
    pub(super) fn sync_folder_withdrawal_barrier(&self) -> Result<(), String> {
        #[cfg(test)]
        if self
            .folder_withdrawal_barrier_failure
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("Folder withdrawal durability barrier failed".into());
        }
        sync_service_state_directory(&self.base_path)
            .map_err(|_| "Folder withdrawal durability barrier failed".to_string())
    }

    pub(super) fn folder_withdrawal_has_recipients(
        &self,
        state: &ServiceState,
        groups: &[String],
    ) -> bool {
        !Self::linked_device_peers(state).is_empty()
            || groups.iter().any(|id| {
                state
                    .groups
                    .iter()
                    .find(|group| group.id == *id)
                    .is_some_and(|group| {
                        !self
                            .resolve_account_transports(
                                group
                                    .members
                                    .iter()
                                    .filter(|member| member.public_key != state.local_public_key)
                                    .filter_map(|member| {
                                        decode_public_key(&member.public_key).ok()
                                    }),
                            )
                            .is_empty()
                    })
            })
    }

    /// Snapshot only the existing current account's local recovery metadata.
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(crate) async fn pending_folder_withdrawals(
        &self,
        app: &str,
    ) -> Result<Vec<PendingWithdrawal>, String> {
        let state = self.state.lock().await;
        Ok(state
            .folder_stop_notifications
            .values()
            .flat_map(BTreeMap::values)
            .filter(|pending| pending.account() == state.local_public_key && pending.app() == app)
            .cloned()
            .collect())
    }

    fn folder_withdrawal_binding(
        &self,
        state: &ServiceState,
        pending: &PendingWithdrawal,
    ) -> Result<DeliveryBinding, String> {
        pending.validate()?;
        let entity = resource_entity_id(&pending.resource);
        if state.local_public_key != pending.descriptor.host_account
            || state.current_device_id != pending.descriptor.host_device
            || state
                .folder_stop_notifications
                .get(&entity)
                .and_then(|hosts| hosts.get(&pending.descriptor.host_device))
                != Some(pending)
            || state
                .folder_advertisements
                .get(&entity)
                .and_then(|hosts| hosts.get(&pending.descriptor.host_device))
                != Some(&pending.descriptor)
        {
            return Err("Original folder withdrawal no longer owns this epoch".into());
        }
        let mut matching = state
            .resources
            .iter()
            .filter(|resource| resource.key == pending.resource);
        let resource = matching
            .next()
            .ok_or("Original withdrawal resource unavailable")?;
        if matching.next().is_some()
            || resource.public_key != pending.descriptor.resource_public_key
            || state.resource_owners.get(&entity) != Some(&pending.descriptor.host_account)
            || state.pending_resource_deletions.contains(&pending.resource)
        {
            return Err("Original withdrawal resource ownership changed".into());
        }
        let groups = state
            .groups
            .iter()
            .filter(|group| {
                group.resources.contains(&pending.resource)
                    && unique_group_member_index(group, &state.local_public_key)
                        .ok()
                        .flatten()
                        .is_some_and(|index| group.members[index].role == GroupRole::Admin)
            })
            .collect::<Vec<_>>();
        let group_targets = groups
            .iter()
            .map(|group| {
                let mut peers = self.resolve_account_transports(
                    group
                        .members
                        .iter()
                        .filter(|member| member.public_key != state.local_public_key)
                        .filter_map(|member| decode_public_key(&member.public_key).ok()),
                );
                peers.extend(Self::linked_device_peers(state));
                peers.sort_unstable();
                peers.dedup();
                (
                    group.id.as_str(),
                    peers,
                    state.group_revisions.get(&group.id),
                )
            })
            .collect::<Vec<_>>();
        // Includes authorization identities/revisions and captured transport sets;
        // not payloads or a claim that those recipients acknowledged the frame.
        let audience = serde_json::to_vec(&(
            &state.local_public_key,
            &state.current_device_id,
            &state.account_state_revision,
            &state.devices,
            resource,
            &groups,
            &group_targets,
            Self::linked_device_peers(state),
        ))
        .map_err(|_| "Folder notification audience unavailable")?;
        let has_recipients = !Self::linked_device_peers(state).is_empty()
            || group_targets.iter().any(|(_, peers, _)| !peers.is_empty());
        Ok(DeliveryBinding {
            pending: pending.clone(),
            groups: groups.iter().map(|group| group.id.clone()).collect(),
            audience,
            has_recipients,
        })
    }

    /// Capture is separate so the same production continuation can be checked
    /// against a deliberately changed owned fixture without a timing race.
    pub(super) async fn deliver_folder_withdrawal(
        &self,
        pending: &PendingWithdrawal,
    ) -> Result<(), String> {
        let binding = {
            let state = self.state.lock().await;
            self.folder_withdrawal_binding(&state, pending)?
        };
        self.deliver_captured_folder_withdrawals(vec![binding])
            .await
    }

    async fn deliver_captured_folder_withdrawals(
        &self,
        bindings: Vec<DeliveryBinding>,
    ) -> Result<(), String> {
        if bindings.is_empty() {
            return Ok(());
        }
        // Empty helper sends return Ok before encoding. They are not delivery.
        if bindings.iter().any(|binding| !binding.has_recipients) {
            return Err("Folder withdrawal has no current notification recipient".into());
        }
        let groups = bindings
            .iter()
            .flat_map(|binding| binding.groups.iter().cloned())
            .collect::<BTreeSet<_>>();
        self.broadcast_current_account_state_with_folder_status(true)
            .await?;
        for group in &groups {
            self.broadcast_group_with_folder_status(group, true).await?;
        }
        let mut state = self.state.lock().await;
        // Conservative all-or-none: a new run, owner, marker, or audience keeps
        // the whole captured batch pending. No late send can erase a successor.
        for binding in &bindings {
            let current = self.folder_withdrawal_binding(&state, &binding.pending)?;
            if current.audience != binding.audience {
                return Err("Folder notification audience changed during delivery".into());
            }
        }
        let previous = state.folder_stop_notifications.clone();
        for binding in &bindings {
            let entity = resource_entity_id(&binding.pending.resource);
            if let Some(hosts) = state.folder_stop_notifications.get_mut(&entity) {
                hosts.remove(&binding.pending.descriptor.host_device);
                if hosts.is_empty() {
                    state.folder_stop_notifications.remove(&entity);
                }
            }
        }
        if self.persist(&state).is_err() {
            state.folder_stop_notifications = previous;
            return Err(
                "Folder notification was sent; recovery marker retirement could not be saved"
                    .into(),
            );
        }
        // A failed post-rename barrier must not restore stale memory. The
        // committed state is authoritative; crash recovery may conservatively
        // restore an already-sent marker, never an unperformed remote ACK.
        if let Err(error) = sync_service_state_directory(&self.base_path) {
            tracing::warn!(%error, "sent folder withdrawal marker retirement committed; directory durability remains uncertain");
        }
        Ok(())
    }

    /// One coalesced batch in an existing bounded replay owner, using the
    /// original service rather than its target-only clone. No timer/new task.
    pub(super) async fn retry_pending_folder_withdrawals(&self) {
        let bindings = {
            let state = self.state.lock().await;
            state
                .folder_stop_notifications
                .values()
                .flat_map(BTreeMap::values)
                .filter(|pending| {
                    pending.account() == state.local_public_key
                        && pending.descriptor.host_device == state.current_device_id
                })
                .filter_map(|pending| self.folder_withdrawal_binding(&state, pending).ok())
                .filter(|binding| binding.has_recipients)
                .collect::<Vec<_>>()
        };
        if let Err(error) = self.deliver_captured_folder_withdrawals(bindings).await {
            tracing::debug!(%error, "folder withdrawal notification batch remains pending");
        }
    }
}

#[cfg(all(test, target_os = "linux", feature = "desktop"))]
#[path = "folder_stop_notification_tests.rs"]
mod tests;
