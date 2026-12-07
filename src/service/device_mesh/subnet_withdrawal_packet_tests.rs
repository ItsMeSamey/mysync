//! Selected real Provider/packet tests for local withdrawal. No native helper.
use super::*;
use crate::service::device_mesh::store::Fault;
use crate::service::{DeviceMeshController, DeviceSubnetWithdrawalError};
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileEvidence {
    bytes: Vec<u8>,
    device: u64,
    inode: u64,
}
fn file(path: &Path) -> Result<Option<FileEvidence>> {
    match std::fs::File::open(path) {
        Ok(mut file) => {
            use std::io::Read;
            let metadata = file.metadata().map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            Ok(Some(FileEvidence {
                bytes,
                device: metadata.dev(),
                inode: metadata.ino(),
            }))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}
fn desired_files(service: &CenteralService) -> Result<[Option<FileEvidence>; 2]> {
    let dir = service.base_path.join(store::DIRECTORY);
    Ok([
        file(&dir.join("subnet.json"))?,
        file(&dir.join("subnet.next"))?,
    ])
}
fn endpoint_files(service: &CenteralService) -> Result<[Option<FileEvidence>; 2]> {
    let dir = service.base_path.join(store::DIRECTORY);
    Ok([
        file(&dir.join("checkpoint.json"))?,
        file(&dir.join("caller.json"))?,
    ])
}
async fn configure(pair: &mut OwnedMeshPair) -> Result<()> {
    pair.setup_runtime_pair().await?;
    for index in 0..2 {
        let controller = pair.controller(index)?;
        let service = pair.service(index)?;
        let remote = pair.pair().side(1 - index)?.device_id.clone();
        controller
            .enable_subnet_setup(controller.review_subnet_setup(&remote).await?)
            .await?;
        controller
            .initialize_subnet_packet_addresses(
                controller.review_subnet_packet_addresses(&remote).await?,
            )
            .await?;
        let app = controller.subnet_packet_registration();
        require(
            matches!(
                service
                    .handle(
                        &app.id,
                        Request::RegisterApp(AppRegistration {
                            display_name: app.display_name,
                            protocols: app.protocols,
                        })
                    )
                    .await,
                Response::App(_)
            ),
            "explicit packet registration failed",
        )?;
    }
    // Give the future withdrawing side unrelated, actually authenticated saved
    // observations and a grant, so preservation is not merely an empty-policy check.
    let c = pair.controller(0)?;
    let r = pair.controller(1)?;
    let cid = pair.pair().side(0)?.device_id.clone();
    let rid = pair.pair().side(1)?.device_id.clone();
    let reverse = "192.168.50.0/24".parse().map_err(|_| "reverse prefix")?;
    let revision = advertise(&c, &rid, reverse).await?;
    c.send_saved_subnet_publication(&rid, revision).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(review) = r.review_subnet_prefix(&cid, reverse).await
                && review.advertisement_revision()? == revision
            {
                return Ok::<_, String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "reverse authenticated publication was not observed")??;
    r.approve_subnet_prefix(r.review_subnet_prefix(&cid, reverse).await?)
        .await?;
    Ok(())
}
async fn advertise(
    controller: &DeviceMeshController,
    remote: &str,
    prefix: Ipv4Prefix,
) -> Result<u64> {
    let review = controller
        .review_subnet_publication(
            remote,
            vec![prefix],
            crate::service::unix_millis() + 600_000,
        )
        .await?;
    let revision = review.publication()?.revision;
    controller.save_subnet_publication(review).await?;
    Ok(revision)
}
async fn close_session(
    cs: &CenteralService,
    rs: &CenteralService,
    session: &SessionRecord,
) -> Result<()> {
    require(
        matches!(
            cs.handle(
                codec::APP,
                Request::CloseSession {
                    session_id: session.id.clone()
                }
            )
            .await,
            Response::Applied
        ),
        "ordinary original session close failed",
    )?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if rs
                .state
                .lock()
                .await
                .sessions
                .iter()
                .any(|row| row.id == session.id && row.status == SessionStatus::Closed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "original remote session closure not observed".to_owned())
}
async fn fault_case(
    pair: &OwnedMeshPair,
    fault: Fault,
    sequence: u64,
    namespace: &str,
    pending_fault: &mut bool,
) -> Result<()> {
    let c = pair.controller(0)?;
    let r = pair.controller(1)?;
    let cs = pair.service(0)?;
    let rs = pair.service(1)?;
    let cid = pair.pair().side(0)?.device_id.clone();
    let rid = pair.pair().side(1)?.device_id.clone();
    let prefix = "192.168.40.0/24".parse().map_err(|_| "prefix")?;
    let revision = advertise(&r, &cid, prefix).await?;
    r.send_saved_subnet_publication(&cid, revision).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(review) = c.review_subnet_prefix(&rid, prefix).await
                && review.advertisement_revision()? == revision
            {
                return Ok::<_, String>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| "current advertisement was not observed")??;
    let grant = c
        .approve_subnet_prefix(c.review_subnet_prefix(&rid, prefix).await?)
        .await?
        .grant_revision
        .ok_or("grant missing")?;
    c.select_subnet_grants(&rid, &[grant], c.subnet_status().await?.checkpoint_revision)
        .await?;
    let session = open_session(
        pair,
        (&c, &r),
        (&cs, &rs),
        (&cid, &rid),
        prefix,
        grant,
        SessionOperationId {
            namespace: namespace.into(),
            sequence,
        },
    )
    .await?;
    let router = r
        .start_subnet_packet_session(
            r.review_subnet_packet_session(&cid, &session.id, prefix, grant, false)
                .await?,
        )
        .await?;
    let client = c
        .start_subnet_packet_session(
            c.review_subnet_packet_session(&rid, &session.id, prefix, grant, true)
                .await?,
        )
        .await?;
    wait_ready(&client, &router).await?;
    let outbound = packet(
        client.peer.reviewed.terms.consumer_address,
        "192.168.40.7".parse().map_err(|_| "destination")?,
    );
    client.send_packet(outbound.clone()).await?;
    let held = receive(&router).await?;
    require(
        held.bytes() == outbound && router.status()?.in_flight > 0 && !router.status()?.stopping,
        "fixture did not retain an admitted actual packet",
    )?;
    let owner = rs
        .mesh
        .caller_owner()?
        .ok_or("original router owner missing")?;
    let previous = {
        let state = rs.state.lock().await;
        owner
            .subnet_checkpoint_locked(&rs, &state)?
            .ok_or("original checkpoint missing")?
    };
    require(
        previous.policy().grants().next().is_some() && previous.observations().next().is_some(),
        "fixture lacks unrelated actual saved grant/observation to preserve",
    )?;
    let review = r
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("withdrawal review missing")?;
    let tombstone = review.publication()?;
    let publication = Publication::withdraw(tombstone.revision).map_err(|e| format!("{e:?}"))?;
    let expected = previous.with_publication(publication.clone())?;
    let before = desired_files(&rs)?;
    let endpoints = endpoint_files(&rs)?;
    require(before[1].is_none(), "fixture began with unresolved staging")?;
    owner.inject_subnet_save_fault(fault)?;
    *pending_fault = true;
    let result = r.save_local_subnet_withdrawal(review.clone()).await;
    require(
        matches!(&result, Err(DeviceSubnetWithdrawalError::PersistenceUncertain(error))
        if error.contains("injected mesh checkpoint durability failure")),
        "Store fault did not return typed persistence uncertainty",
    )?;
    require(
        router.status()?.stopping && router.status()?.in_flight > 0,
        "uncertain withdrawal did not close admission while retaining the original packet",
    )?;
    require(
        router
            .send_packet(packet(
                "192.168.40.7".parse().map_err(|_| "source")?,
                client.peer.reviewed.terms.consumer_address,
            ))
            .await
            .is_err(),
        "uncertain withdrawal admitted a new original-lease send",
    )?;
    let uncertain = desired_files(&rs)?;
    let staged = if fault == Fault::BeforeRename {
        require(
            uncertain[0] == before[0],
            "BeforeRename changed original durable file",
        )?;
        uncertain[1]
            .as_ref()
            .ok_or("BeforeRename lost staged bytes")?
    } else {
        require(
            uncertain[1].is_none() && uncertain[0] != before[0],
            "AfterRename did not retain its committed file",
        )?;
        uncertain[0]
            .as_ref()
            .ok_or("AfterRename lost committed bytes")?
    };
    let intended = staged.clone();
    let wire: serde_json::Value =
        serde_json::from_slice(&intended.bytes).map_err(|e| e.to_string())?;
    let previous_hash: [u8; 32] =
        Sha256::digest(&before[0].as_ref().ok_or("old file absent")?.bytes).into();
    let publication_bytes = publication.encode().map_err(|e| format!("{e:?}"))?;
    require(
        wire["previous"] == serde_json::to_value(previous_hash).map_err(|e| e.to_string())?
            && wire["checkpoint"]["revision"] == serde_json::json!(expected.revision())
            && wire["checkpoint"]["publication"]
                .as_str()
                .map(str::as_bytes)
                == Some(publication_bytes.as_slice()),
        "uncertain bytes do not name the exact predecessor and reviewed tombstone",
    )?;
    require(
        r.subnet_status().await.is_err(),
        "uncertain durability reported a readable saved checkpoint",
    )?;
    require(
        matches!(
            r.save_local_subnet_withdrawal(review).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "consumed uncertain commit was replayed",
    )?;
    require(
        desired_files(&rs)? == uncertain && endpoint_files(&rs)? == endpoints,
        "refusal removed or replaced original write evidence",
    )?;
    let recovered = r.recover_subnet_policy().await?;
    require(
        recovered.publication == Some(tombstone)
            && recovered.checkpoint_revision == expected.revision(),
        "recovery did not return the exact reviewed withdrawal",
    )?;
    {
        let state = rs.state.lock().await;
        require(
            owner.subnet_checkpoint_locked(&rs, &state)? == Some(expected),
            "recovery changed unrelated policy or observations",
        )?;
    }
    require(
        desired_files(&rs)? == [Some(intended), None] && endpoint_files(&rs)? == endpoints,
        "recovery did not retain exact intended bytes and inode",
    )?;
    *pending_fault = false;
    require(
        router.status()?.stopping && router.status()?.in_flight > 0,
        "durable recovery reopened admission or erased original packet debt",
    )?;
    let stop = router.stop();
    tokio::pin!(stop);
    require(
        tokio::time::timeout(Duration::from_millis(20), &mut stop)
            .await
            .is_err(),
        "original worker joined while its admitted packet was retained",
    )?;
    drop(held);
    tokio::time::timeout(Duration::from_secs(5), &mut stop)
        .await
        .map_err(|_| "original router packet worker did not join")??;
    client.stop().await?;
    require(
        router.status()?.in_flight == 0
            && router.status()?.stopping
            && client.status()?.in_flight == 0,
        "ordinary packet release and worker join left counts",
    )?;
    close_session(&cs, &rs, &session).await?;
    Ok(())
}
async fn turnover_cases(pair: &OwnedMeshPair) -> Result<()> {
    let c = pair.controller(0)?;
    let r = pair.controller(1)?;
    let cs = pair.service(0)?;
    let rs = pair.service(1)?;
    let cid = pair.pair().side(0)?.device_id.clone();
    let rid = pair.pair().side(1)?.device_id.clone();
    let account = pair.pair().side(1)?.account_id.clone();
    let prefix = "192.168.40.0/24".parse().map_err(|_| "prefix")?;
    advertise(&c, &rid, prefix).await?;
    advertise(&r, &cid, prefix).await?;
    let owners = [
        cs.mesh.caller_owner()?.ok_or("consumer owner absent")?,
        rs.mesh.caller_owner()?.ok_or("router owner absent")?,
    ];
    require(
        !Arc::ptr_eq(&owners[0], &owners[1])
            && cs.persistent_forward_instance != rs.persistent_forward_instance,
        "fixture did not provide distinct actual Provider and Owner instances",
    )?;
    let before_c = desired_files(&cs)?;
    let before_r = desired_files(&rs)?;
    let foreign = r
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    require(
        matches!(
            c.save_local_subnet_withdrawal(foreign).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "different actual Provider/device/Owner accepted the original review",
    )?;
    require(
        desired_files(&cs)? == before_c && desired_files(&rs)? == before_r,
        "cross-Provider refusal changed either owned checkpoint",
    )?;
    let stopped_epoch = r
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    r.request_stop()?;
    require(
        matches!(
            r.save_local_subnet_withdrawal(stopped_epoch).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "public Stop did not invalidate the review's caller epoch",
    )?;
    require(
        desired_files(&rs)? == before_r,
        "epoch refusal wrote a tombstone",
    )?;
    // Actual persisted identity setters retire the original Owner permanently.
    // Restoration below preserves fixture data; it must not revive that Owner.
    let wrong_account = r
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    let retired_account_owner = r
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    let other_account = hex::encode(peeroxide::KeyPair::from_seed([19; 32]).public_key);
    require(other_account != account, "fixture account collision")?;
    rs.set_local_public_key(other_account).await?;
    let rejected_account = r.save_local_subnet_withdrawal(wrong_account).await;
    rs.set_local_public_key(account).await?;
    require(
        matches!(
            rejected_account,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "changed account accepted a withdrawal",
    )?;
    require(
        matches!(
            r.save_local_subnet_withdrawal(retired_account_owner).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ) && owners[1].status().admission_closed,
        "restoring identity revived a retired original Owner",
    )?;
    let wrong_device = c
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    let retired_device_owner = c
        .review_local_subnet_withdrawal()
        .await?
        .ok_or("review absent")?;
    let other_device = hex::encode(peeroxide::KeyPair::from_seed([23; 32]).public_key);
    require(
        other_device != cid && other_device != rid,
        "fixture device collision",
    )?;
    cs.set_current_device_identity(other_device).await?;
    let rejected_device = c.save_local_subnet_withdrawal(wrong_device).await;
    cs.set_current_device_identity(cid).await?;
    require(
        matches!(
            rejected_device,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ),
        "changed local device accepted a withdrawal",
    )?;
    require(
        matches!(
            c.save_local_subnet_withdrawal(retired_device_owner).await,
            Err(DeviceSubnetWithdrawalError::Precondition(_))
        ) && owners[0].status().admission_closed,
        "restoring local device revived a retired original Owner",
    )?;
    require(
        desired_files(&cs)? == before_c && desired_files(&rs)? == before_r,
        "identity turnover refusal changed durable subnet intent",
    )?;
    Ok(())
}
#[tokio::test]
#[ignore = "owned linked Providers, Store faults and real packet counts; sole selected runtime only"]
async fn actual_local_withdrawal_store_faults_close_admission_and_recover_exact_intent() {
    let mut pair = OwnedMeshPair::new().expect("owned fixture");
    let root = pair.pair().root().to_path_buf();
    let mut pending_fault = false;
    let exercise = {
        let future = async {
            configure(&mut pair).await?;
            let namespace = hex::encode(rand::random::<[u8; 16]>());
            fault_case(
                &pair,
                Fault::BeforeRename,
                1,
                &namespace,
                &mut pending_fault,
            )
            .await?;
            fault_case(&pair, Fault::AfterRename, 2, &namespace, &mut pending_fault).await?;
            turnover_cases(&pair).await
        };
        tokio::pin!(future);
        let guarded = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(value) => value,
                Err(_) => std::task::Poll::Ready(Err(
                    "withdrawal fixture panicked; original owners retained".into(),
                )),
            }
        });
        tokio::time::timeout(Duration::from_secs(120), guarded).await
    };
    let cleanup = tokio::time::timeout(Duration::from_secs(60), async {
        let mut errors = Vec::new();
        // Restore only exact fixture identities through ordinary persisted APIs,
        // including an exercise error/timeout between a setter and restoration.
        for index in 0..2 {
            if let (Ok(service), Ok(side)) = (pair.service(index), pair.pair().side(index)) {
                if let Err(error) = service.set_local_public_key(side.account_id.clone()).await {
                    errors.push(error);
                }
                if let Err(error) = service
                    .set_current_device_identity(side.device_id.clone())
                    .await
                {
                    errors.push(error);
                }
            }
        }
        for index in 0..2 {
            if let Ok(controller) = pair.controller(index) {
                // If the exercise stopped at a real injected write failure,
                // reconcile that original Store before ordinary owner cleanup.
                if index == 1
                    && pending_fault
                    && let Err(error) = controller.recover_subnet_policy().await
                {
                    errors.push(error);
                }
                if let Err(error) = controller.stop().await {
                    errors.push(error);
                }
            }
        }
        if let Err(error) = pair.cleanup().await {
            errors.push(error);
        }
        if errors.is_empty() {
            Ok::<_, String>(())
        } else {
            Err(errors.join("; "))
        }
    })
    .await;
    let remaining = pair.owned_remaining();
    let receipt = serde_json::json!({"exercise":format!("{exercise:?}"),"cleanup":format!("{cleanup:?}"),
        "remaining":remaining,"native_routes":false,"physical_lan":false,"transit_supported":false});
    let saved = std::fs::write(
        root.join("subnet-withdrawal-fault-result.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    );
    if !matches!(cleanup, Ok(Ok(()))) || !remaining.is_empty() {
        std::mem::forget(pair);
    }
    assert!(
        matches!(exercise, Ok(Ok(())))
            && matches!(cleanup, Ok(Ok(())))
            && remaining.is_empty()
            && saved.is_ok(),
        "owned withdrawal fixture {}: {receipt}",
        root.display()
    );
}
