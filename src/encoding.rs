//! Hypercore-specific compact encodings.

use crate::crypto::{Manifest, ManifestPrologue, ManifestSigner};
use compact_encoding::{
    CompactEncoding, EncodingError, decode_usize, get_slices_checked, take_array, write_slice,
};

const MANIFEST_PATCH: u64 = 0b0001;
const MANIFEST_PROLOGUE: u64 = 0b0010;
const MANIFEST_LINKED: u64 = 0b0100;
const MANIFEST_USER_DATA: u64 = 0b1000;
pub(crate) const MAX_COMPACT_ARRAY_LEN: usize = 0x100000;
pub(crate) const JS_MAX_SAFE_UINT: u64 = (1u64 << 53) - 1;

/// Decode JavaScript `compact-encoding`'s `c.uint` range exactly.
pub(crate) fn decode_uint(buffer: &[u8]) -> Result<(u64, &[u8]), EncodingError> {
    let (value, rest) = <u64 as CompactEncoding>::decode(buffer)?;
    if value > JS_MAX_SAFE_UINT {
        return Err(EncodingError::invalid_data(
            "uint is greater than the JavaScript maximum safe integer",
        ));
    }
    Ok((value, rest))
}

pub(crate) fn uint_encoded_size(value: u64) -> Result<usize, EncodingError> {
    if value > JS_MAX_SAFE_UINT {
        return Err(EncodingError::invalid_data(
            "uint is greater than the JavaScript maximum safe integer",
        ));
    }
    value.encoded_size()
}

pub(crate) fn encode_uint<'a>(
    value: u64,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    if value > JS_MAX_SAFE_UINT {
        return Err(EncodingError::invalid_data(
            "uint is greater than the JavaScript maximum safe integer",
        ));
    }
    value.encode(buffer)
}

pub(crate) fn decode_string_lossy(buffer: &[u8]) -> Result<(String, &[u8]), EncodingError> {
    let (len, rest) = decode_usize(buffer)?;
    let (bytes, rest) = get_slices_checked(rest, len)?;
    Ok((String::from_utf8_lossy(bytes).into_owned(), rest))
}

pub(crate) fn decode_bounded_vec<T: CompactEncoding>(
    buffer: &[u8],
) -> Result<(Vec<T>, &[u8]), EncodingError> {
    let (len, mut rest) = decode_usize(buffer)?;
    if len > MAX_COMPACT_ARRAY_LEN {
        return Err(EncodingError::invalid_data("compact array is too large"));
    }
    let mut out = Vec::new();
    for _ in 0..len {
        let (value, next) = T::decode(rest)?;
        if next.len() >= rest.len() {
            return Err(EncodingError::invalid_data(
                "compact array element made no progress",
            ));
        }
        out.push(value);
        rest = next;
    }
    Ok((out, rest))
}

fn signer_size(signer: &ManifestSigner) -> Result<usize, EncodingError> {
    Ok(0u64.encoded_size()? + signer.namespace.len() + signer.public_key.len())
}

fn encode_signer<'a>(
    signer: &ManifestSigner,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let rest = 0u64.encode(buffer)?; // Ed25519
    let rest = write_slice(&signer.namespace, rest)?;
    write_slice(&signer.public_key, rest)
}

fn decode_signer(buffer: &[u8]) -> Result<(ManifestSigner, &[u8]), EncodingError> {
    let (signature, rest) = crate::encoding::decode_uint(buffer)?;
    if signature != 0 {
        return Err(EncodingError::invalid_data(&format!(
            "Unknown signature id: {signature}"
        )));
    }
    let (namespace, rest) = take_array::<32>(rest)?;
    let (public_key, rest) = take_array::<32>(rest)?;
    Ok((
        ManifestSigner {
            namespace,
            public_key,
        },
        rest,
    ))
}

fn signers_size(signers: &[ManifestSigner]) -> Result<usize, EncodingError> {
    let mut size = (signers.len() as u64).encoded_size()?;
    for signer in signers {
        size += signer_size(signer)?;
    }
    Ok(size)
}

fn encode_signers<'a>(
    signers: &[ManifestSigner],
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let mut rest = (signers.len() as u64).encode(buffer)?;
    for signer in signers {
        rest = encode_signer(signer, rest)?;
    }
    Ok(rest)
}

fn decode_signers(buffer: &[u8]) -> Result<(Vec<ManifestSigner>, &[u8]), EncodingError> {
    let (len, mut rest) = crate::encoding::decode_uint(buffer)?;
    let len =
        usize::try_from(len).map_err(|_| EncodingError::invalid_data("signer array too large"))?;
    // Match compact-encoding's c.array limit and bound the allocation by bytes
    // actually present before reserving attacker-controlled capacity.
    if len > MAX_COMPACT_ARRAY_LEN {
        return Err(EncodingError::invalid_data("signer array is too large"));
    }
    // Each signer consumes at least one compact signature id plus two fixed32s.
    if len > rest.len() / 65 {
        return Err(EncodingError::invalid_data(
            "signer array exceeds manifest length",
        ));
    }
    let mut signers = Vec::with_capacity(len);
    for _ in 0..len {
        let (signer, next) = decode_signer(rest)?;
        signers.push(signer);
        rest = next;
    }
    Ok((signers, rest))
}

fn linked_size(linked: &[[u8; 32]]) -> Result<usize, EncodingError> {
    Ok((linked.len() as u64).encoded_size()? + linked.len() * 32)
}

fn encode_linked<'a>(
    linked: &[[u8; 32]],
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let mut rest = (linked.len() as u64).encode(buffer)?;
    for key in linked {
        rest = write_slice(key, rest)?;
    }
    Ok(rest)
}

fn decode_linked(buffer: &[u8]) -> Result<(Vec<[u8; 32]>, &[u8]), EncodingError> {
    let (len, mut rest) = crate::encoding::decode_uint(buffer)?;
    let len = usize::try_from(len)
        .map_err(|_| EncodingError::invalid_data("linked-key array too large"))?;
    if len > MAX_COMPACT_ARRAY_LEN {
        return Err(EncodingError::invalid_data("linked-key array is too large"));
    }
    if len > rest.len() / 32 {
        return Err(EncodingError::invalid_data(
            "linked-key array exceeds manifest length",
        ));
    }
    let mut linked = Vec::with_capacity(len);
    for _ in 0..len {
        let (key, next) = take_array::<32>(rest)?;
        linked.push(key);
        rest = next;
    }
    Ok((linked, rest))
}

fn prologue_size(p: &ManifestPrologue) -> Result<usize, EncodingError> {
    Ok(32 + uint_encoded_size(p.length)?)
}

fn encode_prologue<'a>(
    p: &ManifestPrologue,
    buffer: &'a mut [u8],
) -> Result<&'a mut [u8], EncodingError> {
    let rest = write_slice(&p.hash, buffer)?;
    encode_uint(p.length, rest)
}

fn decode_prologue(buffer: &[u8]) -> Result<(ManifestPrologue, &[u8]), EncodingError> {
    let (hash, rest) = take_array::<32>(buffer)?;
    let (length, rest) = crate::encoding::decode_uint(rest)?;
    Ok((ManifestPrologue { hash, length }, rest))
}

impl CompactEncoding for Manifest {
    fn encoded_size(&self) -> Result<usize, EncodingError> {
        let mut size = uint_encoded_size(self.version)?;

        if self.version == 0 {
            size += 0u64.encoded_size()?; // blake2b hash id
            if self.prologue.is_some() && self.signers.is_empty() {
                size += 0u64.encoded_size()? + 32;
            } else if self.quorum == 1 && self.signers.len() == 1 && !self.allow_patch {
                size += 1u64.encoded_size()? + signer_size(&self.signers[0])?;
            } else {
                size += 2u64.encoded_size()?;
                size += (self.allow_patch as u64).encoded_size()?;
                size += uint_encoded_size(self.quorum)?;
                size += signers_size(&self.signers)?;
            }
            return Ok(size);
        }

        let flags = (if self.allow_patch { MANIFEST_PATCH } else { 0 })
            | (if self.prologue.is_some() {
                MANIFEST_PROLOGUE
            } else {
                0
            })
            | (if self.linked.is_some() {
                MANIFEST_LINKED
            } else {
                0
            })
            | (if self.user_data.is_some() {
                MANIFEST_USER_DATA
            } else {
                0
            });
        size += flags.encoded_size()?;
        size += 0u64.encoded_size()?; // blake2b
        size += uint_encoded_size(self.quorum)?;
        size += signers_size(&self.signers)?;
        if let Some(p) = &self.prologue {
            size += prologue_size(p)?;
        }
        if let Some(linked) = &self.linked {
            size += linked_size(linked)?;
        }
        if let Some(user_data) = &self.user_data {
            size += user_data.encoded_size()?;
        }
        Ok(size)
    }

    fn encode<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a mut [u8], EncodingError> {
        let rest = encode_uint(self.version, buffer)?;

        if self.version == 0 {
            let rest = 0u64.encode(rest)?; // blake2b
            if let Some(prologue) = &self.prologue
                && self.signers.is_empty()
            {
                let rest = 0u64.encode(rest)?;
                return write_slice(&prologue.hash, rest);
            }
            if self.quorum == 1 && self.signers.len() == 1 && !self.allow_patch {
                let rest = 1u64.encode(rest)?;
                return encode_signer(&self.signers[0], rest);
            }
            let rest = 2u64.encode(rest)?;
            let rest = (self.allow_patch as u64).encode(rest)?;
            let rest = encode_uint(self.quorum, rest)?;
            return encode_signers(&self.signers, rest);
        }

        let flags = (if self.allow_patch { MANIFEST_PATCH } else { 0 })
            | (if self.prologue.is_some() {
                MANIFEST_PROLOGUE
            } else {
                0
            })
            | (if self.linked.is_some() {
                MANIFEST_LINKED
            } else {
                0
            })
            | (if self.user_data.is_some() {
                MANIFEST_USER_DATA
            } else {
                0
            });
        let rest = flags.encode(rest)?;
        let rest = 0u64.encode(rest)?; // blake2b
        let rest = encode_uint(self.quorum, rest)?;
        let mut rest = encode_signers(&self.signers, rest)?;
        if let Some(p) = &self.prologue {
            rest = encode_prologue(p, rest)?;
        }
        if let Some(linked) = &self.linked {
            rest = encode_linked(linked, rest)?;
        }
        if let Some(user_data) = &self.user_data {
            rest = user_data.encode(rest)?;
        }
        Ok(rest)
    }

    fn decode(buffer: &[u8]) -> Result<(Self, &[u8]), EncodingError> {
        let (version, rest) = crate::encoding::decode_uint(buffer)?;
        if version > 2 {
            return Err(EncodingError::invalid_data(&format!(
                "Unknown manifest version: {version}"
            )));
        }

        if version == 0 {
            let (hash, rest) = crate::encoding::decode_uint(rest)?;
            if hash != 0 {
                return Err(EncodingError::invalid_data(&format!(
                    "Unknown hash id: {hash}"
                )));
            }
            let (kind, rest) = crate::encoding::decode_uint(rest)?;
            match kind {
                0 => {
                    let (hash, rest) = take_array::<32>(rest)?;
                    return Ok((
                        Manifest {
                            version: 0,
                            allow_patch: false,
                            quorum: 0,
                            signers: vec![],
                            prologue: Some(ManifestPrologue { hash, length: 0 }),
                            linked: None,
                            user_data: None,
                        },
                        rest,
                    ));
                }
                1 => {
                    let (signer, rest) = decode_signer(rest)?;
                    return Ok((
                        Manifest {
                            version: 0,
                            allow_patch: false,
                            quorum: 1,
                            signers: vec![signer],
                            prologue: None,
                            linked: None,
                            user_data: None,
                        },
                        rest,
                    ));
                }
                2 => {
                    let (flags, rest) = crate::encoding::decode_uint(rest)?;
                    let (quorum, rest) = crate::encoding::decode_uint(rest)?;
                    let (signers, rest) = decode_signers(rest)?;
                    return Ok((
                        Manifest {
                            version: 0,
                            allow_patch: flags & 1 != 0,
                            quorum,
                            signers,
                            prologue: None,
                            linked: None,
                            user_data: None,
                        },
                        rest,
                    ));
                }
                _ => {
                    return Err(EncodingError::invalid_data(&format!(
                        "Unknown manifest v0 type: {kind}"
                    )));
                }
            }
        }

        let (flags, rest) = crate::encoding::decode_uint(rest)?;
        let (hash, rest) = crate::encoding::decode_uint(rest)?;
        if hash != 0 {
            return Err(EncodingError::invalid_data(&format!(
                "Unknown hash id: {hash}"
            )));
        }
        let (quorum, rest) = crate::encoding::decode_uint(rest)?;
        let (signers, mut rest) = decode_signers(rest)?;
        let prologue = if flags & MANIFEST_PROLOGUE != 0 {
            let (value, next) = decode_prologue(rest)?;
            rest = next;
            Some(value)
        } else {
            None
        };
        let linked = if flags & MANIFEST_LINKED != 0 {
            let (value, next) = decode_linked(rest)?;
            rest = next;
            Some(value)
        } else {
            None
        };
        let user_data = if flags & MANIFEST_USER_DATA != 0 {
            let (len, next) = crate::encoding::decode_uint(rest)?;
            let len = usize::try_from(len)
                .map_err(|_| EncodingError::invalid_data("manifest user data too large"))?;
            if next.len() < len {
                return Err(EncodingError::invalid_data(
                    "manifest user data exceeds manifest length",
                ));
            }
            let value = next[..len].to_vec();
            rest = &next[len..];
            Some(value)
        } else {
            None
        };
        Ok((
            Manifest {
                version,
                allow_patch: flags & MANIFEST_PATCH != 0,
                quorum,
                signers,
                prologue,
                linked,
                user_data,
            },
            rest,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_uint(out: &mut Vec<u8>, value: u64) {
        let offset = out.len();
        out.resize(offset + value.encoded_size().unwrap(), 0);
        value.encode(&mut out[offset..]).unwrap();
    }

    #[test]
    fn manifest_rejects_impossible_signer_count_before_allocation() {
        let mut encoded = Vec::new();
        push_uint(&mut encoded, 1); // version
        push_uint(&mut encoded, 0); // flags
        push_uint(&mut encoded, 0); // hash id
        push_uint(&mut encoded, 0); // quorum
        push_uint(&mut encoded, u64::MAX); // signers
        assert!(Manifest::decode(&encoded).is_err());
    }

    #[test]
    fn manifest_user_data_cannot_exceed_remaining_bytes() {
        let mut encoded = Vec::new();
        push_uint(&mut encoded, 1); // version
        push_uint(&mut encoded, MANIFEST_USER_DATA);
        push_uint(&mut encoded, 0); // hash id
        push_uint(&mut encoded, 0); // quorum
        push_uint(&mut encoded, 0); // signers
        push_uint(&mut encoded, 1024); // user data length
        assert!(Manifest::decode(&encoded).is_err());
    }

    #[test]
    fn bounded_array_decode_matches_compact_encoding_limit() {
        let count = MAX_COMPACT_ARRAY_LEN as u64 + 1;
        let mut encoded = vec![0; count.encoded_size().unwrap()];
        assert!(count.encode(&mut encoded).unwrap().is_empty());
        assert!(decode_bounded_vec::<u64>(&encoded).is_err());
    }

    #[test]
    fn javascript_uint_rejects_values_above_max_safe_integer() {
        let value = JS_MAX_SAFE_UINT + 1;
        let mut encoded = vec![0u8; value.encoded_size().unwrap()];
        assert!(value.encode(&mut encoded).unwrap().is_empty());
        assert!(decode_uint(&encoded).is_err());

        let value = JS_MAX_SAFE_UINT;
        let mut encoded = vec![0u8; value.encoded_size().unwrap()];
        assert!(value.encode(&mut encoded).unwrap().is_empty());
        assert_eq!(decode_uint(&encoded).unwrap().0, value);
    }

    #[test]
    fn structured_manifest_encoding_rejects_unsafe_javascript_uints() {
        let mut manifest = crate::default_signer_manifest([1; 32]);
        manifest.version = JS_MAX_SAFE_UINT + 1;
        assert!(manifest.encoded_size().is_err());

        let mut manifest = crate::default_signer_manifest([1; 32]);
        manifest.prologue = Some(ManifestPrologue {
            hash: [2; 32],
            length: JS_MAX_SAFE_UINT + 1,
        });
        assert!(manifest.encoded_size().is_err());
    }

    #[test]
    fn arbitrary_manifest_payloads_never_panic() {
        let mut state = 0xd1b5_4a32_d192_ed03u64;
        for _ in 0..10_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = (state as usize) & 0xff;
            let mut bytes = vec![0u8; len];
            for byte in &mut bytes {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *byte = state as u8;
            }
            let _ = Manifest::decode(&bytes);
        }
    }
}
