//! Synthetic owned Linux descriptor host through real platform lease + encrypted
//! own-account requester. Not a SAF provider or production Android mount proof.
use super::*;
use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
use centeral_sdk::{
    live_folder::{FolderEntry, FolderReadResult, MAX_CHUNK_BYTES, ROOT_HANDLE},
    live_folder_request::{CopyComplete, CopyDescriptor, FolderMessage, FolderRequester,
        FolderRequest, RequestContext, RequestDecoder, RequestOperation},
    live_folder_policy::{FolderGrant, FolderPolicy, FolderPrincipal, FolderRights},
    protocol::{Event, SessionOperationId, SessionStatus, SessionTransport, Target, OwnAccountFolderContext, ResourceKind},
};
use rustix::fs::{open,openat,Mode,OFlags};
use std::{collections::BTreeMap,fs::{File,OpenOptions},io::{Read,Write},os::unix::fs::{MetadataExt,OpenOptionsExt,PermissionsExt},
    path::Path,sync::Arc,time::Duration};
const APP:&str="centeral.shared-folders";
fn fail(error:impl std::fmt::Display)->String{error.to_string()}
fn sdk<T>(result:centeral_sdk::Result<T>)->Result<T>{result.map_err(fail)}
fn check(ok:bool, reason:&'static str)->Result<()>{if ok{Ok(())}else{Err(reason.into())}}
fn flush_dir(path:&Path)->Result<()>{File::open(path).and_then(|f|f.sync_all()).map_err(fail)}
fn owned_dir(path:&Path)->Result<File>{
    std::fs::create_dir(path).map_err(fail)?;
    std::fs::set_permissions(path,std::fs::Permissions::from_mode(0o700)).map_err(fail)?;
    Ok(File::from(open(path,OFlags::RDONLY|OFlags::DIRECTORY|OFlags::NOFOLLOW|OFlags::CLOEXEC,Mode::empty()).map_err(fail)?))
}
// Test-only actual owned Linux descriptor proof. Use existing private
// FolderPolicyRootProof field here, never broaden a production constructor.
pub(in crate::service) fn owned_linux_root_proof(root:&File)->Result<FolderPolicyRootProof>{
    let metadata=root.metadata().map_err(fail)?;
    check(metadata.is_dir(),"Owned root is not directory")?;
    Ok(FolderPolicyRootProof{digest:hex::encode(Sha256::digest(serde_json::to_vec(&("owned-linux-root-test",metadata.dev(),metadata.ino())).map_err(fail)?))})
}
fn stamp(file:&File)->Result<(u64,u64,u64,i64,i64,i64,i64)>{
    let m=file.metadata().map_err(fail)?;
    check(m.is_file(),"Owned exact source is not regular")?;
    Ok((m.dev(),m.ino(),m.len(),m.mtime(),m.mtime_nsec(),m.ctime(),m.ctime_nsec()))
}
pub(in crate::service) struct Host {
    root:File, source:Option<File>, original_stamp:Option<(u64,u64,u64,i64,i64,i64,i64)>,
    descriptor:Option<CopyDescriptor>, digest:Sha256, offset:u64, complete:bool,
    pub(in crate::service) cursor:u64, decoder:RequestDecoder, pub(in crate::service) observed:u64,
    paged_entries:Option<Vec<FolderEntry>>,next_page:Option<usize>,
}
impl Host {
    pub(in crate::service) fn new(root:File)->Self{Self{root,source:None,original_stamp:None,descriptor:None,
        digest:Sha256::new(),offset:0,complete:false,cursor:0,decoder:RequestDecoder::default(),observed:0,paged_entries:None,next_page:None}}
    fn file(&self)->Result<File>{
        Ok(File::from(openat(&self.root,"owned-source.bin",OFlags::RDONLY|OFlags::NOFOLLOW|OFlags::CLOEXEC,Mode::empty()).map_err(fail)?))
    }
    pub(in crate::service) async fn message(&mut self,lease:&FolderReadLease,session:&str)->Result<FolderMessage>{
        loop{
            let batch=lease.wait_host_events(self.cursor,128,250).await?;
            self.cursor=batch.after_sequence;
            for event in batch.events{
                if let Event::SessionData{session_id,payload}=event.event{
                    if session_id!=session{continue}
                    let mut frames=sdk(self.decoder.push(&payload))?;
                    if frames.is_empty(){continue}
                    check(frames.len()==1,"Owned read request unexpectedly coalesced")?;
                    return Ok(frames.remove(0));
                }
            }
        }
    }
    pub(in crate::service) async fn settle_prefix(&self,lease:&FolderReadLease,session:&str,through:u64)->Result<()>{
        if through==0{return Ok(())}
        check(matches!(lease.retire(session,through).await?,
            FolderRetirementOutcome::Acknowledged(receipt) if receipt.through_request==through),
            "Owned consumed prefix retirement not acknowledged")
    }
    pub(in crate::service) async fn serve(&mut self,lease:&FolderReadLease,session:&str)->Result<()>{
        let FolderMessage::Request{request:FolderRequest{request_id,export_id,export_revision,acknowledged_through,operation,..}}=self.message(lease,session).await? else{return Err("Owned typed request absent".into())};
        check(request_id==self.observed+1&&acknowledged_through==self.observed&&export_id==lease.identity().id&&export_revision==lease.identity().revision,
            "Owned original native request/ACK lineage changed")?;
        self.settle_prefix(lease,session,acknowledged_through).await.map_err(|e|format!("prefix_settle: {e}"))?;
        let operation=sdk(operation.provider_operation())?;
        let ticket=lease.begin(session.into(),request_id,operation.clone()).await.map_err(|e|format!("ticket_begin: {e}"))?;
        let (admitted,_)=lease.admit_io(&ticket.id).await.map_err(|e|format!("ticket_admit: {e}"))?;
        check(admitted.operation==operation&&admitted.request_id==request_id,"Owned actual native ticket changed")?;
        lease.watch(&ticket.id).await?;
        let mut output=Vec::new();
        // Every actual descriptor operation below is outside native state locks.
        match operation {
            FolderReadOperation::List{directory,cursor} if directory==ROOT_HANDLE=>{
                if let Some(entries)=&self.paged_entries{
                    // Synthetic source fixture uses actual owned descriptor
                    // entries gathered once, with exact retained opaque page
                    // continuation. No production Android paging claim.
                    let start=match cursor{
                        None=>0,
                        Some(cursor)=>{
                            let at=self.next_page.ok_or("Owned page cursor not current")?;
                            check(cursor==format!("owned-page-{at}"),"Owned page cursor changed")?;at
                        }
                    };
                    check(start<entries.len(),"Owned page range outside root")?;
                    let end=(start+wire::MAX_ENTRIES).min(entries.len());
                    self.next_page=(end<entries.len()).then_some(end);
                    output.push(FolderReadResult::Entries{entries:entries[start..end].to_vec(),
                        next_cursor:self.next_page.map(|at|format!("owned-page-{at}"))});
                }else{
                    check(cursor.is_none(),"Owned unexpected unpaged cursor")?;
                    let file=self.file()?;let size=stamp(&file)?.2;
                    output.push(FolderReadResult::Entries {entries:vec![FolderEntry{
                        handle:"owned-item".into(),name:"owned-source.bin".into(),directory:false,size:Some(size)}],next_cursor:None});
                }
            }
            FolderReadOperation::Stat{item} if item=="owned-item"=>{
                let file=self.file()?;let size=stamp(&file)?.2;
                output.push(FolderReadResult::Stat{entry:FolderEntry{handle:item,name:"owned-source.bin".into(),directory:false,size:Some(size)}});
            }
            FolderReadOperation::OpenCopy{item} if item=="owned-item"&&self.source.is_none()&&self.descriptor.is_none()=>{
                let file=self.file()?;let actual=stamp(&file)?;
                let descriptor=CopyDescriptor{token:hex::encode(rand::random::<[u8;16]>()),item,version:hex::encode(rand::random::<[u8;16]>()),size:actual.2};
                self.source=Some(file);self.original_stamp=Some(actual);self.descriptor=Some(descriptor.clone());
                output.push(FolderReadResult::CopyOpened{descriptor});
            }
            FolderReadOperation::ReadCopy{token,offset,length}=>{
                let descriptor=self.descriptor.as_ref().ok_or("Owned original descriptor absent")?;
                let file=self.source.as_mut().ok_or("Owned original source absent")?;
                check(!self.complete&&token==descriptor.token&&offset==self.offset&&u64::from(length)<=descriptor.size-offset,
                    "Owned exact range changed")?;
                check(Some(stamp(file)?)==self.original_stamp,"Owned source changed")?;
                let mut left=length as usize;
                while left>0{
                    lease.watch(&ticket.id).await?;
                    let mut bytes=vec![0;left.min(MAX_CHUNK_BYTES)];
                    file.read_exact(&mut bytes).map_err(fail)?;
                    check(Some(stamp(file)?)==self.original_stamp,"Owned source changed during read")?;
                    let before=self.offset;self.offset+=bytes.len() as u64;left-=bytes.len();
                    self.digest.update(&bytes);
                    output.push(FolderReadResult::Chunk{offset:before,bytes,eof:false});
                }
            }
            FolderReadOperation::FinishCopy{token}=>{
                let descriptor=self.descriptor.as_ref().ok_or("Owned descriptor absent")?;
                let mut file=self.source.take().ok_or("Owned original source absent")?;
                check(!self.complete&&token==descriptor.token&&self.offset==descriptor.size&&Some(stamp(&file)?)==self.original_stamp,
                    "Owned finish original changed")?;
                let mut eof=[0;1];check(file.read(&mut eof).map_err(fail)?==0&&Some(stamp(&file)?)==self.original_stamp,
                    "Owned source EOF/version changed")?;
                drop(file);self.complete=true;
                output.push(FolderReadResult::CopyComplete{completion:CopyComplete{token,version:descriptor.version.clone(),
                    size:descriptor.size,sha256:hex::encode(self.digest.clone().finalize()),eof:true}});
            }
            FolderReadOperation::CloseCopy{token}=>{
                let descriptor=self.descriptor.take().ok_or("Owned close descriptor absent")?;
                check(self.complete&&token==descriptor.token&&self.source.is_none(),"Owned original descriptor not settled")?;
                output.push(FolderReadResult::CopyClosed{token});
            }
            _=>return Err("Owned unexpected read operation".into()),
        }
        for (index,result) in output.into_iter().enumerate(){
            lease.watch(&ticket.id).await.map_err(|e|format!("output_watch: {e}"))?;
            lease.output(ticket.id.clone(),index as u64+1,result).await.map_err(|e|format!("output_submit: {e}"))?;
            // The native output method returns an original pending receipt.
            // Join each actual output before next output, not only the range end.
            lease.join_output(&ticket.id).await.map_err(|e|format!("output_join: {e}"))?;
            let receipt=lease.get(&ticket.id).await?;
            check(receipt.provider_outputs_settled&&receipt.outputs.last().is_some_and(|row|
                row.sequence==index as u64+1&&row.settlement==wire::FolderOutputSettlement::Written),
                "Owned original output not written and joined")?;
        }
        let settled=lease.get(&ticket.id).await?;
        check(settled.completed&&settled.provider_outputs_settled&&settled.admission==wire::FolderReadAdmission::Closed,
            "Owned native terminal output did not close and join")?;
        eprintln!("owned_read_terminal_request_joined={request_id}");
        self.observed=request_id;
        Ok(())
    }
}
async fn request(host:&mut Host,lease:&FolderReadLease,requester:&mut FolderRequester,session:&str,
    operation:RequestOperation)->Result<(u64,Vec<FolderReadResult>)>{
    let expected=sdk(requester.next_request_id())?;
    check(expected==host.observed+1,"Owned next request differs")?;
    let (result,served)=tokio::join!(requester.request(operation,Duration::from_secs(30)),host.serve(lease,session));
    served?;let (id,results)=sdk(result)?;check(id==expected,"Owned actual request ID changed")?;
    Ok((id,results))
}
async fn transfer(pair:&mut OwnedMeshPair)->Result<()>{
    pair.setup_runtime_pair().await?;
    let local=pair.pair().side(0)?;let remote=pair.pair().side(1)?;
    let host_client=pair.pair().client(0,APP).await?;
    let visitor=Arc::new(sdk(pair.pair().client(1,APP).await?.pin_provider_generation().await)?);
    sdk(host_client.register_app("Owned guarded read",vec![wire::PROTOCOL.into()]).await)?;
    let host_registration=sdk(host_client.app_registration_binding().await)?.ok_or("Owned registration absent")?;
    let registration=loop{
        if let Some(observed)=sdk(visitor.app_registration_binding().await)?{
            if observed.app==host_registration.app&&observed.account_public_key==host_registration.account_public_key&&observed.registration_revision==host_registration.registration_revision{break observed}
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let resource=sdk(host_client.register_resource("owned-read-fixture","Owned reviewed read",ResourceKind::BlobStore,BTreeMap::new()).await)?;
    let source_dir=pair.pair().root().join("owned-guarded-read-source");
    let root=owned_dir(&source_dir)?;
    let expected:Vec<u8>=(0..70001).map(|i|(i%251) as u8).collect();
    let mut source=OpenOptions::new().create_new(true).write(true).mode(0o600).open(source_dir.join("owned-source.bin")).map_err(fail)?;
    source.write_all(&expected).and_then(|_|source.sync_all()).map_err(fail)?;drop(source);root.sync_all().map_err(fail)?;
    // Actual owned Linux root descriptor, never a fake SAF URI/proof.
    let proof=owned_linux_root_proof(&root)?;
    let controller=pair.android_upload_test_runtime(0)?.folder_read_controller()?;
    let identity=FolderExportIdentity{id:hex::encode(rand::random::<[u8;16]>()),revision:1,
        account:local.account_id.clone(),device:local.device_id.clone(),app:APP.into(),resource:resource.key.clone(),public_key:resource.public_key.clone(),
        root_identity:hex::encode(rand::random::<[u8;16]>())};
    let mut review=controller.prepare_with_policy_root(identity.clone(),proof).await?;
    // Explicit account-wide owned fixture read, NOT a peer-exclusive permission.
    review.preview_policy(FolderPolicy{version:1,ceiling:FolderRights{read:true,write:false},
        grants:vec![FolderGrant{principal:FolderPrincipal::Account{account:remote.account_id.clone()},rights:FolderRights{read:true,write:false}}]}).await?;
    let lease=controller.approve(review).await?;
    let run=async{
        lease.publish().await?;
        let selected=loop{
            let found=sdk(visitor.folder_exports().await)?.into_iter().filter(|row|
                row.resource.key==resource.key&&row.resource.public_key==resource.public_key&&row.descriptor.export_id==identity.id
                    &&row.descriptor.export_revision==identity.revision&&row.descriptor.host_device==local.device_id).collect::<Vec<_>>();
            check(found.len()<=1,"Owned selected catalog ambiguous")?;
            if let Some(row)=found.into_iter().next(){break row}
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let operation=SessionOperationId{namespace:hex::encode(rand::random::<[u8;16]>()),sequence:1};
        let mut intent=OpenOptions::new().create_new(true).write(true).mode(0o600).open(pair.pair().root().join("owned-guarded-read-intent.json")).map_err(fail)?;
        intent.write_all(&serde_json::to_vec(&(&operation,&selected,&registration)).map_err(fail)?).and_then(|_|intent.sync_all()).map_err(fail)?;
        flush_dir(pair.pair().root())?;
        let cursor=sdk(visitor.poll_events(0,512).await)?.last().map_or(0,|e|e.sequence);
        // Existing normal typed read Open baseline for this SDK slice only.
        // Dedicated same-generation selected initial Open remains separate.
        let requested=sdk(visitor.open_session_idempotent(operation.clone(),Target::device(local.device_id.clone()),wire::PROTOCOL,SessionTransport::ReliableStream,
            BTreeMap::from([("centeral.live_folder.export_id".into(),identity.id.clone()),("centeral.live_folder.export_revision".into(),identity.revision.to_string())])).await)?;
        let mut host=Host::new(root);
        'accept:loop{
            let batch=lease.wait_host_events(host.cursor,128,250).await?;host.cursor=batch.after_sequence;
            for event in batch.events{if let Event::SessionRequested(row)=event.event{if row.id==requested.id{lease.accept_session(&row).await?;break 'accept}}}
        }
        let mut after=cursor;
        let observed='opened:loop{
            for e in sdk(visitor.wait_events(after,128,Duration::from_millis(250)).await)?{after=after.max(e.sequence);
                if matches!(&e.event,Event::SessionChanged(row) if row.id==requested.id&&row.status==SessionStatus::Open){break 'opened e}
            }
        };
        let Event::SessionChanged(open)=&observed.event else{return Err("Owned original Open absent".into())};
        let session=open.id.clone();
        let context=RequestContext{registration:registration.clone(),session:open.clone(),peer:sdk(visitor.session_peer(&session).await)?,
            export_id:identity.id.clone(),export_revision:identity.revision};
        // Test baseline captures one actual original native guard, not a fabricated
        // context. Future production selected Open must supply its retained guard.
        let guard=OwnAccountFolderContext{write:sdk(visitor.session_write_context(&session).await)?,registration,operation:operation.clone()};
        let scope=sdk(centeral_sdk::live_folder_catalog::ReadSelection::from_entry(&selected))?;
        sdk(visitor.check_own_account_folder_read_if_current(guard.clone(),scope.clone()).await)?;
        let exact_payload=sdk(FolderRequest{version:1,export_id:identity.id.clone(),export_revision:identity.revision,
            request_id:1,acknowledged_through:0,operation:RequestOperation::Browse{operation:FolderReadOperation::List{directory:ROOT_HANDLE.into(),cursor:None}}}.encode())?;
        let mut wrong=scope.clone();wrong.descriptor.export_revision+=1;
        check(visitor.check_own_account_folder_read_if_current(guard.clone(),wrong.clone()).await.is_err()
            &&visitor.write_own_account_folder_read_if_current(guard.clone(),wrong,exact_payload.clone()).await.is_err(),
            "Owned wrong export revision admitted exact native route")?;
        let mut wrong=scope.clone();wrong.resource.resource_id="owned-other-resource".into();
        check(visitor.check_own_account_folder_read_if_current(guard.clone(),wrong.clone()).await.is_err()
            &&visitor.write_own_account_folder_read_if_current(guard.clone(),wrong,exact_payload.clone()).await.is_err(),
            "Owned wrong original resource admitted native route")?;
        let mut wrong=scope.clone();wrong.descriptor.state=centeral_sdk::live_folder_catalog::ExportState::Stopped;
        check(visitor.check_own_account_folder_read_if_current(guard.clone(),wrong).await.is_err(),"Owned stopped descriptor admitted")?;
        // Deterministic native final-queue boundary on the *owned fixture*
        // requester state: an exact current scope loses local availability
        // while the real peer queue reservation is held. This directly tests
        // the native state predicate; it is NOT a remote filesystem revocation.
        let service=pair.service(1)?;
        let hook=Arc::new(crate::service::own_account_folder_request::CommitHook{
            reached:tokio::sync::Notify::new(),release:tokio::sync::Notify::new()});
        {
            let mut slot=service.own_account_folder_before_commit.lock().map_err(|_|"Owned native commit gate lock")?;
            check(slot.is_none(),"Owned native commit gate occupied")?;*slot=Some(hook.clone());
        }
        let mut write=Box::pin(visitor.write_own_account_folder_read_if_current(guard.clone(),scope.clone(),exact_payload));
        tokio::select!{
            result=&mut write=>return Err(format!("Owned write did not reach native reserved queue gate: {}",result.is_ok())),
            _=hook.reached.notified()=>{}
        }
        let marker_inserted={
            let mut state=service.state.lock().await;
            if state.pending_resource_deletions.contains(&scope.resource){false}
            else{state.pending_resource_deletions.push(scope.resource.clone());true}
        };
        if !marker_inserted{
            hook.release.notify_one();
            let _=write.await;
            return Err("Owned fixture resource was already pending".into());
        }
        let stale_check=visitor.check_own_account_folder_read_if_current(guard.clone(),scope.clone()).await;
        let live_route=visitor.session_write_context(&session).await;
        hook.release.notify_one();
        let stale_write=write.await;
        {
            let mut state=service.state.lock().await;
            let matching=state.pending_resource_deletions.iter().enumerate().filter(|(_,key)|*key==&scope.resource)
                .map(|(index,_)|index).collect::<Vec<_>>();
            check(matching.len()==1,"Owned synthetic pending marker changed")?;
            state.pending_resource_deletions.remove(matching[0]);
        }
        check(stale_check.is_err()&&stale_write.is_err()&&live_route.as_ref().is_ok_and(|actual|actual==&guard.write),
            "Owned exact scope loss did not deny actual reserved write on unchanged route")?;
        sdk(visitor.check_own_account_folder_read_if_current(guard.clone(),scope).await)?;
        let none=lease.wait_host_events(host.cursor,128,250).await?;host.cursor=none.after_sequence;
        check(!none.events.iter().any(|e|matches!(&e.event,Event::SessionData{session_id,..} if session_id==&session)),
            "Owned rejected selected read reached native host")?;
        let mut requester=sdk(FolderRequester::adopt_own_account_from_original(visitor.clone(),context,observed,selected,guard.clone()).await)?;
        check(requester.original_own_account_context()==Some(&guard),"Owned retained read guard differs")?;
        eprintln!("owned_read_guard_and_final_queue_negative_passed");
        let (id,rows)=request(&mut host,&lease,&mut requester,&session,RequestOperation::Browse{operation:FolderReadOperation::List{directory:ROOT_HANDLE.into(),cursor:None}}).await?;
        let [FolderReadResult::Entries{entries,next_cursor:None}]=rows.as_slice() else{return Err("Owned listing shape".into())};
        check(entries.len()==1&&entries[0].size==Some(expected.len() as u64),"Owned listing size changed")?;
        let item=entries[0].handle.clone();sdk(requester.acknowledge(id))?;
        let (id,rows)=request(&mut host,&lease,&mut requester,&session,RequestOperation::OpenCopy{item:item.clone()}).await?;
        let [FolderReadResult::CopyOpened{descriptor}]=rows.as_slice() else{return Err("Owned open-copy shape".into())};
        check(descriptor.item==item&&descriptor.size==expected.len() as u64,"Owned copy descriptor changed")?;let descriptor=descriptor.clone();sdk(requester.acknowledge(id))?;
        let destination=pair.pair().root().join("owned-guarded-read-destination");let dir=owned_dir(&destination)?;
        let mut stage=OpenOptions::new().create_new(true).write(true).mode(0o600).open(destination.join("copy.stage")).map_err(fail)?;
        let mut offset=0_u64;let mut digest=Sha256::new();
        while offset<descriptor.size{
            let length=(descriptor.size-offset).min(32768) as u32;
            let (id,rows)=request(&mut host,&lease,&mut requester,&session,RequestOperation::ReadCopy{token:descriptor.token.clone(),offset,length}).await?;
            let end=offset+u64::from(length);
            for result in rows{
                let FolderReadResult::Chunk{offset:at,bytes,eof:false}=result else{return Err("Owned copy chunk shape".into())};
                check(at==offset,"Owned exact copy offset changed")?;
                stage.write_all(&bytes).map_err(fail)?;digest.update(&bytes);offset+=bytes.len() as u64;
            }
            check(offset==end,"Owned exact copy requested extent changed")?;
            sdk(requester.acknowledge(id))?;
        }
        let (id,rows)=request(&mut host,&lease,&mut requester,&session,RequestOperation::FinishCopy{token:descriptor.token.clone()}).await?;
        let [FolderReadResult::CopyComplete{completion}]=rows.as_slice() else{return Err("Owned finish shape".into())};
        check(completion.matches(&descriptor)&&completion.sha256==hex::encode(digest.finalize()),"Owned source completion digest changed")?;
        stage.sync_all().map_err(fail)?;sdk(requester.acknowledge(id))?;
        let (id,rows)=request(&mut host,&lease,&mut requester,&session,RequestOperation::CloseCopy{token:descriptor.token.clone()}).await?;
        check(matches!(rows.as_slice(),[FolderReadResult::CopyClosed{token}] if token==&descriptor.token),"Owned copy close receipt changed")?;
        sdk(requester.acknowledge(id))?;
        let close_host=async{
            let message=host.message(&lease,&session).await?;
            let FolderMessage::Close{close}=message else{return Err("Owned wire close missing".to_string())};
            check(close.acknowledged_through==host.observed&&close.export_id==identity.id&&close.export_revision==identity.revision,"Owned final ACK changed")?;
            host.settle_prefix(&lease,&session,close.acknowledged_through).await?;
            check(host.source.is_none()&&host.descriptor.is_none(),"Owned descriptor not retired")
        };
        let (closed,retired)=tokio::join!(requester.acknowledge_and_close(),close_host);
        sdk(closed)?;retired?;
        check(requester.stop_handle().close().await.is_err(),"Original guarded close replay accepted")?;
        let terminal=sdk(visitor.session_operation(operation).await)?.ok_or("Owned original operation absent")?;
        check(terminal.id==session&&terminal.status==SessionStatus::Closed,"Owned original local close receipt changed")?;
        drop(requester);drop(host);drop(stage);
        // Actual descriptor/file ownership has retired; separate Provider proof
        // below joins native session/output, not the physical OS worker.
        std::fs::hard_link(destination.join("copy.stage"),destination.join("copy.bin")).map_err(fail)?;
        dir.sync_all().map_err(fail)?;
        std::fs::remove_file(destination.join("copy.stage")).map_err(fail)?;dir.sync_all().map_err(fail)?;
        check(std::fs::read(destination.join("copy.bin")).map_err(fail)?==expected,"Owned actual destination bytes differ")?;
        Ok::<(),String>(())
    }.await;
    let joined=lease.stop_and_join().await;
    match (run,joined){
        (Ok(()),Ok(proof))=>check(proof.identity()==&identity,"Owned native Provider closure changed"),
        (Err(error),Ok(_))=>Err(error),
        (Ok(()),Err(error))=>Err(error),
        (Err(error),Err(join))=>Err(format!("{error}; original Provider cleanup: {join}")),
    }
}
#[tokio::test]
#[ignore="explicit owned encrypted guarded read fixture and retained Linux descriptor; not a physical SAF proof"]
async fn actual_guarded_read_sdk_retains_original_fd_transfer_ack_and_closure(){
    let mut pair=OwnedMeshPair::new().expect("owned guarded read pair");
    let exercise=tokio::time::timeout(Duration::from_secs(160),transfer(&mut pair)).await;
    let cleanup=tokio::time::timeout(Duration::from_secs(75),pair.cleanup()).await;
    assert!(matches!(cleanup,Ok(Ok(()))),"Owned exact cleanup failed: {cleanup:?}");
    assert!(matches!(exercise,Ok(Ok(()))),"Owned guarded read failed: {exercise:?}");
}

async fn actual_roster(binary:&Path,runtime:&Path)->Result<serde_json::Value>{
    let binary=binary.to_path_buf();let runtime=runtime.to_path_buf();
    let output=tokio::task::spawn_blocking(move||std::process::Command::new(binary)
        .arg("--linked-devices-v1").env_clear().env("PATH","/usr/bin").env("HOME",&runtime)
        .env("XDG_RUNTIME_DIR",&runtime).env("XDG_CONFIG_HOME",&runtime).env("XDG_DATA_HOME",&runtime)
        .stdin(std::process::Stdio::null()).output()).await.map_err(fail)?.map_err(fail)?;
    check(output.status.success(),"Owned actual roster helper failed")?;
    let bytes=&output.stdout;
    check(bytes.len()>=8&&bytes.len()<=65544,"Owned actual roster frame bound")?;
    let n=u32::from_be_bytes(bytes[..4].try_into().map_err(fail)?) as usize;
    check(n>0&&n+8==bytes.len()&&bytes[n+4..]==[0;4],"Owned actual roster exact framing changed")?;
    let value:serde_json::Value=serde_json::from_slice(&bytes[4..n+4]).map_err(fail)?;
    check(value.as_object().is_some_and(|v|v.len()==5)&&value["kind"]=="devices"&&value["version"]==1,
        "Owned actual roster shape changed")?;
    Ok(value)
}
async fn roster_exercise(pair:&mut OwnedMeshPair)->Result<()>{
    pair.setup_runtime_pair().await?;
    let local=pair.pair().side(0)?;let remote=pair.pair().side(1)?;
    let observer=pair.pair().client(0,"com.centeral.desktop.qt").await?;
    let folder=pair.pair().client(0,APP).await?;
    let prior_observer=sdk(observer.app_registration_binding().await)?;
    let prior_folder=sdk(folder.app_registration_binding().await)?;
    let runtime=pair.pair().root().join("owned-minimized-roster-runtime");
    let directory=owned_dir(&runtime)?;let centeral=owned_dir(&runtime.join("centeral"))?;
    let mut endpoint=OpenOptions::new().create_new(true).write(true).mode(0o600)
        .open(runtime.join("centeral/endpoint.json")).map_err(fail)?;
    endpoint.write_all(&serde_json::to_vec(&local.endpoint).map_err(fail)?).and_then(|_|endpoint.sync_all()).map_err(fail)?;
    centeral.sync_all().and_then(|_|directory.sync_all()).map_err(fail)?;
    let binary=std::path::PathBuf::from(std::env::var_os("CENTERAL_OWNED_DEVICE_ROSTER_HELPER").ok_or("Owned actual helper absent")?);
    let sha=std::env::var("CENTERAL_OWNED_DEVICE_ROSTER_HELPER_SHA").map_err(fail)?;
    check(sha.len()==64&&sha.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
        &&hex::encode(Sha256::digest(std::fs::read(&binary).map_err(fail)?))==sha,"Owned actual roster helper SHA changed")?;
    let devices=sdk(observer.devices().await)?;
    let peer=devices.iter().find(|d|d.id==remote.device_id&&!d.current&&!d.revoked).ok_or("Owned actual linked device missing")?;
    let roster=actual_roster(&binary,&runtime).await?;
    check(roster["account"]==local.account_id&&roster["local_device"]==local.device_id&&
        roster["devices"]==serde_json::json!([{"id":peer.id,"name":peer.name}]),"Owned exact actual roster differs")?;
    check(sdk(observer.app_registration_binding().await)?==prior_observer&&sdk(folder.app_registration_binding().await)?==prior_folder,
        "Owned read-only roster mutated app registration")?;
    // Actual synthetic linked-device revoke, no real device/account. The same
    // Provider roster now must omit the revoked original peer, not show a hint.
    sdk(observer.revoke_device(&remote.device_id).await)?;
    let revoked=sdk(observer.devices().await)?;
    check(revoked.iter().all(|d|d.id!=remote.device_id||d.revoked),"Owned original peer not revoked")?;
    let roster=actual_roster(&binary,&runtime).await?;
    check(roster["account"]==local.account_id&&roster["local_device"]==local.device_id&&roster["devices"]==serde_json::json!([]),
        "Owned actual revoked peer/current local was exposed")?;
    check(sdk(observer.app_registration_binding().await)?==prior_observer&&sdk(folder.app_registration_binding().await)?==prior_folder,
        "Owned read-only roster mutated registration after revoke")?;
    Ok(())
}
#[tokio::test]
#[ignore="actual normal minimized roster subprocess on isolated own-account pair; synthetic revoke only"]
async fn actual_minimized_roster_omits_revoked_and_current_without_registration(){
    let mut pair=OwnedMeshPair::new().expect("owned roster pair");
    let exercise=tokio::time::timeout(Duration::from_secs(120),roster_exercise(&mut pair)).await;
    let cleanup=tokio::time::timeout(Duration::from_secs(75),pair.cleanup()).await;
    assert!(matches!(cleanup,Ok(Ok(()))),"Owned exact roster cleanup failed: {cleanup:?}");
    assert!(matches!(exercise,Ok(Ok(()))),"Owned actual roster failed: {exercise:?}");
}

/// Actual retained production browse helper subprocess. Private isolated
/// pair, synthetic descriptor only. No actual user account or files.
struct BrowseProcess{
    child:std::process::Child,
    input:Option<std::process::ChildStdin>,
    output:Option<std::process::ChildStdout>,
    joined:bool,
}
impl Drop for BrowseProcess{
    fn drop(&mut self){
        if !self.joined{
            let _=self.child.kill();let _=self.child.wait();
        }
    }
}
impl BrowseProcess{
    fn spawn(binary:&Path,runtime:&Path)->Result<Self>{
        let mut child=std::process::Command::new(binary).arg("--linked-browse-v1")
            .env_clear().env("PATH","/usr/bin").env("HOME",runtime).env("XDG_RUNTIME_DIR",runtime)
            .env("XDG_CONFIG_HOME",runtime).env("XDG_DATA_HOME",runtime)
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null())
            .spawn().map_err(fail)?;
        let input=child.stdin.take().ok_or("Owned browse input absent")?;
        let output=child.stdout.take().ok_or("Owned browse output absent")?;
        Ok(Self{child,input:Some(input),output:Some(output),joined:false})
    }
    async fn send(&mut self,body:serde_json::Value)->Result<()>{
        let bytes=serde_json::to_vec(&body).map_err(fail)?;
        check(!bytes.is_empty()&&bytes.len()<=65536,"Owned browse input bound")?;
        let mut input=self.input.take().ok_or("Owned browse input retired")?;
        let (input,result)=tokio::task::spawn_blocking(move||{
            let result=input.write_all(&(bytes.len()as u32).to_be_bytes()).and_then(|_|input.write_all(&bytes))
                .and_then(|_|input.write_all(&0u32.to_be_bytes())).and_then(|_|input.flush()).map_err(fail);
            (input,result)
        }).await.map_err(fail)?;
        self.input=Some(input);result
    }
    async fn receive(&mut self)->Result<(serde_json::Value,Vec<u8>)>{
        let mut output=self.output.take().ok_or("Owned browse output retired")?;
        let (output,result)=tokio::task::spawn_blocking(move||{
            let result=(||->Result<_>{
                let mut prefix=[0u8;4];output.read_exact(&mut prefix).map_err(fail)?;
                let len=u32::from_be_bytes(prefix)as usize;check(len>0&&len<=65536,"Owned browse output bound")?;
                let mut bytes=vec![0;len];output.read_exact(&mut bytes).map_err(fail)?;
                output.read_exact(&mut prefix).map_err(fail)?;
                let len=u32::from_be_bytes(prefix)as usize;check(len<=wire::MAX_READ_BYTES as usize,"Owned browse raw bound")?;
                let mut raw=vec![0;len];output.read_exact(&mut raw).map_err(fail)?;
                Ok((serde_json::from_slice(&bytes).map_err(fail)?,raw))
            })();
            (output,result)
        }).await.map_err(fail)?;
        self.output=Some(output);result
    }
    async fn catalog(&mut self)->Result<(serde_json::Value,Vec<serde_json::Value>,Vec<serde_json::Value>)>{
        self.send(serde_json::json!({"kind":"catalog","version":1})).await?;
        let (begin,raw)=self.receive().await?;
        check(raw.is_empty()&&begin["kind"]=="catalog_begin","Owned browse catalog begin differs")?;
        let mut roots=Vec::new();let mut peers=Vec::new();
        loop{
            let (page,raw)=self.receive().await?;check(raw.is_empty(),"Owned browse catalog raw data")?;
            match page["kind"].as_str(){
                Some("catalog_connections")=>peers.extend(page["peers"].as_array().ok_or("Owned browse peers absent")?.iter().cloned()),
                Some("catalog_page")=>roots.extend(page["roots"].as_array().ok_or("Owned browse roots absent")?.iter().cloned()),
                Some("catalog_end")=>return Ok((begin,roots,peers)),
                _=>return Err("Owned browse unexpected catalog response".into()),
            }
        }
    }
    async fn finish(mut self)->Result<()>{
        drop(self.input.take());drop(self.output.take());
        let status=loop{
            if let Some(status)=self.child.try_wait().map_err(fail)?{break status;}
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        self.joined=true;check(status.success(),"Owned actual browse helper exit failed")
    }
    async fn abort(self){drop(self);}

}
async fn retained_browse_request(process:&mut BrowseProcess,host:&mut Host,lease:&FolderReadLease,session:&str,
    id:u64,operation:RequestOperation)->Result<(Vec<serde_json::Value>,Vec<u8>)>{
    let started=std::time::Instant::now();
    process.send(serde_json::json!({"kind":"request","request_id":id,"operation":operation})).await?;
    host.serve(lease,session).await?;
    let (reply,raw)=process.receive().await?;
    check(reply["kind"]=="reply"&&reply["request_id"]==id,"Owned retained browse response identity differs")?;
    eprintln!("owned_retained_request_id={id} elapsed_us={}",started.elapsed().as_micros());
    Ok((reply["results"].as_array().ok_or("Owned retained browse results absent")?.clone(),raw))
}
async fn retained_browse_ack(process:&mut BrowseProcess,id:u64)->Result<()>{
    process.send(serde_json::json!({"kind":"ack","request_id":id})).await?;
    let (ack,raw)=process.receive().await?;
    check(raw.is_empty()&&ack["kind"]=="acknowledged"&&ack["request_id"]==id,"Owned retained browse consumption ACK differs")
}
async fn actual_browse_helper_exercise(pair:&mut OwnedMeshPair)->Result<()>{
    use serde_json::json;
    pair.setup_runtime_pair().await?;
    let host_side=pair.pair().side(0)?;let pc_side=pair.pair().side(1)?;
    let host_client=pair.pair().client(0,APP).await?;
    let visitor=pair.pair().client(1,APP).await?;
    check(sdk(visitor.app_registration_binding().await)?.is_none(),"Owned browse requester already registered")?;
    let runtime=pair.pair().root().join("owned-browse-helper-runtime");
    let directory=owned_dir(&runtime)?;let centeral=owned_dir(&runtime.join("centeral"))?;
    let mut endpoint=OpenOptions::new().create_new(true).write(true).mode(0o600)
        .open(runtime.join("centeral/endpoint.json")).map_err(fail)?;
    endpoint.write_all(&serde_json::to_vec(&pc_side.endpoint).map_err(fail)?).and_then(|_|endpoint.sync_all()).map_err(fail)?;
    centeral.sync_all().and_then(|_|directory.sync_all()).map_err(fail)?;
    let binary=std::path::PathBuf::from(std::env::var_os("CENTERAL_OWNED_BROWSE_HELPER").ok_or("Owned actual browse helper absent")?);
    let sha=std::env::var("CENTERAL_OWNED_BROWSE_HELPER_SHA").map_err(fail)?;
    check(sha.len()==64&&hex::encode(Sha256::digest(std::fs::read(&binary).map_err(fail)?))==sha,"Owned browse helper SHA changed")?;
    let mut process=BrowseProcess::spawn(&binary,&runtime)?;
    let result=async{
        let catalog_start=std::time::Instant::now();let (begin,roots,peers)=process.catalog().await?;
        eprintln!("owned_initial_catalog_register_elapsed_us={}",catalog_start.elapsed().as_micros());
        check(begin["account"]==pc_side.account_id&&begin["local_device"]==pc_side.device_id&&roots.is_empty(),
            "Owned initial browse catalog must not invent shared root")?;
        check(peers.iter().any(|d|d["device_id"]==host_side.device_id&&d["has_reviewed_roots"]==false),
            "Owned actual live peer absent setup metadata")?;
        let registration=sdk(visitor.app_registration_binding().await)?.ok_or("Owned normal browse registration absent")?;
        check(registration.app.protocols.iter().any(|p|p==wire::PROTOCOL),"Owned actual read protocol registration absent")?;
        loop{
            if sdk(host_client.app_registration_binding().await)?.as_ref().is_some_and(|actual|
                actual.app==registration.app&&actual.account_public_key==registration.account_public_key&&actual.registration_revision==registration.registration_revision){break;}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let resource=sdk(host_client.register_resource("owned-browse-root","Owned synthetic browse root",ResourceKind::BlobStore,BTreeMap::new()).await)?;
        let source_dir=pair.pair().root().join("owned-browse-helper-source");let root=owned_dir(&source_dir)?;
        let expected:Vec<u8>=(0..70001).map(|i|(i%251)as u8).collect();
        let mut source=OpenOptions::new().create_new(true).write(true).mode(0o600).open(source_dir.join("owned-source.bin")).map_err(fail)?;
        source.write_all(&expected).and_then(|_|source.sync_all()).map_err(fail)?;drop(source);root.sync_all().map_err(fail)?;
        // Actual owned 70 distinct children in the reviewed synthetic root.
        let mut paged=vec![FolderEntry{handle:"owned-item".into(),name:"owned-source.bin".into(),directory:false,size:Some(expected.len()as u64)}];
        for index in 1..70{
            let name=format!("owned-child-{index:02}.bin");
            let mut file=OpenOptions::new().create_new(true).write(true).mode(0o600).open(source_dir.join(&name)).map_err(fail)?;
            file.write_all(&[index as u8]).and_then(|_|file.sync_all()).map_err(fail)?;drop(file);
            let actual=File::from(openat(&root,name.as_str(),OFlags::RDONLY|OFlags::NOFOLLOW|OFlags::CLOEXEC,Mode::empty()).map_err(fail)?);
            paged.push(FolderEntry{handle:format!("owned-item-{index:02}"),name,directory:false,size:Some(stamp(&actual)?.2)});
        }
        root.sync_all().map_err(fail)?;
        let metadata=root.metadata().map_err(fail)?;
        let proof=FolderPolicyRootProof{digest:hex::encode(Sha256::digest(serde_json::to_vec(&("owned-browse-helper-root",metadata.dev(),metadata.ino())).map_err(fail)?))};
        let controller=pair.android_upload_test_runtime(0)?.folder_read_controller()?;
        let identity=FolderExportIdentity{id:hex::encode(rand::random::<[u8;16]>()),revision:1,account:host_side.account_id.clone(),device:host_side.device_id.clone(),
            app:APP.into(),resource:resource.key.clone(),public_key:resource.public_key.clone(),root_identity:hex::encode(rand::random::<[u8;16]>())};
        let mut review=controller.prepare_with_policy_root(identity.clone(),proof).await?;
        review.preview_policy(FolderPolicy{version:1,ceiling:FolderRights{read:true,write:false},
            grants:vec![FolderGrant{principal:FolderPrincipal::Account{account:pc_side.account_id.clone()},rights:FolderRights{read:true,write:false}}]}).await?;
        let lease=controller.approve(review).await?;
        let browse=async{
            lease.publish().await?;
            // Owned fixture waits for actual account propagation, not a
            // production repeated registration or per-row remote probe.
            let selected=loop{
                let rows=sdk(visitor.folder_exports().await)?;
                if let Some(row)=rows.into_iter().find(|r|r.resource.key==resource.key&&r.descriptor.export_id==identity.id&&r.descriptor.host_device==host_side.device_id){break sdk(centeral_sdk::live_folder_catalog::ReadSelection::from_entry(&row))?;}
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let catalog_start=std::time::Instant::now();let (_,roots,peers)=process.catalog().await?;
            eprintln!("owned_retained_catalog_refresh_elapsed_us={}",catalog_start.elapsed().as_micros());
            check(roots.len()==1&&roots[0]["selection"]==serde_json::to_value(&selected).map_err(fail)?
                &&roots[0]["device_id"]==host_side.device_id&&roots[0]["read"]==true&&roots[0]["new_file_upload_hint"]==false,
                "Owned actual reviewed active browse root differs")?;
            check(peers.iter().any(|d|d["device_id"]==host_side.device_id&&d["has_reviewed_roots"]==true),"Owned actual reviewed connection metadata differs")?;
            check(sdk(visitor.app_registration_binding().await)?==Some(registration),"Owned browse refresh churned app registration")?;
            let operation=SessionOperationId{namespace:hex::encode(rand::random::<[u8;16]>()),sequence:1};
            let mut intent=OpenOptions::new().create_new(true).write(true).mode(0o600).open(runtime.join("owned-original-browse-intent")).map_err(fail)?;
            serde_json::to_writer(&mut intent,&(&operation,&selected)).map_err(fail)?;intent.sync_all().map_err(fail)?;directory.sync_all().map_err(fail)?;
            let open_start=std::time::Instant::now();
            process.send(json!({"kind":"open","selection":selected,"operation":operation})).await?;
            let mut host=Host::new(root);host.paged_entries=Some(paged.clone());
            let session='accept:loop{
                let batch=lease.wait_host_events(host.cursor,128,250).await?;host.cursor=batch.after_sequence;
                for event in batch.events{
                    if let Event::SessionRequested(row)=event.event{
                        let current=sdk(visitor.session_operation(operation.clone()).await)?.ok_or("Owned actual browse operation absent")?;
                        check(row.id==current.id,"Owned actual browse requested route changed")?;
                        lease.accept_session(&row).await?;break 'accept row.id;
                    }
                }
            };
            let (opened,raw)=process.receive().await?;
            check(raw.is_empty()&&opened["kind"]=="opened"&&opened["session"]==session,"Owned actual browse Open response changed")?;
            eprintln!("owned_original_open_elapsed_us={}",open_start.elapsed().as_micros());
            let guard:OwnAccountFolderContext=serde_json::from_value(opened["guard"].clone()).map_err(fail)?;
            check(guard.operation==operation&&guard.write.session_id==session&&guard.write.expected_peer_device==host_side.device_id
                &&guard.write==sdk(visitor.session_write_context(&session).await)?,"Owned actual retained opened guard differs")?;
            let mut all=Vec::<FolderEntry>::new();let mut cursor=None;let mut id=1u64;let mut page_lengths=Vec::new();
            loop{
                let (reply,raw)=Box::pin(retained_browse_request(&mut process,&mut host,&lease,&session,id,
                    RequestOperation::Browse{operation:FolderReadOperation::List{directory:ROOT_HANDLE.into(),cursor}})).await?;
                check(raw.is_empty()&&reply.len()==1&&reply[0]["kind"]=="entries","Owned actual page response differs")?;
                let entries:Vec<FolderEntry>=serde_json::from_value(reply[0]["entries"].clone()).map_err(fail)?;
                page_lengths.push(entries.len());all.extend(entries);
                cursor=serde_json::from_value(reply[0]["next_cursor"].clone()).map_err(fail)?;
                Box::pin(retained_browse_ack(&mut process,id)).await?;id+=1;
                if cursor.is_none(){break;}
            }
            check(all==paged&&page_lengths==vec![32,32,6],"Owned actual multi-page 70-child listing differs")?;
            let item=all[0].handle.clone();
            eprintln!("owned_actual_retained_browse_pages=3 exact_children=70");
            let (reply,raw)=Box::pin(retained_browse_request(&mut process,&mut host,&lease,&session,id,
                RequestOperation::Browse{operation:FolderReadOperation::Stat{item:item.clone()}})).await?;
            check(raw.is_empty()&&reply.len()==1&&reply[0]["kind"]=="stat"&&reply[0]["entry"]["handle"]==item
                &&reply[0]["entry"]["size"]==expected.len(),"Owned actual exact browse stat differs")?;
            Box::pin(retained_browse_ack(&mut process,id)).await?;id+=1;
            let (reply,raw)=Box::pin(retained_browse_request(&mut process,&mut host,&lease,&session,id,RequestOperation::OpenCopy{item:item.clone()})).await?;
            check(raw.is_empty()&&reply.len()==1&&reply[0]["kind"]=="copy_opened","Owned actual browse copy descriptor absent")?;
            let descriptor:CopyDescriptor=serde_json::from_value(reply[0]["descriptor"].clone()).map_err(fail)?;
            check(descriptor.item==item&&descriptor.size==expected.len()as u64,"Owned actual browse copy descriptor differs")?;
            Box::pin(retained_browse_ack(&mut process,id)).await?;id+=1;
            let destination=pair.pair().root().join("owned-browse-helper-destination");let dir=owned_dir(&destination)?;
            let mut stage=OpenOptions::new().create_new(true).write(true).mode(0o600).open(destination.join("copy.stage")).map_err(fail)?;
            let mut offset=0u64;let mut digest=Sha256::new();
            while offset<descriptor.size{
                let length=(descriptor.size-offset).min(32768)as u32;
                let (reply,raw)=Box::pin(retained_browse_request(&mut process,&mut host,&lease,&session,id,
                    RequestOperation::ReadCopy{token:descriptor.token.clone(),offset,length})).await?;
                let mut consumed=0usize;
                for chunk in reply{
                    let len=chunk["length"].as_u64().ok_or("Owned actual browse chunk length absent")?as usize;
                    check(chunk["kind"]=="chunk"&&chunk["offset"]==offset&&chunk["raw_offset"]==consumed&&chunk["eof"]==false
                        &&consumed.checked_add(len).is_some_and(|end|end<=raw.len()),"Owned exact raw copy chunk receipt differs")?;
                    let bytes=&raw[consumed..consumed+len];stage.write_all(bytes).map_err(fail)?;digest.update(bytes);
                    consumed+=len;offset+=len as u64;
                }
                check(consumed==raw.len()&&consumed==length as usize,"Owned actual raw copy extent differs")?;
                Box::pin(retained_browse_ack(&mut process,id)).await?;id+=1;
            }
            let (reply,raw)=Box::pin(retained_browse_request(&mut process,&mut host,&lease,&session,id,RequestOperation::FinishCopy{token:descriptor.token.clone()})).await?;
            check(raw.is_empty()&&reply.len()==1&&reply[0]["kind"]=="copy_complete","Owned actual copy completion absent")?;
            let completion:CopyComplete=serde_json::from_value(reply[0]["completion"].clone()).map_err(fail)?;
            check(completion.matches(&descriptor)&&completion.sha256==hex::encode(digest.finalize()),"Owned actual copy digest differs")?;
            stage.sync_all().map_err(fail)?;Box::pin(retained_browse_ack(&mut process,id)).await?;id+=1;
            let (reply,raw)=Box::pin(retained_browse_request(&mut process,&mut host,&lease,&session,id,RequestOperation::CloseCopy{token:descriptor.token.clone()})).await?;
            check(raw.is_empty()&&reply.len()==1&&reply[0]["kind"]=="copy_closed"&&reply[0]["token"]==descriptor.token,
                "Owned actual copy token not closed")?;
            Box::pin(retained_browse_ack(&mut process,id)).await?;
            process.send(json!({"kind":"close"})).await?;
            let message=host.message(&lease,&session).await?;
            check(matches!(message,FolderMessage::Close{close} if close.acknowledged_through==id),"Owned actual browse close prefix differs")?;
            host.settle_prefix(&lease,&session,id).await?;
            check(host.source.is_none()&&host.descriptor.is_none(),"Owned actual descriptor owner not retired")?;
            drop(stage);std::fs::hard_link(destination.join("copy.stage"),destination.join("copy.bin")).map_err(fail)?;
            dir.sync_all().map_err(fail)?;std::fs::remove_file(destination.join("copy.stage")).map_err(fail)?;dir.sync_all().map_err(fail)?;
            check(std::fs::read(destination.join("copy.bin")).map_err(fail)?==expected,"Owned actual retained copy destination differs")?;
            let (closed,raw)=process.receive().await?;
            check(raw.is_empty()&&closed["kind"]=="closed"&&closed["local_closed"]==true&&closed["remote_settlement"]=="unobserved",
                "Owned actual browse local closure differs")?;
            eprintln!("owned_actual_registered_reviewed_browse_list_stat_copy_ack_close");
            Ok::<(),String>(())
        }.await;
        let joined=lease.stop_and_join().await;
        match (browse,joined){
            (Ok(()),Ok(receipt))=>check(receipt.identity()==&identity,"Owned actual browse original host closure changed"),
            (Err(error),Ok(_))=>Err(error),(Ok(()),Err(error))=>Err(error),(Err(error),Err(join))=>Err(format!("{error}; original browse cleanup:{join}")),
        }
    }.await;
    match result{Ok(())=>process.finish().await,Err(error)=>{process.abort().await;Err(error)}}
}
#[tokio::test]
#[ignore="actual production retained browse helper, isolated synthetic live root and encrypted native read"]
async fn actual_registered_retained_browse_helper_reviewed_root_child(){
    let mut pair=OwnedMeshPair::new().expect("owned actual browse pair");
    let future=Box::pin(actual_browse_helper_exercise(&mut pair));
    eprintln!("owned_actual_browse_future_bytes={}",std::mem::size_of_val(future.as_ref().get_ref()));
    let result=tokio::time::timeout(Duration::from_secs(150),future).await;
    let cleanup=tokio::time::timeout(Duration::from_secs(75),pair.cleanup()).await;
    assert!(matches!(cleanup,Ok(Ok(()))),"Owned actual browse cleanup failed: {cleanup:?}");
    assert!(matches!(result,Ok(Ok(()))),"Owned actual browse helper failed: {result:?}");
}

// Owned Control browser registry -> actual retained helper -> encrypted pair.
// Only test fixture identities, endpoint files and package data.
use centeral_sdk::protocol::Request;
const CONTROL_SYNC_APP:&str="app.smallthingz.control";
const CONTROL_SYNC_RESOURCE:&str="account-only-v1:control.browser-sync.v1";
fn control_sync_frame(value:serde_json::Value)->Result<Vec<u8>>{
    let h=serde_json::to_vec(&value).map_err(fail)?;
    let mut result=(h.len() as u32).to_be_bytes().to_vec();
    result.extend(h);result.extend([0;4]);Ok(result)
}
async fn control_sync_pair(pair:&mut OwnedMeshPair)->Result<()>{
    pair.setup_runtime_pair().await?;
    let a=pair.pair().side(0)?;let b=pair.pair().side(1)?;
    check(a.account_id==b.account_id&&a.device_id!=b.device_id,"Owned exact Control pair identity mismatch")?;
    let root=pair.pair().root().join("owned-control-sync-runtime");
    let _=owned_dir(&root)?;
    let dirs=[root.join("desktop"),root.join("android")];
    for (at,side) in [&a,&b].into_iter().enumerate(){
        let d=owned_dir(&dirs[at])?;
        let provider=owned_dir(&dirs[at].join("centeral"))?;
        let mut endpoint=OpenOptions::new().write(true).create_new(true).mode(0o600)
            .open(dirs[at].join("centeral/endpoint.json")).map_err(fail)?;
        endpoint.write_all(&serde_json::to_vec(&side.endpoint).map_err(fail)?)
            .and_then(|_|endpoint.sync_all()).map_err(fail)?;
        provider.sync_all().and_then(|_|d.sync_all()).map_err(fail)?;
    }
    let file=|name:&str,hash:&str|->Result<std::path::PathBuf>{
        let path=std::path::PathBuf::from(std::env::var_os(name).ok_or("Owned Control executable/driver absent")?);
        let expected=std::env::var(hash).map_err(fail)?;
        check(expected.len()==64&&hex::encode(Sha256::digest(std::fs::read(&path).map_err(fail)?))==expected,"Owned Control executable/driver changed")?;
        Ok(path)
    };
    let helper=file("CENTERAL_OWNED_CONTROL_HELPER","CENTERAL_OWNED_CONTROL_HELPER_SHA")?;
    let planner=file("CENTERAL_OWNED_CONTROL_PLANNER","CENTERAL_OWNED_CONTROL_PLANNER_SHA")?;
    let controller=file("CENTERAL_OWNED_CONTROL_CONTROLLER","CENTERAL_OWNED_CONTROL_CONTROLLER_SHA")?;
    let driver=file("CENTERAL_OWNED_CONTROL_DRIVER","CENTERAL_OWNED_CONTROL_DRIVER_SHA")?;
    let bun=file("CENTERAL_OWNED_CONTROL_BUN","CENTERAL_OWNED_CONTROL_BUN_SHA")?;
    // Create/adopt the original app and resource only on desktop before
    // the peer client is allowed to bind; do not let its bind seed anything.
    let seed=control_sync_frame(serde_json::json!({"kind":"bind","expected_account":a.account_id}))?;
    let close=control_sync_frame(serde_json::json!({"kind":"close"}))?;
    let helper_copy=helper.clone();let desktop_dir=dirs[0].clone();
    let preflight=tokio::task::spawn_blocking(move||->Result<std::process::Output>{
        use std::process::{Command,Stdio};
        let mut child=Command::new("/usr/bin/timeout").args(["--kill-after=5s","30s"]).arg(helper_copy).env_clear().env("HOME",&desktop_dir)
            .env("XDG_RUNTIME_DIR",&desktop_dir).env("XDG_CONFIG_HOME",&desktop_dir)
            .env("XDG_DATA_HOME",&desktop_dir).env("PATH","/usr/bin").stdin(Stdio::piped())
            .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(fail)?;
        let mut input=child.stdin.take().ok_or("Owned Control preflight stdin missing")?;
        input.write_all(&seed).and_then(|_|input.write_all(&close)).map_err(fail)?;drop(input);
        child.wait_with_output().map_err(fail)
    }).await.map_err(fail)??;
    check(preflight.status.success(),"Owned Control desktop resource bootstrap failed")?;
    let left=pair.pair().client(0,CONTROL_SYNC_APP).await?;
    let right=pair.pair().client(1,CONTROL_SYNC_APP).await?;
    let original_registration=sdk(left.app_registration_binding().await)?.ok_or("Owned Control registration missing")?;
    let original_resource=sdk(left.list_resources().await)?.into_iter().find(|r|r.key.resource_id==CONTROL_SYNC_RESOURCE)
        .ok_or("Owned Control resource missing")?;
    let settled=tokio::time::timeout(Duration::from_secs(45),async{
        loop{
            if let (Ok(Some(reg)),Ok(resources))=(right.app_registration_binding().await,right.list_resources().await){
                if reg.app.id==CONTROL_SYNC_APP&&resources.iter().any(|r|r==&original_resource){break Ok::<(),String>(());}
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }).await.map_err(fail)?;
    settled?;
    // Generic owner app-data commands used by Android, without any second
    // registration, prove this current account-private route before the
    // external real registry uses the retained helpers in both directions.
    let mobile_key=format!("writer/{}/blob/{}/0",b.device_id,"f".repeat(64));
    let mut plain=b"CCS1".to_vec();plain.extend((mobile_key.len() as u16).to_be_bytes());
    plain.extend(mobile_key.as_bytes());plain.extend(b"owned-android-generic-kv");
    let Response::Value(Some(sealed))=sdk(right.request(Request::SealAppData{resource_id:CONTROL_SYNC_RESOURCE.into(),value:plain.clone()}).await)? else {
        return Err("Owned Android generic SealAppData failed".into());
    };
    check(sdk(right.request(Request::KvPut{resource_id:CONTROL_SYNC_RESOURCE.into(),key:mobile_key.clone(),value:sealed}).await)?==Response::Applied,
        "Owned Android generic KvPut failed")?;
    tokio::time::timeout(Duration::from_secs(45),async{
        loop{
            if let Response::Value(Some(value))=sdk(left.request(Request::KvGet{resource_id:CONTROL_SYNC_RESOURCE.into(),key:mobile_key.clone()}).await)? {
                let opened=sdk(left.request(Request::OpenAppData{resource_id:CONTROL_SYNC_RESOURCE.into(),value}).await)?;
                check(opened==Response::Value(Some(plain.clone())),"Owned Android generic CCS1 bytes changed")?;
                break Ok::<(),String>(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }).await.map_err(fail)??;
    let account=a.account_id.clone();let left_device=a.device_id.clone();let right_device=b.device_id.clone();
    let output=tokio::task::spawn_blocking(move||std::process::Command::new("/usr/bin/timeout").args(["--kill-after=5s","125s"]).arg(bun).arg(driver)
        .args([helper,planner,controller,dirs[0].clone(),dirs[1].clone()]).args([account,left_device,right_device])
        .env_clear().env("HOME","/fixture").env("TMPDIR","/fixture").env("PATH","/usr/bin")
        .stdin(std::process::Stdio::null()).output()).await.map_err(fail)?.map_err(fail)?;
    let expected=b"CONTROL_ACTUAL_PAIRED_NATIVE_SYNC_PASS desktop_to_mobile=yes mobile_to_desktop=yes import_disabled=yes local_only_preserved=yes browser_side_effects=0";
    check(output.stdout.len()<=4096&&output.stderr.len()<=8192,"Owned Control output bound exceeded")?;
    if !output.status.success(){return Err(format!("Owned Control registry driver failed: {}",String::from_utf8_lossy(&output.stderr)));}
    check(output.stdout.split(|b|*b==b'\n').any(|line|line==expected),"Owned Control exact pair receipt absent")?;
    check(sdk(left.app_registration_binding().await)?==Some(original_registration)&&
        sdk(left.list_resources().await)?.into_iter().any(|r|r==original_resource),"Owned Control original registration/resource changed")?;
    println!("{}",std::str::from_utf8(expected).map_err(fail)?);
    Ok(())
}
#[tokio::test]
#[ignore="actual owned encrypted provider pair and real Control registry subprocess"]
async fn actual_control_script_settings_pair(){
    let mut pair=OwnedMeshPair::new().expect("owned Control pair");
    let exercise=tokio::time::timeout(Duration::from_secs(210),control_sync_pair(&mut pair)).await;
    let cleanup=tokio::time::timeout(Duration::from_secs(75),pair.cleanup()).await;
    assert!(matches!(cleanup,Ok(Ok(()))),"Owned exact Control pair cleanup failed: {cleanup:?}");
    assert!(matches!(exercise,Ok(Ok(()))),"Owned actual Control pair failed: {exercise:?}");
}
