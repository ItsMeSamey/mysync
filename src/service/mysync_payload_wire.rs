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
        if !eligible(expected)
            || !eligible_payload(payload)
            || !self.mysync_payload_negotiated(&target.peer, target.generation)
        {
            return Err("MySync payload session or capability changed".into());
        }
        for chunk in payload.chunks(MAX_TUNNEL_STREAM_CHUNK) {
            let size = file_payload_wire::size(&expected.id, chunk)
                .ok_or("invalid MySync session payload")?;
            let _permit = self.reserve_peer_frame_serialization(size).await?;
            let bytes = encode(&expected.id, chunk).ok_or("invalid MySync session payload")?;
            self.send_open_session_bytes(
                expected, target, bytes.into(), OpenSessionWire::MySync, Some(context),
            ).await?;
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
}
