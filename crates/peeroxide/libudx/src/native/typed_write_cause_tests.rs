//! Actual AsyncWrite error paths; no socket or processor is started.
use super::*;
use std::future::poll_fn;

fn assert_closed_cause(error: io::Error) {
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(error.to_string(), crate::UdxError::StreamClosed.to_string());
    assert!(matches!(
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<crate::UdxError>()),
        Some(crate::UdxError::StreamClosed)
    ));
}

#[tokio::test]
async fn async_write_preserves_closed_transport_cause_without_changing_kind_or_display() {
    let runtime = crate::UdxRuntime::new().expect("owned unbound runtime");
    let mut stream = runtime
        .create_stream(81)
        .await
        .expect("unbound stream")
        .into_async_stream();
    assert!(stream.processor.is_none());

    let (sender, receiver) = oneshot::channel();
    sender
        .send(Err(crate::UdxError::StreamClosed))
        .expect("owned ack receiver");
    stream.pending_acks.push_back(receiver);
    let error = poll_fn(|cx| Pin::new(&mut stream).poll_write(cx, b"not sent"))
        .await
        .expect_err("completed failed write acknowledgement");
    assert_closed_cause(error);

    let (sender, receiver) = oneshot::channel();
    sender
        .send(Err(crate::UdxError::StreamClosed))
        .expect("owned ack receiver");
    stream.pending_acks.push_back(receiver);
    let error = poll_fn(|cx| Pin::new(&mut stream).poll_flush(cx))
        .await
        .expect_err("completed failed flush acknowledgement");
    assert_closed_cause(error);

    stream.control().destroy();
    let error = poll_fn(|cx| Pin::new(&mut stream).poll_write(cx, b"not sent"))
        .await
        .expect_err("closed stream rejects admission");
    assert_closed_cause(error);
    assert!(stream.pending_acks.is_empty());
    assert!(stream.processor.is_none());
}
