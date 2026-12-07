//! Queued command/reply ownership tests. No actor, socket or peer is started.
use super::*;
use std::future::{Future, poll_fn};
use std::task::Poll;

fn channel_handle() -> (DhtHandle, mpsc::UnboundedReceiver<DhtCommand>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (inbound_reply_tx, _inbound_reply_rx) = mpsc::channel(1);
    (
        DhtHandle {
            #[cfg(windows)]
            originals: crate::io::DhtOriginalPair::empty(),
            cmd_tx,
            inbound_reply_tx,
            wire: crate::io::WireCounters::default(),
            table: Arc::new(Mutex::new(RoutingTable::new([31; 32]))),
            max_ping_delay: Duration::from_secs(1),
        },
        cmd_rx,
    )
}

#[tokio::test]
async fn handshake_completion_distinguishes_no_dispatch_observed_reply_and_reply_loss() {
    let (handle, receiver) = channel_handle();
    drop(receiver);
    let not_sent = handle
        .request_handshake_settled(UserRequestParams::default(), "127.0.0.1", 1, None)
        .await;
    assert!(not_sent.settled);
    assert!(!not_sent.followup_allowed);
    assert!(matches!(not_sent.response, Err(DhtError::ChannelClosed)));

    for lose_reply in [false, true] {
        let (handle, mut receiver) = channel_handle();
        let mut request = Box::pin(handle.request_handshake_settled(
            UserRequestParams::default(),
            "127.0.0.1",
            1,
            None,
        ));
        assert!(poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx).is_pending())).await);
        let DhtCommand::Request { reply_tx, .. } =
            receiver.try_recv().expect("actual queued command")
        else {
            panic!("wrong command");
        };
        if lose_reply {
            drop(reply_tx);
        } else {
            assert!(
                reply_tx
                    .send(Err(DhtError::RequestFailed(
                        "owned terminal timeout".into()
                    )))
                    .is_ok()
            );
        }
        let completion = request.await;
        assert_eq!(completion.settled, !lose_reply);
        assert_eq!(completion.followup_allowed, !lose_reply);
        if lose_reply {
            assert!(matches!(completion.response, Err(DhtError::ChannelClosed)));
        } else {
            assert!(matches!(
                completion.response,
                Err(DhtError::RequestFailed(_))
            ));
        }
    }
}

#[tokio::test]
async fn closed_route_subscription_waits_for_actual_actor_reply_without_losing_original_error() {
    for suspended in [false, true] {
        let (handle, _commands) = channel_handle();
        let (reply, receiver) = oneshot::channel();
        let (datagrams, subscription) = mpsc::channel(1);
        drop(datagrams);
        let mut completion =
            Box::pin(handle.wait_handshake_completion(receiver, Some(subscription)));
        assert!(
            poll_fn(|cx| Poll::Ready(completion.as_mut().poll(cx).is_pending())).await,
            "closed datagram subscription is not an actor completion"
        );
        let terminal = if suspended {
            DhtError::Suspended
        } else {
            DhtError::RequestFailed("owned terminal timeout".into())
        };
        assert!(
            reply.send(Err(terminal)).is_ok(),
            "same actor reply receiver remains owned"
        );
        let completion = completion.await;
        assert!(completion.settled);
        assert_eq!(completion.followup_allowed, !suspended);
        assert!(
            matches!(completion.response, Err(DhtError::RequestFailed(message)) if message == "route socket closed")
        );
    }
}

#[tokio::test]
async fn closed_route_subscription_and_lost_actor_reply_are_not_settled() {
    let (handle, _commands) = channel_handle();
    let (reply, receiver) = oneshot::channel();
    let (datagrams, subscription) = mpsc::channel(1);
    drop(datagrams);
    let mut completion = Box::pin(handle.wait_handshake_completion(receiver, Some(subscription)));
    assert!(poll_fn(|cx| Poll::Ready(completion.as_mut().poll(cx).is_pending())).await);
    drop(reply);
    let completion = completion.await;
    assert!(!completion.settled);
    assert!(!completion.followup_allowed);
    assert!(
        matches!(completion.response, Err(DhtError::RequestFailed(message)) if message == "route socket closed")
    );
}
