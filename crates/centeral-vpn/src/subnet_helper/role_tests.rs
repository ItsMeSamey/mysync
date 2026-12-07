//! Pure bootstrap comparisons and owned subprocess lifecycle fixtures; no helper, consent or privileged operation.
use super::super::spec::{FAMILY, Fields, MTU};
use super::*;
use centeral_sdk::subnet::Ipv4Prefix;

fn fields(role: Role) -> Fields {
    Fields {
        family: FAMILY.into(),
        allocation: [1; 16],
        role,
        account: [2; 32],
        local_device: [3; 32],
        remote_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-session".into(),
        generation: 1,
        local_address: if role == Role::Consumer {
            "100.64.1.1"
        } else {
            "100.64.1.2"
        }
        .parse()
        .unwrap(),
        consumer_address: "100.64.1.1".parse().unwrap(),
        prefix: Ipv4Prefix::new("192.168.40.0".parse().unwrap(), 24).unwrap(),
        mtu: MTU,
        grant_revision: 2,
        publication_revision: 3,
        expires_at_ms: 10_000,
        underlays: vec!["192.0.2.1".parse().unwrap()],
    }
}
#[test]
fn fixed_subnet_roles_reject_endpoint_exit_recovery_and_extra_arguments() {
    for role in [Role::Consumer, Role::Router] {
        assert_eq!(parse_argument(argument(role)).unwrap(), role);
    }
    assert_ne!(CONSUMER_ARGUMENT, ROUTER_ARGUMENT);
    for value in [
        "--device-mesh-stdio-v1",
        "--internet-only-stdio-v1",
        "--private-networks-stdio-v1",
        "--recover-exit-stdio-v1",
        "--device-subnet-consumer-stdio-v1 --router",
        "",
    ] {
        assert!(parse_argument(value).is_err());
    }
}
#[test]
fn original_bootstrap_requires_exact_verified_pid_and_selected_role() {
    for role in [Role::Consumer, Role::Router] {
        let frame = Frame::Open {
            provider_pid: 123,
            fields: fields(role),
        };
        assert_eq!(
            check_bootstrap(frame.clone(), 123, role)
                .unwrap()
                .fields()
                .role,
            role
        );
        assert!(check_bootstrap(frame.clone(), 124, role).is_err());
        assert!(check_bootstrap(frame.clone(), 0, role).is_err());
        let other = if role == Role::Consumer {
            Role::Router
        } else {
            Role::Consumer
        };
        assert!(check_bootstrap(frame, 123, other).is_err());
    }
}
#[test]
fn bootstrap_never_accepts_receipt_or_unbound_configuration_as_open() {
    assert!(check_bootstrap(Frame::Started { provider_pid: 123 }, 123, Role::Consumer).is_err());
    let mut wrong = fields(Role::Consumer);
    wrong.generation = 0;
    assert!(
        check_bootstrap(
            Frame::Open {
                provider_pid: 123,
                fields: wrong
            },
            123,
            Role::Consumer
        )
        .is_err()
    );
    let mut wrong = fields(Role::Router);
    wrong.prefix = Ipv4Prefix::new("0.0.0.0".parse().unwrap(), 0).unwrap();
    assert!(
        check_bootstrap(
            Frame::Open {
                provider_pid: 123,
                fields: wrong
            },
            123,
            Role::Router
        )
        .is_err()
    );
}

// The current test binary blocks on its owned control pipe; no helper/polkit/OS route is used.
#[test]
#[ignore = "owned subprocess fixture, launched only by the two lifecycle tests"]
fn original_child_wait_fixture() {
    if std::env::var("CENTERAL_SUBNET_TEST_CHILD").as_deref() != Ok("owned-control-pipe") {
        return;
    }
    use std::io::Read;
    let _ = std::io::stdin().read(&mut [0u8; 1]);
}
struct OwnedFixture {
    owner: OriginalChild,
    release: Option<std::process::ChildStdin>,
    peer: Option<std::os::unix::net::UnixStream>,
}
impl OwnedFixture {
    fn new() -> Self {
        use std::process::{Command, Stdio};
        let spec = Spec::new(fields(Role::Consumer)).unwrap();
        let (provider, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut process = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "subnet_helper::role::tests::original_child_wait_fixture",
                "--ignored",
            ])
            .env("CENTERAL_SUBNET_TEST_CHILD", "owned-control-pipe")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let release = process.stdin.take();
        let child = crate::helper_launcher::owned_subnet_test_child(process, provider);
        // No await/assertion between successful spawn and retained fixture ownership.
        let mut fixture = Self {
            owner: OriginalChild {
                child,
                spec,
                channel: None,
                transport_taken: false,
                stopping: false,
                exited: false,
                channel_read_closed: false,
                outgoing_close_attempted: false,
            },
            release,
            peer: Some(peer),
        };
        assert!(fixture.release.is_some());
        fixture.owner.open_original_channel().unwrap();
        fixture
    }
}
impl Drop for OwnedFixture {
    fn drop(&mut self) {
        // Assertion/cancellation paths first release the exact child pipe, then actually join.
        // No signal, replacement process or successful native-cleanup claim is involved.
        self.release.take();
        self.peer.take();
        let _ = self.owner.child.join_subnet_test_child();
    }
}
#[tokio::test]
async fn eof_with_pending_original_child_retires_read_branch_and_waits_without_spinning() {
    use std::time::Duration;
    let mut fixture = OwnedFixture::new();
    fixture.peer.take();
    let first = fixture
        .owner
        .progress_or_wait(Instant::now() + Duration::from_secs(1))
        .await
        .unwrap();
    assert!(matches!(
        first,
        OwnerProgress::Channel(super::super::frontend::Progress::ReadClosed)
    ));
    assert!(fixture.owner.channel_read_closed);
    // Cancel a pending original wait: the same child/reader/unknown state remain owned.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(5),
            fixture
                .owner
                .progress_or_wait(Instant::now() + Duration::from_secs(1))
        )
        .await
        .is_err()
    );
    assert!(!fixture.owner.actual_child_exit_observed());
    let pending = tokio::time::timeout(
        Duration::from_secs(1),
        fixture
            .owner
            .progress_or_wait(Instant::now() + Duration::from_millis(30)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        pending,
        OwnerProgress::Child(ChildCompletion::Pending { .. })
    ));
    fixture.release.take();
    let closed = fixture
        .owner
        .progress_or_wait(Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert!(
        matches!(closed, OwnerProgress::Child(ChildCompletion::Exited(status)) if status.success())
    );
    assert!(matches!(
        fixture
            .owner
            .progress_or_wait(Instant::now())
            .await
            .unwrap(),
        OwnerProgress::OriginalIoRetired
    ));
    assert!(fixture.owner.channel.is_some());
}
#[tokio::test]
async fn exited_original_child_with_unclosed_reader_returns_pending_at_drain_deadline() {
    use std::time::Duration;
    let mut fixture = OwnedFixture::new();
    fixture.release.take();
    let exited = fixture
        .owner
        .wait_original(Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
    assert!(matches!(exited, ChildCompletion::Exited(status) if status.success()));
    // The fixture deliberately retains the peer half independently of its ordinary child.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(5),
            fixture
                .owner
                .progress_or_wait(Instant::now() + Duration::from_secs(1))
        )
        .await
        .is_err()
    );
    let pending = tokio::time::timeout(
        Duration::from_secs(1),
        fixture
            .owner
            .progress_or_wait(Instant::now() + Duration::from_millis(20)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(pending, OwnerProgress::DrainPending));
    assert!(fixture.owner.channel.is_some());
    assert!(!fixture.owner.channel_read_closed);
    fixture.peer.take();
    assert!(matches!(
        fixture
            .owner
            .progress_or_wait(Instant::now() + Duration::from_secs(1))
            .await
            .unwrap(),
        OwnerProgress::Channel(super::super::frontend::Progress::ReadClosed)
    ));
    assert!(matches!(
        fixture
            .owner
            .progress_or_wait(Instant::now() + Duration::from_secs(1))
            .await
            .unwrap(),
        OwnerProgress::OriginalIoRetired
    ));
}
