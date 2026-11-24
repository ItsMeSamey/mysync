//! Include as #[cfg(test)] #[path = "underlay_actor_tests.rs"] mod tests; inside actor module.
//! These are lifecycle tests with a fake driver, not runtime coverage or credential qualification.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;

struct TestAuthority {
    valid: watch::Sender<bool>,
    hold_validation: AtomicBool,
    validation_entered: Arc<Notify>,
    validation_release: Arc<Notify>,
}
impl Authority for TestAuthority {
    fn retire_closed_sessions(&self, _: Caller, _: Vec<String>) -> Work<Outcome<()>> {
        Box::pin(async { Ok(()) })
    }
    fn validate(&self, _: Caller, _: PrepareUnderlay) -> Work<Outcome<watch::Receiver<bool>>> {
        let valid = self.valid.subscribe();
        let hold = self.hold_validation.load(Ordering::SeqCst);
        let entered = self.validation_entered.clone();
        let release = self.validation_release.clone();
        Box::pin(async move {
            if hold {
                entered.notify_one();
                release.notified().await;
            }
            Ok(valid)
        })
    }
}
struct TestDriver {
    revoked: AtomicBool,
    allow_close: AtomicBool,
    cleanup_calls: AtomicUsize,
    cleanup_entered: Notify,
}
impl Driver for TestDriver {
    fn accept_helper(&self, _: UnixStream, _: Accepted) -> Outcome<()> {
        Err("not used by lifecycle tests")
    }
    fn protect(&self, _: LeaseBinding, _: AllocatedPolicy) -> Work<Outcome<()>> {
        Box::pin(async { Err("not used by lifecycle tests") })
    }
    fn coverage_is_ready(&self) -> bool {
        false
    }
    fn revoke_admission(&self) {
        self.revoked.store(true, Ordering::SeqCst);
    }
    fn send_control(&self, _: ControlPacket) -> Outcome<()> {
        Ok(())
    }
    fn cleanup(&self) -> Work<Outcome<bool>> {
        self.cleanup_calls.fetch_add(1, Ordering::SeqCst);
        self.cleanup_entered.notify_one();
        let allowed = self.allow_close.load(Ordering::SeqCst);
        Box::pin(async move { Ok(allowed) })
    }
}
struct TestFactory {
    driver: Arc<TestDriver>,
    opens: AtomicUsize,
    event_senders: Mutex<Vec<mpsc::Sender<DriverEvent>>>,
}
impl DriverFactory for TestFactory {
    fn fresh_lease_id(&self) -> String {
        format!("lease-{}", self.opens.load(Ordering::SeqCst))
    }
    fn open(&self, _: &LeaseBinding, _: &ClientConfiguration) -> Outcome<OpenedDriver> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let (sender, events) = event_channel();
        self.event_senders.lock().unwrap().push(sender);
        Ok(OpenedDriver {
            driver: self.driver.clone(),
            listener_path: "test-only-no-listener".into(),
            ticket: HandoffTicket([7; 32]),
            events,
        })
    }
    fn cleanup_failed_open(&self) -> Work<Outcome<bool>> {
        Box::pin(async { Ok(true) })
    }
}
fn fixture() -> (
    Arc<ProviderUnderlay>,
    Arc<TestFactory>,
    Arc<TestAuthority>,
    Caller,
    PrepareUnderlay,
) {
    let (valid, _) = watch::channel(false);
    let authority = Arc::new(TestAuthority {
        valid,
        hold_validation: AtomicBool::new(false),
        validation_entered: Arc::new(Notify::new()),
        validation_release: Arc::new(Notify::new()),
    });
    let factory = Arc::new(TestFactory {
        driver: Arc::new(TestDriver {
            revoked: AtomicBool::new(false),
            allow_close: AtomicBool::new(false),
            cleanup_calls: AtomicUsize::new(0),
            cleanup_entered: Notify::new(),
        }),
        opens: AtomicUsize::new(0),
        event_senders: Mutex::new(vec![]),
    });
    let owner = Arc::new(
        ProviderUnderlay::new(
            "provider-test".into(),
            3,
            "account-test".into(),
            1000,
            100,
            authority.clone(),
            factory.clone(),
        )
        .unwrap(),
    );
    let caller = Caller {
        os_uid: 1000,
        app_id: "vpn-test".into(),
    };
    let configuration = ClientConfiguration {
        network: centeral_sdk::vpn::ExitNetwork {
            mtu: 1280,
            ipv4: "10.44.0.2".parse().unwrap(),
            ipv6: None,
            dns: vec!["1.1.1.1".parse().unwrap()],
            dns_service: None,
        },
        access: centeral_sdk::vpn::ExitDestinationPolicy::InternetOnly,
        expires_at_unix_seconds: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600,
        dns_policy: centeral_sdk::vpn::ClientDnsPolicy::ExitOnly,
    };
    let digest = configuration.digest().unwrap();
    let intent = PrepareUnderlay {
        operation_id: centeral_sdk::protocol::SessionOperationId {
            namespace: "0123456789abcdef0123456789abcdef".into(),
            sequence: 1,
        },
        provider_instance_id: "provider-test".into(),
        provider_generation: 3,
        account_id: "account-test".into(),
        session_id: "session-test".into(),
        peer_id: "peer-test".into(),
        peer_account_id: "peer-account-test".into(),
        configuration,
        config_digest: digest,
        attach_timeout_secs: 120,
    };
    (owner, factory, authority, caller, intent)
}
async fn finish(owner: &ProviderUnderlay, factory: &TestFactory) {
    factory.driver.allow_close.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(3), owner.shutdown())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn lost_prepare_response_reuses_exact_owned_lease() {
    let (owner, factory, _authority, caller, intent) = fixture();
    let (reply, receive) = tokio::sync::oneshot::channel();
    drop(receive);
    let prepared = owner.prepare(caller.clone(), intent.clone()).await.unwrap();
    let _ = reply.send(prepared.clone());
    let recovered = owner.prepare(caller.clone(), intent.clone()).await.unwrap();
    assert_eq!(prepared, recovered);
    assert_eq!(factory.opens.load(Ordering::SeqCst), 1);
    let mut conflict = intent;
    conflict.peer_id = "different-peer".into();
    assert!(owner.prepare(caller, conflict).await.is_err());
    finish(&owner, &factory).await;
}

#[tokio::test]
async fn cancelled_shutdown_keeps_cleanup_pending_driver_and_join_handle() {
    let (owner, factory, _authority, caller, intent) = fixture();
    let prepared = owner.prepare(caller.clone(), intent).await.unwrap();
    owner.stop(&caller, &prepared.binding).unwrap();
    assert!(factory.driver.revoked.load(Ordering::SeqCst));
    assert_ne!(
        owner
            .get(&caller, &query_for(&prepared.binding))
            .unwrap()
            .unwrap()
            .phase,
        UnderlayPhase::Ready
    );
    tokio::time::timeout(
        Duration::from_secs(2),
        factory.driver.cleanup_entered.notified(),
    )
    .await
    .unwrap();
    let waiting_owner = owner.clone();
    let waiter = tokio::spawn(async move { waiting_owner.shutdown().await });
    let lease = owner
        .find(&caller, &query_for(&prepared.binding))
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if lease.join.try_lock().is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    waiter.abort();
    let _ = waiter.await;
    assert!(
        owner
            .get(&caller, &query_for(&prepared.binding))
            .unwrap()
            .unwrap()
            .cleanup_pending
    );
    assert!(factory.driver.cleanup_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        owner
            .bind(
                &caller,
                BindUnderlayHelper {
                    binding: prepared.binding.clone(),
                    retained_child_pid: 200
                }
            )
            .is_err()
    );
    finish(&owner, &factory).await;
    assert_eq!(
        owner
            .get(&caller, &query_for(&prepared.binding))
            .unwrap()
            .unwrap()
            .phase,
        UnderlayPhase::Closed
    );
}

#[tokio::test]
async fn original_authority_revocation_stops_retained_owner() {
    let (owner, factory, authority, caller, intent) = fixture();
    let prepared = owner.prepare(caller.clone(), intent).await.unwrap();
    authority.valid.send_replace(true);
    tokio::time::timeout(
        Duration::from_secs(2),
        factory.driver.cleanup_entered.notified(),
    )
    .await
    .unwrap();
    assert!(factory.driver.revoked.load(Ordering::SeqCst));
    assert!(
        owner
            .get(&caller, &query_for(&prepared.binding))
            .unwrap()
            .unwrap()
            .cleanup_pending
    );
    finish(&owner, &factory).await;
}

#[tokio::test]
async fn second_operation_cannot_take_over_cleanup_pending_runtime() {
    let (owner, factory, _authority, caller, intent) = fixture();
    let prepared = owner.prepare(caller.clone(), intent.clone()).await.unwrap();
    owner.stop(&caller, &prepared.binding).unwrap();
    let mut next = intent;
    next.operation_id.sequence += 1;
    assert!(owner.prepare(caller, next).await.is_err());
    assert_eq!(factory.opens.load(Ordering::SeqCst), 1);
    finish(&owner, &factory).await;
}

#[test]
fn wire_frames_bound_ticket_and_reject_trailing_bytes() {
    let ticket = HandoffTicket([137; 32]);
    assert!(!format!("{ticket:?}").contains("137"));
    let packet = ControlPacket::Rejected {
        code: RejectionCode::InvalidPeer,
    };
    let mut frame = encode_control(&packet).unwrap();
    assert_eq!(decode_control(&frame).unwrap(), packet);
    frame.push(0);
    assert!(decode_control(&frame).is_err());
    assert!(decode_control(b"CVUC\x01\x00\xff\xff").is_err());
}

#[tokio::test]
async fn retirement_of_hole_wins_against_delayed_prepare_and_lost_retire_reply() {
    let (owner, factory, authority, caller, intent) = fixture();
    authority.hold_validation.store(true, Ordering::SeqCst);
    let preparing_owner = owner.clone();
    let preparing_caller = caller.clone();
    let preparing_intent = intent.clone();
    let preparing = tokio::spawn(async move {
        preparing_owner
            .prepare(preparing_caller, preparing_intent)
            .await
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        authority.validation_entered.notified(),
    )
    .await
    .unwrap();
    let retirement = RetireUnderlayOperationsThrough {
        provider_instance_id: intent.provider_instance_id.clone(),
        provider_generation: intent.provider_generation,
        namespace: intent.operation_id.namespace.clone(),
        through: 1,
    };
    let (reply, receiver) = tokio::sync::oneshot::channel();
    drop(receiver);
    let _ = reply.send(
        owner
            .retire_operations(caller.clone(), retirement.clone())
            .await,
    );
    let query = UnderlayRetirementQuery {
        provider_instance_id: intent.provider_instance_id.clone(),
        provider_generation: intent.provider_generation,
        namespace: intent.operation_id.namespace.clone(),
    };
    assert_eq!(owner.retired_through(&caller, &query).unwrap(), 1);
    owner
        .retire_operations(caller.clone(), retirement)
        .await
        .unwrap();
    authority.validation_release.notify_one();
    assert!(preparing.await.unwrap().is_err());
    assert_eq!(factory.opens.load(Ordering::SeqCst), 0);
    finish(&owner, &factory).await;
}

#[tokio::test]
async fn explicit_retirement_allows_more_than_capacity_stop_cycles_without_id_reuse() {
    let (owner, factory, _authority, caller, original) = fixture();
    factory.driver.allow_close.store(true, Ordering::SeqCst);
    for sequence in 1..=70 {
        let mut intent = original.clone();
        intent.operation_id.sequence = sequence;
        intent.session_id = format!("session-{sequence}");
        let prepared = owner.prepare(caller.clone(), intent.clone()).await.unwrap();
        owner.stop(&caller, &prepared.binding).unwrap();
        let lease = owner
            .find(&caller, &query_for(&prepared.binding))
            .unwrap()
            .unwrap();
        let mut status = lease.status.subscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            while status.borrow_and_update().phase != UnderlayPhase::Closed {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        owner
            .retire_operations(
                caller.clone(),
                RetireUnderlayOperationsThrough {
                    provider_instance_id: intent.provider_instance_id.clone(),
                    provider_generation: intent.provider_generation,
                    namespace: intent.operation_id.namespace.clone(),
                    through: sequence,
                },
            )
            .await
            .unwrap();
        assert!(owner.prepare(caller.clone(), intent).await.is_err());
        assert!(
            owner
                .get(&caller, &query_for(&prepared.binding))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(factory.opens.load(Ordering::SeqCst), 70);
    finish(&owner, &factory).await;
}
