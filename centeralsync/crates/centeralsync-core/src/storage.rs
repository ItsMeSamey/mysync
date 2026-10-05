//! Filesystem access stays relative to pinned, non-symlink directory handles.
use super::{Error, Result, validate_path};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

pub(crate) fn directory(path: &Path, create: bool) -> Result<Dir> {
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
    let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())?;
    for name in names {
        dir = child_directory(&dir, name, create)?;
    }
    Ok(dir)
}

#[cfg(unix)]
fn sync_directory(dir: &Dir) -> std::io::Result<()> {
    // A cloned capability directory may retain Linux O_PATH, which fsync
    // rejects. Reopen the pinned directory itself for reading; resolving "."
    // relative to its handle stays anchored even if its former name changes.
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    dir.open_with(".", &options)?.sync_all()
}

fn child_directory(parent: &Dir, name: &std::ffi::OsStr, create: bool) -> Result<Dir> {
    match parent.open_dir_nofollow(name) {
        Ok(dir) => Ok(dir),
        Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
            match parent.create_dir(name) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            Ok(parent.open_dir_nofollow(name)?)
        }
        Err(error) => Err(error.into()),
    }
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
        dir = child_directory(&dir, part.as_ref(), create)?;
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

pub(crate) struct Temporary {
    pub(crate) file: Option<File>,
    dir: Dir,
    name: String,
}

pub(crate) struct Claim {
    pub(crate) dir: Dir,
    pub(crate) name: String,
    pub(crate) location: String,
}

/// Never unlink user bytes. A renamed inode also retains writes from an editor
/// that already had the original file open.
pub(crate) fn claim(dir: &Dir, name: &str, prefix: &str) -> Result<Claim> {
    check_target(dir, name)?;
    claim_unchecked(dir, name, prefix)
}

pub(crate) fn claim_directory(dir: &Dir, name: &str, prefix: &str) -> Result<Claim> {
    if !dir.symlink_metadata(name)?.is_dir() {
        return Err(Error::UnsafePath(name.into()));
    }
    claim_unchecked(dir, name, prefix)
}

fn claim_unchecked(dir: &Dir, name: &str, prefix: &str) -> Result<Claim> {
    let recovery = format!(
        ".centeralsync-preserved-{}",
        hex::encode(rand::random::<[u8; 16]>())
    );
    dir.create_dir(&recovery)?;
    let backup = dir.open_dir_nofollow(&recovery)?;
    if let Err(error) = dir.rename(name, &backup, name) {
        let _ = dir.remove_dir(&recovery);
        return Err(error.into());
    }
    let location = if prefix.is_empty() {
        format!("{recovery}/{name}")
    } else {
        format!("{prefix}/{recovery}/{name}")
    };
    #[cfg(unix)]
    {
        // The recovery entry must reach durable storage before another file is
        // published under the original name. On failure, keep the claimed bytes
        // and expose their location instead of continuing the replacement.
        let synced = sync_directory(&backup).and_then(|()| sync_directory(dir));
        if let Err(error) = synced {
            return Err(Error::Preserved {
                message: format!("cannot make retained recovery entry durable: {error}"),
                location,
            });
        }
    }
    Ok(Claim {
        dir: backup,
        name: name.into(),
        location,
    })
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

    pub(crate) fn publish(mut self, target: &str) -> Result<()> {
        self.file
            .as_mut()
            .expect("temporary file is open")
            .flush()?;
        self.file
            .as_ref()
            .expect("temporary file is open")
            .sync_all()?;
        self.dir.hard_link(&self.name, &self.dir, target)?;
        self.file.take();
        #[cfg(unix)]
        sync_directory(&self.dir)?;
        Ok(())
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        self.file.take();
        let _ = self.dir.remove_file(&self.name);
    }
}

pub(crate) fn atomic_write(dir: &Dir, name: &str, bytes: &[u8]) -> Result<()> {
    let mut temporary = Temporary::new(dir)?;
    temporary
        .file
        .as_mut()
        .expect("temporary file is open")
        .write_all(bytes)?;
    temporary.persist(name)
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
