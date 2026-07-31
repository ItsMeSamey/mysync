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
    pub version: u16,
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
                version: crate::PROTOCOL_VERSION,
                path: path.into(),
                size: bytes.len() as u64,
                modified_ms,
                chunks: refs,
            },
            chunks,
        ))
    }

    pub fn verify_chunks(&self, chunks: &[Vec<u8>]) -> Result<()> {
        if chunks.len() != self.chunks.len() {
            return Err(Error::Protocol(
                "chunk count does not match manifest".into(),
            ));
        }
        let mut total = 0u64;
        for (expected, actual) in self.chunks.iter().zip(chunks) {
            if expected.size as usize != actual.len() || expected.hash != hash(actual) {
                return Err(Error::Protocol("file chunk failed verification".into()));
            }
            total += actual.len() as u64;
        }
        if total != self.size {
            return Err(Error::Protocol("file size does not match manifest".into()));
        }
        Ok(())
    }
}

pub fn hash(bytes: &[u8]) -> [u8; 32] {
    let digest = Blake2b512::digest(bytes);
    digest[..32].try_into().unwrap()
}

fn validate_relative_path(value: &str) -> Result<()> {
    let path = Path::new(value);
    if value.is_empty()
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(Error::InvalidInput(
            "file paths must be safe relative paths".into(),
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
    fn traversal_and_absolute_paths_are_rejected() {
        assert!(FileManifest::from_bytes("../secret", 0, b"x").is_err());
        assert!(FileManifest::from_bytes("/etc/passwd", 0, b"x").is_err());
    }
}
