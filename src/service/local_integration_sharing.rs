//! A reviewed group revision authorizes one exact bundle action, not a group lifetime.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalSharingAction {
    Share,
    Unshare,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSharingApproval {
    pub group_id: String,
    pub expected_group_revision: String,
    pub action: LocalSharingAction,
    pub resources: Vec<ExpectedResourceIdentity>,
}
fn review_required() -> Box<Response> {
    Box::new(rejected(
        "local_integration_review_required",
        "This exact sharing change needs a current review and approval",
    ))
}
fn resource_set(resources: &[ExpectedResourceIdentity]) -> Option<BTreeSet<(&str, &str)>> {
    if resources.is_empty() || resources.len() > MAX_GROUP_RESOURCES {
        return None;
    }
    let mut ids = BTreeSet::new();
    let mut result = BTreeSet::new();
    for resource in resources {
        if !validate_resource_id(&resource.resource_id)
            || !hex(&resource.expected_public_key, 64)
            || !ids.insert(resource.resource_id.as_str())
        {
            return None;
        }
        result.insert((
            resource.resource_id.as_str(),
            resource.expected_public_key.as_str(),
        ));
    }
    Some(result)
}
pub(super) fn validate(policy: &LocalIntegrationPolicy) -> Result<(), Box<Response>> {
    if policy.schema_version < 3 && !policy.sharing_approvals.is_empty() {
        return Err(boxed_denied("Sharing approvals require policy schema 3"));
    }
    let mut total = 0usize;
    let mut unique = BTreeSet::new();
    for approval in &policy.sharing_approvals {
        total = total
            .checked_add(approval.resources.len())
            .ok_or_else(review_required)?;
        if total > MAX_GROUP_RESOURCES
            || !validate_resource_id(&approval.group_id)
            || approval.expected_group_revision.is_empty()
            || approval.expected_group_revision.len() > MAX_REVISION_BYTES
        {
            return Err(review_required());
        }
        let resources = resource_set(&approval.resources).ok_or_else(review_required)?;
        let action = matches!(approval.action, LocalSharingAction::Share);
        if !unique.insert((
            &approval.group_id,
            &approval.expected_group_revision,
            action,
            resources,
        )) {
            return Err(boxed_denied("Duplicate exact sharing approval"));
        }
    }
    Ok(())
}
fn approved_bundle(
    policy: &LocalIntegrationPolicy,
    group_id: &str,
    revision: &str,
    resources: &[ExpectedResourceIdentity],
    shared: bool,
) -> bool {
    let Some(resources) = resource_set(resources) else {
        return false;
    };
    policy.sharing_approvals.iter().any(|approval| {
        approval.group_id == group_id
            && approval.expected_group_revision == revision
            && matches!(approval.action, LocalSharingAction::Share) == shared
            && resource_set(&approval.resources).as_ref() == Some(&resources)
    })
}
// A classification match does not authorize storage. The same approval is checked
// again under the handler's actual State lock, including revocation and CAS inputs.
pub(super) fn classify(
    policy: &LocalIntegrationPolicy,
    request: &Request,
) -> Option<Result<(), Box<Response>>> {
    let allowed = match request {
        Request::GetGroupAccessSnapshot { group_id } => policy
            .sharing_approvals
            .iter()
            .any(|a| a.group_id == *group_id),
        Request::ShareResourcesIfCurrent {
            group_id,
            expected_group_revision,
            resources,
        } => approved_bundle(policy, group_id, expected_group_revision, resources, true),
        Request::UnshareResourcesIfCurrent {
            group_id,
            expected_group_revision,
            resources,
        } => approved_bundle(policy, group_id, expected_group_revision, resources, false),
        _ => return None,
    };
    if !allowed && policy.scopes.contains(&LocalIntegrationScope::GroupAdmin) {
        return None;
    }
    Some(if allowed {
        Ok(())
    } else {
        Err(review_required())
    })
}
fn owner<'a>(
    service: &'a CenteralService,
    state: &ServiceState,
) -> Result<Option<&'a Owner>, Box<Response>> {
    if service.local_package_principal.is_none() && service.local_package_owner.is_none() {
        return Ok(None);
    }
    let owner = service
        .local_package_owner
        .as_deref()
        .ok_or_else(review_required)?;
    if !owner.open.load(Ordering::Acquire)
        || state.local_public_key != owner.policy.account_id
        || service.local_package_principal.as_ref() != Some(&owner.policy.principal())
    {
        return Err(review_required());
    }
    Ok(Some(owner))
}
fn current_revision<'a>(state: &'a ServiceState, group_id: &str) -> Result<&'a str, Box<Response>> {
    if state.group_tombstones.contains_key(group_id)
        || !state.groups.iter().any(|g| g.id == group_id)
    {
        return Err(review_required());
    }
    state
        .group_revisions
        .get(group_id)
        .filter(|r| !r.is_empty())
        .map(String::as_str)
        .ok_or_else(review_required)
}
pub(in crate::service) fn check_snapshot(
    service: &CenteralService,
    state: &ServiceState,
    group_id: &str,
) -> Result<(), Box<Response>> {
    let Some(owner) = owner(service, state)? else {
        return Ok(());
    };
    if owner
        .policy
        .scopes
        .contains(&LocalIntegrationScope::GroupAdmin)
    {
        return Ok(());
    }
    let revision = current_revision(state, group_id)?;
    if owner
        .policy
        .sharing_approvals
        .iter()
        .any(|a| a.group_id == group_id && a.expected_group_revision == revision)
    {
        Ok(())
    } else {
        Err(review_required())
    }
}
pub(in crate::service) fn check_bundle(
    service: &CenteralService,
    state: &ServiceState,
    app_id: &str,
    group_id: &str,
    revision: &str,
    resources: &[ExpectedResourceIdentity],
    shared: bool,
) -> Result<(), Box<Response>> {
    let Some(owner) = owner(service, state)? else {
        return Ok(());
    };
    if owner.policy.package_name != app_id {
        return Err(review_required());
    }
    // Existing broad authority is additive, but GroupAdmin alone never supplies
    // the resource sharing grant required by its legacy classification path.
    if owner
        .policy
        .scopes
        .contains(&LocalIntegrationScope::GroupAdmin)
        && resources.iter().all(|expected| {
            resource_grant(&owner.policy, &expected.resource_id, Access::Share)
                .is_ok_and(|grant| grant.expected_public_key == expected.expected_public_key)
        })
    {
        return Ok(());
    }
    if current_revision(state, group_id)? != revision
        || !approved_bundle(&owner.policy, group_id, revision, resources, shared)
        || resources.iter().any(|expected| {
            !state.resources.iter().any(|actual| {
                actual.key.app_id == app_id
                    && actual.key.resource_id == expected.resource_id
                    && actual.public_key == expected.expected_public_key
            })
        })
    {
        return Err(review_required());
    }
    Ok(())
}
