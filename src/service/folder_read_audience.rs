//! Read-only projection of the actual resource audience. The retained review,
//! not a serialized projection supplied by a caller, authorizes later Start.
use super::folder_read::ApprovedExport;
use super::{ConnectionStatus, GroupRecord, ResourceKey, ServiceState, unique_group_member_index};

pub use centeral_sdk::live_folder_policy::FolderPolicyAccount as FolderAudienceAccount;
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FolderAudienceDevice {
    pub id: String,
    pub name: String,
}
/// Known linked devices and full resource groups, with only currently connected
/// remote accounts listed separately. Remote devices are not exhaustively known.
/// Starting adds no grant; the export remains read-only for group writers too.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FolderAudience {
    pub account: String,
    pub resource: ResourceKey,
    pub public_key: String,
    pub linked_devices: Vec<FolderAudienceDevice>,
    pub groups: Vec<GroupRecord>,
    pub connected_accounts: Vec<String>,
    /// Names/status and policy are drawn from the same original state snapshot.
    pub accounts: Vec<FolderAudienceAccount>,
    pub policy: Option<centeral_sdk::live_folder_policy::FolderPolicyState>,
    /// False during opening or when only a retained cleanup projection is available.
    pub policy_current: bool,
    /// A Review projects what its exact Start will enforce; it is not published authority.
    pub policy_prospective: bool,
}

pub(super) fn capture(state: &ServiceState, approved: &ApprovedExport) -> FolderAudience {
    let mut linked_devices = state
        .devices
        .iter()
        .filter(|device| !device.revoked && device.id != approved.device)
        .map(|device| FolderAudienceDevice {
            id: device.id.clone(),
            name: device.name.clone(),
        })
        .collect::<Vec<_>>();
    linked_devices.sort_by(|a, b| a.id.cmp(&b.id));
    let mut groups = state
        .groups
        .iter()
        .filter(|group| {
            group.resources.contains(&approved.resource)
                && unique_group_member_index(group, &approved.account)
                    .ok()
                    .flatten()
                    .is_some()
        })
        .cloned()
        .collect::<Vec<_>>();
    groups.sort_by(|a, b| a.id.cmp(&b.id));
    for group in &mut groups {
        group
            .members
            .sort_by(|a, b| a.public_key.cmp(&b.public_key));
        group
            .resources
            .sort_by(|a, b| (&a.app_id, &a.resource_id).cmp(&(&b.app_id, &b.resource_id)));
    }
    let mut connected_accounts = state
        .people
        .iter()
        .filter(|person| {
            person.status == ConnectionStatus::Connected
                && groups.iter().any(|group| {
                    unique_group_member_index(group, &person.public_key)
                        .ok()
                        .flatten()
                        .is_some()
                })
        })
        .map(|person| person.public_key.clone())
        .collect::<Vec<_>>();
    connected_accounts.sort();
    connected_accounts.dedup();
    let mut known = std::collections::BTreeSet::from([approved.account.clone()]);
    known.extend(
        groups
            .iter()
            .flat_map(|group| group.members.iter().map(|member| member.public_key.clone())),
    );
    let accounts = known
        .into_iter()
        .map(|account| {
            let record = state
                .people
                .iter()
                .find(|record| record.public_key == account);
            FolderAudienceAccount {
                is_local: account == approved.account,
                account,
                display_name: record.and_then(|record| record.display_name.clone()),
                status: record.map(|record| record.status),
            }
        })
        .collect();
    FolderAudience {
        account: approved.account.clone(),
        resource: approved.resource.clone(),
        public_key: approved.public_key.clone(),
        linked_devices,
        groups,
        connected_accounts,
        accounts,
        policy: None,
        policy_current: false,
        policy_prospective: false,
    }
}

pub(super) fn confirm(
    state: &ServiceState,
    approved: &ApprovedExport,
    reviewed: &FolderAudience,
) -> Result<(), String> {
    let mut resource_review = reviewed.clone();
    resource_review.policy = None;
    resource_review.policy_current = false;
    resource_review.policy_prospective = false;
    if state.local_public_key != approved.account || capture(state, approved) != resource_review {
        return Err(
            "Shared folder access changed; review the current resource permissions again".into(),
        );
    }
    Ok(())
}
