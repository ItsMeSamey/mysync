//! Two-peer owned in-memory lifecycle, not native helper/route qualification.
use super::super::spec::{HostFields, SpecFields};
use super::super::writes::{TunWriter, WriteOutcome};
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn host() -> HostBinding {
    HostBinding::new(HostFields {
        version: 1,
        lease: [9; 16],
        account: [1; 32],
        local_device: [2; 32],
        provider_instance: [3; 16],
        local: "100.64.1.1".parse().unwrap(),
        mtu: 1280,
    })
    .unwrap()
}
fn peer(sequence: u64, device: u8) -> MeshLeaseSpec {
    MeshLeaseSpec::new(SpecFields {
        version: 1,
        host_lease: [9; 16],
        grant_sequence: sequence,
        lease: [device; 16],
        account: [1; 32],
        local_device: [2; 32],
        peer_device: [device; 32],
        provider_instance: [3; 16],
        session: format!("owned-session-{sequence}"),
        generation: sequence,
        policy_revision: 1,
        agreement_digest: [device; 32],
        local: "100.64.1.1".parse().unwrap(),
        peer: std::net::Ipv4Addr::new(100, 64, 1, device),
        mtu: 1280,
    })
    .unwrap()
}
fn bytes(spec: &MeshLeaseSpec) -> Vec<u8> {
    let mut value = vec![0; 24];
    value[0] = 0x45;
    value[2..4].copy_from_slice(&24u16.to_be_bytes());
    value[12..16].copy_from_slice(&spec.fields().peer.octets());
    value[16..20].copy_from_slice(&spec.fields().local.octets());
    value
}
#[derive(Debug)]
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

#[tokio::test]
async fn peer_stop_retains_delayed_write_then_preserves_other_peer_and_host_binding() {
    let binding = host();
    let original = binding.clone();
    let a = peer(1, 4);
    let b = peer(2, 5);
    let mut host = HostLedger::new(binding);
    host.register_peer(a.clone()).unwrap();
    host.register_peer(b.clone()).unwrap();
    let a_count = Arc::new(AtomicUsize::new(0));
    let b_count = Arc::new(AtomicUsize::new(0));
    let a_bytes = bytes(&a);
    let b_bytes = bytes(&b);
    let a_id = host
        .admit(a.binding(), a_bytes.clone(), Count::new(&a_count))
        .unwrap();
    let mut writer_a = TunWriter::new(a.clone());
    let (finish, done) = tokio::sync::oneshot::channel();
    let cutoff;
    let b_id;
    {
        let operation = writer_a.write_result(a.binding(), a_id, &a_bytes, async {
            Ok(done.await.unwrap())
        });
        tokio::pin!(operation);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut operation)
                .await
                .is_err()
        );
        cutoff = host.stop_peer(a.binding()).unwrap();
        assert_eq!(a_count.load(Ordering::SeqCst), 1);
        assert!(host.forget_quiesced_peer(a.binding()).is_err());
        assert!(
            host.admit(a.binding(), a_bytes.clone(), Count::new(&a_count))
                .is_err()
        );
        // B remains admitted. This does not claim a serial native writer avoids head-of-line delay.
        b_id = host
            .admit(b.binding(), b_bytes.clone(), Count::new(&b_count))
            .unwrap();
        finish.send(a_bytes.len()).unwrap();
        let lost_ack = operation.await.unwrap();
        assert!(matches!(lost_ack.outcome, WriteOutcome::Written { .. }));
        // Deliberately lose A's successful ACK; only real modeled writer quiescence settles it.
    }
    writer_a.stop(cutoff).unwrap();
    let closed_a = writer_a.quiescence().unwrap();
    host.peer_writer_quiesced(closed_a.clone()).unwrap();
    assert_eq!(a_count.load(Ordering::SeqCst), 0);
    assert_eq!(b_count.load(Ordering::SeqCst), 1);
    assert_eq!(host.binding(), &original);
    host.forget_quiesced_peer(a.binding()).unwrap(); // Ledger-only; no native route is present in this test.
    let mut writer_b = TunWriter::new(b.clone());
    let ack_b = writer_b
        .write_result(b.binding(), b_id, &b_bytes, async { Ok(b_bytes.len()) })
        .await
        .unwrap();
    host.acknowledge(ack_b).unwrap();
    let receipts = host.take_receipts();
    assert!(
        receipts
            .iter()
            .any(|r| r.binding == a.binding() && r.outcome == WriteOutcome::DeliveryUnknown)
    );
    assert!(
        receipts
            .iter()
            .any(|r| r.binding == b.binding() && matches!(r.outcome, WriteOutcome::Written { .. }))
    );
    assert_eq!(host.pending(), 0);
    assert_eq!(b_count.load(Ordering::SeqCst), 0);
    assert!(host.register_peer(a.clone()).is_err());
    assert!(
        writer_a
            .write_result(a.binding(), a_id + 1, &a_bytes, async { Ok(a_bytes.len()) })
            .await
            .is_err()
    );
    let successor = peer(3, 4);
    host.register_peer(successor.clone()).unwrap();
    let successor_id = host
        .admit(successor.binding(), bytes(&successor), Count::new(&a_count))
        .unwrap();
    assert!(host.peer_writer_quiesced(closed_a).is_err());
    assert!(
        host.acknowledge(WriteAck {
            binding: a.binding(),
            id: successor_id,
            outcome: WriteOutcome::Written { bytes: 24 }
        })
        .is_err()
    );
    assert_eq!(a_count.load(Ordering::SeqCst), 1);
    assert_eq!(host.binding(), &original);
    // Models original whole-helper exit only; production transition is actual ChildCompletion::Exited.
    host.after_helper_exit();
    assert_eq!(a_count.load(Ordering::SeqCst), 0);
}

#[test]
fn host_identity_and_duplicate_peer_address_refusal_do_not_consume_sequence() {
    let mut host: HostLedger<()> = HostLedger::new(host());
    let a = peer(1, 4);
    let mut fields = a.fields().clone();
    fields.provider_instance = [8; 16];
    assert!(
        host.register_peer(MeshLeaseSpec::new(fields).unwrap())
            .is_err()
    );
    let mut fields = a.fields().clone();
    fields.local = "100.64.2.1".parse().unwrap();
    assert!(
        host.register_peer(MeshLeaseSpec::new(fields).unwrap())
            .is_err()
    );
    assert!(host.register_peer(a.clone()).unwrap());
    assert!(!host.register_peer(a.clone()).unwrap());
    let mut duplicate = peer(2, 5).fields().clone();
    duplicate.peer = a.fields().peer;
    assert!(
        host.register_peer(MeshLeaseSpec::new(duplicate).unwrap())
            .is_err()
    );
    assert!(host.register_peer(peer(2, 5)).unwrap());
    assert_eq!(host.peers.len(), 2);
}

#[test]
fn aggregate_budget_and_actual_host_exit_model_cover_both_peer_ledgers() {
    let mut host = HostLedger::new(host());
    let a = peer(1, 4);
    let b = peer(2, 5);
    host.register_peer(a.clone()).unwrap();
    host.register_peer(b.clone()).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    for n in 0..MAX_PENDING {
        let spec = if n % 2 == 0 { &a } else { &b };
        host.admit(spec.binding(), bytes(spec), Count::new(&count))
            .unwrap();
    }
    assert_eq!(count.load(Ordering::SeqCst), MAX_PENDING);
    assert!(
        host.admit(b.binding(), bytes(&b), Count::new(&count))
            .is_err()
    );
    assert_eq!(host.pending(), MAX_PENDING);
    host.stop_host_admission();
    assert_eq!(count.load(Ordering::SeqCst), MAX_PENDING);
    host.after_helper_exit();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let receipts = host.take_receipts();
    assert_eq!(receipts.len(), MAX_PENDING);
    assert!(
        receipts
            .iter()
            .all(|r| r.outcome == WriteOutcome::DeliveryUnknown)
    );
    assert!(receipts.iter().any(|r| r.binding == a.binding()));
    assert!(receipts.iter().any(|r| r.binding == b.binding()));
    assert!(
        host.admit(a.binding(), bytes(&a), Count::new(&count))
            .is_err()
    );
}
