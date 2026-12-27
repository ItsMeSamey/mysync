//! Internal reserved enrollment persistence. No SDK/wire request, generic
//! SessionRecord or production admission, active lease or key is created here.
//! The ordinary route map is the ONLY map exposed through Deref/DerefMut.
//! A distinct versioned namespace has a deliberately incompatible old-parser
//! sentinel (empty legacy session ID and object instead of route vector).
use super::*;
pub(super) mod control_v1;
use centeral_sdk::protocol::SessionOperationId;
use serde::de::{self, MapAccess, Visitor};
use std::{fmt, marker::PhantomData, ops::{Deref, DerefMut}};

const MAX_RESERVED_ROWS: usize = 128;
const MAX_RESERVED_NAMESPACES: usize = 128;
const MAX_RESERVED_PER_APP_NAMESPACES: usize = 16;

#[derive(Clone, Default)]
pub(super) struct SessionRouteStorage {
    legacy: BTreeMap<String, Vec<SessionRoute>>,
    reserved: ReservedRegistry,
}

impl Deref for SessionRouteStorage {
    type Target = BTreeMap<String, Vec<SessionRoute>>;
    fn deref(&self) -> &Self::Target { &self.legacy }
}
impl DerefMut for SessionRouteStorage {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.legacy }
}
impl SessionRouteStorage {
    pub(super) fn reserved_shape_valid(&self) -> bool { self.reserved.valid_shape() }
}

#[derive(Serialize)]
struct EnvelopeRef<'a> { reserved_enrollment_v1: ContentsRef<'a> }
#[derive(Serialize)]
struct ContentsRef<'a> {
    legacy: &'a BTreeMap<String, Vec<SessionRoute>>,
    reserved: &'a ReservedRegistry,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope { reserved_enrollment_v1: Contents }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Contents {
    legacy: BTreeMap<String, Vec<SessionRoute>>,
    reserved: ReservedRegistry,
}

impl Serialize for SessionRouteStorage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.reserved.empty() {
            // Exactly the previous map shape, including order, when unused.
            return self.legacy.serialize(serializer);
        }
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("", &EnvelopeRef { reserved_enrollment_v1: ContentsRef {
            legacy: &self.legacy, reserved: &self.reserved,
        } })?;
        map.end()
    }
}
impl<'de> Deserialize<'de> for SessionRouteStorage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StorageVisitor;
        impl<'de> Visitor<'de> for StorageVisitor {
            type Value = SessionRouteStorage;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("legacy session routes or exclusive internal reserved namespace")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut legacy = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key.is_empty() {
                        if !legacy.is_empty() {
                            return Err(de::Error::custom("mixed reserved session storage"));
                        }
                        let Envelope { reserved_enrollment_v1: Contents { legacy, reserved } }
                            = map.next_value::<Envelope>()?;
                        if map.next_key::<String>()?.is_some() || legacy.contains_key("")
                            || reserved.empty() || !reserved.valid_shape()
                        { return Err(de::Error::custom("invalid reserved session storage")); }
                        return Ok(SessionRouteStorage { legacy, reserved });
                    }
                    // Same ordinary BTreeMap last-value semantics as the
                    // previous parser, including opaque nonempty route IDs.
                    legacy.insert(key, map.next_value::<Vec<SessionRoute>>()?);
                }
                Ok(SessionRouteStorage { legacy, reserved: ReservedRegistry::default() })
            }
        }
        deserializer.deserialize_map(StorageVisitor)
    }
}

// All reserved maps reject duplicate keys and have a bounded parse before
// reading another value. Do not inherit permissive legacy map overwrite.
fn unique_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where D: Deserializer<'de>, K: Deserialize<'de> + Ord, V: Deserialize<'de> {
    struct Unique<K, V>(PhantomData<(K, V)>);
    impl<'de, K: Deserialize<'de> + Ord, V: Deserialize<'de>> Visitor<'de> for Unique<K,V> {
        type Value = BTreeMap<K,V>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("bounded unique reserved map") }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value,M::Error> {
            let mut result = BTreeMap::new();
            while let Some(key) = map.next_key::<K>()? {
                if result.len() >= MAX_RESERVED_ROWS || result.contains_key(&key) {
                    return Err(de::Error::custom("reserved map capacity or duplicate key"));
                }
                result.insert(key, map.next_value::<V>()?);
            }
            Ok(result)
        }
    }
    deserializer.deserialize_map(Unique(PhantomData))
}
fn bounded_namespaces<'de,D:Deserializer<'de>>(deserializer:D)->Result<Vec<ReservedNamespace>,D::Error>{
    struct Bounded;
    impl<'de> Visitor<'de> for Bounded {
        type Value=Vec<ReservedNamespace>;
        fn expecting(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.write_str("bounded reserved namespaces")}
        fn visit_seq<S:SeqAccess<'de>>(self,mut seq:S)->Result<Self::Value,S::Error>{
            let mut result=Vec::new();
            while let Some(item)=seq.next_element()?{
                if result.len()>=MAX_RESERVED_NAMESPACES{return Err(de::Error::custom("reserved namespace capacity"));}
                result.push(item);
            }
            Ok(result)
        }
    }
    deserializer.deserialize_seq(Bounded)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerStamp {
    account: String,
    local_device: String,
    owner_epoch: String,
    provider_instance: String,
    app_id: String,
    registration_revision: String,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OriginalPackage {
    principal: local_integration::LocalPackagePrincipal,
    policy_revision: u64,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Direction { Outgoing, Incoming }
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase { Requested, Open, Closed }

// Require explicit null or typed value. A missing package must never
// become trusted desktop/no package authority via serde's Option default.
fn required_option<'de,D:Deserializer<'de>,T:Deserialize<'de>>(deserializer:D)->Result<Option<T>,D::Error>{
    Option::<T>::deserialize(deserializer)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReservedRow {
    owner: OwnerStamp,
    peer_device: String,
    direction: Direction,
    phase: Phase,
    created_at: u64,
    review_revision: String,
    #[serde(deserialize_with = "required_option")]
    operation: Option<SessionOperationId>,
    #[serde(deserialize_with = "required_option")]
    package: Option<OriginalPackage>,
    // A null control field is historical dormant/test-only metadata, never
    // admitted by the typed control Handler. Explicit presence required.
    #[serde(deserialize_with = "required_option")]
    control: Option<control_v1::Binding>,
    // Never persisted. Exact old lease cannot resume on restart or reconnect.
    #[serde(skip)]
    live_generation: Option<u64>,
    #[serde(skip)]
    blocked: bool,
    // A restored row has no in-process proof of the directory barrier.
    // Never serialize this or infer a restored terminal success from phase.
    #[serde(skip)]
    durability_proven:bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReservedNamespace {
    app_id: String,
    namespace: String,
    retired_through: u64,
    #[serde(deserialize_with = "unique_map")]
    sessions: BTreeMap<u64, String>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReservedRegistry {
    #[serde(deserialize_with = "unique_map")]
    rows: BTreeMap<String, ReservedRow>,
    #[serde(deserialize_with = "bounded_namespaces")]
    namespaces: Vec<ReservedNamespace>,
}

impl ReservedRegistry {
    fn empty(&self)->bool { self.rows.is_empty() && self.namespaces.is_empty() }
    fn namespace(&self,app:&str,ns:&str)->Option<&ReservedNamespace>{
        self.namespaces.iter().find(|n|n.app_id==app && n.namespace==ns)
    }
    fn valid_shape(&self) -> bool {
        if self.rows.len()>MAX_RESERVED_ROWS || self.namespaces.len()>MAX_RESERVED_NAMESPACES {
            return false;
        }
        let mut namespace_ids=BTreeSet::new();
        let mut indexed=BTreeSet::new();
        let mut apps=BTreeMap::new();
        let mut count=0usize;
        for n in &self.namespaces {
            if !validate_app_id(&n.app_id) || !SessionOperationId::valid_namespace(&n.namespace)
                || !namespace_ids.insert((&n.app_id,&n.namespace))
                || (n.retired_through==0 && n.sessions.is_empty()) {return false;}
            let app_count=apps.entry(&n.app_id).or_insert(0usize);*app_count+=1;
            count=count.saturating_add(n.sessions.len());
            if *app_count>MAX_RESERVED_PER_APP_NAMESPACES || count>MAX_RESERVED_ROWS{return false;}
            for (seq,id) in &n.sessions {
                let Some(row)=self.rows.get(id) else{return false;};
                if *seq==0 || *seq<=n.retired_through || !indexed.insert(id)
                    || row.owner.app_id!=n.app_id || row.direction!=Direction::Outgoing
                    || !row.operation.as_ref().is_some_and(|op|op.sequence==*seq && op.namespace==n.namespace)
                {return false;}
            }
        }
        let mut all_operations=BTreeSet::new();
        let mut incoming_control_operations=BTreeSet::new();
        for (id,row) in &self.rows {
            let o=&row.owner;
            if !valid_pairing_generation(id) || !valid_pairing_generation(&row.review_revision)
                || !valid_pairing_generation(&o.owner_epoch) || !valid_pairing_generation(&o.provider_instance)
                || validate_public_key(&o.account).is_err() || validate_public_key(&o.local_device).is_err()
                || validate_public_key(&row.peer_device).is_err() || row.peer_device==o.local_device
                || !validate_app_id(&o.app_id) || o.registration_revision.is_empty() || o.registration_revision.len()>256
                || row.created_at==0 || row.live_generation==Some(0)
                || (row.phase==Phase::Closed && row.live_generation.is_some())
                || row.package.as_ref().is_some_and(|g| g.policy_revision==0 || !g.principal.valid() || g.principal.package_name!=o.app_id)
            {return false;}
            if let Some(control)=&row.control{
                if !control_v1::binding_valid(id,row,control){return false;}
                if row.direction==Direction::Incoming
                    &&!incoming_control_operations.insert((&o.app_id,&row.peer_device,&control.proposal.operation.namespace,control.proposal.operation.sequence)){
                    return false;
                }
            }
            match (&row.direction,&row.operation) {
                (Direction::Incoming,None)=>{},
                (Direction::Outgoing,Some(op)) if op.is_valid()=>{
                    // Even a terminal row below retired_through preserves
                    // its original operation identity; malformed historical
                    // duplicates are never valid receipts.
                    if !all_operations.insert((&o.app_id,&op.namespace,op.sequence)){return false;}
                    let Some(n)=self.namespace(&o.app_id,&op.namespace) else{return false;};
                    let active=n.sessions.get(&op.sequence)==Some(id) && op.sequence>n.retired_through;
                    let retired=row.phase==Phase::Closed && op.sequence<=n.retired_through && !n.sessions.contains_key(&op.sequence);
                    if !active && !retired{return false;}
                }
                _=>return false,
            }
        }
        true
    }
}

// Only tests may create or mutate reserved rows in this candidate. Production
// deserialization accepts versioned dormant history, validates its structure,
// and never mirrors it to legacy sessions/operations or publishes an API.
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, PartialEq, Eq)]
    struct Receipt { id: String, row: ReservedRow }

    // Explicit synthetic current transport observation for the private
    // registry entrypoint below. No actual wire capability, key, grant or
    // authenticated remote app is manufactured by this fixture.
    #[derive(Clone)]
    struct Facts {
        mapped_account: String,
        peer: [u8;32],
        generation: u64,
        observed: u64,
        capable: bool,
    }
    fn capture(service:&CenteralService,s:&ServiceState,app:&str)->Option<OwnerStamp>{
        // Desktop trusted OS-user boundary only in this test candidate.
        // An Android package must eventually use the actual original active
        // slot at durable and final queue commit; no fake positive grant here.
        if service.local_package_principal.is_some() || service.local_package_cleanup {return None;}
        let owner=current_pairing_owner(s)?;
        let binding=service.app_registration_binding(s,app).ok().flatten()?;
        binding.validate_for(app).ok()?;
        Some(OwnerStamp{account:owner.account,local_device:owner.device,owner_epoch:owner.generation,
            provider_instance:binding.provider_instance,app_id:binding.app.id,registration_revision:binding.registration_revision})
    }
    fn route_current(s:&ServiceState,owner:&OwnerStamp,facts:&Facts)->bool{
        let target=PeerReplayRequest{peer:facts.peer,generation:facts.generation,account:owner.account.clone(),sessions:false};
        facts.capable && facts.generation!=0 && hex::encode(facts.peer)!=owner.local_device
            && own_device_generation_authorized(s,&target,Some(&facts.mapped_account),Some((facts.observed,true)))
    }
    fn exact_row<'a>(s:&'a ServiceState,receipt:&Receipt)->Option<&'a ReservedRow>{
        let row=s.session_routes.reserved.rows.get(&receipt.id)?;
        // A retained retirement receipt may survive provider restart; only
        // durable identity is relevant for exact cleanup. Current admission
        // additionally checks the original live generation below.
        let mut expected=receipt.row.clone();expected.blocked=row.blocked;
        expected.live_generation=row.live_generation;
        expected.durability_proven=row.durability_proven;
        (row==&expected).then_some(row)
    }
    fn current(service:&CenteralService,s:&ServiceState,receipt:&Receipt,facts:&Facts)->bool{
        let Some(row)=exact_row(s,receipt) else{return false;};
        s.session_routes.reserved.valid_shape() && !row.blocked && row.phase!=Phase::Closed
            && row.package.is_none() && capture(service,s,&row.owner.app_id).as_ref()==Some(&row.owner)
            && row.peer_device==hex::encode(facts.peer) && row.live_generation==Some(facts.generation)
            && receipt.row.live_generation==row.live_generation
            && route_current(s,&row.owner,facts)
    }

    // One real local synthetic registry transaction, preserving the whole
    // small bounded namespace on storage failure. No extra persistence write.
    fn transaction<T>(service:&CenteralService,s:&mut ServiceState,
        mutate:impl FnOnce(&mut ReservedRegistry)->Result<T,String>)->Result<T,String>{
        let before=s.session_routes.reserved.clone();
        let result=mutate(&mut s.session_routes.reserved).and_then(|value|{
            if !s.session_routes.reserved.valid_shape(){return Err("invalid reserved model transaction".into());}
            service.persist(s)?;Ok(value)
        });
        if result.is_err(){s.session_routes.reserved=before;}
        result
    }
    fn test_only_open(service:&CenteralService,s:&mut ServiceState,owner:&OwnerStamp,
        operation:SessionOperationId,facts:&Facts,explicit:bool)->Result<Receipt,String>{
        if !explicit || !operation.is_valid() || capture(service,s,&owner.app_id).as_ref()!=Some(owner)
            || !route_current(s,owner,facts){return Err("reserved open not current".into());}
        if let Some(n)=s.session_routes.reserved.namespace(&owner.app_id,&operation.namespace){
            if operation.sequence<=n.retired_through{return Err("reserved operation retired".into());}
            if let Some(id)=n.sessions.get(&operation.sequence){
                let row=s.session_routes.reserved.rows.get(id).ok_or("reserved receipt missing")?;
                let receipt=Receipt{id:id.clone(),row:row.clone()};
                if &row.owner==owner && row.operation.as_ref()==Some(&operation)
                    && row.direction==Direction::Outgoing && current(service,s,&receipt,facts)
                {return Ok(receipt);} // no second write or new row
                return Err("reserved operation mismatch".into());
            }
        }
        let id=new_id();
        let row=ReservedRow{owner:owner.clone(),peer_device:hex::encode(facts.peer),direction:Direction::Outgoing,
            phase:Phase::Requested,created_at:unix_millis(),review_revision:new_id(),operation:Some(operation.clone()),
            package:None,control:None,live_generation:Some(facts.generation),blocked:false,durability_proven:false};
        let receipt=Receipt{id:id.clone(),row:row.clone()};
        transaction(service,s,|store|{
            if store.rows.len()>=MAX_RESERVED_ROWS || store.rows.contains_key(&id){return Err("reserved row capacity or collision".into());}
            let idx=if let Some(i)=store.namespaces.iter().position(|n|n.app_id==owner.app_id&&n.namespace==operation.namespace){i}
                else{
                    if store.namespaces.len()>=MAX_RESERVED_NAMESPACES ||
                        store.namespaces.iter().filter(|n|n.app_id==owner.app_id).count()>=MAX_RESERVED_PER_APP_NAMESPACES
                    {return Err("reserved namespace capacity".into());}
                    store.namespaces.push(ReservedNamespace{app_id:owner.app_id.clone(),namespace:operation.namespace.clone(),retired_through:0,sessions:BTreeMap::new()});
                    store.namespaces.len()-1
                };
            let ns=&mut store.namespaces[idx];
            if operation.sequence<=ns.retired_through || ns.sessions.contains_key(&operation.sequence){return Err("reserved operation stale".into());}
            ns.sessions.insert(operation.sequence,id.clone());store.rows.insert(id,row);
            Ok(receipt)
        })
    }
    fn test_only_incoming_review(service:&CenteralService,s:&mut ServiceState,owner:&OwnerStamp,id:String,
        facts:&Facts)->Result<Receipt,String>{
        if !valid_pairing_generation(&id) || capture(service,s,&owner.app_id).as_ref()!=Some(owner)
            || !route_current(s,owner,facts){return Err("reserved review not current".into());}
        if let Some(row)=s.session_routes.reserved.rows.get(&id){
            let receipt=Receipt{id,row:row.clone()};
            if row.direction==Direction::Incoming && row.phase==Phase::Requested && &row.owner==owner
                && current(service,s,&receipt,facts){return Ok(receipt);}
            return Err("reserved review conflict".into());
        }
        let row=ReservedRow{owner:owner.clone(),peer_device:hex::encode(facts.peer),direction:Direction::Incoming,
            phase:Phase::Requested,created_at:unix_millis(),review_revision:new_id(),operation:None,
            package:None,control:None,live_generation:Some(facts.generation),blocked:false,durability_proven:false};
        let receipt=Receipt{id:id.clone(),row:row.clone()};
        transaction(service,s,|store|{
            if store.rows.len()>=MAX_RESERVED_ROWS || store.rows.contains_key(&id){return Err("reserved review capacity or collision".into());}
            store.rows.insert(id,row);Ok(receipt)
        })
    }
    // Test-only local explicit acceptance or exact simulated remote ack for
    // outgoing. The direction and original receipt are independently checked.
    fn test_only_accept(service:&CenteralService,s:&mut ServiceState,receipt:&Receipt,facts:&Facts,
        direction:Direction,explicit:bool)->Result<Receipt,String>{
        if !explicit || receipt.row.direction!=direction || receipt.row.phase!=Phase::Requested
            || !current(service,s,receipt,facts){return Err("reserved acceptance not current".into());}
        transaction(service,s,|store|{
            let row=store.rows.get_mut(&receipt.id).ok_or("reserved row absent")?;
            row.phase=Phase::Open;
            Ok(Receipt{id:receipt.id.clone(),row:row.clone()})
        })
    }
    fn test_only_replay_allowed(service:&CenteralService,s:&ServiceState,receipt:&Receipt,facts:&Facts)->bool{
        receipt.row.direction==Direction::Outgoing && receipt.row.phase==Phase::Requested && current(service,s,receipt,facts)
    }
    fn test_only_payload_allowed(service:&CenteralService,s:&ServiceState,receipt:&Receipt,facts:&Facts)->bool{
        receipt.row.phase==Phase::Open && current(service,s,receipt,facts)
    }

    // Exact retained identity can be closed even after owner/grant/peer loss.
    // Failed persistence blocks only this row in memory; no automatic replay.
    fn test_only_retire(service:&CenteralService,s:&mut ServiceState,receipt:&Receipt)->Result<Receipt,String>{
        let row=exact_row(s,receipt).ok_or("reserved retirement stale")?;
        if row.phase==Phase::Closed{return Ok(Receipt{id:receipt.id.clone(),row:row.clone()});}
        let result=transaction(service,s,|store|{
            let row=store.rows.get_mut(&receipt.id).ok_or("reserved row absent")?;
            row.phase=Phase::Closed;row.live_generation=None;row.blocked=false;
            Ok(Receipt{id:receipt.id.clone(),row:row.clone()})
        });
        if result.is_err() && exact_row(s,receipt).is_some(){
            s.session_routes.reserved.rows.get_mut(&receipt.id).unwrap().blocked=true;
        }
        result
    }
    fn test_only_retire_prefix(service:&CenteralService,s:&mut ServiceState,app:&str,ns:&str,
        through:u64,closed:&[Receipt])->Result<(),String>{
        let n=s.session_routes.reserved.namespace(app,ns).ok_or("reserved namespace missing")?;
        if through==0{return Err("reserved prefix invalid".into());}
        if through<=n.retired_through{return Ok(());}
        // Advance only through an actual indexed terminal boundary receipt,
        // never an unobserved greater prefix/gap chosen by a stale caller.
        if !n.sessions.contains_key(&through){return Err("reserved terminal boundary missing".into());}
        for (_,id) in n.sessions.range(..=through){
            let Some(receipt)=closed.iter().find(|r|&r.id==id) else{return Err("reserved terminal receipt missing".into());};
            if !exact_row(s,receipt).is_some_and(|row|row.phase==Phase::Closed){return Err("reserved prefix active or stale".into());}
        }
        transaction(service,s,|store|{
            let n=store.namespaces.iter_mut().find(|n|n.app_id==app&&n.namespace==ns).ok_or("reserved namespace missing")?;
            n.sessions.retain(|seq,_|*seq>through);n.retired_through=through;Ok(())
        })
    }
    fn test_only_prune(service:&CenteralService,s:&mut ServiceState,receipt:&Receipt)->Result<(),String>{
        let row=exact_row(s,receipt).ok_or("reserved prune stale")?;
        if row.phase!=Phase::Closed{return Err("reserved prune active".into());}
        // Inbound lacks an authenticated durable peer operation/highwater.
        // Retain its terminal ID as the bounded replay tombstone. Never erase
        // the last marker or create a fresh review from replay of the old ID.
        // Capacity exhaustion fails closed until a reviewed retention policy.
        let op=row.operation.as_ref().ok_or("reserved inbound tombstone retained")?;
        let n=s.session_routes.reserved.namespace(&row.owner.app_id,&op.namespace).ok_or("reserved namespace missing")?;
        if op.sequence>n.retired_through || n.sessions.contains_key(&op.sequence){return Err("reserved receipt indexed".into());}
        transaction(service,s,|store|{store.rows.remove(&receipt.id).ok_or("reserved row absent")?;Ok(())})
    }

    #[inline(never)]
    fn fixture_handle<'a>(service:&'a CenteralService,app:&'a str,request:Request)
        -> std::pin::Pin<Box<dyn std::future::Future<Output=Response>+'a>> {
        Box::pin(service.handle(app, request))
    }

    #[tokio::test]
    async fn reserved_namespace_real_local_persistence_idempotence_revoke_and_downgrade_fence(){
        let temp=tempfile::tempdir().unwrap();
        let svc=CenteralService::open(temp.path().to_path_buf()).unwrap();
        let app="test.reserved.namespace";
        // Real ordinary registration through the actual Handler. No reserved
        // protocol is registered; its ID/operation domain is internal only.
        assert!(matches!(fixture_handle(&svc,app,Request::RegisterApp(centeral_sdk::protocol::AppRegistration{
            display_name:"Synthetic namespace".into(),protocols:vec!["test.ordinary".into()]
        })).await,Response::App(_)));
        let mut s=svc.state.lock().await;
        let peer=[47u8;32];
        s.devices.push(DeviceRecord{id:hex::encode(peer),name:"Synthetic linked".into(),platform:"fixture".into(),
            added_at:1,last_seen_at:1,current:false,revoked:false});
        let (_,previous)=prepare_exact_owner_epoch(&mut s).unwrap();
        if let Err(error)=svc.persist(&s){rollback_prepared_owner_epoch(&mut s,previous);panic!("{error}");}
        let owner=capture(&svc,&s,app).unwrap();
        let facts=Facts{mapped_account:owner.account.clone(),peer,generation:9,observed:9,capable:true};
        let op=SessionOperationId{namespace:"44".repeat(16),sequence:1};
        let registry=state_path(temp.path());
        let initial=std::fs::read(&registry).unwrap();
        assert_eq!(serde_json::to_vec(&s.session_routes).unwrap(),serde_json::to_vec(&s.session_routes.legacy).unwrap());
        let mut stale=facts.clone();stale.capable=false;
        assert!(test_only_open(&svc,&mut s,&owner,op.clone(),&stale,true).is_err());
        assert_eq!(std::fs::read(&registry).unwrap(),initial);

        // Forced first admission storage failure must restore namespace/row.
        std::fs::remove_file(&registry).unwrap();std::fs::create_dir(&registry).unwrap();
        assert!(test_only_open(&svc,&mut s,&owner,op.clone(),&facts,true).is_err());
        assert!(s.session_routes.reserved.empty());
        std::fs::remove_dir(&registry).unwrap();std::fs::write(&registry,&initial).unwrap();
        let requested=test_only_open(&svc,&mut s,&owner,op.clone(),&facts,true).unwrap();
        let admitted=std::fs::read(&registry).unwrap();
        assert!(test_only_open(&svc,&mut s,&owner,op.clone(),&facts,true).unwrap()==requested);
        assert_eq!(std::fs::read(&registry).unwrap(),admitted); // exact duplicate no write
        let storage=serde_json::to_value(&s.session_routes).unwrap();
        assert_eq!(storage.as_object().unwrap().len(),1);assert!(storage.get("").is_some());
        assert!(serde_json::from_value::<BTreeMap<String,Vec<SessionRoute>>>(storage.clone()).is_err());
        // The exact old whole-state field type fails on the envelope. This
        // projection has the same legacy field type, not a rebuilt old binary.
        #[derive(Deserialize)]
        struct OldStateProjection { #[allow(dead_code)] session_routes:BTreeMap<String,Vec<SessionRoute>> }
        assert!(serde_json::from_slice::<OldStateProjection>(&admitted).is_err());
        let mut mixed=storage.clone();mixed["ordinary"]=serde_json::json!([]);
        assert!(serde_json::from_value::<SessionRouteStorage>(mixed).is_err());
        let mut malformed=storage.clone();malformed[""]["unknown"]=serde_json::json!(true);
        assert!(serde_json::from_value::<SessionRouteStorage>(malformed).is_err());
        let envelope_raw=serde_json::to_string(&storage[""]).unwrap();
        let duplicate_marker=format!(r#"{{"":{envelope_raw},"":{envelope_raw}}}"#);
        assert!(serde_json::from_str::<SessionRouteStorage>(&duplicate_marker).is_err());
        for field in ["package","operation","control"] {
            let mut missing=storage.clone();
            missing[""]["reserved_enrollment_v1"]["reserved"]["rows"][requested.id.as_str()].as_object_mut().unwrap().remove(field).unwrap();
            assert!(serde_json::from_value::<SessionRouteStorage>(missing).is_err());
        }
        let row_raw=serde_json::to_string(&storage[""]["reserved_enrollment_v1"]["reserved"]["rows"][requested.id.as_str()]).unwrap();
        let ns_raw=serde_json::to_string(&storage[""]["reserved_enrollment_v1"]["reserved"]["namespaces"]).unwrap();
        let duplicate_rows=format!(r#"{{"{id}":{row_raw},"{id}":{row_raw}}}"#,id=requested.id);
        let mut duplicate_row=String::from(r#"{"":{"reserved_enrollment_v1":{"legacy":{},"reserved":{"rows":"#);
        duplicate_row.push_str(&duplicate_rows);
        duplicate_row.push_str(r#","namespaces":"#);
        duplicate_row.push_str(&ns_raw);
        duplicate_row.push_str("}}}}");
        assert!(serde_json::from_str::<SessionRouteStorage>(&duplicate_row).is_err());
        let restored=load_state(temp.path(),None).unwrap();
        assert!(restored.session_routes.reserved.valid_shape());
        assert!(restored.session_routes.reserved.rows[&requested.id].live_generation.is_none());
        assert!(!test_only_replay_allowed(&svc,&restored,&requested,&facts));
        // A second isolated synthetic registry simulates a real Provider
        // restart. Its old receipt cannot replay; exact durable retirement
        // is still permitted even without a restored live transport lease.
        {
            let restart=tempfile::tempdir().unwrap();
            let restart_path=state_path(restart.path());
            std::fs::create_dir_all(restart_path.parent().unwrap()).unwrap();
            std::fs::write(&restart_path,&admitted).unwrap();
            let restarted=CenteralService::open(restart.path().to_path_buf()).unwrap();
            let mut state=restarted.state.lock().await;
            assert!(!test_only_replay_allowed(&restarted,&state,&requested,&facts));
            let closed=test_only_retire(&restarted,&mut state,&requested).unwrap();
            assert!(closed.row.phase==Phase::Closed);
            assert!(load_state(restart.path(),None).unwrap().session_routes.reserved.rows[&requested.id].phase==Phase::Closed);
        }
        assert!(test_only_replay_allowed(&svc,&s,&requested,&facts));
        stale=facts.clone();stale.generation=10;stale.observed=10;
        assert!(!test_only_replay_allowed(&svc,&s,&requested,&stale));
        assert!(!test_only_payload_allowed(&svc,&s,&requested,&facts));
        assert!(test_only_accept(&svc,&mut s,&requested,&facts,Direction::Incoming,true).is_err());
        let opened=test_only_accept(&svc,&mut s,&requested,&facts,Direction::Outgoing,true).unwrap();
        assert!(test_only_payload_allowed(&svc,&s,&opened,&facts));
        assert!(!test_only_replay_allowed(&svc,&s,&requested,&facts));

        // Same textual ID in the ordinary domain cannot read/mutate reserved.
        assert!(!s.session_routes.contains_key(&opened.id) && s.sessions.iter().all(|r|r.id!=opened.id));
        let legacy=SessionRecord{id:opened.id.clone(),owner_app:app.into(),target:Target::Device{device_id:hex::encode(peer)},
            protocol:"test.ordinary".into(),transport:SessionTransport::ReliableStream,status:SessionStatus::Open,
            metadata:BTreeMap::new(),created_at:1};
        s.sessions.push(legacy.clone());
        s.session_routes.insert(legacy.id.clone(),vec![SessionRoute{controlled:None,account_public_key:owner.account.clone(),
            device_id:Some(hex::encode(peer)),initiated_by_local:true,status:SessionStatus::Open}]);
        assert!(CenteralService::update_session(&mut s,app,&legacy.id,SessionStatus::Closed).is_ok());
        assert!(test_only_payload_allowed(&svc,&s,&opened,&facts));
        assert!(test_only_retire(&svc,&mut s,&requested).is_err()); // stale old Requested
        assert!(test_only_retire_prefix(&svc,&mut s,app,&op.namespace,1,&[]).is_err());

        // Incoming review exact current owner and explicit accept. No generic
        // SessionRecord/route or session_operations index for the reserved row.
        let incoming_id=new_id();
        let incoming=test_only_incoming_review(&svc,&mut s,&owner,incoming_id.clone(),&facts).unwrap();
        assert!(test_only_incoming_review(&svc,&mut s,&owner,incoming_id.clone(),&facts).unwrap()==incoming);
        assert!(!s.session_routes.contains_key(&incoming_id) && s.sessions.iter().all(|r|r.id!=incoming_id));
        assert!(s.session_operations.get(app).is_none());
        assert!(test_only_accept(&svc,&mut s,&incoming,&stale,Direction::Incoming,true).is_err());
        let incoming_open=test_only_accept(&svc,&mut s,&incoming,&facts,Direction::Incoming,true).unwrap();
        assert!(test_only_payload_allowed(&svc,&s,&incoming_open,&facts));

        // Committed actual owner epoch A -> B -> A retires both local
        // authorities despite a returning identical account and registration.
        drop(s);svc.set_local_public_key("66".repeat(32)).await.unwrap();
        svc.set_local_public_key(owner.account.clone()).await.unwrap();
        let mut s=svc.state.lock().await;
        assert!(!test_only_payload_allowed(&svc,&s,&opened,&facts));
        assert!(!test_only_payload_allowed(&svc,&s,&incoming_open,&facts));
        assert!(test_only_open(&svc,&mut s,&owner,op.clone(),&facts,true).is_err());
        // Exact stale authority can still retire its original durable row.
        let before=std::fs::read(&registry).unwrap();
        std::fs::remove_file(&registry).unwrap();std::fs::create_dir(&registry).unwrap();
        assert!(test_only_retire(&svc,&mut s,&opened).is_err());
        assert!(s.session_routes.reserved.rows[&opened.id].blocked);
        std::fs::remove_dir(&registry).unwrap();std::fs::write(&registry,before).unwrap();
        let closed=test_only_retire(&svc,&mut s,&opened).unwrap();
        let incoming_closed=test_only_retire(&svc,&mut s,&incoming_open).unwrap();
        assert!(test_only_prune(&svc,&mut s,&closed).is_err());
        let before=std::fs::read(&registry).unwrap();
        assert!(test_only_retire_prefix(&svc,&mut s,app,&op.namespace,2,&[closed.clone()]).is_err());
        assert_eq!(std::fs::read(&registry).unwrap(),before);
        test_only_retire_prefix(&svc,&mut s,app,&op.namespace,1,&[closed.clone()]).unwrap();
        let mut malformed=s.session_routes.reserved.clone();
        let other_id=if closed.id=="aa".repeat(16){"ab".repeat(16)}else{"aa".repeat(16)};
        assert!(malformed.rows.insert(other_id,closed.row.clone()).is_none());
        assert!(!malformed.valid_shape()); // duplicate historical operation below highwater
        test_only_prune(&svc,&mut s,&closed).unwrap();
        let terminal=std::fs::read(&registry).unwrap();
        assert!(test_only_prune(&svc,&mut s,&incoming_closed).is_err());
        let new_owner=capture(&svc,&s,app).unwrap();
        assert!(test_only_open(&svc,&mut s,&new_owner,op.clone(),&facts,true).is_err()); // highwater still denies
        assert!(test_only_incoming_review(&svc,&mut s,&new_owner,incoming_id.clone(),&facts).is_err());
        assert!(test_only_retire(&svc,&mut s,&incoming_open).is_err());
        assert!(test_only_accept(&svc,&mut s,&incoming,&facts,Direction::Incoming,true).is_err());
        assert!(!test_only_payload_allowed(&svc,&s,&incoming_closed,&facts));
        assert_eq!(std::fs::read(&registry).unwrap(),terminal);
        let historic=load_state(temp.path(),None).unwrap();
        assert_eq!(historic.session_routes.reserved.rows.len(),1);
        assert!(historic.session_routes.reserved.rows[&incoming_id].phase==Phase::Closed);
        assert_eq!(historic.session_routes.reserved.namespace(app,&op.namespace).unwrap().retired_through,1);
        assert!(historic.session_routes.reserved.valid_shape());
        assert!(serde_json::to_value(&historic.session_routes).unwrap().get("").is_some()); // tombstone still blocks downgrade
        assert_eq!(historic.session_routes[&legacy.id][0].status,SessionStatus::Closed);
    }
    #[tokio::test]
    async fn reserved_inbound_only_terminal_tombstone_blocks_replay_and_downgrade(){
        let temp=tempfile::tempdir().unwrap();
        let svc=CenteralService::open(temp.path().to_path_buf()).unwrap();
        let app="test.reserved.inbound";
        assert!(matches!(fixture_handle(&svc,app,Request::RegisterApp(centeral_sdk::protocol::AppRegistration{
            display_name:"Synthetic inbound".into(),protocols:vec!["test.ordinary".into()]
        })).await,Response::App(_)));
        let mut s=svc.state.lock().await;
        let peer=[48u8;32];
        s.devices.push(DeviceRecord{id:hex::encode(peer),name:"Synthetic linked".into(),platform:"fixture".into(),
            added_at:1,last_seen_at:1,current:false,revoked:false});
        let (_,previous)=prepare_exact_owner_epoch(&mut s).unwrap();
        if let Err(error)=svc.persist(&s){rollback_prepared_owner_epoch(&mut s,previous);panic!("{error}");}
        let owner=capture(&svc,&s,app).unwrap();
        let facts=Facts{mapped_account:owner.account.clone(),peer,generation:9,observed:9,capable:true};
        let id=new_id();
        let requested=test_only_incoming_review(&svc,&mut s,&owner,id.clone(),&facts).unwrap();
        let opened=test_only_accept(&svc,&mut s,&requested,&facts,Direction::Incoming,true).unwrap();
        let closed=test_only_retire(&svc,&mut s,&opened).unwrap();
        let registry=state_path(temp.path());
        let terminal=std::fs::read(&registry).unwrap();
        assert!(s.session_routes.reserved.namespaces.is_empty());
        assert!(test_only_prune(&svc,&mut s,&closed).is_err());
        assert!(test_only_incoming_review(&svc,&mut s,&owner,id.clone(),&facts).is_err());
        assert!(test_only_accept(&svc,&mut s,&requested,&facts,Direction::Incoming,true).is_err());
        assert_eq!(std::fs::read(&registry).unwrap(),terminal);
        // Explicit null is canonical incoming operation/desktop package.
        let wire=serde_json::to_value(&s.session_routes).unwrap();
        let row=&wire[""]["reserved_enrollment_v1"]["reserved"]["rows"][id.as_str()];
        assert!(row.get("operation").unwrap().is_null());
        assert!(row.get("package").unwrap().is_null());
        assert!(serde_json::from_value::<SessionRouteStorage>(wire.clone()).is_ok());
        for field in ["package","operation","control"] {
            let mut missing=wire.clone();
            missing[""]["reserved_enrollment_v1"]["reserved"]["rows"][id.as_str()].as_object_mut().unwrap().remove(field).unwrap();
            assert!(serde_json::from_value::<SessionRouteStorage>(missing).is_err());
        }
        assert!(serde_json::from_value::<BTreeMap<String,Vec<SessionRoute>>>(wire).is_err());
        #[derive(Deserialize)]
        struct OldStateProjection { #[allow(dead_code)] session_routes:BTreeMap<String,Vec<SessionRoute>> }
        assert!(serde_json::from_slice::<OldStateProjection>(&terminal).is_err());
        drop(s);
        let mut restored=load_state(temp.path(),None).unwrap();
        assert!(restored.session_routes.reserved.namespaces.is_empty());
        assert!(restored.session_routes.reserved.rows[&id].phase==Phase::Closed);
        assert!(restored.session_routes.reserved.rows[&id].live_generation.is_none());
        assert!(serde_json::to_value(&restored.session_routes).unwrap().get("").is_some());
        assert!(test_only_prune(&svc,&mut restored,&closed).is_err());
        assert!(test_only_incoming_review(&svc,&mut restored,&owner,id,&facts).is_err());
        assert_eq!(std::fs::read(&registry).unwrap(),terminal);
    }

}
