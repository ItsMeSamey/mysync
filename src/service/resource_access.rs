//! Current local-account capability for one exact application resource identity.
use super::*;
use centeral_sdk::protocol::{ResourceAccessGrant, ResourceAccessRecord};

impl CenteralService {
    pub(super) async fn get_resource_access(
        &self,
        app_id: &str,
        resource_id: String,
        expected_public_key: String,
    ) -> Response {
        if !validate_app_id(app_id) || !validate_resource_id(&resource_id) {
            return rejected("resource_id", "invalid application resource identity");
        }
        let state = self.state.lock().await;
        let Some(resource) = state.resources.iter().find(|resource| {
            resource.key.app_id == app_id && resource.key.resource_id == resource_id
        }) else {
            return rejected(
                "not_found",
                "application resource is not registered or shared",
            );
        };
        if resource.kind==ResourceKind::OwnedOperationFeed {
            return rejected("resource_scope","dedicated owned operation route required");
        }
        if state.pending_resource_deletions.contains(&resource.key) {
            return rejected("not_found", "application resource is awaiting deletion");
        }
        if resource.public_key != expected_public_key {
            return rejected(
                "resource_changed",
                "resource identity changed; review it again",
            );
        }
        Response::ResourceAccess(current_access(&state, resource))
    }
}

#[cfg(test)]
#[path = "resource_access_tests.rs"]
mod tests;

/// The existing effective permission calculation, shared by internal dispatch.
pub(super) fn current_access(
    state: &ServiceState,
    resource: &ResourceRecord,
) -> ResourceAccessRecord {
    if resource.kind==ResourceKind::OwnedOperationFeed{
        return ResourceAccessRecord{key:resource.key.clone(),public_key:resource.public_key.clone(),can_read:false,can_write:false,grants:Vec::new()};
    }
    if account_only_resource(resource) {
        let local = scoped_local_owner(state, resource);
        return ResourceAccessRecord {
            key: resource.key.clone(), public_key: resource.public_key.clone(),
            can_read: local, can_write: local,
            grants: if local { vec![ResourceAccessGrant::LocalOwner { can_write: true }] } else { Vec::new() },
        };
    }
    let owner = state
        .resource_owners
        .get(&resource_entity_id(&resource.key));
    let mut shared = false;
    let mut grants = Vec::new();
    let mut shared_read = false;
    let mut shared_write = false;
    for group in &state.groups {
        if !group.resources.contains(&resource.key) {
            continue;
        }
        shared = true;
        if let Some(index) = unique_group_member_index(group, &state.local_public_key)
            .ok()
            .flatten()
        {
            let role = group.members[index].role;
            shared_read = true;
            shared_write |= role.can_write();
            grants.push(ResourceAccessGrant::Group {
                group_id: group.id.clone(),
                role,
            });
        }
    }
    let explicit_owner = owner.is_some_and(|owner| owner == &state.local_public_key);
    let legacy_local = owner.is_none() && !shared;
    let local_write = (explicit_owner || legacy_local) && !shared;
    if explicit_owner {
        grants.push(ResourceAccessGrant::LocalOwner {
            can_write: local_write,
        });
    } else if legacy_local {
        grants.push(ResourceAccessGrant::LegacyLocal);
    }
    ResourceAccessRecord {
        key: resource.key.clone(),
        public_key: resource.public_key.clone(),
        can_read: explicit_owner || legacy_local || shared_read,
        can_write: local_write || shared_write,
        grants,
    }
}
