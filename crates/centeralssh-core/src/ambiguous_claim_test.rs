#[tokio::test]
async fn cancelled_prepare_response_and_provider_restart_release_only_local_ownership() {
    struct HeldPrepare {
        client: Arc<Client>,
        prepared: Arc<tokio::sync::Notify>,
    }
    impl centeral_sdk::Handler for HeldPrepare {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            let hold = matches!(&request, Request::PrepareControlledTunnelPublication(_));
            let response = forward_fixture_request(&self.client, app_id, request).await;
            if hold && matches!(&response, Response::PreparedTunnelPublication(_)) {
                self.prepared.notify_one();
                // A real reservation exists, but this caller never receives its
                // lease. Front-server shutdown owns and joins this held response.
                return std::future::pending().await;
            }
            response
        }
    }

    let provider = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let data = provider.path().join("data");
    let frontend = provider.path().join("frontend.json");
    let backend = ProviderBackend::start(data.clone()).await;
    let old_runtime = backend.runtime.as_ref().unwrap().clone();
    let prepared = Arc::new(tokio::sync::Notify::new());
    let server = centeral_sdk::Server::bind(
        &frontend,
        HeldPrepare {
            client: backend.client.clone(),
            prepared: prepared.clone(),
        },
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let stop = Arc::new(std::sync::Mutex::new(Some(stop)));
    let (front_done, front_finished) = tokio::sync::oneshot::channel();
    let mut servers = tokio::task::JoinSet::new();
    servers.spawn(async move {
        let result = server
            .run_until(async {
                let _ = stopped.await;
            })
            .await;
        let _ = front_done.send(());
        result
    });
    let mut engine = SshEngine::open_with_endpoint(config.path().into(), frontend).unwrap();
    let owner = engine.current_owner().await.unwrap();
    let saved = save(&mut engine, &owner, "Ambiguous prepared shell").await;
    engine.set_controlled_host(host(22128, "a7"));
    let before = std::fs::read(config.path().join("config.json")).unwrap();
    let key = (
        owner.account_id.clone(),
        owner.device_id.clone(),
        saved.id.clone(),
    );
    let cleanup_key = key.clone();
    let root = config.path().to_path_buf();
    let direct_leases = Arc::new(std::sync::Mutex::new(Vec::<
        Arc<centeral_sdk::OwnedTunnelPublication>,
    >::new()));
    let replacement_backends = Arc::new(std::sync::Mutex::new(Vec::<ProviderBackend>::new()));
    let scenario_leases = direct_leases.clone();
    let scenario_backends = replacement_backends.clone();
    let scenario_stop = stop.clone();
    let mut exercise = tokio::spawn(async move {
        let mut starting = Box::pin(engine.start_service_runtime(&saved, &owner));
        tokio::select! {
            result = &mut starting => panic!("held Prepare returned unexpectedly: {result:?}"),
            _ = prepared.notified() => {}
        }
        drop(starting);
        {
            let publications = RUNTIME_PUBLICATIONS.lock().await;
            let retained = publications
                .get(&key)
                .expect("uncertain claim retains cleanup state");
            assert!(
                retained.runtime_owner.is_none(),
                "no lease response reached the caller"
            );
        }
        scenario_stop
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        front_finished.await.unwrap();
        // Full runtime shutdown joins the actual unadmitted reservation before
        // the same owned data is reopened. No expiry delay is treated as proof.
        tokio::time::timeout(Duration::from_secs(5), old_runtime.shutdown())
            .await
            .unwrap();
        let successor_backend = ProviderBackend::start(data).await;
        let successor_client = successor_backend.client.clone();
        scenario_backends.lock().unwrap().push(successor_backend);
        assert_eq!(
            successor_client.identity().await.unwrap().0,
            owner.account_id
        );
        let successor = Arc::new(
            successor_client
                .claim_controlled_tcp_tunnel(&saved.id, &saved.name, "127.0.0.1", host(22129, "b8"))
                .await
                .unwrap(),
        );
        scenario_leases.lock().unwrap().push(successor.clone());
        let successor_before = successor_client.tunnels().await.unwrap();
        assert_eq!(successor_before.len(), 1);
        assert_eq!(successor_before[0].port, 22129);

        let cleanup_error = engine
            .stop_service_runtime(&saved.id, &owner)
            .await
            .unwrap_err();
        assert!(
            matches!(cleanup_error, Error::Centeral(_)),
            "unavailable pinned Provider must remain a reported cleanup failure"
        );
        assert!(!RUNTIME_PUBLICATIONS.lock().await.contains_key(&key));
        let local =
            PublicationLease::try_acquire(&root, (&owner.account_id, &owner.device_id, &saved.id))
                .expect("ended claim must not strand its local File lease");
        drop(local);
        assert_eq!(std::fs::read(root.join("config.json")).unwrap(), before);
        assert_eq!(successor_client.tunnels().await.unwrap(), successor_before);
        assert!(!successor.is_closed());
        successor.close(None).await.unwrap();
        assert!(successor_client.tunnels().await.unwrap().is_empty());
    });
    let outcome = tokio::time::timeout(Duration::from_secs(20), &mut exercise).await;
    let timed_out = outcome.is_err();
    let joined = match outcome {
        Ok(result) => Some(result),
        Err(_) => {
            exercise.abort();
            let _ = exercise.await;
            None
        }
    };
    if let Some(stop) = stop.lock().unwrap().take() {
        let _ = stop.send(());
    }
    let front_join = tokio::time::timeout(Duration::from_secs(5), servers.join_next()).await;
    if front_join.is_err() {
        servers.abort_all();
        while servers.join_next().await.is_some() {}
    }
    let leases = std::mem::take(&mut *direct_leases.lock().unwrap());
    let direct_cleanup = tokio::time::timeout(Duration::from_secs(5), async {
        for lease in leases {
            lease.close(None).await?;
        }
        Ok::<(), centeral_sdk::Error>(())
    })
    .await;
    // This is failed-fixture local cleanup only, never a pass for remote retire.
    let remaining = tokio::time::timeout(Duration::from_secs(5), async {
        RUNTIME_PUBLICATIONS.lock().await.remove(&cleanup_key)
    })
    .await;
    let local_release_observed = remaining.is_ok();
    let unexpected_remaining = remaining.as_ref().is_ok_and(|entry| entry.is_some());
    drop(remaining);
    let backends = std::mem::take(&mut *replacement_backends.lock().unwrap());
    let mut backend_failures = Vec::new();
    for backend in backends {
        if let Err(error) = backend.shutdown().await {
            backend_failures.push(error);
        }
    }
    if let Err(error) = backend.shutdown().await {
        backend_failures.push(error);
    }
    assert!(
        !timed_out,
        "ambiguous claim fixture timed out; scenario was aborted and joined"
    );
    joined.unwrap().unwrap();
    front_join
        .expect("front IPC did not join")
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(servers.is_empty());
    direct_cleanup
        .expect("direct successor close timed out")
        .unwrap();
    assert!(
        local_release_observed,
        "fixture could not release its own global entry; closure remains unverified"
    );
    assert!(
        !unexpected_remaining,
        "scenario left its local ownership entry behind"
    );
    assert!(
        backend_failures.is_empty(),
        "Provider shutdown failures: {backend_failures:?}"
    );
}
