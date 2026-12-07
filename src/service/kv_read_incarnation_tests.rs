//! Captured-index state models, not scheduler/concurrent-interleaving proofs.
use super::*;
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

const RESOURCE: &str = "recreated-history";
const TARGET: &str = "target";

async fn register(service: &CenteralService) -> ResourceRecord {
    assert!(matches!(
        dispatch(
            service,
            Request::RegisterApp(AppRegistration {
                display_name: "Owned incarnation state model".into(),
                protocols: Vec::new(),
            }),
        )
        .await,
        Response::App(_)
    ));
    match dispatch(
        service,
        Request::RegisterResource(ResourceRegistration {
            id: RESOURCE.into(),
            display_name: "Recreated history".into(),
            kind: ResourceKind::KeyValue,
            metadata: BTreeMap::new(),
        }),
    )
    .await
    {
        Response::Resource(resource) => resource,
        _ => panic!("owned resource registration"),
    }
}

async fn put(service: &CenteralService, key: &str, value: &[u8]) {
    assert_eq!(
        dispatch(
            service,
            Request::KvPut {
                resource_id: RESOURCE.into(),
                key: key.into(),
                value: value.to_vec(),
            },
        )
        .await,
        Response::Applied
    );
}

async fn index(service: &CenteralService, resource: &ResourceRecord) -> KvReadIndex {
    service.kv_read_indexes.lock().await[&storage_id(&resource.key)].clone()
}

fn assert_same_index(actual: &KvReadIndex, expected: &KvReadIndex) {
    assert_eq!(actual.key_fingerprint, expected.key_fingerprint);
    assert_eq!(actual.scanned_length, expected.scanned_length);
    assert_eq!(actual.latest, expected.latest);
}

#[derive(Clone, Copy, Debug)]
enum Read {
    Full,
    Range,
    Snapshot,
}

impl Read {
    fn request(self) -> Request {
        match self {
            Self::Full => Request::KvGet {
                resource_id: RESOURCE.into(),
                key: TARGET.into(),
            },
            Self::Range => Request::KvGetRange {
                resource_id: RESOURCE.into(),
                key: TARGET.into(),
                offset: 11,
                length: 31,
            },
            Self::Snapshot => Request::KvGetSnapshotRange {
                resource_id: RESOURCE.into(),
                key: TARGET.into(),
                offset: 97,
                length: 73,
                expected_hash: None,
            },
        }
    }

    fn expected(self, value: Option<&[u8]>) -> Response {
        match self {
            Self::Full => Response::Value(value.map(<[u8]>::to_vec)),
            Self::Range => Response::Value(value.map(|bytes| bytes[11..42].to_vec())),
            Self::Snapshot => Response::ValueRange(centeral_sdk::ValueRange {
                value: value.map(|bytes| bytes[97..170].to_vec()),
                content_hash: value.map(|bytes| hex::encode(Sha256::digest(bytes))),
                total_size: value.map_or(0, |bytes| bytes.len() as u64),
            }),
        }
    }
}

async fn assert_view(service: &CenteralService, kind: Read, value: Option<&[u8]>) {
    assert_eq!(
        dispatch(service, kind.request()).await,
        kind.expected(value),
        "fresh {kind:?} must use the current resource's history"
    );
}

async fn retire(service: &CenteralService, resource: &ResourceRecord) {
    assert_eq!(
        dispatch(service, Request::UnregisterApp).await,
        Response::Applied
    );
    assert!(!service.resource_path(&resource.key).exists());
    let state = service.state.lock().await;
    assert!(!state.resources.iter().any(|item| item.key == resource.key));
    assert!(!state.pending_resource_deletions.contains(&resource.key));
    drop(state);
    assert!(
        !service
            .kv_read_indexes
            .lock()
            .await
            .contains_key(&storage_id(&resource.key))
    );
}

async fn run_state_models(old_winner: bool) {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        // Each public read variant is independently the first consumer of the stale slot.
        for replacement_present in [true, false] {
            for first in [Read::Full, Read::Range, Read::Snapshot] {
                let a = register(&service).await;
                let path = service.resource_path(&a.key);
                put(&service, "other-0", b"old zero").await;
                put(&service, "other-1", b"old one").await;
                if old_winner {
                    put(&service, TARGET, b"old A winner").await;
                } else {
                    put(&service, "other-2", b"old two").await;
                }
                let old_value = old_winner.then_some(b"old A winner".as_slice());
                assert_view(&service, Read::Full, old_value).await;
                let captured_a = index(&service, &a).await;
                assert_eq!(captured_a.scanned_length, 3);
                if old_winner {
                    assert_eq!(captured_a.latest.unwrap().1, 2);
                } else {
                    assert_eq!(captured_a.latest, None);
                }

                retire(&service, &a).await;
                let b = register(&service).await;
                assert_eq!(b.key, a.key);
                assert_eq!(service.resource_path(&b.key), path);
                assert_ne!(b.public_key, a.public_key);
                let value: Vec<u8> = (0..257).map(|i| ((i * 37 + 11) % 256) as u8).collect();
                if replacement_present {
                    put(&service, TARGET, &value).await;
                } else {
                    put(&service, "new other", b"B has no target").await;
                }
                assert_eq!(
                    service
                        .backends
                        .blocks(path.clone(), 0, 2)
                        .await
                        .unwrap()
                        .len(),
                    1
                );
                let expected = replacement_present.then_some(value.as_slice());
                assert_view(&service, Read::Full, expected).await;
                let warm_b = index(&service, &b).await;
                assert_eq!(warm_b.scanned_length, 1);
                if replacement_present {
                    assert_eq!(warm_b.latest.unwrap().1, 0);
                } else {
                    assert_eq!(warm_b.latest, None);
                }

                // Model a reachable late publication using A's GENUINE captured index,
                // unchanged. This is deliberately not a scheduler-race reproduction.
                service
                    .kv_read_indexes
                    .lock()
                    .await
                    .insert(storage_id(&a.key), captured_a.clone());
                assert_same_index(&index(&service, &a).await, &captured_a);
                // User-visible data is checked BEFORE the fingerprint assertion: old
                // code returns absent or a disappeared-block error for a present B value.
                for kind in [first, Read::Full, Read::Range, Read::Snapshot, first] {
                    assert_view(&service, kind, expected).await;
                    assert_same_index(&index(&service, &b).await, &warm_b);
                }
                assert_ne!(captured_a.key_fingerprint, warm_b.key_fingerprint);

                if !replacement_present {
                    // A new absent result must not hide a subsequent same-core append.
                    put(&service, TARGET, &value).await;
                    assert_same_index(&index(&service, &b).await, &warm_b);
                    assert_view(&service, Read::Full, Some(&value)).await;
                    let after = index(&service, &b).await;
                    assert_eq!(after.key_fingerprint, warm_b.key_fingerprint);
                    assert_eq!(after.scanned_length, 2);
                    assert_eq!(after.latest.unwrap().1, 1);
                }

                let before_reopen = index(&service, &b).await;
                service.backends.close(path.clone()).await.unwrap();
                assert_view(&service, Read::Full, Some(&value)).await;
                assert_same_index(&index(&service, &b).await, &before_reopen);
                assert_eq!(
                    service
                        .backends
                        .create(path, ResourceKind::KeyValue)
                        .await
                        .unwrap(),
                    b.public_key
                );
                assert_eq!(register(&service).await, b);
                assert_same_index(&index(&service, &b).await, &before_reopen);

                let replacement: Vec<u8> = value.iter().map(|byte| byte ^ 0x5a).collect();
                put(&service, TARGET, &replacement).await;
                assert_same_index(&index(&service, &b).await, &before_reopen);
                for kind in [Read::Full, Read::Range, Read::Snapshot] {
                    assert_view(&service, kind, Some(&replacement)).await;
                }
                let appended = index(&service, &b).await;
                assert_eq!(appended.key_fingerprint, before_reopen.key_fingerprint);
                assert_eq!(appended.scanned_length, before_reopen.scanned_length + 1);
                assert_eq!(appended.latest.unwrap().1, before_reopen.scanned_length);
                retire(&service, &b).await;
            }
        }
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn captured_absent_index_cannot_hide_recreated_history_state_model() {
    run_state_models(false).await;
}

#[tokio::test]
async fn captured_old_winner_cannot_poison_recreated_history_state_model() {
    run_state_models(true).await;
}
