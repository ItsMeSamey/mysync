//! Private adapter for an original Android MobileRuntime CE files directory.
//! The in-process bridge passes its own retained startup path, never a new JNI
//! or Binder path. No authorization/proof constructor is exported from here.
//! Real package/context admission and current native owner are separate gates.
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{self, AtFlags, FileType, Mode, OFlags, Stat},
    process::geteuid,
};
use std::{io, path::Path};

fn refused() -> io::Error {
    io::Error::other("Original Android app directory unavailable")
}
fn os<T>(value: rustix::io::Result<T>) -> io::Result<T> {
    value.map_err(|_| refused())
}
fn owned_directory(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == geteuid().as_raw()
        && stat.st_mode & 0o022 == 0
}
fn exact_node(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino && a.st_uid == b.st_uid && a.st_mode == b.st_mode
}
fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK
}

/// Retained original path-derived directory descriptors. Later verification
/// checks named files dir against original identity, and app-data root against
/// the original location. A renamed/replaced root fails closed, never attaches
/// to a replacement credential-protected directory.
pub(super) struct OriginalMobileJournalRoot {
    app_data: OwnedFd,
    files: OwnedFd,
    app_data_path: std::path::PathBuf,
    app_identity: Stat,
    files_identity: Stat,
}
impl OriginalMobileJournalRoot {
    pub(super) fn from_retained_mobile_files(files_dir: &Path) -> io::Result<Self> {
        if !files_dir.is_absolute()
            || files_dir.file_name().and_then(|s| s.to_str()) != Some("files")
        {
            return Err(refused());
        }
        let app_data_path = files_dir.parent().ok_or_else(refused)?;
        let app_data = os(fs::open(app_data_path, dir_flags(), Mode::empty()))?;
        let files = os(fs::openat(&app_data, "files", dir_flags(), Mode::empty()))?;
        let app_identity = os(fs::fstat(&app_data))?;
        let files_identity = os(fs::fstat(&files))?;
        if !owned_directory(&app_identity) || !owned_directory(&files_identity) {
            return Err(refused());
        }
        let original = Self {
            app_data,
            files,
            app_data_path: app_data_path.to_owned(),
            app_identity,
            files_identity,
        };
        original.verify_original()?;
        Ok(original)
    }

    fn verify_original(&self) -> io::Result<()> {
        let app = os(fs::statat(
            fs::CWD,
            &self.app_data_path,
            AtFlags::SYMLINK_NOFOLLOW,
        ))?;
        let files = os(fs::statat(
            &self.app_data,
            "files",
            AtFlags::SYMLINK_NOFOLLOW,
        ))?;
        if !owned_directory(&app)
            || !owned_directory(&files)
            || !exact_node(&app, &self.app_identity)
            || !exact_node(&files, &self.files_identity)
            || !exact_node(&os(fs::fstat(&self.app_data))?, &self.app_identity)
            || !exact_node(&os(fs::fstat(&self.files))?, &self.files_identity)
        {
            return Err(refused());
        }
        Ok(())
    }

    /// Only the actual native upload owner can invoke this private closure
    /// around reconstruction/verification of an expected journal frame.
    /// The closure must not return a completed external mutation; verification
    /// failure after force aborts proof publication.
    pub(super) fn verify_frame<T>(
        &self,
        verifier: impl FnOnce(BorrowedFd<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        self.verify_original()?;
        let value = verifier(self.app_data.as_fd())?;
        self.verify_original()?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn original_mobile_directory_replacement_never_yields_proof() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("app");
        std::fs::create_dir(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let files = root.join("files");
        std::fs::create_dir(&files)?;
        std::fs::set_permissions(&files, std::fs::Permissions::from_mode(0o700))?;
        let actual = OriginalMobileJournalRoot::from_retained_mobile_files(&files)?;
        actual.verify_frame(|fd| {
            assert!(owned_directory(&os(fs::fstat(fd))?));
            Ok(())
        })?;
        std::fs::rename(&files, root.join("original-files"))?;
        std::fs::create_dir(&files)?;
        assert!(actual.verify_frame(|_| Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn symlink_and_unsafe_directory_do_not_establish_root() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("app");
        std::fs::create_dir(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let files = root.join("files");
        let other = root.join("other");
        std::fs::create_dir(&other)?;
        symlink(&other, &files)?;
        assert!(OriginalMobileJournalRoot::from_retained_mobile_files(&files).is_err());
        std::fs::remove_file(&files)?;
        std::fs::create_dir(&files)?;
        std::fs::set_permissions(&files, std::fs::Permissions::from_mode(0o777))?;
        assert!(OriginalMobileJournalRoot::from_retained_mobile_files(&files).is_err());
        Ok(())
    }
}
