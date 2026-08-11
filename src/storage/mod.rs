//! Save data to a desired storage backend.

use futures::future::FutureExt;
#[cfg(not(target_arch = "wasm32"))]
use random_access_disk::RandomAccessDisk;
use random_access_memory::RandomAccessMemory;
use random_access_storage::{RandomAccess, RandomAccessError};
use std::fmt::Debug;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use tracing::instrument;

use crate::{
    HypercoreError,
    common::{Store, StoreInfo, StoreInfoInstruction, StoreInfoType},
};

/// Supertrait for Storage
pub trait StorageTraits: RandomAccess + Debug {}
impl<T: RandomAccess + Debug> StorageTraits for T {}

/// Save data to a desired storage backend.
#[derive(Debug)]
pub struct Storage {
    #[cfg(not(target_arch = "wasm32"))]
    disk_dir: Option<PathBuf>,
    tree: Box<dyn StorageTraits + Send>,
    data: Box<dyn StorageTraits + Send>,
    bitfield: Box<dyn StorageTraits + Send>,
    oplog: Box<dyn StorageTraits + Send>,
    header: Box<dyn StorageTraits + Send>,
    mark: Box<dyn StorageTraits + Send>,
    group: Box<dyn StorageTraits + Send>,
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
fn compact_sparse_file(path: &Path) -> Result<(), HypercoreError> {
    if !path.exists() { return Ok(()); }
    let mut source = std::fs::File::open(path)?;
    let length = source.metadata()?.len();
    let tmp = path.with_extension("compact-tmp");
    if tmp.exists() { std::fs::remove_file(&tmp)?; }
    let mut target = std::fs::File::create(&tmp)?;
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
    #[cfg(windows)]
    std::fs::remove_file(path)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl Storage {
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
            tree,
            data,
            bitfield,
            oplog,
            header,
            mark,
            group,
        };

        Ok(instance)
    }

    /// Read info from store based on given instruction. Convenience method to `read_infos`.
    pub(crate) async fn read_info(
        &mut self,
        info_instruction: StoreInfoInstruction,
    ) -> Result<StoreInfo, HypercoreError> {
        let mut infos = self.read_infos_to_vec(&[info_instruction]).await?;
        Ok(infos
            .pop()
            .expect("Should have gotten one info with one instruction"))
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
        let mut current_store: Store = info_instructions[0].store.clone();
        let mut storage = self.get_random_access_mut(&current_store);
        let mut infos: Vec<StoreInfo> = Vec::with_capacity(info_instructions.len());
        for instruction in info_instructions.iter() {
            if instruction.store != current_store {
                current_store = instruction.store.clone();
                storage = self.get_random_access_mut(&current_store);
            }
            match instruction.info_type {
                StoreInfoType::Content => {
                    let read_length = match instruction.length {
                        Some(length) => length,
                        None => storage.len().await.map_err(map_random_access_err)?,
                    };
                    let read_result = storage.read(instruction.index, read_length).await;
                    let info: StoreInfo = match read_result {
                        Ok(buf) => Ok(StoreInfo::new_content(
                            instruction.store.clone(),
                            instruction.index,
                            &buf,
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
                    infos.push(StoreInfo::new_size(
                        instruction.store.clone(),
                        instruction.index,
                        length - instruction.index,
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
        if infos.is_empty() {
            return Ok(());
        }
        let mut current_store: Store = infos[0].store.clone();
        let mut storage = self.get_random_access_mut(&current_store);
        for info in infos.iter() {
            if info.store != current_store {
                current_store = info.store.clone();
                storage = self.get_random_access_mut(&current_store);
            }
            match info.info_type {
                StoreInfoType::Content => {
                    if !info.miss {
                        if let Some(data) = &info.data {
                            storage
                                .write(info.index, data)
                                .await
                                .map_err(map_random_access_err)?;
                        }
                    } else {
                        storage
                            .del(
                                info.index,
                                info.length.expect("When deleting, length must be given"),
                            )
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
        }
        Ok(())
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
        for store in [Store::Tree, Store::Data, Store::Bitfield, Store::Oplog, Store::Header, Store::Mark, Store::Group] {
            let source = self.get_random_access_mut(&store);
            let len = source.len().await.map_err(map_random_access_err)?;
            let destination = target.get_random_access_mut(&store);
            if destination.len().await.map_err(map_random_access_err)? != 0 {
                destination.truncate(0).await.map_err(map_random_access_err)?;
            }
            if len == 0 { continue; }
            let bytes = source.read(0, len).await.map_err(map_random_access_err)?;
            destination.write(0, &bytes).await.map_err(map_random_access_err)?;
        }
        Ok(())
    }

    pub(crate) async fn read_group(&mut self) -> Result<Option<[u8; 32]>, HypercoreError> {
        let len = self.group.len().await.map_err(map_random_access_err)?;
        if len == 0 { return Ok(None); }
        if len != 32 {
            return Err(HypercoreError::CorruptStorage {
                store: Store::Group,
                context: Some(format!("Expected 32-byte group key, found {len} bytes")),
            });
        }
        let bytes = self.group.read(0, 32).await.map_err(map_random_access_err)?;
        Ok(Some(bytes[..].try_into().expect("validated group key length")))
    }

    pub(crate) async fn write_group(&mut self, group: [u8; 32]) -> Result<(), HypercoreError> {
        self.group.write(0, &group).await.map_err(map_random_access_err)?;
        if self.group.len().await.map_err(map_random_access_err)? != 32 {
            self.group.truncate(32).await.map_err(map_random_access_err)?;
        }
        Ok(())
    }

    /// Clone the complete storage image into independent in-memory random-access stores.
    pub(crate) async fn clone_memory(&mut self) -> Result<Self, HypercoreError> {
        let mut target = Self::new_memory().await?;
        self.copy_into(&mut target).await?;
        Ok(target)
    }

    /// Clone the complete storage image to an independent disk directory.
    #[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
    pub(crate) async fn clone_disk(&mut self, dir: &PathBuf) -> Result<Self, HypercoreError> {
        std::fs::create_dir_all(dir)?;
        let mut target = Self::new_disk(dir, true).await?;
        self.copy_into(&mut target).await?;
        Ok(target)
    }

    /// Backing disk directory, when this storage was opened with `new_disk`.
    #[cfg(all(feature = "shared-core", not(target_arch = "wasm32")))]
    pub(crate) fn disk_dir(&self) -> Option<&PathBuf> { self.disk_dir.as_ref() }

    /// Rewrite persisted stores into compact sparse files and reopen them.
    ///
    /// Memory and opaque custom backends have no filesystem fragmentation to reclaim and are
    /// left unchanged. Disk-backed stores preserve every logical byte while zero runs are emitted
    /// as sparse holes.
    pub async fn compact(&mut self) -> Result<(), HypercoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.disk_dir.clone() {
            // Drop every RandomAccessDisk handle before replacing its inode. This also makes the
            // operation work on platforms that reject renaming open files.
            self.tree = Box::new(RandomAccessMemory::default());
            self.data = Box::new(RandomAccessMemory::default());
            self.bitfield = Box::new(RandomAccessMemory::default());
            self.oplog = Box::new(RandomAccessMemory::default());
            self.header = Box::new(RandomAccessMemory::default());
            self.mark = Box::new(RandomAccessMemory::default());
            self.group = Box::new(RandomAccessMemory::default());

            for name in ["tree", "data", "bitfield", "oplog", "header", "mark", "group"] {
                compact_sparse_file(&dir.join(name))?;
            }
            *self = Self::new_disk(&dir, false).await?;
        }
        Ok(())
    }

    /// Destroy every persisted store while keeping the configured root directory usable.
    pub async fn purge(&mut self) -> Result<(), HypercoreError> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.disk_dir.clone() {
            self.tree = Box::new(RandomAccessMemory::default());
            self.data = Box::new(RandomAccessMemory::default());
            self.bitfield = Box::new(RandomAccessMemory::default());
            self.oplog = Box::new(RandomAccessMemory::default());
            self.header = Box::new(RandomAccessMemory::default());
            self.mark = Box::new(RandomAccessMemory::default());
            self.group = Box::new(RandomAccessMemory::default());
            if dir.exists() {
                for entry in std::fs::read_dir(&dir)? {
                    let path = entry?.path();
                    if path.is_dir() { std::fs::remove_dir_all(path)?; } else { std::fs::remove_file(path)?; }
                }
            }
            return Ok(());
        }

        for store in [Store::Tree, Store::Data, Store::Bitfield, Store::Oplog, Store::Header, Store::Mark, Store::Group] {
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
                return Ok(metadata.blocks().saturating_mul(512));
            }
            #[cfg(not(unix))]
            {
                Ok(metadata.len())
            }
        }
        let oplog = used(&dir.join("oplog")).unwrap_or(0)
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
    pub(crate) const fn disk_usage(&self) -> Option<(u64, u64, u64, u64)> { None }
}
