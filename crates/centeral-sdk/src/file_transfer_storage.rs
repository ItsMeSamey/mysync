//! Durable filesystem receiver for one-off file transfers.
//!
//! The caller supplies a trusted, user-selected directory that other principals
//! cannot rename or modify while a receiver is open. This adapter does not turn
//! Android document URIs into paths: SAF needs its own storage implementation.
//! A successful chunk call means bytes and the checkpoint are durable; only then
//! may the caller send a Checkpoint. Directory syncing and exclusive hard links
//! must be supported by the destination filesystem. Windows uses write-through
//! namespace publication rather than directory handles. Durability means successful
//! OS-reported flush/write-through completion on a compliant filesystem/device.
//! No unrelated destination
//! is replaced. Windows interrupted commits already visible at the destination
//! remain explicit recovery-required states; identity alone is not durability.

use crate::file_transfer::{
    MAX_CHUNK_BYTES, MAX_JOURNAL_BYTES, ReceiveJournal, ReceiveState, TransferBinding,
    TransferDigest, validate_file_name,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[cfg(test)]
mod storage_observation {
    use std::{cell::RefCell, collections::BTreeMap, time::Instant};

    #[derive(Default, serde::Serialize)]
    pub(super) struct Stage {
        pub(super) calls: u64,
        pub(super) duration_ns: u128,
    }

    pub(super) type Stages = BTreeMap<&'static str, Stage>;

    thread_local! {
        static ACTIVE: RefCell<Option<Stages>> = const { RefCell::new(None) };
    }

    pub(super) fn measure<T>(name: &'static str, operation: impl FnOnce() -> T) -> T {
        if !ACTIVE.with(|active| active.borrow().is_some()) {
            return operation();
        }
        let start = Instant::now();
        let result = operation();
        let elapsed = start.elapsed().as_nanos();
        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            let stage = active.as_mut().unwrap().entry(name).or_default();
            stage.calls += 1;
            stage.duration_ns += elapsed;
        });
        result
    }

    #[cfg(unix)]
    pub(super) fn sample<T>(operation: impl FnOnce() -> T) -> (T, Stages) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                let _ = ACTIVE.with(|active| active.borrow_mut().take());
            }
        }

        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            assert!(active.is_none());
            *active = Some(Stages::new());
        });
        let _reset = Reset;
        let result = measure("total", operation);
        (
            result,
            ACTIVE.with(|active| active.borrow_mut().take().unwrap()),
        )
    }

    #[cfg(unix)]
    pub(super) fn accumulate(totals: &mut Stages, sample: Stages) {
        for (name, stage) in sample {
            let total = totals.entry(name).or_default();
            total.calls += stage.calls;
            total.duration_ns += stage.duration_ns;
        }
    }
}

macro_rules! storage_stage {
    ($name:literal, $operation:expr) => {{
        #[cfg(test)]
        {
            storage_observation::measure($name, || $operation)
        }
        #[cfg(not(test))]
        {
            $operation
        }
    }};
}

/// Maximum chunks in one durable batch; matches the existing sender credit bound.
/// This is a local storage bound, not a change to transfer wire limits.
pub const MAX_DURABLE_BATCH_CHUNKS: usize = 16;

const JOURNAL: &str = "journal.json";
const NEXT_JOURNAL: &str = "journal.next";
const PARTIAL: &str = "payload.partial";
const LOCK: &str = "receiver.lock";
#[cfg(windows)]
const PUBLISH_LINK: &str = "publish.next";
#[cfg(windows)]
const ROOT_GATE: &str = ".centeral-receive.lock";
#[cfg(windows)]
const ROOT_GATE_INITIAL: &str = ".centeral-receive.lock.initial";
#[cfg(windows)]
const ROOT_GATE_MARKER: &[u8] = b"CENTERAL-RECEIVE-GATE-1\n";

fn invalid(message: &'static str) -> Error {
    Error::Protocol(message.into())
}

fn recovery_required() -> Error {
    Error::Rejected {
        code: "transfer_commit_recovery_required".into(),
        message: "The destination commit may have completed. Preserve both files and resolve the saved commit intent before retrying.".into(),
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageJournal {
    version: u8,
    receive: ReceiveJournal,
    // Written before linking. Recovery requires either durable absence of the
    // destination or positive identity with the retained staging hard link.
    commit_name: Option<String>,
}

fn valid_destination(name: &str) -> bool {
    #[cfg(windows)]
    {
        // Windows also recognizes superscript 1, 2 and 3 in DOS device names,
        // including names with extensions. Reject before persisting commit intent.
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|number| matches!(number, "\u{b9}" | "\u{b2}" | "\u{b3}"))
        {
            return false;
        }
    }
    validate_file_name(name)
}

impl StorageJournal {
    fn validate(&self, expected: &TransferBinding) -> Result<()> {
        if self.version != 1 || &self.receive.binding != expected {
            return Err(invalid("file transfer resume identity changed"));
        }
        self.receive.validate()?;
        if let Some(name) = &self.commit_name {
            if !valid_destination(name)
                || !matches!(
                    self.receive.state,
                    ReceiveState::Verified | ReceiveState::Committed
                )
            {
                return Err(invalid("invalid file transfer commit intent"));
            }
        } else if self.receive.state == ReceiveState::Committed {
            return Err(invalid("committed file transfer has no destination name"));
        }
        Ok(())
    }

    fn encode(&self) -> Result<Vec<u8>> {
        self.validate(&self.receive.binding)?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_JOURNAL_BYTES {
            return Err(invalid("file transfer storage journal is too large"));
        }
        Ok(bytes)
    }
}

/// One process owns a transfer until this value is dropped. Errors after disk
/// mutation require reopening; no uncertain checkpoint is acknowledged.
pub struct FileReceiver {
    root: PathBuf,
    stage: PathBuf,
    _lock: File,
    partial: Option<File>,
    journal: StorageJournal,
    digest: TransferDigest,
    reopen_required: bool,
}

impl FileReceiver {
    /// Creates a new offer without accepting any bytes. Reusing an existing
    /// transfer ID fails rather than replacing its journal or partial data.
    pub fn create(root: &Path, binding: TransferBinding) -> Result<Self> {
        binding.validate()?;
        let root = trusted_root(root)?;
        let stage = root.join(format!(".centeral-transfer-{}", binding.offer.id));
        let journal = StorageJournal {
            version: 1,
            receive: ReceiveJournal::offered(binding)?,
            commit_name: None,
        };
        #[cfg(windows)]
        let (lock, partial) = create_windows_stage(&root, &stage, &journal)?;
        #[cfg(not(windows))]
        let (lock, partial) = {
            sync_directory(&root)?;
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&stage)?;
            sync_directory(&root)?;
            let lock = create_private(&stage.join(LOCK))?;
            fs2::FileExt::try_lock_exclusive(&lock)?;
            let partial = create_private(&stage.join(PARTIAL))?;
            partial.sync_all()?;
            persist(&stage, &journal)?;
            (lock, partial)
        };
        Ok(Self {
            root,
            stage,
            _lock: lock,
            partial: Some(partial),
            journal,
            digest: TransferDigest::default(),
            reopen_required: false,
        })
    }

    /// Resumes only the exact authenticated binding. On Unix, an interrupted
    /// commit is resolved using the retained staging file's device/inode identity.
    /// Other unresolved cases remain explicit errors; this method never deletes
    /// the destination or infers its ownership from contents or mere existence.
    pub fn reopen(root: &Path, binding: &TransferBinding) -> Result<Self> {
        Self::reopen_checked(root, binding, false, || Ok(()))
    }

    /// Reserve the selected destination after authenticating its locked stage
    /// and before recovery can publish files or clear acknowledged staging.
    pub fn reopen_with_reservation(
        root: &Path,
        binding: &TransferBinding,
        reserve: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        Self::reopen_checked(root, binding, false, reserve)
    }

    /// Reacquire a fully initialized stage before the caller has accepted the
    /// remote session. Ambiguous writes and existing payloads are preserved.
    pub fn reopen_initialization(root: &Path, binding: &TransferBinding) -> Result<Self> {
        Self::reopen_checked(root, binding, true, || Ok(()))
    }

    fn reopen_checked(
        root: &Path,
        binding: &TransferBinding,
        initializing: bool,
        reserve: impl FnOnce() -> Result<()>,
    ) -> Result<Self> {
        binding.validate()?;
        let root = trusted_root(root)?;
        let stage = root.join(format!(".centeral-transfer-{}", binding.offer.id));
        #[cfg(windows)]
        let root_gate = open_windows_root_gate(&root.join(ROOT_GATE))?;
        require_directory(&stage)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&stage)?.permissions().mode() & 0o077 != 0 {
                return Err(invalid("file transfer staging directory is not private"));
            }
        }
        let lock = open_regular(&stage.join(LOCK), true)?;
        fs2::FileExt::try_lock_exclusive(&lock)?;
        // Initialization is complete and the per-transfer lock is held. Do not
        // serialize unrelated transfers while loading/rehashing this one.
        #[cfg(windows)]
        drop(root_gate);
        let mut journal = read_storage_journal(&stage.join(JOURNAL), binding)?;
        if initializing {
            if journal.commit_name.is_some()
                || journal.receive.next_offset != 0
                || !matches!(
                    journal.receive.state,
                    ReceiveState::Offered | ReceiveState::Receiving
                )
                || open_regular(&stage.join(PARTIAL), false)?.metadata()?.len() != 0
            {
                return Err(invalid(
                    "original receiver has progressed beyond initialization",
                ));
            }
            for entry in fs::read_dir(&stage)? {
                let name = entry?.file_name();
                if name == NEXT_JOURNAL {
                    let staged = read_storage_journal(&stage.join(NEXT_JOURNAL), binding)?;
                    if staged.commit_name.is_some()
                        || staged.receive.next_offset != 0
                        || staged.receive.state != ReceiveState::Receiving
                    {
                        return Err(invalid(
                            "receiver initialization contains an unresolved checkpoint",
                        ));
                    }
                } else if name != PARTIAL && name != JOURNAL && name != LOCK {
                    return Err(invalid("receiver initialization contains unresolved files"));
                }
            }
        }
        reserve()?;
        // A terminal journal rename may have succeeded before its directory
        // sync failed. Seal that state before deleting its still-owned partial.
        seal_reopened_journal(&stage, &journal)?;
        if journal.commit_name.is_some() && journal.receive.state != ReceiveState::Committed {
            recover_commit(&root, &stage, &mut journal)?;
        }
        let terminal = matches!(
            journal.receive.state,
            ReceiveState::Committed | ReceiveState::Rejected | ReceiveState::Cancelled
        );
        let mut digest = TransferDigest::default();
        let partial = if terminal {
            remove_regular_if_present(&stage.join(PARTIAL))?;
            None
        } else {
            let mut file = open_regular(&stage.join(PARTIAL), true)?;
            if file.metadata()?.len() < journal.receive.next_offset {
                return Err(invalid("file transfer checkpoint exceeds staged bytes"));
            }
            file.set_len(journal.receive.next_offset)?;
            file.sync_all()?;
            digest = digest_file(&mut file)?;
            if journal.receive.state == ReceiveState::Verified {
                digest.verify(&journal.receive.binding.offer)?;
            }
            Some(file)
        };
        // A preceding writer may have renamed this journal but failed its
        // directory sync. Do not acknowledge that recovered checkpoint until
        // the journal name (and any cleanup above) is durable now.
        #[cfg(not(windows))]
        sync_directory(&stage)?;
        #[cfg(windows)]
        persist(&stage, &journal)?;
        Ok(Self {
            root,
            stage,
            _lock: lock,
            partial,
            journal,
            digest,
            reopen_required: false,
        })
    }

    pub fn checkpoint(&self) -> &ReceiveJournal {
        &self.journal.receive
    }

    /// Present only after the durable committed state, not merely a link intent.
    pub fn committed_path(&self) -> Option<PathBuf> {
        (self.journal.receive.state == ReceiveState::Committed)
            .then(|| {
                self.journal
                    .commit_name
                    .as_ref()
                    .map(|name| self.root.join(name))
            })
            .flatten()
    }

    pub fn accept(&mut self) -> Result<()> {
        self.ensure_usable()?;
        let mut next = self.journal.clone();
        next.receive.accept()?;
        self.persist_next(next)
    }

    pub fn reject(&mut self) -> Result<()> {
        self.ensure_usable()?;
        let mut next = self.journal.clone();
        next.receive.reject()?;
        self.persist_next(next)?;
        self.remove_partial()
    }

    pub fn cancel(&mut self) -> Result<()> {
        self.ensure_usable()?;
        let mut next = self.journal.clone();
        next.receive.cancel()?;
        self.persist_next(next)?;
        self.remove_partial()
    }

    /// Returns the durable next offset. A duplicate/out-of-order chunk is an
    /// error and never rewrites the acknowledged prefix.
    pub fn write_chunk(&mut self, offset: u64, bytes: &[u8]) -> Result<u64> {
        self.ensure_usable()?;
        self.journal.receive.check_chunk(offset, bytes.len())?;
        let mut next = self.journal.clone();
        next.receive.checkpoint_chunk(offset, bytes.len())?;
        self.reopen_required = true;
        let file = self
            .partial
            .as_mut()
            .ok_or_else(|| invalid("file transfer has no staged file"))?;
        if file.metadata()?.len() != offset {
            return Err(invalid("file transfer staged length changed"));
        }
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        persist(&self.stage, &next)?;
        self.digest.update(bytes)?;
        self.journal = next;
        self.reopen_required = false;
        Ok(self.journal.receive.next_offset)
    }

    /// Durably stores one already-available contiguous batch and returns every
    /// original chunk boundary in order. Send each corresponding Checkpoint only
    /// after success: existing senders require each boundary, not a cumulative ACK.
    ///
    /// The entire batch is validated before mutation. Any later error requires
    /// reopening and yields no acknowledgeable result. Recovery keeps the durable
    /// journal prefix and discards an uncheckpointed suffix, as for `write_chunk`.
    /// Callers must flush available chunks without waiting for this maximum or
    /// Finish; a legacy sender can wait for its first checkpoint before sending on.
    pub fn write_chunks(&mut self, chunks: &[(u64, &[u8])]) -> Result<Vec<u64>> {
        self.ensure_usable()?;
        if chunks.is_empty() || chunks.len() > MAX_DURABLE_BATCH_CHUNKS {
            return Err(invalid(
                "file transfer durable batch size is not admissible",
            ));
        }
        let mut next = self.journal.clone();
        let mut checkpoints = Vec::with_capacity(chunks.len());
        for &(offset, bytes) in chunks {
            next.receive.checkpoint_chunk(offset, bytes.len())?;
            checkpoints.push(next.receive.next_offset);
        }
        self.reopen_required = true;
        let file = self
            .partial
            .as_mut()
            .ok_or_else(|| invalid("file transfer has no staged file"))?;
        if file.metadata()?.len() != self.journal.receive.next_offset {
            return Err(invalid("file transfer staged length changed"));
        }
        storage_stage!("payload_seek_write", {
            file.seek(SeekFrom::Start(self.journal.receive.next_offset))?;
            for &(_, bytes) in chunks {
                file.write_all(bytes)?;
            }
            Ok::<(), std::io::Error>(())
        })?;
        storage_stage!("payload_sync", file.sync_all())?;
        persist(&self.stage, &next)?;
        storage_stage!("payload_digest", {
            for &(_, bytes) in chunks {
                self.digest.update(bytes)?;
            }
            Ok::<(), Error>(())
        })?;
        self.journal = next;
        self.reopen_required = false;
        Ok(checkpoints)
    }

    pub fn finish(&mut self) -> Result<()> {
        self.ensure_usable()?;
        let mut next = self.journal.clone();
        next.receive.verified(&self.digest)?;
        self.persist_next(next)
    }

    /// Save under a user-selected basename in the original receiving directory.
    /// The exclusive hard link is never an overwrite. A crash after its intent
    /// and before the committed checkpoint is reconciled by `reopen` when the
    /// filesystem supplies sufficient positive identity evidence.
    pub fn commit(&mut self, selected_name: &str) -> Result<PathBuf> {
        self.ensure_usable()?;
        if self.journal.receive.state != ReceiveState::Verified || !valid_destination(selected_name)
        {
            return Err(invalid(
                "file transfer is not verified or destination name is invalid",
            ));
        }
        let destination = self.root.join(selected_name);
        #[cfg(windows)]
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination exists",
                )
                .into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut intent = self.journal.clone();
        intent.commit_name = Some(selected_name.into());
        self.persist_next(intent)?;
        self.reopen_required = true;
        #[cfg(windows)]
        publish_windows_destination(&self.stage, &destination)?;
        #[cfg(not(windows))]
        {
            match fs::hard_link(self.stage.join(PARTIAL), &destination) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let mut next = self.journal.clone();
                    next.commit_name = None;
                    persist(&self.stage, &next)?;
                    self.journal = next;
                    self.reopen_required = false;
                    return Err(error.into());
                }
                Err(error) => return Err(error.into()),
            }
            sync_directory(&self.root)?;
        }
        let mut next = self.journal.clone();
        next.receive.committed()?;
        persist(&self.stage, &next)?;
        self.journal = next;
        self.reopen_required = false;
        self.remove_partial()?;
        Ok(destination)
    }

    fn ensure_usable(&self) -> Result<()> {
        if self.journal.commit_name.is_some()
            && self.journal.receive.state != ReceiveState::Committed
        {
            return Err(recovery_required());
        }
        if self.reopen_required {
            return Err(invalid(
                "reopen file transfer after an interrupted storage operation",
            ));
        }
        Ok(())
    }

    fn persist_next(&mut self, next: StorageJournal) -> Result<()> {
        self.reopen_required = true;
        persist(&self.stage, &next)?;
        self.journal = next;
        self.reopen_required = false;
        Ok(())
    }

    fn remove_partial(&mut self) -> Result<()> {
        self.reopen_required = true;
        self.partial.take();
        remove_regular_if_present(&self.stage.join(PARTIAL))?;
        // On Windows the terminal journal is already durable. A partial name
        // resurrected after power loss is inert and removed again on reopen.
        #[cfg(not(windows))]
        sync_directory(&self.stage)?;
        self.reopen_required = false;
        Ok(())
    }
}

fn read_storage_journal(path: &Path, binding: &TransferBinding) -> Result<StorageJournal> {
    let mut bytes = Vec::new();
    open_regular(path, false)?
        .take((MAX_JOURNAL_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_JOURNAL_BYTES {
        return Err(invalid("file transfer storage journal is too large"));
    }
    let journal: StorageJournal = serde_json::from_slice(&bytes)
        .map_err(|_| invalid("invalid file transfer storage journal"))?;
    journal.validate(binding)?;
    Ok(journal)
}

fn require_directory(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_dir() {
        return Err(invalid(
            "file transfer directory must be an ordinary directory",
        ));
    }
    Ok(())
}

fn digest_file(file: &mut File) -> Result<TransferDigest> {
    file.seek(SeekFrom::Start(0))?;
    let mut digest = TransferDigest::default();
    let mut buffer = [0u8; MAX_CHUNK_BYTES];
    loop {
        let length = file.read(&mut buffer)?;
        if length == 0 {
            return Ok(digest);
        }
        digest.update(&buffer[..length])?;
    }
}

#[cfg(unix)]
fn recover_commit(root: &Path, stage: &Path, journal: &mut StorageJournal) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let name = journal.commit_name.as_ref().ok_or_else(recovery_required)?;
    let partial_path = stage.join(PARTIAL);
    match fs::symlink_metadata(&partial_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Err(recovery_required()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(recovery_required());
        }
        Err(error) => return Err(error.into()),
    }
    let mut partial = open_regular(&partial_path, true)?;
    if partial.metadata()?.len() != journal.receive.binding.offer.size {
        return Err(invalid("pending commit staged length changed"));
    }
    digest_file(&mut partial)?.verify(&journal.receive.binding.offer)?;
    let destination_path = root.join(name);
    let destination = match fs::symlink_metadata(&destination_path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            Some(open_regular(&destination_path, false)?)
        }
        Ok(_) => return Err(destination_collision()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut next = journal.clone();
    if let Some(destination) = destination {
        let staged = partial.metadata()?;
        let saved = destination.metadata()?;
        if staged.dev() != saved.dev() || staged.ino() != saved.ino() {
            return Err(destination_collision());
        }
        partial.sync_all()?;
        destination.sync_all()?;
        sync_directory(root)?;
        next.receive.committed()?;
    } else {
        partial.sync_all()?;
        // Make the observed absence durable before clearing the link intent.
        sync_directory(root)?;
        next.commit_name = None;
    }
    persist(stage, &next)?;
    *journal = next;
    Ok(())
}

#[cfg(any(unix, windows))]
fn destination_collision() -> Error {
    Error::Rejected {
        code: "transfer_destination_collision".into(),
        message: "The selected destination is not the retained transfer file. Both entries were preserved for explicit recovery.".into(),
    }
}

#[cfg(not(any(unix, windows)))]
fn recover_commit(_root: &Path, _stage: &Path, _journal: &mut StorageJournal) -> Result<()> {
    Err(recovery_required())
}

fn trusted_root(root: &Path) -> Result<PathBuf> {
    require_directory(root)?;
    Ok(root.canonicalize()?)
}

fn require_regular(path: &Path) -> Result<()> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid(
            "file transfer storage entry must be a regular file",
        ));
    }
    Ok(())
}

fn open_regular(path: &Path, writable: bool) -> Result<File> {
    require_regular(path)?;
    Ok(OpenOptions::new().read(true).write(writable).open(path)?)
}

fn create_private(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn remove_regular_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(fs::remove_file(path)?),
        Ok(_) => Err(invalid("refusing to remove a nonregular transfer entry")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(all(test, not(windows)))]
thread_local! {
    static DIRECTORY_SYNC_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DIRECTORY_SYNC_UNAVAILABLE_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(not(windows))]
fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(test)]
    if DIRECTORY_SYNC_UNAVAILABLE.with(std::cell::Cell::get)
        || DIRECTORY_SYNC_UNAVAILABLE_PATH
            .with(|selected| selected.borrow().as_deref() == Some(path))
    {
        return Err(std::io::Error::other("injected directory sync failure").into());
    }
    // Fail explicitly on filesystems/platforms without durable directory sync;
    // do not acknowledge durable receipt on a weaker fallback.
    File::open(path)?.sync_all()?;
    Ok(())
}

fn persist(stage: &Path, journal: &StorageJournal) -> Result<()> {
    let bytes = storage_stage!("journal_encode", journal.encode())?;
    let temporary = stage.join(NEXT_JOURNAL);
    let mut file = storage_stage!("journal_create", create_private(&temporary))?;
    storage_stage!("journal_write", file.write_all(&bytes))?;
    storage_stage!("journal_sync", file.sync_all())?;
    drop(file);
    #[cfg(windows)]
    {
        storage_stage!(
            "journal_publish",
            atomicwrites::replace_atomic(&temporary, &stage.join(JOURNAL))
        )?;
        #[cfg(test)]
        WINDOWS_FAIL_AFTER_JOURNAL.with(|selected| {
            if selected.borrow().as_deref() == Some(stage) {
                Err(std::io::Error::other(
                    "injected failure after journal publication",
                ))
            } else {
                Ok(())
            }
        })?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        storage_stage!(
            "journal_publish",
            fs::rename(&temporary, stage.join(JOURNAL))
        )?;
        storage_stage!("journal_directory_sync", sync_directory(stage))
    }
}

fn seal_reopened_journal(stage: &Path, journal: &StorageJournal) -> Result<()> {
    #[cfg(not(windows))]
    {
        let _ = journal;
        sync_directory(stage)?;
        remove_regular_if_present(&stage.join(NEXT_JOURNAL))
    }
    #[cfg(windows)]
    {
        // Binding and state were authenticated before this helper. Re-publish
        // the loaded checkpoint with write-through before acknowledging it or
        // deleting a terminal partial; no directory-flush substitute is assumed.
        remove_regular_if_present(&stage.join(NEXT_JOURNAL))?;
        persist(stage, journal)
    }
}

/// One persistent hidden coordination file per receiving directory. Never
/// unlink/recreate it: another process could still hold the previous inode.
/// It protects only stage publication and acquiring the per-transfer lock.
#[cfg(windows)]
fn windows_root_gate(root: &Path) -> Result<File> {
    let path = root.join(ROOT_GATE);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            initialize_windows_root_gate(root, &path)?;
        }
        Err(error) => return Err(error.into()),
    }
    open_windows_root_gate(&path)
}

#[cfg(windows)]
fn open_windows_root_gate(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    require_regular(path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE; deny delete/rename.
        .open(path)?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    if file.metadata()?.len() != ROOT_GATE_MARKER.len() as u64 {
        return Err(invalid(
            "receiving directory coordination marker is incomplete or conflicts with an existing file",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut marker = vec![0; ROOT_GATE_MARKER.len()];
    file.read_exact(&mut marker)?;
    if marker != ROOT_GATE_MARKER {
        return Err(invalid(
            "receiving directory coordination marker is incomplete or conflicts with an existing file",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
fn initialize_windows_root_gate(root: &Path, path: &Path) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    // Publish only a complete marker. An empty canonical marker permits a
    // concurrent opener to strand both initializers before either writes it.
    let initial = root.join(ROOT_GATE_INITIAL);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(3)
        .attributes(0x0000_0002) // FILE_ATTRIBUTE_HIDDEN on creation only.
        .open(&initial)?;
    // Another initializer may have published between our absence observation
    // and acquiring the now-free initial name. Remove only the empty file this
    // invocation just created; never adopt or delete a pre-existing initial.
    match fs::symlink_metadata(path) {
        Ok(_) => {
            drop(file);
            fs::remove_file(&initial)?;
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    file.write_all(ROOT_GATE_MARKER)?;
    file.sync_all()?;
    drop(file);
    // No replacement. Unknown failures retain their exact initialization debt.
    atomicwrites::move_atomic(&initial, path)?;
    Ok(())
}

#[cfg(windows)]
fn create_windows_stage(
    root: &Path,
    stage: &Path,
    journal: &StorageJournal,
) -> Result<(File, File)> {
    let _root_gate = windows_root_gate(root)?;
    let initializing = root.join(format!(
        ".centeral-transfer-{}.initializing",
        journal.receive.binding.offer.id
    ));
    // Never reuse/delete an interrupted initialization or an existing transfer.
    match fs::symlink_metadata(stage) {
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "transfer stage exists",
            )
            .into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::create_dir(&initializing)?;
    let lock_next = initializing.join("receiver.lock.initial");
    let lock = create_private(&lock_next)?;
    lock.sync_all()?;
    drop(lock);
    atomicwrites::move_atomic(&lock_next, &initializing.join(LOCK))?;
    let partial_next = initializing.join("payload.initial");
    let partial = create_private(&partial_next)?;
    partial.sync_all()?;
    drop(partial);
    atomicwrites::move_atomic(&partial_next, &initializing.join(PARTIAL))?;
    persist(&initializing, journal)?;
    // No file handle under initializing remains open here. The root gate is
    // outside that tree and excludes another new receiver until stage locking.
    atomicwrites::move_atomic(&initializing, stage)?;
    let lock = open_regular(&stage.join(LOCK), true)?;
    fs2::FileExt::try_lock_exclusive(&lock)?;
    let mut saved = Vec::new();
    open_regular(&stage.join(JOURNAL), false)?
        .take((MAX_JOURNAL_BYTES + 1) as u64)
        .read_to_end(&mut saved)?;
    if saved != journal.encode()? {
        return Err(invalid(
            "new receiving stage journal changed during publication",
        ));
    }
    let partial = open_regular(&stage.join(PARTIAL), true)?;
    if partial.metadata()?.len() != 0 {
        return Err(invalid("new receiving stage payload is not empty"));
    }
    Ok((lock, partial))
}

#[cfg(windows)]
fn windows_same_open_file(left: &Path, right: &Path) -> Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    require_regular(left)?;
    require_regular(right)?;
    // Deny deletion/renaming while path-based FileIdInfo queries run. Both
    // handles remain held across both queries. Existing trusted-root ownership
    // excludes parent-path replacement and a second writer throughout recovery.
    let open = |path: &Path| OpenOptions::new().read(true).share_mode(3).open(path);
    let _left = open(left)?;
    let _right = open(right)?;
    let left_id = file_id::get_high_res_file_id(left)?;
    let right_id = file_id::get_high_res_file_id(right)?;
    match (left_id, right_id) {
        (file_id::FileId::HighRes { .. }, file_id::FileId::HighRes { .. }) => {
            Ok(left_id == right_id)
        }
        _ => Err(recovery_required()),
    }
}

#[cfg(windows)]
fn publish_windows_destination(stage: &Path, destination: &Path) -> Result<()> {
    let partial = stage.join(PARTIAL);
    let mut file = open_regular(&partial, true)?;
    file.flush()?;
    file.sync_all()?;
    let temporary = stage.join(PUBLISH_LINK);
    match fs::symlink_metadata(&temporary) {
        Ok(metadata) if metadata.file_type().is_file() => {
            if !windows_same_open_file(&partial, &temporary)? {
                return Err(recovery_required());
            }
        }
        Ok(_) => return Err(recovery_required()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::hard_link(&partial, &temporary)?
        }
        Err(error) => return Err(error.into()),
    }
    // No replacement flag. A competing destination creation is an error and
    // never an overwrite. The original partial remains the identity witness.
    atomicwrites::move_atomic(&temporary, destination)?;
    Ok(())
}

#[cfg(windows)]
fn recover_commit(root: &Path, stage: &Path, journal: &mut StorageJournal) -> Result<()> {
    let name = journal.commit_name.as_ref().ok_or_else(recovery_required)?;
    let partial_path = stage.join(PARTIAL);
    let mut partial = open_regular(&partial_path, true)?;
    if partial.metadata()?.len() != journal.receive.binding.offer.size {
        return Err(invalid("pending commit staged length changed"));
    }
    digest_file(&mut partial)?.verify(&journal.receive.binding.offer)?;
    let destination = root.join(name);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_file() => {
            if !windows_same_open_file(&partial_path, &destination)? {
                return Err(destination_collision());
            }
            // Positive identity does not prove that an interrupted move reached
            // durable storage. Do not replace a name after releasing proof
            // handles or pretend a same-inode rename is a documented reseal.
            return Err(recovery_required());
        }
        Ok(_) => return Err(destination_collision()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // The persisted intent and retained partial authorize finishing an absent
    // destination exclusively. Success is a new write-through publication.
    publish_windows_destination(stage, &destination)?;
    let mut next = journal.clone();
    next.receive.committed()?;
    persist(stage, &next)?;
    *journal = next;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::file_transfer::TransferOffer;

    fn binding(bytes: &[u8]) -> TransferBinding {
        let mut digest = TransferDigest::default();
        digest.update(bytes).unwrap();
        TransferBinding {
            app_id: "com.example.send".into(),
            local_account: "11".repeat(32),
            peer_account: "22".repeat(32),
            peer_device: "33".repeat(32),
            offer: TransferOffer::new("received.txt".into(), bytes.len() as u64, digest.sha256())
                .unwrap(),
        }
    }

    struct DirectorySyncUnavailable;

    impl DirectorySyncUnavailable {
        fn enter() -> Self {
            DIRECTORY_SYNC_UNAVAILABLE.with(|flag| assert!(!flag.replace(true)));
            Self
        }
    }

    impl Drop for DirectorySyncUnavailable {
        fn drop(&mut self) {
            DIRECTORY_SYNC_UNAVAILABLE.with(|flag| flag.set(false));
        }
    }

    struct SelectedDirectorySyncUnavailable;

    impl SelectedDirectorySyncUnavailable {
        fn enter(path: &Path) -> Self {
            DIRECTORY_SYNC_UNAVAILABLE_PATH.with(|selected| {
                assert!(
                    selected
                        .borrow_mut()
                        .replace(path.canonicalize().unwrap())
                        .is_none()
                );
            });
            Self
        }
    }

    impl Drop for SelectedDirectorySyncUnavailable {
        fn drop(&mut self) {
            DIRECTORY_SYNC_UNAVAILABLE_PATH.with(|selected| {
                selected.borrow_mut().take();
            });
        }
    }

    fn interrupted_commit(root: &Path, linked: bool) -> (TransferBinding, PathBuf) {
        let binding = binding(b"abc");
        let mut receiver = FileReceiver::create(root, binding.clone()).unwrap();
        receiver.accept().unwrap();
        receiver.write_chunk(0, b"abc").unwrap();
        receiver.finish().unwrap();
        let stage = receiver.stage.clone();
        let mut intent = receiver.journal.clone();
        intent.commit_name = Some("chosen.txt".into());
        persist(&stage, &intent).unwrap();
        if linked {
            fs::hard_link(stage.join(PARTIAL), root.join("chosen.txt")).unwrap();
        }
        drop(receiver);
        (binding, stage)
    }

    #[test]
    fn failed_reservation_precedes_recovery_of_an_already_linked_delivery() {
        let root = tempfile::tempdir().unwrap();
        let (binding, stage) = interrupted_commit(root.path(), true);
        let original = fs::read(stage.join(JOURNAL)).unwrap();
        fs::write(stage.join(NEXT_JOURNAL), b"unconfirmed").unwrap();
        let mut called = false;
        let result = FileReceiver::reopen_with_reservation(root.path(), &binding, || {
            called = true;
            Err(invalid("fixture reservation unavailable"))
        });
        assert!(called && result.is_err());
        assert_eq!(fs::read(stage.join(JOURNAL)).unwrap(), original);
        assert_eq!(fs::read(stage.join(NEXT_JOURNAL)).unwrap(), b"unconfirmed");
        assert_eq!(fs::read(stage.join(PARTIAL)).unwrap(), b"abc");
        assert_eq!(fs::read(root.path().join("chosen.txt")).unwrap(), b"abc");
        let recovered = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(recovered.checkpoint().state, ReceiveState::Committed);
    }

    #[test]
    fn recovered_checkpoint_waits_for_journal_directory_durability() {
        let root = tempfile::tempdir().unwrap();
        let binding = binding(b"abc");
        let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
        receiver.accept().unwrap();
        let stage = receiver.stage.clone();
        let unavailable = DirectorySyncUnavailable::enter();
        assert!(receiver.write_chunk(0, b"abc").is_err());
        drop(receiver);
        // Payload and renamed journal are visible, but directory durability
        // remains unavailable. Neither this write nor its recovery may ACK.
        assert_eq!(fs::read(stage.join(PARTIAL)).unwrap(), b"abc");
        assert!(FileReceiver::reopen(root.path(), &binding).is_err());
        drop(unavailable);
        let mut receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 3);
        receiver.finish().unwrap();
        assert_eq!(
            fs::read(receiver.commit("chosen.txt").unwrap()).unwrap(),
            b"abc"
        );
    }

    #[test]
    fn durable_batch_preserves_each_checkpoint_and_reopens_exact_digest() {
        let root = tempfile::tempdir().unwrap();
        let binding = binding(b"abcdefg");
        let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
        receiver.accept().unwrap();
        let (result, stages) =
            storage_observation::sample(|| receiver.write_chunks(&[(0, b"abc"), (3, b"de")]));
        assert_eq!(result.unwrap(), vec![3, 5]);
        assert_eq!(stages.len(), 10);
        assert!(stages.values().all(|stage| stage.calls == 1));
        assert!(
            stages
                .iter()
                .filter(|(name, _)| **name != "total")
                .map(|(_, stage)| stage.duration_ns)
                .sum::<u128>()
                <= stages["total"].duration_ns
        );
        let stage = receiver.stage.clone();
        drop(receiver);
        // Materialize an interrupted next batch after only one byte was written
        // and before its journal was committed. This is not a power-loss test.
        OpenOptions::new()
            .append(true)
            .open(stage.join(PARTIAL))
            .unwrap()
            .write_all(b"f")
            .unwrap();
        let mut receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 5);
        assert_eq!(fs::metadata(stage.join(PARTIAL)).unwrap().len(), 5);
        assert_eq!(receiver.write_chunk(5, b"fg").unwrap(), 7);
        receiver.finish().unwrap();
        assert_eq!(
            fs::read(receiver.commit("batch.txt").unwrap()).unwrap(),
            b"abcdefg"
        );
    }

    #[test]
    fn durable_batch_accepts_full_legacy_chunks_and_a_short_final_chunk() {
        let root = tempfile::tempdir().unwrap();
        let full = vec![b'a'; MAX_CHUNK_BYTES];
        let mut payload = full.repeat(MAX_DURABLE_BATCH_CHUNKS - 1);
        payload.push(b'z');
        let binding = binding(&payload);
        let mut receiver = FileReceiver::create(root.path(), binding).unwrap();
        receiver.accept().unwrap();
        let chunks: Vec<_> = payload
            .chunks(MAX_CHUNK_BYTES)
            .enumerate()
            .map(|(index, bytes)| ((index * MAX_CHUNK_BYTES) as u64, bytes))
            .collect();
        let checkpoints = receiver.write_chunks(&chunks).unwrap();
        assert_eq!(checkpoints.len(), MAX_DURABLE_BATCH_CHUNKS);
        assert_eq!(checkpoints.last(), Some(&(payload.len() as u64)));
        receiver.finish().unwrap();
        assert_eq!(
            fs::read(receiver.commit("batch.txt").unwrap()).unwrap(),
            payload
        );
    }

    #[test]
    fn malformed_or_oversized_batch_does_not_mutate_the_valid_prefix() {
        let root = tempfile::tempdir().unwrap();
        let binding = binding(b"abcdef");
        let mut receiver = FileReceiver::create(root.path(), binding).unwrap();
        receiver.accept().unwrap();
        let journal = fs::read(receiver.stage.join(JOURNAL)).unwrap();
        assert!(receiver.write_chunks(&[]).is_err());
        assert!(receiver.write_chunks(&[(0, b"abc"), (4, b"de")]).is_err());
        let oversized = [(0, b"a".as_slice()); MAX_DURABLE_BATCH_CHUNKS + 1];
        assert!(receiver.write_chunks(&oversized).is_err());
        assert_eq!(fs::read(receiver.stage.join(PARTIAL)).unwrap(), b"");
        assert_eq!(fs::read(receiver.stage.join(JOURNAL)).unwrap(), journal);
        assert_eq!(receiver.write_chunk(0, b"abcdef").unwrap(), 6);
    }

    #[test]
    fn failed_batch_directory_sync_requires_reopen_before_any_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let binding = binding(b"abcdef");
        let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
        receiver.accept().unwrap();
        let unavailable = DirectorySyncUnavailable::enter();
        let (result, stages) =
            storage_observation::sample(|| receiver.write_chunks(&[(0, b"abc"), (3, b"def")]));
        assert!(result.is_err());
        assert_eq!(stages["total"].calls, 1);
        assert_eq!(stages["journal_publish"].calls, 1);
        assert_eq!(stages["journal_directory_sync"].calls, 1);
        assert!(!stages.contains_key("payload_digest"));
        assert_eq!(receiver.checkpoint().next_offset, 0);
        assert!(receiver.write_chunk(0, b"abc").is_err());
        drop(receiver);
        assert!(FileReceiver::reopen(root.path(), &binding).is_err());
        drop(unavailable);
        let mut receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 6);
        receiver.finish().unwrap();
        assert_eq!(
            fs::read(receiver.commit("batch.txt").unwrap()).unwrap(),
            b"abcdef"
        );
    }

    #[test]
    #[ignore = "manual disk diagnostic; set CENTERAL_STORAGE_DIAGNOSTIC_ROOT to an owned disk directory"]
    fn durable_batch_disk_stage_timings() {
        use crate::file_transfer::PREFERRED_CHUNK_BYTES;
        use std::collections::BTreeMap;

        let disk = PathBuf::from(std::env::var_os("CENTERAL_STORAGE_DIAGNOSTIC_ROOT").unwrap());
        assert!(disk.is_absolute() && fs::symlink_metadata(&disk).unwrap().is_dir());
        let mut word = 0x51d3_3f91_u32;
        let payload: Vec<u8> = (0..16 * 1024 * 1024)
            .map(|_| {
                word ^= word << 13;
                word ^= word >> 17;
                word ^= word << 5;
                word as u8
            })
            .collect();
        let chunks: Vec<_> = payload
            .chunks(PREFERRED_CHUNK_BYTES)
            .enumerate()
            .map(|(index, bytes)| ((index * PREFERRED_CHUNK_BYTES) as u64, bytes))
            .collect();

        // These are synthetic ready batches, not a reconstruction of network delivery.
        for batch_size in [1, MAX_DURABLE_BATCH_CHUNKS] {
            let root = tempfile::tempdir_in(&disk).unwrap();
            let binding = binding(&payload);
            let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
            receiver.accept().unwrap();
            let mut histogram = BTreeMap::new();
            let mut totals = storage_observation::Stages::new();
            let report = |histogram: &BTreeMap<usize, u64>,
                          totals: &storage_observation::Stages,
                          failed_batches: u64| {
                println!(
                    "{}",
                    serde_json::json!({
                        "fixture": "synthetic_ready_batches_no_network",
                        "payload_bytes": payload.len(),
                        "preferred_chunk_bytes": PREFERRED_CHUNK_BYTES,
                        "requested_batch_size": batch_size,
                        "attempted_batch_histogram": histogram,
                        "failed_batches": failed_batches,
                        "stages": totals,
                    })
                );
            };
            let mut acknowledged = 0;
            for batch in chunks.chunks(batch_size) {
                *histogram.entry(batch.len()).or_insert(0) += 1;
                let (result, stages) = storage_observation::sample(|| receiver.write_chunks(batch));
                storage_observation::accumulate(&mut totals, stages);
                if result.is_err() {
                    report(&histogram, &totals, 1);
                }
                let checkpoints = result.unwrap();
                assert_eq!(checkpoints.len(), batch.len());
                for (checkpoint, &(offset, bytes)) in checkpoints.into_iter().zip(batch) {
                    assert_eq!(offset, acknowledged);
                    acknowledged += bytes.len() as u64;
                    assert_eq!(checkpoint, acknowledged);
                }
            }
            assert_eq!(acknowledged, payload.len() as u64);
            drop(receiver);
            let mut receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
            assert_eq!(receiver.checkpoint().next_offset, acknowledged);
            receiver.finish().unwrap();
            assert_eq!(
                fs::read(receiver.commit("measured.bin").unwrap()).unwrap(),
                payload
            );
            drop(receiver);
            root.close().unwrap();
            report(&histogram, &totals, 0);
        }
    }

    #[test]
    fn resumes_checkpoint_and_discards_unacknowledged_tail() {
        let root = tempfile::tempdir().unwrap();
        let binding = binding(b"abcdef");
        let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
        receiver.accept().unwrap();
        assert_eq!(receiver.write_chunk(0, b"abc").unwrap(), 3);
        let stage = receiver.stage.clone();
        drop(receiver);
        let mut partial = OpenOptions::new()
            .append(true)
            .open(stage.join(PARTIAL))
            .unwrap();
        partial.write_all(b"uncheckpointed").unwrap();
        partial.sync_all().unwrap();
        drop(partial);
        let mut receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(fs::metadata(stage.join(PARTIAL)).unwrap().len(), 3);
        assert_eq!(receiver.write_chunk(3, b"def").unwrap(), 6);
        receiver.finish().unwrap();
        let path = receiver.commit("chosen.txt").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"abcdef");
        drop(receiver);
        let receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(receiver.checkpoint().state, ReceiveState::Committed);
        assert!(receiver.committed_path().is_some());
        assert!(!stage.join(PARTIAL).exists());
    }

    #[test]
    fn duplicate_binding_changes_and_second_owner_do_not_modify_partial() {
        let root = tempfile::tempdir().unwrap();
        let binding = binding(b"abc");
        let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
        assert!(FileReceiver::create(root.path(), binding.clone()).is_err());
        assert!(FileReceiver::reopen(root.path(), &binding).is_err());
        receiver.accept().unwrap();
        receiver.write_chunk(0, b"ab").unwrap();
        assert!(receiver.write_chunk(0, b"zz").is_err());
        let stage = receiver.stage.clone();
        drop(receiver);
        let mut wrong = binding.clone();
        wrong.peer_device = "44".repeat(32);
        assert!(FileReceiver::reopen(root.path(), &wrong).is_err());
        assert_eq!(fs::read(stage.join(PARTIAL)).unwrap(), b"ab");
        assert_eq!(
            FileReceiver::reopen(root.path(), &binding)
                .unwrap()
                .checkpoint()
                .next_offset,
            2
        );
    }

    #[test]
    fn checksum_failure_never_commits() {
        let root = tempfile::tempdir().unwrap();
        let binding = binding(b"abc");
        let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
        receiver.accept().unwrap();
        receiver.write_chunk(0, b"bad").unwrap();
        assert!(receiver.finish().is_err());
        assert!(receiver.commit("chosen.txt").is_err());
        assert!(!root.path().join("chosen.txt").exists());
        assert_eq!(receiver.checkpoint().state, ReceiveState::Receiving);
    }

    #[test]
    fn destination_collision_preserves_existing_bytes_and_can_select_another_name() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("chosen.txt"), b"existing").unwrap();
        let mut receiver = FileReceiver::create(root.path(), binding(b"new")).unwrap();
        receiver.accept().unwrap();
        receiver.write_chunk(0, b"new").unwrap();
        receiver.finish().unwrap();
        assert!(receiver.commit("chosen.txt").is_err());
        assert_eq!(
            fs::read(root.path().join("chosen.txt")).unwrap(),
            b"existing"
        );
        assert_eq!(
            fs::read(receiver.commit("different.txt").unwrap()).unwrap(),
            b"new"
        );
    }

    #[test]
    fn cancellation_removes_only_partial_and_retains_terminal_journal() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("unrelated.txt"), b"keep").unwrap();
        let binding = binding(b"abc");
        let mut receiver = FileReceiver::create(root.path(), binding.clone()).unwrap();
        receiver.accept().unwrap();
        receiver.write_chunk(0, b"a").unwrap();
        let stage = receiver.stage.clone();
        receiver.cancel().unwrap();
        assert!(!stage.join(PARTIAL).exists());
        assert!(stage.join(JOURNAL).exists());
        drop(receiver);
        let receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(receiver.checkpoint().state, ReceiveState::Cancelled);
        assert_eq!(
            fs::read(root.path().join("unrelated.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn interrupted_commit_recovers_absence_or_positive_hard_link_identity() {
        for linked in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (binding, stage) = interrupted_commit(root.path(), linked);
            let mut receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
            if linked {
                assert_eq!(receiver.checkpoint().state, ReceiveState::Committed);
                assert!(!stage.join(PARTIAL).exists());
            } else {
                assert_eq!(receiver.checkpoint().state, ReceiveState::Verified);
                assert!(receiver.journal.commit_name.is_none());
                assert!(!root.path().join("chosen.txt").exists());
                receiver.commit("chosen.txt").unwrap();
            }
            assert_eq!(fs::read(root.path().join("chosen.txt")).unwrap(), b"abc");
        }
    }

    #[test]
    fn pending_commit_does_not_claim_an_unrelated_destination_with_identical_bytes() {
        let root = tempfile::tempdir().unwrap();
        let (binding, stage) = interrupted_commit(root.path(), false);
        let before = fs::read(stage.join(JOURNAL)).unwrap();
        fs::write(root.path().join("chosen.txt"), b"abc").unwrap();
        let error = match FileReceiver::reopen(root.path(), &binding) {
            Ok(_) => panic!("unrelated destination claimed"),
            Err(error) => error,
        };
        assert!(
            matches!(error, Error::Rejected { ref code, .. } if code == "transfer_destination_collision")
        );
        assert_eq!(fs::read(stage.join(JOURNAL)).unwrap(), before);
        assert_eq!(fs::read(stage.join(PARTIAL)).unwrap(), b"abc");
        assert_eq!(fs::read(root.path().join("chosen.txt")).unwrap(), b"abc");
    }

    #[test]
    fn pending_commit_with_missing_stage_remains_explicitly_unresolved() {
        for linked in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (binding, stage) = interrupted_commit(root.path(), linked);
            let before = fs::read(stage.join(JOURNAL)).unwrap();
            fs::remove_file(stage.join(PARTIAL)).unwrap();
            let error = match FileReceiver::reopen(root.path(), &binding) {
                Ok(_) => panic!("missing stage inferred"),
                Err(error) => error,
            };
            assert!(
                matches!(error, Error::Rejected { ref code, .. } if code == "transfer_commit_recovery_required")
            );
            assert_eq!(fs::read(stage.join(JOURNAL)).unwrap(), before);
            assert_eq!(root.path().join("chosen.txt").exists(), linked);
            if linked {
                assert_eq!(fs::read(root.path().join("chosen.txt")).unwrap(), b"abc");
            }
        }
    }

    #[test]
    fn pending_commit_waits_for_destination_directory_durability() {
        for linked in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (binding, stage) = interrupted_commit(root.path(), linked);
            let before = fs::read(stage.join(JOURNAL)).unwrap();
            let unavailable = SelectedDirectorySyncUnavailable::enter(root.path());
            assert!(FileReceiver::reopen(root.path(), &binding).is_err());
            assert_eq!(fs::read(stage.join(JOURNAL)).unwrap(), before);
            assert_eq!(fs::read(stage.join(PARTIAL)).unwrap(), b"abc");
            assert_eq!(root.path().join("chosen.txt").exists(), linked);
            drop(unavailable);
            let receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
            assert_eq!(
                receiver.checkpoint().state,
                if linked {
                    ReceiveState::Committed
                } else {
                    ReceiveState::Verified
                }
            );
        }
    }

    #[test]
    fn observed_committed_journal_must_be_durable_before_partial_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let (binding, stage) = interrupted_commit(root.path(), true);
        let mut journal: StorageJournal =
            serde_json::from_slice(&fs::read(stage.join(JOURNAL)).unwrap()).unwrap();
        journal.receive.committed().unwrap();
        // Stop at the real post-rename/pre-directory-sync boundary.
        let mut file = create_private(&stage.join(NEXT_JOURNAL)).unwrap();
        file.write_all(&journal.encode().unwrap()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        fs::rename(stage.join(NEXT_JOURNAL), stage.join(JOURNAL)).unwrap();
        let unavailable = DirectorySyncUnavailable::enter();
        assert!(FileReceiver::reopen(root.path(), &binding).is_err());
        assert_eq!(fs::read(stage.join(PARTIAL)).unwrap(), b"abc");
        assert_eq!(fs::read(root.path().join("chosen.txt")).unwrap(), b"abc");
        drop(unavailable);
        let receiver = FileReceiver::reopen(root.path(), &binding).unwrap();
        assert_eq!(receiver.checkpoint().state, ReceiveState::Committed);
        assert!(!stage.join(PARTIAL).exists());
        assert_eq!(fs::read(root.path().join("chosen.txt")).unwrap(), b"abc");
    }
}

#[cfg(all(test, windows))]
thread_local! {
    static WINDOWS_FAIL_AFTER_JOURNAL: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::file_transfer::TransferOffer;

    fn binding(bytes: &[u8]) -> TransferBinding {
        let mut digest = TransferDigest::default();
        digest.update(bytes).unwrap();
        TransferBinding {
            app_id: "com.example.send".into(),
            local_account: "11".repeat(32),
            peer_account: "22".repeat(32),
            peer_device: "33".repeat(32),
            offer: TransferOffer::new("received.txt".into(), bytes.len() as u64, digest.sha256())
                .unwrap(),
        }
    }

    fn verified(root: &Path) -> FileReceiver {
        let mut receiver = FileReceiver::create(root, binding(b"abc")).unwrap();
        receiver.accept().unwrap();
        receiver.write_chunk(0, b"abc").unwrap();
        receiver.finish().unwrap();
        receiver
    }

    fn save_intent(receiver: &mut FileReceiver) {
        let mut intent = receiver.journal.clone();
        intent.commit_name = Some("chosen.txt".into());
        receiver.persist_next(intent).unwrap();
    }

    fn rejected(result: Result<FileReceiver>, expected: &str) {
        match result {
            Err(Error::Rejected { code, .. }) => assert_eq!(code, expected),
            _ => panic!("expected explicit recovery rejection"),
        }
    }

    #[test]
    fn restart_resumes_checkpoint_then_commits_exclusively() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abcdef");
        let mut receiver = FileReceiver::create(root.path(), expected.clone()).unwrap();
        receiver.accept().unwrap();
        assert_eq!(receiver.write_chunk(0, b"abc").unwrap(), 3);
        let stage = receiver.stage.clone();
        drop(receiver);
        let mut receiver = FileReceiver::reopen(root.path(), &expected).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 3);
        assert_eq!(receiver.write_chunk(3, b"def").unwrap(), 6);
        receiver.finish().unwrap();
        let saved = receiver.commit("saved.txt").unwrap();
        assert_eq!(fs::read(&saved).unwrap(), b"abcdef");
        drop(receiver);
        let receiver = FileReceiver::reopen(root.path(), &expected).unwrap();
        assert_eq!(receiver.committed_path(), Some(saved));
        assert!(!stage.join(PARTIAL).exists());
    }

    #[test]
    fn existing_destination_keeps_verified_transfer_and_other_bytes() {
        let root = tempfile::tempdir().unwrap();
        let mut receiver = verified(root.path());
        fs::write(root.path().join("saved.txt"), b"original").unwrap();
        assert!(receiver.commit("saved.txt").is_err());
        assert_eq!(
            fs::read(root.path().join("saved.txt")).unwrap(),
            b"original"
        );
        assert_eq!(receiver.checkpoint().state, ReceiveState::Verified);
        assert!(receiver.journal.commit_name.is_none());
        receiver.commit("different.txt").unwrap();
    }

    #[test]
    fn missing_destination_intent_is_completed_by_new_durable_publication() {
        let root = tempfile::tempdir().unwrap();
        let mut receiver = verified(root.path());
        let expected = receiver.journal.receive.binding.clone();
        let stage = receiver.stage.clone();
        save_intent(&mut receiver);
        fs::hard_link(stage.join(PARTIAL), stage.join(PUBLISH_LINK)).unwrap();
        drop(receiver);
        let receiver = FileReceiver::reopen(root.path(), &expected).unwrap();
        assert_eq!(receiver.checkpoint().state, ReceiveState::Committed);
        assert_eq!(fs::read(root.path().join("chosen.txt")).unwrap(), b"abc");
        assert!(!stage.join(PUBLISH_LINK).exists());
    }

    #[test]
    fn visible_owned_destination_is_not_mistaken_for_durable_completion() {
        let root = tempfile::tempdir().unwrap();
        let mut receiver = verified(root.path());
        let expected = receiver.journal.receive.binding.clone();
        let stage = receiver.stage.clone();
        save_intent(&mut receiver);
        fs::hard_link(stage.join(PARTIAL), root.path().join("chosen.txt")).unwrap();
        let before = fs::read(stage.join(JOURNAL)).unwrap();
        drop(receiver);
        rejected(
            FileReceiver::reopen(root.path(), &expected),
            "transfer_commit_recovery_required",
        );
        assert!(
            windows_same_open_file(&stage.join(PARTIAL), &root.path().join("chosen.txt")).unwrap()
        );
        assert_eq!(fs::read(stage.join(JOURNAL)).unwrap(), before);
    }

    #[test]
    fn same_content_foreign_destination_and_temp_are_never_claimed() {
        let root = tempfile::tempdir().unwrap();
        let mut receiver = verified(root.path());
        let expected = receiver.journal.receive.binding.clone();
        let stage = receiver.stage.clone();
        save_intent(&mut receiver);
        fs::write(root.path().join("chosen.txt"), b"abc").unwrap();
        drop(receiver);
        rejected(
            FileReceiver::reopen(root.path(), &expected),
            "transfer_destination_collision",
        );
        assert!(
            !windows_same_open_file(&stage.join(PARTIAL), &root.path().join("chosen.txt")).unwrap()
        );
        fs::remove_file(root.path().join("chosen.txt")).unwrap();
        fs::write(stage.join(PUBLISH_LINK), b"abc").unwrap();
        rejected(
            FileReceiver::reopen(root.path(), &expected),
            "transfer_commit_recovery_required",
        );
        assert!(!root.path().join("chosen.txt").exists());
        assert_eq!(fs::read(stage.join(PUBLISH_LINK)).unwrap(), b"abc");
    }

    struct JournalFailure;
    impl JournalFailure {
        fn enter(stage: &Path) -> Self {
            WINDOWS_FAIL_AFTER_JOURNAL.with(|selected| {
                assert!(selected.borrow_mut().replace(stage.to_path_buf()).is_none())
            });
            Self
        }
    }
    impl Drop for JournalFailure {
        fn drop(&mut self) {
            WINDOWS_FAIL_AFTER_JOURNAL.with(|selected| {
                selected.borrow_mut().take();
            });
        }
    }

    #[test]
    fn checkpoint_error_after_publication_requires_successful_reopen_seal() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abc");
        let mut receiver = FileReceiver::create(root.path(), expected.clone()).unwrap();
        receiver.accept().unwrap();
        let fault = JournalFailure::enter(&receiver.stage);
        assert!(receiver.write_chunk(0, b"abc").is_err());
        assert!(receiver.reopen_required);
        drop(receiver);
        assert!(FileReceiver::reopen(root.path(), &expected).is_err());
        drop(fault);
        let receiver = FileReceiver::reopen(root.path(), &expected).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 3);
    }

    #[test]
    fn windows_batch_recovers_uncertain_publication_before_acknowledging_more_bytes() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abcdefghijk");
        let mut receiver = FileReceiver::create(root.path(), expected.clone()).unwrap();
        receiver.accept().unwrap();
        let first = receiver.write_chunks(&[(0, b"ab"), (2, b"cde")]).unwrap();
        assert_eq!(first, [2, 5]);

        let stage = receiver.stage.clone();
        let fault = JournalFailure::enter(&stage);
        assert!(receiver.write_chunks(&[(5, b"f"), (6, b"gh")]).is_err());
        assert_eq!(receiver.checkpoint().next_offset, 5);
        assert!(receiver.write_chunks(&[(8, b"ijk")]).is_err());
        drop(receiver);
        assert_eq!(fs::read(stage.join(PARTIAL)).unwrap(), b"abcdefgh");
        assert!(FileReceiver::reopen(root.path(), &expected).is_err());
        drop(fault);

        let mut receiver = FileReceiver::reopen(root.path(), &expected).unwrap();
        assert_eq!(receiver.checkpoint().next_offset, 8);
        assert!(receiver.write_chunks(&[(5, b"f"), (6, b"gh")]).is_err());
        let last = receiver.write_chunks(&[(8, b"ij"), (10, b"k")]).unwrap();
        assert_eq!(last, [10, 11]);
        receiver.finish().unwrap();
        let unrelated = root.path().join("existing.txt");
        fs::write(&unrelated, b"local file").unwrap();
        assert!(receiver.commit("existing.txt").is_err());
        assert_eq!(fs::read(&unrelated).unwrap(), b"local file");
        let saved = receiver.commit("batch.txt").unwrap();
        drop(receiver);
        let receipt = FileReceiver::reopen(root.path(), &expected).unwrap();
        assert_eq!(receipt.committed_path().as_ref(), Some(&saved));
        assert_eq!(fs::read(saved).unwrap(), b"abcdefghijk");
    }

    #[test]
    fn wrong_peer_cannot_resume_or_remove_stale_next() {
        let root = tempfile::tempdir().unwrap();
        let receiver = verified(root.path());
        let mut wrong = receiver.journal.receive.binding.clone();
        let stage = receiver.stage.clone();
        let journal = fs::read(stage.join(JOURNAL)).unwrap();
        fs::write(stage.join(NEXT_JOURNAL), b"retained").unwrap();
        drop(receiver);
        wrong.peer_device = "44".repeat(32);
        assert!(FileReceiver::reopen(root.path(), &wrong).is_err());
        assert_eq!(fs::read(stage.join(NEXT_JOURNAL)).unwrap(), b"retained");
        assert_eq!(fs::read(stage.join(JOURNAL)).unwrap(), journal);
    }

    #[test]
    fn reopen_without_a_gate_preserves_the_selected_root() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abc");
        let retained = root.path().join("original.txt");
        fs::write(&retained, b"prior content").unwrap();
        assert!(FileReceiver::reopen(root.path(), &expected).is_err());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        assert_eq!(fs::read(retained).unwrap(), b"prior content");
    }

    #[test]
    fn windows_device_basenames_leave_verified_commit_intent_untouched() {
        let root = tempfile::tempdir().unwrap();
        let mut receiver = verified(root.path());
        let path = receiver.stage.join(JOURNAL);
        let original = fs::read(&path).unwrap();
        for name in ["lpt\u{b9}.txt", "COM\u{b2}", "com\u{b3}.tar.gz"] {
            assert!(!valid_destination(name));
            let mut stored = receiver.journal.clone();
            stored.commit_name = Some(name.into());
            assert!(stored.validate(&receiver.journal.receive.binding).is_err());
            assert!(receiver.commit(name).is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
            assert!(receiver.journal.commit_name.is_none());
        }
        receiver.commit("ordinary.txt").unwrap();
    }

    #[test]
    fn cancelled_checkpoint_keeps_resurrected_partial_inert() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abc");
        let mut receiver = FileReceiver::create(root.path(), expected.clone()).unwrap();
        receiver.accept().unwrap();
        receiver.write_chunk(0, b"a").unwrap();
        let stage = receiver.stage.clone();
        receiver.cancel().unwrap();
        drop(receiver);
        fs::write(stage.join(PARTIAL), b"a").unwrap();
        let receiver = FileReceiver::reopen(root.path(), &expected).unwrap();
        assert_eq!(receiver.checkpoint().state, ReceiveState::Cancelled);
        assert!(!stage.join(PARTIAL).exists());
    }

    #[test]
    fn concurrent_receiver_cannot_obtain_transfer_lock() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abc");
        let receiver = FileReceiver::create(root.path(), expected.clone()).unwrap();
        assert!(FileReceiver::reopen(root.path(), &expected).is_err());
        drop(receiver);
        assert!(FileReceiver::reopen(root.path(), &expected).is_ok());
    }

    #[test]
    fn independent_transfers_share_one_hidden_gate_without_holding_it_for_payload_io() {
        use std::os::windows::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let first_binding = binding(b"abc");
        let second_binding = binding(b"def");
        assert_ne!(first_binding.offer.id, second_binding.offer.id);
        let mut first = FileReceiver::create(root.path(), first_binding).unwrap();
        let mut second = FileReceiver::create(root.path(), second_binding).unwrap();
        first.accept().unwrap();
        second.accept().unwrap();
        first.write_chunk(0, b"abc").unwrap();
        second.write_chunk(0, b"def").unwrap();
        first.finish().unwrap();
        second.finish().unwrap();
        first.commit("first.txt").unwrap();
        second.commit("second.txt").unwrap();
        let gate = root.path().join(ROOT_GATE);
        assert_eq!(fs::read(&gate).unwrap(), ROOT_GATE_MARKER);
        assert_ne!(
            fs::metadata(&gate).unwrap().file_attributes() & 0x0000_0002,
            0
        );
        let root_lock_files = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".lock"))
            .collect::<Vec<_>>();
        assert_eq!(root_lock_files, vec![std::ffi::OsString::from(ROOT_GATE)]);
    }

    #[test]
    fn root_gate_blocks_only_admission_and_is_never_unlinked() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abc");
        let gate = windows_root_gate(root.path()).unwrap();
        assert!(FileReceiver::create(root.path(), expected.clone()).is_err());
        assert!(
            !root
                .path()
                .join(format!(".centeral-transfer-{}", expected.offer.id))
                .exists()
        );
        drop(gate);
        let receiver = FileReceiver::create(root.path(), expected.clone()).unwrap();
        assert!(FileReceiver::reopen(root.path(), &expected).is_err());
        // The root lock is already free while the per-transfer lock remains held.
        let gate = windows_root_gate(root.path()).unwrap();
        drop(gate);
        drop(receiver);
        assert!(FileReceiver::reopen(root.path(), &expected).is_ok());
        assert_eq!(
            fs::read(root.path().join(ROOT_GATE)).unwrap(),
            ROOT_GATE_MARKER
        );
    }

    #[test]
    fn conflicting_or_incomplete_root_gate_is_preserved_without_initialization() {
        for contents in [b"foreign".as_slice(), b"".as_slice()] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join(ROOT_GATE);
            fs::write(&path, contents).unwrap();
            assert!(FileReceiver::create(root.path(), binding(b"abc")).is_err());
            assert_eq!(fs::read(path).unwrap(), contents);
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn interrupted_initializing_directory_is_preserved_without_overwrite() {
        let root = tempfile::tempdir().unwrap();
        let expected = binding(b"abc");
        let initializing = root.path().join(format!(
            ".centeral-transfer-{}.initializing",
            expected.offer.id
        ));
        fs::create_dir(&initializing).unwrap();
        fs::write(
            initializing.join("retained"),
            b"prior partial initialization",
        )
        .unwrap();
        assert!(FileReceiver::create(root.path(), expected.clone()).is_err());
        assert_eq!(
            fs::read(initializing.join("retained")).unwrap(),
            b"prior partial initialization"
        );
        assert!(
            !root
                .path()
                .join(format!(".centeral-transfer-{}", expected.offer.id))
                .exists()
        );
    }

    #[test]
    fn concurrent_first_use_does_not_strand_an_empty_canonical_gate() {
        let root = tempfile::tempdir().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles = (0..2)
            .map(|_| {
                let root = root.path().to_path_buf();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    // Contention may reject one admission, but must not poison all
                    // subsequent admissions after both owners have closed.
                    windows_root_gate(&root).is_ok()
                })
            })
            .collect::<Vec<_>>();
        let succeeded = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|success| *success)
            .count();
        assert!(succeeded >= 1);
        let gate = windows_root_gate(root.path()).unwrap();
        drop(gate);
        assert_eq!(
            fs::read(root.path().join(ROOT_GATE)).unwrap(),
            ROOT_GATE_MARKER
        );
        assert!(!root.path().join(ROOT_GATE_INITIAL).exists());
    }

    #[test]
    fn interrupted_marker_initialization_is_preserved_and_footprint_is_bounded() {
        let root = tempfile::tempdir().unwrap();
        let initial = root.path().join(ROOT_GATE_INITIAL);
        fs::write(&initial, b"incomplete prior initialization").unwrap();
        for _ in 0..2 {
            assert!(windows_root_gate(root.path()).is_err());
            assert!(!root.path().join(ROOT_GATE).exists());
            assert_eq!(
                fs::read(&initial).unwrap(),
                b"incomplete prior initialization"
            );
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn stale_absence_observation_does_not_leave_an_extra_initial_marker() {
        let root = tempfile::tempdir().unwrap();
        let gate = windows_root_gate(root.path()).unwrap();
        drop(gate);
        // Simulate a second initializer that saw absence before the first
        // published, then acquired the fixed initial name after publication.
        initialize_windows_root_gate(root.path(), &root.path().join(ROOT_GATE)).unwrap();
        assert!(!root.path().join(ROOT_GATE_INITIAL).exists());
        assert_eq!(
            fs::read(root.path().join(ROOT_GATE)).unwrap(),
            ROOT_GATE_MARKER
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        assert!(windows_root_gate(root.path()).is_ok());
    }
}
