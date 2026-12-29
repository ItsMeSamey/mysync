//! Compact representation of one built-in file session's reliable payload.
use super::{MAX_SESSION_ID_BYTES, MAX_TUNNEL_STREAM_CHUNK, PeerFrame};

const MAGIC: &[u8; 5] = b"CFSP\x01";
const HEADER: usize = MAGIC.len() + 1 + 2;
const APPS: [&str; 2] = [
    "com.smallthingz.centeral.files",
    "com.smallthingz.centeral.files.qa",
];

impl super::CenteralService {
    pub(super) async fn file_payload_route_open(&self, session: &str, peer: [u8; 32]) -> bool {
        self.file_payload_route_matches(&*self.state.lock().await, session, peer)
    }

    pub(super) fn file_payload_route_matches(
        &self,
        state: &super::ServiceState,
        session: &str,
        peer: [u8; 32],
    ) -> bool {
        let Some([route]) = state.session_routes.get(session).map(Vec::as_slice) else {
            return false;
        };
        route.status == super::SessionStatus::Open
            && route.device_id.as_deref() == Some(hex::encode(peer).as_str())
            && self
                .peer_accounts
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&peer)
                == Some(&route.account_public_key)
    }

    // Test entry for the existing obsolete-writer regression. Production sends
    // keep the original session identity and route from the request admission.
    #[cfg(test)]
    pub(super) async fn send_file_payload_chunks(
        &self,
        network: &crate::net::Swarm,
        (peer, generation): ([u8; 32], u64),
        tag: u8,
        session: &str,
        payload: &[u8],
    ) -> Result<(), String> {
        let app = APPS.get(usize::from(tag)).ok_or("invalid file app tag")?;
        if !network.is_current_generation(&peer, generation) { return Err("file transport generation changed".into()); }
        let (expected, target) = {
            let state = self.state.lock().await;
            let expected = state.sessions.iter().find(|record| record.id == session && record.owner_app == *app && eligible(record))
                .ok_or("file session changed")?.clone();
            let target = self.open_session_payload_route(&state, &expected, peer).filter(|target| target.generation == generation)
                .ok_or("file session route changed")?;
            (expected, target)
        };
        self.send_file_payload_chunks_bound(&expected, &target, tag, payload, None).await
    }

    pub(super) async fn send_file_payload_chunks_bound(
        &self, expected: &super::SessionRecord, target: &super::PeerReplayRequest,
        tag: u8, payload: &[u8], context: Option<&super::SessionWriteContext>,
    ) -> Result<(), String> {
        if !eligible(expected) || APPS.get(usize::from(tag)).copied() != Some(expected.owner_app.as_str()) {
            return Err("file payload session or application changed".into());
        }
        let session = expected.id.as_str();
        // An empty stream write still has one payload frame on the original path.
        let fragments = payload
            .chunks(MAX_TUNNEL_STREAM_CHUNK)
            .chain(payload.is_empty().then_some(&[][..]));
        for chunk in fragments {
            let size = size(session, chunk).ok_or("invalid file session payload")?;
            let _permit = self.reserve_peer_frame_serialization(size).await?;
            let bytes = encode(tag, session, chunk).ok_or("invalid file session payload")?;
            self.send_open_session_bytes(expected, target, bytes.into(), super::OpenSessionWire::File, context).await?;
        }
        Ok(())
    }

    /// Original retained native file actor. The same negotiated binary or
    /// existing JSON peer frame is selected ONCE before any fragment; neither
    /// path can bypass the current exact immutable offer/ledger/owner guard.
    #[cfg(all(target_os="linux",feature="desktop-native-control-file"))]
    pub(super) async fn send_native_control_file_payload(&self,
        operation:&centeral_sdk::protocol::SessionOperationId,
        owner:&super::local_integration::control_file::ControlReviewedFileOwner,
        offer:&centeral_sdk::file_transfer::TransferOffer,
        context:&super::SessionWriteContext,payload:Vec<u8>,
        mut admit:impl FnMut(&super::ServiceState)->Result<(),String>)->Result<(),(bool,String)>{
        use super::{SessionStatus,SessionPayloadFrameRef,OpenSessionWire,session_operation};
        let app="com.smallthingz.centeral.files";
        // Broker has already encoded the typed CTF1 frame. Check exact
        // bounded header without copying/decoding its potentially full chunk.
        if payload.len()<9||payload.len()>centeral_sdk::file_transfer::MAX_FRAME_BYTES
            ||&payload[..4]!=b"CTF1"
            ||u32::from_be_bytes(payload[4..8].try_into().expect("bounded header")) as usize!=payload.len()-8{
            return Err((false,"Original Control file frame invalid".into()));
        }
        let (session,target)={
            let state=self.state.lock().await;
            let current=state.sessions.iter().find(|row|row.id==context.session_id&&row.owner_app==app&&row.status==SessionStatus::Open)
                .ok_or((false,"Original Control file session changed".into()))?;
            let peer=super::decode_public_key(&owner.peer).map_err(|_|(false,"Original Control linked device changed".into()))?;
            let target=self.open_session_payload_route(&state,current,peer).ok_or((false,"Original Control file route changed".into()))?;
            if !session_operation::native_file_operation(&state,operation,current,offer)
                ||owner.check_original_locked(self,&state).is_err()||!self.session_write_context_matches(&state,current,&target,context)
                ||admit(&state).is_err(){return Err((false,"Original Control file owner changed".into()));}
            (current.clone(),target)
        };
        let tag=app_tag(app).ok_or((false,"Original Control file application unavailable".into()))?;
        let binary=self.file_payload_negotiated(&target.peer,target.generation)&&self.file_payload_route_open(&session.id,target.peer).await;
        let mut committed=false;
        for chunk in payload.chunks(MAX_TUNNEL_STREAM_CHUNK){
            let (bytes,_permit,wire)=if binary{
                let size=size(&session.id,chunk).ok_or((committed,"Original Control file frame invalid".into()))?;
                let permit=self.reserve_peer_frame_serialization(size).await.map_err(|e|(committed,e))?;
                let bytes:std::sync::Arc<[u8]>=encode(tag,&session.id,chunk).ok_or((committed,"Original Control file frame invalid".into()))?.into();
                (bytes,permit,OpenSessionWire::File)
            }else{
                let (bytes,permit)=self.serialize_peer_value(&SessionPayloadFrameRef{frame:"session_payload",app_id:app,
                    session_id:&session.id,payload:chunk,datagram:false},"Original Control file frame exceeds bound").await.map_err(|e|(committed,e))?;
                (bytes,permit,OpenSessionWire::Json)
            };
            match self.send_open_session_bytes_for_owner(&session,&target,bytes,wire,Some(context),Some(session_operation::NativeSessionOwner::ControlFile),|state|{
                if !session_operation::native_file_operation(state,operation,&session,offer){return Err("Original Control file session changed".into());}
                owner.check_original_locked(self,state).map_err(str::to_owned)?;
                admit(state)
            }).await{
                Ok(())=>committed=true,
                Err((effect,e))=>return Err((effect||committed,e)),
            }
        }
        Ok(())
    }

    pub(super) fn file_payload_negotiated(&self, peer: &[u8; 32], generation: u64) -> bool {
        self.file_payload_sent_hello.supports(peer, generation)
            && self.file_payload_received_hello.supports(peer, generation)
    }
}

pub(super) fn eligible(session: &super::SessionRecord) -> bool {
    session.protocol == centeral_sdk::file_transfer::PROTOCOL
        && matches!(
            session.target,
            super::Target::Device { .. } | super::Target::AccountDevice { .. }
        )
}

pub(super) fn app_tag(app_id: &str) -> Option<u8> {
    APPS.iter()
        .position(|id| *id == app_id)
        .map(|index| index as u8)
}

pub(super) fn recognized(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

pub(super) fn size(session: &str, payload: &[u8]) -> Option<usize> {
    if session.is_empty()
        || session.len() > MAX_SESSION_ID_BYTES
        || payload.len() > MAX_TUNNEL_STREAM_CHUNK
    {
        return None;
    }
    Some(HEADER + session.len() + payload.len())
}

pub(super) fn encode_binary(magic: &[u8; 5], tag: u8, session: &str, payload: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(size(session, payload)?);
    bytes.extend_from_slice(magic);
    bytes.push(tag);
    bytes.extend_from_slice(&u16::try_from(session.len()).ok()?.to_be_bytes());
    bytes.extend_from_slice(session.as_bytes());
    bytes.extend_from_slice(payload);
    Some(bytes)
}

pub(super) fn decode_binary<'a>(magic: &[u8; 5], bytes: &'a [u8]) -> Option<(u8, &'a str, &'a [u8])> {
    let rest = bytes.strip_prefix(magic.as_slice())?;
    let (&tag, rest) = rest.split_first()?;
    let (length, rest) = rest.split_at_checked(2)?;
    let (session, payload) =
        rest.split_at_checked(usize::from(u16::from_be_bytes(length.try_into().ok()?)))?;
    let session = std::str::from_utf8(session).ok()?;
    size(session, payload)?;
    Some((tag, session, payload))
}

pub(super) fn encode(tag: u8, session: &str, payload: &[u8]) -> Option<Vec<u8>> {
    APPS.get(usize::from(tag))?;
    encode_binary(MAGIC, tag, session, payload)
}

pub(super) fn decode(bytes: &[u8]) -> Option<PeerFrame> {
    let (tag, session, payload) = decode_binary(MAGIC, bytes)?;
    let app = APPS.get(usize::from(tag))?;
    Some(PeerFrame::SessionPayload {
        app_id: (*app).into(),
        session_id: session.into(),
        payload: payload.to_vec(),
        datagram: false,
    })
}

/// Metadata from decoded frames on one owned receiver, independent of control traffic.
#[cfg(test)]
pub(super) struct Capture {
    pub(super) peer: [u8; 32],
    pub(super) generation: u64,
    pub(super) session: String,
    pub(super) totals: [(usize, usize); 2], // (frames, encoded bytes), JSON then raw
}

#[cfg(test)]
impl super::CenteralService {
    pub(super) fn capture_file_payload(
        &self,
        peer: [u8; 32],
        generation: u64,
        frame: &PeerFrame,
        raw: bool,
        size: usize,
    ) {
        let PeerFrame::SessionPayload {
            app_id,
            session_id,
            datagram: false,
            ..
        } = frame
        else {
            return;
        };
        if let Some(capture) = self.file_payload_capture.lock().unwrap().as_mut()
            && app_id == APPS[0]
            && capture.peer == peer
            && capture.generation == generation
            && session_id == &capture.session
        {
            let row = &mut capture.totals[usize::from(raw)];
            row.0 += 1;
            row.1 += size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{SessionPayloadFrameRef, serialize_with_limit};
    use centeral_sdk::file_transfer::{PREFERRED_CHUNK_BYTES, TransferFrame};

    #[test]
    fn absent_one_way_and_superseded_hellos_cannot_select_raw() {
        let directory = tempfile::tempdir().unwrap();
        let service = super::super::CenteralService::open(directory.path().to_owned()).unwrap();
        let peer = [7; 32];
        assert!(!service.file_payload_negotiated(&peer, 1));
        service
            .file_payload_received_hello
            .record_authenticated(peer, 1, true);
        assert!(!service.file_payload_negotiated(&peer, 1));
        service
            .file_payload_sent_hello
            .record_authenticated(peer, 1, true);
        assert!(service.file_payload_negotiated(&peer, 1));
        assert!(!service.file_payload_negotiated(&peer, 2));
        service
            .file_payload_sent_hello
            .record_authenticated(peer, 2, true);
        assert!(!service.file_payload_negotiated(&peer, 2));
        service
            .file_payload_received_hello
            .record_authenticated(peer, 2, false);
        assert!(!service.file_payload_negotiated(&peer, 2));
    }

    #[tokio::test]
    async fn raw_file_delivery_requires_open_exact_authorized_file_session() {
        use crate::service::{
            CenteralService, ConnectionStatus, Event, SessionRecord, SessionRoute, SessionStatus,
            SessionTransport, Target, upsert_person,
        };
        let dir = tempfile::tempdir().unwrap();
        let service = CenteralService::open(dir.path().to_owned()).unwrap();
        let peer = [24; 32];
        let account = hex::encode([25; 32]);
        let other_account = hex::encode([26; 32]);
        let target = Target::AccountDevice {
            public_key: hex::encode([27; 32]),
            device_id: hex::encode([28; 32]),
        };
        let wire = encode(0, "session", &[19]).unwrap();
        {
            let mut state = service.state.lock().await;
            upsert_person(&mut state.people, &account, ConnectionStatus::Connected);
            upsert_person(
                &mut state.people,
                &other_account,
                ConnectionStatus::Connected,
            );
            state.session_routes.insert(
                "session".into(),
                vec![SessionRoute {
                    controlled: None,
                    account_public_key: account.clone(),
                    device_id: Some(hex::encode(peer)),
                    initiated_by_local: false,
                    status: SessionStatus::Open,
                }],
            );
        }
        for (protocol, target, status, mapped, accepted) in [
            (
                "other",
                target.clone(),
                SessionStatus::Open,
                Some(&account),
                false,
            ),
            (
                centeral_sdk::file_transfer::PROTOCOL,
                Target::Group {
                    group_id: "group".into(),
                },
                SessionStatus::Open,
                Some(&account),
                false,
            ),
            (
                centeral_sdk::file_transfer::PROTOCOL,
                target.clone(),
                SessionStatus::Closed,
                Some(&account),
                false,
            ),
            (
                centeral_sdk::file_transfer::PROTOCOL,
                target.clone(),
                SessionStatus::Open,
                None,
                false,
            ),
            (
                centeral_sdk::file_transfer::PROTOCOL,
                target.clone(),
                SessionStatus::Open,
                Some(&other_account),
                false,
            ),
            (
                centeral_sdk::file_transfer::PROTOCOL,
                target,
                SessionStatus::Open,
                Some(&account),
                true,
            ),
        ] {
            {
                let mut accounts = service.peer_accounts.write().unwrap();
                accounts.clear();
                if let Some(account) = mapped {
                    accounts.insert(peer, account.clone());
                }
            }
            {
                let mut state = service.state.lock().await;
                state.sessions = vec![SessionRecord {
                    id: "session".into(),
                    owner_app: APPS[0].into(),
                    target,
                    protocol: protocol.into(),
                    transport: SessionTransport::ReliableStream,
                    status,
                    metadata: Default::default(),
                    created_at: 1,
                }];
            }
            service
                .handle_peer_frame_encoding(peer, decode(&wire).unwrap(), None, super::super::RawSessionPayload::File)
                .await;
            let state = service.state.lock().await;
            let delivered = state.events.get(APPS[0]).into_iter().flatten().any(|row| {
                matches!(row.event.as_ref(), Event::SessionData {session_id, payload} if session_id == "session" && payload.as_slice() == [19])
            });
            assert_eq!(delivered, accepted);
        }
        // Keep the accepted session, exact route and authenticated account mapping.
        // Removing trust alone must prevent the next delivery.
        let delivered = {
            let mut state = service.state.lock().await;
            upsert_person(&mut state.people, &account, ConnectionStatus::Blocked);
            state.events[APPS[0]].len()
        };
        service
            .handle_peer_frame_encoding(peer, decode(&wire).unwrap(), None, super::super::RawSessionPayload::File)
            .await;
        assert_eq!(service.state.lock().await.events[APPS[0]].len(), delivered);
    }

    #[test]
    fn preferred_chunk_keeps_bytes_and_legacy_encoding() {
        let frame = TransferFrame::Chunk {
            offset: 0,
            bytes: (0..PREFERRED_CHUNK_BYTES).map(|i| i as u8).collect(),
        }
        .encode()
        .unwrap();
        let session = "0123456789abcdef0123456789abcdef";
        for (tag, app) in APPS.iter().enumerate() {
            let wire = encode(tag as u8, session, &frame).unwrap();
            let legacy = serialize_with_limit(
                &SessionPayloadFrameRef {
                    frame: "session_payload",
                    app_id: app,
                    session_id: session,
                    payload: &frame,
                    datagram: false,
                },
                crate::net::MAX_PEER_FRAME_SIZE,
            )
            .unwrap();
            assert_eq!(legacy.len(), 234_052 - 3 + app.len() + session.len() - 7);
            assert_eq!(wire.len(), 65_576);
            assert_eq!(size(session, &frame), Some(wire.len()));
            let PeerFrame::SessionPayload {
                app_id,
                session_id,
                payload,
                datagram,
            } = decode(&wire).unwrap()
            else {
                panic!()
            };
            assert_eq!(
                (
                    app_id.as_str(),
                    session_id.as_str(),
                    payload.as_slice(),
                    datagram
                ),
                (*app, session, frame.as_slice(), false)
            );
            assert!(!recognized(&legacy));
        }
        assert!(encode(2, session, &[]).is_none());
        assert!(encode(0, "", &[]).is_none());
        assert!(encode(0, session, &vec![0; MAX_TUNNEL_STREAM_CHUNK + 1]).is_none());
        assert!(decode(b"CFSP\x01\x00\x01\x00x").is_none());
    }
}
