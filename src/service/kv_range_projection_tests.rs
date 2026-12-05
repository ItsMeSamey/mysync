//! Owned-decoder parity and ordinary page reads; no allocation/timing assertions.
use super::super::{CenteralService, Handler, Request, ResourceKind, ResourceRecord, Response};
use super::*;
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
use futures::FutureExt;
use std::{collections::BTreeMap, panic::AssertUnwindSafe};

fn revision() -> Revision {
    Revision {
        counter: 7,
        writer: [19; 32],
    }
}
fn row(key: &str, value: &str, revision: &str) -> Vec<u8> {
    format!(
        "{{\"key\":{},\"value\":{value},\"revision\":{revision}}}",
        serde_json::to_string(key).unwrap()
    )
    .into_bytes()
}
fn owned(payload: &[u8], window: Window) -> centeral_core::Result<Operation> {
    let op = KvOp::decode(payload)?;
    Ok(Operation {
        key: op.key,
        revision: op.revision,
        value: op.value.map(|bytes| {
            let digest = if window.hash {
                Some(Sha256::digest(&bytes).into())
            } else {
                None
            };
            let total_size = bytes.len() as u64;
            let page = if window.offset > total_size {
                Vec::new()
            } else {
                let start = window.offset as usize;
                bytes[start
                    ..start
                        .saturating_add(window.length as usize)
                        .min(bytes.len())]
                    .to_vec()
            };
            Page {
                bytes: page,
                total_size,
                digest,
            }
        }),
    })
}
fn parity(payload: &[u8], window: Window) {
    match (
        owned(payload, window),
        decode(payload, window.offset, window.length, window.hash),
    ) {
        (Ok(expected), Ok(actual)) => assert_eq!(actual, expected),
        (Err(expected), Err(actual)) => {
            assert_eq!(
                std::mem::discriminant(&actual),
                std::mem::discriminant(&expected)
            );
            assert_eq!(actual.to_string(), expected.to_string());
            if let (centeral_core::Error::Json(actual), centeral_core::Error::Json(expected)) =
                (actual, expected)
            {
                assert_eq!(actual.classify(), expected.classify());
                assert_eq!(actual.line(), expected.line());
                assert_eq!(actual.column(), expected.column());
            }
        }
        (expected, actual) => panic!("owned/projected outcomes differ: {expected:?} / {actual:?}"),
    }
}

#[test]
fn maps_preserve_order_unknowns_optional_values_and_large_page_admission() {
    let revision_value = revision();
    let revision = serde_json::to_string(&revision_value).unwrap();
    let value: Vec<u8> = (0..1_048_576)
        .map(|i| ((i * 73 + i / 251 + 19) & 255) as u8)
        .collect();
    let json = serde_json::to_string(&value).unwrap();
    let canonical = KvOp::put("target", value.clone(), revision_value)
        .unwrap()
        .encode()
        .unwrap();
    assert_eq!(canonical, row("target", &json, &revision));
    let reordered = format!("{{\"extra\":[1,{{\"nested\":[null,true]}}],\"revision\":{revision},\"value\":{json},\"key\":\"target\",\"extra\":{{\"last\":false}}}}").into_bytes();
    let unknown_after_value = format!("{{\"key\":\"target\",\"value\":{json},\"extra\":[{{\"nested\":[null,true]}}],\"revision\":{revision}}}").into_bytes();
    let unknown_after_revision =
        format!("{{\"key\":\"target\",\"value\":{json},\"revision\":{revision},\"extra\":null}}")
            .into_bytes();
    for (payload, admitted) in [
        (&canonical, true),
        (&reordered, false),
        (&unknown_after_value, false),
        (&unknown_after_revision, false),
    ] {
        for hash in [false, true] {
            let window = Window {
                offset: 32_768,
                length: 32_768,
                hash,
            };
            // R168 narrows only fast admission, never the public owned oracle.
            assert_eq!(try_writer(payload, window).is_some(), admitted);
            parity(payload, window);
            let op = decode(payload, window.offset, window.length, hash).unwrap();
            let page = op.value.unwrap();
            assert_eq!(page.bytes, value[32_768..65_536]);
            assert_eq!(page.total_size, value.len() as u64);
            assert_eq!(page.digest.is_some(), hash);
        }
    }
    let writer = serde_json::to_string(&[17_u8; 32]).unwrap();
    let revision_sequence = format!("[8,{writer}]");
    let mut maps = vec![
        (row("k", "[]", &revision), true),
        (row("k", "null", &revision), false),
        (format!("{{\"key\":\"k\",\"revision\":{revision}}}").into_bytes(), false),
        (row("k", "[0,255]", &revision_sequence), true),
        (format!("{{\"value\":[1,2,3],\"unknown\":1e999,\"key\":\"k\",\"revision\":{revision}}}").into_bytes(), false),
        (format!("{{\"key\":\"k\",\"value\":[4],\"revision\":{{\"counter\":7,\"writer\":{writer},\"extension\":[{{\"n\":1e999}}]}}}}").into_bytes(), true),
        (row("k", "[4]", &format!(" {revision} \n")), true),
        (row("k", "[0, 1]", &revision), false),
        (format!("{{\"key\":\"\\u006b\",\"value\":[0],\"revision\":{revision}}}").into_bytes(), true),
        (format!("{{\"key\":\"k\",\"v\\u0061lue\":[0],\"revision\":{revision}}}").into_bytes(), false),
        (format!(" {{\"key\":\"k\",\"value\":[0],\"revision\":{revision}}}").into_bytes(), false),
        (format!("{{\"key\":\"k\",\"value\":[0],\"revision\":{revision}}}\n").into_bytes(), false),
    ];
    let fields = [
        "\"key\":\"k\"".to_string(),
        "\"value\":[0,1,255]".to_string(),
        format!("\"revision\":{revision}"),
    ];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        maps.push((
            format!(
                "{{{},\"extra\":[{{\"n\":1e999}}],\"extra\":null}}",
                order.map(|index| fields[index].as_str()).join(",")
            )
            .into_bytes(),
            false,
        ));
    }
    for key in [
        "資料/école/😀".to_string(),
        "quote\"/slash\\/line\n".into(),
        "\",\"value\":[255],\"revision\":null".into(),
        "\0".into(),
        "a".repeat(4096),
        "é".repeat(2048),
    ] {
        maps.push((row(&key, "[0,1,255]", &revision), true));
    }
    for (payload, admitted) in maps {
        for hash in [false, true] {
            let window = Window {
                offset: 1,
                length: 0,
                hash,
            };
            // Let the actual owned grammar decide unknown-number acceptance.
            if KvOp::decode(&payload).is_ok() {
                assert_eq!(try_writer(&payload, window).is_some(), admitted);
            }
            parity(&payload, window);
        }
    }
    let all: Vec<u8> = (0..=u8::MAX).collect();
    let payload = KvOp::put("all decimal bytes", all.clone(), revision_value)
        .unwrap()
        .encode()
        .unwrap();
    for (offset, length) in [
        (0, 256),
        (9, 3),
        (99, 3),
        (254, 2),
        (255, 1),
        (256, 0),
        (257, 0),
    ] {
        for hash in [false, true] {
            let window = Window {
                offset,
                length,
                hash,
            };
            assert!(try_writer(&payload, window).is_some());
            parity(&payload, window);
        }
    }
    for payload in [
        format!("[\"k\",[0,255],{revision}]"),
        format!("[\"k\",null,{revision_sequence}]"),
    ] {
        let window = Window {
            offset: 0,
            length: 32_768,
            hash: true,
        };
        assert!(try_writer(payload.as_bytes(), window).is_none());
        parity(payload.as_bytes(), window);
    }
}

#[test]
fn errors_keep_owned_diagnostics_even_outside_window_or_after_value() {
    let rev = serde_json::to_string(&revision()).unwrap();
    let mut cases = vec![
        b"null".to_vec(),
        b"{}".to_vec(),
        b"true".to_vec(),
        b"[]".to_vec(),
        row("", "[0]", &rev),
        row(&"é".repeat(2049), "[0]", &rev),
        row("k", "[256]", &rev),
        row("k", "[-1]", &rev),
        row("k", "[1.0]", &rev),
        row("k", "[null]", &rev),
        row("k", "{}", &rev),
        row("k", "\"bytes\"", &rev),
        row("k", "[0,1,", &rev),
        row("k", "[0]", "null"),
        row("k", "[0]", "{}"),
        row(
            "k",
            "[0]",
            "{\"counter\":18446744073709551616,\"writer\":[]}",
        ),
        row("k", "[0]", "{\"counter\":1,\"writer\":[0,0]}"),
        format!("{{\"key\":\"k\",\"value\":null,\"value\":null,\"revision\":{rev}}}").into_bytes(),
        format!("{{\"key\":\"k\",\"value\":null,\"v\\u0061lue\":null,\"revision\":{rev}}}")
            .into_bytes(),
        format!("{{\"key\":\"k\",\"value\":[1],\"value\":null,\"revision\":{rev}}}").into_bytes(),
        format!("{{\"key\":\"k\",\"value\":null,\"value\":[1],\"revision\":{rev}}}").into_bytes(),
        format!("{{\"key\":\"k\",\"key\":null,\"value\":[0],\"revision\":{rev}}}").into_bytes(),
        format!("{{\"key\":\"k\",\"value\":[0],\"revision\":{rev},\"revision\":{rev}}}")
            .into_bytes(),
        format!("{{\"key\":\"\\ud800\",\"value\":[0],\"revision\":{rev}}}").into_bytes(),
    ];
    // Neither the delimiter preflight nor a valid tail can admit a non-u8
    // value, a noncanonical decimal token, or an incomplete array.
    for value in [
        "[00]",
        "[01]",
        "[000]",
        "[256]",
        "[999]",
        "[1000]",
        "[-0]",
        "[-1]",
        "[+1]",
        "[1.0]",
        "[1e0]",
        "[1E+0]",
        "[ 0]",
        "[0 ]",
        "[0, 1]",
        "[0\t,1]",
        "[0\n,1]",
        "[0,]",
        "[0,,1]",
        "[0 1]",
        "[[]]",
        "[0,[1]]",
        r#"["]"]"#,
        r#"[0,"]",1]"#,
    ] {
        let payload = row("k", value, &rev);
        for hash in [false, true] {
            assert!(
                try_writer(
                    &payload,
                    Window {
                        offset: 0,
                        length: 0,
                        hash
                    }
                )
                .is_none()
            );
        }
        cases.push(payload);
    }
    cases.extend([
        row("", "[0]", "null"),
        row("", "[256]", &rev),
        row(&format!("{}a", "é".repeat(2048)), "[0]", "null"),
        row("k", "[256]", "null"),
        format!("{{\"key\":\"k\" \"value\":[0],\"revision\":{rev}}}").into_bytes(),
    ]);
    let valid = row("k", "[0,1,255]", &rev);
    for suffix in [" false", "\0", "{}", " garbage"] {
        let mut bytes = valid.clone();
        bytes.extend_from_slice(suffix.as_bytes());
        cases.push(bytes);
    }
    let mut bad_utf8 = row("k", "[0]", &rev);
    bad_utf8.push(255);
    cases.push(bad_utf8);
    let bad_key = row(&format!("{}a", "é".repeat(2048)), "[0]", &rev);
    assert!(matches!(
        KvOp::decode(&bad_key),
        Err(centeral_core::Error::Protocol(_))
    ));
    let mut bad_key_and_suffix = bad_key.clone();
    bad_key_and_suffix.extend_from_slice(b"\nfalse");
    assert!(matches!(
        KvOp::decode(&bad_key_and_suffix),
        Err(centeral_core::Error::Json(_))
    ));
    cases.extend([bad_key, bad_key_and_suffix]);
    cases.push(row(
        "k",
        "[0]",
        &format!(
            "{{\"counter\":1,\"writer\":{}}}",
            serde_json::to_string(&[0_u8; 31]).unwrap()
        ),
    ));
    for position in [0, 32_768, 65_552] {
        let mut bytes = vec!["0"; 65_553];
        bytes[position] = "256";
        cases.push(row("k", &format!("[{}]", bytes.join(",")), &rev));
    }
    let long_value = format!("[{}]", vec!["0"; 65_553].join(","));
    cases.push(row("k", &long_value, "{\"counter\":1,\"writer\":[0]}"));
    cases.push(row(
        "k",
        &long_value,
        "{\"counter\":18446744073709551616,\"writer\":[]}",
    ));
    let mut trailing = row("k", &long_value, &rev);
    trailing.extend_from_slice(b" false");
    cases.push(trailing);
    for payload in cases {
        for (offset, length) in [(0, 1), (32_768, 32_768), (100_000, 0)] {
            for hash in [false, true] {
                parity(
                    &payload,
                    Window {
                        offset,
                        length,
                        hash,
                    },
                );
            }
        }
    }
}

#[test]
fn page_boundaries_empty_and_tombstone_match_owned_value_projection() {
    let rev = serde_json::to_string(&revision()).unwrap();
    let bytes: Vec<u8> = (0..65_553).map(|i| ((i * 31 + 7) & 255) as u8).collect();
    let mut values = vec![
        serde_json::to_string(&bytes).unwrap(),
        "[]".into(),
        "null".into(),
    ];
    for length in [4095, 4096, 4097] {
        values.push(
            serde_json::to_string(&(0..length).map(|i| (i % 251) as u8).collect::<Vec<_>>())
                .unwrap(),
        );
    }
    for value in values {
        let payload = row("k", &value, &rev);
        for (offset, length) in [
            (0, 0),
            (0, 32_768),
            (4095, 0),
            (4095, 1),
            (4095, 4095),
            (4095, 4096),
            (4096, 0),
            (4096, 1),
            (4096, 4095),
            (4096, 4096),
            (4097, 0),
            (4097, 1),
            (4097, 4095),
            (4097, 4096),
            (32_768, 32_768),
            (65_536, 32_768),
            (65_553, 0),
            (65_553, 1),
            (65_554, 0),
            (u64::MAX, 0),
            (u64::MAX, 1),
        ] {
            for hash in [false, true] {
                parity(
                    &payload,
                    Window {
                        offset,
                        length,
                        hash,
                    },
                );
            }
        }
    }
}

const APP: &str = "owned.kv.range.projection";
#[inline(never)]
fn dispatch(
    service: &CenteralService,
    request: Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send + '_>> {
    Box::pin(service.handle(APP, request))
}
async fn register(service: &CenteralService) -> ResourceRecord {
    assert!(matches!(
        dispatch(
            service,
            Request::RegisterApp(AppRegistration {
                display_name: "Owned range projection".into(),
                protocols: Vec::new(),
            })
        )
        .await,
        Response::App(_)
    ));
    match dispatch(
        service,
        Request::RegisterResource(ResourceRegistration {
            id: "pages".into(),
            display_name: "Owned pages".into(),
            kind: ResourceKind::KeyValue,
            metadata: BTreeMap::new(),
        }),
    )
    .await
    {
        Response::Resource(record) => record,
        _ => panic!("owned KV registration"),
    }
}
async fn put(service: &CenteralService, key: &str, value: &[u8]) {
    assert_eq!(
        dispatch(
            service,
            Request::KvPut {
                resource_id: "pages".into(),
                key: key.into(),
                value: value.to_vec(),
            }
        )
        .await,
        Response::Applied
    );
}
async fn range(
    service: &CenteralService,
    key: &str,
    offset: u64,
    length: u32,
    snapshot: bool,
    pin: Option<&str>,
) -> Response {
    let request = if snapshot {
        Request::KvGetSnapshotRange {
            resource_id: "pages".into(),
            key: key.into(),
            offset,
            length,
            expected_hash: pin.map(str::to_owned),
        }
    } else {
        Request::KvGetRange {
            resource_id: "pages".into(),
            key: key.into(),
            offset,
            length,
        }
    };
    dispatch(service, request).await
}
async fn all_pages(service: &CenteralService, key: &str, value: &[u8]) {
    let hash = hex::encode(Sha256::digest(value));
    for offset in (0..value.len())
        .step_by(32_768)
        .chain(std::iter::once(value.len()))
    {
        let end = offset.saturating_add(32_768).min(value.len());
        let page = value[offset..end].to_vec();
        assert_eq!(
            range(service, key, offset as u64, 32_768, false, None).await,
            Response::Value(Some(page.clone()))
        );
        assert_eq!(
            range(
                service,
                key,
                offset as u64,
                32_768,
                true,
                if offset == 0 { None } else { Some(&hash) }
            )
            .await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: Some(page),
                content_hash: Some(hash.clone()),
                total_size: value.len() as u64,
            })
        );
    }
}
fn rejected(code: &str, message: &str) -> Response {
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}
async fn finish(service: &CenteralService, checked: std::thread::Result<()>) {
    let shutdown = service.backends.shutdown().await;
    if let Err(payload) = checked {
        std::panic::resume_unwind(payload);
    }
    shutdown.expect("owned backend shutdown");
}

#[tokio::test]
async fn ordinary_pages_preserve_full_reads_replacement_delete_and_error_precedence() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        register(&service).await;
        let value: Vec<u8> = (0..65_553)
            .map(|i| ((i * 73 + i / 251 + 19) & 255) as u8)
            .collect();
        put(&service, "target", &value).await;
        all_pages(&service, "target", &value).await;
        assert_eq!(
            dispatch(
                &service,
                Request::KvGet {
                    resource_id: "pages".into(),
                    key: "target".into()
                }
            )
            .await,
            Response::Value(Some(value.clone()))
        );
        let old_hash = hex::encode(Sha256::digest(&value));
        assert_ne!(old_hash, "0".repeat(64));
        assert_eq!(
            range(
                &service,
                "target",
                value.len() as u64 + 1,
                1,
                true,
                Some(&"0".repeat(64))
            )
            .await,
            rejected("snapshot_changed", "value changed during snapshot read")
        );
        assert_eq!(
            range(
                &service,
                "target",
                value.len() as u64 + 1,
                1,
                true,
                Some(&old_hash)
            )
            .await,
            rejected("range", "value range starts past the end of the value")
        );
        assert_eq!(
            range(
                &service,
                "target",
                value.len() as u64 + 1,
                0,
                true,
                Some(&"0".repeat(64))
            )
            .await,
            rejected("snapshot_changed", "value changed during snapshot read")
        );
        assert_eq!(
            range(
                &service,
                "target",
                value.len() as u64 + 1,
                0,
                true,
                Some(&old_hash)
            )
            .await,
            rejected("range", "value range starts past the end of the value")
        );
        assert_eq!(
            range(&service, "target", 1, 0, true, None).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: Some(Vec::new()),
                content_hash: Some(old_hash.clone()),
                total_size: value.len() as u64
            })
        );
        assert_eq!(
            range(&service, "target", u64::MAX, 1, true, Some("bad")).await,
            rejected(
                "range",
                "value ranges must fit u64 and contain at most 32768 bytes"
            )
        );
        assert_eq!(
            range(&service, "target", 0, 1, true, Some("bad")).await,
            rejected("snapshot", "expected hash must be lowercase SHA256 hex")
        );
        let mut tail_only = value.clone();
        *tail_only.last_mut().unwrap() ^= 1;
        put(&service, "target", &tail_only).await;
        assert_eq!(
            range(&service, "target", 0, 32_768, false, None).await,
            Response::Value(Some(value[..32_768].to_vec()))
        );
        assert_eq!(
            range(&service, "target", 0, 32_768, true, Some(&old_hash)).await,
            rejected("snapshot_changed", "value changed during snapshot read")
        );
        assert_eq!(
            range(&service, "target", 0, 32_768, true, None).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: Some(value[..32_768].to_vec()),
                content_hash: Some(hex::encode(Sha256::digest(&tail_only))),
                total_size: value.len() as u64
            })
        );
        let replacement: Vec<u8> = value.iter().map(|b| b ^ 0x5a).collect();
        put(&service, "target", &replacement).await;
        assert_eq!(
            range(&service, "target", 32_768, 32_768, true, Some(&old_hash)).await,
            rejected("snapshot_changed", "value changed during snapshot read")
        );
        all_pages(&service, "target", &replacement).await;
        let new_hash = hex::encode(Sha256::digest(&replacement));
        assert_eq!(
            dispatch(
                &service,
                Request::KvDelete {
                    resource_id: "pages".into(),
                    key: "target".into()
                }
            )
            .await,
            Response::Applied
        );
        assert_eq!(
            range(&service, "target", 0, 1, true, Some(&new_hash)).await,
            rejected("snapshot_changed", "value disappeared during snapshot read")
        );
        assert_eq!(
            range(&service, "target", u64::MAX, 0, false, None).await,
            Response::Value(None)
        );
        assert_eq!(
            range(&service, "target", 0, 1, true, None).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: None,
                content_hash: None,
                total_size: 0
            })
        );
        assert_eq!(
            range(&service, "target", u64::MAX, 0, true, None).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: None,
                content_hash: None,
                total_size: 0
            })
        );
        assert_eq!(
            range(&service, "target", u64::MAX, 0, true, Some(&new_hash)).await,
            rejected("snapshot_changed", "value disappeared during snapshot read")
        );
        put(&service, "target", &[]).await;
        all_pages(&service, "target", &[]).await;
        assert_eq!(
            range(&service, "target", 1, 0, false, None).await,
            rejected("range", "value range starts past the end of the value")
        );
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
    drop(service);
    owned.close().unwrap();
}

#[tokio::test]
async fn ordinary_large_legacy_maps_and_positional_rows_keep_winner_and_cursor_semantics() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let resource = register(&service).await;
        let value: Vec<u8> = (0..1_048_576).map(|i| ((i * 17 + 11) & 255) as u8).collect();
        let rev = serde_json::to_string(&revision()).unwrap();
        let json = serde_json::to_string(&value).unwrap();
        // An ordinary supported bare historical row, not a modified backend or cache.
        let large = format!("{{\"value\":{json},\"extension\":{{\"items\":[true,null]}},\"revision\":{rev},\"key\":\"target\"}}").into_bytes();
        service.backends.append(service.resource_path(&resource.key), large).await.unwrap();
        all_pages(&service, "target", &value).await;
        let storage = super::super::storage_id(&resource.key);
        let cursor = service.kv_read_indexes.lock().await[&storage].clone();
        assert_eq!(cursor.scanned_length, 1);
        assert_eq!(cursor.latest.unwrap().1, 0);
        assert_eq!(range(&service, "target", 0, 1, false, None).await, Response::Value(Some(vec![11])));
        let after = service.kv_read_indexes.lock().await[&storage].clone();
        assert_eq!(after.key_fingerprint, cursor.key_fingerprint);
        assert_eq!(after.scanned_length, cursor.scanned_length);
        assert_eq!(after.latest, cursor.latest);
        let next = Revision { counter: 8, writer: [19; 32] };
        let positional = format!("[\"target\",[9,0,255],{}]", serde_json::to_string(&next).unwrap()).into_bytes();
        service.backends.append(service.resource_path(&resource.key), positional).await.unwrap();
        all_pages(&service, "target", &[9,0,255]).await;
        assert_eq!(service.kv_read_indexes.lock().await[&storage].scanned_length, 2);
        let missing = format!("{{\"key\":\"target\",\"revision\":{}}}", serde_json::to_string(&Revision { counter: 9, writer: [19; 32] }).unwrap()).into_bytes();
        service.backends.append(service.resource_path(&resource.key), missing).await.unwrap();
        assert_eq!(range(&service, "target", 0, 1, false, None).await, Response::Value(None));
        assert_eq!(dispatch(&service, Request::KvGet { resource_id: "pages".into(), key: "target".into() }).await, Response::Value(None));
        let before_failure = service.kv_read_indexes.lock().await[&storage].clone();
        let next_value = row("target", "[4]", &serde_json::to_string(&Revision { counter: 10, writer: [19;32] }).unwrap());
        service.backends.append(service.resource_path(&resource.key), next_value).await.unwrap();
        let malformed = row("unrelated", "[256]", &serde_json::to_string(&Revision { counter: 11, writer: [19;32] }).unwrap());
        let expected_error = KvOp::decode(&malformed).unwrap_err().to_string();
        service.backends.append(service.resource_path(&resource.key), malformed).await.unwrap();
        for _ in 0..2 {
            assert_eq!(range(&service, "target", 0, 1, true, None).await,
                rejected("storage", &expected_error));
            let after = service.kv_read_indexes.lock().await[&storage].clone();
            assert_eq!(after.key_fingerprint, before_failure.key_fingerprint);
            assert_eq!(after.scanned_length, before_failure.scanned_length);
            assert_eq!(after.latest, before_failure.latest);
        }
        assert_eq!(dispatch(&service, Request::KvGet { resource_id: "pages".into(), key: "target".into() }).await,
            rejected("storage", &expected_error));
    }).catch_unwind().await;
    finish(&service, checked).await;
    drop(service);
    owned.close().unwrap();
}
