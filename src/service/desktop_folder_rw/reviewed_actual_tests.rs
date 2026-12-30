// SPDX-License-Identifier: MIT
//! The existing synthetic approved Linux root descriptor and actual host
//! ticket fixture, now exercised by the direct native selected-read actor.
//! No physical user file, Android root or OS-principal claim in this test.
use super::super::actual_tests::Lease;
use super::*;
use crate::service::{
    folder_read_platform::guarded_requester_tests::{Host, owned_linux_root_proof},
    loopback_goodput::paired_fixture::OwnedMeshPair,
};
use centeral_sdk::{
    live_folder::{FolderReadOperation, FolderReadResult, ROOT_HANDLE},
    live_folder_policy::{FolderGrant, FolderPolicy, FolderPrincipal, FolderRights},
    protocol::ResourceKind,
};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    time::Duration,
};

fn fail(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn check(ok: bool, error: &'static str) -> R<()> {
    if ok { Ok(()) } else { Err(error.into()) }
}
async fn call(
    host: &mut Host,
    lease: &FolderReadLease,
    read: &mut OriginalRead,
    service: &CenteralService,
    owner: &ReviewedOwner,
    io: &mut Lease,
    operation: RequestOperation,
) -> R<Vec<FolderReadResult>> {
    let id = read.next;
    let session = read.session.id.clone();
    let (result, served) = tokio::join!(
        read.request(service, owner, io, id, operation, Instant::now() + OP_LIMIT),
        host.serve(lease, &session)
    );
    served?;
    result
}
async fn exercise(pair: &mut OwnedMeshPair) -> R<()> {
    pair.setup_runtime_pair().await?;
    let local = pair.pair().side(0)?;
    let remote = pair.pair().side(1)?;
    let host_service = pair.service(0)?;
    let service = pair.service(1)?;
    // Trusted owned fixture setup enters actual native registration and
    // resource handlers directly. Production raw TCP app fence remains
    // active; this is not a spoofed app network client or injected row.
    if !matches!(
        host_service
            .handle(
                APP,
                Request::RegisterApp(centeral_sdk::protocol::AppRegistration {
                    display_name: "Owned native reviewed".into(),
                    protocols: vec![folder::PROTOCOL.into()]
                })
            )
            .await,
        Response::App(_)
    ) {
        return Err("actual fixture host registration rejected".into());
    }
    let actual = {
        let state = host_service.state.lock().await;
        host_service
            .app_registration_binding(&state, APP)
            .map_err(|_| "actual fixture host binding invalid")?
            .ok_or("actual fixture host registration absent")?
    };
    loop {
        let observed = {
            let state = service.state.lock().await;
            service
                .app_registration_binding(&state, APP)
                .map_err(|_| "actual fixture visitor binding invalid")?
        };
        if observed.is_some_and(|observed| {
            observed.app == actual.app
                && observed.account_public_key == actual.account_public_key
                && observed.registration_revision == actual.registration_revision
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let Response::Resource(resource) = host_service
        .handle(
            APP,
            Request::RegisterResource(centeral_sdk::protocol::ResourceRegistration {
                id: "owned-native-reviewed".into(),
                display_name: "Owned native read".into(),
                kind: ResourceKind::BlobStore,
                metadata: BTreeMap::new(),
            }),
        )
        .await
    else {
        return Err("actual fixture resource registration rejected".into());
    };
    let source_dir = pair.pair().root().join("owned-native-reviewed-source");
    std::fs::create_dir(&source_dir).map_err(fail)?;
    std::fs::set_permissions(&source_dir, std::fs::Permissions::from_mode(0o700)).map_err(fail)?;
    let root = File::open(&source_dir).map_err(fail)?;
    let expected = (0..70001).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let mut source = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(source_dir.join("owned-source.bin"))
        .map_err(fail)?;
    source
        .write_all(&expected)
        .and_then(|_| source.sync_all())
        .map_err(fail)?;
    drop(source);
    root.sync_all().map_err(fail)?;
    let proof = owned_linux_root_proof(&root)?;
    let controller = pair
        .android_upload_test_runtime(0)?
        .folder_read_controller()?;
    let identity = FolderExportIdentity {
        id: hex::encode(rand::random::<[u8; 16]>()),
        revision: 1,
        account: local.account_id.clone(),
        device: local.device_id.clone(),
        app: APP.into(),
        resource: resource.key.clone(),
        public_key: resource.public_key.clone(),
        root_identity: hex::encode(rand::random::<[u8; 16]>()),
    };
    let mut review = controller
        .prepare_with_policy_root(identity.clone(), proof)
        .await?;
    review
        .preview_policy(FolderPolicy {
            version: 1,
            ceiling: FolderRights {
                read: true,
                write: false,
            },
            grants: vec![FolderGrant {
                principal: FolderPrincipal::Account {
                    account: remote.account_id.clone(),
                },
                rights: FolderRights {
                    read: true,
                    write: false,
                },
            }],
        })
        .await?;
    let lease = controller.approve(review).await?;
    let run=async{
        use centeral_sdk::read_wake::{Request as WakeRequest,Outcome,State,Reason};
        let mut io=Lease{live:true};
        let owner=ReviewedOwner::capture(&service,Owner{account:remote.account_id.clone(),local:remote.device_id.clone()},&mut io).await?;
        if cfg!(feature="reviewed-read-wake"){
        let wake_host=controller.attach_read_wake_host(&local.account_id,&local.device_id).await?;
        for stage in 0..3{
            let request=WakeRequest{request_id:hex::encode(rand::random::<[u8;16]>()),device_id:local.device_id.clone()};
            if stage==0{check(owner.catalog(&service,&mut io).await?.0.is_empty(),"native wake invented prior root")?;}
            let responding=async{
                let q=tokio::time::timeout(Duration::from_secs(12),async{
                    loop{if let Some(q)=wake_host.next().await?{return Ok::<_,String>(q);}}
                }).await.map_err(|_|"native reviewed wake not observed")??;
                check(q.request_id==request.request_id&&q.account==remote.account_id
                    &&q.requester_device==remote.device_id&&q.host_device==local.device_id,"native wake original owner changed")?;
                if stage==1{lease.publish().await?;}
                let mut observed=identity.clone();
                if stage==1{observed.root_identity=hex::encode(rand::random::<[u8;16]>());}
                wake_host.complete(&request.request_id,Outcome::new(State::Ready,Reason::VerifiedRoot),Some(&observed)).await
            };
            let query=service.read_wake.query_admitted(&service,request.clone(),|state|{
                owner.verify(&service,state)?;live(&mut io)
            });
            let (receipt,replied)=tokio::join!(query,responding);
            replied?;
            check(receipt.matches(&request)&&receipt.outcome==if stage==2{
                Outcome::new(State::Ready,Reason::VerifiedRoot)
            }else{Outcome::new(State::Unavailable,Reason::RootUnavailable)},"native wake exact root outcome changed")?;
            if stage==2{
                let duplicate=service.read_wake.query_admitted(&service,request.clone(),|state|{
                    owner.verify(&service,state)?;live(&mut io)
                }).await;
                check(duplicate.matches(&request)&&duplicate.outcome==Outcome::new(State::Unknown,Reason::DuplicateOriginal),
                    "native wake duplicate original replayed")?;
                check(tokio::time::timeout(Duration::from_millis(100),wake_host.next()).await.is_err(),
                    "native duplicate wake emitted host work")?;
            }
        }
        drop(wake_host);
        }else{lease.publish().await?;}
        // Real paired host alias admission immediately precedes reviewed
        // catalogue selection; an alias cannot duplicate the live route or
        // change the selected original root's account/device authority.
        let mut alias = {
            let state=service.state.lock().await;
            state.devices.iter().find(|d|d.id==local.device_id).unwrap().clone()
        };
        alias.id.make_ascii_uppercase();
        assert_ne!(alias.id,local.device_id);
        service.apply_device_sync(decode_public_key(&local.device_id)?,vec![alias]).await;
        let selected=loop{
            let (rows,peers)=owner.catalog(&service,&mut io).await?;
            check(peers.len()==1 && peers[0]["device_id"]==local.device_id,
                "actual reviewed canonical live peer duplicated or changed")?;
            if let Some(row)=rows.iter().find(|r|r.selection.resource==resource.key&&r.selection.descriptor.export_id==identity.id){
                check(rows.iter().filter(|r|r.selection.resource==resource.key&&r.selection.descriptor.export_id==identity.id).count()==1
                    && row.selection.descriptor.host_device==local.device_id
                    && row.selection.descriptor.host_account==local.account_id,
                    "actual reviewed canonical root authority changed")?;
                eprintln!("ACTUAL_CANONICAL_REVIEWED_PEER_ROOT_AUTHORITY");
                break row.selection.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let operation=SessionOperationId{namespace:hex::encode(rand::random::<[u8;16]>()),sequence:1};
        let mut host=Host::new(root);
        let accepting=async{
            loop{
                let batch=lease.wait_host_events(host.cursor,128,250).await?;
                host.cursor=batch.after_sequence;
                for e in batch.events{
                    if let Event::SessionRequested(row)=e.event{
                        if row.metadata.get("centeral.live_folder.export_id")==Some(&identity.id){
                            lease.accept_session(&row).await?;
                            return Ok::<(),String>(())
                        }
                    }
                }
            }
        };
        let (read,accepted)=tokio::join!(open(&service,&owner,&mut io,selected.clone(),operation.clone(),Instant::now()+OP_LIMIT),accepting);
        accepted?;
        let mut read=read?;
        let session=read.session.id.clone();
        // Direct actual legacy handler hooks exercise the native durable
        // ledger fence itself, not the outer TCP app rejection. No raw
        // transport admission is enabled by this owned fixture.
        let replay=service.handle(APP,Request::OpenSessionIdempotent{
            operation:operation.clone(),target:Target::device(local.device_id.clone()),protocol:folder::PROTOCOL.into(),
            transport:SessionTransport::ReliableStream,metadata:read.session.metadata.clone()
        }).await;
        check(matches!(replay,Response::Error{code,..} if code=="operation_reserved"),"legacy replay of native Open admitted or wrong denial")?;
        let checked=service.handle(APP,Request::CheckOwnAccountFolderReadIfCurrent{
            context:read.original.clone(),selected:selected.clone()
        }).await;
        check(matches!(checked,Response::Error{code,..} if code=="folder_original_owner_changed"),
            "legacy reviewed context adopted native original")?;
        let op=RequestOperation::Browse{operation:FolderReadOperation::List{directory:ROOT_HANDLE.into(),cursor:None}};
        let payload=FolderRequest{version:1,export_id:identity.id.clone(),export_revision:identity.revision,
            request_id:1,acknowledged_through:0,operation:op.clone()}.encode().map_err(fail)?;
        for denied in [
            service.handle(APP,Request::SessionWrite{session_id:session.clone(),payload:payload.clone()}).await,
            service.handle(APP,Request::WriteOwnAccountFolderReadIfCurrent{context:read.original.clone(),selected,payload}).await,
            service.handle(APP,Request::CloseSession{session_id:session.clone()}).await,
        ]{
            check(matches!(denied,Response::Error{code,..}if code=="folder_original_owner_changed"),
                "generic read/close adopted native original or wrong denial")?;
        }
        eprintln!("actual_native_reviewed_generic_ledger_open_read_write_close_refused");
        let rows=call(&mut host,&lease,&mut read,&service,&owner,&mut io,op).await?;
        let [FolderReadResult::Entries{entries,next_cursor:None}]=rows.as_slice()else{return Err("native reviewed list shape".into())};
        check(entries.len()==1&&entries[0].size==Some(expected.len() as u64),"native reviewed list size changed")?;
        let item=entries[0].handle.clone();
        let consumed=read.completed;read.acknowledge(&service,&owner,&mut io,consumed).await?;
        let rows=call(&mut host,&lease,&mut read,&service,&owner,&mut io,RequestOperation::OpenCopy{item:item.clone()}).await?;
        let [FolderReadResult::CopyOpened{descriptor}]=rows.as_slice()else{return Err("native reviewed open-copy shape".into())};
        check(descriptor.item==item&&descriptor.size==expected.len() as u64,"native reviewed copy descriptor changed")?;
        let descriptor=descriptor.clone();
        let consumed=read.completed;read.acknowledge(&service,&owner,&mut io,consumed).await?;
        let mut bytes=Vec::new();
        let mut offset=0;
        while offset<descriptor.size{
            let length=(descriptor.size-offset).min(32768)as u32;
            let rows=call(&mut host,&lease,&mut read,&service,&owner,&mut io,
                RequestOperation::ReadCopy{token:descriptor.token.clone(),offset,length}).await?;
            let end=offset+u64::from(length);
            for row in rows{
                let FolderReadResult::Chunk{offset:at,bytes:chunk,eof:false}=row else{return Err("native reviewed copy chunk shape".into())};
                check(at==offset,"native reviewed chunk offset changed")?;
                offset+=chunk.len()as u64;bytes.extend_from_slice(&chunk);
            }
            check(offset==end,"native reviewed chunk extent changed")?;
            let consumed=read.completed;read.acknowledge(&service,&owner,&mut io,consumed).await?;
        }
        let finish=call(&mut host,&lease,&mut read,&service,&owner,&mut io,
            RequestOperation::FinishCopy{token:descriptor.token.clone()}).await?;
        check(matches!(finish.as_slice(),[FolderReadResult::CopyComplete{completion}]if completion.matches(&descriptor)
            && completion.sha256==hex::encode(Sha256::digest(&bytes))),"native reviewed copy digest changed")?;
        let consumed=read.completed;read.acknowledge(&service,&owner,&mut io,consumed).await?;
        let close=call(&mut host,&lease,&mut read,&service,&owner,&mut io,
            RequestOperation::CloseCopy{token:descriptor.token.clone()}).await?;
        check(matches!(close.as_slice(),[FolderReadResult::CopyClosed{token}]if token==&descriptor.token),"native reviewed close-copy receipt changed")?;
        check(bytes==expected,"native reviewed exact bytes differ")?;
        let consumed=read.completed;read.acknowledge(&service,&owner,&mut io,consumed).await?;
        let close_host=async{
            let FolderMessage::Close{close}=host.message(&lease,&session).await? else{return Err("native reviewed wire Close missing".into())};
            check(close.acknowledged_through==host.observed&&close.export_id==identity.id
                && close.export_revision==identity.revision,"native reviewed explicit final ACK changed")?;
            host.settle_prefix(&lease,&session,close.acknowledged_through).await
        };
        let (closed,retired)=tokio::join!(read.cleanup(&service,&owner),close_host);
        retired?;
        check(closed,"native reviewed local closure unobserved")?;
        let state=service.state.lock().await;
        check(state.sessions.iter().any(|s|s.id==session&&s.status==SessionStatus::Closed)
            && session_operation::native_read_session(&state,APP,&session),"native reviewed terminal durable receipt changed")
    }.await;
    let joined = lease.stop_and_join().await;
    match (run, joined) {
        (Ok(()), Ok(proof)) => check(
            proof.identity() == &identity,
            "native reviewed host cleanup identity changed",
        ),
        (Err(error), Ok(_)) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(join)) => Err(format!("{error}; native reviewed cleanup: {join}")),
    }
}
#[tokio::test]
#[ignore = "actual synthetic approved owned paired descriptor and native read actor; no physical user data"]
async fn actual_native_myfm_reviewed_copy_ack_and_legacy_adoption_refusal() {
    let mut pair = OwnedMeshPair::new().expect("native reviewed pair");
    let run = tokio::time::timeout(Duration::from_secs(180), exercise(&mut pair)).await;
    let closed = tokio::time::timeout(Duration::from_secs(75), pair.cleanup()).await;
    assert!(
        matches!(closed, Ok(Ok(()))),
        "native reviewed cleanup not observed: {closed:?}"
    );
    assert!(
        matches!(run, Ok(Ok(()))),
        "native reviewed actor failed: {run:?}"
    );
}
