#[test]
fn typed_session_write_preserves_every_octet_and_existing_json_request_semantics() {
    let bytes: Vec<u8> = (0..session_write::MAX_BYTES)
        .map(|n| (n % 256) as u8)
        .collect();
    let expected = Request::SessionWrite {
        session_id: "opaque session/one".into(),
        payload: bytes.clone(),
    };
    let legacy: Request = serde_json::from_slice(&serde_json::to_vec(&expected).unwrap()).unwrap();
    let calls = std::cell::Cell::new(0);
    let typed = session_write::bounded_request("opaque session/one".into(), bytes.len(), || {
        calls.set(calls.get() + 1);
        Ok(bytes.clone())
    })
    .unwrap();
    assert_eq!(calls.get(), 1);
    let (
        Request::SessionWrite {
            session_id: old_session,
            payload: old_bytes,
        },
        Request::SessionWrite {
            session_id,
            payload,
        },
    ) = (legacy, typed)
    else {
        panic!("expected SessionWrite");
    };
    assert_eq!(session_id, old_session);
    assert_eq!(payload, old_bytes);
    assert_eq!(payload, bytes);
}

#[test]
fn typed_session_write_rejects_oversize_before_copy_and_never_retries_a_failed_copy() {
    let copied = std::cell::Cell::new(0);
    assert!(
        session_write::bounded_request("session".into(), session_write::MAX_BYTES + 1, || {
            copied.set(copied.get() + 1);
            Ok(Vec::new())
        })
        .is_err()
    );
    assert_eq!(copied.get(), 0);
    assert!(
        session_write::bounded_request("session".into(), 1, || {
            copied.set(copied.get() + 1);
            Err("owned conversion failure".into())
        })
        .is_err()
    );
    assert_eq!(copied.get(), 1);
    assert!(session_write::bounded_request("session".into(), 1, || Ok(vec![0, 1])).is_err());
    assert!(
        matches!(session_write::bounded_request("session".into(), 0, || Ok(Vec::new())).unwrap(),
        Request::SessionWrite { payload, .. } if payload.is_empty())
    );
}

#[test]
fn typed_session_write_uses_original_owner_checks_and_preserves_service_errors() {
    let fixture = SyncOwnerFixture::new();
    let generation = fixture.generation();
    fixture.register_app(&generation);
    let request = || {
        session_write::bounded_request("missing-owned-session".into(), 4, || {
            Ok(vec![0, 128, 255, 1])
        })
        .unwrap()
    };
    for (account, expected_generation, code) in [
        (fixture.account.clone(), String::new(), "provider_changed"),
        (
            fixture.account.clone(),
            "stale-generation".into(),
            "provider_changed",
        ),
        ("11".repeat(32), generation.clone(), "account_changed"),
        (
            "invalid".into(),
            generation.clone(),
            "invalid_expected_account",
        ),
    ] {
        let response = mobile_request_for_owner_with_generation(
            &fixture.holder,
            BUILTIN_SYNC_APP_ID.into(),
            request(),
            &account,
            &expected_generation,
        )
        .unwrap();
        assert_sync_owner_rejection(response, code);
    }
    let typed = mobile_request_for_owner_with_generation(
        &fixture.holder,
        BUILTIN_SYNC_APP_ID.into(),
        request(),
        &fixture.account,
        &generation,
    )
    .unwrap();
    let legacy: Request = serde_json::from_slice(&serde_json::to_vec(&request()).unwrap()).unwrap();
    let old = mobile_request_for_owner_with_generation(
        &fixture.holder,
        BUILTIN_SYNC_APP_ID.into(),
        legacy,
        &fixture.account,
        &generation,
    )
    .unwrap();
    assert!(matches!(&typed.response, Response::Error { code, .. } if code == "not_found"));
    assert_eq!(typed.json().unwrap(), old.json().unwrap());
    fixture.shutdown();
}

#[test]
fn typed_session_write_captured_before_restart_keeps_the_original_shutdown_fence() {
    let fixture = SyncOwnerFixture::new();
    let generation = fixture.generation();
    fixture.register_app(&generation);
    let captured = fixture
        .holder
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .request_context_for_account(&fixture.account)
        .unwrap()
        .unwrap();
    let request =
        session_write::bounded_request("missing-owned-session".into(), 3, || Ok(vec![0, 128, 255]))
            .unwrap();
    fixture.restart_same_account();
    let result = captured.execute_with_generation(BUILTIN_SYNC_APP_ID.into(), request);
    assert!(matches!(result, Err(message) if message.contains("provider stopped")));
    let stale = mobile_request_for_owner_with_generation(
        &fixture.holder,
        BUILTIN_SYNC_APP_ID.into(),
        session_write::bounded_request("missing-owned-session".into(), 1, || Ok(vec![1])).unwrap(),
        &fixture.account,
        &generation,
    )
    .unwrap();
    assert_sync_owner_rejection(stale, "provider_changed");
    fixture.shutdown();
}
