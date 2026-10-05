pub mod common;
pub mod js;

use std::sync::Once;

use anyhow::Result;
use compact_encoding::CompactEncoding;
use data_encoding::HEXLOWER;
use hypercore::messages::{
    DataBlock, DataHash, DataSeek, DataUpgrade, WireBitfield, WireCancel, WireData, WireExtension,
    WireHandshake, WireNoData, WireRange, WireReorgHint, WireRequest, WireSync, WireWant,
};
use hypercore::{
    Manifest, ManifestSigner, RequestBlock, RequestSeek, RequestUpgrade, discovery_key,
    encode_manifest, hypercore_key,
};
use js::{cleanup, install, vectors};
use test_log::test;

static INIT: Once = Once::new();

fn init() {
    INIT.call_once(|| {
        cleanup();
        install();
    });
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn encode<T: CompactEncoding>(value: &T) -> Result<String> {
    let mut out = vec![0; value.encoded_size()?];
    let rest = value.encode(&mut out)?;
    assert!(rest.is_empty());
    Ok(hex(&out))
}

fn assert_js_decodes<T: CompactEncoding>(encoded: &str) -> Result<()> {
    let bytes = HEXLOWER.decode(encoded.as_bytes())?;
    let (decoded, rest) = T::decode(&bytes)?;
    assert!(rest.is_empty());
    assert_eq!(encode(&decoded)?, encoded);
    Ok(())
}

#[test]
#[cfg_attr(not(feature = "js_interop_tests"), ignore)]
fn hypercore_11_35_4_vectors_match_js() -> Result<()> {
    init();
    let js = vectors();
    assert_eq!(js.get("VERSION").map(String::as_str), Some("11.35.4"));

    let public_key = core::array::from_fn(|i| i as u8);
    let manifest = Manifest {
        version: 1,
        allow_patch: false,
        quorum: 1,
        signers: vec![ManifestSigner::new(public_key)],
        prologue: None,
        linked: None,
        user_data: None,
    };
    let key = hypercore_key(&manifest, false)?;
    let encryption_key = core::array::from_fn(|i| 255 - i as u8);

    assert_eq!(js["MANIFEST"], hex(&encode_manifest(&manifest)?));
    assert_eq!(js["KEY"], hex(&key));
    assert_eq!(js["DISCOVERY"], hex(&discovery_key(&key)));
    assert_eq!(
        js["BLOCK_ENCRYPTION"],
        hex(&hypercore::block_encryption_key(&key, &encryption_key))
    );

    let request = WireRequest {
        id: 7,
        fork: 3,
        block: Some(RequestBlock {
            index: 11,
            nodes: 2,
        }),
        hash: None,
        seek: Some(RequestSeek {
            bytes: 1234,
            padding: 8,
        }),
        upgrade: Some(RequestUpgrade {
            start: 4,
            length: 9,
        }),
        manifest: true,
        priority: 5,
    };
    assert_eq!(js["REQUEST"], encode(&request)?);
    assert_eq!(
        js["REQUEST_EMPTY"],
        encode(&WireRequest {
            id: 0,
            fork: 0,
            block: None,
            hash: None,
            seek: None,
            upgrade: None,
            manifest: false,
            priority: 0,
        })?
    );
    assert_eq!(
        js["WANT"],
        encode(&WireWant {
            start: 4096,
            length: 8192,
            any: true
        })?
    );
    assert_eq!(
        js["RANGE"],
        encode(&WireRange {
            drop: true,
            start: 9,
            length: 17
        })?
    );

    let node_a = hypercore::Node::new(2, vec![0x11; 32], 5);
    let node_b = hypercore::Node::new(5, vec![0x22; 32], 9);
    assert_eq!(
        js["HANDSHAKE"],
        encode(&WireHandshake {
            seeks: true,
            capability: core::array::from_fn(|i| 31 - i as u8),
        })?
    );
    assert_eq!(js["CANCEL"], encode(&WireCancel { request: 123 })?);
    assert_eq!(
        js["DATA"],
        encode(&WireData {
            request: 7,
            fork: 3,
            block: Some(DataBlock {
                index: 11,
                value: Some(vec![]),
                nodes: vec![node_a.clone()]
            }),
            hash: Some(DataHash {
                index: 6,
                nodes: vec![node_b.clone()]
            }),
            seek: Some(DataSeek {
                bytes: 1234,
                nodes: vec![node_a.clone(), node_b.clone()]
            }),
            upgrade: Some(DataUpgrade {
                start: 4,
                length: 9,
                nodes: vec![node_b.clone()],
                additional_nodes: vec![node_a],
                signature: Some(vec![0xaa, 0xbb, 0xcc]),
            }),
            manifest: Some(manifest.clone()),
        })?
    );
    assert_eq!(
        js["NODATA"],
        encode(&WireNoData {
            request: 77,
            reason: 2
        })?
    );
    assert_eq!(
        js["DATA_EMPTY"],
        encode(&WireData {
            request: 0,
            fork: 0,
            block: None,
            hash: None,
            seek: None,
            upgrade: None,
            manifest: None,
        })?
    );
    assert_eq!(
        js["NODATA_ZERO"],
        encode(&WireNoData {
            request: 77,
            reason: 0
        })?
    );
    assert_eq!(
        js["UNWANT"],
        encode(&WireWant {
            start: 1024,
            length: 2048,
            any: false
        })?
    );
    assert_eq!(
        js["RANGE_ONE"],
        encode(&WireRange {
            drop: false,
            start: 99,
            length: 1
        })?
    );
    assert_eq!(
        js["BITFIELD"],
        encode(&WireBitfield {
            start: 32768,
            bitfield: vec![0x12345678, 0x90abcdef, 0],
        })?
    );
    assert_eq!(
        js["SYNC"],
        encode(&WireSync {
            fork: 4,
            length: 123,
            remote_length: 117,
            can_upgrade: true,
            uploading: true,
            downloading: false,
            has_manifest: true,
            allow_push: true,
        })?
    );
    assert_eq!(
        js["REORG"],
        encode(&WireReorgHint {
            from: 123,
            to: 77,
            ancestors: 42
        })?
    );
    assert_eq!(
        js["SYNC_FALSE"],
        encode(&WireSync {
            fork: 0,
            length: 0,
            remote_length: 0,
            can_upgrade: false,
            uploading: false,
            downloading: false,
            has_manifest: false,
            allow_push: false,
        })?
    );
    assert_eq!(
        js["EXTENSION"],
        encode(&WireExtension {
            name: "compat-x".into(),
            message: vec![0, 1, 2, 255],
        })?
    );

    assert_js_decodes::<WireHandshake>(&js["HANDSHAKE"])?;
    assert_js_decodes::<WireSync>(&js["SYNC"])?;
    assert_js_decodes::<WireSync>(&js["SYNC_FALSE"])?;
    assert_js_decodes::<WireRequest>(&js["REQUEST"])?;
    assert_js_decodes::<WireRequest>(&js["REQUEST_EMPTY"])?;
    assert_js_decodes::<WireCancel>(&js["CANCEL"])?;
    assert_js_decodes::<WireData>(&js["DATA"])?;
    assert_js_decodes::<WireData>(&js["DATA_EMPTY"])?;
    assert_js_decodes::<WireNoData>(&js["NODATA"])?;
    assert_js_decodes::<WireNoData>(&js["NODATA_ZERO"])?;
    assert_js_decodes::<WireWant>(&js["WANT"])?;
    assert_js_decodes::<WireWant>(&js["UNWANT"])?;
    assert_js_decodes::<WireRange>(&js["RANGE"])?;
    assert_js_decodes::<WireRange>(&js["RANGE_ONE"])?;
    assert_js_decodes::<WireBitfield>(&js["BITFIELD"])?;
    assert_js_decodes::<WireReorgHint>(&js["REORG"])?;
    assert_js_decodes::<WireExtension>(&js["EXTENSION"])?;
    Ok(())
}

#[cfg(feature = "js_interop_tests")]
mod state_machine_compat {
    use super::*;
    use hypercore::{Hypercore, HypercoreBuilder, Storage};
    use tempfile::Builder;

    #[derive(Clone, Copy)]
    struct Rng(u32);

    impl Rng {
        fn new(seed: u32) -> Self {
            Self(if seed == 0 { 1 } else { seed })
        }
        fn next(&mut self) -> u32 {
            let mut state = self.0;
            state ^= state.wrapping_shl(13);
            state ^= state >> 17;
            state ^= state.wrapping_shl(5);
            self.0 = state;
            state
        }
        fn data(&mut self) -> Vec<u8> {
            let mut block = vec![0; (self.next() % 7) as usize];
            for byte in &mut block {
                *byte = self.next() as u8;
            }
            block
        }
    }

    async fn checkpoint(core: &mut Hypercore, step: usize) -> Result<String> {
        let mut availability = String::with_capacity(core.length() as usize);
        let mut values = Vec::with_capacity(core.length() as usize);
        let mut full = true;
        for index in 0..core.length() {
            let has = core.has(index);
            availability.push(if has { '1' } else { '0' });
            if has {
                values.push(hex(&core.get(index).await?.expect("available block")));
            } else {
                full = false;
                values.push("-".to_owned());
            }
        }

        let byte_length = core.byte_length();
        let mut probes = vec![0, byte_length / 3, byte_length / 2, byte_length];
        probes.dedup();
        let mut seeks = Vec::with_capacity(probes.len());
        for probe in probes {
            let result = core
                .seek(u64::try_from(probe).expect("state-machine byte length is non-negative"))
                .await?;
            let value = result.map_or_else(
                || "-".to_owned(),
                |(index, offset)| format!("{index}:{offset}"),
            );
            seeks.push(format!("{probe}@{value}"));
        }
        let tree_hash = if full {
            hex(&core.tree_hash(core.length()).await?)
        } else {
            "-".to_owned()
        };
        Ok(format!(
            "S={step}|L={}|B={}|F={}|C={}|A={}|V={}|Q={}|H={tree_hash}",
            core.length(),
            core.byte_length(),
            core.fork(),
            core.contiguous_length(),
            availability,
            values.join(","),
            seeks.join(",")
        ))
    }

    async fn run_seed(seed: u32, steps: usize) -> Result<()> {
        init();
        let seed_string = seed.to_string();
        let steps_string = steps.to_string();
        let js_output = js::run_script("state_machine.js", &[&seed_string, &steps_string]);
        let expected = js_output
            .lines()
            .filter(|line| {
                line.starts_with("S=") || line.starts_with("O=") || line.starts_with("E=")
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();

        let dir = Builder::new().prefix("hypercore_rs_diff_state").tempdir()?;
        let path = dir.path().to_path_buf();
        let storage = Storage::new_disk(&path, true).await?;
        let mut core = HypercoreBuilder::new(storage).build().await?;
        let mut rng = Rng::new(seed);
        let mut actual = vec![checkpoint(&mut core, 0).await?];

        for step in 1..=steps {
            let op = rng.next() % 4;
            let operation = if op <= 1 || core.length() == 0 {
                let block = rng.data();
                let encoded = hex(&block);
                core.append(&block)
                    .await
                    .map(|_| format!("O={step}|A={encoded}"))
            } else if op == 2 {
                let start = u64::from(rng.next()) % core.length();
                let end = start + 1 + (u64::from(rng.next()) % (core.length() - start));
                core.clear_with_diff(start, end)
                    .await
                    .map(|diff| format!("O={step}|C={start}:{end}:{}", diff.blocks))
            } else {
                let length = u64::from(rng.next()) % (core.length() + 1);
                core.truncate(length)
                    .await
                    .map(|_| format!("O={step}|T={length}"))
            };

            match operation {
                Ok(line) => actual.push(line),
                Err(error) => {
                    let code = match error {
                        hypercore::HypercoreError::InvalidOperation { .. } => "INVALID_OPERATION",
                        hypercore::HypercoreError::BadArgument { .. } => "BAD_ARGUMENT",
                        hypercore::HypercoreError::NotWritable => "SESSION_NOT_WRITABLE",
                        _ => "ERROR",
                    };
                    actual.push(format!("E={step}|{code}"));
                    break;
                }
            }

            if step % 7 == 0 {
                core.flush().await?;
                drop(core);
                let storage = Storage::new_disk(&path, false).await?;
                core = HypercoreBuilder::new(storage).open(true).build().await?;
                actual.push(format!("O={step}|R=1"));
            }
            actual.push(checkpoint(&mut core, step).await?);
        }

        assert_eq!(
            actual.len(),
            expected.len(),
            "JS/Rust transcript length for seed {seed}"
        );
        for (line, (actual, expected)) in actual.iter().zip(expected.iter()).enumerate() {
            assert_eq!(
                actual, expected,
                "JS/Rust transcript mismatch for seed {seed}, line {line}"
            );
        }
        Ok(())
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn persistent_state_machine_matches_js() -> Result<()> {
        for seed in 1..=32 {
            run_seed(seed, 64).await?;
        }
        Ok(())
    }

    #[cfg(all(feature = "async-std", not(feature = "tokio")))]
    #[async_std::test]
    async fn persistent_state_machine_matches_js() -> Result<()> {
        for seed in 1..=32 {
            run_seed(seed, 64).await?;
        }
        Ok(())
    }
}

#[cfg(feature = "js_interop_tests")]
mod whole_core_compat {
    use super::*;
    use ed25519_dalek::SigningKey;
    use hypercore::{HypercoreBuilder, PartialKeypair, Storage};
    use std::collections::HashMap;

    fn values(output: &str) -> HashMap<String, String> {
        output
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    fn head(core: &hypercore::Hypercore) -> String {
        format!(
            "{}:{}:{}:{}",
            core.length(),
            core.byte_length(),
            core.fork(),
            core.signed_length()
        )
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn merkle_proof_and_fork_state_match_js() -> Result<()> {
        run().await
    }

    #[cfg(all(feature = "async-std", not(feature = "tokio")))]
    #[async_std::test]
    async fn merkle_proof_and_fork_state_match_js() -> Result<()> {
        run().await
    }

    async fn run() -> Result<()> {
        init();
        let js = values(&js::run_script("whole_core.js", &[]));
        let secret = SigningKey::from_bytes(&[7; 32]);
        let key_pair = PartialKeypair {
            public: secret.verifying_key(),
            secret: Some(secret),
        };
        assert_eq!(js["PUBLIC"], hex(key_pair.public.as_bytes()));

        let mut core = HypercoreBuilder::new(Storage::new_memory().await?)
            .key_pair(key_pair)
            .build()
            .await?;
        let blocks: Vec<Vec<u8>> = vec![
            vec![],
            b"hello".to_vec(),
            b"world!".to_vec(),
            vec![0, 1, 2, 255],
            "終".as_bytes().to_vec(),
        ];
        core.append_batch(&blocks).await?;

        assert_eq!(js["KEY"], hex(core.key()));
        assert_eq!(
            js["MANIFEST"],
            hex(&core.manifest_raw()?.expect("manifest"))
        );
        assert_eq!(js["HEAD"], head(&core));
        for length in 0..=core.length() {
            assert_eq!(
                js[&format!("TREE_{length}")],
                hex(&core.tree_hash(length).await?)
            );
        }
        for bytes in [0, 1, 4, 5, 7, core.byte_length()] {
            let seek = core
                .seek(u64::try_from(bytes).expect("fixture byte length is non-negative"))
                .await?
                .map_or_else(
                    || "-".to_owned(),
                    |(index, offset)| format!("{index}:{offset}"),
                );
            assert_eq!(js[&format!("SEEK_{bytes}")], seek);
        }

        let proof = core
            .create_proof(
                Some(RequestBlock { index: 2, nodes: 0 }),
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: core.length(),
                }),
            )
            .await?
            .expect("proof");
        assert_eq!(js["PROOF_BLOCK"], encode(&WireData::from_proof(9, proof))?);

        core.truncate(2).await?;
        let forked: Vec<Vec<u8>> = vec![b"forked".to_vec(), vec![], b"tail".to_vec()];
        core.append_batch(&forked).await?;
        assert_eq!(js["FORK_HEAD"], head(&core));
        assert_eq!(js["FORK_TREE"], hex(&core.tree_hash(core.length()).await?));
        let fork_proof = core
            .create_proof(
                Some(RequestBlock { index: 3, nodes: 0 }),
                None,
                None,
                Some(RequestUpgrade {
                    start: 0,
                    length: core.length(),
                }),
            )
            .await?
            .expect("fork proof");
        assert_eq!(
            js["FORK_PROOF"],
            encode(&WireData::from_proof(11, fork_proof))?
        );

        core.close().await?;
        assert_eq!(
            js["CLOSED_HEAD"],
            format!(
                "{}:{}:{}:{}:{}:{}:{}:{}",
                core.length(),
                core.byte_length(),
                core.fork(),
                core.signed_length(),
                core.contiguous_length(),
                core.remote_contiguous_length(),
                core.recovering(),
                core.writable(),
            )
        );
        Ok(())
    }
}

#[cfg(feature = "js_interop_tests")]
mod encryption_compat {
    use super::*;
    use ed25519_dalek::SigningKey;
    use hypercore::{HypercoreBuilder, PartialKeypair, Storage};
    use std::collections::HashMap;

    fn values(output: &str) -> HashMap<String, String> {
        output
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn encryption_modes_match_js() -> Result<()> {
        run().await?;
        Ok(())
    }

    #[cfg(all(feature = "async-std", not(feature = "tokio")))]
    #[async_std::test]
    async fn encryption_modes_match_js() -> Result<()> {
        run().await?;
        Ok(())
    }

    async fn run() -> Result<()> {
        init();
        let js = values(&js::run_script("encryption_vectors.js", &[]));
        let encryption_key = core::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(3));
        for (name, seed_byte, compat, block_key, request) in [
            ("COMPAT", 0u8, true, false, 20u64),
            ("DEFAULT", 1u8, false, false, 21u64),
            ("BLOCK", 2u8, false, true, 22u64),
        ] {
            let secret = SigningKey::from_bytes(&[seed_byte; 32]);
            let key_pair = PartialKeypair {
                public: secret.verifying_key(),
                secret: Some(secret),
            };
            assert_eq!(
                js[&format!("{name}_PUBLIC")],
                hex(key_pair.public.as_bytes())
            );
            let storage = Storage::new_memory().await?;
            let builder = HypercoreBuilder::new(storage)
                .key_pair(key_pair)
                .compat(compat);
            let builder = if block_key {
                builder.block_encryption_key(encryption_key)
            } else {
                builder.encryption_key(encryption_key)
            };
            let mut core = builder.build().await?;
            let blocks: Vec<Vec<u8>> = vec![b"alpha".to_vec(), vec![], b"omega!".to_vec()];
            core.append_batch(&blocks).await?;

            assert_eq!(js[&format!("{name}_KEY")], hex(core.key()));
            assert_eq!(
                js[&format!("{name}_TREE")],
                hex(&core.tree_hash(core.length()).await?)
            );
            let mut raw_blocks = Vec::new();
            for index in 0..core.length() {
                raw_blocks.push(core.get_raw(index).await?.expect("raw block"));
            }
            let raw_total: usize = raw_blocks.iter().map(Vec::len).sum();
            assert_eq!(
                js[&format!("{name}_HEAD")],
                format!(
                    "{}:{}:{}:{}",
                    core.length(),
                    core.byte_length(),
                    raw_total,
                    core.padding()
                )
            );
            for (index, raw) in raw_blocks.iter().enumerate() {
                assert_eq!(js[&format!("{name}_RAW_{index}")], hex(raw));
                assert_eq!(
                    js[&format!("{name}_PLAIN_{index}")],
                    hex(&core.get(index as u64).await?.expect("plain block"))
                );
            }
            for bytes in [0, 4, 5, 6, 11] {
                let seek = core.seek(bytes).await?.map_or_else(
                    || "-".to_owned(),
                    |(index, offset)| format!("{index}:{offset}"),
                );
                assert_eq!(js[&format!("{name}_SEEK_{bytes}")], seek);
            }
            let proof = core
                .create_proof(
                    Some(RequestBlock { index: 1, nodes: 0 }),
                    None,
                    None,
                    Some(RequestUpgrade {
                        start: 0,
                        length: core.length(),
                    }),
                )
                .await?
                .expect("encrypted proof");
            assert_eq!(
                js[&format!("{name}_PROOF")],
                encode(&WireData::from_proof(request, proof))?
            );
        }
        Ok(())
    }
}

#[cfg(feature = "js_interop_tests")]
mod proof_application_compat {
    use super::*;
    use ed25519_dalek::SigningKey;
    use hypercore::{HypercoreBuilder, PartialKeypair, Storage};
    use std::collections::HashMap;

    fn values(output: &str) -> HashMap<String, String> {
        output
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    fn unhex(value: &str) -> Vec<u8> {
        assert_eq!(value.len() % 2, 0);
        value
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let text = std::str::from_utf8(pair).expect("hex is ASCII");
                u8::from_str_radix(text, 16).expect("valid hex")
            })
            .collect()
    }

    fn encryption_key() -> [u8; 32] {
        core::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(3))
    }

    async fn writable_core(
        seed_byte: u8,
        compat: bool,
        block_key: bool,
    ) -> Result<hypercore::Hypercore> {
        let secret = SigningKey::from_bytes(&[seed_byte; 32]);
        let key_pair = PartialKeypair {
            public: secret.verifying_key(),
            secret: Some(secret),
        };
        let storage = Storage::new_memory().await?;
        let builder = HypercoreBuilder::new(storage)
            .key_pair(key_pair)
            .compat(compat);
        let builder = if block_key {
            builder.block_encryption_key(encryption_key())
        } else {
            builder.encryption_key(encryption_key())
        };
        Ok(builder.build().await?)
    }

    async fn readonly_core(
        key: [u8; 32],
        compat: bool,
        block_key: bool,
    ) -> Result<hypercore::Hypercore> {
        let storage = Storage::new_memory().await?;
        let builder = HypercoreBuilder::new(storage).key(key).compat(compat);
        let builder = if block_key {
            builder.block_encryption_key(encryption_key())
        } else {
            builder.encryption_key(encryption_key())
        };
        Ok(builder.build().await?)
    }

    fn head(core: &hypercore::Hypercore) -> String {
        format!(
            "{}:{}:{}:{}",
            core.length(),
            core.byte_length(),
            core.fork(),
            core.signed_length()
        )
    }

    #[cfg(feature = "tokio")]
    #[tokio::test]
    async fn signed_encrypted_proofs_apply_bidirectionally() -> Result<()> {
        run().await
    }

    #[cfg(all(feature = "async-std", not(feature = "tokio")))]
    #[async_std::test]
    async fn signed_encrypted_proofs_apply_bidirectionally() -> Result<()> {
        run().await
    }

    async fn run() -> Result<()> {
        init();
        for (name, seed_byte, compat, block_key) in [
            ("COMPAT", 0u8, true, false),
            ("DEFAULT", 1u8, false, false),
            ("BLOCK", 2u8, false, true),
        ] {
            // JS -> Rust: decode and apply proof bytes created independently by
            // Hypercore JS, including authentication manifest and encrypted block.
            let js = values(&js::run_script("proof_interop.js", &["source", name]));
            let key: [u8; 32] = unhex(&js["KEY"]).try_into().expect("32-byte key");
            let encoded = unhex(&js["PROOF"]);
            let (wire, rest) = WireData::decode(&encoded)?;
            assert!(rest.is_empty());
            assert_eq!(wire.request, 55);

            let mut rust_receiver = readonly_core(key, compat, block_key).await?;
            assert!(
                rust_receiver
                    .verify_and_apply_proof(&wire.into_proof())
                    .await?
            );
            assert_eq!(head(&rust_receiver), js["HEAD"]);
            assert_eq!(
                hex(&rust_receiver.get(0).await?.expect("replicated block")),
                js["BLOCK0"]
            );

            // Rust -> JS: generate the same class of proof in Rust, then have a
            // fresh Hypercore JS key-addressed core authenticate and apply it.
            let mut rust_source = writable_core(seed_byte, compat, block_key).await?;
            let blocks: Vec<Vec<u8>> = vec![b"alpha".to_vec(), vec![], b"omega!".to_vec()];
            rust_source.append_batch(&blocks).await?;
            let proof = rust_source
                .create_proof_with_manifest(
                    Some(RequestBlock { index: 0, nodes: 0 }),
                    None,
                    None,
                    Some(RequestUpgrade {
                        start: 0,
                        length: rust_source.length(),
                    }),
                    true,
                )
                .await?
                .expect("proof");
            let encoded = encode(&WireData::from_proof(66, proof))?;
            let js_receiver = values(&js::run_script(
                "proof_interop.js",
                &["apply", name, &hex(rust_source.key()), &encoded],
            ));
            assert_eq!(js_receiver["APPLIED"], "1");
            assert_eq!(js_receiver["HEAD"], head(&rust_source));
            assert_eq!(js_receiver["BLOCK0"], hex(b"alpha"));
        }
        Ok(())
    }
}

#[cfg(feature = "js_interop_tests")]
mod authentication_compat {
    use super::*;
    use hypercore::{
        ManifestPrologue, Node, PartialSignature, assemble_multisig, assemble_multisig_v0,
        signable_length,
    };
    use std::collections::HashMap;

    fn values(output: &str) -> HashMap<String, String> {
        output
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    fn signer(namespace: u8, public_key: u8) -> ManifestSigner {
        ManifestSigner {
            namespace: [namespace; 32],
            public_key: [public_key; 32],
        }
    }

    #[test_log::test]
    fn manifest_versions_and_multisig_match_js() -> Result<()> {
        init();
        let js = values(&js::run_script("auth_vectors.js", &[]));
        let manifests = [
            (
                "MANIFEST_V0_SINGLE",
                Manifest {
                    version: 0,
                    allow_patch: false,
                    quorum: 1,
                    signers: vec![signer(2, 3)],
                    prologue: None,
                    linked: None,
                    user_data: None,
                },
            ),
            (
                "MANIFEST_V0_PROLOGUE",
                Manifest {
                    version: 0,
                    allow_patch: false,
                    quorum: 0,
                    signers: vec![],
                    prologue: Some(ManifestPrologue {
                        hash: [7; 32],
                        length: 123,
                    }),
                    linked: None,
                    user_data: None,
                },
            ),
            (
                "MANIFEST_V0_MULTI",
                Manifest {
                    version: 0,
                    allow_patch: true,
                    quorum: 2,
                    signers: vec![signer(4, 5), signer(6, 7)],
                    prologue: None,
                    linked: None,
                    user_data: None,
                },
            ),
            (
                "MANIFEST_V2",
                Manifest {
                    version: 2,
                    allow_patch: true,
                    quorum: 2,
                    signers: vec![signer(8, 9), signer(10, 11)],
                    prologue: Some(ManifestPrologue {
                        hash: [12; 32],
                        length: 7,
                    }),
                    linked: Some(vec![[13; 32], [14; 32]]),
                    user_data: Some(vec![0, 1, 2, 255]),
                },
            ),
        ];
        for (name, manifest) in manifests {
            assert_eq!(js[name], encode(&manifest)?);
        }

        let a = Node::new(2, vec![1; 32], 4);
        let b = Node::new(5, vec![2; 32], 8);
        let inputs = [
            PartialSignature {
                signer: 0,
                signature: [3; 64],
                patch: 2,
                nodes: vec![a.clone(), b.clone()],
            },
            PartialSignature {
                signer: 1,
                signature: [4; 64],
                patch: 1,
                nodes: vec![b],
            },
        ];
        assert_eq!(js["MULTISIG"], hex(&assemble_multisig(&inputs)?));
        assert_eq!(js["MULTISIG_V0"], hex(&assemble_multisig_v0(&inputs)?));
        assert_eq!(
            js["SIGNABLE_2_OF_4"],
            signable_length(&[1, 9, 5, 7], 2).to_string()
        );
        assert_eq!(
            js["SIGNABLE_ZERO_QUORUM"],
            signable_length(&[1, 9, 5, 7], 0).to_string()
        );
        assert_eq!(
            js["SIGNABLE_TOO_MANY"],
            signable_length(&[1, 9], 3).to_string()
        );
        Ok(())
    }
}
