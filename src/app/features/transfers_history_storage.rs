//! Durability barriers for Send's private history and operation journal.
use std::{fs, path::Path};

pub(super) fn flush_existing(path: &Path) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // FlushFileBuffers requires write access. Never create or truncate on recovery.
    #[cfg(windows)]
    options.write(true);
    options
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(super::describe)
}

#[cfg(not(windows))]
pub(super) fn sync_directory(path: &Path) -> Result<(), String> {
    fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(super::describe)
}

pub(super) fn publish(temporary: &Path, path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Transfer history needs a parent directory")?;
    if temporary.parent() != Some(parent) {
        return Err("Transfer history publication requires the same directory".into());
    }
    // Callers already flushed and closed the regular file. MoveFileExW with
    // WRITE_THROUGH and REPLACE_EXISTING publishes its name on Windows.
    #[cfg(windows)]
    {
        atomicwrites::replace_atomic(temporary, path).map_err(super::describe)
    }
    #[cfg(not(windows))]
    {
        fs::rename(temporary, path).map_err(super::describe)?;
        sync_directory(parent)
    }
}

pub(super) fn create_directory(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Transfer history needs a parent directory")?;
    #[cfg(windows)]
    {
        // Publish only our newly created empty sibling, without replacing live history.
        let temporary = parent.join(format!(
            ".centeral-send-directory-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&temporary).map_err(super::describe)?;
        atomicwrites::move_atomic(&temporary, path).map_err(|error| {
            format!(
                "Transfer directory publication failed: {error}. Staging path: {}",
                temporary.display()
            )
        })
    }
    #[cfg(not(windows))]
    {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(path) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(path)
                        .map_err(super::describe)?
                        .is_dir() => {}
            Err(error) => return Err(super::describe(error)),
        }
        sync_directory(parent)
    }
}
