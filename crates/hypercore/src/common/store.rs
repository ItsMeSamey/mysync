use std::ops::Deref;
use std::sync::Arc;

/// The types of stores that can be created.
#[derive(Debug, Clone, PartialEq)]
pub enum Store {
    /// Tree
    Tree,
    /// Data (block store)
    Data,
    /// Bitfield
    Bitfield,
    /// Oplog
    Oplog,
    /// External oplog headers used when a header exceeds the 4096-byte inline page.
    Header,
    /// Mark-and-sweep block marks
    Mark,
    /// Persistent Hypercore group registration.
    Group,
}

impl std::fmt::Display for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Store::Tree => write!(f, "tree"),
            Store::Data => write!(f, "data"),
            Store::Bitfield => write!(f, "bitfield"),
            Store::Oplog => write!(f, "oplog"),
            Store::Header => write!(f, "header"),
            Store::Mark => write!(f, "mark"),
            Store::Group => write!(f, "group"),
        }
    }
}

/// Information type about a store.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StoreInfoType {
    /// Read/write content of the store
    Content,
    /// Size in bytes of the store. When flushed, truncates to the given index. `data` is `None`.
    Size,
}


/// Immutable storage payload with cheap clones for journals and rollback state.
/// The boxed slice remains recoverable without copying when the last logical
/// owner consumes a read result.
#[derive(Debug, Clone)]
pub(crate) struct SharedBytes(Arc<Box<[u8]>>);

impl SharedBytes {
    fn new(data: Box<[u8]>) -> Self {
        Self(Arc::new(data))
    }

    pub(crate) fn into_boxed_slice(self) -> Box<[u8]> {
        match Arc::try_unwrap(self.0) {
            Ok(data) => data,
            Err(data) => data.as_ref().clone(),
        }
    }
}

impl Deref for SharedBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().as_ref()
    }
}

/// Piece of information about a store. Useful for indicating changes that should be made to random
/// access storages or information read from them.
#[derive(Debug, Clone)]
pub(crate) struct StoreInfo {
    pub(crate) store: Store,
    pub(crate) info_type: StoreInfoType,
    pub(crate) index: u64,
    pub(crate) length: Option<u64>,
    pub(crate) data: Option<SharedBytes>,
    /// When reading, indicates missing value (can be true only if allow_miss is given as instruction).
    /// When writing indicates that the value should be dropped.
    pub(crate) miss: bool,
}

impl StoreInfo {
    pub(crate) fn new_content(store: Store, index: u64, data: &[u8]) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Content,
            index,
            length: Some(data.len() as u64),
            data: Some(SharedBytes::new(data.into())),
            miss: false,
        }
    }

    pub(crate) fn new_content_owned(store: Store, index: u64, data: Box<[u8]>) -> Self {
        let length = data.len() as u64;
        Self {
            store,
            info_type: StoreInfoType::Content,
            index,
            length: Some(length),
            data: Some(SharedBytes::new(data)),
            miss: false,
        }
    }

    pub(crate) fn new_content_miss(store: Store, index: u64) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Content,
            index,
            length: None,
            data: None,
            miss: true,
        }
    }

    pub(crate) fn new_delete(store: Store, index: u64, length: u64) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Content,
            index,
            length: Some(length),
            data: None,
            miss: true,
        }
    }

    pub(crate) fn new_truncate(store: Store, index: u64) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Size,
            index,
            length: None,
            data: None,
            miss: true,
        }
    }

    pub(crate) fn new_size(store: Store, index: u64, length: u64) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Size,
            index,
            length: Some(length),
            data: None,
            miss: false,
        }
    }
}

/// Represents an instruction to obtain information about a store.
#[derive(Debug)]
pub(crate) struct StoreInfoInstruction {
    pub(crate) store: Store,
    pub(crate) info_type: StoreInfoType,
    pub(crate) index: u64,
    pub(crate) length: Option<u64>,
    pub(crate) allow_miss: bool,
}

impl StoreInfoInstruction {
    pub(crate) fn new_content(store: Store, index: u64, length: u64) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Content,
            index,
            length: Some(length),
            allow_miss: false,
        }
    }

    pub(crate) fn new_content_allow_miss(store: Store, index: u64, length: u64) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Content,
            index,
            length: Some(length),
            allow_miss: true,
        }
    }

    pub(crate) fn new_all_content(store: Store) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Content,
            index: 0,
            length: None,
            allow_miss: false,
        }
    }

    pub(crate) fn new_size(store: Store, index: u64) -> Self {
        Self {
            store,
            info_type: StoreInfoType::Size,
            index,
            length: None,
            allow_miss: false,
        }
    }
}
