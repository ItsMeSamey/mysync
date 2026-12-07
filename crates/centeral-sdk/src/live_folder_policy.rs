//! Original-host folder policy. Version 1 describes requested rights but supports
//! reads only; it does not authorize native mutation, Sync or Provider FilePut.
use crate::{Error, Result, protocol::ResourceKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const MAX_GRANTS: usize = 128;
pub const MAX_AUDIENCE: usize = 1024;
fn invalid() -> Error {
    Error::Protocol("invalid folder policy".into())
}
fn key(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRights {
    pub read: bool,
    pub write: bool,
}
impl FolderRights {
    pub fn validate(self) -> Result<()> {
        if self.write && !self.read {
            Err(invalid())
        } else {
            Ok(())
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FolderPrincipal {
    Account { account: String },
    Group { group_id: String },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderGrant {
    pub principal: FolderPrincipal,
    pub rights: FolderRights,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicy {
    pub version: u32,
    pub ceiling: FolderRights,
    pub grants: Vec<FolderGrant>,
}
impl FolderPolicy {
    pub fn validate(&self) -> Result<()> {
        if self.version != 1 || self.grants.len() > MAX_GRANTS {
            return Err(invalid());
        }
        self.ceiling.validate()?;
        let mut seen = BTreeSet::new();
        for grant in &self.grants {
            grant.rights.validate()?;
            match &grant.principal {
                FolderPrincipal::Account { account } if !key(account) => return Err(invalid()),
                FolderPrincipal::Group { group_id } => crate::live_folder::validate_id(group_id)?,
                _ => {}
            }
            if !seen.insert(&grant.principal) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicyTarget {
    pub provider_instance: String,
    pub export_id: String,
    pub export_revision: u64,
}
impl FolderPolicyTarget {
    pub fn validate(&self) -> Result<()> {
        crate::live_folder::validate_id(&self.provider_instance)?;
        crate::live_folder::validate_id(&self.export_id)?;
        if self.export_revision == 0 {
            return Err(invalid());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicyScope {
    pub target: FolderPolicyTarget,
    pub account: String,
    pub device: String,
    pub resource: ResourceKey,
    pub public_key: String,
    pub root_binding: String,
}
impl FolderPolicyScope {
    pub fn validate(&self) -> Result<()> {
        self.target.validate()?;
        if [
            &self.account,
            &self.device,
            &self.public_key,
            &self.root_binding,
        ]
        .iter()
        .any(|v| !key(v))
            || !crate::protocol::validate_app_id(&self.resource.app_id)
            || !crate::protocol::validate_resource_id(&self.resource.resource_id)
        {
            return Err(invalid());
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderPolicyMode {
    LegacyReadOnly,
    Explicit,
    LifecycleChanged,
    Retired,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicyAccount {
    pub account: String,
    pub display_name: Option<String>,
    pub status: Option<crate::protocol::ConnectionStatus>,
    pub is_local: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderEffectiveRights {
    pub account: String,
    pub resource_rights: FolderRights,
    pub sources: Vec<FolderGrant>,
    pub requested: FolderRights,
    pub effective: FolderRights,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicyState {
    pub scope: FolderPolicyScope,
    pub revision: u64,
    pub mode: FolderPolicyMode,
    pub policy: Option<FolderPolicy>,
    pub write_supported: bool,
    /// Known audience accounts, not an exhaustive remote-device inventory.
    pub audience: Vec<FolderEffectiveRights>,
    pub accounts: Vec<FolderPolicyAccount>,
    pub groups: Vec<crate::protocol::GroupRecord>,
}
impl FolderPolicyState {
    pub fn validate(&self) -> Result<()> {
        self.scope.validate()?;
        validate_accounts(&self.scope.account, &self.audience, &self.accounts)?;
        validate_groups(&self.scope.resource, &self.groups)?;
        if self.write_supported || self.audience.len() > MAX_AUDIENCE {
            return Err(invalid());
        }
        if let Some(policy) = &self.policy {
            policy.validate()?;
        }
        validate_audience(
            &self.audience,
            self.policy.as_ref(),
            matches!(
                self.mode,
                FolderPolicyMode::LegacyReadOnly | FolderPolicyMode::Explicit
            ),
        )?;
        if (self.mode == FolderPolicyMode::LegacyReadOnly
            && (self.revision != 0 || self.policy.is_some()))
            || (matches!(
                self.mode,
                FolderPolicyMode::Explicit | FolderPolicyMode::Retired
            ) && (self.revision == 0 || self.policy.is_none()))
        {
            return Err(invalid());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicyPreviewRequest {
    pub target: FolderPolicyTarget,
    pub policy: FolderPolicy,
}
impl FolderPolicyPreviewRequest {
    pub fn validate(&self) -> Result<()> {
        self.target.validate()?;
        self.policy.validate()
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicyUpdate {
    pub scope: FolderPolicyScope,
    pub expected_revision: u64,
    pub audience_fingerprint: String,
    pub policy: FolderPolicy,
}
impl FolderPolicyUpdate {
    pub fn validate(&self) -> Result<()> {
        self.scope.validate()?;
        self.policy.validate()?;
        if !key(&self.audience_fingerprint) {
            return Err(invalid());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderPolicyPreview {
    pub update: FolderPolicyUpdate,
    pub audience: Vec<FolderEffectiveRights>,
    pub accounts: Vec<FolderPolicyAccount>,
    pub groups: Vec<crate::protocol::GroupRecord>,
    pub write_supported: bool,
}
impl FolderPolicyPreview {
    pub fn validate(&self) -> Result<()> {
        self.update.validate()?;
        validate_accounts(&self.update.scope.account, &self.audience, &self.accounts)?;
        validate_groups(&self.update.scope.resource, &self.groups)?;
        if self.write_supported {
            return Err(invalid());
        }
        validate_audience(&self.audience, Some(&self.update.policy), true)
    }
}

fn validate_groups(resource: &ResourceKey, groups: &[crate::protocol::GroupRecord]) -> Result<()> {
    let mut ids = BTreeSet::new();
    if groups.len() > MAX_AUDIENCE
        || groups
            .iter()
            .any(|group| !group.resources.contains(resource) || !ids.insert(&group.id))
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_accounts(
    owner: &str,
    audience: &[FolderEffectiveRights],
    accounts: &[FolderPolicyAccount],
) -> Result<()> {
    let expected: BTreeSet<_> = audience.iter().map(|row| row.account.as_str()).collect();
    let actual: BTreeSet<_> = accounts.iter().map(|row| row.account.as_str()).collect();
    if accounts.len() > MAX_AUDIENCE
        || actual.len() != accounts.len()
        || actual != expected
        || accounts.iter().any(|row| {
            row.is_local != (row.account == owner)
                || row
                    .display_name
                    .as_ref()
                    .is_some_and(|name| name.len() > 4096)
        })
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_audience(
    audience: &[FolderEffectiveRights],
    policy: Option<&FolderPolicy>,
    available: bool,
) -> Result<()> {
    if audience.len() > MAX_AUDIENCE {
        return Err(invalid());
    }
    let mut accounts = BTreeSet::new();
    for row in audience {
        let requested = match policy {
            Some(policy) => {
                if row
                    .sources
                    .iter()
                    .any(|source| !policy.grants.contains(source))
                {
                    return Err(invalid());
                }
                FolderRights {
                    read: policy.ceiling.read
                        && row.sources.iter().any(|source| source.rights.read),
                    write: policy.ceiling.write
                        && row.sources.iter().any(|source| source.rights.write),
                }
            }
            None => {
                if !row.sources.is_empty() {
                    return Err(invalid());
                }
                FolderRights {
                    read: true,
                    write: false,
                }
            }
        };
        if row.requested != requested
            || row.effective
                != (FolderRights {
                    read: available && requested.read && row.resource_rights.read,
                    write: false,
                })
        {
            return Err(invalid());
        }
        row.resource_rights.validate()?;
        row.requested.validate()?;
        row.effective.validate()?;
        if !key(&row.account)
            || !accounts.insert(&row.account)
            || row.effective.write
            || row.sources.len() > MAX_GRANTS
            || (row.effective.read && (!row.requested.read || !row.resource_rights.read))
        {
            return Err(invalid());
        }
        FolderPolicy {
            version: 1,
            ceiling: FolderRights {
                read: true,
                write: true,
            },
            grants: row.sources.clone(),
        }
        .validate()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_format_rejects_write_only_duplicates_unknown_fields_and_invalid_lifecycle() {
        let mut policy = FolderPolicy {
            version: 1,
            ceiling: FolderRights {
                read: true,
                write: true,
            },
            grants: vec![FolderGrant {
                principal: FolderPrincipal::Account {
                    account: "a".repeat(64),
                },
                rights: FolderRights {
                    read: true,
                    write: false,
                },
            }],
        };
        policy.validate().unwrap();
        policy.grants.push(policy.grants[0].clone());
        assert!(policy.validate().is_err());
        policy.grants.pop();
        policy.ceiling.read = false;
        assert!(policy.validate().is_err());
        policy.ceiling.read = true;
        let scope = FolderPolicyScope {
            target: FolderPolicyTarget {
                provider_instance: "original-provider".into(),
                export_id: "folder".into(),
                export_revision: 1,
            },
            account: "a".repeat(64),
            device: "b".repeat(64),
            resource: ResourceKey {
                app_id: "owned.folder".into(),
                resource_id: "root".into(),
            },
            public_key: "c".repeat(64),
            root_binding: "d".repeat(64),
        };
        let row = FolderEffectiveRights {
            account: "a".repeat(64),
            resource_rights: FolderRights {
                read: true,
                write: true,
            },
            sources: policy.grants.clone(),
            requested: FolderRights {
                read: true,
                write: false,
            },
            effective: FolderRights {
                read: true,
                write: false,
            },
        };
        let mut state = FolderPolicyState {
            scope,
            revision: 1,
            mode: FolderPolicyMode::Explicit,
            policy: Some(policy.clone()),
            write_supported: false,
            audience: vec![row],
            accounts: vec![FolderPolicyAccount {
                account: "a".repeat(64),
                display_name: None,
                status: None,
                is_local: true,
            }],
            groups: vec![],
        };
        assert!(state.validate().is_ok());
        state.mode = FolderPolicyMode::Retired;
        assert!(state.validate().is_err());
        state.audience[0].effective.read = false;
        assert!(state.validate().is_ok());
        state.mode = FolderPolicyMode::LifecycleChanged;
        state.audience[0].effective.read = true;
        assert!(state.validate().is_err());
        state.mode = FolderPolicyMode::Explicit;
        state.policy.as_mut().unwrap().ceiling = FolderRights::default();
        assert!(state.validate().is_err());
        state.audience[0].requested = FolderRights::default();
        state.audience[0].effective = FolderRights::default();
        assert!(state.validate().is_ok());
        let mut value = serde_json::to_value(&policy).unwrap();
        value["path"] = "/ambient".into();
        assert!(serde_json::from_value::<FolderPolicy>(value).is_err());
        assert!(
            FolderPolicyTarget {
                provider_instance: "original".into(),
                export_id: "folder".into(),
                export_revision: 0
            }
            .validate()
            .is_err()
        );
    }
}
