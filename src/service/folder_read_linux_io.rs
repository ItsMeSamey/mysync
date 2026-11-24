//! Linux read-only IO under a retained root. No threads, Provider calls, Sync state or grants.
//! Path/metadata checks observe changes; they do not exclude concurrent local rename/edit.
//! The coordinator must retain this owner until actual worker closure, not just cancellation.

use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::Dir;
use centeral_sdk::live_folder::{self as wire, FolderEntry, FolderReadOperation, FolderReadResult};
use centeral_sdk::live_folder_request::{CopyComplete, CopyDescriptor};
use centeralsync_core::RootProof;
use rustix::fs::{self, FileType, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_HANDLES: usize = 256;
const MAX_SCAN: usize = 1024;
const MAX_CURSORS: usize = 32;
const MAX_DEPTH: usize = 64;
// Includes completed records retained until explicit Close or original session cleanup.
const MAX_COPIES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RootSummary {
    pub selected_path: PathBuf,
    pub device: u64,
    pub inode: u64,
    pub policy_identity: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadError {
    Cancelled,
    Changed,
    Unavailable,
    Unsupported,
    Io,
}
impl ReadError {
    fn message(self) -> &'static str {
        match self {
            Self::Cancelled => "Shared folder read cancelled",
            Self::Changed => "The shared folder or item changed",
            Self::Unavailable => "The shared folder is unavailable",
            Self::Unsupported => "This folder or operation is not supported",
            Self::Io => "The shared folder could not be read",
        }
    }
}
#[derive(Debug)]
pub(super) struct ReadBatch {
    pub outputs: Vec<FolderReadResult>,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    directory: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    identity: Identity,
    size: u64,
    modified: (i128, i128),
    changed: (i128, i128),
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Segment {
    name: OsString,
    identity: Identity,
}
struct Item {
    session: String,
    path: Vec<Segment>,
    held: File,
    issued: Stamp,
}
#[derive(Clone)]
struct Cursor {
    session: String,
    directory: String,
    stamp: Stamp,
    handles: Vec<String>,
    offset: usize,
    next: Option<String>,
}

struct CopyRecord {
    session: String,
    descriptor: CopyDescriptor,
    issued: Stamp,
    held: Option<File>,
    offset: u64,
    digest: Sha256,
    completion: Option<CopyComplete>,
}

pub(super) struct Root {
    proof: RootProof,
    directory: Dir,
    summary: RootSummary,
    handles: BTreeMap<String, Item>,
    cursors: BTreeMap<String, Cursor>,
    next_id: u64,
    copy_nonce: String,
    next_copy: u64,
    copies: BTreeMap<String, CopyRecord>,
}

// A retained-descriptor observation, not a pathname or caller-controlled proof.
// No mtime/ctime: ordinary child edits must not invalidate saved configuration.
// Missing birth time or changed filesystem identity requires explicit rebind.
fn durable_policy_identity(directory: &Dir, inode: u64) -> Option<String> {
    let flags = fs::StatxFlags::BTIME | fs::StatxFlags::INO | fs::StatxFlags::TYPE;
    let value = fs::statx(directory, "", fs::AtFlags::EMPTY_PATH, flags).ok()?;
    if value.stx_mask & flags.bits() != flags.bits()
        || value.stx_ino != inode
        || value.stx_btime.tv_nsec >= 1_000_000_000
    {
        return None;
    }
    let encoded = serde_json::to_vec(&(
        "linux-root-v1",
        value.stx_dev_major,
        value.stx_dev_minor,
        value.stx_ino,
        value.stx_btime.tv_sec,
        value.stx_btime.tv_nsec,
    ))
    .ok()?;
    Some(hex::encode(Sha256::digest(encoded)))
}

impl Root {
    pub(super) fn open(path: &Path, stop: &AtomicBool) -> Result<Self, String> {
        if stop.load(Ordering::Acquire) {
            return Err(ReadError::Cancelled.message().into());
        }
        let proof = RootProof::open_existing(path)
            .map_err(|_| ReadError::Unavailable.message().to_owned())?;
        let selected_path = proof.selected_path().to_path_buf();
        // RootProof's handle is private. Open independently with the same no-follow component
        // policy, then compare both retained identities and recheck the original proof.
        let mut directory = Dir::open_ambient_dir("/", cap_std::ambient_authority())
            .map_err(|_| ReadError::Unavailable.message().to_owned())?;
        for component in selected_path.components() {
            if stop.load(Ordering::Acquire) {
                return Err(ReadError::Cancelled.message().into());
            }
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => {
                    directory = directory
                        .open_dir_nofollow(name)
                        .map_err(|_| ReadError::Unavailable.message().to_owned())?
                }
                _ => return Err(ReadError::Unsupported.message().into()),
            }
        }
        let metadata = directory
            .dir_metadata()
            .map_err(|_| ReadError::Unavailable.message().to_owned())?;
        let selected = proof.snapshot().identity();
        if !metadata.is_dir()
            || metadata.dev() != selected.device()
            || metadata.ino() != selected.inode()
        {
            return Err(ReadError::Changed.message().into());
        }
        let policy_identity = durable_policy_identity(&directory, selected.inode());
        let root = Self {
            proof,
            directory,
            summary: RootSummary {
                selected_path,
                device: selected.device(),
                inode: selected.inode(),
                policy_identity,
            },
            handles: BTreeMap::new(),
            cursors: BTreeMap::new(),
            next_id: 1,
            copy_nonce: hex::encode(rand::random::<[u8; 16]>()),
            next_copy: 1,
            copies: BTreeMap::new(),
        };
        root.check(stop)?;
        Ok(root)
    }

    pub(super) fn summary(&self) -> RootSummary {
        self.summary.clone()
    }
    pub(super) fn upload_root(&self, stop: &AtomicBool) -> Result<Dir, String> {
        self.check(stop)?;
        self.directory
            .try_clone()
            .map_err(|_| "Original upload directory unavailable".into())
    }
    /// Directory names are not mutation targets. Only the original issued path
    /// identities may identify a parent; own staged children may change mtime.
    pub(super) fn upload_parent(
        &self,
        session: &str,
        handle: &str,
        stop: &AtomicBool,
    ) -> Result<Dir, String> {
        self.check(stop)?;
        if handle == wire::ROOT_HANDLE {
            return self.upload_root(stop);
        }
        let item = self
            .handles
            .get(handle)
            .filter(|item| item.session == session && item.issued.identity.directory)
            .ok_or("Original upload parent unavailable")?;
        let mut directory = self
            .directory
            .try_clone()
            .map_err(|_| "Original upload parent unavailable")?;
        for segment in &item.path {
            if stop.load(Ordering::Acquire) {
                return Err("Original upload stopped".into());
            }
            let file = open_child(&directory, &segment.name)
                .map_err(|_| "Original upload parent changed")?;
            if stamp(&file)
                .map_err(|_| "Original upload parent changed")?
                .identity
                != segment.identity
                || !segment.identity.directory
            {
                return Err("Original upload parent changed".into());
            }
            directory = Dir::from_std_file(file);
        }
        self.check(stop)?;
        Ok(directory)
    }
    pub(super) fn check(&self, stop: &AtomicBool) -> Result<(), String> {
        self.check_inner(stop, stop)
            .map_err(|error| error.message().into())
    }
    fn check_inner(&self, stop: &AtomicBool, operation_stop: &AtomicBool) -> Result<(), ReadError> {
        cancelled(stop, operation_stop)?;
        self.proof.verify_current().map_err(|error| match error {
            centeralsync_core::Error::Io(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                ReadError::Unavailable
            }
            _ => ReadError::Changed,
        })?;
        let metadata = self
            .directory
            .dir_metadata()
            .map_err(|_| ReadError::Unavailable)?;
        if !metadata.is_dir()
            || metadata.dev() != self.summary.device
            || metadata.ino() != self.summary.inode
        {
            return Err(ReadError::Changed);
        }
        cancelled(stop, operation_stop)
    }

    /// Called only after the coordinator observes the original session closed and jobs joined.
    pub(super) fn forget_session(&mut self, session: &str) {
        self.copies.retain(|_, copy| copy.session != session);
        self.cursors.retain(|_, cursor| cursor.session != session);
        self.handles.retain(|_, item| item.session != session);
    }

    pub(super) fn read(
        &mut self,
        session: &str,
        operation: &FolderReadOperation,
        stopped: &AtomicBool,
        operation_stop: &AtomicBool,
    ) -> Result<ReadBatch, ReadError> {
        if !wire::valid_id(session) {
            return Err(ReadError::Unsupported);
        }
        operation.validate().map_err(|_| ReadError::Unsupported)?;
        // Releasing an exact retained copy does not require new root/IO admission.
        if let FolderReadOperation::CloseCopy { token } = operation {
            return self.close_copy(session, token);
        }
        self.check_inner(stopped, operation_stop)?;
        let batch = match operation {
            // Mutating operations validate fully before committing, with no fallible postcommit check.
            FolderReadOperation::List { directory, cursor } => {
                return self.list(
                    session,
                    directory,
                    cursor.as_deref(),
                    stopped,
                    operation_stop,
                );
            }
            FolderReadOperation::OpenCopy { item } => {
                return self.open_copy(session, item, stopped, operation_stop);
            }
            FolderReadOperation::ReadCopy {
                token,
                offset,
                length,
            } => return self.read_copy(session, token, *offset, *length, stopped, operation_stop),
            FolderReadOperation::FinishCopy { token } => {
                return self.finish_copy(session, token, stopped, operation_stop);
            }
            FolderReadOperation::CloseCopy { .. } => {
                unreachable!("cleanup handled before IO admission")
            }
            FolderReadOperation::Stat { item } => {
                let file = self.resolve(session, item, stopped, operation_stop)?;
                let before = stamp(&file)?;
                let entry = self.entry(session, item, &file)?;
                let current = self.resolve(session, item, stopped, operation_stop)?;
                if stamp(&file)? != before || stamp(&current)? != before {
                    return Err(ReadError::Changed);
                }
                ReadBatch {
                    outputs: vec![FolderReadResult::Stat { entry }],
                    bytes: 0,
                }
            }
            FolderReadOperation::ReadRange {
                item,
                offset,
                length,
            } => {
                let mut file = self.resolve(session, item, stopped, operation_stop)?;
                let before = stamp(&file)?;
                if before.identity.directory {
                    return Err(ReadError::Unsupported);
                }
                file.seek(SeekFrom::Start(*offset))
                    .map_err(|_| ReadError::Io)?;
                let batch = read_chunks(&mut file, *offset, *length, stopped, operation_stop)?;
                if stamp(&file)? != before {
                    return Err(ReadError::Changed);
                }
                let current = self.resolve(session, item, stopped, operation_stop)?;
                if stamp(&current)? != before {
                    return Err(ReadError::Changed);
                }
                batch
            }
        };
        self.check_inner(stopped, operation_stop)?;
        Ok(batch)
    }

    fn open_copy(
        &mut self,
        session: &str,
        item: &str,
        stop: &AtomicBool,
        operation_stop: &AtomicBool,
    ) -> Result<ReadBatch, ReadError> {
        if self.copies.len() == MAX_COPIES {
            return Err(ReadError::Unsupported);
        }
        let held = self.resolve(session, item, stop, operation_stop)?;
        let issued = stamp(&held)?;
        if issued.identity.directory {
            return Err(ReadError::Unsupported);
        }
        let next = self
            .next_copy
            .checked_add(1)
            .ok_or(ReadError::Unsupported)?;
        let descriptor = CopyDescriptor {
            token: format!("copy-{}-{}", self.copy_nonce, self.next_copy),
            item: item.into(),
            version: format!("version-{}-{}", self.copy_nonce, self.next_copy),
            size: issued.size,
        };
        descriptor.validate().map_err(|_| ReadError::Unsupported)?;
        let current = self.resolve(session, item, stop, operation_stop)?;
        if stamp(&held)? != issued || stamp(&current)? != issued {
            return Err(ReadError::Changed);
        }
        self.check_inner(stop, operation_stop)?;
        self.copies.insert(
            descriptor.token.clone(),
            CopyRecord {
                session: session.into(),
                descriptor: descriptor.clone(),
                issued,
                held: Some(held),
                offset: 0,
                digest: Sha256::new(),
                completion: None,
            },
        );
        self.next_copy = next;
        Ok(ReadBatch {
            outputs: vec![FolderReadResult::CopyOpened { descriptor }],
            bytes: 0,
        })
    }

    fn read_copy(
        &mut self,
        session: &str,
        token: &str,
        offset: u64,
        length: u32,
        stop: &AtomicBool,
        operation_stop: &AtomicBool,
    ) -> Result<ReadBatch, ReadError> {
        let copy = self
            .copies
            .get(token)
            .filter(|copy| copy.session == session)
            .ok_or(ReadError::Unavailable)?;
        if copy.completion.is_some()
            || copy.offset != offset
            || length == 0
            || length > wire::MAX_READ_BYTES
            || u64::from(length) > copy.descriptor.size.saturating_sub(offset)
        {
            return Err(ReadError::Unsupported);
        }
        let item = copy.descriptor.item.clone();
        let issued = copy.issued;
        let mut digest = copy.digest.clone();
        let current = self.resolve(session, &item, stop, operation_stop)?;
        if stamp(&current)? != issued {
            return Err(ReadError::Changed);
        }
        let copy = self
            .copies
            .get_mut(token)
            .expect("retained copy under exclusive Root owner");
        let held = copy.held.as_mut().ok_or(ReadError::Unavailable)?;
        if stamp(held)? != issued {
            return Err(ReadError::Changed);
        }
        // A cancelled/failed read may move this private FD offset, but the next admitted read seeks
        // the original logical offset. Neither logical progress nor cumulative digest commits early.
        held.seek(SeekFrom::Start(offset))
            .map_err(|_| ReadError::Io)?;
        let batch = read_chunks(held, offset, length, stop, operation_stop)?;
        if batch.bytes != u64::from(length) || stamp(held)? != issued {
            return Err(ReadError::Changed);
        }
        for output in &batch.outputs {
            if let FolderReadResult::Chunk { bytes, .. } = output {
                digest.update(bytes);
            }
        }
        let current = self.resolve(session, &item, stop, operation_stop)?;
        if stamp(&current)? != issued {
            return Err(ReadError::Changed);
        }
        self.check_inner(stop, operation_stop)?;
        let copy = self
            .copies
            .get_mut(token)
            .expect("retained copy under exclusive Root owner");
        copy.offset = offset + batch.bytes; // Bounded by descriptor.size above.
        copy.digest = digest;
        Ok(batch)
    }

    fn finish_copy(
        &mut self,
        session: &str,
        token: &str,
        stop: &AtomicBool,
        operation_stop: &AtomicBool,
    ) -> Result<ReadBatch, ReadError> {
        let copy = self
            .copies
            .get(token)
            .filter(|copy| copy.session == session)
            .ok_or(ReadError::Unavailable)?;
        if let Some(completion) = &copy.completion {
            // This is the recorded observation, not a new read or current-file assertion.
            return Ok(ReadBatch {
                outputs: vec![FolderReadResult::CopyComplete {
                    completion: completion.clone(),
                }],
                bytes: 0,
            });
        }
        if copy.offset != copy.descriptor.size {
            return Err(ReadError::Unsupported);
        }
        let descriptor = copy.descriptor.clone();
        let issued = copy.issued;
        let sha256 = hex::encode(copy.digest.clone().finalize());
        let current = self.resolve(session, &descriptor.item, stop, operation_stop)?;
        if stamp(&current)? != issued {
            return Err(ReadError::Changed);
        }
        let copy = self
            .copies
            .get_mut(token)
            .expect("retained copy under exclusive Root owner");
        let held = copy.held.as_mut().ok_or(ReadError::Unavailable)?;
        if stamp(held)? != issued {
            return Err(ReadError::Changed);
        }
        held.seek(SeekFrom::Start(descriptor.size))
            .map_err(|_| ReadError::Io)?;
        // An actual zero read at the observed end, not size arithmetic, establishes this EOF observation.
        let mut probe = [0u8; 1];
        loop {
            cancelled(stop, operation_stop)?;
            match held.read(&mut probe) {
                Ok(0) => break,
                Ok(_) => return Err(ReadError::Changed),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(ReadError::Io),
            }
        }
        if stamp(held)? != issued {
            return Err(ReadError::Changed);
        }
        let current = self.resolve(session, &descriptor.item, stop, operation_stop)?;
        if stamp(&current)? != issued {
            return Err(ReadError::Changed);
        }
        let completion = CopyComplete {
            token: token.into(),
            version: descriptor.version,
            size: descriptor.size,
            sha256,
            eof: true,
        };
        completion.validate().map_err(|_| ReadError::Unsupported)?;
        self.check_inner(stop, operation_stop)?;
        let copy = self
            .copies
            .get_mut(token)
            .expect("retained copy under exclusive Root owner");
        copy.held = None;
        copy.completion = Some(completion.clone());
        Ok(ReadBatch {
            outputs: vec![FolderReadResult::CopyComplete { completion }],
            bytes: 0,
        })
    }

    fn close_copy(&mut self, session: &str, token: &str) -> Result<ReadBatch, ReadError> {
        self.copies
            .get(token)
            .filter(|copy| copy.session == session)
            .ok_or(ReadError::Unavailable)?;
        self.copies.remove(token);
        Ok(ReadBatch {
            outputs: vec![FolderReadResult::CopyClosed {
                token: token.into(),
            }],
            bytes: 0,
        })
    }

    fn resolve(
        &self,
        session: &str,
        handle: &str,
        stop: &AtomicBool,
        operation_stop: &AtomicBool,
    ) -> Result<File, ReadError> {
        cancelled(stop, operation_stop)?;
        if handle == wire::ROOT_HANDLE {
            return self
                .directory
                .try_clone()
                .map(Dir::into_std_file)
                .map_err(|_| ReadError::Unavailable);
        }
        let item = self
            .handles
            .get(handle)
            .filter(|item| item.session == session)
            .ok_or(ReadError::Unavailable)?;
        self.resolve_item(item, stop, operation_stop)
    }

    fn resolve_item(
        &self,
        item: &Item,
        stop: &AtomicBool,
        operation_stop: &AtomicBool,
    ) -> Result<File, ReadError> {
        let mut directory = self
            .directory
            .try_clone()
            .map_err(|_| ReadError::Unavailable)?;
        for (index, segment) in item.path.iter().enumerate() {
            cancelled(stop, operation_stop)?;
            let file = open_child(&directory, &segment.name)?;
            if stamp(&file)?.identity != segment.identity {
                return Err(ReadError::Changed);
            }
            if index + 1 == item.path.len() {
                // A handle denotes the observed version issued by List, not any later same-inode edit.
                if stamp(&item.held)? != item.issued || stamp(&file)? != item.issued {
                    return Err(ReadError::Changed);
                }
                return Ok(file);
            }
            if !segment.identity.directory {
                return Err(ReadError::Changed);
            }
            directory = Dir::from_std_file(file);
        }
        Err(ReadError::Unavailable)
    }

    fn entry(&self, session: &str, handle: &str, file: &File) -> Result<FolderEntry, ReadError> {
        let value = stamp(file)?;
        let name = if handle == wire::ROOT_HANDLE {
            "Shared folder".to_owned()
        } else {
            let item = self
                .handles
                .get(handle)
                .filter(|item| item.session == session)
                .ok_or(ReadError::Unavailable)?;
            display_name(&item.path.last().ok_or(ReadError::Unavailable)?.name)?
        };
        let entry = FolderEntry {
            handle: handle.into(),
            name,
            directory: value.identity.directory,
            size: (!value.identity.directory).then_some(value.size),
        };
        entry.validate().map_err(|_| ReadError::Unsupported)?;
        Ok(entry)
    }

    fn list(
        &mut self,
        session: &str,
        directory_handle: &str,
        cursor: Option<&str>,
        stop: &AtomicBool,
        operation_stop: &AtomicBool,
    ) -> Result<ReadBatch, ReadError> {
        let file = self.resolve(session, directory_handle, stop, operation_stop)?;
        let before = stamp(&file)?;
        if !before.identity.directory {
            return Err(ReadError::Unsupported);
        }
        // No table/ID mutation until both the entire page and its next cursor are admitted.
        let mut pending = BTreeMap::<String, Item>::new();
        let mut next_id = self.next_id;
        let (handles, offset, prior_next) = if let Some(id) = cursor {
            let page = self
                .cursors
                .get(id)
                .filter(|page| page.session == session && page.directory == directory_handle)
                .ok_or(ReadError::Unavailable)?;
            if page.stamp != before {
                return Err(ReadError::Changed);
            }
            (page.handles.clone(), page.offset, page.next.clone())
        } else {
            let parent_path = if directory_handle == wire::ROOT_HANDLE {
                Vec::new()
            } else {
                self.handles
                    .get(directory_handle)
                    .ok_or(ReadError::Unavailable)?
                    .path
                    .clone()
            };
            if parent_path.len() >= MAX_DEPTH {
                return Err(ReadError::Unsupported);
            }
            let directory = Dir::from_std_file(file.try_clone().map_err(|_| ReadError::Io)?);
            let mut staged = Vec::new();
            let mut names = BTreeSet::new();
            let mut identities = BTreeSet::new();
            for (index, row) in directory.entries().map_err(|_| ReadError::Io)?.enumerate() {
                cancelled(stop, operation_stop)?;
                if index >= MAX_SCAN || staged.len() == MAX_HANDLES {
                    return Err(ReadError::Unsupported);
                }
                let name = row.map_err(|_| ReadError::Io)?.file_name();
                display_name(&name)?;
                if super::folder_upload_linux_io::private_stage(
                    &directory,
                    name.to_str().ok_or(ReadError::Unsupported)?,
                )
                .map_err(|_| ReadError::Unsupported)?
                {
                    continue;
                }
                if !names.insert(name.clone()) {
                    return Err(ReadError::Changed);
                }
                let held = open_child(&directory, &name)?;
                let issued = stamp(&held)?;
                let identity = issued.identity;
                if !identities.insert((identity.device, identity.inode))
                    || identity == before.identity
                    || parent_path
                        .iter()
                        .any(|segment| segment.identity == identity)
                {
                    return Err(ReadError::Unsupported);
                }
                let mut path = parent_path.clone();
                path.push(Segment { name, identity });
                staged.push((path, held, issued));
            }
            staged.sort_by(|(left, _, _), (right, _, _)| {
                left.last().unwrap().name.cmp(&right.last().unwrap().name)
            });
            if stamp(&file)? != before {
                return Err(ReadError::Changed);
            }
            let current = self.resolve(session, directory_handle, stop, operation_stop)?;
            if stamp(&current)? != before {
                return Err(ReadError::Changed);
            }
            self.check_inner(stop, operation_stop)?;
            let mut handles = Vec::with_capacity(staged.len());
            for (path, held, issued) in staged {
                if let Some((id, _)) = self.handles.iter().find(|(_, item)| {
                    item.session == session && item.path == path && item.issued == issued
                }) {
                    handles.push(id.clone());
                } else {
                    if self.handles.len() + pending.len() == MAX_HANDLES {
                        return Err(ReadError::Unsupported);
                    }
                    let id = allocate_id("item", &mut next_id)?;
                    pending.insert(
                        id.clone(),
                        Item {
                            session: session.into(),
                            path,
                            held,
                            issued,
                        },
                    );
                    handles.push(id);
                }
            }
            (handles, 0, None)
        };
        let end = offset.saturating_add(wire::MAX_ENTRIES).min(handles.len());
        let mut entries = Vec::new();
        for handle in handles.get(offset..end).ok_or(ReadError::Changed)? {
            cancelled(stop, operation_stop)?;
            let item = self
                .handles
                .get(handle)
                .or_else(|| pending.get(handle))
                .ok_or(ReadError::Changed)?;
            if item.session != session {
                return Err(ReadError::Unavailable);
            }
            let file = self.resolve_item(item, stop, operation_stop)?;
            let current = stamp(&file)?;
            let entry = FolderEntry {
                handle: handle.clone(),
                name: display_name(&item.path.last().ok_or(ReadError::Changed)?.name)?,
                directory: current.identity.directory,
                size: (!current.identity.directory).then_some(current.size),
            };
            entry.validate().map_err(|_| ReadError::Unsupported)?;
            entries.push(entry);
        }
        if stamp(&file)? != before {
            return Err(ReadError::Changed);
        }
        let current = self.resolve(session, directory_handle, stop, operation_stop)?;
        if stamp(&current)? != before {
            return Err(ReadError::Changed);
        }
        self.check_inner(stop, operation_stop)?;
        let matching = |page: &Cursor| {
            page.session == session
                && page.directory == directory_handle
                && page.stamp == before
                && page.handles == handles
                && page.offset == end
        };
        let mut pending_cursor = None;
        let next_cursor = if end < handles.len() {
            if let Some(existing) = prior_next {
                if !self.cursors.get(&existing).is_some_and(matching) {
                    return Err(ReadError::Changed);
                }
                Some(existing)
            } else if let Some((id, _)) = self.cursors.iter().find(|(_, page)| matching(page)) {
                // Reuse the exact immutable page identity, retaining any already-established next link.
                Some(id.clone())
            } else {
                if self.cursors.len() == MAX_CURSORS {
                    return Err(ReadError::Unsupported);
                }
                let id = allocate_id("page", &mut next_id)?;
                pending_cursor = Some((
                    id.clone(),
                    Cursor {
                        session: session.into(),
                        directory: directory_handle.into(),
                        stamp: before,
                        handles,
                        offset: end,
                        next: None,
                    },
                ));
                Some(id)
            }
        } else {
            None
        };
        cancelled(stop, operation_stop)?;
        self.handles.extend(pending);
        if let Some((id, page)) = pending_cursor {
            self.cursors.insert(id, page);
        }
        if let Some(previous) = cursor {
            // The same serial owner validated this cursor above; no intervening removal is possible.
            self.cursors
                .get_mut(previous)
                .expect("validated original cursor")
                .next = next_cursor.clone();
        }
        self.next_id = next_id;
        Ok(ReadBatch {
            outputs: vec![FolderReadResult::Entries {
                entries,
                next_cursor,
            }],
            bytes: 0,
        })
    }
}

fn allocate_id(prefix: &str, next: &mut u64) -> Result<String, ReadError> {
    let value = *next;
    *next = value.checked_add(1).ok_or(ReadError::Unavailable)?;
    Ok(format!("{prefix}-{value}"))
}
fn cancelled(stop: &AtomicBool, operation_stop: &AtomicBool) -> Result<(), ReadError> {
    if stop.load(Ordering::Acquire) || operation_stop.load(Ordering::Acquire) {
        Err(ReadError::Cancelled)
    } else {
        Ok(())
    }
}
fn display_name(name: &std::ffi::OsStr) -> Result<String, ReadError> {
    let value = name.to_str().ok_or(ReadError::Unsupported)?;
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.len() > 255
        || value.chars().any(char::is_control)
        || value.contains('/')
    {
        return Err(ReadError::Unsupported);
    }
    Ok(value.into())
}
fn open_child(directory: &Dir, name: &std::ffi::OsStr) -> Result<File, ReadError> {
    display_name(name)?;
    let fd = fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| match error {
        rustix::io::Errno::ACCESS | rustix::io::Errno::PERM => ReadError::Unavailable,
        rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR => ReadError::Changed,
        rustix::io::Errno::LOOP => ReadError::Unsupported,
        _ => ReadError::Io,
    })?;
    let file = File::from(fd);
    stamp(&file)?; // Reject devices, FIFOs and sockets before any byte read.
    Ok(file)
}
fn stamp(file: &File) -> Result<Stamp, ReadError> {
    let stat = fs::fstat(file).map_err(|_| ReadError::Io)?;
    let directory = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => true,
        FileType::RegularFile => false,
        _ => return Err(ReadError::Unsupported),
    };
    if stat.st_ino == 0 || stat.st_size < 0 {
        return Err(ReadError::Unsupported);
    }
    Ok(Stamp {
        identity: Identity {
            device: stat.st_dev,
            inode: stat.st_ino,
            directory,
        },
        size: stat.st_size as u64,
        modified: (stat.st_mtime as i128, stat.st_mtime_nsec as i128),
        changed: (stat.st_ctime as i128, stat.st_ctime_nsec as i128),
    })
}
fn read_chunks(
    reader: &mut impl Read,
    offset: u64,
    length: u32,
    stop: &AtomicBool,
    operation_stop: &AtomicBool,
) -> Result<ReadBatch, ReadError> {
    let mut bytes = 0u64;
    let mut outputs = Vec::new();
    while bytes < u64::from(length) {
        cancelled(stop, operation_stop)?;
        let wanted = (u64::from(length) - bytes).min(wire::MAX_CHUNK_BYTES as u64) as usize;
        let mut buffer = vec![0; wanted];
        let mut count = 0;
        let mut eof = false;
        while count < wanted {
            cancelled(stop, operation_stop)?;
            match reader.read(&mut buffer[count..]) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(read) => count += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(ReadError::Io),
            }
        }
        cancelled(stop, operation_stop)?;
        buffer.truncate(count);
        outputs.push(FolderReadResult::Chunk {
            offset: offset.checked_add(bytes).ok_or(ReadError::Unsupported)?,
            bytes: buffer,
            eof,
        });
        bytes += count as u64;
        if eof {
            break;
        }
    }
    cancelled(stop, operation_stop)?;
    Ok(ReadBatch { outputs, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    fn list(
        root: &mut Root,
        session: &str,
        directory: &str,
        cursor: Option<String>,
        stop: &AtomicBool,
    ) -> Result<(Vec<FolderEntry>, Option<String>), ReadError> {
        let batch = root.read(
            session,
            &FolderReadOperation::List {
                directory: directory.into(),
                cursor,
            },
            stop,
            stop,
        )?;
        let mut outputs = batch.outputs;
        match outputs.pop().unwrap() {
            FolderReadResult::Entries {
                entries,
                next_cursor,
            } => Ok((entries, next_cursor)),
            _ => panic!("expected listing"),
        }
    }
    fn content(batch: &ReadBatch) -> Vec<u8> {
        batch
            .outputs
            .iter()
            .flat_map(|output| match output {
                FolderReadResult::Chunk { bytes, .. } => bytes.clone(),
                _ => panic!("expected chunk"),
            })
            .collect()
    }
    fn open_copy(root: &mut Root, session: &str, item: &str, stop: &AtomicBool) -> CopyDescriptor {
        let batch = root
            .read(
                session,
                &FolderReadOperation::OpenCopy { item: item.into() },
                stop,
                stop,
            )
            .unwrap();
        match &batch.outputs[0] {
            FolderReadResult::CopyOpened { descriptor } => descriptor.clone(),
            _ => panic!("expected copy descriptor"),
        }
    }

    #[test]
    fn retained_root_reads_live_bytes_with_scoped_handles_and_actual_eof() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        let path = temp.path().join("nested/file.txt");
        std::fs::write(&path, b"before").unwrap();
        let stop = AtomicBool::new(false);
        let mut root = Root::open(temp.path(), &stop).unwrap();
        assert_eq!(root.summary().selected_path, temp.path());
        let (top, _) = list(&mut root, "session-a", wire::ROOT_HANDLE, None, &stop).unwrap();
        let folder = &top[0].handle;
        let (children, _) = list(&mut root, "session-a", folder, None, &stop).unwrap();
        let item = children[0].handle.clone();
        let operation = FolderReadOperation::ReadRange {
            item: item.clone(),
            offset: 0,
            length: 6,
        };
        let first = root.read("session-a", &operation, &stop, &stop).unwrap();
        assert_eq!(content(&first), b"before");
        assert!(matches!(
            first.outputs.last(),
            Some(FolderReadResult::Chunk { eof: false, .. })
        ));
        assert_eq!(
            root.read("session-b", &operation, &stop, &stop)
                .unwrap_err(),
            ReadError::Unavailable
        );
        let original_copy = open_copy(&mut root, "session-a", &item, &stop);
        let copy_read = FolderReadOperation::ReadCopy {
            token: original_copy.token.clone(),
            offset: 0,
            length: 3,
        };
        assert_eq!(
            root.read("session-b", &copy_read, &stop, &stop)
                .unwrap_err(),
            ReadError::Unavailable
        );
        assert_eq!(
            content(&root.read("session-a", &copy_read, &stop, &stop).unwrap()),
            b"bef"
        );
        assert_eq!(
            root.read("session-a", &copy_read, &stop, &stop)
                .unwrap_err(),
            ReadError::Unsupported
        );
        assert_eq!(
            root.read(
                "session-a",
                &FolderReadOperation::FinishCopy {
                    token: original_copy.token.clone()
                },
                &stop,
                &stop
            )
            .unwrap_err(),
            ReadError::Unsupported
        );
        let digest_before =
            hex::encode(root.copies[&original_copy.token].digest.clone().finalize());
        // A prior issued handle cannot mix observed versions across ranges. Relisting gets current bytes without Sync.
        std::fs::write(&path, b"updated-now").unwrap();
        assert_eq!(
            root.read("session-a", &operation, &stop, &stop)
                .unwrap_err(),
            ReadError::Changed
        );
        assert_eq!(
            root.read(
                "session-a",
                &FolderReadOperation::ReadCopy {
                    token: original_copy.token.clone(),
                    offset: 3,
                    length: 3
                },
                &stop,
                &stop
            )
            .unwrap_err(),
            ReadError::Changed
        );
        assert_eq!(root.copies[&original_copy.token].offset, 3);
        assert_eq!(
            hex::encode(root.copies[&original_copy.token].digest.clone().finalize()),
            digest_before
        );
        root.read(
            "session-a",
            &FolderReadOperation::CloseCopy {
                token: original_copy.token.clone(),
            },
            &stop,
            &stop,
        )
        .unwrap();
        assert!(!root.copies.contains_key(&original_copy.token));
        let (updated, _) = list(&mut root, "session-a", folder, None, &stop).unwrap();
        let current_item = updated[0].handle.clone();
        assert_ne!(current_item, item);
        let second = root
            .read(
                "session-a",
                &FolderReadOperation::ReadRange {
                    item: current_item.clone(),
                    offset: 2,
                    length: 100,
                },
                &stop,
                &stop,
            )
            .unwrap();
        assert_eq!(content(&second), b"dated-now");
        assert_eq!(second.bytes, 9);
        assert!(matches!(
            second.outputs.last(),
            Some(FolderReadResult::Chunk { eof: true, .. })
        ));
        let stat = root
            .read(
                "session-a",
                &FolderReadOperation::Stat { item: current_item },
                &stop,
                &stop,
            )
            .unwrap();
        assert!(
            matches!(&stat.outputs[0], FolderReadResult::Stat { entry } if entry.size == Some(11))
        );
        root.forget_session("session-a");
        assert_eq!(
            root.read("session-a", &operation, &stop, &stop)
                .unwrap_err(),
            ReadError::Unavailable
        );
        assert!(root.handles.is_empty() && root.cursors.is_empty() && root.copies.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"updated-now");
        super::super::folder_upload_linux_io::verify_retained_upload_storage();
    }

    #[test]
    fn symlinks_special_files_and_replacements_do_not_read_another_root() {
        let outer = tempfile::tempdir().unwrap();
        let selected = outer.path().join("selected");
        let outside = outer.path().join("outside");
        std::fs::create_dir(&selected).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"owned-outside-fixture").unwrap();
        let stop = AtomicBool::new(false);
        symlink(&outside, selected.join("link")).unwrap();
        let mut root = Root::open(&selected, &stop).unwrap();
        assert_eq!(
            list(&mut root, "session", wire::ROOT_HANDLE, None, &stop).unwrap_err(),
            ReadError::Unsupported
        );
        std::fs::remove_file(selected.join("link")).unwrap();
        fs::mkfifoat(&root.directory, "pipe", Mode::RUSR | Mode::WUSR).unwrap();
        assert_eq!(
            list(&mut root, "session", wire::ROOT_HANDLE, None, &stop).unwrap_err(),
            ReadError::Unsupported
        );
        std::fs::remove_file(selected.join("pipe")).unwrap();
        std::fs::write(selected.join("file"), b"original").unwrap();
        let (entries, _) = list(&mut root, "session", wire::ROOT_HANDLE, None, &stop).unwrap();
        let operation = FolderReadOperation::ReadRange {
            item: entries[0].handle.clone(),
            offset: 0,
            length: 8,
        };
        let copy = open_copy(&mut root, "session", &entries[0].handle, &stop);
        std::fs::rename(selected.join("file"), selected.join("held-original")).unwrap();
        assert_eq!(
            root.read("session", &operation, &stop, &stop).unwrap_err(),
            ReadError::Changed
        );
        std::fs::write(selected.join("file"), b"replaced").unwrap();
        assert_eq!(
            root.read("session", &operation, &stop, &stop).unwrap_err(),
            ReadError::Changed
        );
        std::fs::rename(&selected, outer.path().join("old-selected")).unwrap();
        std::fs::create_dir(&selected).unwrap();
        assert!(root.check(&stop).is_err());
        assert_eq!(
            root.read(
                "session",
                &FolderReadOperation::Stat {
                    item: wire::ROOT_HANDLE.into()
                },
                &stop,
                &stop
            )
            .unwrap_err(),
            ReadError::Changed
        );
        let stopped = AtomicBool::new(true);
        let close = FolderReadOperation::CloseCopy {
            token: copy.token.clone(),
        };
        assert_eq!(
            root.read("other", &close, &stopped, &stopped).unwrap_err(),
            ReadError::Unavailable
        );
        assert!(root.copies.contains_key(&copy.token));
        root.read("session", &close, &stopped, &stopped).unwrap();
        assert!(root.copies.is_empty());
        assert_eq!(
            root.read("session", &close, &stopped, &stopped)
                .unwrap_err(),
            ReadError::Unavailable
        );
        symlink(&outside, outer.path().join("root-link")).unwrap();
        assert!(Root::open(&outer.path().join("root-link"), &stop).is_err());
        assert_eq!(
            std::fs::read(outside.join("secret")).unwrap(),
            b"owned-outside-fixture"
        );
    }

    #[test]
    fn bounded_pages_retain_identity_and_reject_changed_or_unrepresentable_listings() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..33 {
            std::fs::write(temp.path().join(format!("file-{index:03}")), b"x").unwrap();
        }
        let stop = AtomicBool::new(false);
        let mut root = Root::open(temp.path(), &stop).unwrap();
        let (first, cursor) = list(&mut root, "session", wire::ROOT_HANDLE, None, &stop).unwrap();
        assert_eq!(first.len(), wire::MAX_ENTRIES);
        assert!(cursor.is_some());
        let original_next = root.next_id;
        for _ in 0..MAX_CURSORS + 2 {
            let refreshed = list(&mut root, "session", wire::ROOT_HANDLE, None, &stop).unwrap();
            assert_eq!(refreshed, (first.clone(), cursor.clone()));
            assert_eq!(root.handles.len(), 33);
            assert_eq!(root.cursors.len(), 1);
            assert_eq!(root.next_id, original_next);
        }
        let page = list(
            &mut root,
            "session",
            wire::ROOT_HANDLE,
            cursor.clone(),
            &stop,
        )
        .unwrap();
        assert_eq!(page.0.len(), 1);
        assert!(page.1.is_none());
        assert_eq!(
            list(
                &mut root,
                "session",
                wire::ROOT_HANDLE,
                cursor.clone(),
                &stop
            )
            .unwrap(),
            page
        );
        assert_eq!(
            list(&mut root, "other", wire::ROOT_HANDLE, cursor.clone(), &stop).unwrap_err(),
            ReadError::Unavailable
        );
        std::fs::write(temp.path().join("new-file"), b"x").unwrap();
        assert_eq!(
            list(&mut root, "session", wire::ROOT_HANDLE, cursor, &stop).unwrap_err(),
            ReadError::Changed
        );
        root.forget_session("session");
        assert!(root.handles.is_empty() && root.cursors.is_empty());
        std::fs::write(temp.path().join(OsString::from_vec(vec![0xff])), b"x").unwrap();
        assert_eq!(
            list(&mut root, "session", wire::ROOT_HANDLE, None, &stop).unwrap_err(),
            ReadError::Unsupported
        );
        assert!(root.handles.is_empty());
        let large = tempfile::tempdir().unwrap();
        for index in 0..=MAX_HANDLES {
            std::fs::write(large.path().join(format!("file-{index}")), []).unwrap();
        }
        let mut bounded = Root::open(large.path(), &stop).unwrap();
        assert_eq!(
            list(&mut bounded, "session", wire::ROOT_HANDLE, None, &stop).unwrap_err(),
            ReadError::Unsupported
        );
        assert!(bounded.handles.is_empty()); // No partial page presented as complete or partially adopted.
        let versions = tempfile::tempdir().unwrap();
        for index in 0..33 {
            std::fs::write(versions.path().join(format!("file-{index:03}")), b"x").unwrap();
        }
        let mut capacity = Root::open(versions.path(), &stop).unwrap();
        list(&mut capacity, "session", wire::ROOT_HANDLE, None, &stop).unwrap();
        for length in 2..=MAX_CURSORS {
            std::fs::write(versions.path().join("file-000"), vec![b'x'; length]).unwrap();
            list(&mut capacity, "session", wire::ROOT_HANDLE, None, &stop).unwrap();
        }
        assert_eq!(capacity.cursors.len(), MAX_CURSORS);
        let retained_handles = capacity.handles.len();
        let next_id = capacity.next_id;
        std::fs::write(
            versions.path().join("file-000"),
            vec![b'x'; MAX_CURSORS + 1],
        )
        .unwrap();
        assert_eq!(
            list(&mut capacity, "session", wire::ROOT_HANDLE, None, &stop).unwrap_err(),
            ReadError::Unsupported
        );
        assert_eq!(capacity.handles.len(), retained_handles);
        assert_eq!(capacity.cursors.len(), MAX_CURSORS);
        assert_eq!(capacity.next_id, next_id);
        // Completion records share the finite copy budget; explicit disposal reclaims capacity.
        let empty = tempfile::tempdir().unwrap();
        std::fs::write(empty.path().join("empty"), []).unwrap();
        let mut copies = Root::open(empty.path(), &stop).unwrap();
        let (entries, _) = list(&mut copies, "session", wire::ROOT_HANDLE, None, &stop).unwrap();
        let mut tokens = Vec::new();
        for _ in 0..MAX_COPIES {
            let descriptor = open_copy(&mut copies, "session", &entries[0].handle, &stop);
            let finish = copies
                .read(
                    "session",
                    &FolderReadOperation::FinishCopy {
                        token: descriptor.token.clone(),
                    },
                    &stop,
                    &stop,
                )
                .unwrap();
            assert!(
                matches!(&finish.outputs[0], FolderReadResult::CopyComplete { completion }
                if completion.size == 0 && completion.eof && completion.sha256 == hex::encode(Sha256::digest([])))
            );
            assert!(copies.copies[&descriptor.token].held.is_none());
            tokens.push(descriptor.token);
        }
        let next_copy = copies.next_copy;
        assert_eq!(
            copies
                .read(
                    "session",
                    &FolderReadOperation::OpenCopy {
                        item: entries[0].handle.clone()
                    },
                    &stop,
                    &stop
                )
                .unwrap_err(),
            ReadError::Unsupported
        );
        assert_eq!(copies.next_copy, next_copy);
        copies
            .read(
                "session",
                &FolderReadOperation::CloseCopy {
                    token: tokens[0].clone(),
                },
                &stop,
                &stop,
            )
            .unwrap();
        let replacement = open_copy(&mut copies, "session", &entries[0].handle, &stop);
        assert!(!tokens.contains(&replacement.token));
        copies.forget_session("session");
        assert!(copies.copies.is_empty());
    }

    #[test]
    fn actual_file_short_reads_are_coalesced_and_cancelled_io_is_not_success() {
        struct Limited<'a> {
            file: File,
            calls: usize,
            stop: &'a AtomicBool,
            cancel_after: Option<usize>,
        }
        impl Read for Limited<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                let count = bytes.len().min(7);
                let result = self.file.read(&mut bytes[..count]);
                if self.cancel_after == Some(self.calls) {
                    self.stop.store(true, Ordering::Release);
                }
                result
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        let expected = vec![0x5a; wire::MAX_CHUNK_BYTES + 17];
        std::fs::write(&path, &expected).unwrap();
        let stopped = AtomicBool::new(false);
        let operation_stop = AtomicBool::new(false);
        let mut reader = Limited {
            file: File::open(&path).unwrap(),
            calls: 0,
            stop: &operation_stop,
            cancel_after: None,
        };
        let batch = read_chunks(
            &mut reader,
            0,
            (wire::MAX_CHUNK_BYTES * 2) as u32,
            &stopped,
            &operation_stop,
        )
        .unwrap();
        assert_eq!(batch.outputs.len(), 2);
        assert_eq!(content(&batch), expected);
        assert!(
            matches!(&batch.outputs[0], FolderReadResult::Chunk { bytes, eof: false, .. } if bytes.len() == wire::MAX_CHUNK_BYTES)
        );
        assert!(
            matches!(&batch.outputs[1], FolderReadResult::Chunk { bytes, eof: true, .. } if bytes.len() == 17)
        );
        assert!(reader.calls > 2);
        let mut cancelled_reader = Limited {
            file: File::open(&path).unwrap(),
            calls: 0,
            stop: &operation_stop,
            cancel_after: Some(2),
        };
        assert_eq!(
            read_chunks(&mut cancelled_reader, 0, 100, &stopped, &operation_stop).unwrap_err(),
            ReadError::Cancelled
        );
        assert_eq!(cancelled_reader.calls, 2);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert!(Root::open(temp.path(), &operation_stop).is_err());
        let mut root = Root::open(temp.path(), &stopped).unwrap();
        let (entries, _) = list(&mut root, "session", wire::ROOT_HANDLE, None, &stopped).unwrap();
        let descriptor = open_copy(&mut root, "session", &entries[0].handle, &stopped);
        let read = FolderReadOperation::ReadCopy {
            token: descriptor.token.clone(),
            offset: 0,
            length: wire::MAX_CHUNK_BYTES as u32,
        };
        assert_eq!(
            root.read("session", &read, &stopped, &operation_stop)
                .unwrap_err(),
            ReadError::Cancelled
        );
        assert_eq!(root.copies[&descriptor.token].offset, 0);
        assert_eq!(
            hex::encode(root.copies[&descriptor.token].digest.clone().finalize()),
            hex::encode(Sha256::digest([]))
        );
        operation_stop.store(false, Ordering::Release);
        let first = root
            .read("session", &read, &stopped, &operation_stop)
            .unwrap();
        let second = root
            .read(
                "session",
                &FolderReadOperation::ReadCopy {
                    token: descriptor.token.clone(),
                    offset: wire::MAX_CHUNK_BYTES as u64,
                    length: 17,
                },
                &stopped,
                &operation_stop,
            )
            .unwrap();
        assert_eq!([content(&first), content(&second)].concat(), expected);
        let finish_op = FolderReadOperation::FinishCopy {
            token: descriptor.token.clone(),
        };
        let finished = root
            .read("session", &finish_op, &stopped, &operation_stop)
            .unwrap();
        let completion = match &finished.outputs[0] {
            FolderReadResult::CopyComplete { completion } => completion.clone(),
            _ => panic!("expected completion"),
        };
        assert!(completion.matches(&descriptor) && completion.eof);
        assert_eq!(completion.sha256, hex::encode(Sha256::digest(&expected)));
        assert!(root.copies[&descriptor.token].held.is_none());
        assert_eq!(
            root.read("session", &finish_op, &stopped, &operation_stop)
                .unwrap()
                .outputs,
            finished.outputs
        );
        assert_eq!(
            root.read("session", &read, &stopped, &operation_stop)
                .unwrap_err(),
            ReadError::Unsupported
        );
        root.read(
            "session",
            &FolderReadOperation::CloseCopy {
                token: descriptor.token.clone(),
            },
            &stopped,
            &operation_stop,
        )
        .unwrap();
        assert_eq!(
            root.read("session", &finish_op, &stopped, &operation_stop)
                .unwrap_err(),
            ReadError::Unavailable
        );
        let next = open_copy(&mut root, "session", &entries[0].handle, &stopped);
        assert_ne!(next.token, descriptor.token);
        assert_ne!(next.version, descriptor.version);
        root.forget_session("session");
        assert!(root.copies.is_empty());
    }
}
