//! Group management — shared manifests with entry membership.

use crate::core::{EntryId, GroupId};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EntryShare {
    pub entry_id: EntryId,
    pub access: AccessMode,
}

/// A group visible to the user.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GroupInfo {
    pub id: GroupId,
    pub name: String,
    pub members: HashSet<EntryId>,
    /// Hex discovery keys of entries shared in this group.
    pub entry_ids: Vec<EntryId>,
    #[serde(default)]
    pub shares: Vec<EntryShare>,
}

impl GroupInfo {
    pub fn with_id(name: &str, id: GroupId) -> Self {
        Self {
            id,
            name: name.to_string(),
            members: HashSet::new(),
            entry_ids: Vec::new(),
            shares: Vec::new(),
        }
    }

    pub fn add_member_hex(&mut self, public_key: &str) -> Result<(), String> {
        self.members.insert(EntryId(decode_key(public_key)?));
        Ok(())
    }

    pub fn share_entry_hex(&mut self, entry_id: &str, access: AccessMode) -> Result<(), String> {
        let entry_id = EntryId(decode_key(entry_id)?);
        if !self.entry_ids.contains(&entry_id) {
            self.entry_ids.push(entry_id);
        }
        if let Some(share) = self
            .shares
            .iter_mut()
            .find(|share| share.entry_id == entry_id)
        {
            share.access = access;
        } else {
            self.shares.push(EntryShare { entry_id, access });
        }
        Ok(())
    }
}

fn decode_key(value: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(value.trim()).map_err(|e| format!("key must be hexadecimal: {e}"))?;
    bytes
        .try_into()
        .map_err(|_| "key must contain exactly 32 bytes".into())
}
