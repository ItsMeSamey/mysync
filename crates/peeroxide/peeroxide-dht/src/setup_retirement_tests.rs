//! Setup ownership tests. Only the responder case binds an owned loopback socket.
use super::*;
use std::time::Duration;

#[tokio::test]
async fn close_retires_reserved_unpolled_connect_without_caller_cooperation() {
    let runtime = UdxRuntime::new().expect("owned runtime");
    let socket = runtime.create_socket().await.expect("unbound socket");
    let active = Arc::new(Mutex::new(Vec::new()));
    let registry = Arc::new(SetupRegistry::new(Arc::clone(&active)));
    let mut setup = registry.reserve().expect("reserved setup");
    let entry = Arc::clone(&setup.entry);
    let connect =
        Box::pin(setup.connect_raw(&runtime, &socket, 91, 92, "127.0.0.1:1".parse().unwrap()));
    // Keep the actual caller future alive and deliberately never poll it.
    let closed = tokio::time::timeout(Duration::from_secs(5), registry.close()).await;
    if !matches!(closed, Ok(Ok(()))) {
        drop(connect);
        std::mem::forget(registry);
        panic!("reserved setup needs caller cooperation; retained registry: {closed:?}");
    }
    assert!(entry.resources.lock().await.retired);
    assert!(entry.resources.lock().await.raw.is_none());
    assert!(entry.resources.lock().await.cleanup.is_none());
    assert!(registry.state.lock().unwrap().entries.is_empty());
    assert!(
        matches!(connect.await, Err(HyperDhtError::Destroyed)),
        "late poll cannot create a processor after retirement"
    );
    assert!(active.lock().unwrap().is_empty());
    registry.close().await.expect("idempotent closure");
    socket.close().await.expect("unbound socket closure");
}

#[tokio::test]
async fn ordinary_raw_connect_failure_settles_without_sticky_partial_start_debt() {
    let runtime = UdxRuntime::new().expect("owned runtime");
    let socket = runtime.create_socket().await.expect("unbound socket");
    let registry = Arc::new(SetupRegistry::new(Arc::new(Mutex::new(Vec::new()))));
    let mut setup = registry.reserve().expect("reserved setup");
    assert!(
        setup
            .connect_raw(&runtime, &socket, 93, 94, "127.0.0.1:1".parse().unwrap())
            .await
            .is_err(),
        "unbound socket must fail before processor creation"
    );
    {
        let resources = setup.entry.resources.lock().await;
        assert!(resources.connect_started);
        assert!(resources.connect_finished);
        assert!(!resources.connect_succeeded);
        assert!(resources.cleanup.is_none());
    }
    let cleanup = tokio::time::timeout(Duration::from_secs(5), setup.failed()).await;
    if !matches!(cleanup, Ok(Ok(()))) {
        std::mem::forget(registry);
        panic!("ordinary pre-start failure did not settle; retained registry: {cleanup:?}");
    }
    assert!(setup.entry.resources.lock().await.retired);
    assert!(setup.entry.resources.lock().await.ownership_debt.is_none());
    registry
        .close()
        .await
        .expect("normal teardown is not blocked");
    socket.close().await.expect("unbound socket closure");
}

#[tokio::test]
async fn cancelled_responder_header_setup_retains_and_joins_listening_processor() {
    let runtime = UdxRuntime::new().expect("owned runtime");
    let socket = runtime.create_socket().await.expect("owned socket");
    socket
        .bind("127.0.0.1:0".parse().unwrap())
        .await
        .expect("owned loopback bind");
    let active = Arc::new(Mutex::new(Vec::new()));
    let registry = Arc::new(SetupRegistry::new(Arc::clone(&active)));
    let mut setup = registry.reserve().expect("reserved responder");
    let entry = Arc::clone(&setup.entry);
    let stream = setup
        .listen_raw(&runtime, &socket, 195, 196)
        .await
        .expect("owned listening processor");
    let control = stream.control();
    let (entered, ready) = tokio::sync::oneshot::channel();
    let mut task = tokio::spawn(async move {
        let _setup = setup;
        let _ = entered.send(());
        // No peer is connected. Exercise the actual encrypted constructor's
        // pending header exchange, not an artificial pending replacement.
        crate::secret_stream::SecretStream::from_session(
            false, stream, [1; 32], [2; 32], [3; 64], [4; 32],
        )
        .await
        .map(|_| ())
    });
    let entered = tokio::time::timeout(Duration::from_secs(5), ready).await;
    let was_live = !control.is_closed();
    task.abort();
    let joined = tokio::time::timeout(Duration::from_secs(5), &mut task).await;
    if joined.is_err() {
        std::mem::forget((task, registry, socket, runtime));
        panic!("cancelled constructor did not join; exact owners retained");
    }
    let retained_cleanup = entry.resources.lock().await.cleanup.is_some();
    let closed = tokio::time::timeout(Duration::from_secs(5), registry.close()).await;
    if !matches!(closed, Ok(Ok(()))) {
        std::mem::forget((registry, socket, runtime));
        panic!("responder processor cleanup unresolved; exact owners retained: {closed:?}");
    }
    let retired = entry.resources.lock().await.retired;
    let empty = registry.state.lock().unwrap().entries.is_empty();
    let no_active = active.lock().unwrap().is_empty();
    let mut socket_close = Box::pin(socket.clone().close());
    let socket_closed = tokio::time::timeout(Duration::from_secs(5), &mut socket_close).await;
    if !matches!(socket_closed, Ok(Ok(()))) {
        std::mem::forget((socket_close, registry, socket, runtime));
        panic!("owned socket closure unresolved: {socket_closed:?}");
    }
    assert!(matches!(entered, Ok(Ok(()))));
    assert!(was_live, "test must exercise a live unpublished processor");
    assert!(matches!(joined, Ok(Err(error)) if error.is_cancelled()));
    assert!(
        retained_cleanup,
        "dropping setup must not detach its processor owner"
    );
    assert!(retired && empty && no_active);
    assert!(control.is_closed());
    assert!(control.current_socket().is_none());
}
