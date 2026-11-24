//! Read-only, held directory identity for managed folder admission.
//!
//! This pins a live directory and verifies its selected spelling and ancestry.
//! It does not lock names against later renames, exclude other sync processes,
//! or authenticate a persisted snapshot. A saved device/inode can be reused
//! after old handles disappear: restart checks compare current filesystem
//! identities, not historical or cryptographic provenance.
//! Unix and Windows follow the existing core cap-fs-ext device/inode contract.
//! Its Windows inode is a u64 file index; that API does not establish the full
//! 128-bit identity used by ReFS. This module does not claim ReFS qualification.
#[cfg(any(unix, windows))]
use super::storage;
use super::{Error, Result};
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

const SNAPSHOT_VERSION: u8 = 1;

/// A filesystem-provided directory identity, never a lexical path prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryIdentity {
    device: u64,
    inode: u64,
}

impl DirectoryIdentity {
    pub fn device(&self) -> u64 {
        self.device
    }
    pub fn inode(&self) -> u64 {
        self.inode
    }
}

/// Persistable description only. Deserialization does not create a capability.
/// Reopen its selected path and call RootProof::verify_snapshot before use.
/// Serialization errors (including a non-Unicode PathBuf) must be propagated by
/// a registry; callers must never substitute a lossy path or skip verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootSnapshot {
    version: u8,
    identity_scheme: String,
    selected_path: PathBuf,
    identity: DirectoryIdentity,
    ancestry: Vec<DirectoryIdentity>,
}

impl RootSnapshot {
    pub fn selected_path(&self) -> &Path {
        &self.selected_path
    }
    pub fn identity(&self) -> DirectoryIdentity {
        self.identity
    }
    /// Includes filesystem root and selected directory, in traversal order.
    pub fn ancestry(&self) -> &[DirectoryIdentity] {
        &self.ancestry
    }
    pub fn identity_scheme(&self) -> &str {
        &self.identity_scheme
    }
}

/// Non-cloneable live capability. It exposes no writable directory operations.
/// Hold it through admission/use, and revalidate before starting each operation.
#[derive(Debug)]
pub struct RootProof {
    #[cfg(any(unix, windows))]
    directory: Dir,
    snapshot: RootSnapshot,
}

fn unavailable() -> Error {
    Error::Centeral("Stable no-follow directory identity is unavailable on this platform; the selected folder was not adopted.".into())
}
fn changed() -> Error {
    Error::Centeral("The selected folder or its ancestry changed. Keep existing data and select the original folder again before continuing.".into())
}

#[cfg(any(unix, windows))]
fn identity_scheme() -> String {
    format!("{}-device-inode-v1", std::env::consts::OS)
}

#[cfg(any(unix, windows))]
fn identity(directory: &Dir) -> Result<DirectoryIdentity> {
    use cap_fs_ext::MetadataExt;
    let metadata = directory.dir_metadata()?;
    if !metadata.is_dir() || metadata.ino() == 0 {
        return Err(unavailable());
    }
    Ok(DirectoryIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(any(unix, windows))]
fn ancestry(path: &Path, directory: &Dir) -> Result<Vec<DirectoryIdentity>> {
    storage::directory_ancestry(path, directory)?
        .into_iter()
        .map(|(device, inode)| {
            if inode == 0 {
                return Err(unavailable());
            }
            Ok(DirectoryIdentity { device, inode })
        })
        .collect()
}

impl RootProof {
    /// Opens an existing directory through the core's component-by-component
    /// no-follow traversal. Never creates a directory or canonicalizes symlinks.
    /// Empty selection and parent traversal are rejected explicitly.
    #[cfg(any(unix, windows))]
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let selected = path.as_ref();
        if selected.as_os_str().is_empty()
            || selected
                .components()
                .any(|part| part == Component::ParentDir)
        {
            return Err(Error::UnsafePath(selected.display().to_string()));
        }
        // Resolve a relative selection once so later cwd changes cannot retarget it.
        // absolute does not follow symlinks; storage::directory rejects each link.
        let selected_path = std::path::absolute(selected)?;
        let directory = storage::directory(&selected_path, false)?;
        let identity = identity(&directory)?;
        let ancestry = ancestry(&selected_path, &directory)?;
        if ancestry.last() != Some(&identity) {
            return Err(changed());
        }
        Ok(Self {
            directory,
            snapshot: RootSnapshot {
                version: SNAPSHOT_VERSION,
                identity_scheme: identity_scheme(),
                selected_path,
                identity,
                ancestry,
            },
        })
    }

    #[cfg(not(any(unix, windows)))]
    pub fn open_existing(_path: impl AsRef<Path>) -> Result<Self> {
        Err(unavailable())
    }

    pub fn selected_path(&self) -> &Path {
        self.snapshot.selected_path()
    }
    pub fn snapshot(&self) -> &RootSnapshot {
        &self.snapshot
    }

    /// Internal filesystem capability for a checked managed cycle. Clone the
    /// retained descriptor itself; reopening the pathname independently could
    /// bind mutations to a different directory than the verified proof.
    #[cfg(any(unix, windows))]
    pub(super) fn try_clone_directory(&self) -> Result<Dir> {
        self.verify_current()?;
        let directory = self.directory.try_clone()?;
        if identity(&directory)? != self.snapshot.identity {
            return Err(changed());
        }
        Ok(directory)
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn try_clone_directory(&self) -> Result<Dir> {
        Err(unavailable())
    }

    /// Reopen the current path without following links and compare both retained
    /// handle identity and the entire traversal ancestry. This is an observation,
    /// not an exclusion lock against a rename occurring after it returns.
    #[cfg(any(unix, windows))]
    pub fn verify_current(&self) -> Result<()> {
        let reopened = storage::directory(self.selected_path(), false)?;
        if identity(&self.directory)? != self.snapshot.identity
            || identity(&reopened)? != self.snapshot.identity
            || ancestry(self.selected_path(), &reopened)? != self.snapshot.ancestry
        {
            return Err(changed());
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    pub fn verify_current(&self) -> Result<()> {
        Err(unavailable())
    }

    /// A deserialized description is usable only after equality to a freshly
    /// revalidated live proof. Malformed or foreign-platform descriptions fail.
    pub fn verify_snapshot(&self, saved: &RootSnapshot) -> Result<()> {
        self.verify_current()?;
        if saved.version != SNAPSHOT_VERSION
            || !saved.selected_path.is_absolute()
            || saved
                .selected_path
                .components()
                .any(|part| part == Component::ParentDir)
            || saved.ancestry.is_empty()
            || saved.ancestry.last() != Some(&saved.identity)
            || saved != &self.snapshot
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Equal roots or ancestor/descendant roots overlap. Shared distant ancestors
    /// alone do not make sibling directories overlap. Both live proofs must still
    /// match their original paths; an invalid proof is an error, never false.
    pub fn overlaps(&self, other: &Self) -> Result<bool> {
        self.verify_current()?;
        other.verify_current()?;
        Ok(self.snapshot.ancestry.contains(&other.snapshot.identity)
            || other.snapshot.ancestry.contains(&self.snapshot.identity))
    }
}

#[cfg(test)]
#[path = "root_proof_tests.rs"]
mod tests;
