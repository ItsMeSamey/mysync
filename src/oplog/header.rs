use compact_encoding::{
    CompactEncoding, EncodingError, decode_usize, map_decode, map_encode, sum_encoded_size,
    take_array, write_array,
};
use ed25519_dalek::{PUBLIC_KEY_LENGTH, SECRET_KEY_LENGTH, SigningKey};

use crate::{PartialKeypair, VerifyingKey};
use crate::crypto::{Manifest, ManifestSigner, DEFAULT_NAMESPACE, default_signer_manifest};
use crate::HypercoreError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyValue {
    pub(crate) key: String,
    pub(crate) value: Vec<u8>,
}

impl CompactEncoding for KeyValue {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(sum_encoded_size!(self.key, self.value))
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        Ok(map_encode!(buffer, self.key, self.value))
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ((key, value), rest) = map_decode!(buffer, [String, Vec<u8>]);
        Ok((Self { key, value }, rest))
    }
}

impl compact_encoding::VecEncodable for KeyValue {
    fn vec_encoded_size(vec: &[Self]) -> Result<usize, EncodingError> {
        let mut size = vec.len().encoded_size()?;
        for value in vec { size += value.encoded_size()?; }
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
        Ok(sum_encoded_size!(self.start, self.length))
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        Ok(map_encode!(buffer, self.start, self.length))
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ((start, length), rest) = map_decode!(buffer, [u64, u64]);
        Ok((Self { start, length }, rest))
    }
}

#[derive(Debug, Clone)]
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
            let public_key = key.or_else(|| key_pair.as_ref().map(|key_pair| key_pair.public.to_bytes()))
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
                let manifest = manifest.as_ref().ok_or_else(|| HypercoreError::BadArgument {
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

    pub(crate) fn decode_descriptor(buffer: &[u8]) -> Result<(HeaderDescriptor, &[u8]), EncodingError> {
        let (version, rest) = u64::decode(buffer)?;
        if version > 1 {
            return Err(EncodingError::invalid_data(&format!(
                "Invalid oplog header version {version}"
            )));
        }
        if version == 0 {
            let (header, rest) = decode_legacy_v0(rest)?;
            return Ok((HeaderDescriptor::Inline(header), rest));
        }

        let (flags, rest) = u64::decode(rest)?;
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
        let (user_data, rest) = Vec::<KeyValue>::decode(rest)?;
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
        self.user_data.iter().find(|entry| entry.key == key).map(|entry| entry.value.as_slice())
    }

    pub(crate) fn set_user_data(&mut self, key: String, value: Option<Vec<u8>>) {
        if let Some(index) = self.user_data.iter().position(|entry| entry.key == key) {
            if let Some(value) = value {
                self.user_data[index].value = value;
            } else {
                self.user_data.remove(index);
            }
        } else if let Some(value) = value {
            self.user_data.push(KeyValue { key, value });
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
        Self { fork: 0, length: 0, root_hash: Box::new([]), signature: Box::new([]) }
    }
}

impl CompactEncoding for HeaderTree {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(sum_encoded_size!(self.fork, self.length, self.root_hash, self.signature))
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        Ok(map_encode!(buffer, self.fork, self.length, self.root_hash, self.signature))
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ((fork, length, root_hash, signature), rest) =
            map_decode!(buffer, [u64, u64, Box<[u8]>, Box<[u8]>]);
        Ok((Self { fork, length, root_hash, signature }, rest))
    }
}

/// JS/libsodium stores an Ed25519 secret as secret(32) || public(32).
impl CompactEncoding for PartialKeypair {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        Ok(1 + PUBLIC_KEY_LENGTH + match self.secret { Some(_) => 1 + SECRET_KEY_LENGTH + PUBLIC_KEY_LENGTH, None => 1 })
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
                let public = VerifyingKey::from_bytes(&pk_bytes)
                    .map_err(|e| EncodingError::invalid_data(&format!("Could not decode public key: {e}")))?;
                (public, rest)
            }
            len => return Err(EncodingError::invalid_data(&format!(
                "Incorrect public key length: {len}, expected {PUBLIC_KEY_LENGTH}"
            ))),
        };
        let (sk_len, rest) = decode_usize(rest)?;
        let (secret, rest) = match sk_len {
            0 => (None, rest),
            FULL_SIGNING_KEY_LENGTH => {
                let (full, rest) = take_array::<FULL_SIGNING_KEY_LENGTH>(rest)?;
                let (secret, public_suffix) = full.split_at(SECRET_KEY_LENGTH);
                if public_suffix != public.as_bytes() {
                    return Err(EncodingError::invalid_data("Secret key public suffix does not match public key"));
                }
                let secret: [u8; SECRET_KEY_LENGTH] = secret.try_into()
                    .map_err(|_| EncodingError::invalid_data("Invalid Ed25519 secret key length"))?;
                (Some(SigningKey::from_bytes(&secret)), rest)
            }
            len => return Err(EncodingError::invalid_data(&format!(
                "Incorrect secret key length: {len}, expected {FULL_SIGNING_KEY_LENGTH}"
            ))),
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
        Ok(sum_encoded_size!(self.from, self.to, self.ancestors))
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        Ok(map_encode!(buffer, self.from, self.to, self.ancestors))
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let ((from, to, ancestors), rest) = map_decode!(buffer, [u64, u64, u64]);
        Ok((Self { from, to, ancestors }, rest))
    }
}

impl compact_encoding::VecEncodable for ReorgHint {
    fn vec_encoded_size(vec: &[Self]) -> Result<usize, EncodingError> {
        let mut size = vec.len().encoded_size()?;
        for value in vec { size += value.encoded_size()?; }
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
        // `messages.oplog.header` remains the legacy Hypercore storage codec and
        // only contains these two fields. Current CoreStorage 3.x persists
        // remoteContiguousLength/recovering in its separate core hints record.
        Ok(sum_encoded_size!(self.reorgs, self.contiguous_length))
    }
    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        Ok(map_encode!(buffer, self.reorgs, self.contiguous_length))
    }
    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (reorgs, rest) = Vec::<ReorgHint>::decode(buffer)?;
        let (contiguous_length, rest) = if rest.is_empty() { (0, rest) } else { u64::decode(rest)? };
        Ok((Self {
            reorgs,
            contiguous_length,
            remote_contiguous_length: 0,
            recovering: 0,
        }, rest))
    }
}

fn decode_legacy_v0(rest: &[u8]) -> Result<(Header, &[u8]), EncodingError> {
    let (tree_type, rest) = String::decode(rest)?;
    let (_bitfield_type, rest) = String::decode(rest)?;
    let (signer_type, rest) = String::decode(rest)?;
    if tree_type != "blake2b" || signer_type != "ed25519" {
        return Err(EncodingError::invalid_data("Unsupported legacy Hypercore algorithms"));
    }
    let (user_data, rest) = Vec::<KeyValue>::decode(rest)?;
    let (tree, rest) = HeaderTree::decode(rest)?;
    let (key_pair, rest) = PartialKeypair::decode(rest)?;
    let (hints, rest) = HeaderHints::decode(rest)?;
    let key = key_pair.public.to_bytes();
    Ok((Header {
        key,
        manifest: Some(Manifest {
            version: 0,
            allow_patch: false,
            quorum: 1,
            signers: vec![ManifestSigner { namespace: DEFAULT_NAMESPACE, public_key: key }],
            prologue: None,
            linked: None,
            user_data: None,
        }),
        key_pair: if key_pair.secret.is_some() { Some(key_pair) } else { None },
        user_data,
        tree,
        hints,
    }, rest))
}

impl CompactEncoding for Header {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        let flags: u64 = (if self.manifest.is_some() { 2 } else { 0 }) | if self.key_pair.is_some() { 4 } else { 0 };
        let mut size = 1u64.encoded_size()? + flags.encoded_size()? + 32;
        if let Some(manifest) = &self.manifest { size += manifest.encoded_size()?; }
        if let Some(kp) = &self.key_pair { size += kp.encoded_size()?; }
        size += self.user_data.encoded_size()?;
        size += self.tree.encoded_size()?;
        size += self.hints.encoded_size()?;
        Ok(size)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = 1u64.encode(buffer)?;
        let flags: u64 = (if self.manifest.is_some() { 2 } else { 0 }) | if self.key_pair.is_some() { 4 } else { 0 };
        let rest = flags.encode(rest)?;
        let mut rest = write_array(&self.key, rest)?;
        if let Some(manifest) = &self.manifest { rest = manifest.encode(rest)?; }
        if let Some(kp) = &self.key_pair { rest = kp.encode(rest)?; }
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
    fn oplog_hints_do_not_encode_corestorage_only_fields() -> Result<(), EncodingError> {
        let hints = HeaderHints {
            reorgs: vec![],
            contiguous_length: 300,
            remote_contiguous_length: 123,
            recovering: 456,
        };
        let encoded = to_encoded_bytes!(hints);
        assert_eq!(encoded.as_ref(), &[0, 0xfd, 0x2c, 0x01]);
        let (decoded, rest) = HeaderHints::decode(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.contiguous_length, 300);
        assert_eq!(decoded.remote_contiguous_length, 0);
        assert_eq!(decoded.recovering, 0);
        Ok(())
    }

    #[test]
    fn header_roundtrip_uses_manifest_key() -> Result<(), EncodingError> {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let kp = PartialKeypair { public: sk.verifying_key(), secret: Some(sk) };
        let header = Header::new(None, Some(kp), None, false, false).unwrap();
        assert_eq!(header.key, manifest_hash(header.manifest.as_ref().unwrap()).unwrap());
        let encoded = to_encoded_bytes!(header);
        let (decoded, rest) = Header::decode(&encoded).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.key, header.key);
        assert_eq!(decoded.manifest, header.manifest);
        Ok(())
    }
}
