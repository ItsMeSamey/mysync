//! Compact ordered payload for the exact guarded own-account MySync route.
//! Separate authenticated capability and magic from the built-in file protocol.
use super::{
    file_payload_wire, linked_device_for_account, CenteralService, OpenSessionWire,
    PeerFrame, PeerReplayRequest, SessionRecord, SessionStatus, SessionTransport,
    SessionWriteContext, ServiceState, Target, MAX_TUNNEL_STREAM_CHUNK,
};

const MAGIC: &[u8; 5] = b"CMSY\x01";
const TAG: u8 = 0;
// Current MySync v1 application Frame::MAX is 600_000 JSON bytes. Only a
// complete single message is eligible; other writes retain exact legacy wire.
const MAX_MESSAGE_BYTES: usize = 600_000;
pub(super) const APP: &str = "dev.itsmesamey.mysync";
pub(super) const PROTOCOL: &str = "mysync.files.v1";

pub(super) fn eligible(session: &SessionRecord) -> bool {
    session.owner_app == APP
        && session.protocol == PROTOCOL
        && session.transport == SessionTransport::ReliableStream
        && session.status == SessionStatus::Open
        && matches!(session.target, Target::Device { .. })
}

pub(super) fn eligible_payload(payload: &[u8]) -> bool {
    let Some(header)=payload.first_chunk::<4>() else { return false; };
    let size=u32::from_be_bytes(*header) as usize;
    (1..=MAX_MESSAGE_BYTES).contains(&size) && payload.len()==size+4
}

pub(super) fn recognized(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

fn encode(session: &str, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.is_empty() {return None;}
    file_payload_wire::encode_binary(MAGIC, TAG, session, payload)
}

pub(super) fn decode(bytes: &[u8]) -> Option<PeerFrame> {
    let (tag, session, payload) = file_payload_wire::decode_binary(MAGIC, bytes)?;
    if tag != TAG || payload.is_empty() {
        return None;
    }
    Some(PeerFrame::SessionPayload {
        app_id: APP.into(),
        session_id: session.into(),
        payload: payload.to_vec(),
        datagram: false,
    })
}

impl CenteralService {
    pub(super) fn mysync_payload_negotiated(&self, peer: &[u8; 32], generation: u64) -> bool {
        self.mysync_payload_sent_hello.supports(peer, generation)
            && self.mysync_payload_received_hello.supports(peer, generation)
    }

    /// A compact receive is more narrowly scoped than the generic JSON lane.
    /// Reuse the consumed authenticated transport generation (earlier admitted
    /// frames drain in order), exact open route and local linked-device proof.
    pub(super) fn mysync_payload_receive_allowed(
        &self,
        state: &ServiceState,
        session: &SessionRecord,
        peer: [u8; 32],
    ) -> bool {
        let Some((event_peer, generation)) = self.peer_event_generation else {
            return false;
        };
        if event_peer != peer
            || !self.mysync_payload_negotiated(&peer, generation)
            || !eligible(session)
            || Self::folder_generic_write_forbidden(state, APP, &session.id)
            || !Self::app_accepts_protocol(state, APP, PROTOCOL)
        {
            return false;
        }
        let Target::Device { device_id } = &session.target else {
            return false;
        };
        let peer_id = hex::encode(peer);
        let Some([route]) = state.session_routes.get(&session.id).map(Vec::as_slice) else {
            return false;
        };
        route.status == SessionStatus::Open
            && route.device_id.as_deref() == Some(peer_id.as_str())
            && peer_id != state.current_device_id
            && linked_device_for_account(state, peer, &route.account_public_key)
            && self.peer_accounts.read().unwrap_or_else(|e| e.into_inner()).get(&peer)
                == Some(&state.local_public_key)
            && if route.initiated_by_local {
                device_id == &peer_id
            } else {
                device_id == &state.current_device_id
            }
    }

    /// Unlike generic writes, a compact MySync send cannot exist without the
    /// original provider-issued context. No retry, repin or JSON fallback once
    /// this path is selected. The ordinary reservation/commit checks run per
    /// fragment under the retained route and local package grant revision.
    pub(super) async fn send_mysync_payload_chunks_bound(
        &self,
        expected: &SessionRecord,
        target: &PeerReplayRequest,
        payload: &[u8],
        context: &SessionWriteContext,
    ) -> Result<(), String> {
        if !self.mysync_payload_negotiated(&target.peer,target.generation){
            return Err("MySync payload capability changed".into());
        }
        self.send_mysync_frames_admitted(expected,target,payload,context,OpenSessionWire::MySync,|_|Ok(()))
            .await.map_err(|(_,error)|error)
    }

    /// One complete typed broad folder message on the existing exact route.
    /// Select the already supported compact or JSON encoding BEFORE sending
    /// any fragment, never retry/fallback after a partial commitment.
    pub(super) async fn send_mysync_folder_payload_admitted(
        &self,expected:&SessionRecord,target:&PeerReplayRequest,payload:&[u8],
        context:&SessionWriteContext,admit:impl FnMut(&ServiceState)->Result<(),String>,
    )->Result<(),(bool,String)>{
        if self.peer_replay_target.is_some()||self.peer_event_generation.is_some(){
            return Err((false,"Original local folder actor unavailable".into()));
        }
        let wire=if self.mysync_payload_negotiated(&target.peer,target.generation){OpenSessionWire::MySync}else{OpenSessionWire::Json};
        self.send_mysync_frames_admitted(expected,target,payload,context,wire,admit).await
    }

    async fn send_mysync_frames_admitted(
        &self,expected:&SessionRecord,target:&PeerReplayRequest,payload:&[u8],
        context:&SessionWriteContext,wire:OpenSessionWire,mut admit:impl FnMut(&ServiceState)->Result<(),String>,
    )->Result<(),(bool,String)>{
        if !eligible(expected)||!eligible_payload(payload){
            return Err((false,"MySync payload session or message changed".into()));
        }
        let mut committed=false;
        for chunk in payload.chunks(MAX_TUNNEL_STREAM_CHUNK){
            let (bytes,_permit)=match wire{
                OpenSessionWire::MySync=>{
                    let size=file_payload_wire::size(&expected.id,chunk).ok_or((committed,"invalid MySync session payload".into()))?;
                    let permit=self.reserve_peer_frame_serialization(size).await.map_err(|error|(committed,error))?;
                    let bytes=encode(&expected.id,chunk).ok_or((committed,"invalid MySync session payload".into()))?;
                    (bytes.into(),permit)
                },
                OpenSessionWire::Json=>self.serialize_peer_value(&super::SessionPayloadFrameRef{
                    frame:"session_payload",app_id:&expected.owner_app,session_id:&expected.id,payload:chunk,datagram:false,
                },"session payload exceeds the peer-frame limit").await.map_err(|error|(committed,error))?,
                _=>return Err((committed,"Original MySync wire unavailable".into())),
            };
            match self.send_open_session_bytes_admitted(expected,target,bytes,wire,Some(context),|state|admit(state)).await{
                Ok(())=>committed=true,
                Err((sent,error))=>return Err((committed||sent,error)),
            }
        }
        Ok(())
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{DeviceRecord, Request, Response, SessionRoute};
    use centeral_sdk::protocol::AppRegistration;
    use centeral_sdk::Handler;
    fn session(owner:&str,protocol:&str,target:Target)->SessionRecord{
        SessionRecord{id:"session".into(),owner_app:owner.into(),target,protocol:protocol.into(),
            transport:SessionTransport::ReliableStream,status:SessionStatus::Open,metadata:Default::default(),created_at:1}
    }
    #[test]
    fn distinct_binary_shape_and_exact_fragment_bytes(){
        let payload=(0..MAX_TUNNEL_STREAM_CHUNK*8+61).map(|i|(i*17) as u8).collect::<Vec<_>>();
        let mut restored=Vec::new();
        for chunk in payload.chunks(MAX_TUNNEL_STREAM_CHUNK){
            let wire=encode("session",chunk).unwrap();
            assert!(recognized(&wire) && !file_payload_wire::recognized(&wire));
            assert_eq!(wire.len(),8+"session".len()+chunk.len());
            let PeerFrame::SessionPayload{app_id,session_id,payload,datagram}=decode(&wire).unwrap() else {panic!()};
            assert_eq!((app_id.as_str(),session_id.as_str(),datagram),(APP,"session",false));
            assert_eq!(payload,chunk);
            restored.extend(payload);
        }
        assert_eq!(restored,payload);
        assert!(encode("session",&[]).is_none());
        assert!(decode(&file_payload_wire::encode_binary(MAGIC,TAG,"session",&[]).unwrap()).is_none());
        assert!(encode("",&[1]).is_none());
        assert!(encode(&"x".repeat(super::super::MAX_SESSION_ID_BYTES+1),&[1]).is_none());
        assert!(encode("session",&vec![0;MAX_TUNNEL_STREAM_CHUNK+1]).is_none());
        let mut wire=encode("session",&[1]).unwrap();
        wire[5]=1;assert!(decode(&wire).is_none());
        let mut wire=encode("session",&[1]).unwrap();
        wire[6..8].copy_from_slice(&u16::MAX.to_be_bytes());assert!(decode(&wire).is_none());
        let mut wire=encode("session",&[1]).unwrap();wire.truncate(7);assert!(decode(&wire).is_none());
        let mut wire=encode("session",&[1]).unwrap();wire[8]=0xff;assert!(decode(&wire).is_none());
        assert!(decode(&file_payload_wire::encode(0,"session",&[1]).unwrap()).is_none());
        let mut oversized=encode("session",&vec![0;MAX_TUNNEL_STREAM_CHUNK]).unwrap();
        oversized.push(0);assert!(decode(&oversized).is_none());
    }
    #[test]
    fn only_complete_bounded_one_message_can_select_raw(){
        let mut frame=(MAX_MESSAGE_BYTES as u32).to_be_bytes().to_vec();
        frame.resize(MAX_MESSAGE_BYTES+4,1);
        assert!(eligible_payload(&frame));
        frame.push(1);assert!(!eligible_payload(&frame));
        frame.pop();frame.pop();assert!(!eligible_payload(&frame));
        assert!(!eligible_payload(&[0,0,0,0]));
        assert!(!eligible_payload(&[0,0,0,1]));
        assert!(eligible_payload(&[0,0,0,1,42]));
        assert!(!eligible_payload(&[0,0,0,1,42,0,0,0,1,43]));
        let mut too_large=((MAX_MESSAGE_BYTES+1) as u32).to_be_bytes().to_vec();
        too_large.resize(MAX_MESSAGE_BYTES+5,1);assert!(!eligible_payload(&too_large));
    }
    #[test]
    fn hello_capability_is_additive_and_strict(){
        #[derive(serde::Deserialize)]
        #[serde(tag="frame",rename_all="snake_case")]
        enum PriorHello{AccountHello{account_public_key:String}}
        let old=serde_json::json!({"frame":"account_hello","account_public_key":"account",
            "device_id":"device","device_name":"fixture","platform":"linux","signature":"signature",
            "file_payload_v1":true});
        let PeerFrame::AccountHello{mysync_payload_v1:false,file_payload_v1:true,..}
            =serde_json::from_value(old.clone()).unwrap() else {panic!()};
        let mut new=old.clone();new["mysync_payload_v1"]=true.into();
        let PeerFrame::AccountHello{mysync_payload_v1:true,..}
            =serde_json::from_value(new.clone()).unwrap() else {panic!()};
        let PriorHello::AccountHello{account_public_key}=serde_json::from_value(new).unwrap();
        assert_eq!(account_public_key,"account");
        for invalid in [serde_json::Value::Null,serde_json::json!("true"),serde_json::json!(1)]{
            let mut value=old.clone();value["mysync_payload_v1"]=invalid;
            assert!(serde_json::from_value::<PeerFrame>(value).is_err());
        }
    }
    #[tokio::test]
    async fn guarded_sender_context_must_remain_exact(){
        let dir=tempfile::tempdir().unwrap();
        let service=CenteralService::open(dir.path().to_owned()).unwrap();
        assert!(matches!(service.handle(APP,Request::RegisterApp(AppRegistration{
            display_name:"Owned MySync fixture".into(),protocols:vec![PROTOCOL.into()]
        })).await,Response::App(_)));
        let peer=[33;32];let peer_id=hex::encode(peer);
        let mut state=service.state.lock().await;
        let account=state.local_public_key.clone();
        let local=state.current_device_id.clone();
        state.devices.push(DeviceRecord{id:peer_id.clone(),name:"Linked fixture".into(),platform:"linux".into(),
            added_at:1,last_seen_at:1,current:false,revoked:false});
        let record=session(APP,PROTOCOL,Target::Device{device_id:peer_id.clone()});
        state.sessions.push(record.clone());
        state.session_routes.insert(record.id.clone(),vec![SessionRoute{controlled:None,account_public_key:account.clone(),
            device_id:Some(peer_id.clone()),initiated_by_local:true,status:SessionStatus::Open}]);
        let route=PeerReplayRequest{peer,generation:7,account:account.clone(),sessions:false};
        let context=SessionWriteContext{provider_generation:state.session_write_generation.as_ref().unwrap().current_for(&service.provider_write_generation).unwrap().to_string(),
            local_policy_revision:None,expected_account:account,expected_local_device:local,
            session_id:record.id.clone(),session_created_at:record.created_at,expected_peer_device:peer_id,
            expected_protocol:PROTOCOL.into(),expected_initiated_by_local:true,peer_transport_generation:7};
        assert!(service.session_write_context_matches(&state,&record,&route,&context));
        for i in 0..5{
            let mut stale=context.clone();
            match i{0=>stale.provider_generation.push('x'),1=>stale.peer_transport_generation+=1,
                2=>stale.local_policy_revision=Some(1),3=>stale.expected_initiated_by_local=false,
                _=>stale.expected_protocol.push('x')}
            assert!(!service.session_write_context_matches(&state,&record,&route,&stale));
        }
        state.devices.last_mut().unwrap().revoked=true;
        assert!(!service.session_write_context_matches(&state,&record,&route,&context));
    }
    #[test]
    fn capability_is_independent_and_generation_bound(){
        let dir=tempfile::tempdir().unwrap();
        let service=CenteralService::open(dir.path().to_owned()).unwrap();
        let peer=[33;32];
        service.file_payload_received_hello.record_authenticated(peer,1,true);
        service.file_payload_sent_hello.record_authenticated(peer,1,true);
        assert!(!service.mysync_payload_negotiated(&peer,1));
        service.mysync_payload_received_hello.record_authenticated(peer,1,true);
        assert!(!service.mysync_payload_negotiated(&peer,1));
        service.mysync_payload_sent_hello.record_authenticated(peer,1,true);
        assert!(service.mysync_payload_negotiated(&peer,1));
        assert!(!service.mysync_payload_negotiated(&peer,2));
        service.mysync_payload_received_hello.record_authenticated(peer,2,false);
        service.mysync_payload_sent_hello.record_authenticated(peer,2,true);
        service.mysync_payload_received_hello.record_authenticated(peer,1,true);
        service.mysync_payload_received_hello.disconnect(&peer,1);
        assert!(!service.mysync_payload_negotiated(&peer,1));
        assert!(!service.mysync_payload_negotiated(&peer,2));
    }
    #[tokio::test]
    async fn receive_requires_exact_local_account_device_session_and_generation(){
        let dir=tempfile::tempdir().unwrap();
        let mut service=CenteralService::open(dir.path().to_owned()).unwrap();
        assert!(matches!(service.handle(APP,Request::RegisterApp(AppRegistration{
            display_name:"Owned MySync test".into(),protocols:vec![PROTOCOL.into()]
        })).await,Response::App(_)));
        let peer=[33;32];let peer_id=hex::encode(peer);
        service.mysync_payload_received_hello.record_authenticated(peer,7,true);
        service.mysync_payload_sent_hello.record_authenticated(peer,7,true);
        service.peer_event_generation=Some((peer,7));
        let mut state=service.state.lock().await;
        let account=state.local_public_key.clone();
        let local=state.current_device_id.clone();
        state.devices.push(DeviceRecord{id:peer_id.clone(),name:"Linked fixture".into(),platform:"linux".into(),
            added_at:1,last_seen_at:1,current:false,revoked:false});
        let mut record=session(APP,PROTOCOL,Target::Device{device_id:local.clone()});
        state.sessions.push(record.clone());
        state.session_routes.insert(record.id.clone(),vec![SessionRoute{controlled:None,account_public_key:account.clone(),
            device_id:Some(peer_id.clone()),initiated_by_local:false,status:SessionStatus::Open}]);
        service.peer_accounts.write().unwrap().insert(peer,account.clone());
        assert!(service.mysync_payload_receive_allowed(&state,&record,peer));
        record.owner_app="other.app".into();assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));record.owner_app=APP.into();
        record.protocol="other.protocol".into();assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));record.protocol=PROTOCOL.into();
        record.transport=SessionTransport::Datagram;assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));record.transport=SessionTransport::ReliableStream;
        record.status=SessionStatus::Closed;assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));record.status=SessionStatus::Open;
        record.target=Target::Device{device_id:peer_id.clone()};assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));
        state.session_routes.get_mut(&record.id).unwrap()[0].initiated_by_local=true;
        assert!(service.mysync_payload_receive_allowed(&state,&record,peer));
        state.devices.last_mut().unwrap().revoked=true;
        assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));
        state.devices.last_mut().unwrap().revoked=false;
        service.peer_accounts.write().unwrap().insert(peer,hex::encode([44;32]));
        assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));
        service.peer_accounts.write().unwrap().insert(peer,account);
        service.mysync_payload_received_hello.record_authenticated(peer,8,true);
        assert!(!service.mysync_payload_receive_allowed(&state,&record,peer));
    }

    #[cfg(all(target_os="linux",feature="mesh-core"))]
    #[tokio::test(flavor="multi_thread",worker_threads=2)]
    #[ignore="owned encrypted paired provider fixture"]
    async fn actual_local_folder_fragment_admission_and_uncertain_partial(){
        use crate::service::loopback_goodput::paired_fixture::OwnedMeshPair;
        use centeral_sdk::protocol::Event;
        use futures::FutureExt;
        use std::{time::Duration,panic::AssertUnwindSafe};

        async fn exercise(pair:&mut OwnedMeshPair)->Result<(),String>{
            pair.setup_runtime_pair().await?;
            let sender=pair.service(0)?;
            let receiver=pair.service(1)?;
            let target_id=pair.pair().side(1)?.device_id.clone();
            let peer=super::super::decode_public_key(&target_id)?;
            for service in [&sender,&receiver]{
                if !matches!(service.handle(APP,Request::RegisterApp(AppRegistration{
                    display_name:"Owned folder admission test".into(),protocols:vec![PROTOCOL.into()],
                })).await,Response::App(_)){return Err("Owned folder registration unavailable".into());}
            }
            let Response::Session(session)=sender.handle(APP,Request::OpenSession{
                target:Target::Device{device_id:target_id},protocol:PROTOCOL.into(),
                transport:SessionTransport::ReliableStream,metadata:Default::default(),
            }).await else{return Err("Owned original folder Open unavailable".into());};
            let id=session.id;
            tokio::time::timeout(Duration::from_secs(10),async{
                loop{
                    if receiver.state.lock().await.sessions.iter().any(|row|row.id==id&&row.status==SessionStatus::Requested){break;}
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.map_err(|_|"Owned receiver Open absent")?;
            if receiver.handle(APP,Request::AcceptSession{session_id:id.clone()}).await!=Response::Applied{
                return Err("Owned receiver Accept unavailable".into());
            }
            let (session,route,context)=tokio::time::timeout(Duration::from_secs(10),async{
                loop{
                    let found={
                        let state=sender.state.lock().await;
                        state.sessions.iter().find(|row|row.id==id&&row.status==SessionStatus::Open)
                            .and_then(|row|Some((row.clone(),sender.open_session_payload_route(&state,row,peer)?,
                                                sender.current_session_write_context(&state,APP,&id)?)))
                    };
                    if let Some((row,route,context))=found{
                        if sender.mysync_payload_negotiated(&route.peer,route.generation){break (row,route,context);}
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.map_err(|_|"Owned exact compact encrypted route unavailable")?;
            let body_len=MAX_TUNNEL_STREAM_CHUNK*2+11;
            let mut message=(body_len as u32).to_be_bytes().to_vec();
            message.extend((0..body_len).map(|i|(i%251) as u8));
            let mut calls=0;
            let rejected=sender.send_mysync_folder_payload_admitted(&session,&route,&message,&context,|_|{
                calls+=1;Err("Owned original local admission refused".into())
            }).await;
            if !matches!(rejected,Err((false,_)))||calls!=1{return Err("Before-effect refusal receipt changed".into());}
            let marker=[0,0,0,1,0xc7];
            sender.send_mysync_folder_payload_admitted(&session,&route,&marker,&context,|_|Ok(()))
                .await.map_err(|(_,error)|error)?;
            let mut calls=0;
            let partial=sender.send_mysync_folder_payload_admitted(&session,&route,&message,&context,|_|{
                calls+=1;if calls==1{Ok(())}else{Err("Owned original local admission retired".into())}
            }).await;
            if !matches!(partial,Err((true,_)))||calls!=2{return Err("Partial commitment uncertainty changed".into());}
            // Close the exact original after unknown partial effect. No
            // replacement/retry/fallback or later payload on this session.
            if sender.handle(APP,Request::CloseSession{session_id:id.clone()}).await!=Response::Applied{
                return Err("Owned original session Close unavailable".into());
            }
            let expected=[marker.as_slice(),&message[..MAX_TUNNEL_STREAM_CHUNK]].concat();
            let received=tokio::time::timeout(Duration::from_secs(10),async{
                loop{
                    let state=receiver.state.lock().await;
                    let closed=state.sessions.iter().any(|row|row.id==id&&row.status==SessionStatus::Closed);
                    if closed{
                        let bytes=state.events.get(APP).into_iter().flatten().filter_map(|row|match row.event.as_ref(){
                            Event::SessionData{session_id,payload}if session_id.as_str()==id.as_str()=>Some(payload.as_slice()),
                            _=>None,
                        }).flatten().copied().collect::<Vec<_>>();
                        break bytes;
                    }
                    drop(state);tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.map_err(|_|"Owned receiver terminal Close unavailable")?;
            if received!=expected{return Err("Owned actual peer bytes differ or forbidden fragment replayed".into());}
            Ok(())
        }
        let mut pair=OwnedMeshPair::new().expect("owned actual paired folder fixture");
        let result=tokio::time::timeout(Duration::from_secs(90),AssertUnwindSafe(exercise(&mut pair)).catch_unwind()).await;
        let cleanup=tokio::time::timeout(Duration::from_secs(60),pair.cleanup()).await;
        assert!(matches!(cleanup,Ok(Ok(())))&&pair.owned_remaining().is_empty(),"Owned paired folder cleanup incomplete");
        match result{
            Ok(Ok(Ok(())))=>{},
            Ok(Ok(Err(error)))=>panic!("Owned actual folder fragment admission failed: {error}"),
            Ok(Err(_))=>panic!("Owned actual folder fragment admission panicked"),
            Err(_)=>panic!("Owned actual folder fragment admission timed out"),
        }
    }
}
