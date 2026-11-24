//! Save data to a desired storage backend.

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
mod corestore;

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub use corestore::{
    CorestoreAuth, CorestoreConfig, CorestoreHandle, CorestoreHead, CorestoreHints, CorestoreInfo,
    derive_corestore_namespace,
};

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) use corestore::{
    CorestoreAtom, CorestoreDataAuditOptions, CorestoreDataAuditStats, PreparedCorestoreCommit,
};

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) fn commit_prepared_corestore(
    commits: &[PreparedCorestoreCommit],
) -> Result<(), HypercoreError> {
    corestore::commit_prepared(commits)
}

use futures::future::FutureExt;
#[cfg(not(target_arch = "wasm32"))]
use random_access_disk::RandomAccessDisk;
use random_access_memory::RandomAccessMemory;
use random_access_storage::{RandomAccess, RandomAccessError};
use std::fmt::Debug;
#[cfg(feature = "shared-core")]
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicU64, Ordering},
};
#[cfg(not(target_arch = "wasm32"))]
use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use tracing::instrument;

use crate::{
    HypercoreError,
    common::{Store, StoreInfo, StoreInfoInstruction, StoreInfoType},
    oplog::MAX_EXTERNAL_HEADER_BYTES,
};

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) type CorestoreStaticifySource = (u64, u64, Option<(u64, [u8; 32])>);

#[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
pub(crate) type CorestoreUserDataVisitor<'a> =
    dyn FnMut(&str, &[u8]) -> Result<(), HypercoreError> + 'a;

/// Supertrait for Storage
pub trait StorageTraits: RandomAccess + Debug {}
impl<T: RandomAccess + Debug> StorageTraits for T {}

#[cfg(not(target_arch = "wasm32"))]
fn store_filename(store: &Store) -> &'static str {
    match store {
        Store::Tree => "tree",
        Store::Data => "data",
        Store::Bitfield => "bitfield",
        Store::Oplog => "oplog",
        Store::Header => "header",
        Store::Mark => "mark",
        Store::Group => "group",
    }
}

#[cfg(not(target_arch = "wasm32"))]
async fn read_disk_exact(path: &Path, offset: u64, length: u64) -> Result<Vec<u8>, HypercoreError> {
    let amount = usize::try_from(length).map_err(|_| HypercoreError::InvalidOperation {
        context: "disk read length does not fit usize".into(),
    })?;
    let mut buffer = vec![0u8; amount];

    #[cfg(feature = "tokio")]
    {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let mut file = tokio::fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        file.read_exact(&mut buffer).await?;
    }

    #[cfg(all(not(feature = "tokio"), feature = "async-std"))]
    {
        use async_std::io::{ReadExt, SeekExt};
        let mut file = async_std::fs::File::open(path).await?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        file.read_exact(&mut buffer).await?;
    }

    Ok(buffer)
}

/// Save data to a desired storage backend.
#[derive(Debug)]
pub struct Storage {
    #[cfg(not(target_arch = "wasm32"))]
    disk_dir: Option<PathBuf>,
    #[cfg(not(target_arch = "wasm32"))]
    disk_handles_released: bool,
    #[cfg(not(target_arch = "wasm32"))]
    ephemeral_disk_dir: bool,
    tree: Box<dyn StorageTraits + Send>,
    data: Box<dyn StorageTraits + Send>,
    bitfield: Box<dyn StorageTraits + Send>,
    oplog: Box<dyn StorageTraits + Send>,
    header: Box<dyn StorageTraits + Send>,
    mark: Box<dyn StorageTraits + Send>,
    group: Box<dyn StorageTraits + Send>,
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    corestore: Option<corestore::CorestoreRuntime>,
    #[cfg(feature = "shared-core")]
    generation: u64,
    #[cfg(feature = "shared-core")]
    journal: Option<Arc<StdMutex<Vec<StoreInfo>>>>,
    #[cfg(feature = "shared-core")]
    transaction_undo: Option<Vec<StorageUndoOp>>,
    #[cfg(feature = "shared-core")]
    transaction_undo_memory_bytes: u64,
    #[cfg(feature = "shared-core")]
    transaction_generation: Option<u64>,
    #[cfg(test)]
    fail_flush_after: Option<usize>,
}

impl Drop for Storage {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.ephemeral_disk_dir {
            let directory = self.disk_dir.clone();
            // Drop RandomAccessDisk handles before deleting the temporary
            // snapshot directory. This also makes cleanup work on Windows.
            self.replace_handles_with_memory();
            if let Some(directory) = directory {
                let _ = std::fs::remove_dir_all(directory);
            }
            self.disk_dir = None;
            self.ephemeral_disk_dir = false;
        }
    }
}

#[cfg(feature = "shared-core")]
const MAX_MEMORY_UNDO_BYTES: u64 = 8 * 1024 * 1024;

#[cfg(feature = "shared-core")]
#[derive(Debug)]
enum StorageUndoOp {
    Write {
        store: Store,
        index: u64,
        old_len: u64,
        old: UndoData,
    },
    Delete {
        store: Store,
        index: u64,
        old_len: u64,
        old: UndoData,
    },
    Truncate {
        store: Store,
        new_len: u64,
        old_len: u64,
        tail: UndoData,
    },
}

#[cfg(feature = "shared-core")]
impl StorageUndoOp {
    fn memory_bytes(&self) -> u64 {
        match self {
            Self::Write { old, .. } | Self::Delete { old, .. } => old.memory_bytes(),
            Self::Truncate { tail, .. } => tail.memory_bytes(),
        }
    }
}

#[cfg(feature = "shared-core")]
#[derive(Debug)]
enum UndoData {
    Memory(Box<[u8]>),
    #[cfg(not(target_arch = "wasm32"))]
    File {
        path: PathBuf,
        len: u64,
    },
}

#[cfg(feature = "shared-core")]
impl UndoData {
    fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            #[cfg(not(target_arch = "wasm32"))]
            Self::File { len, .. } => *len,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn memory_bytes(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            #[cfg(not(target_arch = "wasm32"))]
            Self::File { .. } => 0,
        }
    }
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
impl Drop for UndoData {
    fn drop(&mut self) {
        if let Self::File { path, .. } = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
static UNDO_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Undo log for a set of already-applied storage mutations.
///
/// The log stores only overwritten/deleted/truncated byte ranges, rather than
/// cloning complete stores. Atom flush can therefore roll back a later failure
/// without making transaction memory proportional to the whole core size.
#[cfg(feature = "shared-core")]
#[derive(Debug)]
pub(crate) struct StorageUndo {
    ops: Vec<StorageUndoOp>,
    generation: u64,
}

pub(crate) fn map_random_access_err(err: RandomAccessError) -> HypercoreError {
    match err {
        RandomAccessError::IO {
            return_code,
            context,
            source,
        } => HypercoreError::IO {
            context: Some(format!(
                "RandomAccess IO error. Context: {context:?}, return_code: {return_code:?}",
            )),
            source,
        },
        RandomAccessError::OutOfBounds {
            offset,
            end,
            length,
        } => HypercoreError::InvalidOperation {
            context: format!(
                "RandomAccess out of bounds. Offset: {offset}, end: {end:?}, length: {length}",
            ),
        },
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct RemoveFileOnDrop(PathBuf);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct RemoveDirOnDrop(Option<PathBuf>);

#[cfg(not(target_arch = "wasm32"))]
impl RemoveDirOnDrop {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn create_unique_directory(parent: &Path, prefix: &str) -> Result<PathBuf, HypercoreError> {
    std::fs::create_dir_all(parent)?;
    for _ in 0..16 {
        let candidate = parent.join(format!(
            ".{prefix}-{}-{:032x}",
            std::process::id(),
            rand::random::<u128>()
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to create unique storage directory",
    )
    .into())
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
struct CloneDiskRollback {
    destination: PathBuf,
    backup_container: Option<PathBuf>,
    backup: Option<PathBuf>,
    published: bool,
    armed: bool,
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
impl CloneDiskRollback {
    fn new(destination: PathBuf) -> Self {
        Self {
            destination,
            backup_container: None,
            backup: None,
            published: false,
            armed: true,
        }
    }

    fn set_backup(&mut self, container: PathBuf, backup: PathBuf) {
        self.backup_container = Some(container);
        self.backup = Some(backup);
    }

    fn mark_published(&mut self) {
        self.published = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
impl Drop for CloneDiskRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        if self.published
            && self.destination.exists()
            && let Err(error) = std::fs::remove_dir_all(&self.destination)
        {
            tracing::warn!(
                destination = ?self.destination,
                %error,
                "failed to remove unpublished named-session clone"
            );
        }

        if let Some(backup) = self.backup.as_ref()
            && backup.exists()
            && !self.destination.exists()
            && let Err(error) = std::fs::rename(backup, &self.destination)
        {
            tracing::warn!(
                backup = ?backup,
                destination = ?self.destination,
                %error,
                "failed to restore named-session destination"
            );
        }

        if let Some(container) = self.backup_container.as_ref()
            && container.exists()
            && std::fs::read_dir(container)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false)
        {
            let _ = std::fs::remove_dir(container);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn compact_sparse_file(path: &Path) -> Result<(), HypercoreError> {
    if !path.exists() {
        return Ok(());
    }
    let mut tmp = None;
    for _ in 0..16 {
        let candidate = path.with_extension(format!(
            "compact-tmp-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&candidate)
        {
            Ok(file) => {
                tmp = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let Some((tmp, target)) = tmp else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to create unique compaction file",
        )
        .into());
    };
    let _cleanup_tmp = RemoveFileOnDrop(tmp.clone());
    // Keep the open handle newer than the cleanup guard so it closes first on
    // every error path. Windows cannot unlink an open staging file.
    let mut target = target;

    #[cfg(target_os = "linux")]
    {
        drop(target);
        // Coreutils uses extent-aware kernel copy paths where available and
        // creates holes for zero runs. This avoids pulling a very large sparse
        // logical file through a Rust userspace buffer on the common path.
        let status = std::process::Command::new("cp")
            .arg("--reflink=never")
            .arg("--sparse=always")
            .arg("--")
            .arg(path)
            .arg(&tmp)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if status.is_ok_and(|status| status.success()) {
            std::fs::File::open(&tmp)?.sync_all()?;
            install_compacted_file(path, &tmp)?;
            return Ok(());
        }
        target = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
    }

    let mut source = std::fs::File::open(path)?;
    let length = source.metadata()?.len();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut remaining = length;
    while remaining != 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..want])?;
        if buffer[..want].iter().all(|&byte| byte == 0) {
            target.seek(SeekFrom::Current(want as i64))?;
        } else {
            target.write_all(&buffer[..want])?;
        }
        remaining -= want as u64;
    }
    target.set_len(length)?;
    target.sync_all()?;
    drop(target);
    drop(source);
    install_compacted_file(path, &tmp)
}

#[cfg(not(target_arch = "wasm32"))]
fn install_compacted_file(path: &Path, tmp: &Path) -> Result<(), HypercoreError> {
    #[cfg(not(windows))]
    std::fs::rename(tmp, path)?;
    #[cfg(windows)]
    {
        // Windows cannot atomically rename over an existing file. Reserve a private
        // backup directory first so a name collision can never overwrite or adopt a
        // backup owned by another compaction attempt.
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let leaf = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("store");
        let backup_container = create_unique_directory(parent, &format!("{leaf}.compact-backup"))?;
        let backup = backup_container.join("original");
        if let Err(error) = std::fs::rename(path, &backup) {
            let _ = std::fs::remove_dir(&backup_container);
            return Err(error.into());
        }
        if let Err(error) = std::fs::rename(tmp, path) {
            if let Err(restore_error) = std::fs::rename(&backup, path) {
                return Err(HypercoreError::InvalidOperation {
                    context: format!(
                        "Compaction install failed ({error}) and restoring the original also failed ({restore_error}); original remains at {}",
                        backup.display()
                    ),
                });
            }
            let _ = std::fs::remove_dir(&backup_container);
            return Err(error.into());
        }
        if let Err(error) = std::fs::remove_file(&backup) {
            // The compacted file is already authoritative at `path`. A cleanup
            // failure must not make callers treat a committed compaction as failed.
            tracing::warn!(?backup, %error, "failed to remove obsolete compaction backup");
        } else if let Err(error) = std::fs::remove_dir(&backup_container) {
            tracing::warn!(?backup_container, %error, "failed to remove compaction backup directory");
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn copy_sparse_file(source: &Path, target: &Path) -> Result<(), HypercoreError> {
    const COPY_CHUNK: usize = 1024 * 1024;

    #[cfg(target_os = "linux")]
    {
        // The crate forbids unsafe code. Ask coreutils for a real reflink first
        // and fall back to the bounded sparse copier below if unsupported.
        // Correctness does not depend on this optimisation being available.
        let status = std::process::Command::new("cp")
            .arg("--reflink=always")
            .arg("--sparse=always")
            .arg("--")
            .arg(source)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if status.is_ok_and(|status| status.success()) {
            std::fs::File::open(target)?.sync_all()?;
            return Ok(());
        }
        let _ = std::fs::remove_file(target);

        // If reflinks are unavailable, coreutils still has substantially better
        // sparse/extent copy paths than a userspace zero scanner on large files.
        let status = std::process::Command::new("cp")
            .arg("--reflink=never")
            .arg("--sparse=always")
            .arg("--")
            .arg(source)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if status.is_ok_and(|status| status.success()) {
            std::fs::File::open(target)?.sync_all()?;
            return Ok(());
        }
        let _ = std::fs::remove_file(target);
    }

    let source_file = std::fs::File::open(source)?;
    let length = source_file.metadata()?.len();
    let target_file = std::fs::File::create(target)?;
    let mut source_file = source_file;
    let mut target_file = target_file;
    let mut buffer = vec![0u8; COPY_CHUNK];
    let mut remaining = length;
    while remaining != 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        source_file.read_exact(&mut buffer[..want])?;
        if buffer[..want].iter().all(|&byte| byte == 0) {
            target_file.seek(SeekFrom::Current(want as i64))?;
        } else {
            target_file.write_all(&buffer[..want])?;
        }
        remaining -= want as u64;
    }
    target_file.set_len(length)?;
    target_file.sync_all()?;
    Ok(())
}

impl Storage {
    fn replace_handles_with_memory(&mut self) {
        self.tree = Box::new(RandomAccessMemory::default());
        self.data = Box::new(RandomAccessMemory::default());
        self.bitfield = Box::new(RandomAccessMemory::default());
        self.oplog = Box::new(RandomAccessMemory::default());
        self.header = Box::new(RandomAccessMemory::default());
        self.mark = Box::new(RandomAccessMemory::default());
        self.group = Box::new(RandomAccessMemory::default());
        #[cfg(not(target_arch = "wasm32"))]
        if self.disk_dir.is_some() {
            self.disk_handles_released = true;
        }
    }

    /// Release native disk file handles after a core has been closed while retaining the
    /// directory path so a later purge can still remove the persisted files.
    pub(crate) fn release_disk_handles(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.disk_dir.is_some() {
            let directory = self.disk_dir.clone();
            let ephemeral = self.ephemeral_disk_dir;
            self.replace_handles_with_memory();
            if ephemeral {
                if let Some(directory) = directory {
                    let _ = std::fs::remove_dir_all(directory);
                }
                self.disk_dir = None;
                self.ephemeral_disk_dir = false;
                self.disk_handles_released = false;
            }
        }
    }

    /// Create a new instance. Takes a callback to create new storage instances and overwrite flag.
    pub async fn open<Cb>(create: Cb, overwrite: bool) -> Result<Self, HypercoreError>
    where
        Cb: Fn(
            Store,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Box<dyn StorageTraits + Send>, RandomAccessError>,
                    > + Send,
            >,
        >,
    {
        let mut tree = create(Store::Tree).await.map_err(map_random_access_err)?;
        let mut data = create(Store::Data).await.map_err(map_random_access_err)?;
        let mut bitfield = create(Store::Bitfield)
            .await
            .map_err(map_random_access_err)?;
        let mut oplog = create(Store::Oplog).await.map_err(map_random_access_err)?;
        let mut header = create(Store::Header).await.map_err(map_random_access_err)?;
        let mut mark = create(Store::Mark).await.map_err(map_random_access_err)?;
        let mut group = create(Store::Group).await.map_err(map_random_access_err)?;

        if overwrite {
            if tree.len().await.map_err(map_random_access_err)? > 0 {
                tree.truncate(0).await.map_err(map_random_access_err)?;
            }
            if data.len().await.map_err(map_random_access_err)? > 0 {
                data.truncate(0).await.map_err(map_random_access_err)?;
            }
            if bitfield.len().await.map_err(map_random_access_err)? > 0 {
                bitfield.truncate(0).await.map_err(map_random_access_err)?;
            }
            if oplog.len().await.map_err(map_random_access_err)? > 0 {
                oplog.truncate(0).await.map_err(map_random_access_err)?;
            }
            if header.len().await.map_err(map_random_access_err)? > 0 {
                header.truncate(0).await.map_err(map_random_access_err)?;
            }
            if mark.len().await.map_err(map_random_access_err)? > 0 {
                mark.truncate(0).await.map_err(map_random_access_err)?;
            }
            if group.len().await.map_err(map_random_access_err)? > 0 {
                group.truncate(0).await.map_err(map_random_access_err)?;
            }
        }

        let instance = Self {
            #[cfg(not(target_arch = "wasm32"))]
            disk_dir: None,
            #[cfg(not(target_arch = "wasm32"))]
            disk_handles_released: false,
            #[cfg(not(target_arch = "wasm32"))]
            ephemeral_disk_dir: false,
            tree,
            data,
            bitfield,
            oplog,
            header,
            mark,
            group,
            #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
            corestore: None,
            #[cfg(feature = "shared-core")]
            generation: 0,
            #[cfg(feature = "shared-core")]
            journal: None,
            #[cfg(feature = "shared-core")]
            transaction_undo: None,
            #[cfg(feature = "shared-core")]
            transaction_undo_memory_bytes: 0,
            #[cfg(feature = "shared-core")]
            transaction_generation: None,
            #[cfg(test)]
            fail_flush_after: None,
        };

        Ok(instance)
    }

    /// Read info from store based on given instruction. Convenience method to `read_infos`.
    pub(crate) async fn read_info(
        &mut self,
        info_instruction: StoreInfoInstruction,
    ) -> Result<StoreInfo, HypercoreError> {
        let mut infos = self.read_infos_to_vec(&[info_instruction]).await?;
        infos.pop().ok_or_else(|| HypercoreError::InvalidOperation {
            context: "storage returned no result for a read instruction".into(),
        })
    }

    /// Read infos from stores based on given instructions
    pub(crate) async fn read_infos(
        &mut self,
        info_instructions: &[StoreInfoInstruction],
    ) -> Result<Box<[StoreInfo]>, HypercoreError> {
        let infos = self.read_infos_to_vec(info_instructions).await?;
        Ok(infos.into_boxed_slice())
    }

    /// Reads infos but retains them as a Vec
    pub(crate) async fn read_infos_to_vec(
        &mut self,
        info_instructions: &[StoreInfoInstruction],
    ) -> Result<Vec<StoreInfo>, HypercoreError> {
        if info_instructions.is_empty() {
            return Ok(vec![]);
        }
        let mut infos: Vec<StoreInfo> = Vec::with_capacity(info_instructions.len());
        for instruction in info_instructions.iter() {
            #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
            if let Some(runtime) = self.corestore.as_ref()
                && let Some(info) = runtime.read_instruction(instruction)?
            {
                infos.push(info);
                continue;
            }
            let current_store = instruction.store.clone();
            #[cfg(not(target_arch = "wasm32"))]
            let disk_path = if self.disk_handles_released {
                None
            } else {
                self.disk_dir
                    .as_ref()
                    .map(|dir| dir.join(store_filename(&current_store)))
            };
            #[cfg(target_arch = "wasm32")]
            let disk_path: Option<std::path::PathBuf> = None;

            if let Some(path) = disk_path {
                let physical_len = std::fs::metadata(&path)?.len();
                match instruction.info_type {
                    StoreInfoType::Content => {
                        let read_length = instruction.length.unwrap_or(physical_len);
                        if current_store == Store::Header && read_length > MAX_EXTERNAL_HEADER_BYTES
                        {
                            return Err(HypercoreError::CorruptStorage {
                                store: Store::Header,
                                context: Some(format!(
                                    "external header store exceeds {MAX_EXTERNAL_HEADER_BYTES} bytes"
                                )),
                            });
                        }
                        let end = instruction.index.checked_add(read_length).ok_or_else(|| {
                            HypercoreError::InvalidOperation {
                                context: "disk read range overflow".into(),
                            }
                        })?;
                        if end > physical_len {
                            if instruction.allow_miss {
                                infos.push(StoreInfo::new_content_miss(
                                    instruction.store.clone(),
                                    instruction.index,
                                ));
                            } else {
                                return Err(HypercoreError::InvalidOperation {
                                    context: format!(
                                        "Could not read from store {}, index {} / length {} is out of bounds for store length {}",
                                        current_store, instruction.index, read_length, physical_len
                                    ),
                                });
                            }
                        } else {
                            let buf =
                                read_disk_exact(&path, instruction.index, read_length).await?;
                            infos.push(StoreInfo::new_content_owned(
                                instruction.store.clone(),
                                instruction.index,
                                buf.into_boxed_slice(),
                            ));
                        }
                    }
                    StoreInfoType::Size => {
                        let remaining = physical_len.checked_sub(instruction.index).ok_or_else(|| {
                            HypercoreError::InvalidOperation {
                                context: format!(
                                    "Could not size store {current_store} from index {} beyond store length {physical_len}",
                                    instruction.index
                                ),
                            }
                        })?;
                        infos.push(StoreInfo::new_size(
                            instruction.store.clone(),
                            instruction.index,
                            remaining,
                        ));
                    }
                }
                continue;
            }

            let storage = self.get_random_access_mut(&current_store);
            match instruction.info_type {
                StoreInfoType::Content => {
                    let read_length = match instruction.length {
                        Some(length) => length,
                        None => storage.len().await.map_err(map_random_access_err)?,
                    };
                    if current_store == Store::Header && read_length > MAX_EXTERNAL_HEADER_BYTES {
                        return Err(HypercoreError::CorruptStorage {
                            store: Store::Header,
                            context: Some(format!(
                                "external header store exceeds {MAX_EXTERNAL_HEADER_BYTES} bytes"
                            )),
                        });
                    }
                    let read_result = storage.read(instruction.index, read_length).await;
                    let info: StoreInfo = match read_result {
                        Ok(buf) => Ok(StoreInfo::new_content_owned(
                            instruction.store.clone(),
                            instruction.index,
                            buf.into_boxed_slice(),
                        )),
                        Err(RandomAccessError::OutOfBounds { length, .. }) => {
                            if instruction.allow_miss {
                                Ok(StoreInfo::new_content_miss(
                                    instruction.store.clone(),
                                    instruction.index,
                                ))
                            } else {
                                Err(HypercoreError::InvalidOperation {
                                    context: format!(
                                        "Could not read from store {}, index {} / length {} is out of bounds for store length {}",
                                        current_store, instruction.index, read_length, length
                                    ),
                                })
                            }
                        }
                        Err(e) => Err(map_random_access_err(e)),
                    }?;
                    infos.push(info);
                }
                StoreInfoType::Size => {
                    let length = storage.len().await.map_err(map_random_access_err)?;
                    let remaining = length.checked_sub(instruction.index).ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: format!(
                                "Could not size store {current_store} from index {} beyond store length {length}",
                                instruction.index
                            ),
                        }
                    })?;
                    infos.push(StoreInfo::new_size(
                        instruction.store.clone(),
                        instruction.index,
                        remaining,
                    ));
                }
            }
        }
        Ok(infos)
    }

    /// Flush info to storage. Convenience method to `flush_infos`.
    pub(crate) async fn flush_info(&mut self, slice: StoreInfo) -> Result<(), HypercoreError> {
        self.flush_infos(&[slice]).await
    }

    /// Flush infos to storage
    pub(crate) async fn flush_infos(&mut self, infos: &[StoreInfo]) -> Result<(), HypercoreError> {
        self.flush_infos_inner(infos, true).await
    }

    async fn flush_infos_inner(
        &mut self,
        infos: &[StoreInfo],
        record_journal: bool,
    ) -> Result<(), HypercoreError> {
        #[cfg(not(feature = "shared-core"))]
        let _ = record_journal;
        #[cfg(test)]
        if let Some(remaining) = self.fail_flush_after.as_mut() {
            if *remaining == 0 {
                self.fail_flush_after = None;
                return Err(HypercoreError::IO {
                    context: Some("Injected storage flush failure".into()),
                    source: std::io::Error::other("injected storage flush failure"),
                });
            }
            *remaining -= 1;
        }
        if infos.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "shared-core")]
        let journal = if record_journal {
            self.journal.clone()
        } else {
            None
        };
        for info in infos.iter() {
            #[cfg(feature = "shared-core")]
            let transaction_preimage = if self.transaction_undo.is_some() {
                Some(
                    self.capture_undo(info, self.transaction_undo_memory_bytes)
                        .await?,
                )
            } else {
                None
            };
            let storage = self.get_random_access_mut(&info.store);
            match info.info_type {
                StoreInfoType::Content => {
                    if !info.miss {
                        let data =
                            info.data
                                .as_ref()
                                .ok_or_else(|| HypercoreError::InvalidOperation {
                                    context: format!(
                                        "content write for {} at index {} is missing its data",
                                        info.store, info.index
                                    ),
                                })?;
                        storage
                            .write(info.index, data)
                            .await
                            .map_err(map_random_access_err)?;
                    } else {
                        let length =
                            info.length
                                .ok_or_else(|| HypercoreError::InvalidOperation {
                                    context: format!(
                                        "delete for {} at index {} is missing its length",
                                        info.store, info.index
                                    ),
                                })?;
                        storage
                            .del(info.index, length)
                            .await
                            .map_err(map_random_access_err)?;
                    }
                }
                StoreInfoType::Size => {
                    if info.miss {
                        storage
                            .truncate(info.index)
                            .await
                            .map_err(map_random_access_err)?;
                    } else {
                        return Err(HypercoreError::InvalidOperation {
                            context: "storage size records may only truncate".into(),
                        });
                    }
                }
            }
            #[cfg(feature = "shared-core")]
            if let Some(journal) = journal.as_ref() {
                journal
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(info.clone());
            }
            #[cfg(feature = "shared-core")]
            if let Some(preimage) = transaction_preimage {
                let undo = self.transaction_undo.as_mut().ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Storage transaction disappeared while flushing".into(),
                    }
                })?;
                self.transaction_undo_memory_bytes = self
                    .transaction_undo_memory_bytes
                    .saturating_add(preimage.memory_bytes());
                undo.push(preimage);
            }
            #[cfg(feature = "shared-core")]
            {
                // Count each successfully persisted mutation, not only complete
                // batches. A later item in the same batch may fail after earlier
                // writes reached storage; dependency sessions must still notice
                // that the parent image changed and rebase before their next write.
                self.generation = self.generation.checked_add(1).ok_or_else(|| {
                    HypercoreError::InvalidOperation {
                        context: "Storage generation counter exhausted".into(),
                    }
                })?;
            }
        }

        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(mut runtime) = self.corestore.take() {
            let result = runtime.commit(self, infos).await;
            self.corestore = Some(runtime);
            result?;
        }
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn replace_journal(&mut self, infos: Vec<StoreInfo>) {
        let journal = self.start_journal();
        *journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = infos;
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn start_journal(&mut self) -> Arc<StdMutex<Vec<StoreInfo>>> {
        let journal = Arc::new(StdMutex::new(Vec::new()));
        self.journal = Some(journal.clone());
        journal
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn take_journal_contents(&self) -> Vec<StoreInfo> {
        self.journal
            .as_ref()
            .map(|journal| {
                std::mem::take(
                    &mut *journal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()),
                )
            })
            .unwrap_or_default()
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn prepend_journal_contents(&mut self, mut infos: Vec<StoreInfo>) {
        if infos.is_empty() {
            return;
        }
        let journal = match self.journal.as_ref() {
            Some(journal) => journal.clone(),
            None => self.start_journal(),
        };
        let mut current = journal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        infos.append(&mut *current);
        *current = infos;
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn take_journal_handle(&mut self) -> Option<Arc<StdMutex<Vec<StoreInfo>>>> {
        self.journal.take()
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn restore_journal_handle(
        &mut self,
        journal: Option<Arc<StdMutex<Vec<StoreInfo>>>>,
    ) {
        self.journal = journal;
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn begin_transaction(&mut self) -> Result<(), HypercoreError> {
        if self.transaction_undo.is_some() {
            return Err(HypercoreError::InvalidOperation {
                context: "Storage transaction already active".into(),
            });
        }
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(runtime) = self.corestore.as_mut() {
            runtime.begin_transaction()?;
        }
        self.transaction_undo = Some(Vec::new());
        self.transaction_undo_memory_bytes = 0;
        self.transaction_generation = Some(self.generation);
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn transaction_active(&self) -> bool {
        if self.transaction_undo.is_some() {
            return true;
        }
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self
            .corestore
            .as_ref()
            .is_some_and(corestore::CorestoreRuntime::transaction_active)
        {
            return true;
        }
        false
    }

    #[cfg(feature = "shared-core")]
    pub(crate) fn commit_transaction(&mut self) -> Result<(), HypercoreError> {
        if self.transaction_undo.is_none() {
            return Err(HypercoreError::InvalidOperation {
                context: "No storage transaction is active".into(),
            });
        }
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(runtime) = self.corestore.as_mut() {
            // Do not discard the byte-store preimages until the durable
            // Corestore batch succeeds. The caller can still roll the complete
            // transaction back if RocksDB returns an error here.
            runtime.commit_transaction()?;
        }
        self.transaction_undo.take();
        self.transaction_undo_memory_bytes = 0;
        self.transaction_generation = None;
        Ok(())
    }

    /// Finish a transaction but retain its preimages so a higher-level
    /// multi-core transaction can still roll this storage image back.
    #[cfg(feature = "shared-core")]
    pub(crate) fn seal_transaction(&mut self) -> Result<StorageUndo, HypercoreError> {
        let ops = self
            .transaction_undo
            .take()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "No storage transaction is active".into(),
            })?;
        let generation = self
            .transaction_generation
            .take()
            .unwrap_or(self.generation);
        self.transaction_undo_memory_bytes = 0;
        Ok(StorageUndo { ops, generation })
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn rollback_transaction(&mut self) -> Result<(), HypercoreError> {
        let undo =
            self.transaction_undo
                .take()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: "No storage transaction is active".into(),
                })?;
        self.transaction_undo_memory_bytes = 0;
        let mut first_error = None;
        for op in undo.into_iter().rev() {
            if let Err(error) = self.restore_undo_op(op).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        if let Some(generation) = self.transaction_generation.take() {
            self.generation = generation;
        }
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(runtime) = self.corestore.as_mut()
            && runtime.transaction_active()
            && let Err(error) = runtime.rollback_transaction()
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    async fn capture_undo_data(
        &mut self,
        store: &Store,
        start: u64,
        length: u64,
        memory_bytes: u64,
    ) -> Result<UndoData, HypercoreError> {
        const UNDO_CHUNK: u64 = 1024 * 1024;
        if length == 0 {
            return Ok(UndoData::Memory(Vec::<u8>::new().into_boxed_slice()));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = memory_bytes;

        #[cfg(not(target_arch = "wasm32"))]
        if length > MAX_MEMORY_UNDO_BYTES
            || memory_bytes.saturating_add(length) > MAX_MEMORY_UNDO_BYTES
        {
            let root = self
                .disk_dir
                .as_ref()
                .and_then(|dir| dir.parent())
                .map_or_else(std::env::temp_dir, Path::to_path_buf);
            let nonce = UNDO_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!(
                ".hypercore-undo-{}-{nonce}-{:?}",
                std::process::id(),
                store,
            ));
            let mut file = std::fs::File::create(&path)?;
            let disk_source = self
                .disk_dir
                .as_ref()
                .map(|dir| dir.join(store_filename(store)));
            let mut offset = 0;
            let result = if let Some(source_path) = disk_source {
                while offset < length {
                    let amount = (length - offset).min(UNDO_CHUNK);
                    let bytes = read_disk_exact(&source_path, start + offset, amount).await?;
                    file.write_all(&bytes)?;
                    offset += amount;
                }
                file.flush()?;
                Ok::<(), HypercoreError>(())
            } else {
                let storage = self.get_random_access_mut(store);
                async {
                    while offset < length {
                        let amount = (length - offset).min(UNDO_CHUNK);
                        let bytes = storage
                            .read(start + offset, amount)
                            .await
                            .map_err(map_random_access_err)?;
                        file.write_all(&bytes)?;
                        offset += amount;
                    }
                    file.flush()?;
                    Ok::<(), HypercoreError>(())
                }
                .await
            };
            if let Err(error) = result {
                let _ = std::fs::remove_file(&path);
                return Err(error);
            }
            return Ok(UndoData::File { path, len: length });
        }

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.disk_dir.as_ref() {
            let source_path = dir.join(store_filename(store));
            return Ok(UndoData::Memory(
                read_disk_exact(&source_path, start, length)
                    .await?
                    .into_boxed_slice(),
            ));
        }

        let storage = self.get_random_access_mut(store);
        Ok(UndoData::Memory(
            storage
                .read(start, length)
                .await
                .map_err(map_random_access_err)?
                .into(),
        ))
    }

    #[cfg(feature = "shared-core")]
    async fn restore_undo_data(
        storage: &mut Box<dyn StorageTraits + Send>,
        index: u64,
        data: &UndoData,
    ) -> Result<(), HypercoreError> {
        match data {
            UndoData::Memory(bytes) => {
                if !bytes.is_empty() {
                    storage
                        .write(index, bytes)
                        .await
                        .map_err(map_random_access_err)?;
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            UndoData::File { path, len } => {
                const UNDO_CHUNK: usize = 1024 * 1024;
                let mut file = std::fs::File::open(path)?;
                let mut buffer = vec![0u8; UNDO_CHUNK];
                let mut written = 0u64;
                while written < *len {
                    let amount =
                        usize::try_from((*len - written).min(UNDO_CHUNK as u64)).map_err(|_| {
                            HypercoreError::InvalidOperation {
                                context: "transaction rollback chunk size does not fit usize"
                                    .into(),
                            }
                        })?;
                    file.read_exact(&mut buffer[..amount])?;
                    let offset = index.checked_add(written).ok_or_else(|| {
                        HypercoreError::InvalidOperation {
                            context: "transaction rollback write offset overflow".into(),
                        }
                    })?;
                    storage
                        .write(offset, &buffer[..amount])
                        .await
                        .map_err(map_random_access_err)?;
                    written += amount as u64;
                }
            }
        }
        Ok(())
    }

    #[cfg(feature = "shared-core")]
    async fn capture_undo(
        &mut self,
        info: &StoreInfo,
        memory_bytes: u64,
    ) -> Result<StorageUndoOp, HypercoreError> {
        let old_len = self
            .get_random_access_mut(&info.store)
            .len()
            .await
            .map_err(map_random_access_err)?;
        match info.info_type {
            StoreInfoType::Content if !info.miss => {
                let write_len = info.data.as_deref().map_or(0, |data| data.len() as u64);
                let end = info
                    .index
                    .checked_add(write_len)
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "transaction undo write range overflow".into(),
                    })?
                    .min(old_len);
                let amount = end.saturating_sub(info.index);
                let old = self
                    .capture_undo_data(&info.store, info.index, amount, memory_bytes)
                    .await?;
                Ok(StorageUndoOp::Write {
                    store: info.store.clone(),
                    index: info.index,
                    old_len,
                    old,
                })
            }
            StoreInfoType::Content => {
                let delete_len = info.length.unwrap_or(0);
                let end = info
                    .index
                    .checked_add(delete_len)
                    .ok_or_else(|| HypercoreError::InvalidOperation {
                        context: "transaction undo delete range overflow".into(),
                    })?
                    .min(old_len);
                let amount = end.saturating_sub(info.index);
                let old = self
                    .capture_undo_data(&info.store, info.index, amount, memory_bytes)
                    .await?;
                Ok(StorageUndoOp::Delete {
                    store: info.store.clone(),
                    index: info.index,
                    old_len,
                    old,
                })
            }
            StoreInfoType::Size => {
                let new_len = info.index;
                let amount = old_len.saturating_sub(new_len);
                let tail = self
                    .capture_undo_data(&info.store, new_len, amount, memory_bytes)
                    .await?;
                Ok(StorageUndoOp::Truncate {
                    store: info.store.clone(),
                    new_len,
                    old_len,
                    tail,
                })
            }
        }
    }

    #[cfg(feature = "shared-core")]
    async fn restore_undo_op(&mut self, undo: StorageUndoOp) -> Result<(), HypercoreError> {
        match undo {
            StorageUndoOp::Write {
                store,
                index,
                old_len,
                old,
            }
            | StorageUndoOp::Delete {
                store,
                index,
                old_len,
                old,
            } => {
                let storage = self.get_random_access_mut(&store);
                Self::restore_undo_data(storage, index, &old).await?;
                let current_len = storage.len().await.map_err(map_random_access_err)?;
                if current_len > old_len {
                    storage
                        .truncate(old_len)
                        .await
                        .map_err(map_random_access_err)?;
                } else if current_len < old_len {
                    // The captured bytes normally extend the store back to its old
                    // length. If the overwritten range did not reach the old tail,
                    // write a single zero byte to restore the logical length, then
                    // leave the previous contents intact.
                    if old_len != 0 {
                        storage
                            .write(old_len - 1, &[0])
                            .await
                            .map_err(map_random_access_err)?;
                    }
                }
            }
            StorageUndoOp::Truncate {
                store,
                new_len,
                old_len,
                tail,
            } => {
                let storage = self.get_random_access_mut(&store);
                let current_len = storage.len().await.map_err(map_random_access_err)?;
                if current_len > old_len {
                    storage
                        .truncate(old_len)
                        .await
                        .map_err(map_random_access_err)?;
                }
                if !tail.is_empty() {
                    Self::restore_undo_data(storage, new_len, &tail).await?;
                } else if current_len < old_len && old_len != 0 {
                    storage
                        .write(old_len - 1, &[0])
                        .await
                        .map_err(map_random_access_err)?;
                }
            }
        }
        Ok(())
    }

    /// Apply a storage delta while retaining enough preimage bytes to roll it back.
    #[cfg(feature = "shared-core")]
    #[cfg(test)]
    pub(crate) async fn apply_recoverable(
        &mut self,
        infos: &[StoreInfo],
    ) -> Result<StorageUndo, HypercoreError> {
        let mut undo = StorageUndo {
            ops: Vec::with_capacity(infos.len()),
            generation: self.generation,
        };
        let mut memory_bytes = 0;
        for info in infos {
            let op = self.capture_undo(info, memory_bytes).await?;
            memory_bytes = memory_bytes.saturating_add(op.memory_bytes());
            undo.ops.push(op);
        }
        if let Err(error) = self.flush_infos_inner(infos, false).await {
            let _ = self.rollback(undo).await;
            return Err(error);
        }
        Ok(undo)
    }

    #[cfg(feature = "shared-core")]
    pub(crate) async fn apply_unjournaled(
        &mut self,
        infos: &[StoreInfo],
    ) -> Result<(), HypercoreError> {
        self.flush_infos_inner(infos, false).await
    }

    /// Roll back a previously applied recoverable delta.
    #[cfg(feature = "shared-core")]
    pub(crate) async fn rollback(&mut self, undo: StorageUndo) -> Result<(), HypercoreError> {
        let generation = undo.generation;
        for op in undo.ops.into_iter().rev() {
            self.restore_undo_op(op).await?;
        }
        self.generation = generation;
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(runtime) = self.corestore.as_mut()
            && runtime.transaction_active()
        {
            runtime.rollback_transaction()?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_flush_after_for_test(&mut self, successful_flushes: usize) {
        self.fail_flush_after = Some(successful_flushes);
    }

    fn get_random_access_mut(&mut self, store: &Store) -> &mut Box<dyn StorageTraits + Send> {
        match store {
            Store::Tree => &mut self.tree,
            Store::Data => &mut self.data,
            Store::Bitfield => &mut self.bitfield,
            Store::Oplog => &mut self.oplog,
            Store::Header => &mut self.header,
            Store::Mark => &mut self.mark,
            Store::Group => &mut self.group,
        }
    }

    async fn copy_into(&mut self, target: &mut Self) -> Result<(), HypercoreError> {
        const COPY_CHUNK: u64 = 1024 * 1024;
        for store in [
            Store::Tree,
            Store::Data,
            Store::Bitfield,
            Store::Oplog,
            Store::Header,
            Store::Mark,
            Store::Group,
        ] {
            let source = self.get_random_access_mut(&store);
            let len = source.len().await.map_err(map_random_access_err)?;
            let destination = target.get_random_access_mut(&store);
            if destination.len().await.map_err(map_random_access_err)? != 0 {
                destination
                    .truncate(0)
                    .await
                    .map_err(map_random_access_err)?;
            }
            if len == 0 {
                continue;
            }
            // Never allocate a complete store just to create a session/snapshot.
            // Hypercores can be many gigabytes and the old one-shot read made a
            // tiny branch operation capable of exhausting process memory.
            let mut offset = 0;
            while offset < len {
                let amount = (len - offset).min(COPY_CHUNK);
                let bytes = source
                    .read(offset, amount)
                    .await
                    .map_err(map_random_access_err)?;
                destination
                    .write(offset, &bytes)
                    .await
                    .map_err(map_random_access_err)?;
                offset += amount;
            }
        }
        Ok(())
    }

    pub(crate) async fn read_group(&mut self) -> Result<Option<[u8; 32]>, HypercoreError> {
        let len = self.group.len().await.map_err(map_random_access_err)?;
        if len == 0 {
            return Ok(None);
        }
        if len != 32 {
            return Err(HypercoreError::CorruptStorage {
                store: Store::Group,
                context: Some(format!("Expected 32-byte group key, found {len} bytes")),
            });
        }
        let bytes = self
            .group
            .read(0, 32)
            .await
            .map_err(map_random_access_err)?;
        let key = bytes
            .as_slice()
            .try_into()
            .map_err(|_| HypercoreError::CorruptStorage {
                store: Store::Group,
                context: Some("Group key length changed during read".into()),
            })?;
        Ok(Some(key))
    }

    pub(crate) async fn write_group(&mut self, group: [u8; 32]) -> Result<(), HypercoreError> {
        self.flush_infos(&[
            StoreInfo::new_content(Store::Group, 0, &group),
            StoreInfo::new_truncate(Store::Group, 32),
        ])
        .await
    }

    /// Clone the complete storage image into independent in-memory random-access stores.
    pub(crate) async fn clone_memory(&mut self) -> Result<Self, HypercoreError> {
        let mut target = Self::new_memory().await?;
        self.copy_into(&mut target).await?;
        Ok(target)
    }

    /// Clone storage for a read-only snapshot without forcing a disk-backed
    /// core through a complete in-memory copy.
    pub(crate) async fn clone_snapshot(&mut self) -> Result<Self, HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(runtime) = self.corestore.as_ref() {
            return runtime.clone_snapshot().await;
        }

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(source_dir) = self.disk_dir.as_ref() {
            let parent = source_dir
                .parent()
                .ok_or_else(|| HypercoreError::InvalidOperation {
                    context: format!(
                        "Snapshot source path has no parent: {}",
                        source_dir.display()
                    ),
                })?;
            let source_name = source_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("core");
            let snapshot_root = parent.join(".hypercore-snapshots");
            let snapshot_dir = create_unique_directory(&snapshot_root, source_name)?;
            let mut cleanup_snapshot = RemoveDirOnDrop::new(snapshot_dir.clone());

            for name in [
                "tree", "data", "bitfield", "oplog", "header", "mark", "group",
            ] {
                copy_sparse_file(&source_dir.join(name), &snapshot_dir.join(name))?;
            }

            let mut snapshot = Self::new_disk(&snapshot_dir, false).await?;
            snapshot.ephemeral_disk_dir = true;
            cleanup_snapshot.disarm();
            return Ok(snapshot);
        }

        self.clone_memory().await
    }

    /// Clone the complete storage image to an independent disk directory.
    #[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
    pub(crate) async fn clone_disk(&mut self, dir: &PathBuf) -> Result<Self, HypercoreError> {
        let parent = dir
            .parent()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: format!("Named-session path has no parent: {}", dir.display()),
            })?;
        let leaf = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("session");
        let staging = create_unique_directory(parent, &format!("{leaf}.tmp"))?;
        let mut cleanup_staging = RemoveDirOnDrop::new(staging.clone());

        if let Some(source_dir) = self.disk_dir.as_ref() {
            // Both sides are files. Prefer reflink/extent-aware copies over
            // reading every logical byte through RandomAccess, especially
            // for sparse Data/Tree files.
            for name in [
                "tree", "data", "bitfield", "oplog", "header", "mark", "group",
            ] {
                copy_sparse_file(&source_dir.join(name), &staging.join(name))?;
            }
        } else {
            // Keep the target newer than the cleanup guard so every file handle
            // closes before staging cleanup on errors or cancellation.
            let mut target = Self::new_disk(&staging, true).await?;
            self.copy_into(&mut target).await?;
            // Close file handles before publishing the directory. This is
            // required on Windows and makes the rename the sole visible commit
            // point on Unix.
            target.release_disk_handles();
        }

        let mut rollback = CloneDiskRollback::new(dir.clone());
        if dir.exists() {
            let backup_container = create_unique_directory(parent, &format!("{leaf}.old"))?;
            let backup = backup_container.join("previous");
            if let Err(error) = std::fs::rename(dir, &backup) {
                let _ = std::fs::remove_dir(&backup_container);
                return Err(error.into());
            }
            rollback.set_backup(backup_container, backup);
        }

        std::fs::rename(&staging, dir)?;
        cleanup_staging.disarm();
        rollback.mark_published();

        // Reopen before committing the filesystem transaction. If reopening
        // fails or this future is cancelled, the rollback guard removes the
        // published clone and restores the previous destination.
        let opened = Self::new_disk(dir, false).await?;
        rollback.disarm();

        // The new destination is authoritative once it has reopened. Failure to
        // delete an obsolete backup must not turn a committed clone into Err.
        if let Some(container) = rollback.backup_container.as_ref()
            && let Err(error) = std::fs::remove_dir_all(container)
        {
            tracing::warn!(
                backup = ?container,
                %error,
                "failed to remove obsolete named-session backup"
            );
        }

        Ok(opened)
    }

    /// Backing disk directory, when this storage was opened with `new_disk`.
    #[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
    pub(crate) fn disk_dir(&self) -> Option<&PathBuf> {
        self.disk_dir.as_ref()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn disk_handles_released(&self) -> bool {
        self.disk_dir.is_some() && self.disk_handles_released
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) const fn disk_handles_released(&self) -> bool {
        false
    }

    /// Rewrite persisted stores into compact sparse files and reopen them.
    ///
    /// Memory and opaque custom backends have no filesystem fragmentation to reclaim and are
    /// left unchanged. Disk-backed stores preserve every logical byte while zero runs are emitted
    /// as sparse holes.
    pub async fn compact(&mut self) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(runtime) = self.corestore.as_ref() {
            return runtime.compact();
        }

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.disk_dir.clone() {
            // Drop every RandomAccessDisk handle before replacing its inode. This also makes the
            // operation work on platforms that reject renaming open files.
            self.replace_handles_with_memory();

            let compact_result: Result<(), HypercoreError> = (|| {
                for name in [
                    "tree", "data", "bitfield", "oplog", "header", "mark", "group",
                ] {
                    compact_sparse_file(&dir.join(name))?;
                }
                Ok(())
            })();
            // Reopen even when compaction fails so the live core is never left
            // attached to the temporary empty memory handles above.
            *self = Self::new_disk(&dir, false).await?;
            compact_result?;
        }
        Ok(())
    }

    /// Clear the current core so the same storage handle can create a replacement core.
    ///
    /// Unlike [`Storage::purge`], disk-backed storage is reopened after deletion so the
    /// replacement remains durable. Corestore deliberately stays attached to the same
    /// database with an unbound runtime; the next header flush allocates a fresh core/data
    /// binding exactly like HypercoreStorage overwrite.
    pub(crate) async fn reset_for_overwrite(&mut self) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if self.corestore.is_some() {
            return self.purge().await;
        }

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.disk_dir.clone() {
            self.replace_handles_with_memory();
            if dir.exists() {
                for entry in std::fs::read_dir(&dir)? {
                    let path = entry?.path();
                    if path.is_dir() {
                        std::fs::remove_dir_all(path)?;
                    } else {
                        std::fs::remove_file(path)?;
                    }
                }
            }
            *self = Self::new_disk(&dir, false).await?;
            return Ok(());
        }

        self.purge().await
    }

    /// Destroy every persisted store while keeping the configured root directory usable.
    pub async fn purge(&mut self) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(mut runtime) = self.corestore.take() {
            let result = runtime.purge();
            if result.is_ok() {
                self.replace_handles_with_memory();
            }
            self.corestore = Some(runtime);
            return result;
        }

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.disk_dir.clone() {
            self.replace_handles_with_memory();
            if dir.exists() {
                for entry in std::fs::read_dir(&dir)? {
                    let path = entry?.path();
                    if path.is_dir() {
                        std::fs::remove_dir_all(path)?;
                    } else {
                        std::fs::remove_file(path)?;
                    }
                }
            }
            return Ok(());
        }

        for store in [
            Store::Tree,
            Store::Data,
            Store::Bitfield,
            Store::Oplog,
            Store::Header,
            Store::Mark,
            Store::Group,
        ] {
            let storage = self.get_random_access_mut(&store);
            if storage.len().await.map_err(map_random_access_err)? != 0 {
                storage.truncate(0).await.map_err(map_random_access_err)?;
            }
        }
        Ok(())
    }

    /// New storage backed by a `RandomAccessMemory` instance.
    #[instrument(err)]
    pub async fn new_memory() -> Result<Self, HypercoreError> {
        let create = |_| {
            async { Ok(Box::new(RandomAccessMemory::default()) as Box<dyn StorageTraits + Send>) }
                .boxed()
        };
        // No reason to overwrite, as this is a new memory segment
        Self::open(create, false).await
    }

    /// Open a core directly from a HypercoreStorage/Corestore RocksDB database.
    ///
    /// The durable representation is the same `corestore` column family used by
    /// Hypercore JS. The RandomAccess API remains the compatibility boundary for
    /// the current Rust core implementation: block Data is fetched lazily from
    /// Corestore while compact control stores are mirrored in memory. Pass
    /// `None` to create a fresh core or an existing discovery key to reopen it.
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub async fn new_corestore(
        handle: &CorestoreHandle,
        discovery_key: Option<[u8; 32]>,
    ) -> Result<Self, HypercoreError> {
        corestore::open_storage(handle, discovery_key).await
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn is_corestore(&self) -> bool {
        self.corestore.is_some()
    }

    #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
    pub(crate) fn is_corestore(&self) -> bool {
        false
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_read_only(&self) -> bool {
        self.corestore
            .as_ref()
            .is_some_and(corestore::CorestoreRuntime::read_only)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn audit_corestore_data(
        &self,
        options: CorestoreDataAuditOptions,
    ) -> Result<Option<CorestoreDataAuditStats>, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore audit requires Corestore-backed storage".into(),
            })?
            .audit_core_data(options)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn reconcile_corestore_audit_tree_ranges(
        &self,
        ranges: &[(u64, u64)],
    ) -> Result<(), HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore audit tree reconciliation requires Corestore storage".into(),
            })?
            .reconcile_audit_tree_ranges(ranges);
        Ok(())
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_bitfield_page_provider(
        &self,
        mark: bool,
    ) -> Option<Arc<dyn crate::bitfield::BitfieldPageProvider>> {
        self.corestore.as_ref()?.bitfield_page_provider(mark)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_stage_block_put(
        &mut self,
        index: u64,
        value: &[u8],
    ) -> Result<(), HypercoreError> {
        self.corestore
            .as_mut()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Logical block writes require Corestore-backed storage".into(),
            })?
            .stage_block_put(index, value)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_stage_block_put_owned(
        &mut self,
        index: u64,
        value: Vec<u8>,
    ) -> Result<(), HypercoreError> {
        self.corestore
            .as_mut()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Logical block writes require Corestore-backed storage".into(),
            })?
            .stage_block_put_owned(index, value)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_stage_block_delete_range(
        &mut self,
        start: u64,
        end: Option<u64>,
    ) -> Result<(), HypercoreError> {
        self.corestore
            .as_mut()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Logical block writes require Corestore-backed storage".into(),
            })?
            .stage_block_delete_range(start, end)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_get_block(
        &self,
        index: u64,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Logical block reads require Corestore-backed storage".into(),
            })?
            .get_block(index)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_get_user_data(
        &self,
        key: &str,
    ) -> Result<Option<Vec<u8>>, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "User-data records require Corestore-backed storage".into(),
            })?
            .get_user_data(key)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_user_data_entries(
        &self,
    ) -> Result<Vec<(String, Vec<u8>)>, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "User-data records require Corestore-backed storage".into(),
            })?
            .user_data_entries()
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_user_data_keys(&self) -> Result<Vec<String>, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "User-data records require Corestore-backed storage".into(),
            })?
            .user_data_keys()
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_for_each_user_data(
        &self,
        visitor: &mut CorestoreUserDataVisitor<'_>,
    ) -> Result<(), HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "User-data records require Corestore-backed storage".into(),
            })?
            .for_each_user_data(visitor)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_set_user_data(
        &mut self,
        key: &str,
        value: Option<&[u8]>,
    ) -> Result<(), HypercoreError> {
        self.corestore
            .as_mut()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "User-data records require Corestore-backed storage".into(),
            })?
            .set_user_data(key, value)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_clear_user_data(&mut self) -> Result<(), HypercoreError> {
        self.corestore
            .as_mut()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "User-data records require Corestore-backed storage".into(),
            })?
            .clear_user_data()
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the mutable receiver keeps this async future Send because Storage is not Sync"
    )]
    pub(crate) async fn resume_corestore_named_session(
        &mut self,
        name: &str,
    ) -> Result<Option<Self>, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Named Corestore sessions require Corestore-backed storage".into(),
            })?
            .resume_named_session(name)
            .await
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the mutable receiver keeps this async future Send because Storage is not Sync"
    )]
    pub(crate) async fn create_corestore_named_session(
        &mut self,
        name: &str,
    ) -> Result<Self, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Named Corestore sessions require Corestore-backed storage".into(),
            })?
            .create_named_session(name)
            .await
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_dependency_length(&self) -> Option<u64> {
        self.corestore
            .as_ref()
            .and_then(corestore::CorestoreRuntime::dependency_length)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn advance_corestore_named_dependency(
        &mut self,
        gc_start: u64,
        length: u64,
    ) -> Result<(), HypercoreError> {
        self.corestore
            .as_mut()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Named dependency updates require Corestore-backed storage".into(),
            })?
            .advance_named_dependency(gc_start, length)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn corestore_staticify_source(
        &self,
    ) -> Result<Option<CorestoreStaticifySource>, HypercoreError> {
        self.corestore
            .as_ref()
            .map(corestore::CorestoreRuntime::staticify_source)
            .transpose()
    }

    /// Stable identity for the open Corestore database backing this storage.
    /// Used only to prove that a multi-core SharedAtom can be one RocksDB batch.
    pub(crate) fn corestore_db_identity(&self) -> Option<usize> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        {
            self.corestore
                .as_ref()
                .map(corestore::CorestoreRuntime::database_identity)
        }
        #[cfg(not(all(feature = "corestore", not(target_arch = "wasm32"))))]
        {
            None
        }
    }

    /// Refresh the transient Hypercore codec view from the durable logical
    /// Corestore records. This is required after another view publishes a
    /// RocksDB batch while this `Storage` was locked but otherwise idle.
    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) async fn reload_corestore_view(&mut self) -> Result<(), HypercoreError> {
        let Some(mut runtime) = self.corestore.take() else {
            return Ok(());
        };
        // Oplog::open chooses between redundant header slots. Overlaying a
        // newly materialized header on the old transient bytes can leave the
        // previous valid slot selectable, so rebuild every codec-facing store
        // from an actually empty image.
        let mut fresh = Self::new_memory().await?;
        std::mem::swap(&mut self.tree, &mut fresh.tree);
        std::mem::swap(&mut self.data, &mut fresh.data);
        std::mem::swap(&mut self.bitfield, &mut fresh.bitfield);
        std::mem::swap(&mut self.oplog, &mut fresh.oplog);
        std::mem::swap(&mut self.header, &mut fresh.header);
        std::mem::swap(&mut self.mark, &mut fresh.mark);
        std::mem::swap(&mut self.group, &mut fresh.group);
        let result = if runtime.has_binding() {
            runtime.materialize(self).await
        } else {
            Ok(())
        };
        self.corestore = Some(runtime);
        result
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn create_corestore_atom(&self) -> Result<CorestoreAtom, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore atom requires Corestore-backed storage".into(),
            })?
            .create_atom()
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the mutable receiver keeps this async future Send because Storage is not Sync"
    )]
    pub(crate) async fn clone_corestore_atom(
        &mut self,
        atom: &CorestoreAtom,
    ) -> Result<Self, HypercoreError> {
        self.corestore
            .as_ref()
            .ok_or_else(|| HypercoreError::InvalidOperation {
                context: "Corestore atom requires Corestore-backed storage".into(),
            })?
            .atomize(atom)
            .await
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn prepared_corestore_transaction(&self) -> Option<PreparedCorestoreCommit> {
        self.corestore
            .as_ref()
            .and_then(corestore::CorestoreRuntime::prepared_transaction)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn has_prepared_corestore_transaction(&self) -> bool {
        self.corestore
            .as_ref()
            .is_some_and(corestore::CorestoreRuntime::has_prepared_transaction)
    }

    #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
    pub(crate) fn finalize_corestore_transaction_after_external_commit(
        &mut self,
    ) -> Result<(), HypercoreError> {
        if let Some(runtime) = self.corestore.as_mut()
            && runtime.transaction_active()
        {
            runtime.finalize_transaction_after_external_commit()?;
        }
        // A native Corestore atom keeps the ordinary Storage transaction open
        // while its RocksDB batch is published externally with the other cores
        // in the atom. Once that shared batch has committed, the byte-view undo
        // log is no longer needed either. Clear both layers together so the
        // branch can immediately begin its next atomic epoch.
        self.transaction_undo.take();
        self.transaction_undo_memory_bytes = 0;
        self.transaction_generation.take();
        Ok(())
    }

    /// Publish a sealed transaction for a single Corestore-backed core.
    /// Legacy storage has already persisted its byte mutations and is a no-op.
    #[cfg_attr(
        not(all(feature = "corestore", not(target_arch = "wasm32"))),
        expect(
            clippy::needless_pass_by_ref_mut,
            reason = "Corestore builds mutate the backend transaction through this receiver"
        )
    )]
    pub(crate) fn commit_sealed_backend_transaction(&mut self) -> Result<(), HypercoreError> {
        #[cfg(all(feature = "corestore", not(target_arch = "wasm32")))]
        if let Some(runtime) = self.corestore.as_mut()
            && runtime.transaction_active()
        {
            runtime.commit_transaction()?;
        }
        Ok(())
    }

    /// New storage backed by a `RandomAccessDisk` instance.
    #[cfg(not(target_arch = "wasm32"))]
    #[instrument(err)]
    pub async fn new_disk(dir: &PathBuf, overwrite: bool) -> Result<Self, HypercoreError> {
        let storage = |store: Store| {
            let dir = dir.clone();
            async move {
                let name = match store {
                    Store::Tree => "tree",
                    Store::Data => "data",
                    Store::Bitfield => "bitfield",
                    Store::Oplog => "oplog",
                    Store::Header => "header",
                    Store::Mark => "mark",
                    Store::Group => "group",
                };
                Ok(
                    Box::new(RandomAccessDisk::open(dir.as_path().join(name)).await?)
                        as Box<dyn StorageTraits + Send>,
                )
            }
            .boxed()
        };
        let mut opened = Self::open(storage, overwrite).await?;
        opened.disk_dir = Some(dir.clone());
        opened.disk_handles_released = false;
        opened.ephemeral_disk_dir = false;
        Ok(opened)
    }

    /// Physical allocated bytes for stores when the backend exposes filesystem allocation.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn disk_usage(&self) -> Option<(u64, u64, u64, u64)> {
        let dir = self.disk_dir.as_ref()?;
        fn used(path: &std::path::Path) -> std::io::Result<u64> {
            let metadata = std::fs::metadata(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Ok(metadata.blocks().saturating_mul(512))
            }
            #[cfg(not(unix))]
            {
                Ok(metadata.len())
            }
        }
        let oplog = used(&dir.join("oplog"))
            .unwrap_or(0)
            .saturating_add(used(&dir.join("header")).unwrap_or(0))
            .saturating_add(used(&dir.join("group")).unwrap_or(0));
        Some((
            oplog,
            used(&dir.join("tree")).unwrap_or(0),
            used(&dir.join("data")).unwrap_or(0),
            used(&dir.join("bitfield")).unwrap_or(0),
        ))
    }

    /// Non-filesystem backends cannot report physical allocation.
    #[cfg(target_arch = "wasm32")]
    pub(crate) const fn disk_usage(&self) -> Option<(u64, u64, u64, u64)> {
        None
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[cfg(feature = "shared-core")]
    #[test]
    fn clone_disk_rollback_restores_previous_destination() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("session");
        let backup_container = directory.path().join("backup");
        let backup = backup_container.join("previous");
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::write(destination.join("marker"), b"new").unwrap();
        std::fs::create_dir_all(&backup_container).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("marker"), b"old").unwrap();

        {
            let mut rollback = CloneDiskRollback::new(destination.clone());
            rollback.set_backup(backup_container.clone(), backup);
            rollback.mark_published();
        }

        assert_eq!(std::fs::read(destination.join("marker")).unwrap(), b"old");
        assert!(!backup_container.exists());
    }

    #[test]
    fn temporary_storage_directory_is_removed_unless_disarmed() {
        let directory = tempfile::tempdir().unwrap();
        let staging = create_unique_directory(directory.path(), "test").unwrap();
        std::fs::write(staging.join("marker"), b"partial").unwrap();
        {
            let _cleanup = RemoveDirOnDrop::new(staging.clone());
        }
        assert!(!staging.exists());
    }

    #[cfg(feature = "shared-core")]
    #[tokio::test]
    async fn transaction_undo_spills_after_aggregate_memory_budget() {
        const CHUNK: usize = 3 * 1024 * 1024;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let mut storage = Storage::new_disk(&root, false).await.unwrap();

        let original = vec![0x5au8; CHUNK * 3].into_boxed_slice();
        storage
            .flush_info(StoreInfo::new_content_owned(Store::Data, 0, original))
            .await
            .unwrap();

        storage.begin_transaction().unwrap();
        for index in 0..3 {
            storage
                .flush_info(StoreInfo::new_content_owned(
                    Store::Data,
                    (index * CHUNK) as u64,
                    vec![index as u8; CHUNK].into_boxed_slice(),
                ))
                .await
                .unwrap();
        }

        assert_eq!(storage.transaction_undo_memory_bytes, (CHUNK * 2) as u64);
        let undo = storage.transaction_undo.as_ref().unwrap();
        assert_eq!(undo.len(), 3);
        assert!(matches!(
            undo[0],
            StorageUndoOp::Write {
                old: UndoData::Memory(_),
                ..
            }
        ));
        assert!(matches!(
            undo[1],
            StorageUndoOp::Write {
                old: UndoData::Memory(_),
                ..
            }
        ));
        assert!(matches!(
            undo[2],
            StorageUndoOp::Write {
                old: UndoData::File { .. },
                ..
            }
        ));

        storage.rollback_transaction().await.unwrap();
        assert_eq!(storage.transaction_undo_memory_bytes, 0);
        let restored = storage
            .read_info(StoreInfoInstruction::new_content(
                Store::Data,
                0,
                (CHUNK * 3) as u64,
            ))
            .await
            .unwrap();
        let restored = restored.data.unwrap();
        assert_eq!(restored.len(), CHUNK * 3);
        assert!(restored.iter().all(|byte| *byte == 0x5a));
    }

    #[cfg(feature = "shared-core")]
    #[tokio::test]
    async fn recoverable_undo_spills_after_aggregate_memory_budget() {
        const CHUNK: usize = 3 * 1024 * 1024;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let mut storage = Storage::new_disk(&root, false).await.unwrap();

        storage
            .flush_info(StoreInfo::new_content_owned(
                Store::Data,
                0,
                vec![0x6bu8; CHUNK * 3].into_boxed_slice(),
            ))
            .await
            .unwrap();
        let infos = (0..3)
            .map(|index| {
                StoreInfo::new_content_owned(
                    Store::Data,
                    (index * CHUNK) as u64,
                    vec![index as u8; CHUNK].into_boxed_slice(),
                )
            })
            .collect::<Vec<_>>();

        let undo = storage.apply_recoverable(&infos).await.unwrap();
        assert_eq!(
            undo.ops
                .iter()
                .map(StorageUndoOp::memory_bytes)
                .sum::<u64>(),
            (CHUNK * 2) as u64
        );
        assert!(matches!(
            undo.ops[2],
            StorageUndoOp::Write {
                old: UndoData::File { .. },
                ..
            }
        ));
        storage.rollback(undo).await.unwrap();
    }

    #[tokio::test]
    async fn oversized_external_header_store_is_rejected_before_reading() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let storage = Storage::new_disk(&root, false).await.unwrap();
        drop(storage);
        let header = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join("header"))
            .unwrap();
        header.set_len(MAX_EXTERNAL_HEADER_BYTES + 1).unwrap();
        drop(header);
        // random-access-disk caches length at open, so model an oversized
        // external header as it is encountered by a fresh Hypercore open.
        let mut storage = Storage::new_disk(&root, false).await.unwrap();
        let error = storage
            .read_info(StoreInfoInstruction::new_all_content(Store::Header))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            HypercoreError::CorruptStorage {
                store: Store::Header,
                ..
            }
        ));
    }
}
