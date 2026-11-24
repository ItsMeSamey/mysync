use crate::{Error, Result};
use blake2::{Blake2b512, Digest};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

pub const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRef {
    pub hash: [u8; 32],
    pub size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileManifest {
    pub path: String,
    pub size: u64,
    pub modified_ms: u64,
    pub chunks: Vec<ChunkRef>,
}

impl FileManifest {
    pub fn from_bytes(path: &str, modified_ms: u64, bytes: &[u8]) -> Result<(Self, Vec<Vec<u8>>)> {
        validate_relative_path(path)?;
        let chunks: Vec<Vec<u8>> = bytes
            .chunks(DEFAULT_CHUNK_SIZE)
            .map(<[u8]>::to_vec)
            .collect();
        let refs = chunks
            .iter()
            .map(|chunk| ChunkRef {
                hash: hash(chunk),
                size: chunk.len() as u32,
            })
            .collect();
        Ok((
            Self {
                path: path.into(),
                size: bytes.len() as u64,
                modified_ms,
                chunks: refs,
            },
            chunks,
        ))
    }

    pub fn verify_chunks(&self, chunks: &[Vec<u8>]) -> Result<()> {
        validate_relative_path(&self.path)?;
        let expected_count = if self.size == 0 {
            0
        } else {
            self.size
                .checked_sub(1)
                .and_then(|value| value.checked_div(DEFAULT_CHUNK_SIZE as u64))
                .and_then(|value| value.checked_add(1))
                .ok_or_else(|| Error::Protocol("file chunk count overflows u64".into()))?
        };
        if u64::try_from(self.chunks.len()).ok() != Some(expected_count) {
            return Err(Error::Protocol(
                "manifest chunk count does not match file size".into(),
            ));
        }
        if chunks.len() != self.chunks.len() {
            return Err(Error::Protocol(
                "chunk count does not match manifest".into(),
            ));
        }
        let mut total = 0u64;
        for (index, (expected, actual)) in self.chunks.iter().zip(chunks).enumerate() {
            let expected_size = if index + 1 == self.chunks.len() {
                let prefix = (index as u64)
                    .checked_mul(DEFAULT_CHUNK_SIZE as u64)
                    .ok_or_else(|| Error::Protocol("file chunk offset overflows u64".into()))?;
                let remaining = self.size.checked_sub(prefix).ok_or_else(|| {
                    Error::Protocol("final chunk offset exceeds declared file size".into())
                })?;
                usize::try_from(remaining).map_err(|_| {
                    Error::Protocol("final chunk size exceeds platform limits".into())
                })?
            } else {
                DEFAULT_CHUNK_SIZE
            };
            if expected_size > DEFAULT_CHUNK_SIZE
                || expected.size as usize != expected_size
                || actual.len() != expected_size
                || expected.hash != hash(actual)
            {
                return Err(Error::Protocol("file chunk failed verification".into()));
            }
            total = total
                .checked_add(actual.len() as u64)
                .ok_or_else(|| Error::Protocol("file size overflows u64".into()))?;
        }
        if total != self.size {
            return Err(Error::Protocol("file size does not match manifest".into()));
        }
        Ok(())
    }
}

pub fn hash(bytes: &[u8]) -> [u8; 32] {
    let digest = Blake2b512::digest(bytes);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&digest[..32]);
    hash
}

fn validate_relative_path(value: &str) -> Result<()> {
    let path = Path::new(value);
    let portable_components = value.replace('\\', "/");
    if value.is_empty()
        || value.contains('\0')
        || path.is_absolute()
        || portable_components.starts_with('/')
        || portable_components
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(Error::InvalidInput(
            "file paths must be non-empty portable relative paths without traversal".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_chunks_and_verifies_content() {
        let bytes = vec![42; DEFAULT_CHUNK_SIZE + 7];
        let (manifest, chunks) = FileManifest::from_bytes("photos/a.jpg", 10, &bytes).unwrap();
        assert_eq!(chunks.len(), 2);
        manifest.verify_chunks(&chunks).unwrap();
    }

    #[test]
    fn corruption_is_detected() {
        let (manifest, mut chunks) = FileManifest::from_bytes("a", 0, b"hello").unwrap();
        chunks[0][0] ^= 1;
        assert!(manifest.verify_chunks(&chunks).is_err());
    }

    #[test]
    fn malformed_manifest_layout_is_rejected() {
        let mut manifest = FileManifest {
            path: "safe/file".into(),
            size: 1,
            modified_ms: 0,
            chunks: Vec::new(),
        };
        assert!(manifest.verify_chunks(&[]).is_err());

        manifest.path = "../escape".into();
        manifest.size = 0;
        assert!(manifest.verify_chunks(&[]).is_err());

        let (mut manifest, chunks) = FileManifest::from_bytes("safe/file", 0, b"x").unwrap();
        manifest.chunks[0].size = 2;
        assert!(manifest.verify_chunks(&chunks).is_err());
    }

    #[test]
    fn traversal_and_absolute_paths_are_rejected() {
        assert!(FileManifest::from_bytes("../secret", 0, b"x").is_err());
        assert!(FileManifest::from_bytes("/etc/passwd", 0, b"x").is_err());
        assert!(FileManifest::from_bytes(r"..\secret", 0, b"x").is_err());
        assert!(FileManifest::from_bytes("a/./b", 0, b"x").is_err());
        assert!(FileManifest::from_bytes("a//b", 0, b"x").is_err());
        assert!(FileManifest::from_bytes(".", 0, b"x").is_err());
    }
}
