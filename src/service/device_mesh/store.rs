//! Linux-only held-directory checkpoint store. No OS route or network operations.
use super::addressing::AddressBook;
use rustix::fd::OwnedFd;
use rustix::fs::{self, FlockOperation, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

#[path = "caller_journal.rs"]
mod caller;
pub(super) use caller::Journal;
#[path = "subnet_checkpoint.rs"]
mod subnet;
pub(super) use subnet::Checkpoint as SubnetCheckpoint;
#[path = "subnet_session_journal.rs"]
mod subnet_sessions;
pub(super) use subnet_sessions::Journal as SubnetSessionJournal;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) use subnet_sessions::{Context as SubnetSessionContext, Intent as SubnetSessionIntent};

pub(super) const DIRECTORY: &str = "device-mesh-v1";
const LOCK: &str = "owner.lock";
const STATE: &str = "checkpoint.json";
const NEXT: &str = "checkpoint.next";
const LIMIT: u64 = 2_097_152;
type Result<T> = std::result::Result<T, String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u8,
    previous: Option<[u8; 32]>,
    book: String,
}

pub(super) struct Store {
    root_path: PathBuf,
    root: OwnedFd,
    directory: OwnedFd,
    lock: OwnedFd,
    account: [u8; 32],
    book: Option<AddressBook>,
    checkpoint: Option<Vec<u8>>,
    ready: bool,
    released: bool,
    caller_pending: bool,
    subnet_pending: bool,
    subnet_expected: Option<subnet::Expected>,
    subnet_sessions_pending: bool,
    subnet_sessions_expected: Option<subnet_sessions::Expected>,
    #[cfg(test)]
    pub(super) fault: Option<Fault>,
}
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    BeforeRename,
    AfterRename,
}

impl Store {
    /// Explicit new opt-in only. No adoption/reinitialization of an existing directory.
    pub(super) fn create(root: &Path, account: [u8; 32], expected: (u64, u64)) -> Result<Self> {
        let parent = open_root(root)?;
        expected_root(&parent, expected)?;
        fs::mkdirat(&parent, DIRECTORY, Mode::from_raw_mode(0o700)).map_err(text)?;
        fs::fsync(&parent).map_err(text)?;
        let directory = fs::openat(&parent, DIRECTORY, dir_flags(), Mode::empty()).map_err(text)?;
        let lock = fs::openat(
            &directory,
            LOCK,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(text)?;
        validate_file(&lock)?;
        if fs::fstat(&lock).map_err(text)?.st_size != 0 {
            return Err("mesh lock marker is not empty".into());
        }
        fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(text)?;
        fs::fsync(&lock)
            .and_then(|()| fs::fsync(&directory))
            .map_err(text)?;
        let mut store = Self {
            root_path: root.to_owned(),
            root: parent,
            directory,
            lock,
            account,
            book: None,
            checkpoint: None,
            ready: false,
            released: false,
            caller_pending: false,
            subnet_pending: false,
            subnet_expected: None,
            subnet_sessions_pending: false,
            subnet_sessions_expected: None,
            #[cfg(test)]
            fault: None,
        };
        store.publish(&AddressBook::create(account))?;
        Ok(store)
    }

    /// Existing only. Partial initialization and malformed bytes are preserved.
    /// A complete staged checkpoint returns a non-admitting owner for explicit recovery.
    pub(super) fn open(root: &Path, account: [u8; 32], expected: (u64, u64)) -> Result<Self> {
        let parent = open_root(root)?;
        expected_root(&parent, expected)?;
        let directory = fs::openat(&parent, DIRECTORY, dir_flags(), Mode::empty()).map_err(text)?;
        let stat = fs::fstat(&directory).map_err(text)?;
        if stat.st_uid != rustix::process::getuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
            return Err("mesh directory ownership/mode differs".into());
        }
        let lock = fs::openat(
            &directory,
            LOCK,
            OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(text)?;
        validate_file(&lock)?;
        if fs::fstat(&lock).map_err(text)?.st_size != 0 {
            return Err("mesh lock marker is not empty".into());
        }
        fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(text)?;
        let mut store = Self {
            root_path: root.to_owned(),
            root: parent,
            directory,
            lock,
            account,
            book: None,
            checkpoint: None,
            ready: false,
            released: false,
            caller_pending: false,
            subnet_pending: false,
            subnet_expected: None,
            subnet_sessions_pending: false,
            subnet_sessions_expected: None,
            #[cfg(test)]
            fault: None,
        };
        store.refresh()?;
        Ok(store)
    }

    pub(super) fn book(&self) -> Result<&AddressBook> {
        if !self.ready {
            return Err("mesh checkpoint recovery is pending".into());
        }
        self.book
            .as_ref()
            .ok_or_else(|| "mesh checkpoint is absent".into())
    }

    pub(super) fn check_named(&self) -> Result<()> {
        if self.released {
            return Err("mesh store owner retired".into());
        }
        let current = open_root(&self.root_path)?;
        same(&current, &self.root)?;
        let child = fs::openat(&current, DIRECTORY, dir_flags(), Mode::empty()).map_err(text)?;
        same(&child, &self.directory)?;
        let lock = fs::openat(
            &child,
            LOCK,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(text)?;
        same(&lock, &self.lock)
    }

    /// Control operation only. Caller closes admission before a possible write.
    /// Synchronous finite I/O has no cancellation point that can release this lock mid-write.
    pub(super) fn commit(&mut self, next: &AddressBook) -> Result<()> {
        self.check_named()?;
        let old = self.book()?.clone();
        if next == &old {
            self.ready = false;
            self.sync_state()?;
            self.ready = true;
            return Ok(());
        }
        if !next.follows(&old) {
            return Err("mesh checkpoint is not an exact monotonic successor".into());
        }
        self.publish(next)
    }

    fn publish(&mut self, next: &AddressBook) -> Result<()> {
        self.ready = false;
        self.check_named()?;
        if read(&self.directory, STATE)? != self.checkpoint {
            return Err("mesh checkpoint changed outside its retained writer".into());
        }
        if read(&self.directory, NEXT)?.is_some() {
            return Err("mesh staged checkpoint retained".into());
        }
        let body = next.encode().map_err(|e| format!("mesh state: {e:?}"))?;
        let value = Checkpoint {
            version: 1,
            previous: self
                .checkpoint
                .as_ref()
                .map(|bytes| Sha256::digest(bytes).into()),
            book: String::from_utf8(body).map_err(text)?,
        };
        let bytes = serde_json::to_vec(&value).map_err(text)?;
        if bytes.len() as u64 > LIMIT {
            return Err("mesh checkpoint exceeds bound".into());
        }
        let fd = fs::openat(
            &self.directory,
            NEXT,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(text)?;
        validate_file(&fd)?;
        let mut file = File::from(fd);
        file.write_all(&bytes).map_err(text)?;
        file.sync_all().map_err(text)?;
        fs::fsync(&self.directory).map_err(text)?;
        self.recover_checkpoint()
    }

    pub(super) fn recover_checkpoint(&mut self) -> Result<()> {
        self.ready = false;
        self.check_named()?;
        let state = read(&self.directory, STATE)?;
        if let Some(staged) = read(&self.directory, NEXT)? {
            let (record, next) = self.decode(&staged)?;
            if record.previous != state.as_ref().map(|bytes| Sha256::digest(bytes).into()) {
                return Err("mesh checkpoint predecessor changed; evidence retained".into());
            }
            match &state {
                Some(bytes) => {
                    let (_, old) = self.decode(bytes)?;
                    if !next.follows(&old) {
                        return Err("invalid staged mesh transition".into());
                    }
                }
                None if next != AddressBook::create(self.account) => {
                    return Err("invalid initial mesh checkpoint".into());
                }
                None => {}
            }
            sync_file(&self.directory, NEXT)?;
            #[cfg(test)]
            self.inject(Fault::BeforeRename)?;
            if state.is_none() {
                fs::renameat_with(
                    &self.directory,
                    NEXT,
                    &self.directory,
                    STATE,
                    fs::RenameFlags::NOREPLACE,
                )
                .map_err(text)?;
            } else {
                fs::renameat(&self.directory, NEXT, &self.directory, STATE).map_err(text)?;
            }
            #[cfg(test)]
            self.inject(Fault::AfterRename)?;
        }
        // Reopen after a visible-but-unconfirmed rename must also establish durability.
        self.sync_state()?;
        self.refresh()
    }

    pub(super) fn release(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        self.ready = false;
        fs::flock(&self.lock, FlockOperation::Unlock).map_err(text)?;
        self.released = true;
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        self.ready = false;
        self.check_named()?;
        let state = read(&self.directory, STATE)?;
        let staged = read(&self.directory, NEXT)?;
        self.book = state
            .as_ref()
            .map(|bytes| self.decode(bytes).map(|(_, book)| book))
            .transpose()?;
        if let Some(bytes) = &staged {
            self.decode(bytes)?;
        }
        self.checkpoint = state;
        if self.book.is_none() && staged.is_none() {
            return Err("incomplete mesh initialization retained".into());
        }
        if staged.is_none() {
            self.sync_state()?;
            self.check_named()?;
            self.ready = true;
        }
        Ok(())
    }

    fn decode(&self, bytes: &[u8]) -> Result<(Checkpoint, AddressBook)> {
        let value: Checkpoint = serde_json::from_slice(bytes).map_err(text)?;
        if value.version != 1 {
            return Err("unsupported mesh checkpoint version".into());
        }
        let book = AddressBook::decode(value.book.as_bytes(), self.account)
            .map_err(|e| format!("mesh state: {e:?}"))?;
        Ok((value, book))
    }
    fn sync_state(&self) -> Result<()> {
        sync_file(&self.directory, STATE)?;
        fs::fsync(&self.directory).map_err(text)?;
        fs::fsync(&self.root).map_err(text)
    }
    #[cfg(test)]
    fn inject(&mut self, point: Fault) -> Result<()> {
        if self.fault == Some(point) {
            self.fault = None;
            Err("injected mesh checkpoint durability failure".into())
        } else {
            Ok(())
        }
    }
}
fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}
fn open_root(path: &Path) -> Result<OwnedFd> {
    if !path.is_absolute() {
        return Err("mesh account directory must be absolute".into());
    }
    let mut fd = fs::open("/", dir_flags(), Mode::empty()).map_err(text)?;
    let mut depth = 0;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                fd = fs::openat(&fd, name, dir_flags(), Mode::empty()).map_err(text)?;
                depth += 1;
            }
            _ => return Err("mesh account path contains unsupported component".into()),
        }
    }
    let stat = fs::fstat(&fd).map_err(text)?;
    if depth == 0 || stat.st_uid != rustix::process::getuid().as_raw() || stat.st_mode & 0o022 != 0
    {
        return Err("mesh account directory is not privately writable by its owner".into());
    }
    Ok(fd)
}
fn same(a: &OwnedFd, b: &OwnedFd) -> Result<()> {
    let a = fs::fstat(a).map_err(text)?;
    let b = fs::fstat(b).map_err(text)?;
    if a.st_dev == b.st_dev && a.st_ino == b.st_ino {
        Ok(())
    } else {
        Err("held mesh account/directory/lock identity changed".into())
    }
}
fn expected_root(fd: &OwnedFd, expected: (u64, u64)) -> Result<()> {
    let stat = fs::fstat(fd).map_err(text)?;
    if (stat.st_dev, stat.st_ino) == expected {
        Ok(())
    } else {
        Err("mesh directory differs from the directory retained before Provider state load".into())
    }
}
fn validate_file(fd: &OwnedFd) -> Result<()> {
    let stat = fs::fstat(fd).map_err(text)?;
    if stat.st_uid != rustix::process::getuid().as_raw()
        || stat.st_mode & 0o170000 != 0o100000
        || stat.st_mode & 0o7777 != 0o600
        || stat.st_nlink != 1
        || stat.st_size < 0
        || stat.st_size as u64 > LIMIT
    {
        return Err("mesh file has unexpected owner/type/mode/link count/size".into());
    }
    Ok(())
}
fn read(directory: &OwnedFd, name: &str) -> Result<Option<Vec<u8>>> {
    let fd = match fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(text(e)),
    };
    validate_file(&fd)?;
    let mut bytes = Vec::new();
    File::from(fd)
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(text)?;
    if bytes.len() as u64 > LIMIT {
        return Err("mesh checkpoint read exceeded bound".into());
    }
    Ok(Some(bytes))
}
fn sync_file(directory: &OwnedFd, name: &str) -> Result<()> {
    let fd = fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(text)?;
    validate_file(&fd)?;
    fs::fsync(&fd).map_err(text)
}
fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}
