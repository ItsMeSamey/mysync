//! Actual encrypted owned peer registration convergence and simulated old
//! peer legacy replacement. No production registration/grant is activated.
use super::tests::reviewed_fixture;
use super::*;
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use centeral_sdk::{
    Client,
    protocol::{
        EnrollmentAdmissionV1 as Admission, EnrollmentControlRequestV1 as Control,
        EnrollmentControlResponseV1 as Reply, EnrollmentDirectionV1 as Flow,
        EnrollmentLocalRoleV1 as Role, EnrollmentReceiptV1 as Receipt,
        EnrollmentReviewPhaseV1 as Phase, OwnedRecordActionV1 as Action, SessionOperationId,
    },
};
use std::time::Duration;

fn fail(_: impl std::fmt::Debug) -> String {
    "owned BetterMail registration fixture failed".into()
}
fn check(ok: bool) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err("owned BetterMail registration boundary mismatch".into())
    }
}
async fn converged(
    client: &Client,
    original: &AppRegistrationBinding,
) -> Result<AppRegistrationBinding, String> {
    loop {
        let current = client.app_registration_binding().await.map_err(fail)?;
        if let Some(current) = current
            && current.account_public_key == original.account_public_key
            && current.app == original.app
            && current.registration_revision == original.registration_revision
        {
            return Ok(current);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
async fn capture(client: &Client, peer: &str, role: Role) -> Result<Admission, String> {
    let current = loop {
        if let Ok(Reply::Admission(current)) = client
            .enrollment_control_v1(Control::Capture {
                peer_device: peer.into(),
                role,
            })
            .await
        {
            break current;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    if !current.owner_epoch.is_empty() {
        return Ok(current);
    }
    match client
        .enrollment_control_v1(Control::PrepareOwner { expected: current })
        .await
        .map_err(fail)?
    {
        Reply::Admission(current) => Ok(current),
        _ => Err("owned preparation shape".into()),
    }
}
async fn offer_accept(
    sender: &Client,
    receiver: &Client,
    a: &Admission,
    b: &Admission,
) -> Result<(Receipt, Receipt), String> {
    let op = SessionOperationId {
        namespace: "81".repeat(16),
        sequence: 1,
    };
    let offered = match sender
        .enrollment_control_v1(Control::Offer {
            expected: a.clone(),
            operation: op,
            direction: Flow::InitiatorSends,
        })
        .await
        .map_err(fail)?
    {
        Reply::Receipt(value) => value,
        _ => return Err("owned offer shape".into()),
    };
    loop {
        if let Reply::Pending(rows) = receiver
            .enrollment_control_v1(Control::Pending {
                expected: b.clone(),
            })
            .await
            .map_err(fail)?
            && rows.contains(&offered.proposal)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let local = match receiver
        .enrollment_control_v1(Control::Accept {
            expected: b.clone(),
            proposal: offered.proposal.clone(),
        })
        .await
        .map_err(fail)?
    {
        Reply::Receipt(value) => value,
        _ => return Err("owned review shape".into()),
    };
    let remote = loop {
        if let Reply::Receipt(value) = sender
            .enrollment_control_v1(Control::Status {
                expected: a.clone(),
                id: offered.proposal.id.clone(),
            })
            .await
            .map_err(fail)?
            && value.phase == Phase::PeerAccepted
        {
            break value;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    check(remote.peer_review_revision.as_ref() == Some(&local.local_review_revision))?;
    Ok((remote, local))
}
/// Simulate the exact old version's ordinary registration replacement on
/// the remote original, using its actual state revision/persistence/broadcast.
/// This is TEST ONLY, never a generic production bypass or a claim that an
/// actual old installed binary was used.
async fn old_peer_credential_replace(
    service: &CenteralService,
) -> Result<AppRegistrationBinding, String> {
    let gate = service.controlled.registration_gate.lock().await;
    let mut state = service.state.lock().await;
    let index = state
        .apps
        .iter()
        .position(|a| a.id == APP)
        .ok_or("old peer fixture app absent")?;
    check(typed(&state.apps[index]))?;
    let previous = state.apps[index].clone();
    let mask = AccountStateSyncChangeMask {
        apps: true,
        ..Default::default()
    };
    let mut rollback = AccountRevisionRollback::snapshot(&state, mask);
    state.apps[index].protocols = legacy_protocols();
    if let Err(error) = prepare_account_state_revision_scoped(&mut state, &mut rollback, mask)
        .and_then(|_| service.persist(&state))
    {
        state.apps[index] = previous;
        rollback.restore(&mut state);
        return Err(error);
    }
    sync_service_state_directory(&service.base_path)?;
    let binding = service
        .app_registration_binding(&state, APP)
        .map_err(fail)?
        .ok_or("old peer binding absent")?;
    drop(state);
    drop(gate);
    service.broadcast_current_account_state().await;
    Ok(binding)
}
async fn exercise(pair: &mut OwnedMeshPair) -> Result<(), String> {
    pair.enable_enrollment_fixture()?;
    pair.setup().await?;
    let host = pair.service(0)?;
    let remote = pair.service(1)?;
    let hs = pair.pair().side(0)?;
    let rs = pair.pair().side(1)?;
    let sender = pair
        .pair()
        .client(0, APP)
        .await?
        .pin_provider_generation()
        .await
        .map_err(fail)?;
    let receiver = pair
        .pair()
        .client(1, APP)
        .await?
        .pin_provider_generation()
        .await
        .map_err(fail)?;
    sender
        .register_app(NAME, legacy_protocols())
        .await
        .map_err(fail)?;
    let old = sender
        .app_registration_binding()
        .await
        .map_err(fail)?
        .ok_or("owned credential app absent")?;
    converged(&receiver, &old).await?;
    check(sender.register_app(NAME, typed_protocols()).await.is_err())?;
    let (review, _) = reviewed_fixture(&host).await;
    let origin = publish_reviewed(&host, review).await?;
    let replicated = converged(&receiver, &origin).await?;
    check(replicated.registration_revision == origin.registration_revision)?;
    // Remote metadata alone is not a live app owner, even when actual peer
    // capability is known; local independent explicit review is required.
    check(
        receiver
            .enrollment_control_v1(Control::Capture {
                peer_device: hs.device_id.clone(),
                role: Role::Responder,
            })
            .await
            .is_err(),
    )?;
    check(
        receiver
            .register_app(NAME, legacy_protocols())
            .await
            .is_err(),
    )?;
    let (remote_review, _) = reviewed_fixture(&remote).await;
    let selected = publish_reviewed(&remote, remote_review).await?;
    check(selected == replicated)?;
    for _ in 0..3 {
        check(
            sender
                .register_app(NAME, legacy_protocols())
                .await
                .map_err(fail)?
                == origin.app,
        )?;
        check(
            receiver
                .register_app(NAME, legacy_protocols())
                .await
                .map_err(fail)?
                == selected.app,
        )?;
    }
    check(
        sender
            .app_registration_binding()
            .await
            .map_err(fail)?
            .as_ref()
            == Some(&origin),
    )?;
    check(
        receiver
            .app_registration_binding()
            .await
            .map_err(fail)?
            .as_ref()
            == Some(&selected),
    )?;
    let a = capture(&sender, &rs.device_id, Role::Initiator).await?;
    let b = capture(&receiver, &hs.device_id, Role::Responder).await?;
    check(
        a.registration_revision == origin.registration_revision
            && b.registration_revision == selected.registration_revision,
    )?;
    let (sr, rr) = offer_accept(&sender, &receiver, &a, &b).await?;
    let opened = sender
        .owned_record_v1(
            sr.clone(),
            Action::Open {
                operation: SessionOperationId {
                    namespace: "82".repeat(16),
                    sequence: 1,
                },
            },
        )
        .await
        .map_err(fail)?;
    let old_change = old_peer_credential_replace(&remote).await?;
    let changed = converged(&sender, &old_change).await?;
    check(legacy(&changed.app) && changed.registration_revision != origin.registration_revision)?;
    for (service, client, original) in [(&host, &sender, &sr), (&remote, &receiver, &rr)] {
        let state = service.state.lock().await;
        check(
            service
                .bettermail_registration
                .current_original(service, &state)
                .is_none(),
        )?;
        drop(state);
        check(
            client
                .enrollment_control_v1(Control::Status {
                    expected: original.admission.clone(),
                    id: original.proposal.id.clone(),
                })
                .await
                .is_err(),
        )?;
        check(
            client
                .owned_record_v1(original.clone(), Action::Inspect)
                .await
                .is_err(),
        )?;
        // Exact original cleanup-only; no local/peer fresh authority.
        match client
            .enrollment_control_v1(Control::Retire {
                receipt: original.clone(),
            })
            .await
            .map_err(fail)?
        {
            Reply::Receipt(value) if value.phase == Phase::Retired => (),
            _ => return Err("owned original retirement absent".into()),
        }
    }
    check(
        sender
            .owned_record_v1(
                sr,
                Action::Write {
                    channel: opened.channel,
                    sequence: 1,
                    sealed: vec![0; 32],
                },
            )
            .await
            .is_err(),
    )?;
    // Current legacy credential registration still works, no automatic
    // restoration of the old typed union or new user review.
    check(
        sender
            .register_app(NAME, legacy_protocols())
            .await
            .map_err(fail)?
            == changed.app,
    )?;
    check(
        sender
            .app_registration_binding()
            .await
            .map_err(fail)?
            .as_ref()
            == Some(&changed),
    )?;
    Ok(())
}
#[tokio::test]
#[ignore = "owned actual encrypted app registration convergence and old-peer replacement behavior"]
async fn actual_bettermail_registration_convergence_and_old_peer_retirement() {
    let mut pair = OwnedMeshPair::new().expect("owned pair");
    let result = tokio::time::timeout(Duration::from_secs(180), exercise(&mut pair)).await;
    let cleanup = tokio::time::timeout(Duration::from_secs(60), pair.cleanup()).await;
    assert!(
        matches!(cleanup, Ok(Ok(()))) && pair.owned_remaining().is_empty(),
        "owned registration pair cleanup incomplete"
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "owned registration pair failed: {result:?}"
    );
}
