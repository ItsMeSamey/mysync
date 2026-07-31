//! Entry management — hypercore-backed app-specific databases.

use crate::core::EntryMeta;

/// An entry visible to the user.
pub struct EntryInfo {
    pub meta: EntryMeta,
}

impl From<EntryMeta> for EntryInfo {
    fn from(meta: EntryMeta) -> Self {
        Self { meta }
    }
}
