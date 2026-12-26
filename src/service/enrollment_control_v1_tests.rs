// Actual production Handler/frame/reserve/persist seams with two privately
// owned loopback Providers. The test-only capability must be explicitly
// enabled on both. No keys, mailbox data, or production account touched.
use centeral_sdk::protocol::{
    EnrollmentAdmissionV1 as ECAdmission, EnrollmentControlRequestV1 as ECCmd,
    EnrollmentControlResponseV1 as ECReply, EnrollmentDirectionV1 as ECDirection,
    EnrollmentLocalRoleV1 as ECRole, EnrollmentReceiptV1 as ECReceipt,
    EnrollmentReviewPhaseV1 as ECPhase, EnrollmentProposalV1 as ECProposal,
    EnrollmentDormantRetirementV1 as ECDormant,
    OwnedRecordActionV1 as ECAction, OwnedRecordStatusV1 as ECStatus, OwnedRecordPhaseV1 as ECStage,
};
const EC_APP:&str="test.enrollment.control";

async fn ec_call(pair:&SharingHistoryPair,side:usize,command:ECCmd)->Result<ECReply,String>{
    match bm_frame_handle(&pair.nodes[side].service,EC_APP,Request::EnrollmentControlV1{control:command}).await{
        Response::EnrollmentControlV1(reply)=>Ok(reply),
        _=>Err("enrollment fixture command denied".into()),
    }
}
async fn ec_capture(pair:&SharingHistoryPair,side:usize)->Result<ECAdmission,String>{
    let role=if side==0{ECRole::Initiator}else{ECRole::Responder};
    let ECReply::Admission(a)=ec_call(pair,side,ECCmd::Capture{peer_device:hex::encode(pair.peer(side)),role}).await?
        else{return Err("enrollment capture reply wrong".into());};
    if a.owner_epoch.is_empty(){
        let ECReply::Admission(fresh)=ec_call(pair,side,ECCmd::PrepareOwner{expected:a}).await?
            else{return Err("enrollment explicit owner reply wrong".into());};
        return Ok(fresh);
    }
    Ok(a)
}
async fn ec_status(pair:&SharingHistoryPair,side:usize,a:&ECAdmission,id:&str)->Result<ECReceipt,String>{
    match ec_call(pair,side,ECCmd::Status{expected:a.clone(),id:id.into()}).await?{
        ECReply::Receipt(r)=>Ok(r),_=>Err("enrollment status reply wrong".into())
    }
}
async fn ec_pending(pair:&SharingHistoryPair,a:&ECAdmission)->Result<Vec<ECProposal>,String>{
    match ec_call(pair,1,ECCmd::Pending{expected:a.clone()}).await?{
        ECReply::Pending(p)=>Ok(p),_=>Err("enrollment pending reply wrong".into())
    }
}
async fn ec_wait_pending(pair:&mut SharingHistoryPair,a:&ECAdmission,p:&ECProposal)->Result<(),String>{
    loop{
        let proposals=ec_pending(pair,a).await?;
        if proposals.iter().any(|v|v==p){return Ok(());}
        bm_frame_drive(pair).await?;
    }
}
async fn ec_wait_phase(pair:&mut SharingHistoryPair,side:usize,a:&ECAdmission,id:&str,phase:ECPhase)->Result<ECReceipt,String>{
    loop{
        let r=ec_status(pair,side,a,id).await?;
        if r.phase==phase{return Ok(r);}
        bm_frame_drive(pair).await?;
    }
}
async fn ec_offer(pair:&SharingHistoryPair,a:&ECAdmission,seq:u64)->Result<ECReceipt,String>{
    let op=centeral_sdk::protocol::SessionOperationId{namespace:"79".repeat(16),sequence:seq};
    match ec_call(pair,0,ECCmd::Offer{expected:a.clone(),operation:op,direction:ECDirection::InitiatorSends}).await?{
        ECReply::Receipt(r) if r.phase==ECPhase::Offered=>Ok(r),_=>Err("enrollment offer wrong".into()),
    }
}
async fn ec_accept(pair:&SharingHistoryPair,a:&ECAdmission,p:&ECProposal)->Result<ECReceipt,String>{
    match ec_call(pair,1,ECCmd::Accept{expected:a.clone(),proposal:p.clone()}).await?{
        ECReply::Receipt(r) if r.phase==ECPhase::LocalAccepted=>Ok(r),_=>Err("enrollment accept wrong".into()),
    }
}
async fn ec_retire(pair:&SharingHistoryPair,side:usize,r:ECReceipt)->Result<ECReceipt,String>{
    match ec_call(pair,side,ECCmd::Retire{receipt:r}).await?{
        ECReply::Receipt(r) if r.phase==ECPhase::Retired=>Ok(r),_=>Err("enrollment retire wrong".into())
    }
}
async fn ec_register(pair:&mut SharingHistoryPair)->Result<(),String>{
    for node in &pair.nodes{
        if !matches!(bm_frame_handle(&node.service,EC_APP,Request::RegisterApp(AppRegistration{
            display_name:"Synthetic control".into(),
            protocols:vec![reserved_admission::control_v1::POLICY_PROTOCOL.into(),reserved_admission::control_v1::records::PROTOCOL.into()]
        })).await,Response::App(_)){return Err("register enrollment fixture failed".into());}
    }
    pair.start_replays();
    while !pair.replays_idle(){bm_frame_drive(pair).await?;}
    Ok(())
}
fn ec_copy_provider(pair:&mut SharingHistoryPair,source:usize,name:&str)->Result<usize,String>{
    // Only this fixture's synthetic encrypted registry. New private path,
    // independent Provider/backend, no network or same-path simultaneous use.
    let from=&pair.nodes[source].service;
    let key=from.state_key;
    let original=std::fs::read(state_path(&from.base_path)).map_err(|_|"fixture registry read failed")?;
    let base=pair.temp.path().join(name);
    let path=state_path(&base);
    std::fs::create_dir_all(path.parent().ok_or("fixture registry parent absent")?).map_err(|_|"fixture registry directory failed")?;
    std::fs::write(&path,&original).map_err(|_|"fixture registry copy failed")?;
    let copied=CenteralService::open_with_state_key(base,key)?;
    let reused=copied.persistent_forward_instance==from.persistent_forward_instance;
    copied.enrollment_control.enable_private_fixture();
    // Same outer owned fixture retains every new backend for joined cleanup
    // even if an assertion, timeout or panic interrupts recovery.
    let index=pair.nodes.len();
    pair.nodes.push(SharingHistoryNode{service:copied,replays:super::PeerReplayTasks::default(),generations:HashMap::new(),observed_replays:HashSet::new()});
    if reused{return Err("recovery Provider instance reused".into());}
    Ok(index)
}
async fn ec_recover(pair:&SharingHistoryPair,side:usize,original:&ECReceipt)->Result<ECDormant,String>{
    match ec_call(pair,side,ECCmd::RecoverOperation{original:original.admission.clone(),operation:original.proposal.operation.clone()}).await?{
        ECReply::DormantRetirement(r)=>Ok(r),_=>Err("recovery produced a live or unexpected receipt".into())
    }
}
async fn ec_retire_recovered(pair:&SharingHistoryPair,side:usize,r:ECDormant)->Result<ECDormant,String>{
    match ec_call(pair,side,ECCmd::RetireRecovered{receipt:r}).await?{
        ECReply::DormantRetirement(r) if r.observed_phase==ECPhase::Retired=>Ok(r),
        _=>Err("recovered retirement produced a live or unexpected receipt".into())
    }
}
async fn ec_recovery_exercise(pair:&mut SharingHistoryPair,offered:&ECReceipt)->Result<(),String>{
    // The actual original active operation cannot be reported as dormant.
    if ec_recover(pair,0,offered).await.is_ok(){return Err("live offer recovered as dormant".into());}
    let side=ec_copy_provider(pair,0,"control-recovery-copy")?;
    if ec_live_lookup(pair,side,&offered.admission,&offered.proposal).await.is_ok(){
        return Err("reloaded offer produced a live receipt".into());
    }
    let path=state_path(&pair.nodes[side].service.base_path);
    let initial=std::fs::read(&path).map_err(|_|"fixture registry read failed")?;
    for field in 0..5 {
        let mut old=offered.clone();
        match field{
            0=>old.admission.role=ECRole::Responder,
            1=>old.admission.local_policy_revision=Some(17),
            2=>old.admission.registration_revision.push('x'),
            3=>old.admission.provider_instance.push('x'),
            _=>old.proposal.operation.sequence+=1,
        }
        if ec_recover(pair,side,&old).await.is_ok(){return Err("altered original operation recovered".into());}
    }
    if ec_status(pair,side,&offered.admission,&offered.proposal.id).await.is_ok(){return Err("restored Provider issued live status".into());}
    // The strict barrier is necessary even on a restored visible row; fault
    // injection exercises actual receipt denial without claiming I/O failure.
    pair.nodes[side].service.enrollment_control.fail_next_private_barrier();
    if ec_recover(pair,side,offered).await.is_ok(){return Err("unqualified restored metadata admitted".into());}
    let dormant=ec_recover(pair,side,offered).await?;
    if dormant.observed_phase!=ECPhase::Offered||dormant.proposal!=offered.proposal
        ||ec_recover(pair,side,offered).await?!=dormant{return Err("dormant exact receipt mismatch".into());}
    let encoded=serde_json::to_value(&dormant).map_err(|_|"dormant receipt encode failed")?;
    if encoded.get("peer_transport_generation").is_some()||encoded.get("admission").is_some(){return Err("dormant receipt leaked live context".into());}
    let mut wrong_package=dormant.clone();wrong_package.original_local_policy_revision=Some(17);
    if ec_retire_recovered(pair,side,wrong_package).await.is_ok(){return Err("altered package receipt retired operation".into());}
    if std::fs::read(&path).map_err(|_|"fixture registry read failed")?!=initial{return Err("metadata reconciliation rewrote registry".into());}
    // Actual rename occurs, then deterministic late barrier uncertainty.
    pair.nodes[side].service.enrollment_control.fail_next_private_barrier();
    if ec_retire_recovered(pair,side,dormant.clone()).await.is_ok(){return Err("uncertain terminal success".into());}
    let committed=std::fs::read(&path).map_err(|_|"fixture registry read failed")?;
    if committed==initial{return Err("fault did not reach actual registry rename".into());}
    let persisted=load_state(&pair.nodes[side].service.base_path,pair.nodes[side].service.state_key.as_ref())?;
    let storage=serde_json::to_value(&persisted.session_routes).map_err(|_|"fixture registry encode failed")?;
    if storage[""]["reserved_enrollment_v1"]["reserved"]["rows"][offered.proposal.id.as_str()]["phase"]!="closed"{
        return Err("uncertain committed row diverged from registry".into());
    }
    drop(storage);drop(persisted);
    // Reload that exact committed-but-unqualified terminal state into a
    // genuinely new independent backend; serde-skipped block/lease/proof
    // are absent and cannot be interpreted as a terminal durability proof.
    let restarted=ec_copy_provider(pair,side,"control-terminal-reload")?;
    let restarted_path=state_path(&pair.nodes[restarted].service.base_path);
    let restarted_bytes=std::fs::read(&restarted_path).map_err(|_|"fixture registry read failed")?;
    let mut terminal_guess=offered.clone();terminal_guess.phase=ECPhase::Retired;
    pair.nodes[restarted].service.enrollment_control.fail_next_private_barrier();
    if ec_retire(pair,restarted,terminal_guess).await.is_ok(){return Err("restored terminal receipt bypassed barrier".into());}
    pair.nodes[restarted].service.enrollment_control.fail_next_private_barrier();
    if ec_recover(pair,restarted,offered).await.is_ok(){return Err("restored terminal reconciliation bypassed barrier".into());}
    let terminal=ec_recover(pair,restarted,offered).await?;
    if terminal.observed_phase!=ECPhase::Retired||terminal.proposal!=dormant.proposal
        ||ec_retire_recovered(pair,restarted,dormant).await.is_ok()
        ||ec_retire_recovered(pair,restarted,terminal.clone()).await?!=terminal{
        return Err("exact restored terminal receipt/replay failed".into());
    }
    if std::fs::read(&restarted_path).map_err(|_|"fixture registry read failed")?!=restarted_bytes{
        return Err("terminal barrier or idempotent receipt rewrote registry".into());
    }
    let service=&pair.nodes[restarted].service;
    let account=offered.admission.account.clone();
    let other=if account=="ee".repeat(32){"ef".repeat(32)}else{"ee".repeat(32)};
    service.set_local_public_key(other).await?;service.set_local_public_key(account).await?;
    if ec_recover(pair,restarted,offered).await.is_ok()||ec_retire_recovered(pair,restarted,terminal).await.is_ok(){
        return Err("owner ABA reconciled old operation".into());
    }
    Ok(())
}
#[inline(never)]
fn ec_recovery<'a>(pair:&'a mut SharingHistoryPair,offered:&'a ECReceipt)
    ->std::pin::Pin<Box<dyn std::future::Future<Output=Result<(),String>>+'a>>{
    Box::pin(ec_recovery_exercise(pair,offered))
}
async fn ec_live_lookup(pair:&SharingHistoryPair,side:usize,a:&ECAdmission,p:&ECProposal)->Result<ECReceipt,String>{
    let cmd=match a.role{
        ECRole::Initiator=>ECCmd::LookupOperation{original:a.clone(),operation:p.operation.clone(),direction:p.direction},
        ECRole::Responder=>ECCmd::LookupReview{original:a.clone(),proposal:p.clone()},
    };
    match ec_call(pair,side,cmd).await?{
        ECReply::Receipt(r)=>Ok(r),
        _=>Err("live lookup produced non-live reply".into()),
    }
}
async fn ec_check_live(pair:&SharingHistoryPair,side:usize,expected:&ECReceipt)->Result<(),String>{
    let a=&expected.admission;
    let p=&expected.proposal;
    let path=state_path(&pair.nodes[side].service.base_path);
    let before=std::fs::read(&path).map_err(|_|"fixture registry read failed")?;
    // Look up by the original decision alone, without an issued review ID.
    for _ in 0..2{
        if ec_live_lookup(pair,side,a,p).await?!=*expected{return Err("live lookup receipt mismatch".into());}
    }
    for i in 0..8 {
        let mut changed=a.clone();
        let mut proposal=p.clone();
        match i{
            0=>changed.owner_epoch.push('x'),
            1=>changed.provider_instance.push('x'),
            2=>changed.registration_revision.push('x'),
            3=>changed.local_policy_revision=Some(17),
            4=>changed.peer_transport_generation=if a.peer_transport_generation==1{2}else{1},
            5=>proposal.operation.sequence+=1,
            6=>proposal.direction=ECDirection::InitiatorReceives,
            _=>changed.app_id.push('x'),
        }
        if ec_live_lookup(pair,side,&changed,&proposal).await.is_ok(){return Err("changed live decision resolved".into());}
    }
    if std::fs::read(&path).map_err(|_|"fixture registry read failed")?!=before{
        return Err("live lookup rewrote registry".into());
    }
    Ok(())
}
async fn ec_review_query(pair:&SharingHistoryPair,side:usize,a:&ECAdmission,p:&ECProposal)->Result<ECDormant,String>{
    match ec_call(pair,side,ECCmd::RecoverReview{original:a.clone(),proposal:p.clone()}).await?{
        ECReply::DormantRetirement(r)=>Ok(r),
        _=>Err("review recovery produced active response".into()),
    }
}
async fn ec_review_restart(pair:&mut SharingHistoryPair,local:&ECReceipt)->Result<(),String>{
    let a=&local.admission;
    let p=&local.proposal;
    if ec_review_query(pair,1,a,p).await.is_ok(){return Err("live review reported dormant".into());}
    let side=ec_copy_provider(pair,1,"responder-restart")?;
    if ec_live_lookup(pair,side,a,p).await.is_ok(){return Err("reloaded review produced a live receipt".into());}
    for i in 0..9{
        let mut original=a.clone();
        let mut proposal=p.clone();
        match i {
            0=>original.role=ECRole::Initiator,
            1=>original.provider_instance.push('x'),
            2=>original.owner_epoch.push('x'),
            3=>original.registration_revision.push('x'),
            4=>original.local_policy_revision=Some(17),
            5=>original.peer_transport_generation=0,
            6=>proposal.operation.sequence+=1,
            7=>proposal.direction=ECDirection::InitiatorReceives,
            _=>proposal.responder_device=proposal.initiator_device.clone(),
        }
        if ec_review_query(pair,side,&original,&proposal).await.is_ok(){return Err("altered review recovered".into());}
    }
    pair.nodes[side].service.enrollment_control.fail_next_private_barrier();
    if ec_review_query(pair,side,a,p).await.is_ok(){return Err("unproven review exposed".into());}
    let found=ec_review_query(pair,side,a,p).await?;
    if found.observed_phase!=ECPhase::LocalAccepted || found.proposal!=*p
        || found.local_review_revision!=local.local_review_revision || found.peer_review_revision.is_some(){
        return Err("recovered review differs from local decision".into());
    }
    let mut changed=found.clone();
    changed.local_review_revision.push('x');
    if ec_retire_recovered(pair,side,changed).await.is_ok(){return Err("altered review retired".into());}
    let terminal=ec_retire_recovered(pair,side,found.clone()).await?;
    if ec_retire_recovered(pair,side,found).await.is_ok(){return Err("stale receipt retired again".into());}
    let reload=ec_copy_provider(pair,side,"responder-terminal")?;
    if ec_review_query(pair,reload,a,p).await?!=terminal
        || ec_retire_recovered(pair,reload,terminal.clone()).await?!=terminal{
        return Err("responder retirement was not durable".into());
    }
    Ok(())
}
async fn ec_record(pair:&SharingHistoryPair,side:usize,r:&ECReceipt,action:ECAction)->Result<ECStatus,String>{
    let request=Request::OwnedRecordV1{receipt:Box::new(r.clone()),action:Box::new(action)};
    match bm_frame_handle(&pair.nodes[side].service,EC_APP,request).await{
        Response::OwnedRecordV1(status)=>Ok(*status),
        _=>Err("record request denied".into()),
    }
}
async fn ec_records(pair:&mut SharingHistoryPair,sender:&ECReceipt,receiver:&ECReceipt)->Result<(),String>{
    let operation=centeral_sdk::protocol::SessionOperationId{namespace:"ef".repeat(16),sequence:1};
    let opened=ec_record(pair,0,sender,ECAction::Open{operation}).await?;
    let c=opened.channel;
    let write=ECAction::Write{channel:c.clone(),sequence:1,sealed:b"synthetic envelope".to_vec()};
    let bytes=serde_json::to_vec(&write).map_err(|_|"action serialization")?;
    if serde_json::from_slice::<ECAction>(&bytes).map_err(|_|"action decoding")?!=write
        || format!("{write:?}")!="OwnedRecordActionV1(<redacted>)"{return Err("action codec or redaction".into());}
    if opened.phase!=ECStage::Opening||ec_record(pair,0,sender,write.clone()).await.is_ok(){
        return Err("premature write".into());
    }
    loop{
        if let Ok(s)=ec_record(pair,1,receiver,ECAction::Inspect).await{
            if s.channel!=c||s.phase!=ECStage::Pending||s.pending.is_some(){return Err("wrong pending channel".into());}
            break;
        }
        bm_frame_drive(pair).await?;
    }
    let mut altered=c.clone();
    altered.operation.sequence+=1;
    if ec_record(pair,1,receiver,ECAction::Accept{channel:altered}).await.is_ok(){return Err("changed operation accepted".into());}
    ec_record(pair,1,receiver,ECAction::Accept{channel:c.clone()}).await?;
    while ec_record(pair,0,sender,ECAction::Inspect).await?.phase!=ECStage::Ready{bm_frame_drive(pair).await?;}
    if ec_record(pair,1,receiver,write.clone()).await.is_ok(){return Err("wrong direction write".into());}
    let mut stale=sender.clone();
    stale.admission.peer_transport_generation^=1;
    if ec_record(pair,0,&stale,write.clone()).await.is_ok(){return Err("stale generation write".into());}
    // Discard the successful reply as if IPC closed after enqueue. No ACK
    // has been issued. A second local write must not enqueue even identical bytes.
    drop(ec_record(pair,0,sender,write.clone()).await?);
    if ec_record(pair,0,sender,write.clone()).await.is_ok(){return Err("blind local resend".into());}
    let sent=ec_record(pair,0,sender,ECAction::Inspect).await?;
    if sent.channel!=c || sent.committed!=0 || sent.outstanding!=Some(1) || sent.pending.is_some(){
        return Err("sender pending receipt mismatch".into());
    }
    let mut encoded=serde_json::to_value(&sent).map_err(|_|"sender status encoding")?;
    encoded.as_object_mut().ok_or("status object")?.remove("outstanding");
    if serde_json::from_value::<ECStatus>(encoded).is_ok(){return Err("missing sender receipt accepted".into());}
    loop{
        let s=ec_record(pair,1,receiver,ECAction::Inspect).await?;
        if let Some(data)=s.pending{
            if s.channel!=c||data!=b"synthetic envelope"||s.committed!=0||s.outstanding.is_some(){return Err("wrong record".into());}
            break;
        }
        bm_frame_drive(pair).await?;
    }
    let ack=ECAction::Acknowledge{channel:c.clone(),sequence:1};
    if ec_record(pair,0,sender,ack.clone()).await.is_ok(){return Err("self ACK".into());}
    ec_record(pair,1,receiver,ack).await?;
    loop{
        let status=ec_record(pair,0,sender,ECAction::Inspect).await?;
        if status.channel!=c{return Err("sender channel changed".into());}
        match (status.committed,status.outstanding){
            (0,Some(1))=>bm_frame_drive(pair).await?,
            (1,None)=>break,
            _=>return Err("wrong sender ACK receipt".into()),
        }
    }
    if ec_record(pair,0,sender,write).await.is_ok(){return Err("committed write replayed".into());}
    Ok(())
}
async fn ec_first_round(pair:&mut SharingHistoryPair,a:&[ECAdmission;2])->Result<ECReceipt,String>{
    let offered=ec_offer(pair,&a[0],1).await?;
    Box::pin(ec_check_live(pair,0,&offered)).await?;
    ec_recovery(pair,&offered).await?;
    if ec_offer(pair,&a[0],1).await?!=offered{return Err("duplicate offer changed receipt".into());}
    ec_wait_pending(pair,&a[1],&offered.proposal).await?;
    if ec_live_lookup(pair,1,&a[1],&offered.proposal).await.is_ok(){return Err("pending offer resolved as accepted".into());}
    if ec_review_query(pair,1,&a[1],&offered.proposal).await.is_ok(){return Err("pending review recovered".into());}
    let mut altered=offered.proposal.clone();altered.direction=ECDirection::InitiatorReceives;
    if ec_accept(pair,&a[1],&altered).await.is_ok(){return Err("altered proposal approved".into());}
    let mut stale=a[1].clone();stale.registration_revision.push('x');
    if ec_accept(pair,&stale,&offered.proposal).await.is_ok(){return Err("stale local review approved".into());}
    let local=ec_accept(pair,&a[1],&offered.proposal).await?;
    Box::pin(ec_check_live(pair,1,&local)).await?;
    Box::pin(ec_review_restart(pair,&local)).await?;
    if ec_accept(pair,&a[1],&offered.proposal).await?!=local{return Err("duplicate review changed receipt".into());}
    let accepted=ec_wait_phase(pair,0,&a[0],&offered.proposal.id,ECPhase::PeerAccepted).await?;
    Box::pin(ec_check_live(pair,0,&accepted)).await?;
    Box::pin(ec_records(pair,&accepted,&local)).await?;
    if accepted.peer_review_revision.as_deref()!=Some(local.local_review_revision.as_str()){return Err("peer review receipt mismatch".into());}
    for side in 0..2{
        let svc=&pair.nodes[side].service;
        let s=svc.state.lock().await;
        if s.sessions.iter().any(|session|session.id==offered.proposal.id)||s.session_routes.contains_key(&offered.proposal.id)
            ||s.session_operations.get(EC_APP).is_some(){return Err("reserved control leaked into legacy session maps".into());}
        let persisted=load_state(&svc.base_path,svc.state_key.as_ref())?;
        let wire=serde_json::to_value(&persisted.session_routes).map_err(|_|"registry encode failed")?;
        if wire.get("").is_none()||serde_json::from_value::<BTreeMap<String,Vec<SessionRoute>>>(wire).is_ok(){
            return Err("reserved persistence downgrade fence absent".into());
        }
    }
    let retired=ec_retire(pair,1,local).await?;
    if retired.proposal!=offered.proposal{return Err("retired wrong local proposal".into());}
    ec_wait_phase(pair,0,&a[0],&offered.proposal.id,ECPhase::Retired).await?;
    if ec_record(pair,0,&accepted,ECAction::Inspect).await.is_ok(){return Err("retired lane survived".into());}
    for side in 0..2{
        if ec_live_lookup(pair,side,&a[side],&offered.proposal).await.is_ok(){return Err("retired decision resolved as live".into());}
    }
    if ec_offer(pair,&a[0],1).await.is_ok(){return Err("retired operation reopened".into());}
    Ok(offered)
}
async fn ec_replay_and_aba(pair:&mut SharingHistoryPair,a:&[ECAdmission;2],old:ECReceipt,account:&str)->Result<(),String>{
    // Send an old authenticated peer frame behind the real transport, not
    // through a local SDK bypass. The next valid Offer on that same stream is
    // a FIFO proof that old terminal history did not create a fresh review.
    let replay=PeerFrame::EnrollmentControlV1{control:reserved_admission::control_v1::Wire::Offer{proposal:old.proposal.clone()}};
    pair.swarms[1].send(pair.peer(0),encode_peer_frame(&replay)?).await?;
    let withdrawn=ec_offer(pair,&a[0],2).await?;
    ec_wait_pending(pair,&a[1],&withdrawn.proposal).await?;
    if ec_pending(pair,&a[1]).await?.iter().any(|p|p.id==old.proposal.id){return Err("terminal inbound replayed".into());}
    ec_retire(pair,0,withdrawn.clone()).await?;
    loop{
        if !ec_pending(pair,&a[1]).await?.iter().any(|p|p.id==withdrawn.proposal.id){break;}
        bm_frame_drive(pair).await?;
    }
    let replay=PeerFrame::EnrollmentControlV1{control:reserved_admission::control_v1::Wire::Offer{proposal:withdrawn.proposal.clone()}};
    pair.swarms[1].send(pair.peer(0),encode_peer_frame(&replay)?).await?;
    let second=ec_offer(pair,&a[0],3).await?;
    ec_wait_pending(pair,&a[1],&second.proposal).await?;
    if ec_pending(pair,&a[1]).await?.iter().any(|p|p.id==withdrawn.proposal.id)
        ||ec_accept(pair,&a[1],&withdrawn.proposal).await.is_ok(){return Err("withdrawn pending proposal replayed".into());}
    let initiator=&pair.nodes[0].service;
    let other=if account=="ee".repeat(32){"ef".repeat(32)}else{"ee".repeat(32)};
    initiator.set_local_public_key(other).await?;
    initiator.set_local_public_key(account.into()).await?;
    pair.check_generations()?;
    let local=ec_accept(pair,&a[1],&second.proposal).await?;
    // Observe the responder's actual ACK on the initiating transport and
    // drive that exact event through real dispatch before checking old
    // and explicitly refreshed local admissions both deny the stale row.
    loop{
        let input=pair.swarms[1].receive_admitted().await.ok_or("enrollment ack channel closed")?;
        let seen=matches!(&input.event,crate::net::NetworkEvent::Frame{peer,bytes,..}
            if *peer==pair.peer(0)&&matches!(serde_json::from_slice::<PeerFrame>(bytes),
                Ok(PeerFrame::EnrollmentControlV1{control:reserved_admission::control_v1::Wire::Accepted{proposal,..}}) if proposal==second.proposal));
        let node=&mut pair.nodes[0];
        node.service.handle_peer_event(input.event,&mut node.generations,&mut node.replays).await;
        drop(input.admission);
        if seen{break;}
    }
    if ec_status(pair,0,&a[0],&second.proposal.id).await.is_ok(){return Err("owner ABA accepted old context".into());}
    let fresh=ec_capture(pair,0).await?;
    if ec_live_lookup(pair,0,&a[0],&second.proposal).await.is_ok()
        ||ec_live_lookup(pair,0,&fresh,&second.proposal).await.is_ok(){
        return Err("owner ABA restored live lookup".into());
    }
    if fresh.owner_epoch==a[0].owner_epoch||ec_status(pair,0,&fresh,&second.proposal.id).await.is_ok(){
        return Err("owner ABA grafted stale offer onto current context".into());
    }
    // Exact original local receipt can still retire, with no remote erase
    // claim; the responder explicitly retires its different local receipt.
    ec_retire(pair,0,second).await?;
    ec_retire(pair,1,local).await?;
    Ok(())
}
async fn ec_exercise(pair:&mut SharingHistoryPair)->Result<(),String>{
    let seed:[u8;32]=rand::random();
    let account=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
    bm_frame_link(pair,seed).await?;
    if ec_capture(pair,0).await.is_ok(){return Err("unqualified production gate enabled".into());}
    for node in &pair.nodes{node.service.enrollment_control.enable_private_fixture();}
    bm_frame_ready(pair,&account).await?;
    ec_register(pair).await?;
    let a=[ec_capture(pair,0).await?,ec_capture(pair,1).await?];
    if a[0].owner_epoch.is_empty()||a[1].owner_epoch.is_empty(){return Err("local owner epoch missing".into());}
    let old=ec_first_round(pair,&a).await?;
    ec_replay_and_aba(pair,&a,old,&account).await?;
    Ok(())
}

#[tokio::test(flavor="current_thread")]
#[ignore="actual owned paired Provider metadata-control loopback; isolated fixture only"]
async fn linked_owned_enrollment_control_v1_is_bilateral_and_epoch_bound(){
    if std::env::var("CENTERAL_PRIVATE_ENROLLMENT_CONTROL_FIXTURE").as_deref()!=Ok("1"){panic!("explicit private fixture admission required");}
    let mut pair=SharingHistoryPair::new();
    let result={
        use std::future::Future;
        let mut exercise=Box::pin(ec_exercise(&mut pair));
        let guarded=std::future::poll_fn(|cx|match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||exercise.as_mut().poll(cx))){
            Ok(poll)=>poll,Err(_)=>std::task::Poll::Ready(Err("enrollment fixture panicked".into()))});
        tokio::time::timeout(std::time::Duration::from_secs(180),guarded).await
    };
    let cleanup=tokio::time::timeout(std::time::Duration::from_secs(30),bm_frame_shutdown(&mut pair)).await;
    cleanup.expect("enrollment cleanup timeout").expect("enrollment cleanup failed");
    result.expect("enrollment fixture timeout").expect("enrollment fixture failed");
    println!("CENTERAL_OWNED_ENROLLMENT_CONTROL_V1_METADATA_ONLY_PASS");
}
