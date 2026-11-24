//! Optional public installation metadata. It enables a wire extension, never authority.
use super::verify_installed_executable;
use crate::protocol::HELPER_PATH;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const PROJECTION: &str = "/usr/libexec/centeral-vpn-helper.capabilities.json";
const FORMAT: &str = "centeral.vpn-helper-capabilities.v1";
const ALIASES: &str = "device_name_aliases_v1";
const MAX_PROJECTION: u64 = 4096;
const MAX_HELPER: u64 = 512 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Projection {
    format: String,
    helper_sha256: String,
    capabilities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    mode: u32,
    owner: u32,
    links: u64,
}
impl Identity {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            mode: metadata.mode(),
            owner: metadata.uid(),
            links: metadata.nlink(),
        }
    }
}
#[derive(Clone, PartialEq, Eq)]
struct Observed {
    identity: Identity,
    digest: [u8; 32],
}

/// Captured before the original fixed child launch, never replaced by a later installation.
#[derive(Clone)]
pub(crate) struct NameAliases {
    helper: Observed,
    projection: Observed,
}
impl NameAliases {
    pub(crate) fn capture() -> Option<Self> {
        Self::read().ok()
    }
    pub(crate) fn still_current(&self) -> bool {
        Self::read().is_ok_and(|current| {
            current.helper == self.helper && current.projection == self.projection
        })
    }
    fn read() -> io::Result<Self> {
        let helper_path = Path::new(HELPER_PATH);
        let projection_path = Path::new(PROJECTION);
        verify_installed_executable(helper_path)?;
        // The projection is public, but its parent chain is subject to the same
        // root/non-writable/non-symlink checks as the already trusted helper.
        verify_parent_chain(projection_path)?;
        let (projection, bytes) = read_bound(projection_path, MAX_PROJECTION, true)?;
        let data: Projection = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if data.format != FORMAT || data.capabilities != [ALIASES] {
            return Err(invalid());
        }
        let expected = hex_digest(&data.helper_sha256).ok_or_else(invalid)?;
        let (helper, _) = read_bound(helper_path, MAX_HELPER, false)?;
        if helper.digest != expected {
            return Err(invalid());
        }
        Ok(Self { helper, projection })
    }
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "optional helper capability unavailable",
    )
}
fn verify_parent_chain(path: &Path) -> io::Result<()> {
    for parent in path.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(parent)?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(invalid());
        }
    }
    Ok(())
}
fn read_bound(path: &Path, limit: u64, retain: bool) -> io::Result<(Observed, Vec<u8>)> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    let before = file.metadata()?;
    if !before.is_file()
        || before.uid() != 0
        || before.nlink() != 1
        || before.mode() & 0o022 != 0
        || before.len() > limit
    {
        return Err(invalid());
    }
    let (digest, bytes) = digest_file(&mut file, limit, retain)?;
    let identity = Identity::of(&before);
    if identity != Identity::of(&file.metadata()?)
        || identity != Identity::of(&fs::symlink_metadata(path)?)
    {
        return Err(invalid());
    }
    Ok((Observed { identity, digest }, bytes))
}
fn digest_file(file: &mut File, limit: u64, retain: bool) -> io::Result<([u8; 32], Vec<u8>)> {
    let mut hash = Sha256::new();
    let mut bytes = Vec::new();
    let mut chunk = [0; 64 * 1024];
    let mut count = 0u64;
    loop {
        let got = file.read(&mut chunk)?;
        if got == 0 {
            break;
        }
        count = count.checked_add(got as u64).ok_or_else(invalid)?;
        if count > limit {
            return Err(invalid());
        }
        hash.update(&chunk[..got]);
        if retain {
            bytes.extend_from_slice(&chunk[..got]);
        }
    }
    Ok((hash.finalize().into(), bytes))
}
fn hex_digest(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let mut out = [0; 32];
    for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        fn nibble(b: u8) -> u8 {
            if b <= b'9' { b - b'0' } else { b - b'a' + 10 }
        }
        out[index] = (nibble(pair[0]) << 4) | nibble(pair[1]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projection_is_exact_optional_metadata_not_a_resource_grant() {
        let valid = serde_json::json!({"format":FORMAT,"helper_sha256":"ab".repeat(32),"capabilities":[ALIASES]});
        let parsed: Projection = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(hex_digest(&parsed.helper_sha256), Some([0xab; 32]));
        for bad in ["AB".repeat(32), "a".repeat(63), "g".repeat(64)] {
            assert!(hex_digest(&bad).is_none());
        }
        let mut extra = valid.clone();
        extra["grant"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Projection>(extra).is_err());
        assert!(serde_json::from_value::<Projection>(serde_json::json!({})).is_err());
        let mut unknown = valid;
        unknown["capabilities"] = serde_json::json!(["unknown"]);
        assert_ne!(
            serde_json::from_value::<Projection>(unknown)
                .unwrap()
                .capabilities,
            [ALIASES]
        );
    }
    #[test]
    fn owned_file_digest_is_bounded_and_replacement_changes_original_generation() {
        let path = std::env::temp_dir().join(format!(
            "centeral-alias-capability-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        use std::io::{Seek, Write};
        file.write_all(b"owned-helper").unwrap();
        file.rewind().unwrap();
        let before = Identity::of(&file.metadata().unwrap());
        let (digest, bytes) = digest_file(&mut file, 12, false).unwrap();
        assert!(bytes.is_empty());
        assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(b"owned-helper")));
        file.rewind().unwrap();
        assert!(digest_file(&mut file, 11, true).is_err());
        fs::remove_file(&path).unwrap();
        let replacement = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        assert_ne!(Identity::of(&replacement.metadata().unwrap()), before);
        drop(replacement);
        drop(file);
        fs::remove_file(&path).unwrap();
        // No writer is opened. Optional nonregular metadata must be rejected
        // before it can wait for a FIFO peer during ordinary startup.
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &path,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        let nonregular = read_bound(&path, MAX_PROJECTION, true);
        fs::remove_file(&path).unwrap();
        assert!(nonregular.is_err());
    }
}
