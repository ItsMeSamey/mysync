//! Differential decoder controls and ordinary KV reads through the real storage actor.
use super::*;
use centeral_core::kv::{KvOp, Revision};
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

const APP: &str = "owned.kv.metadata.tests";

fn revision(counter: u64, writer: u8) -> Revision {
    Revision {
        counter,
        writer: [writer; 32],
    }
}

fn revision_json(counter: u64, writer: u8) -> String {
    serde_json::to_string(&revision(counter, writer)).unwrap()
}

fn row(key: &str, value: &str, revision: &str) -> Vec<u8> {
    format!(
        "{{\"key\":{},\"value\":{value},\"revision\":{revision}}}",
        serde_json::to_string(key).unwrap()
    )
    .into_bytes()
}

fn assert_same_error(label: &str, expected: &centeral_core::Error, actual: &centeral_core::Error) {
    assert_eq!(
        std::mem::discriminant(actual),
        std::mem::discriminant(expected),
        "{label}: core error variant"
    );
    assert_eq!(
        actual.to_string(),
        expected.to_string(),
        "{label}: error text"
    );
    if let (centeral_core::Error::Json(expected), centeral_core::Error::Json(actual)) =
        (expected, actual)
    {
        assert_eq!(
            actual.classify(),
            expected.classify(),
            "{label}: JSON category"
        );
        assert_eq!(actual.line(), expected.line(), "{label}: JSON line");
        assert_eq!(actual.column(), expected.column(), "{label}: JSON column");
    }
}

fn differential(label: &str, bytes: &[u8]) {
    // This remains the unchanged owned decoder, including its post-parse key check.
    match (KvOp::decode(bytes), kv_read_metadata::decode(bytes)) {
        (Ok(expected), Ok(actual)) => {
            assert_eq!(actual.key.as_ref(), expected.key.as_str(), "{label}: key");
            assert_eq!(actual.revision, expected.revision, "{label}: revision");
        }
        (Err(expected), Err(actual)) => assert_same_error(label, &expected, &actual),
        (Ok(expected), Err(actual)) => panic!(
            "{label}: owned decoder accepted key {:?}, revision {:?}; metadata rejected: {actual}",
            expected.key, expected.revision
        ),
        (Err(expected), Ok(actual)) => panic!(
            "{label}: owned decoder rejected: {expected}; metadata accepted key {:?}, revision {:?}",
            actual.key, actual.revision
        ),
    }
}

#[test]
fn metadata_matches_owned_maps_sequences_optional_values_and_unknown_fields() {
    let rev = revision_json(u64::MAX, 255);
    let writer = serde_json::to_string(&[17_u8; 32]).unwrap();
    let positional_revision = format!("[7,{writer}]");
    let mut cases = vec![
        ("canonical bytes", row("key", "[0,1,255]", &rev)),
        ("empty bytes", row("key", "[]", &rev)),
        ("null tombstone", row("key", "null", &rev)),
        ("missing value", format!("{{\"key\":\"key\",\"revision\":{rev}}}").into_bytes()),
        ("field ordering", format!("{{\"revision\":{rev},\"value\":[255],\"key\":\"key\"}}").into_bytes()),
        ("root sequence", format!("[\"key\",[0,255],{rev}]").into_bytes()),
        ("root sequence null", format!("[\"key\",null,{rev}]").into_bytes()),
        ("revision sequence", row("key", "[9]", &positional_revision)),
        ("both sequences", format!("[\"key\",[],{positional_revision}]").into_bytes()),
        ("unknown nested", format!("{{\"unknown\":{{\"nested\":[null,true,{{\"x\":\"資料\"}}]}},\"key\":\"key\",\"value\":[3],\"revision\":{rev}}}").into_bytes()),
        ("duplicate unknown", format!("{{\"extension\":1,\"key\":\"key\",\"extension\":{{\"x\":[]}},\"value\":null,\"revision\":{rev}}}").into_bytes()),
        ("unknown overflow", format!("{{\"key\":\"key\",\"value\":[],\"revision\":{rev},\"extension\":1e999}}").into_bytes()),
        ("unknown nested overflow", format!("{{\"key\":\"key\",\"value\":[],\"revision\":{rev},\"extension\":[{{\"n\":1e999}}]}}").into_bytes()),
        ("revision unknown", row("key", "[]", &format!("{{\"extra\":{{\"n\":1e999}},\"counter\":7,\"writer\":{writer}}}"))),
        ("outer whitespace", format!(" \n\t{}\r\n", String::from_utf8(row("key", "[1]", &rev)).unwrap()).into_bytes()),
    ];
    // Unknown overflow acceptance is decided by the frozen owned oracle, not assumed.
    for key in [
        "資料/école/😀",
        "quote\"/slash\\/line\n/tab\t",
        "\0",
        &"a".repeat(4096),
        &"é".repeat(2048),
    ] {
        cases.push(("Unicode/escape/key boundary", row(key, "[0,255]", &rev)));
    }
    let all_bytes = serde_json::to_string(&(0_u8..=255).collect::<Vec<_>>()).unwrap();
    cases.push(("all byte values", row("key", &all_bytes, &rev)));
    for (label, bytes) in cases {
        differential(label, &bytes);
    }
    assert!(
        KvOp::decode(&row("key", "[]", &rev))
            .unwrap()
            .value
            .is_some()
    );
    assert!(
        KvOp::decode(&row("key", "null", &rev))
            .unwrap()
            .value
            .is_none()
    );
}

#[test]
fn metadata_matches_owned_invalid_types_duplicates_bounds_and_error_precedence() {
    let rev = revision_json(7, 17);
    let writer = serde_json::to_string(&[17_u8; 32]).unwrap();
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    for value in [
        "false",
        "true",
        "0",
        "1.0",
        "\"bytes\"",
        "{}",
        "[null]",
        "[false]",
        "[{}]",
        "[[]]",
        "[\"1\"]",
        "[-1]",
        "[256]",
        "[1.0]",
        "[1e0]",
        "[1e999]",
        "[18446744073709551616]",
        "[0,255,256]",
    ] {
        cases.push(("invalid value/byte", row("key", value, &rev)));
    }
    for revision in [
        "null".to_string(),
        "[]".to_string(),
        "{}".to_string(),
        format!("{{\"counter\":-1,\"writer\":{writer}}}"),
        format!("{{\"counter\":18446744073709551616,\"writer\":{writer}}}"),
        format!("{{\"counter\":1.0,\"writer\":{writer}}}"),
        format!("{{\"counter\":\"7\",\"writer\":{writer}}}"),
        format!("{{\"counter\":null,\"writer\":{writer}}}"),
        format!("{{\"counter\":7,\"counter\":8,\"writer\":{writer}}}"),
        format!("{{\"counter\":7,\"writer\":{writer},\"writer\":null}}"),
        "{\"counter\":7}".to_string(),
        format!("{{\"writer\":{writer}}}"),
        format!("[7,{writer},0]"),
        "[7]".to_string(),
    ] {
        cases.push(("invalid revision", row("key", "[0]", &revision)));
    }
    for length in [0, 31, 33] {
        let bad_writer = serde_json::to_string(&vec![17_u8; length]).unwrap();
        cases.push((
            "writer exact length",
            row(
                "key",
                "[]",
                &format!("{{\"counter\":7,\"writer\":{bad_writer}}}"),
            ),
        ));
    }
    for bad_byte in ["-1", "256", "1.0", "null", "\"1\""] {
        let mut bytes = vec!["17"; 32];
        bytes[31] = bad_byte;
        cases.push((
            "writer byte type",
            row(
                "key",
                "[]",
                &format!("{{\"counter\":7,\"writer\":[{}]}}", bytes.join(",")),
            ),
        ));
    }
    for duplicate in [
        format!("{{\"key\":\"a\",\"key\":\"b\",\"value\":[],\"revision\":{rev}}}"),
        format!("{{\"key\":\"a\",\"value\":null,\"value\":[],\"revision\":{rev}}}"),
        format!("{{\"key\":\"a\",\"value\":[],\"value\":null,\"revision\":{rev}}}"),
        format!("{{\"key\":\"a\",\"value\":null,\"value\":null,\"revision\":{rev}}}"),
        format!("{{\"key\":\"a\",\"value\":[],\"revision\":{rev},\"revision\":null}}"),
    ] {
        cases.push(("known duplicate", duplicate.into_bytes()));
    }
    for document in [
        "null".to_string(),
        "false".to_string(),
        "1".to_string(),
        "\"key\"".to_string(),
        "[]".to_string(),
        "[\"key\"]".to_string(),
        "[\"key\",null]".to_string(),
        format!("[\"key\",[],{rev},0]"),
        format!("{{\"value\":[],\"revision\":{rev}}}"),
        format!("{{\"key\":null,\"value\":[],\"revision\":{rev}}}"),
        format!("{{\"key\":1,\"value\":[],\"revision\":{rev}}}"),
        "{\"key\":\"key\",\"value\":[]}".to_string(),
    ] {
        cases.push(("missing/type/sequence fields", document.into_bytes()));
    }
    for key in [String::new(), "a".repeat(4097), "é".repeat(2049)] {
        cases.push(("invalid key length", row(&key, "[]", &rev)));
        cases.push(("bad value precedes key check", row(&key, "[0,256]", &rev)));
        let mut trailing = row(&key, "[]", &rev);
        trailing.extend_from_slice(b"\nfalse");
        cases.push(("trailing input precedes key check", trailing));
    }
    let valid = row("key", "[0,1,255]", &rev);
    for length in [0, 1, valid.len() / 2, valid.len() - 1] {
        cases.push(("truncated JSON", valid[..length].to_vec()));
    }
    let mut trailing = valid.clone();
    trailing.extend_from_slice(b"\n{}");
    cases.push(("trailing object", trailing));
    let mut malformed_utf8 =
        format!("{{\"key\":\"key\",\"value\":[0],\"revision\":{rev},\"extension\":\"").into_bytes();
    malformed_utf8.extend_from_slice(&[0xff, b'"', b'}']);
    cases.push(("late unknown UTF8 oracle", malformed_utf8));
    let mut invalid_key_utf8 = b"{\"key\":\"".to_vec();
    invalid_key_utf8.push(0xff);
    invalid_key_utf8.extend_from_slice(format!("\",\"value\":[],\"revision\":{rev}}}").as_bytes());
    cases.push(("key UTF8", invalid_key_utf8));
    cases.push((
        "invalid key plus late syntax",
        format!("{{\"key\":\"\",\"value\":[0,\n256],\"revision\":{rev}}}").into_bytes(),
    ));
    let mut long_value = vec!["0"; 1025];
    long_value[1024] = "256";
    cases.push((
        "last byte must be validated",
        row("unrelated", &format!("[{}]", long_value.join(",")), &rev),
    ));
    for (label, bytes) in cases {
        differential(label, &bytes);
    }
}

#[test]
fn metadata_borrows_plain_unicode_and_owns_escaped_keys() {
    let rev = revision_json(1, 2);
    let plain = row("資料/école/😀", "[0,255]", &rev);
    let metadata = kv_read_metadata::decode(&plain).unwrap();
    assert!(matches!(metadata.key, Cow::Borrowed(_)));
    assert_eq!(metadata.key.as_ref(), "資料/école/😀");
    let escaped = format!("{{\"key\":\"\\u8cc7\\u6599/\\\"/\\\\/\\n/\\ud83d\\ude00\",\"value\":[],\"revision\":{rev}}}").into_bytes();
    differential("escaped owned key", &escaped);
    let metadata = kv_read_metadata::decode(&escaped).unwrap();
    assert!(matches!(metadata.key, Cow::Owned(_)));
    assert_eq!(metadata.key.as_ref(), "資料/\"/\\/\n/😀");
}

// Keep the large concrete handler future out of each fixture's await state.
#[inline(never)]
fn dispatch(
    service: &CenteralService,
    request: Request,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send + '_>> {
    Box::pin(service.handle(APP, request))
}

async fn register_kv(service: &CenteralService, id: &str) -> ResourceRecord {
    assert!(matches!(
        dispatch(
            service,
            Request::RegisterApp(AppRegistration {
                display_name: "Owned KV metadata fixture".into(),
                protocols: Vec::new(),
            })
        )
        .await,
        Response::App(_)
    ));
    match dispatch(
        service,
        Request::RegisterResource(ResourceRegistration {
            id: id.into(),
            display_name: id.into(),
            kind: ResourceKind::KeyValue,
            metadata: BTreeMap::new(),
        }),
    )
    .await
    {
        Response::Resource(resource) => resource,
        _ => panic!("owned KV resource registration failed"),
    }
}

async fn get(service: &CenteralService, resource: &ResourceRecord, key: &str) -> Response {
    dispatch(
        service,
        Request::KvGet {
            resource_id: resource.key.resource_id.clone(),
            key: key.into(),
        },
    )
    .await
}

async fn put(service: &CenteralService, resource: &ResourceRecord, key: &str, bytes: &[u8]) {
    assert_eq!(
        dispatch(
            service,
            Request::KvPut {
                resource_id: resource.key.resource_id.clone(),
                key: key.into(),
                value: bytes.to_vec(),
            }
        )
        .await,
        Response::Applied
    );
}

async fn append_history(service: &CenteralService, resource: &ResourceRecord, bytes: Vec<u8>) {
    // Bare historical rows are an existing supported format. Only this owned temp
    // resource is seeded; normal reads and ordinary writes still use Request APIs.
    service
        .backends
        .append(service.resource_path(&resource.key), bytes)
        .await
        .unwrap();
}

async fn legacy_read(
    service: &CenteralService,
    resource: &ResourceRecord,
    key: &str,
) -> Result<Option<Vec<u8>>, String> {
    let mut start = 0;
    let mut latest: Option<KvOp> = None;
    loop {
        let blocks = service
            .backends
            .blocks(service.resource_path(&resource.key), start, 10_000)
            .await?;
        if blocks.is_empty() {
            break;
        }
        let count = blocks.len() as u64;
        for (offset, block) in blocks.into_iter().enumerate() {
            let (_, payload) = decode_core_entry_ref(&resource.key, start + offset as u64, &block);
            let operation = KvOp::decode(payload).map_err(|error| error.to_string())?;
            if operation.key == key
                && latest
                    .as_ref()
                    .is_none_or(|old| old.revision < operation.revision)
            {
                latest = Some(operation);
            }
        }
        start += count;
    }
    Ok(latest.and_then(|operation| operation.value))
}

type Cursor = ([u8; 32], u64, Option<(Revision, u64)>);

async fn cursor(service: &CenteralService, resource: &ResourceRecord) -> Option<Cursor> {
    service
        .kv_read_indexes
        .lock()
        .await
        .get(&storage_id(&resource.key))
        .map(|index| (index.key_fingerprint, index.scanned_length, index.latest))
}

async fn finish(service: &CenteralService, checked: std::thread::Result<()>) {
    let shutdown = service.backends.shutdown().await;
    if let Err(payload) = checked {
        std::panic::resume_unwind(payload);
    }
    shutdown.expect("owned backend shutdown");
}

#[tokio::test]
async fn ordinary_kv_reads_preserve_cold_interleaved_incremental_winners_and_tombstones() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let resource = register_kv(&service, "history").await;
        put(&service, &resource, "target", b"one").await;
        put(&service, &resource, "other", b"unrelated").await;
        assert_eq!(get(&service, &resource, "target").await, Response::Value(Some(b"one".to_vec())));
        assert_eq!(cursor(&service, &resource).await.unwrap().1, 2);
        assert_eq!(get(&service, &resource, "other").await, Response::Value(Some(b"unrelated".to_vec())));
        put(&service, &resource, "target", b"two").await;
        assert_eq!(get(&service, &resource, "target").await, Response::Value(Some(b"two".to_vec())));
        assert_eq!(cursor(&service, &resource).await.unwrap().1, 3);
        for operation in [
            KvOp::put("target", b"first equal revision".to_vec(), revision(100, 1)).unwrap(),
            KvOp::put("target", b"later equal revision loses".to_vec(), revision(100, 1)).unwrap(),
            KvOp::put("target", b"lower counter loses".to_vec(), revision(99, 255)).unwrap(),
        ] {
            append_history(&service, &resource, operation.encode().unwrap()).await;
        }
        assert_eq!(get(&service, &resource, "target").await, Response::Value(Some(b"first equal revision".to_vec())));
        let winner = KvOp::put("target", b"writer tie winner".to_vec(), revision(100, 2)).unwrap();
        append_history(&service, &resource, winner.encode().unwrap()).await;
        append_history(&service, &resource, KvOp::put("other", b"high unrelated revision".to_vec(), revision(1000, 255)).unwrap().encode().unwrap()).await;
        let expected = legacy_read(&service, &resource, "target").await.unwrap();
        assert_eq!(expected, Some(b"writer tie winner".to_vec()));
        assert_eq!(get(&service, &resource, "target").await, Response::Value(expected));
        assert_eq!(cursor(&service, &resource).await.unwrap().2, Some((revision(100, 2), 6)));
        append_history(&service, &resource, KvOp::delete("target", revision(101, 0)).unwrap().encode().unwrap()).await;
        append_history(&service, &resource, KvOp::put("target", b"cannot resurrect".to_vec(), revision(100, 255)).unwrap().encode().unwrap()).await;
        assert_eq!(legacy_read(&service, &resource, "target").await.unwrap(), None);
        assert_eq!(get(&service, &resource, "target").await, Response::Value(None));
        assert_eq!(cursor(&service, &resource).await.unwrap().2, Some((revision(101, 0), 8)));
        assert_eq!(get(&service, &resource, "absent").await, Response::Value(None));
        assert_eq!(cursor(&service, &resource).await.unwrap().2, None);
        append_history(&service, &resource, KvOp::put("absent", Vec::new(), revision(1, 1)).unwrap().encode().unwrap()).await;
        assert_eq!(get(&service, &resource, "absent").await, Response::Value(Some(Vec::new())));
        assert_eq!(get(&service, &resource, "target").await, Response::Value(None));

        let legacy = register_kv(&service, "legacy-shapes").await;
        let rev = revision_json(u64::MAX, 255);
        append_history(&service, &legacy, format!("[\"資料\",[0,255],{rev}]").into_bytes()).await;
        append_history(&service, &legacy, format!("{{\"revision\":{rev},\"key\":\"missing-value\",\"extension\":{{\"items\":[true,null]}}}}").into_bytes()).await;
        assert_eq!(get(&service, &legacy, "資料").await, Response::Value(Some(vec![0, 255])));
        assert_eq!(get(&service, &legacy, "missing-value").await, Response::Value(None));

        // Normal writes use a fresh resource, independent of the synthetic high
        // revision rows above, so mutation tests exercise the ordinary writer clock.
        let paging = register_kv(&service, "paged-snapshots").await;
        let value: Vec<u8> = (0..65_553).map(|index| ((index * 73 + 19) % 256) as u8).collect();
        put(&service, &paging, "paged", &value).await;
        for (offset, length, expected) in [
            (0, 32_768, value[..32_768].to_vec()),
            (32_768, 32_768, value[32_768..65_536].to_vec()),
            (65_536, 32_768, value[65_536..].to_vec()),
            (value.len() as u64, 1, Vec::new()),
            (1, 0, Vec::new()),
        ] {
            assert_eq!(dispatch(&service, Request::KvGetRange {
                resource_id: paging.key.resource_id.clone(), key: "paged".into(), offset, length,
            }).await, Response::Value(Some(expected)));
        }
        for (offset, length) in [(value.len() as u64 + 1, 1), (u64::MAX, 1), (0, 32_769)] {
            assert!(matches!(dispatch(&service, Request::KvGetRange {
                resource_id: paging.key.resource_id.clone(), key: "paged".into(), offset, length,
            }).await, Response::Error { ref code, .. } if code == "range"));
        }
        let request = |offset, length, expected_hash: Option<&str>| Request::KvGetSnapshotRange {
            resource_id: paging.key.resource_id.clone(), key: "paged".into(), offset, length,
            expected_hash: expected_hash.map(str::to_owned),
        };
        let hash = hex::encode(Sha256::digest(&value));
        for offset in [0, 32_768, 65_536, value.len()] {
            let end = (offset + 32_768).min(value.len());
            assert_eq!(dispatch(&service, request(offset as u64, 32_768,
                if offset == 0 { None } else { Some(&hash) })).await,
                Response::ValueRange(centeral_sdk::ValueRange {
                    value: Some(value[offset..end].to_vec()),
                    content_hash: Some(hash.clone()), total_size: value.len() as u64,
                }));
        }
        let replacement: Vec<u8> = value.iter().map(|byte| byte ^ 0xff).collect();
        assert_eq!(replacement.len(), value.len());
        let replacement_hash = hex::encode(Sha256::digest(&replacement));
        assert_ne!(replacement_hash, hash);
        put(&service, &paging, "paged", &replacement).await;
        assert!(matches!(dispatch(&service, request(32_768, 32_768, Some(&hash))).await,
            Response::Error { ref code, .. } if code == "snapshot_changed"));
        assert_eq!(dispatch(&service, request(0, 32_768, None)).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: Some(replacement[..32_768].to_vec()),
                content_hash: Some(replacement_hash.clone()), total_size: replacement.len() as u64,
            }));
        assert_eq!(dispatch(&service, Request::KvDelete {
            resource_id: paging.key.resource_id.clone(), key: "paged".into(),
        }).await, Response::Applied);
        assert!(matches!(dispatch(&service, request(32_768, 32_768, Some(&replacement_hash))).await,
            Response::Error { ref code, .. } if code == "snapshot_changed"));
        assert_eq!(dispatch(&service, request(0, 1, None)).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: None, content_hash: None, total_size: 0,
            }));
        assert_eq!(get(&service, &paging, "paged").await, Response::Value(None));
        put(&service, &paging, "paged", &[]).await;
        assert_eq!(get(&service, &paging, "paged").await, Response::Value(Some(Vec::new())));
        assert_eq!(dispatch(&service, request(0, 1, None)).await,
            Response::ValueRange(centeral_sdk::ValueRange {
                value: Some(Vec::new()), content_hash: Some(hex::encode(Sha256::digest([]))), total_size: 0,
            }));
    }).catch_unwind().await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn ordinary_kv_reads_validate_unrelated_and_losing_rows_without_advancing_failed_cursor() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let rev = revision_json(1, 1);
        let malformed = [
            ("unrelated", row("other", "[0,255,256]", &rev)),
            ("losing", row("target", "[0,255,256]", &rev)),
            (
                "revision",
                row("other", "[0]", "{\"counter\":1,\"writer\":[0]}"),
            ),
            ("trailing", {
                let mut bytes = row("target", "[]", &rev);
                bytes.extend_from_slice(b"\nfalse");
                bytes
            }),
        ];
        for (name, bad) in malformed {
            for warm in [false, true] {
                let resource = register_kv(&service, &format!("{name}-{warm}")).await;
                append_history(
                    &service,
                    &resource,
                    KvOp::put("target", b"retained winner".to_vec(), revision(100, 255))
                        .unwrap()
                        .encode()
                        .unwrap(),
                )
                .await;
                if warm {
                    assert_eq!(
                        get(&service, &resource, "target").await,
                        Response::Value(Some(b"retained winner".to_vec()))
                    );
                }
                let before = cursor(&service, &resource).await;
                append_history(&service, &resource, bad.clone()).await;
                let expected = legacy_read(&service, &resource, "target")
                    .await
                    .unwrap_err();
                assert_eq!(
                    get(&service, &resource, "target").await,
                    rejected("storage", &expected),
                    "{name}, warm={warm}"
                );
                assert_eq!(
                    cursor(&service, &resource).await,
                    before,
                    "{name}: failed scan published a cursor"
                );
                assert_eq!(
                    get(&service, &resource, "target").await,
                    rejected("storage", &expected),
                    "{name}: retry skipped invalid history"
                );
                assert_eq!(cursor(&service, &resource).await, before);
            }
        }
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn ordinary_snapshot_pages_survive_service_reopen_replacement_and_deletion() {
    let owned = tempfile::tempdir().unwrap();
    let value: Vec<u8> = (0..65_553)
        .map(|index| ((index * 73 + index / 251 + 19) & 255) as u8)
        .collect();
    let mut replacement = value.clone();
    *replacement.last_mut().unwrap() ^= 0xff;
    let original_hash = hex::encode(Sha256::digest(&value));
    let replacement_hash = hex::encode(Sha256::digest(&replacement));
    let empty_hash = hex::encode(Sha256::digest([]));
    assert_ne!(original_hash, replacement_hash);
    let mut registered = None;

    // Each phase joins the storage actor and drops the entire service before
    // opening the same files again. Only owned records and byte oracles survive.
    for phase in 0..5 {
        let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
        let checked = AssertUnwindSafe(async {
            if phase == 0 {
                let resource = register_kv(&service, "reopened-pages").await;
                put(&service, &resource, "target", &value).await;
                put(
                    &service,
                    &resource,
                    "control",
                    b"unrelated retained control",
                )
                .await;
                registered = Some(resource);
            }
            let resource = registered.as_ref().unwrap();
            assert_eq!(
                dispatch(&service, Request::ListResources).await,
                Response::Resources(vec![resource.clone()]),
                "phase {phase}: resource identity must persist without re-registration"
            );
            let snapshot = |offset, length, pin: Option<&str>| Request::KvGetSnapshotRange {
                resource_id: resource.key.resource_id.clone(),
                key: "target".into(),
                offset,
                length,
                expected_hash: pin.map(str::to_owned),
            };

            // These are the first target reads after replacement/deletion has
            // crossed shutdown and reopen, not readbacks before the close.
            if phase == 2 || phase == 4 {
                let stale = if phase == 2 {
                    &original_hash
                } else {
                    &replacement_hash
                };
                assert_eq!(
                    dispatch(&service, snapshot(0, 32_768, Some(stale))).await,
                    rejected("snapshot_changed", "value changed during snapshot read")
                );
            } else if phase == 3 {
                assert_eq!(
                    dispatch(&service, snapshot(0, 32_768, Some(&replacement_hash))).await,
                    rejected("snapshot_changed", "value disappeared during snapshot read")
                );
            }

            let expected = match phase {
                0 | 1 => Some((value.as_slice(), &original_hash)),
                2 => Some((replacement.as_slice(), &replacement_hash)),
                3 => None,
                4 => Some((&[][..], &empty_hash)),
                _ => unreachable!(),
            };
            if let Some((bytes, hash)) = expected {
                // An unpinned retry obtains the current identity; subsequent
                // pages and the exact EOF are pinned to an independent SHA.
                for offset in (0..bytes.len().max(1)).step_by(32_768) {
                    let end = (offset + 32_768).min(bytes.len());
                    assert_eq!(
                        dispatch(
                            &service,
                            snapshot(
                                offset as u64,
                                32_768,
                                if offset == 0 { None } else { Some(hash) }
                            )
                        )
                        .await,
                        Response::ValueRange(centeral_sdk::ValueRange {
                            value: Some(bytes[offset..end].to_vec()),
                            content_hash: Some(hash.clone()),
                            total_size: bytes.len() as u64,
                        }),
                        "phase {phase}, page {offset}"
                    );
                }
                assert_eq!(
                    dispatch(&service, snapshot(bytes.len() as u64, 1, Some(hash))).await,
                    Response::ValueRange(centeral_sdk::ValueRange {
                        value: Some(Vec::new()),
                        content_hash: Some(hash.clone()),
                        total_size: bytes.len() as u64,
                    })
                );
                assert_eq!(
                    dispatch(&service, snapshot(bytes.len() as u64 + 1, 0, Some(hash))).await,
                    rejected("range", "value range starts past the end of the value")
                );
                assert_eq!(
                    get(&service, resource, "target").await,
                    Response::Value(Some(bytes.to_vec()))
                );
            } else {
                assert_eq!(
                    dispatch(&service, snapshot(u64::MAX, 0, None)).await,
                    Response::ValueRange(centeral_sdk::ValueRange {
                        value: None,
                        content_hash: None,
                        total_size: 0,
                    })
                );
                assert_eq!(
                    get(&service, resource, "target").await,
                    Response::Value(None)
                );
            }
            assert_eq!(
                get(&service, resource, "control").await,
                Response::Value(Some(b"unrelated retained control".to_vec()))
            );

            // Acknowledged mutations are checked only by the next service's
            // first target read, after all current actor/service ownership ends.
            match phase {
                1 => put(&service, resource, "target", &replacement).await,
                2 => assert_eq!(
                    dispatch(
                        &service,
                        Request::KvDelete {
                            resource_id: resource.key.resource_id.clone(),
                            key: "target".into(),
                        }
                    )
                    .await,
                    Response::Applied
                ),
                3 => put(&service, resource, "target", &[]).await,
                _ => {}
            }
        })
        .catch_unwind()
        .await;
        finish(&service, checked).await;
        drop(service);
    }
    owned.close().unwrap();
}

// Separate owned cache-incarnation state models reuse this module's boxed dispatcher.
#[path = "kv_read_incarnation_tests.rs"]
mod kv_read_incarnation_tests;

// Implementation-independent owned append and replay recovery regressions.
#[path = "core_append_length_tests.rs"]
mod core_append_length_tests;
