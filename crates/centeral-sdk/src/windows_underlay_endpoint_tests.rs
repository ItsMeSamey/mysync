use super::*;
use crate::{
    protocol::Envelope,
    underlay::{
        HandoffTicket, UnderlayPhase, WindowsActivationUnavailableReason, WindowsPipeName,
        WindowsProcessStamp,
        test_support::{binding, prepare, query, retirement, retirement_query},
    },
};
use std::time::Duration;
use tokio::net::TcpListener;

const APP: &str = "vpn-test";
const OTHER_APP: &str = "other-app";
const OTHER_NAMESPACE: &str = "fedcba9876543210fedcba9876543210";

fn stamp() -> WindowsProcessStamp {
    WindowsProcessStamp {
        pid: 40,
        creation_filetime: 150,
        user_sid: vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0],
    }
}

fn helper() -> WindowsBindUnderlayHelper {
    WindowsBindUnderlayHelper {
        binding: binding(),
        child: stamp(),
    }
}

fn status(phase: UnderlayPhase) -> UnderlayStatus {
    UnderlayStatus {
        binding: binding(),
        phase,
        coverage_revision: 0,
        helper_bound: false,
        cleanup_pending: phase == UnderlayPhase::CleanupPending,
        diagnostics: vec![],
    }
}

fn wrap(reply: WindowsUnderlayResponse) -> Response {
    Response::WindowsUnderlay(reply)
}

async fn fixture() -> (TcpListener, Client) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let client = Client::from_pinned_endpoint(
        APP,
        Endpoint {
            port: listener.local_addr().unwrap().port(),
            token: "de".repeat(32),
        },
    )
    .unwrap();
    (listener, client)
}

async fn serve(
    listener: TcpListener,
    script: Vec<(WindowsUnderlayRequest, WindowsUnderlayResponse)>,
) {
    for (expected, reply) in script {
        let (mut stream, _) = listener.accept().await.unwrap();
        let envelope: Envelope = crate::framing::read_json(&mut stream).await.unwrap();
        assert_eq!(envelope.app_id, APP);
        assert_eq!(envelope.token, "de".repeat(32));
        assert_eq!(
            envelope.request,
            Request::WindowsUnderlay { request: expected }
        );
        crate::framing::write_json(&mut stream, &wrap(reply))
            .await
            .unwrap();
    }
}

fn reply_rejected<T>(result: Result<T>) {
    assert!(matches!(result, Err(Error::Protocol(message))
        if message == "Windows underlay response does not match the request"));
}

#[tokio::test]
async fn pinned_windows_preparation_and_bind_correlate_original_immutable_receipts() {
    use WindowsUnderlayRequest as Op;
    use WindowsUnderlayResponse as Reply;
    let (listener, client) = fixture().await;
    let identity = WindowsUnderlayProviderIdentity {
        provider_instance_id: binding().provider_instance_id,
        provider_generation: binding().provider_generation,
        account_id: binding().account_id,
        process: stamp(),
    };
    let mut malformed_identity = identity.clone();
    malformed_identity.process.creation_filetime = 0;
    let prepared = WindowsPreparedUnderlay {
        binding: binding(),
        ticket: HandoffTicket([19; 32]),
        attach_timeout_secs: prepare().attach_timeout_secs,
    };
    let mut other_operation = prepared.clone();
    other_operation.binding.operation_id.sequence += 1;
    let mut wrong_timeout = prepared.clone();
    wrong_timeout.attach_timeout_secs -= 1;
    let mut zero_ticket = prepared.clone();
    zero_ticket.ticket = HandoffTicket([0; 32]);
    let bound = WindowsBoundUnderlayHelper {
        child: stamp(),
        pipe: WindowsPipeName { nonce: [22; 32] },
        status: status(UnderlayPhase::WaitingForHelper),
    };
    let mut switched_child = bound.clone();
    // A reused PID alone cannot correlate a Bind reply.
    switched_child.child.creation_filetime += 1;
    let mut switched_binding = bound.clone();
    switched_binding.status.binding.underlay_epoch += 1;
    let mut zero_pipe = bound.clone();
    zero_pipe.pipe.nonce = [0; 32];
    let mut script = vec![
        (Op::Identity, Reply::Identity(malformed_identity)),
        (Op::Identity, Reply::Identity(identity.clone())),
    ];
    script.extend(
        [
            other_operation,
            wrong_timeout,
            zero_ticket,
            prepared.clone(),
            prepared.clone(),
        ]
        .into_iter()
        .map(|reply| (Op::Prepare { intent: prepare() }, Reply::Prepared(reply))),
    );
    script.extend(
        [
            switched_child,
            switched_binding,
            zero_pipe,
            bound.clone(),
            bound.clone(),
        ]
        .into_iter()
        .map(|reply| (Op::Bind { helper: helper() }, Reply::Bound(reply))),
    );
    let caller = async {
        reply_rejected(client.windows_underlay_provider_identity().await);
        assert_eq!(
            client.windows_underlay_provider_identity().await.unwrap(),
            identity
        );
        for _ in 0..3 {
            reply_rejected(client.prepare_windows_underlay(prepare()).await);
        }
        let first = client.prepare_windows_underlay(prepare()).await.unwrap();
        assert_eq!(first, prepared);
        assert_eq!(
            client.prepare_windows_underlay(prepare()).await.unwrap(),
            first
        );
        for _ in 0..3 {
            reply_rejected(client.bind_windows_underlay_helper(helper()).await);
        }
        let first = client.bind_windows_underlay_helper(helper()).await.unwrap();
        assert_eq!(first, bound);
        assert_eq!(
            client.bind_windows_underlay_helper(helper()).await.unwrap(),
            first
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve(listener, script), caller)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn pinned_windows_get_stop_retire_and_watermark_keep_original_scope() {
    use WindowsUnderlayRequest as Op;
    use WindowsUnderlayResponse as Reply;
    let (listener, client) = fixture().await;
    let absent = |owner: &str, query| Reply::Status {
        owner_app_id: owner.into(),
        query,
        status: None,
    };
    let snapshot = |status| Reply::Status {
        owner_app_id: APP.into(),
        query: query(),
        status: Some(status),
    };
    let retire_reply = |owner: &str, retirement| Reply::Retired {
        owner_app_id: owner.into(),
        retirement,
    };
    let watermark = |owner: &str, query, through| Reply::RetiredThrough {
        owner_app_id: owner.into(),
        query,
        through,
    };
    let mut foreign_query = query();
    foreign_query.provider_generation += 1;
    let correct = status(UnderlayPhase::CleanupPending);
    let mut wrong_snapshot = correct.clone();
    wrong_snapshot.binding.operation_id.sequence += 1;
    let closed = status(UnderlayPhase::Closed);
    let mut other_lease = closed.clone();
    other_lease.binding.lease_id = "replacement-lease".into();
    let mut wrong_prefix = retirement();
    wrong_prefix.namespace = OTHER_NAMESPACE.into();
    let mut wrong_through = retirement();
    wrong_through.through += 1;
    let mut other_watermark = retirement_query();
    other_watermark.namespace = OTHER_NAMESPACE.into();
    let higher_watermark = retirement().through + 13;
    let mut script = Vec::new();
    script.extend(
        [
            absent(APP, foreign_query),
            absent(OTHER_APP, query()),
            snapshot(wrong_snapshot),
            absent(APP, query()),
            snapshot(correct.clone()),
        ]
        .into_iter()
        .map(|reply| (Op::Get { query: query() }, reply)),
    );
    script.extend(
        [
            Reply::Stopped(other_lease),
            snapshot(closed.clone()),
            Reply::Stopped(correct.clone()),
            Reply::Stopped(closed.clone()),
        ]
        .into_iter()
        .map(|reply| (Op::Stop { binding: binding() }, reply)),
    );
    script.extend(
        [
            retire_reply(APP, wrong_prefix),
            retire_reply(APP, wrong_through),
            retire_reply(OTHER_APP, retirement()),
            retire_reply(APP, retirement()),
            retire_reply(APP, retirement()),
        ]
        .into_iter()
        .map(|reply| {
            (
                Op::Retire {
                    retirement: retirement(),
                },
                reply,
            )
        }),
    );
    script.extend(
        [
            watermark(APP, other_watermark, 0),
            watermark(OTHER_APP, retirement_query(), 0),
            watermark(APP, retirement_query(), 0),
            watermark(APP, retirement_query(), higher_watermark),
        ]
        .into_iter()
        .map(|reply| {
            (
                Op::RetiredThrough {
                    query: retirement_query(),
                },
                reply,
            )
        }),
    );
    let caller = async {
        for _ in 0..3 {
            reply_rejected(client.windows_underlay_status(query()).await);
        }
        assert_eq!(client.windows_underlay_status(query()).await.unwrap(), None);
        assert_eq!(
            client.windows_underlay_status(query()).await.unwrap(),
            Some(correct.clone())
        );
        for _ in 0..2 {
            reply_rejected(client.stop_windows_underlay(binding()).await);
        }
        assert_eq!(
            client.stop_windows_underlay(binding()).await.unwrap(),
            correct
        );
        assert_eq!(
            client.stop_windows_underlay(binding()).await.unwrap(),
            closed
        );
        for _ in 0..3 {
            reply_rejected(
                client
                    .retire_windows_underlay_operations_through(retirement())
                    .await,
            );
        }
        for _ in 0..2 {
            client
                .retire_windows_underlay_operations_through(retirement())
                .await
                .unwrap();
        }
        for _ in 0..2 {
            reply_rejected(
                client
                    .windows_underlay_retired_through(retirement_query())
                    .await,
            );
        }
        assert_eq!(
            client
                .windows_underlay_retired_through(retirement_query())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            client
                .windows_underlay_retired_through(retirement_query())
                .await
                .unwrap(),
            higher_watermark
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve(listener, script), caller)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn windows_bind_and_stop_reject_foreign_owner_before_connect() {
    let (listener, client) = fixture().await;
    let mut foreign = helper();
    foreign.binding.owner_app_id = OTHER_APP.into();
    assert!(
        matches!(client.bind_windows_underlay_helper(foreign.clone()).await, Err(Error::Protocol(message))
        if message == "invalid Windows helper binding")
    );
    assert!(
        matches!(client.stop_windows_underlay(foreign.binding).await, Err(Error::Protocol(message))
        if message == "invalid Windows underlay binding")
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn activation_review_accepts_only_exact_pinned_negotiation() {
    use WindowsUnderlayRequest as Op;
    use WindowsUnderlayResponse as Reply;
    let (listener, client) = fixture().await;
    let intent = prepare();
    let reply = |app: &str, echoed: PrepareUnderlay| Reply::ActivationUnavailable {
        owner_app_id: app.to_owned(),
        intent: echoed,
        reason: WindowsActivationUnavailableReason::DnsPolicyUnavailable,
    };
    let mut replaced = intent.clone();
    replaced.configuration.expires_at_unix_seconds += 1;
    replaced.config_digest = replaced.configuration.digest().unwrap();
    let mut generation = intent.clone();
    generation.provider_generation += 1;
    let script = [
        reply(OTHER_APP, intent.clone()),
        reply(APP, generation),
        reply(APP, replaced),
        Reply::ActivationCanAttempt {
            owner_app_id: OTHER_APP.into(),
            intent: intent.clone(),
        },
        reply(APP, intent.clone()),
        Reply::ActivationCanAttempt {
            owner_app_id: APP.into(),
            intent: intent.clone(),
        },
    ]
    .into_iter()
    .map(|response| {
        (
            Op::ReviewActivation {
                intent: intent.clone(),
            },
            response,
        )
    })
    .collect();
    let provider = serve(listener, script);
    let caller = async {
        for _ in 0..4 {
            reply_rejected(client.review_windows_activation(intent.clone()).await);
        }
        assert_eq!(
            client
                .review_windows_activation(intent.clone())
                .await
                .unwrap(),
            WindowsActivationReview::Unavailable(
                WindowsActivationUnavailableReason::DnsPolicyUnavailable
            )
        );
        assert_eq!(
            client.review_windows_activation(intent).await.unwrap(),
            WindowsActivationReview::CanAttempt
        );
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(provider, caller);
    })
    .await
    .unwrap();
}
