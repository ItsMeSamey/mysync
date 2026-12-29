mod pinned_mobile_request_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    // Observe the public wire fields without exposing the SDK's private envelope type.
    // Deliberately omit Debug so the bearer cannot enter assertion diagnostics.
    #[derive(serde::Deserialize)]
    struct ObservedEnvelope {
        token: String,
        app_id: String,
        request: Request,
    }

    fn runtime() -> Arc<tokio::runtime::Runtime> {
        Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
        )
    }

    fn captured(
        runtime: &Arc<tokio::runtime::Runtime>,
        endpoint: &centeral_sdk::Endpoint,
        shutdown: &watch::Sender<bool>,
    ) -> MobileRequest {
        MobileRequest {
            runtime: runtime.clone(),
            endpoint: endpoint.clone(),
            files_clients: Arc::default(),
            provider_generation: "original-owned-generation".into(),
            shutdown: shutdown.subscribe(),
            resource_epoch_live: None, // Generic legacy request fixture; no typed authority.
        }
    }

    // This test peer observes the SDK's ordinary length-prefixed JSON wire. It is
    // not a substitute for authentication: the separate real Server case below
    // qualifies that boundary. Every connection is handled inline and joined.
    async fn observe(mut socket: TcpStream) -> Result<ObservedEnvelope, String> {
        let length = socket.read_u32().await.map_err(|e| e.to_string())? as usize;
        if length > 128 * 1024 {
            return Err("oversize owned fixture envelope".into());
        }
        let mut bytes = vec![0; length];
        socket
            .read_exact(&mut bytes)
            .await
            .map_err(|e| e.to_string())?;
        let envelope: ObservedEnvelope =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        // Lose exactly the first mutation's response. A hidden replay would be
        // observed and lost too, rather than accepted as the explicit next write.
        let lose = matches!(&envelope.request, Request::SessionWrite { payload, .. } if payload == &[0, 128, 255]);
        if !lose {
            let response = if matches!(envelope.request, Request::Ping) {
                Response::Pong
            } else {
                Response::Applied
            };
            let bytes = serde_json::to_vec(&response).unwrap();
            socket
                .write_u32(bytes.len() as u32)
                .await
                .map_err(|e| e.to_string())?;
            socket.write_all(&bytes).await.map_err(|e| e.to_string())?;
        }
        Ok(envelope)
    }

    #[test]
    fn mobile_write_has_one_envelope_and_lost_reply_is_never_replayed() {
        let runtime = runtime();
        let listener = runtime
            .block_on(TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let endpoint = centeral_sdk::Endpoint {
            port: listener.local_addr().unwrap().port(),
            token: "ab".repeat(32),
        };
        let (shutdown, _) = watch::channel(false);
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        let mut server = runtime.spawn(async move {
            let mut seen = Vec::new();
            let mut draining = false;
            loop {
                let accepted = if draining {
                    match tokio::time::timeout(Duration::from_millis(100), listener.accept()).await
                    {
                        Ok(result) => result,
                        Err(_) => break,
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = &mut stopped => { draining = true; continue; }
                        result = listener.accept() => result,
                    }
                };
                let (socket, _) = accepted.map_err(|e| e.to_string())?;
                let envelope = tokio::time::timeout(Duration::from_secs(2), observe(socket))
                    .await
                    .map_err(|_| "owned wire read timed out".to_string())??;
                seen.push(envelope);
                if seen.len() > 16 {
                    return Err("unexpected repeated dispatch".to_string());
                }
            }
            Ok::<_, String>(seen)
        });
        let first = captured(&runtime, &endpoint, &shutdown).execute_with_generation(
            "first.files".into(),
            Request::SessionWrite {
                session_id: "opaque/session one".into(),
                payload: vec![0, 128, 255],
            },
        );
        let second = captured(&runtime, &endpoint, &shutdown).execute_with_generation(
            "second.files".into(),
            Request::SessionWrite {
                session_id: "opaque/session two".into(),
                payload: vec![7, 9],
            },
        );
        // Both synchronous request futures have returned and own no spawned
        // workers. Now drain queued connections before dropping/joining the peer;
        // do not assert a counter while a sender or response is still pending.
        let _ = stop.send(());
        let joined = runtime.block_on(async {
            match tokio::time::timeout(Duration::from_secs(3), &mut server).await {
                Ok(result) => Some(result),
                Err(_) => {
                    server.abort();
                    let _ = server.await;
                    None
                }
            }
        });
        let seen = joined.expect("wire fixture did not join").unwrap().unwrap();
        assert!(
            first.is_err(),
            "a lost mutation response must remain uncertain"
        );
        let second = second.unwrap();
        assert!(matches!(second.response, Response::Applied));
        assert_eq!(
            second.provider_generation.as_deref(),
            Some("original-owned-generation")
        );
        assert_eq!(
            seen.len(),
            2,
            "no eager Ping, hidden replay, or extra connection"
        );
        for (index, (app, session, bytes)) in [
            ("first.files", "opaque/session one", vec![0, 128, 255]),
            ("second.files", "opaque/session two", vec![7, 9]),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                seen[index].token == endpoint.token,
                "captured bearer must match"
            );
            assert_eq!(seen[index].app_id, app);
            assert!(
                matches!(&seen[index].request, Request::SessionWrite { session_id, payload }
                if session_id == session && payload.as_slice() == bytes.as_slice())
            );
        }
    }

    #[test]
    fn typed_files_writes_negotiate_per_owner_and_never_replay() {
        const APP: &str = "com.smallthingz.centeral.files";
        const QA: &str = "com.smallthingz.centeral.files.qa";
        const SESSION: &str = "owned-session";
        const LARGE: usize = 32 * 1024;
        let temp = TestDir::new();
        let mut mobile = MobileRuntime::new(temp.path().to_owned()).unwrap();
        let runtime = mobile.runtime.clone();
        let listener = runtime.block_on(TcpListener::bind(("127.0.0.1", 0))).unwrap();
        let mut endpoint = centeral_sdk::Endpoint { port: listener.local_addr().unwrap().port(), token: "ab".repeat(32) };
        let account = "cd".repeat(32);
        mobile.provider_account = Some(account.clone());
        let (shutdown, _) = watch::channel(false);
        mobile.request_shutdown = Some(shutdown.clone());
        let path = mobile.endpoint_path.clone();
        std::fs::write(&path, serde_json::to_vec(&endpoint).unwrap()).unwrap();
        let generation = mobile.request_context().unwrap().provider_generation;
        let holder = Mutex::new(Some(mobile));
        let write = |app: &str, owner: &str, epoch: &str, byte: u8, length| {
            let request = session_write::bounded_request(SESSION.into(), length, || Ok(vec![byte; length])).unwrap();
            mobile_request_for_owner_with_encoding(&holder, app.into(), request, owner, epoch, WireEncoding::TypedFilesWrite)
        };
        let token = endpoint.token.clone();
        let (probing, probe_seen) = std::sync::mpsc::channel();
        let server = runtime.spawn(async move {
            // Small, negotiated normal (two parallel writes), independent legacy QA,
            // then one pending Ping under a replacement token on the very same port.
            for step in 0..8 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let n = socket.read_u32().await.unwrap() as usize;
                assert!(n < 256 * 1024);
                let mut body = vec![0; n];
                socket.read_exact(&mut body).await.unwrap();
                if matches!(step, 2 | 3) {
                    let mut header = b"CSW1".to_vec();
                    header.extend_from_slice(token.as_bytes());
                    header.extend_from_slice(&[APP.len() as u8, SESSION.len() as u8]);
                    header.extend_from_slice(APP.as_bytes());
                    header.extend_from_slice(SESSION.as_bytes());
                    assert!(body.starts_with(&header), "expected authenticated, application-bound raw write");
                    let payload = &body[header.len()..];
                    assert_eq!(payload.len(), LARGE);
                    assert!(payload.iter().all(|byte| *byte == payload[0]));
                    assert!(matches!(payload[0], 17 | 19));
                    if payload[0] == 19 { continue; } // Lose this exact write's reply.
                } else {
                    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let envelope: ObservedEnvelope = serde_json::from_slice(&body).unwrap();
                    let expected_token = if step == 7 { "ef".repeat(32) } else { token.clone() };
                    assert!(envelope.token == expected_token);
                    assert_eq!(envelope.app_id, if (4..=6).contains(&step) { QA } else { APP });
                    if matches!(step, 1 | 4 | 7) {
                        assert!(matches!(envelope.request, Request::Ping));
                        assert_eq!(json["offer_session_write_compact_v1"], true);
                        if step == 7 {
                            probing.send(()).unwrap();
                            let mut extra = [0];
                            assert_eq!(socket.read(&mut extra).await.unwrap(), 0, "shutdown cancels pending Ping");
                            assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err());
                            break;
                        }
                        let mut pong = serde_json::to_value(Response::Pong).unwrap();
                        if step == 1 { pong["session_write_compact_v1"] = true.into(); }
                        let bytes = serde_json::to_vec(&pong).unwrap();
                        socket.write_u32(bytes.len() as u32).await.unwrap();
                        socket.write_all(&bytes).await.unwrap();
                        continue;
                    }
                    let Request::SessionWrite { session_id, payload } = envelope.request else { panic!("expected JSON write") };
                    assert_eq!(session_id, SESSION);
                    assert_eq!(payload, vec![7; if step == 0 { 32 } else { LARGE }]);
                }
                let bytes = serde_json::to_vec(&Response::Applied).unwrap();
                socket.write_u32(bytes.len() as u32).await.unwrap();
                socket.write_all(&bytes).await.unwrap();
            }
        });
        assert!(matches!(write(APP, &account, &generation, 7, 32).unwrap().response, Response::Applied));
        std::thread::scope(|scope| {
            let first = scope.spawn(|| write(APP, &account, &generation, 17, LARGE));
            let lost = scope.spawn(|| write(APP, &account, &generation, 19, LARGE));
            assert!(matches!(first.join().unwrap().unwrap().response, Response::Applied));
            assert!(lost.join().unwrap().is_err());
        });
        for _ in 0..2 {
            let response = write(QA, &account, &generation, 7, LARGE).unwrap();
            assert!(matches!(response.response, Response::Applied));
            assert_eq!(response.provider_generation.as_deref(), Some(generation.as_str()));
        }
        endpoint.token = "ef".repeat(32);
        std::fs::write(&path, serde_json::to_vec(&endpoint).unwrap()).unwrap();
        let next = holder.lock().unwrap().as_mut().unwrap().request_context().unwrap().provider_generation;
        assert_ne!(generation, next);
        for (owner, epoch, expected) in [(&account, &generation, "provider_changed"), (&generation, &next, "account_changed")] {
            assert!(matches!(write(APP, owner, epoch, 1, LARGE).unwrap().response, Response::Error { code, .. } if code == expected));
        }
        std::thread::scope(|scope| {
            let call = scope.spawn(|| write(APP, &account, &next, 1, LARGE));
            probe_seen.recv_timeout(Duration::from_secs(3)).unwrap();
            shutdown.send_replace(true);
            assert!(matches!(call.join().unwrap(), Err(error) if error.contains("provider stopped")));
        });
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(3), server).await.unwrap().unwrap() });
    }

    #[test]
    fn mobile_unprobed_auth_rejection_is_structured_without_generation_or_handler_entry() {
        struct CountHandler(Arc<AtomicUsize>);
        impl centeral_sdk::Handler for CountHandler {
            async fn handle(&self, _: &str, _: Request) -> Response {
                self.0.fetch_add(1, Ordering::SeqCst);
                Response::Applied
            }
        }
        let temp = TestDir::new();
        let runtime = runtime();
        let endpoint_path = temp.path().join("owned-auth.json");
        let entered = Arc::new(AtomicUsize::new(0));
        let server = runtime
            .block_on(centeral_sdk::Server::bind(
                &endpoint_path,
                CountHandler(entered.clone()),
            ))
            .unwrap();
        let mut endpoint = read_mobile_endpoint(&endpoint_path).unwrap();
        endpoint.token = if endpoint.token == "ab".repeat(32) {
            "cd".repeat(32)
        } else {
            "ab".repeat(32)
        };
        let (shutdown, _) = watch::channel(false);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut server = runtime.spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let response = captured(&runtime, &endpoint, &shutdown).execute_with_generation(
            "owned.files".into(),
            Request::SessionWrite {
                session_id: "must not dispatch".into(),
                payload: vec![42],
            },
        );
        let _ = stop.send(());
        let cleanup = runtime.block_on(async {
            match tokio::time::timeout(Duration::from_secs(3), &mut server).await {
                Ok(result) => Some(result),
                Err(_) => {
                    server.abort();
                    let _ = server.await;
                    None
                }
            }
        });
        if !matches!(&cleanup, Some(Ok(Ok(())))) {
            eprintln!(
                "retained owned authentication fixture: {}",
                temp.path().display()
            );
            std::mem::forget(temp);
        }
        assert!(
            matches!(cleanup, Some(Ok(Ok(())))),
            "authentication fixture cleanup failed: {cleanup:?}"
        );
        assert!(!endpoint_path.exists());
        assert_eq!(entered.load(Ordering::SeqCst), 0);
        let response = response.unwrap();
        assert!(
            matches!(&response.response, Response::Error { code, .. } if code == "authentication")
        );
        assert!(response.provider_generation.is_none());
    }
}
