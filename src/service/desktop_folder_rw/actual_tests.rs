// SPDX-License-Identifier: MIT
//! Real synthetic own-account encrypted paired providers, direct typed native
//! actors. This fixture intentionally does NOT claim actual desktop OS lease
//! or MyFM filesystem host qualification; the UDS/installed-principal and
//! actual DeviceHost integration are separate mandatory tests.
use super::{super::*, Backend, FolderTransport, OP_LIMIT, Owner, adapter::ProviderBackend, wire};
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use serde_json::json;
use std::{
    io::{self, Read, Write},
    time::{Duration, Instant},
};

pub(super) struct Lease {
    pub(super) live: bool,
}
impl Read for Lease {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("direct native actor fixture must not read a generic socket")
    }
}
impl Write for Lease {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        panic!("direct native actor fixture must not call generic IPC")
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl super::super::local_integration::PasswordsTransport for Lease {
    fn check_live(&mut self) -> io::Result<()> {
        if self.live {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "fixture original retired",
            ))
        }
    }
}
impl FolderTransport for Lease {
    fn begin_retained(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn set_frame_deadline(&mut self, _: Option<Instant>) -> io::Result<()> {
        Ok(())
    }
    fn retirement_signal(
        &self,
    ) -> io::Result<impl std::future::Future<Output = io::Result<()>> + '_> {
        Ok(std::future::pending())
    }
}
async fn exercise(pair: &mut OwnedMeshPair) -> std::result::Result<(), String> {
    pair.setup_runtime_pair().await?;
    let left = pair.pair().side(0)?;
    let right = pair.pair().side(1)?;
    let left_owner = Owner {
        account: left.account_id.clone(),
        local: left.device_id.clone(),
    };
    let right_owner = Owner {
        account: right.account_id.clone(),
        local: right.device_id.clone(),
    };
    let left_service = pair.service(0)?;
    let right_service = pair.service(1)?;
    let mut requester_lease = Lease { live: true };
    let mut host_lease = Lease { live: true };
    // Deterministic actual first-launch race: both linked Providers
    // commit the canonical app locally before either publishes its
    // account revision. This uses identical production preparation code,
    // then actual encrypted account replication, no injected state rows.
    let initial_left = super::provider::Pinned::prepare_registration(
        &left_service,
        left_owner.clone(),
        &mut requester_lease,
    )
    .await
    .map_err(|e| format!("left initial registration: {e}"))?;
    let initial_right = super::provider::Pinned::prepare_registration(
        &right_service,
        right_owner.clone(),
        &mut host_lease,
    )
    .await
    .map_err(|e| format!("right initial registration: {e}"))?;
    if !initial_left.changed || !initial_right.changed {
        return Err(
            "actual first-launch fixture expected two previously absent app registrations".into(),
        );
    }
    let old_left = super::provider::Pinned::finish_registration(
        &left_service,
        initial_left,
        &mut requester_lease,
    )
    .await?;
    let old_right = super::provider::Pinned::finish_registration(
        &right_service,
        initial_right,
        &mut host_lease,
    )
    .await?;
    async fn revision(service: &CenteralService) -> std::result::Result<String, String> {
        let state = service.state.lock().await;
        service
            .app_registration_binding(&state, super::APP)
            .map_err(|_| "actual folder binding unavailable")?
            .map(|b| b.registration_revision)
            .ok_or("actual folder registration absent".into())
    }
    let left_revision = revision(&left_service).await?;
    let right_revision = revision(&right_service).await?;
    if left_revision == right_revision {
        return Err("actual independent first-launch revisions unexpectedly identical".into());
    }
    tokio::join!(
        left_service.broadcast_current_account_state(),
        right_service.broadcast_current_account_state()
    );
    let merged = tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let l = revision(&left_service).await?;
            let r = revision(&right_service).await?;
            if l == r {
                return Ok::<String, String>(l);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "actual encrypted app registration convergence unobserved")??;
    if merged != left_revision && merged != right_revision {
        return Err("actual convergence invented an unrelated registration revision".into());
    }
    let (stale, stale_service, stale_peer, stale_lease) = if merged == right_revision {
        (
            &old_left,
            &left_service,
            &right.device_id,
            &mut requester_lease,
        )
    } else {
        (&old_right, &right_service, &left.device_id, &mut host_lease)
    };
    let before = {
        let state = stale_service.state.lock().await;
        state.sessions.len()
    };
    if !stale
        .open(
            stale_service,
            stale_peer,
            Instant::now() + OP_LIMIT,
            stale_lease,
        )
        .await
        .is_err_and(|error| error == "Original folder application registration revision changed")
    {
        return Err(
            "actual stale pre-merge registration admitted or misclassified original Open".into(),
        );
    }
    let after = {
        let state = stale_service.state.lock().await;
        state.sessions.len()
    };
    if before != after {
        return Err("actual stale registration allocated a session".into());
    }
    eprintln!(
        "actual_native_folder_registration_independent=true converged=true stale_no_session=true"
    );
    drop(old_left);
    drop(old_right);
    // Every one-shot request gets its own original backend/FD. Host claim
    // on established exact registration is distinct; never reuse catalog
    // actor for a later operation.
    let host = ProviderBackend::new(right_service.clone());
    host.claim_host(&right_owner, &mut host_lease)
        .await
        .map_err(|e| format!("fresh host claim: {e}"))?;
    // Exercise real authenticated DeviceSync admission before the actual
    // provider roster: the host key's spelling alias is not a second route,
    // while a distinct same-name offline identity stays visible in broad roots.
    let (host_row, mut other) = {
        let state = left_service.state.lock().await;
        let host = state.devices.iter().find(|d| d.id == right.device_id).unwrap().clone();
        (host.clone(), host)
    };
    let mut alias = host_row.clone();
    alias.id.make_ascii_uppercase();
    assert_ne!(alias.id, host_row.id);
    other.id = "cd".repeat(32); other.current = false; other.revoked = false;
    assert_ne!(other.id, left.device_id); assert_ne!(other.id, right.device_id);
    let peer_key = decode_public_key(&right.device_id)?;
    left_service.apply_device_sync(peer_key, vec![alias, other.clone()]).await;
    {
        let state = left_service.state.lock().await;
        assert_eq!(state.devices.iter().filter(|d| d.id.eq_ignore_ascii_case(&right.device_id)).count(), 1);
        assert!(state.devices.contains(&other));
        assert!(left_service.own_device_route(&state, peer_key).is_some());
        assert!(left_service.own_device_route(&state, decode_public_key(&other.id)?).is_none());
    }
    let catalogue = ProviderBackend::new(left_service.clone());
    let roots = catalogue
        .roster(&left_owner, &mut requester_lease)
        .await
        .map_err(|e| format!("fresh catalogue: {e}"))?;
    let expected = [format!("{}_{}", left.account_id, right.device_id),
        format!("{}_{}", left.account_id, other.id)];
    if roots.len() != 2 || expected.iter().any(|id| roots.iter().filter(|r| r["id"] == *id).count() != 1)
        || roots.iter().any(|r|r["name"] != host_row.name)
    {
        return Err("actual typed linked canonical roster or distinct same-name peer changed".into());
    }
    eprintln!("ACTUAL_CANONICAL_DEVICE_ROSTER_ONE_LIVE_ALIAS_DISTINCT_OFFLINE");
    drop(catalogue);
    let requester = ProviderBackend::new(left_service.clone());
    let roots = requester
        .roster(&left_owner, &mut requester_lease)
        .await
        .map_err(|e| format!("fresh write roster: {e}"))?;
    if roots.len() != 2 || expected.iter().any(|id| roots.iter().filter(|r| r["id"] == *id).count() != 1) {
        return Err("actual write original canonical roster changed".into());
    }
    let expected = (0..262144).map(|v| (v * 17) as u8).collect::<Vec<_>>();
    let query = json!({"op":"write","id":"owned_item","offset":0,"hex":hex::encode(&expected)});
    let owned = pair.pair().root().join("native-myfm-fixture-file");
    // Exact test-owned opaque item, no application path in the query.
    let worker = async {
        let incoming = host
            .await_incoming(&right_owner, &mut host_lease)
            .await
            .map_err(|e| format!("actual host receive: {e}"))?
            .ok_or("actual native host did not receive original write")?;
        if incoming.operation != query {
            return Err("actual original host operation changed".into());
        }
        let (local, raw) = wire::host_query(incoming.operation.clone())?;
        if local.get("hex").is_some() || raw != expected {
            return Err("actual native raw host payload differs".into());
        }
        host.check_incoming(&right_owner, &incoming.context, &mut host_lease)
            .await?;
        std::fs::write(&owned, &raw).map_err(|e| e.to_string())?;
        let reply = wire::host_reply(
            &incoming.operation,
            json!({"written":raw.len()}),
            Vec::new(),
        )?;
        host.settle(&right_owner, &incoming.context, reply, &mut host_lease)
            .await
            .map_err(|e| e.reason)?;
        host.release_host(&right_owner).await;
        Ok::<(), String>(())
    };
    let request = requester.exchange(
        &left_owner,
        &right.device_id,
        &query,
        Instant::now() + OP_LIMIT,
        &mut requester_lease,
    );
    let (received, worker) = tokio::join!(request, worker);
    worker?;
    if received.map_err(|e| format!("actual requester write: {}", e.reason))?["written"] != 262144 {
        return Err("actual native write receipt changed".into());
    }
    if std::fs::read(&owned).map_err(|e| e.to_string())? != expected {
        return Err("actual native fixture write differs".into());
    }
    // Actual already-Open session: replacing the canonical registration
    // and restoring identical metadata cannot refresh the original binding.
    // Existing guarded queue hook must refuse before the first fragment,
    // and precise original-only terminal cleanup must still retire it.
    let active =
        super::provider::Pinned::capture(&left_service, left_owner.clone(), &mut requester_lease)
            .await?;
    let accepting_owner =
        super::provider::Pinned::capture(&right_service, right_owner.clone(), &mut host_lease)
            .await?;
    let (session, route) = active
        .open(
            &left_service,
            &right.device_id,
            Instant::now() + OP_LIMIT,
            &mut requester_lease,
        )
        .await?;
    let incoming = tokio::time::timeout(OP_LIMIT, async {
        loop {
            let requested = {
                let state = right_service.state.lock().await;
                state
                    .sessions
                    .iter()
                    .find(|s| s.id == session.id && s.status == SessionStatus::Requested)
                    .cloned()
            };
            if let Some(requested) = requested {
                return requested;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "actual active registration fixture host request unobserved")?;
    let accepted = accepting_owner
        .accept(
            &right_service,
            &incoming,
            Instant::now() + OP_LIMIT,
            &mut host_lease,
        )
        .await?;
    let ctx = tokio::time::timeout(OP_LIMIT, async {
        loop {
            let open = {
                let state = left_service.state.lock().await;
                state
                    .sessions
                    .iter()
                    .any(|s| s.id == session.id && s.status == SessionStatus::Open)
            };
            if open {
                return active
                    .current_context(
                        &left_service,
                        &session,
                        &right.device_id,
                        true,
                        route.generation,
                        &mut requester_lease,
                    )
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "actual active registration fixture open unobserved")??;
    for display in ["MySync (fixture revision)", "MySync"] {
        if !matches!(
            left_service
                .handle(
                    super::APP,
                    Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                        display_name: display.into(),
                        protocols: vec![super::PROTOCOL.into()]
                    })
                )
                .await,
            Response::App(_)
        ) {
            return Err("actual replacement registration failed".into());
        }
    }
    let mut opened = session.clone();
    opened.status = SessionStatus::Open;
    let framed = wire::peer_frame(&query)?;
    let denied = left_service
        .send_mysync_folder_payload_admitted(&opened, &route, &framed, &ctx, |state| {
            super::live(&mut requester_lease)?;
            active.stored_route(&left_service, state, &opened, &right.device_id, true)
        })
        .await;
    if !denied.is_err_and(|(possible, error)| {
        !possible && error == "Original folder application registration revision changed"
    }) {
        return Err(
            "actual active stale registration did not reject before original payload commit".into(),
        );
    }
    {
        let state = right_service.state.lock().await;
        if state.events.get(super::APP).into_iter().flatten().any(|r| {
            matches!(r.event.as_ref(),
            Event::SessionData{session_id,..} if session_id==&session.id)
        }) {
            return Err("actual stale active registration delivered forbidden payload".into());
        }
    }
    active
        .retire_local(&left_service, &opened, &right.device_id, true, &route)
        .await?;
    {
        let state = left_service.state.lock().await;
        if !state
            .sessions
            .iter()
            .any(|s| s.id == session.id && s.status == SessionStatus::Closed)
        {
            return Err("actual stale active original session not retired".into());
        }
    }
    let _ = accepting_owner
        .retire_local(
            &right_service,
            &accepted.session,
            &left.device_id,
            false,
            &accepted.peer,
        )
        .await;
    eprintln!("actual_native_folder_active_registration_stale_no_payload=true exact_cleanup=true");
    // A retired original local lease must refuse before any second operation.
    requester_lease.live = false;
    let retired = ProviderBackend::new(left_service);
    if !retired
        .roster(&left_owner, &mut requester_lease)
        .await
        .is_err_and(|error| error == "Original folder application retired")
    {
        return Err("actual retired original local lease admitted roster".into());
    }
    Ok(())
}
#[tokio::test]
#[ignore = "actual private encrypted linked pair; no user account/device; explicit qualification lane"]
async fn actual_native_myfm_broad_rw_exact_raw_receipt_and_retired_owner() {
    let mut pair = OwnedMeshPair::new().expect("owned MyFM provider pair");
    let result = tokio::time::timeout(Duration::from_secs(120), exercise(&mut pair)).await;
    let cleaned = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(cleaned, Ok(Ok(()))),
        "native MyFM fixture cleanup not confirmed: {cleaned:?}"
    );
    assert!(
        matches!(result, Ok(Ok(()))),
        "native MyFM fixture failed: {result:?}"
    );
}
