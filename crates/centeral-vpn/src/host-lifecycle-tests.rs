//! Current HelperHostController lifecycle tests. Synthetic tasks only: no Provider or helper starts.
use super::*;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;

const LIMIT: Duration = Duration::from_secs(5);

fn fixture(
    task: JoinHandle<Result<()>>,
) -> (
    HelperHostController,
    mpsc::Receiver<Command>,
    watch::Receiver<bool>,
    watch::Sender<HostState>,
) {
    let (commands, receiver) = mpsc::channel(1);
    let (shutdown, stopped) = watch::channel(false);
    let (published, state) = watch::channel(HostState {
        phase: HostPhase::Listening,
        pending: vec![],
        last_outcome: None,
    });
    let controls = HostControls {
        commands,
        shutdown,
        state,
        active: Arc::new(Mutex::new(None)),
    };
    (
        HelperHostController {
            controls,
            task: Some(task),
            completion: None,
        },
        receiver,
        stopped,
        published,
    )
}

// Poll the real shutdown method once, then drop only its waiting future. The
// synthetic task's unreleased oneshot guarantees Pending without timer races.
async fn cancel_pending_shutdown(controller: &mut HelperHostController) {
    let mut waiting = pin!(controller.shutdown());
    poll_fn(|cx| {
        assert!(waiting.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn cancelled_shutdown_preserves_original_join_and_live_retry_controls() {
    let (helper_stop, mut helper_stopped) = watch::channel(false);
    let (retry, mut retries) = mpsc::channel(1);
    let (_progress, progress) = watch::channel(HelperExitPhase::CleanupPending {
        session_confirmed: false,
        helper_confirmed: true,
        audit_confirmed: false,
    });
    let helper = HelperExitControl::host_lifecycle_fixture(helper_stop, retry, progress);
    let (retried, retry_seen) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let task = tokio::spawn(async move {
        while !*helper_stopped.borrow() {
            helper_stopped
                .changed()
                .await
                .map_err(|_| "lost synthetic stop owner")?;
        }
        retries.recv().await.ok_or("lost original retry owner")?;
        retried.send(()).map_err(|_| "lost retry observation")?;
        released.await.map_err(|_| "lost completion owner")?;
        Ok(())
    });
    let original_task = task.id();
    let (mut controller, _commands, stopped, published) = fixture(task);
    let controls = controller.controls();
    *controls.active.lock().unwrap() = Some(ActiveControl {
        session_id: "original-synthetic-session".into(),
        control: helper,
    });

    cancel_pending_shutdown(&mut controller).await;
    assert!(
        *stopped.borrow(),
        "shutdown must signal before its join can wait"
    );
    assert_eq!(controller.task.as_ref().unwrap().id(), original_task);
    assert!(controller.completion.is_none());
    assert!(!controller.is_quiescent());
    controls
        .retry_cleanup()
        .expect("the original helper retry remains reachable");
    tokio::time::timeout(LIMIT, retry_seen)
        .await
        .unwrap()
        .unwrap();

    // A published phase is not proof that the actual controller task joined.
    published.send_modify(|state| state.phase = HostPhase::Stopped);
    assert!(!controller.is_quiescent());
    assert_eq!(controller.task.as_ref().unwrap().id(), original_task);
    release.send(()).unwrap();
    tokio::time::timeout(LIMIT, controller.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(controller.task.is_none());
    assert!(controller.is_quiescent());
    assert!(controller.shutdown_error().is_none());
    assert_eq!(controller.shutdown().await, Ok(()));
    // The synthetic actor does not perform production active-slot retirement;
    // retire only its now-joined synthetic control before dropping the fixture.
    *controls.active.lock().unwrap() = None;
    assert!(
        controls.retry_cleanup().is_err(),
        "no replacement retry owner is invented"
    );
}

#[tokio::test]
async fn joined_cleanup_failure_stays_nonquiescent_and_cannot_be_retried_without_owner() {
    let (release, released) = oneshot::channel();
    let task = tokio::spawn(async move {
        released.await.map_err(|_| "lost completion owner")?;
        Err("exact original session cleanup is unconfirmed".to_owned())
    });
    let (mut controller, _commands, stopped, _published) = fixture(task);
    let controls = controller.controls();
    cancel_pending_shutdown(&mut controller).await;
    assert!(*stopped.borrow());
    release.send(()).unwrap();
    let first = tokio::time::timeout(LIMIT, controller.shutdown())
        .await
        .unwrap();
    assert_eq!(
        first,
        Err("exact original session cleanup is unconfirmed".into())
    );
    assert!(
        controller.task.is_none(),
        "the failed worker still must be joined"
    );
    assert!(
        !controller.is_quiescent(),
        "joined failure is retained cleanup debt"
    );
    assert_eq!(
        controller.shutdown_error(),
        Some("exact original session cleanup is unconfirmed")
    );
    assert!(controls.retry_cleanup().is_err());
    assert_eq!(controller.shutdown().await, first);
    assert!(!controller.is_quiescent());
}

#[tokio::test]
async fn panicked_worker_join_is_cached_instead_of_repolled_or_reported_closed() {
    let task = tokio::spawn(async {
        panic!("synthetic host worker panic");
        #[allow(unreachable_code)]
        Ok(())
    });
    let (mut controller, _commands, _stopped, _published) = fixture(task);
    let first = tokio::time::timeout(LIMIT, controller.shutdown())
        .await
        .unwrap();
    assert_eq!(first, Err("VPN host actor did not close normally".into()));
    assert!(controller.task.is_none());
    assert!(!controller.is_quiescent());
    assert_eq!(
        controller.shutdown().await,
        first,
        "do not repoll a consumed JoinHandle"
    );
    assert_eq!(
        controller.shutdown_error(),
        Some("VPN host actor did not close normally")
    );
}

struct AuditFixture {
    root: PathBuf,
    approval: PathBuf,
}
impl AuditFixture {
    fn create() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "centeral-host-lifecycle-{}-{}-{}",
            std::process::id(),
            unique,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let approval = root.join("0123456789abcdef0123456789abcdef");
        if let Err(error) = std::fs::DirBuilder::new().mode(0o700).create(&approval) {
            std::fs::remove_dir(&root).unwrap();
            panic!("create isolated approval fixture: {error}");
        }
        Self { root, approval }
    }
}
impl Drop for AuditFixture {
    fn drop(&mut self) {
        // These are the two empty directories this fixture created. Never recurse
        // into a saved profile or remove an unexpected entry.
        let _ = std::fs::remove_dir(&self.approval);
        let _ = std::fs::remove_dir(&self.root);
    }
}

#[tokio::test]
async fn actual_unresolved_audit_result_blocks_retirement_and_preserves_receipts() {
    let audit = AuditFixture::create();
    let reason = unresolved(&audit.root)
        .unwrap()
        .expect("an approval without receipt remains debt");
    assert!(audit.approval.is_dir());
    assert_eq!(std::fs::read_dir(&audit.approval).unwrap().count(), 0);
    let expected = reason.clone();
    // Model the actor's terminal boundary with the actual audit predicate result;
    // do not instantiate a Provider or claim this is the full actor loop.
    let task = tokio::spawn(async move { Err(reason) });
    let (mut controller, _commands, _stopped, _published) = fixture(task);
    assert_eq!(
        tokio::time::timeout(LIMIT, controller.shutdown())
            .await
            .unwrap(),
        Err(expected.clone())
    );
    assert!(!controller.is_quiescent());
    assert_eq!(controller.shutdown_error(), Some(expected.as_str()));
    assert_eq!(unresolved(&audit.root).unwrap(), Some(expected));
    assert!(
        audit.approval.is_dir(),
        "controller shutdown cannot erase unresolved audit history"
    );
}

#[test]
fn availability_is_only_listening_and_never_approval_cleanup_or_stopped() {
    assert!(accepting_requests(&HostPhase::Listening, false, false));
    assert!(!accepting_requests(&HostPhase::Listening, true, false));
    assert!(!accepting_requests(&HostPhase::Listening, false, true));
    assert!(!accepting_requests(&HostPhase::Stopped, false, false));
    assert!(!accepting_requests(
        &HostPhase::Blocked("cleanup remains".into()),
        false,
        false
    ));
    assert!(!accepting_requests(
        &HostPhase::Session(HelperExitPhase::CleanupPending {
            session_confirmed: false,
            helper_confirmed: true,
            audit_confirmed: false,
        }),
        false,
        false
    ));
}

#[test]
fn explicit_host_family_survives_normal_open_offer_and_client_route_plan() {
    // Constructor/serialization/plan only. No Provider, socket, helper or native network starts.
    use crate::protocol::{Access, Ipv6Lease, LeaseId, NetworkOffer, OpenRequest};
    use crate::route_plan::{
        AllocatedPolicyIdentity, ClientRoutePlan, DisconnectIntent, Family, RouteOperation,
    };
    let client = Arc::new(
        Client::from_pinned_endpoint(
            "owned.network",
            centeral_sdk::Endpoint {
                port: 1,
                token: "00".repeat(32),
            },
        )
        .unwrap(),
    );
    let peer = SessionPeerRecord {
        session_id: "owned-family-test".into(),
        account_public_key: "ab".repeat(32),
        device_id: "cd".repeat(32),
        initiated_by_local: false,
    };
    let session = SessionRecord {
        id: peer.session_id.clone(),
        owner_app: "owned.network".into(),
        target: centeral_sdk::protocol::Target::Account {
            public_key: peer.account_public_key.clone(),
        },
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Requested,
        metadata: BTreeMap::new(),
        created_at: 1,
    };
    let grant = ExitNodeGrant {
        grant_id: "owned-family-grant".into(),
        account_public_key: peer.account_public_key.clone(),
        device_id: peer.device_id.clone(),
        expires_at_unix_seconds: u64::MAX,
        destination_policy: ExitDestinationPolicy::InternetOnly,
        dns_service: None,
    };
    let mut configuration = HostConfiguration {
        audit_directory: PathBuf::from("unused-owned-test"),
        mtu: 1280,
        dns: vec!["1.1.1.1".parse().unwrap()],
        enable_ipv6: false,
        dns_service: None,
    };
    let request4 = configuration.helper_request(
        Arc::clone(&client),
        "original-account".into(),
        session.clone(),
        peer.clone(),
        grant.clone(),
        configuration.audit_directory.clone(),
    );
    let open4 = request4.local_open([7; 16], Access::InternetOnly, 600);
    let encoded4 = serde_json::to_value(&open4).unwrap();
    assert!(encoded4.get("ipv6").is_none());
    assert_eq!(
        encoded4,
        serde_json::json!({"request_nonce":vec![7;16],"access":"internet_only",
        "mtu":1280,"lifetime_seconds":600,"dns":["1.1.1.1"]})
    );
    let decoded4: OpenRequest = serde_json::from_value(encoded4).unwrap();
    assert!(!decoded4.ipv6);
    configuration.enable_ipv6 = true;
    configuration
        .dns
        .push("2606:4700:4700::1111".parse().unwrap());
    let request6 = configuration.helper_request(
        client,
        "original-account".into(),
        session,
        peer,
        grant,
        configuration.audit_directory.clone(),
    );
    let open = request6.local_open([8; 16], Access::InternetOnly, 600);
    open.validate(Access::InternetOnly, 600).unwrap();
    let pair = Ipv6Lease {
        host: "fd12::1".parse().unwrap(),
        client: "fd12::2".parse().unwrap(),
    };
    let mut offer = NetworkOffer {
        request_nonce: open.request_nonce,
        lease_id: LeaseId([3; 16]),
        invoking_uid: 1000,
        host: "100.90.0.1".parse().unwrap(),
        client: "100.90.0.2".parse().unwrap(),
        ipv6: Some(pair),
        mtu: open.mtu,
        dns: open.dns.clone(),
        dns_service: None,
        access: open.access,
        lifetime_seconds: 600,
    };
    offer.validate(&open, 1000).unwrap();
    let plan = ClientRoutePlan::new(
        &offer.exit_network(),
        AllocatedPolicyIdentity {
            table: 50000,
            rule_priority: 10000,
            transport_mark: 50000,
        },
        17,
    )
    .unwrap();
    for family in [Family::Ipv4, Family::Ipv6] {
        assert!(plan.install.iter().any(|op| matches!(op, RouteOperation::AddInterfaceDefault {family: actual, ..} if *actual == family)));
        assert!(plan.disconnect_operations(DisconnectIntent::TransportLost).iter().any(|op|
            matches!(op, RouteOperation::RemoveExactInterfaceDefault {family: actual, ..} if *actual == family)));
    }
    offer.ipv6 = None;
    assert!(
        offer.validate(&open, 1000).is_err(),
        "explicit IPv6 must not silently downgrade"
    );
    offer.request_nonce = open4.request_nonce;
    offer.dns = open4.dns.clone();
    offer.ipv6 = Some(pair);
    assert!(
        offer.validate(&open4, 1000).is_err(),
        "default caller must not receive unsolicited IPv6"
    );
    offer.ipv6 = None;
    offer.validate(&open4, 1000).unwrap();
    assert!(serde_json::to_value(&offer).unwrap().get("ipv6").is_none());
}
