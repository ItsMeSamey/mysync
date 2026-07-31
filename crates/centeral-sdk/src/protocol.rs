use serde::{Deserialize, Serialize};

pub const IPC_VERSION: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Kv,
    Database,
    Files,
    Tunnel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryRegistration {
    /// Stable namespace such as `general.calendar` or `fs.photos`.
    pub namespace: String,
    pub display_name: String,
    pub kind: EntryKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryRecord {
    pub namespace: String,
    pub display_name: String,
    pub kind: EntryKind,
    pub public_key: String,
    pub owner_app: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRecord {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    pub shares: Vec<EntryShare>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryShare {
    pub namespace: String,
    pub access: AccessMode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
    Ping,
    RegisterEntry(EntryRegistration),
    ListEntries,
    CreateGroup {
        name: String,
    },
    ListGroups,
    AddGroupMember {
        group_id: String,
        public_key: String,
    },
    ShareEntry {
        group_id: String,
        namespace: String,
        access: AccessMode,
    },
    KvPut {
        namespace: String,
        key: String,
        value: Vec<u8>,
    },
    KvGet {
        namespace: String,
        key: String,
    },
    KvDelete {
        namespace: String,
        key: String,
    },
    FilePut {
        namespace: String,
        path: String,
        bytes: Vec<u8>,
    },
    FileGet {
        namespace: String,
        path: String,
    },
    FileDelete {
        namespace: String,
        path: String,
    },
    Notify {
        title: String,
        body: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", content = "data", rename_all = "snake_case")]
pub enum Response {
    Pong,
    Entry(EntryRecord),
    Entries(Vec<EntryRecord>),
    Group(GroupRecord),
    Groups(Vec<GroupRecord>),
    Value(Option<Vec<u8>>),
    Applied,
    Error { code: String, message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Envelope {
    pub version: u16,
    pub token: String,
    pub app_id: String,
    pub request: Request,
}

pub fn validate_app_id(value: &str) -> bool {
    validate_namespace(value)
}

pub fn validate_namespace(value: &str) -> bool {
    if value.len() < 3 || value.len() > 128 || !value.contains('.') {
        return false;
    }
    value.split('.').all(|segment| {
        !segment.is_empty()
            && segment.len() <= 63
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && !segment.starts_with('-')
            && !segment.ends_with('-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stable_app_namespaces() {
        assert!(validate_namespace("general.calendar"));
        assert!(validate_namespace("fs.family-photos"));
        assert!(!validate_namespace("Calendar"));
        assert!(!validate_namespace("single"));
        assert!(!validate_namespace("fs..photos"));
    }
}
