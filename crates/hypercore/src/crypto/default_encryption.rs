use blake2::{
    Blake2bMac, Blake2bVar,
    digest::{KeyInit, Mac, Update, VariableOutput, consts::U32},
};
use salsa20::{
    XSalsa20,
    cipher::{KeyIvInit, StreamCipher},
};

use crate::{CompatibilityProfile, HypercoreError};

/// `crypto.namespace('hypercore', 6)[5]`.
const DEFAULT_ENCRYPTION_NAMESPACE: [u8; 32] = [
    0x9a, 0xed, 0xb6, 0xf1, 0xde, 0xa8, 0x48, 0x7c, 0xc1, 0xe1, 0x69, 0x8f, 0x97, 0xeb, 0x2f, 0x06,
    0x3f, 0x6d, 0xb4, 0xc6, 0x49, 0x69, 0x56, 0x22, 0xe7, 0xb6, 0x75, 0xe2, 0xce, 0xaf, 0xa6, 0xe9,
];

/// Derive Hypercore 11's public block-encryption key from a core key and application key.
pub fn block_encryption_key(hypercore_key: &[u8; 32], encryption_key: &[u8; 32]) -> [u8; 32] {
    DefaultEncryption::block_encryption_key(hypercore_key, encryption_key)
}

/// Options for Hypercore's built-in block encryption provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DefaultEncryptionOptions {
    /// Treat `encryption_key` as an already-derived block key.
    pub block: bool,
    /// Use legacy compat key derivation where the Hypercore key is the BLAKE2b key.
    pub compat: bool,
}

/// Keys derived by [`DefaultEncryption::derive_keys`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultEncryptionKeys {
    /// XSalsa20 key used to encrypt block payloads.
    pub block: [u8; 32],
    /// XSalsa20 key used to blind the fork-id padding.
    pub blinding: [u8; 32],
}

/// Hypercore's built-in block encryption provider.
///
/// This is the typed Rust counterpart of Hypercore 11.35.2's public
/// `Hypercore.DefaultEncryption` class.
#[derive(Debug, Clone)]
pub struct DefaultEncryption {
    original_key: [u8; 32],
    block_key: [u8; 32],
    blinding_key: [u8; 32],
    compat: bool,
    direct_block_key: bool,
    profile: CompatibilityProfile,
    reload_broken: bool,
}

impl DefaultEncryption {
    /// Number of prefix bytes reserved in every encrypted block.
    pub const PADDING: usize = 8;

    /// Create Hypercore's default encryption provider.
    ///
    /// The default compatibility profile reproduces observable Hypercore 11.35.2 behavior.
    pub fn new(
        encryption_key: [u8; 32],
        hypercore_key: &[u8; 32],
        options: DefaultEncryptionOptions,
    ) -> Self {
        Self::new_with_profile(
            encryption_key,
            hypercore_key,
            options.block,
            options.compat,
            CompatibilityProfile::Js11_35_2Strict,
        )
    }

    pub(crate) fn new_with_profile(
        encryption_key: [u8; 32],
        hypercore_key: &[u8; 32],
        direct_block_key: bool,
        compat: bool,
        profile: CompatibilityProfile,
    ) -> Self {
        let keys = Self::derive_keys(
            &encryption_key,
            hypercore_key,
            DefaultEncryptionOptions {
                block: direct_block_key,
                compat,
            },
        );
        let block_key = keys.block;
        let blinding_key = keys.blinding;
        Self {
            original_key: encryption_key,
            block_key,
            blinding_key,
            compat,
            direct_block_key,
            profile,
            reload_broken: false,
        }
    }

    pub(crate) const fn configuration(&self) -> ([u8; 32], bool) {
        (self.original_key, self.direct_block_key)
    }

    pub(crate) fn reload(&mut self, hypercore_key: &[u8; 32], compat: bool) {
        if self.compat == compat {
            return;
        }
        if self.profile.js_11_35_2_strict() {
            // Hypercore 11.35.2 `_reload()` destructures `{ block, blinding }`
            // but assigns `keys.blockKey`/`keys.blindingKey`. Those properties
            // are undefined, so the provider becomes unusable on the next
            // crypt operation. Preserve that observable bug in strict mode.
            self.compat = compat;
            self.reload_broken = true;
            return;
        }
        let keys = Self::derive_keys(
            &self.original_key,
            hypercore_key,
            DefaultEncryptionOptions {
                block: self.direct_block_key,
                compat,
            },
        );
        self.block_key = keys.block;
        self.blinding_key = keys.blinding;
        self.compat = compat;
        self.reload_broken = false;
    }

    /// Derive Hypercore's non-compat block-encryption key.
    pub fn block_encryption_key(
        hypercore_key: &[u8; 32],
        encryption_key: &[u8; 32],
    ) -> [u8; 32] {
        hash_batch(&[&DEFAULT_ENCRYPTION_NAMESPACE, hypercore_key, encryption_key])
    }

    /// Derive the block and blinding keys used by Hypercore's default provider.
    pub fn derive_keys(
        encryption_key: &[u8; 32],
        hypercore_key: &[u8; 32],
        options: DefaultEncryptionOptions,
    ) -> DefaultEncryptionKeys {
        let block_key = if options.block {
            *encryption_key
        } else if options.compat {
            keyed_hash(hypercore_key, encryption_key)
        } else {
            Self::block_encryption_key(hypercore_key, encryption_key)
        };
        let blinding_key = hash_batch(&[&block_key]);
        DefaultEncryptionKeys {
            block: block_key,
            blinding: blinding_key,
        }
    }

    /// Return the stored prefix size for any encrypted block.
    pub const fn padding(&self) -> usize {
        Self::PADDING
    }

    /// Encrypt one padded Hypercore block with explicitly supplied derived keys.
    ///
    /// This is the Rust counterpart of `DefaultEncryption.encrypt(...)` on the
    /// JavaScript constructor, named distinctly because Rust does not overload an
    /// associated function and an instance method with the same name.
    pub fn encrypt_with_keys(
        index: u64,
        block: &mut [u8],
        fork: u64,
        block_key: &[u8; 32],
        blinding_key: &[u8; 32],
    ) -> Result<(), HypercoreError> {
        if index > crate::encoding::JS_MAX_SAFE_UINT || fork > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::BadArgument {
                context: "Encrypted block index and fork must fit JavaScript uint64".into(),
            });
        }
        if block.len() < Self::PADDING {
            return Err(HypercoreError::BadArgument {
                context: "Encrypted Hypercore block is missing its 8-byte padding".into(),
            });
        }

        let (padding, payload) = block.split_at_mut(Self::PADDING);
        padding.copy_from_slice(&fork.to_le_bytes());

        let mut nonce = [0u8; 24];
        nonce[..8].copy_from_slice(&index.to_le_bytes());
        xor_stream(padding, &nonce, blinding_key);
        nonce[8..16].copy_from_slice(padding);
        xor_stream(payload, &nonce, block_key);
        Ok(())
    }

    /// Decrypt one padded Hypercore block with an explicitly supplied block key.
    ///
    /// This is the Rust counterpart of the JavaScript constructor's static
    /// `DefaultEncryption.decrypt(...)` helper.
    pub fn decrypt_with_key(
        index: u64,
        block: &mut [u8],
        block_key: &[u8; 32],
    ) -> Result<(), HypercoreError> {
        if index > crate::encoding::JS_MAX_SAFE_UINT {
            return Err(HypercoreError::InvalidOperation {
                context: "Encrypted block index must fit JavaScript uint64".into(),
            });
        }
        if block.len() < Self::PADDING {
            return Err(HypercoreError::InvalidOperation {
                context: "Encrypted Hypercore block is shorter than its 8-byte padding".into(),
            });
        }
        let (padding, payload) = block.split_at_mut(Self::PADDING);
        let mut nonce = [0u8; 24];
        nonce[..8].copy_from_slice(&index.to_le_bytes());
        nonce[8..16].copy_from_slice(padding);
        xor_stream(payload, &nonce, block_key);
        Ok(())
    }

    /// Encrypt one padded Hypercore block in place.
    pub fn encrypt(
        &self,
        index: u64,
        block: &mut [u8],
        fork: u64,
    ) -> Result<(), HypercoreError> {
        if self.reload_broken {
            return Err(HypercoreError::InvalidOperation {
                context: "DefaultEncryption reload produced invalid JS 11.35.2 keys".into(),
            });
        }
        Self::encrypt_with_keys(index, block, fork, &self.block_key, &self.blinding_key)
    }

    /// Decrypt one authenticated padded Hypercore block in place.
    pub fn decrypt(&self, index: u64, block: &mut [u8]) -> Result<(), HypercoreError> {
        if self.reload_broken {
            return Err(HypercoreError::InvalidOperation {
                context: "DefaultEncryption reload produced invalid JS 11.35.2 keys".into(),
            });
        }
        Self::decrypt_with_key(index, block, &self.block_key)
    }
}

fn xor_stream(buf: &mut [u8], nonce: &[u8; 24], key: &[u8; 32]) {
    let mut cipher = XSalsa20::new(&(*key).into(), &(*nonce).into());
    cipher.apply_keystream(buf);
}

fn hash_batch(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Blake2bVar::new(32).expect("32-byte Blake2b output is valid");
    for part in parts {
        hasher.update(part);
    }
    let mut out = [0u8; 32];
    hasher
        .finalize_variable(&mut out)
        .expect("output size fixed at construction");
    out
}

fn keyed_hash(key: &[u8], data: &[u8]) -> [u8; 32] {
    type Blake2bMac256 = Blake2bMac<U32>;
    let mut mac = <Blake2bMac256 as KeyInit>::new_from_slice(key)
        .expect("Hypercore keys are valid Blake2b keys");
    Mac::update(&mut mac, data);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_hypercore_encryption_vector() {
        let encryption_key: [u8; 32] = core::array::from_fn(|i| i as u8);
        let hypercore_key: [u8; 32] = core::array::from_fn(|i| (i + 32) as u8);
        let encryption = DefaultEncryption::new_with_profile(
            encryption_key,
            &hypercore_key,
            false,
            false,
            CompatibilityProfile::Corrected,
        );
        assert_eq!(
            DefaultEncryption::block_encryption_key(&hypercore_key, &encryption_key),
            hex32("507214c5ad587cf12d6d9037ec6b6963c7646fe0eb7d563280cc5b13dcd33eea")
        );

        let mut block = vec![0; DefaultEncryption::PADDING];
        block.extend_from_slice(b"hello hypercore");
        encryption.encrypt(7, &mut block, 3).unwrap();
        assert_eq!(
            to_hex(&block),
            "5b1bc9cf4d0be3ebb214cc25f45067b954f3b7b0792065"
        );
        encryption.decrypt(7, &mut block).unwrap();
        assert_eq!(&block[DefaultEncryption::PADDING..], b"hello hypercore");
    }

    #[test]
    fn public_default_encryption_surface_matches_derived_keys() {
        let encryption_key = [7u8; 32];
        let hypercore_key = [9u8; 32];
        let options = DefaultEncryptionOptions::default();
        let keys = DefaultEncryption::derive_keys(&encryption_key, &hypercore_key, options);
        assert_eq!(
            keys.block,
            DefaultEncryption::block_encryption_key(&hypercore_key, &encryption_key)
        );

        let encryption = DefaultEncryption::new(encryption_key, &hypercore_key, options);
        assert_eq!(encryption.padding(), DefaultEncryption::PADDING);

        let mut direct = vec![0u8; DefaultEncryption::PADDING + 3];
        direct[DefaultEncryption::PADDING..].copy_from_slice(b"abc");
        DefaultEncryption::encrypt_with_keys(2, &mut direct, 4, &keys.block, &keys.blinding)
            .unwrap();
        DefaultEncryption::decrypt_with_key(2, &mut direct, &keys.block).unwrap();
        assert_eq!(&direct[DefaultEncryption::PADDING..], b"abc");
    }

    #[test]
    fn rejects_uint64_values_javascript_cannot_encode() {
        let encryption = DefaultEncryption::new_with_profile(
            [1; 32],
            &[2; 32],
            false,
            false,
            CompatibilityProfile::Corrected,
        );
        let mut block = vec![0u8; DefaultEncryption::PADDING + 1];
        let unsafe_uint = crate::encoding::JS_MAX_SAFE_UINT + 1;
        assert!(encryption.encrypt(unsafe_uint, &mut block, 0).is_err());
        assert!(encryption.encrypt(0, &mut block, unsafe_uint).is_err());
        assert!(encryption.decrypt(unsafe_uint, &mut block).is_err());
    }

    fn hex32(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }

    fn to_hex(data: &[u8]) -> String {
        data.iter().map(|b| format!("{b:02x}")).collect()
    }
}
