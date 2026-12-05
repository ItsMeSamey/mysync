//! Filesystem access stays relative to pinned, non-symlink directory handles.
use super::{Error, Result, validate_path};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy)]
pub(super) enum DirectoryOpen {
    Existing,
    Create,
    Chosen,
}

impl DirectoryOpen {
    fn for_create(create: bool) -> Self {
        if create { Self::Create } else { Self::Existing }
    }

    fn open_error(self, error: std::io::Error) -> Error {
        if matches!(self, Self::Chosen) && error.kind() == std::io::ErrorKind::NotFound {
            Error::ChosenFolderUnavailable
        } else {
            error.into()
        }
    }

    pub(super) fn open(self, path: &Path) -> Result<Dir> {
        let mut anchor = PathBuf::new();
        let mut names = Vec::new();
        for part in path.components() {
            match part {
                Component::Prefix(prefix) => anchor.push(prefix.as_os_str()),
                Component::RootDir => anchor.push(part.as_os_str()),
                Component::CurDir => {}
                Component::Normal(name) => names.push(name),
                Component::ParentDir => return Err(Error::UnsafePath(path.display().to_string())),
            }
        }
        if anchor.as_os_str().is_empty() {
            anchor.push(".");
        }
        let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())
            .map_err(|error| self.open_error(error))?;
        for name in names {
            dir = child_directory(&dir, name, self)?;
        }
        Ok(dir)
    }
}

pub(crate) fn directory(path: &Path, create: bool) -> Result<Dir> {
    DirectoryOpen::for_create(create).open(path)
}

/// Reopen a directory's ancestry with the same no-follow component policy as
/// `directory`, then bind the result to the caller's already pinned directory.
/// An absolute spelling includes ancestors above the current directory even when
/// the configured path is relative. This inspects metadata only; it never creates
/// directories or uses lexical path prefixes as evidence of ownership.
pub(crate) fn directory_ancestry(path: &Path, pinned: &Dir) -> Result<Vec<(u64, u64)>> {
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(Error::UnsafePath(path.display().to_string()));
    }
    let absolute = std::path::absolute(if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    })?;
    let mut anchor = PathBuf::new();
    let mut names = Vec::new();
    for part in absolute.components() {
        match part {
            Component::Prefix(prefix) => anchor.push(prefix.as_os_str()),
            Component::RootDir => anchor.push(part.as_os_str()),
            Component::CurDir => {}
            Component::Normal(name) => names.push(name),
            Component::ParentDir => return Err(Error::UnsafePath(path.display().to_string())),
        }
    }
    let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())?;
    let identity = |dir: &Dir| -> Result<(u64, u64)> {
        let metadata = dir.dir_metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    };
    let mut ancestors = vec![identity(&dir)?];
    for name in names {
        dir = child_directory(&dir, name, DirectoryOpen::Existing)?;
        ancestors.push(identity(&dir)?);
    }
    if ancestors.last() != Some(&identity(pinned)?) {
        return Err(Error::Centeral(
            "directory identity changed while checking private configuration separation; retry"
                .into(),
        ));
    }
    Ok(ancestors)
}

#[cfg(unix)]
pub(crate) fn sync_directory(dir: &Dir) -> std::io::Result<()> {
    // A cloned capability directory may retain Linux O_PATH, which fsync
    // rejects. Reopen the pinned directory itself for reading; resolving "."
    // relative to its handle stays anchored even if its former name changes.
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = dir.open_with(".", &options)?;
    #[cfg(test)]
    directory_sync_fault::before_sync(dir)?;
    file.sync_all()
}

fn child_directory(parent: &Dir, name: &std::ffi::OsStr, access: DirectoryOpen) -> Result<Dir> {
    let child = match parent.open_dir_nofollow(name) {
        Ok(dir) => dir,
        Err(error)
            if matches!(access, DirectoryOpen::Create)
                && error.kind() == std::io::ErrorKind::NotFound =>
        {
            match parent.create_dir(name) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            parent.open_dir_nofollow(name)?
        }
        Err(error) => return Err(access.open_error(error)),
    };
    #[cfg(unix)]
    if !matches!(access, DirectoryOpen::Existing) {
        // A picker may have just created the directory. Persist its entry before
        // publishing an attachment, including on a retry after a failed parent sync.
        sync_directory(parent)?;
    }
    Ok(child)
}

pub(crate) fn parent(root: &Dir, path: &str, create: bool) -> Result<(Dir, String)> {
    validate_path(path)?;
    let mut parts = path.split('/').collect::<Vec<_>>();
    let name = parts
        .pop()
        .ok_or_else(|| Error::UnsafePath(path.into()))?
        .to_owned();
    let mut dir = root.try_clone()?;
    for part in parts {
        dir = child_directory(&dir, part.as_ref(), DirectoryOpen::for_create(create))?;
    }
    Ok((dir, name))
}

pub(crate) fn read(root: &Dir, path: &str) -> Result<File> {
    let (dir, name) = parent(root, path, false)?;
    read_name(&dir, &name)
}

pub(crate) fn read_name(dir: &Dir, name: &str) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = dir.open_with(name, &options)?;
    if !file.metadata()?.is_file() {
        return Err(Error::UnsafePath(name.into()));
    }
    Ok(file)
}

pub(crate) fn read_optional(dir: &Dir, name: &str) -> Result<Option<Vec<u8>>> {
    match read_name(dir, name) {
        Ok(mut file) => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(Some(bytes))
        }
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Read only actual bounded bytes, never allocate from an untrusted frame length.
pub(crate) fn read_optional_bounded(
    dir: &Dir,
    name: &str,
    limit: usize,
) -> Result<Option<(Vec<u8>, cap_std::fs::Metadata)>> {
    read_optional_bounded_with(dir, name, limit, |reader, _| {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

/// Decode without retaining the serialized file. Check the complete bounded
/// read even after a decoding error, just as the byte-buffer API does.
pub(crate) fn read_optional_bounded_with<T>(
    dir: &Dir,
    name: &str,
    limit: usize,
    decode: impl FnOnce(&mut dyn Read, u64) -> Result<T>,
) -> Result<Option<(T, cap_std::fs::Metadata)>> {
    let file = match read_name(dir, name) {
        Ok(file) => file,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.len() > limit as u64 {
        return Err(Error::Centeral(
            "stored sync record exceeds its bounded read limit; file retained".into(),
        ));
    }
    let bound = limit as u64 + 1;
    let mut reader = BufReader::with_capacity(32 * 1024, file.take(bound));
    let decoded = decode(&mut reader, metadata.len());
    std::io::copy(&mut reader, &mut std::io::sink())?;
    let length = bound - reader.get_ref().limit();
    if length > limit as u64 || length != metadata.len() {
        return Err(Error::Centeral(
            "stored sync record length changed during read; file retained".into(),
        ));
    }
    Ok(Some((decoded?, metadata)))
}
/// The caller holds the existing sync lock. Never create a missing append target,
/// and never retain this handle across atomic checkpoint replacement or removal.
pub(crate) fn append_sync(
    dir: &Dir,
    name: &str,
    device: u64,
    inode: u64,
    length: u64,
    bytes: &[u8],
) -> Result<()> {
    append_sync_impl(
        dir,
        name,
        device,
        inode,
        length,
        bytes.len() as u64,
        |file| {
            let mut writer = Recorded(file);
            writer.write_all(bytes)?;
            writer.flush()?;
            Ok(())
        },
    )
}

#[cfg(test)]
pub(crate) fn append_sync_with(
    dir: &Dir,
    name: &str,
    device: u64,
    inode: u64,
    length: u64,
    added: u64,
    write: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    append_sync_impl(dir, name, device, inode, length, added, |file| {
        write_buffered(file, write)
    })
}

fn append_sync_impl(
    dir: &Dir,
    name: &str,
    device: u64,
    inode: u64,
    length: u64,
    added: u64,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let mut options = OpenOptions::new();
    options.append(true).follow(FollowSymlinks::No);
    let mut file = dir.open_with(name, &options)?;
    let matches = |metadata: &cap_std::fs::Metadata, expected_length: u64| {
        metadata.is_file()
            && metadata.dev() == device
            && metadata.ino() == inode
            && metadata.len() == expected_length
    };
    if !matches(&file.metadata()?, length) || !matches(&dir.symlink_metadata(name)?, length) {
        return Err(Error::Centeral(
            "applied sync journal identity or length changed; reopen required".into(),
        ));
    }
    write(&mut file)?;
    file.flush()?;
    file.sync_all()?;
    let final_length = length
        .checked_add(added)
        .ok_or_else(|| Error::Centeral("journal length overflow".into()))?;
    if !matches(&file.metadata()?, final_length)
        || !matches(&dir.symlink_metadata(name)?, final_length)
    {
        return Err(Error::Centeral(
            "applied sync journal changed while appending; reopen required".into(),
        ));
    }
    Ok(())
}

pub(crate) fn remove(root: &Dir, path: &str) -> Result<()> {
    let (dir, name) = match parent(root, path, false) {
        Ok(value) => value,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    check_target(&dir, &name)?;
    match dir.remove_file(name) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn check_target(dir: &Dir, name: &str) -> Result<()> {
    match dir.symlink_metadata(name) {
        Ok(metadata) if !metadata.is_file() => Err(Error::UnsafePath(name.into())),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Upload snapshots are private scratch. Arrange for OS cleanup before copying any bytes.
pub(crate) fn upload_snapshot_file(dir: &Dir) -> Result<File> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{Mode, OFlags, openat};
        use rustix::io::Errno;

        match openat(
            dir,
            ".",
            OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => return Ok(File::from(fd)),
            // Older kernels and some filesystems do not support O_TMPFILE.
            Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
    named_upload_snapshot_file(dir)
}

fn named_upload_snapshot_file(dir: &Dir) -> Result<File> {
    let name = format!(
        ".centeralsync-{}.tmp",
        hex::encode(rand::random::<[u8; 16]>())
    );
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use cap_std::fs::OpenOptionsExt;
        options
            .share_mode(0)
            .custom_flags(winx::file::Flags::FILE_FLAG_DELETE_ON_CLOSE.bits());
    }
    let file = dir.open_with(&name, &options)?;
    #[cfg(not(windows))]
    {
        // Engine operations share the operation lock in this private config directory.
        // Check the directory entry against the open handle immediately before unlink.
        let opened = file.metadata()?;
        let named = dir.symlink_metadata(&name)?;
        if !opened.is_file()
            || !named.is_file()
            || (opened.dev(), opened.ino()) != (named.dev(), named.ino())
            || named.nlink() != 1
        {
            return Err(Error::Centeral(
                "upload snapshot identity or link count changed before unlink".into(),
            ));
        }
        dir.remove_file(&name)?;
        if file.metadata()?.nlink() != 0 {
            return Err(Error::Centeral("upload snapshot is still linked".into()));
        }
    }
    Ok(file)
}

#[cfg(test)]
#[test]
fn named_upload_snapshot_keeps_bytes_on_the_handle_only() {
    use std::io::Seek;

    let owned = tempfile::tempdir().unwrap();
    let dir = directory(&owned.path().canonicalize().unwrap(), false).unwrap();
    dir.write("previous", b"keep").unwrap();
    let mut snapshot = named_upload_snapshot_file(&dir).unwrap();
    #[cfg(unix)]
    assert_eq!(snapshot.metadata().unwrap().nlink(), 0);
    snapshot.write_all(b"transfer").unwrap();
    snapshot.rewind().unwrap();
    let mut bytes = Vec::new();
    snapshot.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"transfer");
    drop(snapshot);
    assert_eq!(dir.entries().unwrap().count(), 1);
    assert_eq!(dir.read("previous").unwrap(), b"keep");
}

pub(crate) struct Temporary {
    pub(crate) file: Option<File>,
    dir: Dir,
    name: String,
    keep_on_drop: bool,
    #[cfg(test)]
    pub(crate) publication_after_begin: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    pub(crate) publication_after_publish: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    pub(crate) publication_sync_error: Option<std::io::ErrorKind>,
}

/// Content is durable and can no longer be changed through this owner.
pub(crate) struct PreparedPublication {
    temporary: Temporary,
}

pub(crate) struct Claim {
    pub(crate) dir: Dir,
    pub(crate) name: String,
    pub(crate) location: String,
}

/// Never unlink user bytes. A renamed inode also retains writes from an editor
/// that already had the original file open.
pub(crate) fn claim_with(
    dir: &Dir,
    name: &str,
    prefix: &str,
    directory: bool,
    before_move: impl FnOnce(&Claim) -> Result<()>,
) -> Result<Claim> {
    let claim = prepare_claim(dir, name, prefix, directory, before_move)?;
    move_claim(dir, claim)
}

pub(super) enum DeleteClaim {
    Moved(Claim),
    BeforeMoveFailure { claim: Claim, error: Error },
}

pub(super) fn claim_delete_with(
    dir: &Dir,
    name: &str,
    prefix: &str,
    before_move: impl FnOnce(&Claim) -> Result<()>,
) -> Result<DeleteClaim> {
    let claim = prepare_claim(dir, name, prefix, false, before_move)?;
    // Backup is durable. Only this lookup can prove we stopped before asking
    // the filesystem to rename; even NotFound from the rename is ambiguous.
    let error = match dir.symlink_metadata(name) {
        Ok(metadata) if metadata.is_file() => {
            return move_claim(dir, claim).map(DeleteClaim::Moved);
        }
        Ok(_) => Error::UnsafePath(name.into()),
        Err(error) => error.into(),
    };
    Ok(DeleteClaim::BeforeMoveFailure { claim, error })
}

fn prepare_claim(
    dir: &Dir,
    name: &str,
    prefix: &str,
    directory: bool,
    before_move: impl FnOnce(&Claim) -> Result<()>,
) -> Result<Claim> {
    if directory {
        if !dir.symlink_metadata(name)?.is_dir() {
            return Err(Error::UnsafePath(name.into()));
        }
    } else {
        check_target(dir, name)?;
    }
    let recovery = format!(
        ".centeralsync-preserved-{}",
        hex::encode(rand::random::<[u8; 16]>())
    );
    dir.create_dir(&recovery)?;
    let backup = dir.open_dir_nofollow(&recovery)?;
    let location = if prefix.is_empty() {
        format!("{recovery}/{name}")
    } else {
        format!("{prefix}/{recovery}/{name}")
    };
    let claim = Claim {
        dir: backup,
        name: name.into(),
        location,
    };
    // Persist attribution before the first namespace mutation. The callback
    // sees the exact freshly allocated recovery directory and source name.
    if let Err(error) = before_move(&claim) {
        let _ = dir.remove_dir(&recovery);
        return Err(error);
    }
    Ok(claim)
}

fn move_claim(dir: &Dir, claim: Claim) -> Result<Claim> {
    if let Err(error) = dir.rename(&claim.name, &claim.dir, &claim.name) {
        // Keep the prepared directory when a journal may name it.
        return Err(error.into());
    }
    #[cfg(unix)]
    {
        // The recovery entry must reach durable storage before another file is
        // published under the original name. On failure, keep the claimed bytes
        // and expose their location instead of continuing the replacement.
        let synced = sync_directory(&claim.dir).and_then(|()| sync_directory(dir));
        if let Err(error) = synced {
            return Err(Error::Preserved {
                message: format!("cannot make retained recovery entry durable: {error}"),
                location: claim.location,
            });
        }
    }
    Ok(claim)
}

impl Claim {
    pub(crate) fn restore(&self, dir: &Dir) -> Result<()> {
        // Hard-link creation cannot overwrite a target another writer recreated.
        self.dir.hard_link(&self.name, dir, &self.name)?;
        #[cfg(unix)]
        sync_directory(dir)?;
        Ok(())
    }
}

impl Temporary {
    pub(crate) fn new(dir: &Dir) -> Result<Self> {
        let name = format!(
            ".centeralsync-{}.tmp",
            hex::encode(rand::random::<[u8; 16]>())
        );
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = dir.open_with(&name, &options)?;
        Ok(Self {
            file: Some(file),
            dir: dir.try_clone()?,
            name,
            keep_on_drop: false,
            #[cfg(test)]
            publication_after_begin: None,
            #[cfg(test)]
            publication_after_publish: None,
            #[cfg(test)]
            publication_sync_error: None,
        })
    }

    pub(crate) fn persist(mut self, target: &str) -> Result<()> {
        self.file
            .as_mut()
            .expect("temporary file is open")
            .flush()?;
        self.file
            .as_ref()
            .expect("temporary file is open")
            .sync_all()?;
        self.file.take();
        check_target(&self.dir, target)?;
        self.dir.rename(&self.name, &self.dir, target)?;
        #[cfg(unix)]
        sync_directory(&self.dir)?;
        Ok(())
    }

    pub(crate) fn check_publication_support(&self) -> Result<()> {
        let probe = format!(
            ".centeralsync-{}.probe",
            hex::encode(rand::random::<[u8; 16]>())
        );
        self.dir
            .hard_link(&self.name, &self.dir, &probe)
            .map_err(|error| {
                Error::Centeral(format!(
                    "filesystem does not support safe file publication: {error}"
                ))
            })?;
        self.dir.remove_file(probe)?;
        Ok(())
    }

    /// Complete fallible content durability before recording any local mutation.
    pub(crate) fn prepare_publication(mut self) -> Result<PreparedPublication> {
        self.file
            .as_mut()
            .expect("temporary file is open")
            .flush()?;
        #[cfg(test)]
        if let Some(kind) = self.publication_sync_error.take() {
            return Err(
                std::io::Error::new(kind, "injected publication content sync failure").into(),
            );
        }
        self.file
            .as_ref()
            .expect("temporary file is open")
            .sync_all()?;
        Ok(PreparedPublication { temporary: self })
    }

    #[cfg(test)]
    pub(crate) fn publish(self, target: &str) -> Result<()> {
        self.prepare_publication()?.publish(target)
    }
}

impl PreparedPublication {
    pub(crate) fn metadata(&self) -> Result<cap_std::fs::Metadata> {
        Ok(self
            .temporary
            .file
            .as_ref()
            .expect("prepared file is open")
            .metadata()?)
    }

    pub(crate) fn discard_unpublished(mut self) -> std::result::Result<(), (String, Error)> {
        // Never let fallback Drop unlink a name whose ownership is uncertain.
        self.temporary.keep_on_drop = true;
        let name = self.temporary.name.clone();
        let removed = (|| -> Result<()> {
            let opened = self.metadata()?;
            let named = self.temporary.dir.symlink_metadata(&name)?;
            if !opened.is_file()
                || !named.is_file()
                || (opened.dev(), opened.ino()) != (named.dev(), named.ino())
            {
                return Err(Error::Centeral(
                    "uncommitted staging identity changed; no name was removed".into(),
                ));
            }
            self.temporary.file.take();
            self.temporary.dir.remove_file(&name)?;
            Ok(())
        })();
        removed.map_err(|error| (name, error))
    }

    pub(crate) fn retain(mut self) -> String {
        self.temporary.keep_on_drop = true;
        self.temporary.name.clone()
    }

    pub(crate) fn publish(&mut self, target: &str) -> Result<()> {
        self.temporary
            .dir
            .hard_link(&self.temporary.name, &self.temporary.dir, target)?;
        self.temporary.file.take();
        #[cfg(unix)]
        sync_directory(&self.temporary.dir)?;
        Ok(())
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        self.file.take();
        if !self.keep_on_drop {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

pub(crate) fn atomic_write(dir: &Dir, name: &str, bytes: &[u8]) -> Result<()> {
    atomic_write_with(dir, name, |writer| {
        writer.write_all(bytes)?;
        Ok(())
    })
}

pub(crate) fn atomic_write_with(
    dir: &Dir,
    name: &str,
    write: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let mut temporary = Temporary::new(dir)?;
    write_buffered(
        temporary.file.as_mut().expect("temporary file is open"),
        write,
    )?;
    temporary.persist(name)
}

struct Recorded<'a>(&'a mut File);
impl Write for Recorded<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        #[cfg(not(test))]
        let written = self.0.write(bytes)?;
        #[cfg(test)]
        let written = append_write_fault::write(self.0, bytes)?;
        #[cfg(test)]
        durability_writes::record(written);
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

fn write_buffered(file: &mut File, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let mut writer = BufWriter::with_capacity(32 * 1024, Recorded(file));
    let result = write(&mut writer).and_then(|()| writer.flush().map_err(Error::from));
    // Do not retry buffered writes from Drop after an error. The caller retains
    // the original atomic target or seals a possibly partial append.
    drop(writer.into_parts());
    result
}

#[cfg(test)]
mod direct_append_tests {
    use super::*;

    #[test]
    fn direct_append_preserves_bytes_and_empty_length_checks() {
        let owned = tempfile::tempdir().unwrap();
        let dir = directory(&owned.path().canonicalize().unwrap(), false).unwrap();
        for size in [0usize, 1, 148, 32_767, 32_768, 32_769, 65_537] {
            atomic_write(&dir, "journal", b"retained").unwrap();
            let before = read_name(&dir, "journal").unwrap().metadata().unwrap();
            let payload = (0..size).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            let writes = durability_writes::Recorder::start();
            append_sync(
                &dir,
                "journal",
                before.dev(),
                before.ino(),
                before.len(),
                &payload,
            )
            .unwrap();
            assert_eq!(writes.bytes(), size as u64);
            drop(writes);
            assert_eq!(
                read_optional(&dir, "journal").unwrap().unwrap(),
                [b"retained".as_slice(), payload.as_slice()].concat()
            );
            let after = read_name(&dir, "journal").unwrap().metadata().unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            assert_eq!(after.len(), before.len() + size as u64);
        }

        let before = read_name(&dir, "journal").unwrap().metadata().unwrap();
        let retained = read_optional(&dir, "journal").unwrap().unwrap();
        let writes = durability_writes::Recorder::start();
        let result = append_sync(
            &dir,
            "journal",
            before.dev(),
            before.ino(),
            before.len() + 1,
            &[],
        );
        assert!(matches!(result, Err(Error::Centeral(message))
            if message == "applied sync journal identity or length changed; reopen required"));
        assert_eq!(writes.bytes(), 0);
        assert_eq!(read_optional(&dir, "journal").unwrap().unwrap(), retained);
    }

    #[test]
    fn direct_append_fault_retains_exact_prefix_without_retry() {
        let owned = tempfile::tempdir().unwrap();
        let dir = directory(&owned.path().canonicalize().unwrap(), false).unwrap();
        for size in [1024usize, 32_768, 65_537] {
            let payload = (0..size).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            for cut in [0, 148, size - 1] {
                atomic_write(&dir, "journal", b"retained").unwrap();
                let before = read_name(&dir, "journal").unwrap().metadata().unwrap();
                let fault = append_write_fault::Failure::start(&dir, "journal", cut).unwrap();
                let writes = durability_writes::Recorder::start();
                let result = append_sync(
                    &dir,
                    "journal",
                    before.dev(),
                    before.ino(),
                    before.len(),
                    &payload,
                );
                assert!(matches!(result, Err(Error::Io(error))
                    if error.to_string() == append_write_fault::MESSAGE));
                assert_eq!(writes.bytes(), cut as u64);
                let (successful, failures) = fault.counts();
                assert_eq!(failures, 1, "cleanup must not retry a failed suffix");
                assert_eq!(successful == 0, cut == 0);
                assert_eq!(
                    read_optional(&dir, "journal").unwrap().unwrap(),
                    [b"retained".as_slice(), &payload[..cut]].concat()
                );
                if cut != 0 {
                    let retry = append_sync(
                        &dir,
                        "journal",
                        before.dev(),
                        before.ino(),
                        before.len(),
                        &payload,
                    );
                    assert!(matches!(retry, Err(Error::Centeral(message))
                        if message == "applied sync journal identity or length changed; reopen required"));
                    assert_eq!(fault.counts(), (successful, failures));
                    assert_eq!(writes.bytes(), cut as u64);
                }
            }
        }
    }

    #[test]
    fn callback_and_atomic_errors_keep_original_buffering() {
        let owned = tempfile::tempdir().unwrap();
        let dir = directory(&owned.path().canonicalize().unwrap(), false).unwrap();
        const STOP: &str = "injected callback stop";
        for (size, split) in [(32_767usize, false), (32_768, false), (32_768, true)] {
            atomic_write(&dir, "journal", b"retained").unwrap();
            let before = read_name(&dir, "journal").unwrap().metadata().unwrap();
            let payload = vec![b'x'; size];
            let writes = durability_writes::Recorder::start();
            let result = append_sync_with(
                &dir,
                "journal",
                before.dev(),
                before.ino(),
                before.len(),
                size as u64,
                |writer| {
                    if split {
                        writer.write_all(&payload[..148])?;
                        writer.write_all(&payload[148..])?;
                    } else {
                        writer.write_all(&payload)?;
                    }
                    Err(Error::Centeral(STOP.into()))
                },
            );
            assert!(matches!(result, Err(Error::Centeral(message)) if message == STOP));
            let visible = if size == 32_768 && !split { size } else { 0 };
            assert_eq!(writes.bytes(), visible as u64);
            assert_eq!(
                read_optional(&dir, "journal").unwrap().unwrap(),
                [b"retained".as_slice(), &payload[..visible]].concat()
            );
        }

        let writes = durability_writes::Recorder::start();
        let result = atomic_write_with(&dir, "journal", |writer| {
            writer.write_all(&[b'x'; 1024])?;
            Err(Error::Centeral(STOP.into()))
        });
        assert!(matches!(result, Err(Error::Centeral(message)) if message == STOP));
        assert_eq!(writes.bytes(), 0);
        assert_eq!(
            read_optional(&dir, "journal").unwrap().unwrap(),
            b"retained"
        );
    }
}

pub(crate) fn lock(dir: &Dir) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .follow(FollowSymlinks::No);
    let file = dir.open_with("operation.lock", &options)?.into_std();
    file.try_lock().map_err(|error| {
        Error::Centeral(format!(
            "another synchronization operation is running: {error}"
        ))
    })?;
    Ok(file)
}

#[cfg(test)]
pub(crate) mod durability_writes {
    use std::cell::Cell;
    thread_local! { static BYTES: Cell<Option<u64>> = const { Cell::new(None) }; }
    pub(crate) struct Recorder;
    impl Recorder {
        pub(crate) fn start() -> Self {
            BYTES.with(|value| {
                assert!(value.get().is_none());
                value.set(Some(0));
            });
            Self
        }
        pub(crate) fn bytes(&self) -> u64 {
            BYTES.with(|value| value.get().expect("active recorder"))
        }
    }
    impl Drop for Recorder {
        fn drop(&mut self) {
            BYTES.with(|value| value.set(None));
        }
    }
    pub(super) fn record(length: usize) {
        BYTES.with(|value| {
            if let Some(total) = value.get() {
                value.set(Some(total + length as u64));
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod append_write_fault {
    use super::*;
    use std::cell::RefCell;

    pub(crate) const MESSAGE: &str = "injected journal append write failure";
    struct State {
        identity: (u64, u64),
        remaining: usize,
        writes: usize,
        failures: usize,
    }
    thread_local! {
        static FAILURE: RefCell<Option<State>> = const { RefCell::new(None) };
    }
    pub(crate) struct Failure;
    impl Failure {
        pub(crate) fn start(dir: &Dir, name: &str, after_bytes: usize) -> Result<Self> {
            let metadata = read_name(dir, name)?.metadata()?;
            FAILURE.with(|value| {
                let mut value = value.borrow_mut();
                assert!(value.is_none());
                *value = Some(State {
                    identity: (metadata.dev(), metadata.ino()),
                    remaining: after_bytes,
                    writes: 0,
                    failures: 0,
                });
            });
            Ok(Self)
        }
        pub(crate) fn counts(&self) -> (usize, usize) {
            FAILURE.with(|value| {
                let value = value.borrow();
                let active = value.as_ref().expect("active write failure");
                (active.writes, active.failures)
            })
        }
    }
    impl Drop for Failure {
        fn drop(&mut self) {
            FAILURE.with(|value| *value.borrow_mut() = None);
        }
    }
    pub(super) fn write(file: &mut File, bytes: &[u8]) -> std::io::Result<usize> {
        FAILURE.with(|value| {
            let mut value = value.borrow_mut();
            let Some(active) = value.as_mut() else {
                return file.write(bytes);
            };
            let metadata = file.metadata()?;
            if active.identity != (metadata.dev(), metadata.ino()) || bytes.is_empty() {
                return file.write(bytes);
            }
            if active.remaining == 0 {
                active.failures += 1;
                return Err(std::io::Error::other(MESSAGE));
            }
            let written = file.write(&bytes[..bytes.len().min(active.remaining)])?;
            active.remaining -= written;
            active.writes += usize::from(written != 0);
            Ok(written)
        })
    }
}

#[cfg(all(test, unix))]
pub(crate) mod directory_sync_fault {
    use super::*;
    use std::cell::RefCell;

    pub(crate) const MESSAGE: &str = "injected parent directory sync failure";

    struct State {
        identity: (u64, u64),
        hits: usize,
    }

    thread_local! {
        static FAILURE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    pub(crate) struct Failure;

    impl Failure {
        // The integration test uses a current-thread runtime across awaits.
        pub(crate) fn start(dir: &Dir) -> std::io::Result<Self> {
            let metadata = dir.dir_metadata()?;
            FAILURE.with(|value| {
                let mut value = value.borrow_mut();
                assert!(value.is_none(), "directory sync failure already active");
                *value = Some(State {
                    identity: (metadata.dev(), metadata.ino()),
                    hits: 0,
                });
            });
            Ok(Self)
        }

        pub(crate) fn hits(&self) -> usize {
            FAILURE.with(|value| value.borrow().as_ref().expect("active failure").hits)
        }
    }

    impl Drop for Failure {
        fn drop(&mut self) {
            FAILURE.with(|value| *value.borrow_mut() = None);
        }
    }

    pub(super) fn before_sync(dir: &Dir) -> std::io::Result<()> {
        FAILURE.with(|value| {
            let mut value = value.borrow_mut();
            let Some(failure) = value.as_mut() else {
                return Ok(());
            };
            let metadata = dir.dir_metadata()?;
            if (metadata.dev(), metadata.ino()) == failure.identity {
                failure.hits += 1;
                return Err(std::io::Error::other(MESSAGE));
            }
            Ok(())
        })
    }
}
