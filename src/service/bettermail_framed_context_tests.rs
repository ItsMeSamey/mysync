// Test-only app-specific proof through actual paired Provider sessions. No app
// code, credentials, private data, or automatic feature admission.
const BM_FRAME_APP: &str = "app.smallthingz.bettermail";
const BM_FRAME_PROTOCOL: &str = "bettermail.sync.framed.v1";
const BM_FRAME_OBSERVER: &str = "test.bettermail-framed-observer";

// Large debug-build Provider Handler futures are boxed at this call boundary,
// rather than embedded repeatedly in a single monolithic fixture poll. The
// application protocol, actual Handler calls, and fixture assertions are
// unchanged. No larger thread stack or runtime override is required.
type BmFixtureFuture<'a,T> = std::pin::Pin<Box<dyn std::future::Future<Output=T> + 'a>>;

#[inline(never)]
fn bm_frame_handle<'a>(service: &'a CenteralService, app: &'a str, request: Request)
    -> BmFixtureFuture<'a,Response> {
    Box::pin(service.handle(app,request))
}

#[inline(never)]
fn bm_frame_link(pair: &mut SharingHistoryPair, seed: [u8;32])
    -> BmFixtureFuture<'_,Result<(),String>> {
    Box::pin(linked_device_setup(pair,seed))
}

#[inline(never)]
fn bm_frame_drive(pair: &mut SharingHistoryPair) -> BmFixtureFuture<'_,Result<(),String>> {
    Box::pin(pair.drive())
}

#[inline(never)]
fn bm_frame_shutdown(pair: &mut SharingHistoryPair) -> BmFixtureFuture<'_,Result<(),String>> {
    Box::pin(pair.shutdown())
}

async fn bm_frame_poll(pair: &SharingHistoryPair, side: usize, app: &str,
                       cursor: &mut u64) -> Result<Vec<EventRecord>, String> {
    let Response::Events(events) = bm_frame_handle(&pair.nodes[side].service,app,
        Request::PollEvents { after_sequence: *cursor, limit: 64 }).await else {
        return Err("fixture event poll rejected".into());
    };
    for record in &events {
        if record.sequence <= *cursor { return Err("fixture cursor repeated".into()); }
        *cursor = record.sequence;
    }
    Ok(events)
}

async fn bm_frame_drain(pair: &mut SharingHistoryPair, side: usize, cursor: &mut u64,
                        session: &str, expected: &[u8]) -> Result<(), String> {
    let mut received = Vec::new();
    loop {
        for record in bm_frame_poll(pair, side, BM_FRAME_APP, cursor).await? {
            if let Event::SessionData { session_id, payload } = record.event {
                if session_id != session || payload.is_empty() || payload.len() > expected.len().saturating_sub(received.len()) {
                    return Err("unexpected session or framed byte count".into());
                }
                received.extend_from_slice(&payload);
                if !expected.starts_with(&received) { return Err("framed bytes reordered or replaced".into()); }
            }
        }
        if received == expected {return Ok(());}
        bm_frame_drive(pair).await?;
    }
}

async fn bm_frame_context(pair: &SharingHistoryPair, side: usize, id: &str,
                          account: &str, generations: [u64;2]) -> Result<SessionWriteContext,String> {
    let service = &pair.nodes[side].service;
    let Response::Session(session) = bm_frame_handle(service,BM_FRAME_APP,Request::GetSession{session_id:id.into()}).await else {return Err("fixture session unavailable".into());};
    let Response::SessionPeer(peer) = bm_frame_handle(service,BM_FRAME_APP,Request::GetSessionPeer{session_id:id.into()}).await else {return Err("fixture peer unavailable".into());};
    let Response::SessionWriteContext(context) = bm_frame_handle(service,BM_FRAME_APP,Request::GetSessionWriteContext{session_id:id.into()}).await else {return Err("fixture typed context unavailable".into());};
    let local = hex::encode(pair.swarms[side+1].local_public_key());
    let remote = hex::encode(pair.peer(side));
    let target = if side==0 {&remote} else {&local};
    if session.id!=id || session.owner_app!=BM_FRAME_APP || session.status!=SessionStatus::Open || session.protocol!=BM_FRAME_PROTOCOL
        || session.transport!=SessionTransport::ReliableStream || session.created_at==0
        || session.target!=(Target::Device{device_id:target.clone()}) || local==remote
        || peer.session_id!=id || peer.account_public_key!=account || peer.device_id!=remote || peer.initiated_by_local!=(side==0)
        || context.provider_generation.is_empty() || context.local_policy_revision.is_some()
        || context.expected_account!=account || context.expected_local_device!=local || context.expected_peer_device!=remote
        || context.session_id!=id || context.session_created_at!=session.created_at || context.expected_protocol!=BM_FRAME_PROTOCOL
        || context.expected_initiated_by_local!=(side==0) || generations[side]==0 || context.peer_transport_generation!=generations[side]
    { return Err("fixture context did not match exact observed owner/route".into()); }
    Ok(context)
}

async fn bm_frame_write(pair:&SharingHistoryPair,side:usize,context:&SessionWriteContext,bytes:&[u8])->Result<(),String>{
    if bm_frame_handle(&pair.nodes[side].service,BM_FRAME_APP,Request::SessionWriteIfCurrent{
        context:context.clone(),payload:bytes.to_vec()}).await!=Response::Applied{return Err("current typed fixture write rejected".into());}
    Ok(())
}

async fn bm_frame_ready(pair:&mut SharingHistoryPair,account:&str)->Result<[u64;2],String>{
    // This is an own-account linked fixture, not the separate People handshake.
    loop {
        pair.start_replays();let mut ready=pair.replays_idle();
        for side in 0..2 {
            let peer=pair.peer(side);let node=&pair.nodes[side];
            ready &= node.service.peer_has_account_proof(peer)
                && node.service.peer_account_id(peer)==account
                && node.service.peer_is_trusted(peer).await
                && !node.observed_replays.is_empty()
                && pair.swarms[side+1].connection_generation(&peer).is_some_and(|g|node.generations.get(&peer)==Some(&g));
        }
        if ready{break;}bm_frame_drive(pair).await?;
    }
    let generations=[pair.swarms[1].connection_generation(&pair.peer(0)).ok_or("fixture owner generation missing")?,
        pair.swarms[2].connection_generation(&pair.peer(1)).ok_or("fixture peer generation missing")?];
    pair.fixed_generations=Some(generations);pair.check_generations()?;
    Ok(generations)
}

async fn bm_frame_register(pair:&mut SharingHistoryPair)->Result<([u64;2],[u64;2]),String>{
    for node in &pair.nodes {
        for (app,protocol) in [(BM_FRAME_APP,BM_FRAME_PROTOCOL),(BM_FRAME_OBSERVER,"test.bettermail-framed-observer.v1")] {
            if !matches!(bm_frame_handle(&node.service,app,Request::RegisterApp(AppRegistration{display_name:"Synthetic app framing".into(),protocols:vec![protocol.into()]})).await,Response::App(_)) {
                return Err("fixture app registration rejected".into());
            }
        }
    }
    let mut cursor=[0u64;2];let mut observer_cursor=[0u64;2];
    for side in 0..2 {
        bm_frame_poll(pair,side,BM_FRAME_APP,&mut cursor[side]).await?;
        bm_frame_poll(pair,side,BM_FRAME_OBSERVER,&mut observer_cursor[side]).await?;
    }
    Ok((cursor,observer_cursor))
}

async fn bm_frame_open(pair:&mut SharingHistoryPair,cursor:&mut [u64;2])->Result<String,String>{
    let target=Target::Device{device_id:hex::encode(pair.peer(0))};
    let Response::Session(open)=bm_frame_handle(&pair.nodes[0].service,BM_FRAME_APP,Request::OpenSession{target:target.clone(),protocol:BM_FRAME_PROTOCOL.into(),transport:SessionTransport::ReliableStream,metadata:BTreeMap::new()}).await else{return Err("fixture open failed".into());};
    let id=open.id.clone();
    loop {
        let mut requested=false;
        for record in bm_frame_poll(pair,1,BM_FRAME_APP,&mut cursor[1]).await? {
            if let Event::SessionRequested(session)=record.event {
                if session.id!=id || session.owner_app!=BM_FRAME_APP || session.target!=target || session.protocol!=BM_FRAME_PROTOCOL || session.transport!=SessionTransport::ReliableStream{return Err("wrong incoming fixture session".into());}
                requested=true;
            }
        }
        if requested{break;}bm_frame_drive(pair).await?;
    }
    if bm_frame_handle(&pair.nodes[1].service,BM_FRAME_APP,Request::AcceptSession{session_id:id.clone()}).await!=Response::Applied{return Err("fixture accept failed".into());}
    loop {
        let mut ready=true;
        for side in 0..2 {
            ready &= matches!(bm_frame_handle(&pair.nodes[side].service,BM_FRAME_APP,Request::GetSession{session_id:id.clone()}).await,Response::Session(s) if s.status==SessionStatus::Open);
        }
        if ready{break;}bm_frame_drive(pair).await?;
    }
    Ok(id)
}

async fn bm_frame_exchange(pair:&mut SharingHistoryPair,id:&str,cursor:&mut [u64;2],
                           contexts:&[SessionWriteContext;2])->Result<(),String>{
    // Frame payloads are opaque synthetic bytes at the Provider boundary;
    // the private application's actual AEAD/framing decoder is separate.
    let first=[0,0,0,5,0x41,0x00,0x42,0xff,0x43];let second=[0,0,0,3,0x81,0x82,0x83];
    let mut expected=first.to_vec();expected.extend_from_slice(&second);
    bm_frame_write(pair,0,&contexts[0],&first[..2]).await?;
    bm_frame_write(pair,0,&contexts[0],&first[2..5]).await?;
    let mut joined=first[5..].to_vec();joined.extend_from_slice(&second);
    bm_frame_write(pair,0,&contexts[0],&joined).await?;
    bm_frame_drain(pair,1,&mut cursor[1],id,&expected).await?;
    let reverse=[0,0,0,2,0x90,0x91];bm_frame_write(pair,1,&contexts[1],&reverse).await?;
    bm_frame_drain(pair,0,&mut cursor[0],id,&reverse).await?;
    Ok(())
}

async fn bm_frame_negative(pair:&mut SharingHistoryPair,id:&str,cursor:&mut [u64;2],
                           observer_cursor:&mut [u64;2],contexts:&[SessionWriteContext;2])->Result<(),String>{
    // Ten mismatches and another package/app route, no generic fallback.
    for side in 0..2 {
        for field in 0..10 {
            let mut stale=contexts[side].clone();match field {
                0=>stale.provider_generation.push('x'),1=>stale.expected_account.push('x'),2=>stale.expected_local_device.push('x'),
                3=>stale.session_id.push('x'),4=>stale.session_created_at=stale.session_created_at.wrapping_add(1),
                5=>stale.expected_peer_device.push('x'),6=>stale.expected_protocol.push('x'),
                7=>stale.expected_initiated_by_local=!stale.expected_initiated_by_local,
                8=>stale.peer_transport_generation=stale.peer_transport_generation.wrapping_add(1),_=>stale.local_policy_revision=Some(1),
            }
            if !matches!(bm_frame_handle(&pair.nodes[side].service,BM_FRAME_APP,Request::SessionWriteIfCurrent{context:stale,payload:vec![0xEE]}).await,Response::Error{..}){return Err("altered context unexpectedly admitted".into());}
        }
        if !matches!(bm_frame_handle(&pair.nodes[side].service,BM_FRAME_OBSERVER,Request::SessionWriteIfCurrent{context:contexts[side].clone(),payload:vec![0xEE]}).await,Response::Error{..}){return Err("wrong app unexpectedly admitted".into());}
        // A valid same-stream marker fences the negative batch by FIFO; no
        // arbitrary sleep or expectation of one event per submitted write.
        let marker=[0,0,0,1,0xC7];bm_frame_write(pair,side,&contexts[side],&marker).await?;
        bm_frame_drain(pair,1-side,&mut cursor[1-side],id,&marker).await?;
    }
    for side in 0..2 {
        for event in bm_frame_poll(pair,side,BM_FRAME_OBSERVER,&mut observer_cursor[side]).await? {
            if matches!(event.event,Event::SessionData{..}|Event::SessionRequested(_)){return Err("unrelated fixture app observed subject session".into());}
        }
    }
    Ok(())
}

async fn bm_frame_owner_aba(pair:&mut SharingHistoryPair,id:&str,account:&str,
    generations:[u64;2],cursor:&mut [u64;2],contexts:&mut [SessionWriteContext;2])->Result<(),String>{
    // No real owner, device or external network: the original fixture's two synthetic
    // linked Providers retain the same exact route while owner A -> B -> A.
    for device_change in [false,true] {
        let old=contexts[0].clone();
        {
            let service=&pair.nodes[0].service;
            if device_change {
                let other=["d1","d2","d3"].into_iter().map(|value|value.repeat(32))
                    .find(|value|value!=&old.expected_local_device && value!=&old.expected_peer_device)
                    .ok_or("fixture alternate device unavailable")?;
                service.set_current_device_identity(other).await?;
                service.set_current_device_identity(old.expected_local_device.clone()).await?;
            } else {
                let other=if account=="a1".repeat(32) {"a2".repeat(32)} else {"a1".repeat(32)};
                service.set_local_public_key(other).await?;
                service.set_local_public_key(account.into()).await?;
            }
            if !matches!(bm_frame_handle(service,BM_FRAME_APP,Request::SessionWriteIfCurrent{
                context:old.clone(),payload:vec![0xEE]}).await,
                Response::Error{code,..} if code=="session_write_context_changed"){
                return Err("retired owner context unexpectedly admitted".into());
            }
        }
        let fresh=bm_frame_context(pair,0,id,account,generations).await?;
        if fresh.provider_generation==old.provider_generation {
            return Err("explicit fresh context reused retired owner generation".into());
        }
        contexts[0]=fresh;
        let marker=[0,0,0,1,0xA7];
        bm_frame_write(pair,0,&contexts[0],&marker).await?;
        bm_frame_drain(pair,1,&mut cursor[1],id,&marker).await?;
    }
    Ok(())
}

async fn bm_frame_close(pair:&mut SharingHistoryPair,id:&str,contexts:&[SessionWriteContext;2])->Result<(),String>{
    if bm_frame_handle(&pair.nodes[0].service,BM_FRAME_APP,Request::CloseSession{session_id:id.into()}).await!=Response::Applied{return Err("fixture close failed".into());}
    loop {
        let mut closed=true;for side in 0..2{closed &= matches!(bm_frame_handle(&pair.nodes[side].service,BM_FRAME_APP,Request::GetSession{session_id:id.into()}).await,Response::Session(s) if s.status==SessionStatus::Closed);}
        if closed{break;}bm_frame_drive(pair).await?;
    }
    for side in 0..2 {
        if !matches!(bm_frame_handle(&pair.nodes[side].service,BM_FRAME_APP,Request::SessionWriteIfCurrent{context:contexts[side].clone(),payload:vec![0xEE]}).await,Response::Error{..})
            || !matches!(bm_frame_handle(&pair.nodes[side].service,BM_FRAME_APP,Request::GetSessionWriteContext{session_id:id.into()}).await,Response::Error{..}) {return Err("closed fixture session retained write authority".into());}
    }
    pair.check_generations()?;
    Ok(())
}

async fn bm_frame_exercise(pair:&mut SharingHistoryPair)->Result<(),String>{
    let seed:[u8;32]=rand::random();
    let account=hex::encode(peeroxide::KeyPair::from_seed(seed).public_key);
    // First setup has its own bounded poll, not nested within a large
    // multi-Handler orchestration state.
    bm_frame_link(pair,seed).await?;
    let generations=bm_frame_ready(pair,&account).await?;
    let (mut cursor,mut observer_cursor)=bm_frame_register(pair).await?;
    let id=bm_frame_open(pair,&mut cursor).await?;
    let mut contexts=[bm_frame_context(pair,0,&id,&account,generations).await?,
        bm_frame_context(pair,1,&id,&account,generations).await?];
    bm_frame_exchange(pair,&id,&mut cursor,&contexts).await?;
    bm_frame_negative(pair,&id,&mut cursor,&mut observer_cursor,&contexts).await?;
    bm_frame_owner_aba(pair,&id,&account,generations,&mut cursor,&mut contexts).await?;
    bm_frame_close(pair,&id,&contexts).await?;
    Ok(())
}

#[tokio::test(flavor="current_thread")]
#[ignore="owned paired Provider loopback; explicitly isolated runner only"]
async fn linked_owned_framed_session_context_delivers_only_current(){
    use std::{future::Future,time::Duration};
    let mut pair=SharingHistoryPair::new();
    let result={let exercise=bm_frame_exercise(&mut pair);tokio::pin!(exercise);
        let guarded=std::future::poll_fn(|cx|match std::panic::catch_unwind(std::panic::AssertUnwindSafe(||exercise.as_mut().poll(cx))){
            Ok(poll)=>poll,Err(_)=>std::task::Poll::Ready(Err("fixture exercise panicked".into()))});
        tokio::time::timeout(Duration::from_secs(120),guarded).await};
    let cleanup=tokio::time::timeout(Duration::from_secs(30),bm_frame_shutdown(&mut pair)).await;
    assert!(matches!(cleanup,Ok(Ok(()))),"owned fixture cleanup failed");
    assert!(matches!(result,Ok(Ok(()))),"owned framed fixture failed: {result:?}");
    // Fixed public fixture counts only, after successful owned shutdown.
    println!("BETTERMAIL_FRAMED_PROVIDER_SESSION_PASS forward=16 reverse=6 denial_markers=10 mismatched_contexts=20 wrong_apps=2 closed=2 owner_aba_denied=2 fresh_markers=2");
}
