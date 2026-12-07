//! Owned actor regressions for append completion that outlives its caller.
use super::*;
use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
use futures::FutureExt;
use std::panic::AssertUnwindSafe;

async fn register_log(service: &CenteralService, id: &str) -> ResourceRecord {
    assert!(matches!(
        dispatch(
            service,
            Request::RegisterApp(AppRegistration {
                display_name: "Owned append-length fixture".into(),
                protocols: Vec::new(),
            }),
        )
        .await,
        Response::App(_)
    ));
    match dispatch(
        service,
        Request::RegisterResource(ResourceRegistration {
            id: id.into(),
            display_name: id.into(),
            kind: ResourceKind::AppendOnlyLog,
            metadata: BTreeMap::new(),
        }),
    )
    .await
    {
        Response::Resource(resource) => resource,
        _ => panic!("owned log registration"),
    }
}

fn append_request(resource: &ResourceRecord, bytes: &[u8]) -> Request {
    Request::LogAppend {
        resource_id: resource.key.resource_id.clone(),
        block: bytes.to_vec(),
    }
}

async fn append(service: &CenteralService, resource: &ResourceRecord, bytes: &[u8]) {
    assert_eq!(
        dispatch(service, append_request(resource, bytes)).await,
        Response::Applied
    );
}

async fn assert_read(
    service: &CenteralService,
    resource: &ResourceRecord,
    start: u64,
    limit: u32,
    expected: &[&[u8]],
) {
    assert_eq!(
        dispatch(
            service,
            Request::LogRead {
                resource_id: resource.key.resource_id.clone(),
                start,
                limit,
            },
        )
        .await,
        Response::Blocks(expected.iter().map(|bytes| bytes.to_vec()).collect())
    );
}

type IndexState = (bool, u64, bool, Option<String>);

async fn index(service: &CenteralService, resource: &ResourceRecord) -> IndexState {
    let indexes = service.core_mutation_indexes.lock().await;
    let index = &indexes[&storage_id(&resource.key)];
    (
        index.complete,
        index.physical_length,
        index.physical_ids_sorted,
        index.last_physical_id.clone(),
    )
}

async fn physical_rows(
    service: &CenteralService,
    resource: &ResourceRecord,
) -> Vec<(String, Vec<u8>)> {
    service
        .backends
        .blocks(service.resource_path(&resource.key), 0, 10)
        .await
        .unwrap()
        .into_iter()
        .enumerate()
        .map(|(position, stored)| decode_core_entry_owned(&resource.key, position as u64, stored))
        .collect()
}

async fn seen_under_lifecycle(
    service: &CenteralService,
    resource: &ResourceRecord,
    mutation_id: &str,
) -> Result<bool, String> {
    // Match the production lookup's caller contract: lifecycle held, State not held.
    let _lifecycle = service
        .resource_lifecycle_lock(&storage_id(&resource.key))
        .lock_owned()
        .await;
    service
        .core_mutation_seen(resource, mutation_id, false)
        .await
}

#[tokio::test]
async fn acknowledged_append_after_cancelled_queued_append_is_visible() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let resource = register_log(&service, "cancelled-append").await;
        append(&service, &resource, b"first").await;
        let before = index(&service, &resource).await;
        assert!(before.0 && before.2);
        assert_eq!(before.1, 1);

        let resume = service.backends.pause_for_conditional_kv_test().await;
        let mut cancelled = dispatch(
            &service,
            append_request(&resource, b"cancelled-but-accepted"),
        );
        assert!(futures::poll!(cancelled.as_mut()).is_pending());
        assert_eq!(
            service.backends.queued_for_conditional_kv_test(),
            1,
            "the actual append is accepted behind the paused actor"
        );
        drop(cancelled);
        resume.send(()).unwrap();
        // Close is queued after the accepted append and does not repair service indexes.
        // Its reply is the FIFO completion barrier; no sleeps or new test hooks.
        service
            .backends
            .close(service.resource_path(&resource.key))
            .await
            .unwrap();

        let committed = physical_rows(&service, &resource).await;
        assert_eq!(committed.len(), 2);
        assert_eq!(committed[0].1, b"first");
        assert_eq!(committed[1].1, b"cancelled-but-accepted");
        assert!(committed[0].0 < committed[1].0);

        append(&service, &resource, b"acknowledged third").await;
        // Check the acknowledged payload before any new bookkeeping assertions.
        assert_read(&service, &resource, 2, 1, &[b"acknowledged third"]).await;
        assert_read(
            &service,
            &resource,
            0,
            10,
            &[b"first", b"cancelled-but-accepted", b"acknowledged third"],
        )
        .await;
        let rows = physical_rows(&service, &resource).await;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].1, b"cancelled-but-accepted");
        assert_eq!(rows[2].1, b"acknowledged third");
        assert!(rows.windows(2).all(|pair| pair[0].0 < pair[1].0));
        let rebuilt = index(&service, &resource).await;
        assert!(rebuilt.0 && rebuilt.2);
        assert_eq!(rebuilt.1, 3);
        assert_eq!(rebuilt.3.as_deref(), Some(rows[2].0.as_str()));

        append(&service, &resource, b"contiguous fourth").await;
        let contiguous = index(&service, &resource).await;
        assert!(
            contiguous.0 && contiguous.2,
            "ordinary adjacent ACK stays complete"
        );
        assert_eq!(contiguous.1, 4);
        assert_read(&service, &resource, 3, 1, &[b"contiguous fourth"]).await;
        assert_eq!(index(&service, &resource).await, contiguous);
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn unseen_middle_ids_rebuild_after_ack_preserving_raw_snapshot() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        for duplicate in [true, false] {
            let resource = register_log(
                &service,
                if duplicate {
                    "duplicate-middle"
                } else {
                    "earlier-middle"
                },
            )
            .await;
            append(&service, &resource, b"first occurrence").await;
            let before = index(&service, &resource).await;
            assert!(before.0 && before.2);
            assert_eq!(before.1, 1);
            let rows = physical_rows(&service, &resource).await;
            assert_eq!(rows.len(), 1);
            let mut middle_id = rows[0].0.clone();
            if !duplicate {
                middle_id.replace_range(..16, "0000000000000000");
                assert!(middle_id < rows[0].0);
            }
            assert!(valid_resource_mutation_id(
                &middle_id,
                &storage_id(&resource.key)
            ));
            assert_eq!(
                service
                    .backends
                    .append(
                        service.resource_path(&resource.key),
                        encode_core_entry(&middle_id, b"unbookkept middle").unwrap(),
                    )
                    .await
                    .unwrap(),
                2
            );
            // Preserve the existing frozen-snapshot contract before a new normal ACK.
            assert_read(&service, &resource, 0, 10, &[b"first occurrence"]).await;
            assert_eq!(index(&service, &resource).await, before);

            append(&service, &resource, b"acknowledged third").await;
            let expected: &[&[u8]] = if duplicate {
                &[b"first occurrence", b"acknowledged third"]
            } else {
                &[
                    b"unbookkept middle",
                    b"first occurrence",
                    b"acknowledged third",
                ]
            };
            // Raising the length while retaining the sorted proof fails these outputs.
            assert_read(&service, &resource, 0, 10, expected).await;
            for (position, bytes) in expected.iter().enumerate() {
                assert_read(&service, &resource, position as u64, 1, &[*bytes]).await;
            }
            assert_read(&service, &resource, expected.len() as u64, 1, &[]).await;
            let rows = physical_rows(&service, &resource).await;
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[1].0, middle_id);
            assert_eq!(rows[2].1, b"acknowledged third");
            let rebuilt = index(&service, &resource).await;
            assert!(rebuilt.0);
            assert_eq!(rebuilt.1, 3);
            assert!(
                !rebuilt.2,
                "unseen duplicate or descending IDs require legacy lookup"
            );
            assert_eq!(rebuilt.3.as_deref(), Some(rows[2].0.as_str()));
        }
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn durable_cancelled_id_is_seen_before_any_later_append() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        for seeded in [false, true] {
            let resource = register_log(
                &service,
                if seeded {
                    "lookup-after-one"
                } else {
                    "lookup-after-zero"
                },
            )
            .await;
            if seeded {
                append(&service, &resource, b"first").await;
                assert_read(&service, &resource, 0, 10, &[b"first"]).await;
            } else {
                // Prime the zero-length proof before pausing, so the queued command
                // below is the actual Append, not an initialization read.
                assert_read(&service, &resource, 0, 10, &[]).await;
            }
            let primed = index(&service, &resource).await;
            assert!(primed.0 && primed.2);
            assert_eq!(primed.1, if seeded { 1 } else { 0 });

            let resume = service.backends.pause_for_conditional_kv_test().await;
            let mut cancelled = dispatch(
                &service,
                append_request(&resource, b"durable cancelled append"),
            );
            assert!(futures::poll!(cancelled.as_mut()).is_pending());
            assert_eq!(service.backends.queued_for_conditional_kv_test(), 1);
            drop(cancelled);
            resume.send(()).unwrap();
            service
                .backends
                .close(service.resource_path(&resource.key))
                .await
                .unwrap();

            // Physical bytes, not a presumed stale cache shape, establish the premise.
            let rows = physical_rows(&service, &resource).await;
            let expected: &[&[u8]] = if seeded {
                &[b"first", b"durable cancelled append"]
            } else {
                &[b"durable cancelled append"]
            };
            assert_eq!(
                rows.iter().map(|row| row.1.as_slice()).collect::<Vec<_>>(),
                expected
            );
            let durable_id = &rows.last().unwrap().0;
            assert!(valid_resource_mutation_id(
                durable_id,
                &storage_id(&resource.key)
            ));
            assert!(
                seen_under_lifecycle(&service, &resource, durable_id)
                    .await
                    .unwrap(),
                "the accepted durable ID must be found before any later append"
            );
            assert!(
                seen_under_lifecycle(&service, &resource, durable_id)
                    .await
                    .unwrap()
            );
            assert_eq!(physical_rows(&service, &resource).await, rows);
            assert_read(&service, &resource, 0, 10, expected).await;

            let proof = index(&service, &resource).await;
            let mut missing = String::clone(durable_id);
            missing.replace_range(..16, "ffffffffffffffff");
            assert!(missing.as_str() > durable_id.as_str());
            assert!(valid_resource_mutation_id(
                &missing,
                &storage_id(&resource.key)
            ));
            assert!(
                !seen_under_lifecycle(&service, &resource, &missing)
                    .await
                    .unwrap()
            );
            assert_eq!(index(&service, &resource).await, proof);
            assert_eq!(physical_rows(&service, &resource).await, rows);
        }
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn raw_untracked_append_does_not_advance_log_read_snapshot() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let resource = register_log(&service, "raw-untracked-snapshot").await;
        append(&service, &resource, b"first").await;
        let before = index(&service, &resource).await;
        let first = physical_rows(&service, &resource).await;
        assert_eq!(first.len(), 1);
        let mut raw_id = first[0].0.clone();
        raw_id.replace_range(..16, "0000000000000002");
        assert!(raw_id > first[0].0);
        assert!(valid_resource_mutation_id(
            &raw_id,
            &storage_id(&resource.key)
        ));
        assert_eq!(
            service
                .backends
                .append(
                    service.resource_path(&resource.key),
                    encode_core_entry(&raw_id, b"untracked second").unwrap(),
                )
                .await
                .unwrap(),
            2
        );
        let rows = physical_rows(&service, &resource).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].0, raw_id);
        assert_eq!(rows[1].1, b"untracked second");
        // No normal ACK or explicit replay lookup follows the raw append.
        assert_read(&service, &resource, 0, 10, &[b"first"]).await;
        assert_read(&service, &resource, 1, 10, &[]).await;
        assert_eq!(index(&service, &resource).await, before);
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn explicit_miss_reconciles_unsorted_tail_and_retains_backend_errors() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let resource = register_log(&service, "explicit-tail-proof").await;
        append(&service, &resource, b"first occurrence").await;
        let first = physical_rows(&service, &resource).await;
        let before = index(&service, &resource).await;
        let mut lower_id = first[0].0.clone();
        lower_id.replace_range(..16, "0000000000000000");
        assert!(lower_id < first[0].0);
        assert!(valid_resource_mutation_id(
            &lower_id,
            &storage_id(&resource.key)
        ));
        for (id, bytes) in [
            (first[0].0.as_str(), b"duplicate occurrence".as_slice()),
            (lower_id.as_str(), b"lower tail".as_slice()),
        ] {
            service
                .backends
                .append(
                    service.resource_path(&resource.key),
                    encode_core_entry(id, bytes).unwrap(),
                )
                .await
                .unwrap();
        }
        let rows = physical_rows(&service, &resource).await;
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[1],
            (first[0].0.clone(), b"duplicate occurrence".to_vec())
        );
        assert_eq!(rows[2], (lower_id.clone(), b"lower tail".to_vec()));
        // A known prefix hit does not reconcile an unrelated raw tail.
        assert!(
            seen_under_lifecycle(&service, &resource, &first[0].0)
                .await
                .unwrap()
        );
        assert_eq!(index(&service, &resource).await, before);
        assert_read(&service, &resource, 0, 10, &[b"first occurrence"]).await;
        let mut absent_id = first[0].0.clone();
        absent_id.replace_range(..16, "ffffffffffffffff");
        assert!(valid_resource_mutation_id(
            &absent_id,
            &storage_id(&resource.key)
        ));
        assert!(
            !seen_under_lifecycle(&service, &resource, &absent_id)
                .await
                .unwrap()
        );
        let rebuilt = index(&service, &resource).await;
        assert!(rebuilt.0 && !rebuilt.2);
        assert_eq!(rebuilt.1, 3);
        assert!(
            seen_under_lifecycle(&service, &resource, &lower_id)
                .await
                .unwrap()
        );
        assert_eq!(index(&service, &resource).await, rebuilt);
        assert_eq!(physical_rows(&service, &resource).await, rows);
        assert_read(
            &service,
            &resource,
            0,
            10,
            &[b"lower tail", b"first occurrence"],
        )
        .await;
        assert_read(&service, &resource, 2, 1, &[]).await;

        let sorted = register_log(&service, "stopped-lookup").await;
        append(&service, &sorted, b"known last").await;
        let last = physical_rows(&service, &sorted).await[0].0.clone();
        assert!(index(&service, &sorted).await.2);
        let mut beyond = last.clone();
        beyond.replace_range(..16, "ffffffffffffffff");
        service.backends.shutdown().await.unwrap();
        // A cached ==last shortcut must not hide the existing stopped-worker error.
        assert!(
            seen_under_lifecycle(&service, &sorted, &last)
                .await
                .is_err()
        );
        // A beyond-last miss must still observe the actor rather than return false.
        assert!(
            seen_under_lifecycle(&service, &sorted, &beyond)
                .await
                .is_err()
        );
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

fn copy_core_index(index: &CoreMutationIndex) -> CoreMutationIndex {
    CoreMutationIndex {
        resource_public_key: index.resource_public_key.clone(),
        complete: index.complete,
        physical_length: index.physical_length,
        physical_ids_sorted: index.physical_ids_sorted,
        last_physical_id: index.last_physical_id.clone(),
    }
}

#[tokio::test]
async fn retired_core_proof_cannot_poison_empty_replacement() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        // Each consumer is independently first after the captured-proof publication.
        // This models the reachable late-publication state, not scheduler ordering.
        for read_first in [true, false] {
            let a = register_log(&service, "core-incarnation").await;
            for bytes in [b"A zero".as_slice(), b"A one", b"A two"] {
                append(&service, &a, bytes).await;
            }
            let rows_a = physical_rows(&service, &a).await;
            assert_eq!(rows_a.len(), 3);
            let middle_id = rows_a[1].0.clone();
            assert!(middle_id < rows_a[2].0);
            assert!(valid_resource_mutation_id(&middle_id, &storage_id(&a.key)));
            let storage = storage_id(&a.key);
            let captured_a = {
                let indexes = service.core_mutation_indexes.lock().await;
                copy_core_index(&indexes[&storage])
            };
            assert!(captured_a.complete && captured_a.physical_ids_sorted);
            assert_eq!(captured_a.physical_length, 3);
            assert_eq!(captured_a.resource_public_key, a.public_key);
            let path = service.resource_path(&a.key);
            assert_eq!(
                dispatch(&service, Request::UnregisterApp).await,
                Response::Applied
            );
            assert!(!path.exists());
            assert!(
                !service
                    .core_mutation_indexes
                    .lock()
                    .await
                    .contains_key(&storage)
            );
            {
                let state = service.state.lock().await;
                assert!(!state.resources.iter().any(|resource| resource.key == a.key));
                assert!(!state.pending_resource_deletions.contains(&a.key));
                assert!(!state.resource_mutation_sequences.contains_key(&storage));
            }
            let b = register_log(&service, "core-incarnation").await;
            assert_eq!(a.key, b.key);
            assert_eq!(path, service.resource_path(&b.key));
            assert_ne!(a.public_key, b.public_key);
            assert!(physical_rows(&service, &b).await.is_empty());
            // Use the genuine captured A proof unchanged, including its identity.
            service
                .core_mutation_indexes
                .lock()
                .await
                .insert(storage.clone(), copy_core_index(&captured_a));
            if read_first {
                assert_read(&service, &b, 0, 10, &[]).await;
                assert_eq!(index(&service, &b).await.1, 0);
            }
            assert!(
                !seen_under_lifecycle(&service, &b, &middle_id)
                    .await
                    .unwrap()
            );
            assert_read(&service, &b, 0, 10, &[]).await;
            {
                let indexes = service.core_mutation_indexes.lock().await;
                let proof = &indexes[&storage];
                assert!(proof.complete && proof.physical_ids_sorted);
                assert_eq!(proof.resource_public_key, b.public_key);
                assert_eq!(proof.physical_length, 0);
            }
            assert!(
                !service
                    .state
                    .lock()
                    .await
                    .resource_mutation_sequences
                    .contains_key(&storage)
            );
            append(&service, &b, b"B first").await;
            let first_b = physical_rows(&service, &b).await;
            assert_eq!(first_b.len(), 1);
            assert_eq!(first_b[0].1, b"B first");
            assert_eq!(mutation_sequence(&first_b[0].0), Some(1));
            assert_read(&service, &b, 0, 10, &[b"B first"]).await;
            assert!(
                seen_under_lifecycle(&service, &b, &first_b[0].0)
                    .await
                    .unwrap()
            );
            let warm = index(&service, &b).await;
            service.backends.close(path.clone()).await.unwrap();
            assert_eq!(
                service.backends.create(path.clone(), b.kind).await.unwrap(),
                b.public_key
            );
            assert_read(&service, &b, 0, 10, &[b"B first"]).await;
            assert_eq!(index(&service, &b).await, warm);
            assert_eq!(register_log(&service, "core-incarnation").await, b);
            append(&service, &b, b"B second").await;
            assert_read(&service, &b, 0, 10, &[b"B first", b"B second"]).await;
            assert_eq!(index(&service, &b).await.1, 2);
            assert_eq!(
                dispatch(&service, Request::UnregisterApp).await,
                Response::Applied
            );
            assert!(!path.exists());
        }
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}

#[tokio::test]
async fn clock_merge_requires_matching_identity_or_actual_bootstrap() {
    let owned = tempfile::tempdir().unwrap();
    let service = CenteralService::open(owned.path().to_path_buf()).unwrap();
    let checked = AssertUnwindSafe(async {
        let a = register_log(&service, "clock-incarnation").await;
        append(&service, &a, b"retired A").await;
        assert_eq!(
            dispatch(&service, Request::UnregisterApp).await,
            Response::Applied
        );
        let b = register_log(&service, "clock-incarnation").await;
        assert_eq!(a.key, b.key);
        assert_ne!(a.public_key, b.public_key);
        for bytes in [b"B zero".as_slice(), b"B one", b"B two"] {
            append(&service, &b, bytes).await;
        }
        let storage = storage_id(&b.key);
        let _lifecycle = service.resource_lifecycle_lock(&storage).lock_owned().await;
        // Model clock-recovery inputs in this owned registry only. No network or
        // authorization path is invoked; A and B records came from normal lifecycle.
        service
            .state
            .lock()
            .await
            .resource_mutation_sequences
            .remove(&storage);
        service.ensure_core_mutation_index(&a, false).await.unwrap();
        assert!(
            !service
                .state
                .lock()
                .await
                .resource_mutation_sequences
                .contains_key(&storage)
        );
        service.ensure_core_mutation_index(&b, false).await.unwrap();
        assert_eq!(
            service.state.lock().await.resource_mutation_sequences[&storage],
            3
        );

        let removed_record = {
            let mut state = service.state.lock().await;
            let position = state
                .resources
                .iter()
                .position(|resource| resource.key == b.key)
                .unwrap();
            state.resource_mutation_sequences.remove(&storage);
            state.resources.remove(position)
        };
        assert_eq!(removed_record, b);
        service.core_mutation_indexes.lock().await.remove(&storage);
        // An unlocked/read admission cannot resurrect a clock during absent metadata.
        service.ensure_core_mutation_index(&b, false).await.unwrap();
        assert!(
            !service
                .state
                .lock()
                .await
                .resource_mutation_sequences
                .contains_key(&storage)
        );
        assert!(service.core_mutation_indexes.lock().await[&storage].complete);
        // Explicit genuine-bootstrap provenance must force real IO despite that
        // complete same-key proof, recovering the clock skipped by the read admission.
        let resume = service.backends.pause_for_conditional_kv_test().await;
        let mut bootstrap = Box::pin(service.ensure_core_mutation_index(&b, true));
        assert!(futures::poll!(bootstrap.as_mut()).is_pending());
        assert_eq!(service.backends.queued_for_conditional_kv_test(), 1);
        resume.send(()).unwrap();
        bootstrap.await.unwrap();
        assert_eq!(
            service.state.lock().await.resource_mutation_sequences[&storage],
            3
        );

        {
            let mut state = service.state.lock().await;
            state.resource_mutation_sequences.remove(&storage);
            state.pending_resource_deletions.push(b.key.clone());
        }
        service.ensure_core_mutation_index(&b, true).await.unwrap();
        assert!(
            !service
                .state
                .lock()
                .await
                .resource_mutation_sequences
                .contains_key(&storage)
        );
        {
            let mut state = service.state.lock().await;
            state.pending_resource_deletions.retain(|key| key != &b.key);
            state.resources.push(removed_record);
        }
        service.ensure_core_mutation_index(&b, true).await.unwrap();
        assert_eq!(
            service.state.lock().await.resource_mutation_sequences[&storage],
            3
        );
        drop(_lifecycle);
        append(&service, &b, b"B fourth").await;
        assert_read(
            &service,
            &b,
            0,
            10,
            &[b"B zero", b"B one", b"B two", b"B fourth"],
        )
        .await;
        assert_eq!(
            service.state.lock().await.resource_mutation_sequences[&storage],
            4
        );
    })
    .catch_unwind()
    .await;
    finish(&service, checked).await;
}
