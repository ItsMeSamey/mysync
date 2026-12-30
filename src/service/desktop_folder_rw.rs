// SPDX-License-Identifier: MIT
//! Original MyFM linked-device host/requester actor. The actor exposes no
//! caller-selected application, peer key, raw filesystem path or session RPC.
//! Integration must supply the original provider state/OS lease, not a Client.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
#[cfg(all(test, target_os = "linux", feature = "mesh-core"))]
mod actual_tests;
#[cfg(all(test,target_os="linux",feature="mesh-core"))]
mod abi_actual_tests;
mod adapter;
#[cfg(feature="android-native-specialized")]
pub(super) mod mobile_demand;
mod provider;
mod reviewed;
mod wire;

const OP_LIMIT: Duration = Duration::from_secs(15);
const APP: &str = "dev.itsmesamey.mysync";
const PROTOCOL: &str = "mysync.files.v1";
pub(super) const MODE_REQUEST: u8 = 8;
pub(super) const MODE_HOST: u8 = 9;
pub(super) const MODE_REVIEWED: u8 = 10;
type R<T> = Result<T, String>;

pub trait FolderTransport: super::local_integration::PasswordsTransport {
    fn begin_retained(&mut self) -> std::io::Result<()>;
    fn set_frame_deadline(&mut self, deadline: Option<Instant>) -> std::io::Result<()>;
    fn retirement_signal(
        &self,
    ) -> std::io::Result<impl std::future::Future<Output = std::io::Result<()>> + '_>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Owner {
    pub(super) account: String,
    pub(super) local: String,
}
impl Owner {
    fn verify(&self) -> R<()> {
        if [&self.account, &self.local].into_iter().all(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) {
            Ok(())
        } else {
            Err("Invalid original folder owner".into())
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FailureStage {
    Refused,
    Unknown,
}
#[derive(Debug)]
pub(super) struct Failure {
    pub(super) stage: FailureStage,
    pub(super) reason: String,
}
impl Failure {
    fn refused(reason: impl Into<String>) -> Self {
        Self {
            stage: FailureStage::Refused,
            reason: reason.into(),
        }
    }
    fn unknown(reason: impl Into<String>) -> Self {
        Self {
            stage: FailureStage::Unknown,
            reason: reason.into(),
        }
    }
    fn response(&self) -> Value {
        json!({"kind":"error","state":match self.stage {FailureStage::Refused=>"refused",FailureStage::Unknown=>"unknown"},"error":self.reason})
    }
}

/// A lease belongs to one Service runtime; never a process-global static or
/// a persisted, independently reusable host token. Release on every return.
#[derive(Default)]
pub(super) struct HostRegistry {
    claimed: AtomicBool,
    #[cfg(feature="android-native-specialized")]
    pub(super) mobile_demand:mobile_demand::HostDemandRegistry,
}
struct Claim {
    registry:Arc<HostRegistry>,
    #[cfg(feature="android-native-specialized")]
    mobile_identity:Option<Arc<()>>,
}
impl HostRegistry {
    fn claim(self: &Arc<Self>) -> R<Claim> {
        self.claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "Original linked-folder host already connected".to_string())?;
        Ok(Claim{registry:self.clone(),
            #[cfg(feature="android-native-specialized")]
            mobile_identity:None})
    }
    #[cfg(feature="android-native-specialized")]
    pub(super) fn has_host(&self)->bool{self.claimed.load(Ordering::Acquire)}
    #[cfg(feature="android-native-specialized")]
    fn claim_mobile(self:&Arc<Self>,identity:Arc<()>)->R<Claim>{
        let mut claim=self.claim()?;
        claim.mobile_identity=Some(identity);
        Ok(claim)
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        self.registry.claimed.store(false, Ordering::Release);
        #[cfg(feature="android-native-specialized")]
        if let Some(identity)=self.mobile_identity.as_ref(){
            self.registry.mobile_demand.host_retired(identity);
        }
    }
}

fn live(io: &mut impl FolderTransport) -> R<()> {
    io.check_live()
        .map_err(|_| "Original folder application retired".into())
}
fn request_frame(io: &mut impl FolderTransport) -> R<Value> {
    let frame = wire::read_local(io)?.ok_or("Missing folder request")?;
    let q = wire::local_query(frame)?;
    let mut extra = [0u8; 1];
    if io
        .read(&mut extra)
        .map_err(|_| "Incomplete folder request")?
        != 0
    {
        return Err("Unexpected folder request bytes".into());
    }
    live(io)?;
    Ok(q)
}
fn mutation(q: &Value) -> bool {
    matches!(
        q["op"].as_str(),
        Some(
            "create"
                | "rename"
                | "truncate"
                | "write"
                | "delete"
                | "trash"
                | "restore"
                | "mount"
                | "unmount"
        )
    )
}
fn classify_receipt(result: Value, routed: &wire::Routed) -> Result<(Value, Vec<u8>), Failure> {
    let changed = mutation(&routed.peer_query);
    let map_error = |reason: String| {
        if changed {
            Failure::unknown(reason)
        } else {
            Failure::refused(reason)
        }
    };
    if let Some(reason) = wire::precise_error(&result) {
        // Existing host may report an IO error after a partial effect. Do
        // not pretend that a missing positive receipt proves no mutation.
        return Err(map_error(reason));
    }
    let (meta, raw) = wire::checked_reply(result, routed).map_err(map_error)?;
    if meta["ok"] == false {
        return Err(if changed {
            Failure::unknown("Host returned no positive operation receipt")
        } else {
            Failure::refused("Host refused folder operation")
        });
    }
    Ok((meta, raw))
}

/// Provider-held original accepted route. This is not a caller DTO.
pub(super) struct Incoming<C> {
    pub(super) context: C,
    pub(super) operation: Value,
    pub(super) deadline: Instant,
}

/// Internal service adapter. Each operation below is exact fixed APP/PROTOCOL;
/// all owner/registration/peer-generation/grant checks occur while holding the
/// provider state lock or at its actual queue admission. In particular
/// exchange must close the original session on every outcome. Before write
/// admission it may report Refused, after first possible peer mutation it must
/// report Unknown unless positively acknowledged. No retry/replay of payload.
/// await_incoming must wait on original retained socket/pidfd, provider event
/// and nearest bounded pending frame deadline; never busy poll. It retains
/// accepted contexts only, bounded 16, one-frame-per-session.
pub(super) trait Backend {
    type Context;
    async fn roster(&self, owner: &Owner, io: &mut impl FolderTransport) -> R<Vec<Value>>;
    async fn exchange(
        &self,
        owner: &Owner,
        device: &str,
        query: &Value,
        deadline: Instant,
        io: &mut impl FolderTransport,
    ) -> Result<Value, Failure>;
    async fn claim_host(&self, owner: &Owner, io: &mut impl FolderTransport) -> R<()>;
    async fn await_incoming(
        &self,
        owner: &Owner,
        io: &mut impl FolderTransport,
    ) -> R<Option<Incoming<Self::Context>>>;
    async fn check_incoming(
        &self,
        owner: &Owner,
        ctx: &Self::Context,
        io: &mut impl FolderTransport,
    ) -> R<()>;
    async fn settle(
        &self,
        owner: &Owner,
        ctx: &Self::Context,
        reply: Value,
        io: &mut impl FolderTransport,
    ) -> Result<(), Failure>;
    /// Close only exact original accepted route, not any new owner's session.
    async fn retire(&self, owner: &Owner, ctx: Self::Context);
    async fn release_host(&self, owner: &Owner);
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum HostAction {
    #[serde(rename = "reply")]
    Reply { request_id: u64, result: Value },
}
fn decode_host_reply(frame: wire::LocalFrame, request_id: u64, query: &Value) -> R<Value> {
    let action: HostAction =
        serde_json::from_slice(&frame.metadata).map_err(|_| "Invalid host reply frame")?;
    match action {
        HostAction::Reply {
            request_id: id,
            result,
        } if id == request_id => wire::host_reply(query, result, frame.raw),
        _ => Err("Host reply belongs to another operation".into()),
    }
}

/// The outer verified MyFM descriptor has already completed ORE1
/// confirmation and configured the role-specific original FD monitor.
pub(super) async fn serve_native(
    service: super::CenteralService,
    io: &mut impl FolderTransport,
    mode: u8,
    account: String,
    local: String,
    hosts: &Arc<HostRegistry>,
) -> R<()> {
    if mode == MODE_REVIEWED {
        return reviewed::serve(service, io, Owner { account, local }).await;
    }
    let backend = adapter::ProviderBackend::new(service);
    serve_selected(&backend, io, mode, Owner { account, local }, hosts).await
}

pub(super) async fn serve_selected<B: Backend>(
    backend: &B,
    io: &mut impl FolderTransport,
    mode: u8,
    owner: Owner,
    hosts: &Arc<HostRegistry>,
) -> R<()> {
    owner.verify()?;
    live(io)?;
    match mode {
        MODE_REQUEST => {
            let deadline = Instant::now() + OP_LIMIT;
            io.set_frame_deadline(Some(deadline))
                .map_err(|_| "Original folder operation deadline unavailable")?;
            let result = async {
                let q = request_frame(io).map_err(Failure::refused)?;
                let roster = backend.roster(&owner, io).await.map_err(Failure::refused)?;
                match wire::select(q, &owner.account, &roster).map_err(Failure::refused)? {
                    wire::Selection::Reply(value) => Ok((value, Vec::new())),
                    wire::Selection::Request(routed) => {
                        let response = backend
                            .exchange(&owner, &routed.device, &routed.peer_query, deadline, io)
                            .await?;
                        classify_receipt(response, &routed)
                    }
                }
            }
            .await;
            live(io)?;
            match result {
                Ok((value, raw)) => {
                    wire::write_local(io, &json!({"kind":"result","result":value}), &raw)
                }
                Err(e) => wire::write_local(io, &e.response(), &[]),
            }
        }
        MODE_HOST => {
            io.begin_retained()
                .map_err(|_| "Original retained folder host unavailable")?;
            let claim = match hosts.claim() {
                Ok(claim) => claim,
                Err(reason) => {
                    io.set_frame_deadline(Some(Instant::now() + OP_LIMIT))
                        .map_err(|_| "Original folder claim deadline unavailable")?;
                    wire::write_local(io, &Failure::refused(reason.clone()).response(), &[])?;
                    return Err(reason);
                }
            };
            if let Err(reason) = backend.claim_host(&owner, io).await {
                drop(claim);
                io.set_frame_deadline(Some(Instant::now() + OP_LIMIT))
                    .map_err(|_| "Original folder claim deadline unavailable")?;
                wire::write_local(io, &Failure::refused(reason.clone()).response(), &[])?;
                return Err(reason);
            }
            run_claimed_host(backend,io,&owner,claim,true).await
        }
        _ => Err("Unsupported typed folder operation".into()),
    }
}
async fn run_claimed_host<B:Backend>(backend:&B,io:&mut impl FolderTransport,owner:&Owner,claim:Claim,
    emit_claim:bool)->R<()>{
    let mut idle_failure=None;
    let result=host_loop(backend,io,owner,&mut idle_failure,emit_claim).await;
    backend.release_host(owner).await;
    // Retire exact original pending sessions before letting a successor claim.
    drop(claim);
    if let Some(reason)=idle_failure{
        io.set_frame_deadline(Some(Instant::now()+OP_LIMIT))
            .map_err(|_|"Original folder retirement deadline unavailable")?;
        live(io)?;
        wire::write_local(io,&Failure::refused(reason).response(),&[])?;
    }
    result
}

#[cfg(feature="android-native-specialized")]
fn read_mobile_claim(io:&mut impl Read)->R<String>{
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Frame{kind:String,token:String}
    let mut count=[0;4];
    io.read_exact(&mut count).map_err(|_|"Missing original Android host demand")?;
    let length=u32::from_be_bytes(count) as usize;
    let mut data=[0;128];
    if length==0||length>data.len(){return Err("Invalid Android host demand frame".into());}
    io.read_exact(&mut data[..length]).map_err(|_|"Incomplete original Android host demand")?;
    io.read_exact(&mut count).map_err(|_|"Incomplete original Android host demand")?;
    if u32::from_be_bytes(count)!=0{return Err("Unexpected Android host demand raw payload".into());}
    let frame:Frame=serde_json::from_slice(&data[..length]).map_err(|_|"Invalid Android host demand frame")?;
    if frame.kind!="claim"||frame.token.len()!=32||
        !frame.token.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)){
        return Err("Invalid Android host demand identity".into());
    }
    Ok(frame.token)
}

/// Android-only mode9 claim on the exact original verified installed-service
/// descriptor. The local demand token correlates one authenticated ingress;
/// neither the token nor the local app can supply peer/SAF authority.
#[cfg(feature="android-native-specialized")]
pub(super) async fn serve_mobile_host(service:super::CenteralService,io:&mut impl FolderTransport,
    account:String,local:String,epoch:String,hosts:&Arc<HostRegistry>)->R<()>{
    let owner=Owner{account,local};
    owner.verify()?;live(io)?;
    io.set_frame_deadline(Some(Instant::now()+OP_LIMIT))
        .map_err(|_|"Original Android folder claim deadline unavailable")?;
    let token=read_mobile_claim(io)?;
    live(io)?;
    let identity=Arc::new(());
    let reserved={
        let state=service.state.lock().await;
        hosts.mobile_demand.reserve_claim(&service,&state,&owner,&epoch,&token,&identity,Instant::now())
    };
    let deadline=match reserved{
        Ok(deadline)=>deadline,
        Err(reason)=>{wire::write_local(io,&Failure::refused(reason.clone()).response(),&[])?;return Err(reason);}
    };
    let claim=match hosts.claim_mobile(identity.clone()){
        Ok(claim)=>claim,
        Err(reason)=>{
            hosts.mobile_demand.host_retired(&identity);
            wire::write_local(io,&Failure::refused(reason.clone()).response(),&[])?;return Err(reason);
        }
    };
    io.begin_retained().map_err(|_|"Original retained Android host unavailable")?;
    io.set_frame_deadline(Some(deadline)).map_err(|_|"Original Android host deadline unavailable")?;
    let backend=adapter::ProviderBackend::new_mobile_host(service.clone(),hosts.clone());
    if let Err(reason)=backend.claim_host(&owner,io).await{
        wire::write_local(io,&Failure::refused(reason.clone()).response(),&[])?;
        return Err(reason);
    }
    {
        let state=service.state.lock().await;
        if !hosts.mobile_demand.reserved_current(&service,&state,&owner,&epoch,&token,&identity,Instant::now()){
            return Err("Original Android folder demand retired before claim".into());
        }
    }
    live(io)?;
    wire::write_local(io,&json!({"kind":"claimed"}),&[])?;
    {
        let state=service.state.lock().await;
        // A local frame is not a peer success receipt: the actual original
        // claim must still be current when native admits its FGS ACK.
        hosts.mobile_demand.host_claimed(&service,&state,&identity,Instant::now())?;
    }
    run_claimed_host(&backend,io,&owner,claim,false).await
}

async fn host_loop<B: Backend>(
    backend: &B,
    io: &mut impl FolderTransport,
    owner: &Owner,
    idle_failure: &mut Option<String>,
    emit_claim:bool,
) -> R<()> {
    if emit_claim {
        io.set_frame_deadline(Some(Instant::now() + OP_LIMIT))
            .map_err(|_| "Original folder operation deadline unavailable")?;
        wire::write_local(io, &json!({"kind":"claimed"}), &[])?;
    }
    let mut next = 0u64;
    loop {
        io.set_frame_deadline(None)
            .map_err(|_| "Original folder operation deadline unavailable")?;
        let Incoming {
            context,
            operation,
            deadline,
        } = match backend.await_incoming(owner, io).await {
            Ok(Some(incoming)) => incoming,
            Ok(None) => return Ok(()),
            Err(reason) => {
                *idle_failure = Some(reason.clone());
                return Err(reason);
            }
        };
        let result = async {
            let id = next
                .checked_add(1)
                .ok_or("Original host request sequence exhausted")?;
            next = id;
            io.set_frame_deadline(Some(deadline.min(Instant::now() + OP_LIMIT)))
                .map_err(|_| "Original folder operation deadline unavailable")?;
            backend.check_incoming(owner, &context, io).await?;
            live(io)?;
            let (q, raw) = wire::host_query(operation.clone())?;
            wire::write_local(
                io,
                &json!({"kind":"request","request_id":id,"operation":q}),
                &raw,
            )?;
            let reply = wire::read_local(io)?.ok_or("Original host retired before reply")?;
            let reply = decode_host_reply(reply, id, &operation)?;
            backend.check_incoming(owner, &context, io).await?;
            live(io)?;
            let settled = backend.settle(owner, &context, reply, io).await;
            let receipt = match &settled {
                Ok(()) => json!({"kind":"settled","request_id":id,"state":"sent"}),
                // Even a pre-queue refusal here follows local host effects;
                // only the original result delivery is uncertain. Do not
                // repeat an operation, retain its precise reported cause.
                Err(error) => {
                    json!({"kind":"settled","request_id":id,"state":"unknown","error":error.reason})
                }
            };
            wire::write_local(io, &receipt, &[])?;
            Ok::<bool, String>(settled.is_ok())
        }
        .await;
        if !matches!(result, Ok(true)) {
            backend.retire(owner, context).await;
        }
        // A framing error permanently retires original host rather than
        // accepting a next reply that could be wrongly paired.
        result?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature="android-native-specialized")]
    #[test]
    fn exact_android_claim_frame_bounded_original_token_only(){
        let token="c".repeat(32);
        let mut bytes=Vec::new();
        wire::write_local(&mut bytes,&json!({"kind":"claim","token":token}),&[]).unwrap();
        assert_eq!(read_mobile_claim(&mut bytes.as_slice()).unwrap(),token);
        for (value,raw) in [
            (json!({"kind":"claim","token":token,"peer":"foreign"}),Vec::new()),
            (json!({"kind":"claim","token":"C".repeat(32)}),Vec::new()),
            (json!({"kind":"claim","token":null}),Vec::new()),
            (json!({"kind":"claim","token":token}),vec![1]),
            (json!({"kind":"claim","token":"c".repeat(300)}),Vec::new()),
        ]{
            let mut frame=Vec::new();wire::write_local(&mut frame,&value,&raw).unwrap();
            assert!(read_mobile_claim(&mut frame.as_slice()).is_err());
        }
    }
    #[test]
    fn singleton_releases_only_when_original_claim_drops() {
        let registry = Arc::new(HostRegistry::default());
        let claim = registry.claim().unwrap();
        assert!(registry.claim().is_err());
        let other = Arc::new(HostRegistry::default());
        assert!(other.claim().is_ok());
        drop(claim);
        assert!(registry.claim().is_ok());
    }
    fn routed(q: Value) -> wire::Routed {
        wire::Routed {
            device: "peer".into(),
            prefix: "peer".into(),
            outer_id: "peer.x".into(),
            peer_query: q,
        }
    }
    #[test]
    fn uncertain_mutations_are_not_replayed_or_reported_successful() {
        let write = routed(json!({"op":"write","id":"x","offset":0,"hex":"aa"}));
        for value in [
            json!({"error":"storage write failed"}),
            json!({"ok":false,"error":"denied"}),
            json!({"written":0}),
            json!({}),
        ] {
            assert_eq!(
                classify_receipt(value, &write).unwrap_err().stage,
                FailureStage::Unknown
            );
        }
        assert_eq!(
            classify_receipt(json!({"written":1}), &write).unwrap().0["written"],
            1
        );
        let read = routed(json!({"op":"read","id":"x","offset":0,"length":1}));
        assert_eq!(
            classify_receipt(json!({"error":"unavailable"}), &read)
                .unwrap_err()
                .stage,
            FailureStage::Refused
        );
    }
    #[test]
    fn host_reply_must_match_original_operation_and_sequence() {
        let q = json!({"op":"read","id":"x","offset":0,"length":2});
        let frame = |id| wire::LocalFrame {
            metadata: serde_json::to_vec(
                &json!({"kind":"reply","request_id":id,"result":{"length":2}}),
            )
            .unwrap(),
            raw: vec![0, 255],
        };
        assert!(decode_host_reply(frame(3), 2, &q).is_err());
        assert_eq!(decode_host_reply(frame(2), 2, &q).unwrap()["hex"], "00ff");
    }
}
