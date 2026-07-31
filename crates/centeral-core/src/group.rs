use crate::acl::{Capability, Grant, Resource};
use crate::identity::Identity;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    Admin,
    Member,
    Spectator,
}

/// Portable group policy used to turn user-friendly membership into signed grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupPolicy {
    pub id: [u8; 32],
    pub name: String,
    pub owner: [u8; 32],
    pub members: BTreeMap<[u8; 32], MemberRole>,
    pub resources: BTreeSet<Resource>,
}

impl GroupPolicy {
    pub fn new(name: impl Into<String>, owner: [u8; 32]) -> Result<Self> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(Error::InvalidInput("group name cannot be empty".into()));
        }
        Ok(Self {
            id: rand::random(),
            name,
            owner,
            members: BTreeMap::new(),
            resources: BTreeSet::new(),
        })
    }

    pub fn can_admin(&self, subject: &[u8; 32]) -> bool {
        subject == &self.owner || self.members.get(subject) == Some(&MemberRole::Admin)
    }

    pub fn add_member(
        &mut self,
        actor: &[u8; 32],
        member: [u8; 32],
        role: MemberRole,
    ) -> Result<()> {
        if !self.can_admin(actor) {
            return Err(Error::PermissionDenied(
                "only the owner or a group admin can add members".into(),
            ));
        }
        self.members.insert(member, role);
        Ok(())
    }

    pub fn share(&mut self, actor: &[u8; 32], resource: Resource) -> Result<()> {
        if !self.can_admin(actor) {
            return Err(Error::PermissionDenied(
                "only the owner or a group admin can share resources".into(),
            ));
        }
        self.resources.insert(resource);
        Ok(())
    }

    /// Issues one signed capability per member/resource pair. Applications can
    /// persist these grants in a group manifest Hypercore.
    pub fn grants(
        &self,
        issuer: &Identity,
        not_before_ms: u64,
        expires_at_ms: Option<u64>,
    ) -> Result<Vec<Grant>> {
        if issuer.public_key() != self.owner {
            return Err(Error::PermissionDenied(
                "the group owner must sign generated grants".into(),
            ));
        }
        let mut grants = Vec::with_capacity(self.members.len() * self.resources.len());
        for (member, role) in &self.members {
            for resource in &self.resources {
                let capabilities = [match role {
                    MemberRole::Admin => Capability::Admin,
                    MemberRole::Member => Capability::Write,
                    MemberRole::Spectator => Capability::Read,
                }];
                grants.push(Grant::issue(
                    issuer,
                    *member,
                    resource.clone(),
                    capabilities,
                    not_before_ms,
                    expires_at_ms,
                )?);
            }
        }
        Ok(grants)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outsider_cannot_change_group_policy() {
        let owner = Identity::from_seed([1; 32]);
        let mut group = GroupPolicy::new("family", owner.public_key()).unwrap();
        assert!(
            group
                .add_member(&[9; 32], [2; 32], MemberRole::Member)
                .is_err()
        );
    }

    #[test]
    fn read_write_policy_generates_verifiable_write_grant() {
        let owner = Identity::from_seed([1; 32]);
        let member = [2; 32];
        let mut group = GroupPolicy::new("team", owner.public_key()).unwrap();
        group
            .add_member(&owner.public_key(), member, MemberRole::Member)
            .unwrap();
        group
            .share(&owner.public_key(), Resource::Kv("config".into()))
            .unwrap();
        let grants = group.grants(&owner, 0, None).unwrap();
        assert_eq!(grants.len(), 1);
        grants[0].verify().unwrap();
        assert!(grants[0].allows(Capability::Write, 1));
    }

    #[test]
    fn admins_receive_admin_capability() {
        let owner = Identity::from_seed([1; 32]);
        let member = [2; 32];
        let mut group = GroupPolicy::new("team", owner.public_key()).unwrap();
        group
            .add_member(&owner.public_key(), member, MemberRole::Admin)
            .unwrap();
        group
            .share(&owner.public_key(), Resource::Files("photos".into()))
            .unwrap();
        let grant = group.grants(&owner, 0, None).unwrap().remove(0);
        assert!(grant.allows(Capability::Admin, 1));
        assert!(grant.allows(Capability::Read, 1));
    }

    #[test]
    fn spectators_receive_read_only_capability() {
        let owner = Identity::from_seed([1; 32]);
        let member = [2; 32];
        let mut group = GroupPolicy::new("team", owner.public_key()).unwrap();
        group
            .add_member(&owner.public_key(), member, MemberRole::Spectator)
            .unwrap();
        group
            .share(&owner.public_key(), Resource::Files("photos".into()))
            .unwrap();
        let grant = group.grants(&owner, 0, None).unwrap().remove(0);
        assert!(grant.allows(Capability::Read, 1));
        assert!(!grant.allows(Capability::Write, 1));
    }
}
