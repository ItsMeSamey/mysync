use serde::{Deserialize, Serialize};

/// The Hyperblobs identifier stored in each Hyperdrive metadata entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobId {
    pub block_offset: u64,
    pub byte_offset: u64,
    pub block_length: u64,
    pub byte_length: u64,
    /// Present and true for Hyperblobs block-map/dedup entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_map: Option<bool>,
}

impl BlobId {
    pub fn is_block_map(&self) -> bool {
        self.block_map == Some(true)
    }
}

/// JSON value encoded in the `files\0` Hyperbee sub-database.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileValue {
    pub executable: bool,
    pub linkname: Option<String>,
    pub blob: Option<BlobId>,
    pub metadata: Option<serde_json::Value>,
}

impl FileValue {
    pub fn file(blob: BlobId, executable: bool, metadata: Option<serde_json::Value>) -> Self {
        Self {
            executable,
            linkname: None,
            blob: Some(blob),
            metadata,
        }
    }

    pub fn symlink(linkname: String, metadata: Option<serde_json::Value>) -> Self {
        Self {
            executable: false,
            linkname: Some(linkname),
            blob: None,
            metadata,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub seq: u64,
    pub key: String,
    pub value: FileValue,
}

#[derive(Clone, Debug, Default)]
pub struct PutOptions {
    pub executable: bool,
    pub metadata: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug)]
pub struct ListOptions {
    pub recursive: bool,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self { recursive: true }
    }
}
