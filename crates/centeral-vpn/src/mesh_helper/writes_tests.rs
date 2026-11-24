//! Owned in-memory write completions; these do not establish a real TUN/helper join.
use super::super::spec::SpecFields;
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

pub(super) fn spec() -> MeshLeaseSpec {
    MeshLeaseSpec::new(SpecFields {
        version: 1,
        host_lease: [9; 16],
        grant_sequence: 1,
        lease: [1; 16],
        account: [2; 32],
        local_device: [3; 32],
        peer_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-mesh-session".into(),
        generation: 7,
        policy_revision: 9,
        agreement_digest: [6; 32],
        local: "100.64.1.2".parse().unwrap(),
        peer: "100.64.1.3".parse().unwrap(),
        mtu: 1280,
    })
    .unwrap()
}
fn packet(spec: &MeshLeaseSpec) -> Vec<u8> {
    let mut bytes = vec![0; 24];
    bytes[0] = 0x45;
    bytes[2..4].copy_from_slice(&24u16.to_be_bytes());
    bytes[12..16].copy_from_slice(&spec.fields().peer.octets());
    bytes[16..20].copy_from_slice(&spec.fields().local.octets());
    bytes
}
struct Count(Arc<AtomicUsize>);
impl Count {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}
impl Drop for Count {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
fn admit(writes: &mut Writes<Count>, bytes: Vec<u8>, count: &Arc<AtomicUsize>) -> u64 {
    writes
        .admit(bytes, Count::new(count))
        .unwrap_or_else(|(error, _)| panic!("{error}"))
}

#[tokio::test]
async fn timeout_retains_original_write_until_delayed_actual_completion() {
    let spec = spec();
    let bytes = packet(&spec);
    let length = bytes.len();
    let count = Arc::new(AtomicUsize::new(0));
    let mut writes = Writes::new(spec.clone());
    let id = admit(&mut writes, bytes.clone(), &count);
    let mut writer = TunWriter::new(spec.clone());
    let (finish, completion) = tokio::sync::oneshot::channel::<usize>();
    let operation = writer.write_result(spec.binding(), id, &bytes, async {
        Ok(completion.await.expect("owned completion retained"))
    });
    tokio::pin!(operation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(1), &mut operation)
            .await
            .is_err()
    );
    writes.stop_admission();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(writes.pending(), 1);
    assert!(writes.take_receipts().is_empty());
    finish.send(length).unwrap();
    let ack = operation.await.unwrap();
    assert_eq!(ack.outcome, WriteOutcome::Written { bytes: length });
    writes.acknowledge(ack).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(writes.pending(), 0);
}

#[tokio::test]
async fn cancelled_writer_cannot_replay_and_lost_ack_closes_as_unknown_only_after_exit() {
    let spec = spec();
    let bytes = packet(&spec);
    let count = Arc::new(AtomicUsize::new(0));
    let mut writes = Writes::new(spec.clone());
    let id = admit(&mut writes, bytes.clone(), &count);
    let mut writer = TunWriter::new(spec.clone());
    {
        let mut operation = Box::pin(writer.write_result(
            spec.binding(),
            id,
            &bytes,
            std::future::pending::<std::io::Result<usize>>(),
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut operation)
                .await
                .is_err()
        );
        // Only the waiter is dropped; ledger remains in its retained owner.
    }
    assert!(
        writer
            .write_result(spec.binding(), id, &bytes, async { Ok(bytes.len()) })
            .await
            .is_err()
    );
    assert!(
        writer
            .write_result(spec.binding(), id + 1, &bytes, async { Ok(bytes.len()) })
            .await
            .is_err()
    );
    writes.stop_admission();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(writes.take_receipts().is_empty());
    writer.stop(id).unwrap();
    assert!(writer.quiescence().is_none());
    // Model actual whole-helper exit because the cancelled writer has no quiescence proof.
    writes.after_writer_closed();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(
        writes.take_receipts(),
        vec![WriteAck {
            binding: spec.binding(),
            id,
            outcome: WriteOutcome::DeliveryUnknown
        }]
    );
    assert!(writes.admit(bytes, Count::new(&count)).is_err());
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn short_write_and_error_never_acknowledge_success() {
    let spec = spec();
    let bytes = packet(&spec);
    let mut writer = TunWriter::new(spec.clone());
    for (id, result) in [
        (1, Ok(bytes.len() - 1)),
        (2, Err(std::io::Error::other("owned failure"))),
    ] {
        let ack = writer
            .write_result(spec.binding(), id, &bytes, async { result })
            .await
            .unwrap();
        assert!(matches!(ack.outcome, WriteOutcome::Failed(_)));
    }
}

#[test]
fn wrong_duplicate_and_unknown_delivery_receipts_cannot_release_other_counted_work() {
    let spec = spec();
    let bytes = packet(&spec);
    let count = Arc::new(AtomicUsize::new(0));
    let mut writes = Writes::new(spec.clone());
    let first = admit(&mut writes, bytes.clone(), &count);
    let second = admit(&mut writes, bytes.clone(), &count);
    let good = WriteAck {
        binding: spec.binding(),
        id: first,
        outcome: WriteOutcome::Written { bytes: bytes.len() },
    };
    let mut bad = good.clone();
    bad.binding.lease = [8; 16];
    assert!(writes.acknowledge(bad).is_err());
    let mut bad = good.clone();
    bad.outcome = WriteOutcome::DeliveryUnknown;
    assert!(writes.acknowledge(bad).is_err());
    let mut bad = good.clone();
    bad.outcome = WriteOutcome::Written { bytes: 1 };
    assert!(writes.acknowledge(bad).is_err());
    assert_eq!(count.load(Ordering::SeqCst), 2);
    writes.acknowledge(good.clone()).unwrap();
    assert!(writes.acknowledge(good).is_err());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(writes.packet(second), Some(bytes.as_slice()));
    writes.after_writer_closed();
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn completed_receipts_share_queue_bound_and_cannot_grow_without_consumption() {
    let spec = spec();
    let bytes = packet(&spec);
    let count = Arc::new(AtomicUsize::new(0));
    let mut writes = Writes::new(spec.clone());
    for _ in 0..MAX_PENDING {
        let id = admit(&mut writes, bytes.clone(), &count);
        writes
            .acknowledge(WriteAck {
                binding: spec.binding(),
                id,
                outcome: WriteOutcome::Written { bytes: bytes.len() },
            })
            .unwrap();
    }
    assert!(writes.admit(bytes.clone(), Count::new(&count)).is_err());
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(writes.take_receipts().len(), MAX_PENDING);
    admit(&mut writes, bytes, &count);
    writes.after_writer_closed();
    assert_eq!(count.load(Ordering::SeqCst), 0);
}
