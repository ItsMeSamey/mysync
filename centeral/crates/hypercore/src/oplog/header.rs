use compact_encoding::{
    CompactEncoding, EncodingError, decode_usize, map_encode, sum_encoded_size, take_array,
    write_array,
};
use ed25519_dalek::{PUBLIC_KEY_LENGTH, SECRET_KEY_LENGTH, SigningKey};

use crate::HypercoreError;
use crate::crypto::{DEFAULT_NAMESPACE, Manifest, ManifestSigner, default_signer_manifest};
use crate::{PartialKeypair, VerifyingKey};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyValue {
    pub(crate) key: String,
    pub(crate) value: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum UserDataUndo {
    Replaced { index: usize, value: Vec<u8> },
    Removed { index: usize, entry: KeyValue },
    Inserted { index: usize },
}

impl CompactEncoding for KeyValue {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(sum_encoded_size!(self.key, self.value))
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        Ok(map_encode!(buffer, self.key, self.value))
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (key, rest) = crate::encoding::decode_string_lossy(buffer)?;
        let (value, rest) = Vec::<u8>::decode(rest)?;
        Ok((Self { key, value }, rest))
    }
}

impl compact_encoding::VecEncodable for KeyValue {
    fn vec_encoded_size(vec: &[Self]) -> Result<usize, EncodingError> {
        let mut size = vec.len().encoded_size()?;
        for value in vec {
            size += value.encoded_size()?;
        }
        Ok(size)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExternalHeader {
    pub(crate) start: u64,
    pub(crate) length: u64,
}

impl CompactEncoding for ExternalHeader {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(crate::encoding::uint_encoded_size(self.start)?
            + crate::encoding::uint_encoded_size(self.length)?)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = crate::encoding::encode_uint(self.start, buffer)?;
        crate::encoding::encode_uint(self.length, rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (start, rest) = crate::encoding::decode_uint(buffer)?;
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        Ok((Self { start, length }, rest))
    }
}

#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "header descriptors are short-lived open-time values; boxing the common inline header would add an unnecessary allocation"
)]
pub(crate) enum HeaderDescriptor {
    Inline(Header),
    External(ExternalHeader),
}

/// Oplog header.
#[derive(Debug, Clone)]
pub(crate) struct Header {
    pub(crate) key: [u8; 32],
    pub(crate) manifest: Option<Manifest>,
    pub(crate) key_pair: Option<PartialKeypair>,
    pub(crate) user_data: Vec<KeyValue>,
    pub(crate) tree: HeaderTree,
    pub(crate) hints: HeaderHints,
}

impl Header {
    /// Create a Hypercore 11 header using the same key/manifest defaults as JS.
    pub(crate) fn new(
        key: Option<[u8; 32]>,
        key_pair: Option<PartialKeypair>,
        manifest: Option<Manifest>,
        compat: bool,
        explicit_compat: bool,
    ) -> Result<Self, HypercoreError> {
        if compat
            && let (Some(key), Some(key_pair)) = (key.as_ref(), key_pair.as_ref())
            && key != &key_pair.public.to_bytes()
        {
            return Err(HypercoreError::BadArgument {
                context: "Key must match publicKey when in compat mode".into(),
            });
        }

        let default_manifest = manifest.is_none()
            && (explicit_compat
                || key.is_none()
                || key_pair
                    .as_ref()
                    .zip(key.as_ref())
                    .is_some_and(|(key_pair, key)| key_pair.public.to_bytes() == *key));
        let manifest = if default_manifest {
            let public_key = key
                .or_else(|| key_pair.as_ref().map(|key_pair| key_pair.public.to_bytes()))
                .ok_or_else(|| HypercoreError::BadArgument {
                    context: "Default manifest requires a key or key pair".into(),
                })?;
            Some(default_signer_manifest(public_key))
        } else {
            manifest
        };

        if let Some(manifest) = manifest.as_ref() {
            manifest.validate()?;
        }

        let key = match key {
            Some(key) => key,
            None => {
                let manifest = manifest
                    .as_ref()
                    .ok_or_else(|| HypercoreError::BadArgument {
                        context: "Creating a core without a key requires a manifest".into(),
                    })?;
                manifest.key(compat)?
            }
        };

        Ok(Self {
            key,
            manifest,
            key_pair,
            user_data: vec![],
            tree: HeaderTree::new(),
            hints: HeaderHints::default(),
        })
    }

    pub(crate) fn decode_descriptor(
        buffer: &[u8],
    ) -> Result<(HeaderDescriptor, &[u8]), EncodingError> {
        let (version, rest) = crate::encoding::decode_uint(buffer)?;
        if version > 1 {
            return Err(EncodingError::invalid_data(&format!(
                "Invalid oplog header version {version}"
            )));
        }
        if version == 0 {
            let (header, rest) = decode_legacy_v0(rest)?;
            return Ok((HeaderDescriptor::Inline(header), rest));
        }

        let (flags, rest) = crate::encoding::decode_uint(rest)?;
        if flags & 1 != 0 {
            let (external, rest) = ExternalHeader::decode(rest)?;
            return Ok((HeaderDescriptor::External(external), rest));
        }

        let (key, rest) = take_array::<32>(rest)?;
        let (manifest, rest) = if flags & 2 != 0 {
            let (manifest, rest) = Manifest::decode(rest)?;
            (Some(manifest), rest)
        } else {
            (None, rest)
        };
        let (key_pair, rest) = if flags & 4 != 0 {
            let (key_pair, rest) = PartialKeypair::decode(rest)?;
            (Some(key_pair), rest)
        } else {
            (None, rest)
        };
        let (user_data, rest) = crate::encoding::decode_bounded_vec::<KeyValue>(rest)?;
        let (tree, rest) = HeaderTree::decode(rest)?;
        let (hints, rest) = HeaderHints::decode(rest)?;
        Ok((
            HeaderDescriptor::Inline(Header {
                key,
                manifest,
                key_pair,
                user_data,
                tree,
                hints,
            }),
            rest,
        ))
    }

    pub(crate) fn encode_external_descriptor(
        external: ExternalHeader,
    ) -> Result<Vec<u8>, EncodingError> {
        let size = 1u64.encoded_size()? + 1u64.encoded_size()? + external.encoded_size()?;
        let mut encoded = vec![0u8; size];
        let rest = 1u64.encode(&mut encoded)?;
        let rest = 1u64.encode(rest)?;
        let rest = external.encode(rest)?;
        debug_assert!(rest.is_empty());
        Ok(encoded)
    }

    pub(crate) fn user_data(&self, key: &str) -> Option<&[u8]> {
        self.user_data
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.value.as_slice())
    }

    pub(crate) fn take_user_data_entries(&mut self) -> Vec<(String, Vec<u8>)> {
        std::mem::take(&mut self.user_data)
            .into_iter()
            .map(|entry| (entry.key, entry.value))
            .collect()
    }

    pub(crate) fn replace_user_data_entries(&mut self, entries: Vec<(String, Vec<u8>)>) {
        self.user_data = entries
            .into_iter()
            .map(|(key, value)| KeyValue { key, value })
            .collect();
    }

    pub(crate) fn set_user_data(&mut self, key: String, value: Option<Vec<u8>>) {
        let _ = self.update_user_data(key, value);
    }

    pub(crate) fn update_user_data(
        &mut self,
        key: String,
        value: Option<Vec<u8>>,
    ) -> Option<UserDataUndo> {
        if let Some(index) = self.user_data.iter().position(|entry| entry.key == key) {
            return match value {
                Some(value) => {
                    let previous = std::mem::replace(&mut self.user_data[index].value, value);
                    Some(UserDataUndo::Replaced {
                        index,
                        value: previous,
                    })
                }
                None => Some(UserDataUndo::Removed {
                    index,
                    entry: self.user_data.remove(index),
                }),
            };
        }
        let value = value?;
        let index = self.user_data.len();
        self.user_data.push(KeyValue { key, value });
        Some(UserDataUndo::Inserted { index })
    }

    pub(crate) fn rollback_user_data(&mut self, undo: UserDataUndo) {
        match undo {
            UserDataUndo::Replaced { index, value } => {
                if let Some(entry) = self.user_data.get_mut(index) {
                    entry.value = value;
                }
            }
            UserDataUndo::Removed { index, entry } => {
                self.user_data
                    .insert(index.min(self.user_data.len()), entry);
            }
            UserDataUndo::Inserted { index } => {
                if index < self.user_data.len() {
                    self.user_data.remove(index);
                }
            }
        }
    }
}

/// Oplog header tree.
#[derive(Debug, PartialEq, Clone)]
pub(crate) struct HeaderTree {
    pub(crate) fork: u64,
    pub(crate) length: u64,
    pub(crate) root_hash: Box<[u8]>,
    pub(crate) signature: Box<[u8]>,
}

impl HeaderTree {
    pub(crate) fn new() -> Self {
        Self {
            fork: 0,
            length: 0,
            root_hash: Box::new([]),
            signature: Box::new([]),
        }
    }
}

impl CompactEncoding for HeaderTree {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(crate::encoding::uint_encoded_size(self.fork)?
            + crate::encoding::uint_encoded_size(self.length)?
            + self.root_hash.encoded_size()?
            + self.signature.encoded_size()?)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = crate::encoding::encode_uint(self.fork, buffer)?;
        let rest = crate::encoding::encode_uint(self.length, rest)?;
        let rest = self.root_hash.encode(rest)?;
        self.signature.encode(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (fork, rest) = crate::encoding::decode_uint(buffer)?;
        let (length, rest) = crate::encoding::decode_uint(rest)?;
        let (root_hash, rest) = Box::<[u8]>::decode(rest)?;
        let (signature, rest) = Box::<[u8]>::decode(rest)?;
        Ok((
            Self {
                fork,
                length,
                root_hash,
                signature,
            },
            rest,
        ))
    }
}

/// JS/libsodium stores an Ed25519 secret as secret(32) || public(32).
impl CompactEncoding for PartialKeypair {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(1 + PUBLIC_KEY_LENGTH
            + match self.secret {
                Some(_) => 1 + SECRET_KEY_LENGTH + PUBLIC_KEY_LENGTH,
                None => 1,
            })
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let public_key = self.public.as_bytes().to_vec();
        let rest = public_key.encode(buffer)?;
        match &self.secret {
            Some(sk) => {
                let sk_bytes = [&sk.to_bytes()[..], &public_key[..]].concat();
                sk_bytes.encode(rest)
            }
            None => Vec::<u8>::new().encode(rest),
        }
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        const FULL_SIGNING_KEY_LENGTH: usize = SECRET_KEY_LENGTH + PUBLIC_KEY_LENGTH;
        let (pk_len, rest) = decode_usize(buffer)?;
        let (public, rest) = match pk_len {
            PUBLIC_KEY_LENGTH => {
                let (pk_bytes, rest) = take_array::<PUBLIC_KEY_LENGTH>(rest)?;
                let public = VerifyingKey::from_bytes(&pk_bytes).map_err(|e| {
                    EncodingError::invalid_data(&format!("Could not decode public key: {e}"))
                })?;
                (public, rest)
            }
            len => {
                return Err(EncodingError::invalid_data(&format!(
                    "Incorrect public key length: {len}, expected {PUBLIC_KEY_LENGTH}"
                )));
            }
        };
        let (sk_len, rest) = decode_usize(rest)?;
        let (secret, rest) = match sk_len {
            0 => (None, rest),
            FULL_SIGNING_KEY_LENGTH => {
                let (full, rest) = take_array::<FULL_SIGNING_KEY_LENGTH>(rest)?;
                let (secret, public_suffix) = full.split_at(SECRET_KEY_LENGTH);
                if public_suffix != public.as_bytes() {
                    return Err(EncodingError::invalid_data(
                        "Secret key public suffix does not match public key",
                    ));
                }
                let secret: [u8; SECRET_KEY_LENGTH] = secret.try_into().map_err(|_| {
                    EncodingError::invalid_data("Invalid Ed25519 secret key length")
                })?;
                (Some(SigningKey::from_bytes(&secret)), rest)
            }
            len => {
                return Err(EncodingError::invalid_data(&format!(
                    "Incorrect secret key length: {len}, expected {FULL_SIGNING_KEY_LENGTH}"
                )));
            }
        };
        Ok((PartialKeypair { public, secret }, rest))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReorgHint {
    pub(crate) from: u64,
    pub(crate) to: u64,
    pub(crate) ancestors: u64,
}

impl CompactEncoding for ReorgHint {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(crate::encoding::uint_encoded_size(self.from)?
            + crate::encoding::uint_encoded_size(self.to)?
            + crate::encoding::uint_encoded_size(self.ancestors)?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = crate::encoding::encode_uint(self.from, buffer)?;
        let rest = crate::encoding::encode_uint(self.to, rest)?;
        crate::encoding::encode_uint(self.ancestors, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (from, rest) = crate::encoding::decode_uint(buffer)?;
        let (to, rest) = crate::encoding::decode_uint(rest)?;
        let (ancestors, rest) = crate::encoding::decode_uint(rest)?;
        Ok((
            Self {
                from,
                to,
                ancestors,
            },
            rest,
        ))
    }
}

impl compact_encoding::VecEncodable for ReorgHint {
    fn vec_encoded_size(vec: &[Self]) -> Result<usize, EncodingError> {
        let mut size = vec.len().encoded_size()?;
        for value in vec {
            size += value.encoded_size()?;
        }
        Ok(size)
    }
}

/// Oplog header hints.
#[derive(Debug, Clone, Default)]
pub(crate) struct HeaderHints {
    pub(crate) reorgs: Vec<ReorgHint>,
    pub(crate) contiguous_length: u64,
    pub(crate) remote_contiguous_length: u64,
    pub(crate) recovering: u64,
}

impl CompactEncoding for HeaderHints {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        // The first two fields are the historical Hypercore oplog-hints layout.
        // Rust appends remote-contiguous/recovery values as a backward-compatible
        // extension because this storage backend has no separate CoreStorage hints
        // record. Older Rust decoders ignore the trailing bytes; newer decoders
        // still accept headers written before the extension existed.
        Ok(self.reorgs.encoded_size()?
            + crate::encoding::uint_encoded_size(self.contiguous_length)?
            + crate::encoding::uint_encoded_size(self.remote_contiguous_length)?
            + crate::encoding::uint_encoded_size(self.recovering)?)
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = self.reorgs.encode(buffer)?;
        let rest = crate::encoding::encode_uint(self.contiguous_length, rest)?;
        let rest = crate::encoding::encode_uint(self.remote_contiguous_length, rest)?;
        crate::encoding::encode_uint(self.recovering, rest)
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (reorgs, rest) = crate::encoding::decode_bounded_vec::<ReorgHint>(buffer)?;
        let (contiguous_length, rest) = if rest.is_empty() {
            (0, rest)
        } else {
            crate::encoding::decode_uint(rest)?
        };
        let (remote_contiguous_length, rest) = if rest.is_empty() {
            (0, rest)
        } else {
            crate::encoding::decode_uint(rest)?
        };
        let (recovering, rest) = if rest.is_empty() {
            (0, rest)
        } else {
            crate::encoding::decode_uint(rest)?
        };
        Ok((
            Self {
                reorgs,
                contiguous_length,
                remote_contiguous_length,
                recovering,
            },
            rest,
        ))
    }
}

fn decode_legacy_v0(rest: &[u8]) -> Result<(Header, &[u8]), EncodingError> {
    let (tree_type, rest) = crate::encoding::decode_string_lossy(rest)?;
    let (_bitfield_type, rest) = crate::encoding::decode_string_lossy(rest)?;
    let (signer_type, rest) = crate::encoding::decode_string_lossy(rest)?;
    if tree_type != "blake2b" || signer_type != "ed25519" {
        return Err(EncodingError::invalid_data(
            "Unsupported legacy Hypercore algorithms",
        ));
    }
    let (user_data, rest) = crate::encoding::decode_bounded_vec::<KeyValue>(rest)?;
    let (tree, rest) = HeaderTree::decode(rest)?;
    let (key_pair, rest) = PartialKeypair::decode(rest)?;
    let (hints, rest) = HeaderHints::decode(rest)?;
    let key = key_pair.public.to_bytes();
    Ok((
        Header {
            key,
            manifest: Some(Manifest {
                version: 0,
                allow_patch: false,
                quorum: 1,
                signers: vec![ManifestSigner {
                    namespace: DEFAULT_NAMESPACE,
                    public_key: key,
                }],
                prologue: None,
                linked: None,
                user_data: None,
            }),
            key_pair: if key_pair.secret.is_some() {
                Some(key_pair)
            } else {
                None
            },
            user_data,
            tree,
            hints,
        },
        rest,
    ))
}

impl CompactEncoding for Header {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        let flags: u64 = (if self.manifest.is_some() { 2 } else { 0 })
            | if self.key_pair.is_some() { 4 } else { 0 };
        let mut size = 1u64.encoded_size()? + flags.encoded_size()? + 32;
        if let Some(manifest) = &self.manifest {
            size += manifest.encoded_size()?;
        }
        if let Some(kp) = &self.key_pair {
            size += kp.encoded_size()?;
        }
        size += self.user_data.encoded_size()?;
        size += self.tree.encoded_size()?;
        size += self.hints.encoded_size()?;
        Ok(size)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = 1u64.encode(buffer)?;
        let flags: u64 = (if self.manifest.is_some() { 2 } else { 0 })
            | if self.key_pair.is_some() { 4 } else { 0 };
        let rest = flags.encode(rest)?;
        let mut rest = write_array(&self.key, rest)?;
        if let Some(manifest) = &self.manifest {
            rest = manifest.encode(rest)?;
        }
        if let Some(kp) = &self.key_pair {
            rest = kp.encode(rest)?;
        }
        rest = self.user_data.encode(rest)?;
        rest = self.tree.encode(rest)?;
        self.hints.encode(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        match Self::decode_descriptor(buffer)? {
            (HeaderDescriptor::Inline(header), rest) => Ok((header, rest)),
            (HeaderDescriptor::External(_), _) => Err(EncodingError::invalid_data(
                "External oplog header requires the sibling header store",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::manifest_hash;
    use compact_encoding::to_encoded_bytes;
    use ed25519_dalek::SigningKey;

    #[test]
    fn oplog_hints_persist_remote_and_recovery_extension() -> Result<(), EncodingError> {
        let hints = HeaderHints {
            reorgs: vec![],
            contiguous_length: 300,
            remote_contiguous_length: 123,
            recovering: 456,
        };
        let encoded = to_encoded_bytes!(hints);
        let (decoded, rest) = HeaderHints::decode(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.contiguous_length, 300);
        assert_eq!(decoded.remote_contiguous_length, 123);
        assert_eq!(decoded.recovering, 456);

        // Headers written by the previous Rust format remain readable.
        let legacy = [0, 0xfd, 0x2c, 0x01];
        let (decoded, rest) = HeaderHints::decode(&legacy).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.contiguous_length, 300);
        assert_eq!(decoded.remote_contiguous_length, 0);
        assert_eq!(decoded.recovering, 0);
        Ok(())
    }

    #[test]
    fn oplog_hints_reorg_array_matches_compact_encoding_limit() {
        let too_many = (crate::encoding::MAX_COMPACT_ARRAY_LEN as u64) + 1;
        let mut encoded = vec![0u8; too_many.encoded_size().unwrap()];
        let rest = too_many.encode(&mut encoded).unwrap();
        assert!(rest.is_empty());

        assert!(HeaderHints::decode(&encoded).is_err());
    }

    #[test]
    fn user_data_key_decode_matches_javascript_lossy_utf8() {
        let (entry, rest) = KeyValue::decode(&[1, 0xff, 0]).unwrap();
        assert_eq!(entry.key, "�");
        assert!(entry.value.is_empty());
        assert!(rest.is_empty());
    }

    #[test]
    fn header_roundtrip_uses_manifest_key() -> Result<(), EncodingError> {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let kp = PartialKeypair {
            public: sk.verifying_key(),
            secret: Some(sk),
        };
        let header = Header::new(None, Some(kp), None, false, false).unwrap();
        assert_eq!(
            header.key,
            manifest_hash(header.manifest.as_ref().unwrap()).unwrap()
        );
        let encoded = to_encoded_bytes!(header);
        let (decoded, rest) = Header::decode(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.key, header.key);
        assert_eq!(decoded.manifest, header.manifest);
        Ok(())
    }
}
