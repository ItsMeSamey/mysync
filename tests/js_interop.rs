pub mod js;

use std::sync::Once;

use anyhow::Result;
use compact_encoding::CompactEncoding;
use hypercore::{
    Manifest, ManifestSigner, RequestBlock, RequestSeek, RequestUpgrade, discovery_key,
    encode_manifest, hypercore_key,
};
use hypercore::messages::{WireRange, WireRequest, WireWant};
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

#[test]
#[cfg_attr(not(feature = "js_interop_tests"), ignore)]
fn hypercore_11_35_1_vectors_match_js() -> Result<()> {
    init();
    let js = vectors();
    assert_eq!(js.get("VERSION").map(String::as_str), Some("11.35.1"));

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
        block: Some(RequestBlock { index: 11, nodes: 2 }),
        hash: None,
        seek: Some(RequestSeek { bytes: 1234, padding: 8 }),
        upgrade: Some(RequestUpgrade { start: 4, length: 9 }),
        manifest: true,
        priority: 5,
    };
    assert_eq!(js["REQUEST"], encode(&request)?);
    assert_eq!(js["WANT"], encode(&WireWant { start: 4096, length: 8192, any: true })?);
    assert_eq!(js["RANGE"], encode(&WireRange { drop: true, start: 9, length: 17 })?);
    Ok(())
}
