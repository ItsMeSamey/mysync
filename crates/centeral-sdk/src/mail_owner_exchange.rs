//! Scoped MyMail historical owner exchange, shared by the provider and native
//! client. Caller identity is supplied only by real OS admission; this codec
//! cannot create a grant. Credential bytes stay opaque (CTRAP1 unchanged).
use std::io::{Read, Write};
use crate::protocol::EnrollmentControlRequestV1;
use crate::resource_exchange::Reply;

pub const PLAIN_MAX: usize = 32_768;
pub const SEALED_MAX: usize = PLAIN_MAX + 46;
pub const METADATA_MAX: usize = 262_144;
const KEY_MAX: usize = 1_040;
const SESSION_MAX: usize = 1_024;
const ENROLLMENT_MAX: usize = 32_768;
const FRAME_MAX: usize = 1 + 5 + 4 + KEY_MAX + 4 + SEALED_MAX;
pub const APP: &str = "app.smallthingz.bettermail";

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailResource {
    Credentials = 1,
    Settings = 2,
}
impl MailResource {
    pub fn from_selector(selector: u8) -> Result<Self, &'static str> {
        match selector { 1=>Ok(Self::Credentials), 2=>Ok(Self::Settings), _=>Err("Mail resource invalid") }
    }
    pub fn id(self) -> &'static str {
        match self {
            Self::Credentials => "account-only-v1:bettermail-credentials",
            Self::Settings => "account-only-v1:bettermail-settings",
        }
    }
    pub fn label(self) -> &'static str {
        match self { Self::Credentials=>"BetterMail credentials", Self::Settings=>"BetterMail settings" }
    }
    fn field(self) -> &'static [u8] {
        match self { Self::Credentials=>&[1], Self::Settings=>&[2] }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MailOperation {
    RegisterApp,
    RegisterResource(MailResource),
    Get(MailResource, String),
    Put(MailResource, String, Vec<u8>),
    Seal(Vec<u8>),
    Open(Vec<u8>),
    Devices,
    AppDataDevices,
    Session(String),
    SessionPeer(String),
    SeedCredentials(String,Vec<u8>),
    Enrollment(EnrollmentControlRequestV1),
}
#[derive(Clone, Copy)]
pub enum MailOperationRef<'a> {
    RegisterApp,
    RegisterResource(MailResource),
    Get(MailResource, &'a str),
    Put(MailResource, &'a str, &'a [u8]),
    Seal(&'a [u8]),
    Open(&'a [u8]),
    Devices,
    AppDataDevices,
    Session(&'a str),
    SessionPeer(&'a str),
    SeedCredentials(&'a str,&'a [u8]),
    Enrollment { opcode: u8, control: &'a [u8] },
}

/// Prepared once before the C ABI claims its one-use cancellation token.
/// The borrowed original fields remain valid for the synchronous call.
#[derive(Clone, Copy)]
pub struct ValidatedMailOperation<'a>(MailOperationRef<'a>);

fn canonical(value: &str, size: usize) -> bool {
    value.len() == size && value.bytes().all(|v| matches!(v, b'0'..=b'9'|b'a'..=b'f'))
}
fn text(value: &str, maximum: usize) -> bool {
    !value.is_empty() && value.len() <= maximum && !value.chars().any(char::is_control)
}
pub fn valid_credential_key(key: &str) -> bool {
    matches!(key, "vault-v1"|"vault-desktop-v1")
        || key.strip_prefix("vault-device-v2:").is_some_and(|v| text(v, 1024))
}
/// First reviewed credential seed has no caller-selected resource and
/// accepts only a canonical local writer key. The actual provider checks
/// original owner and all historical key absence atomically before append.
pub fn valid_seed_key(key:&str)->bool {
    key.strip_prefix("vault-device-v2:").is_some_and(|id|canonical(id,64))
}
/// Provider separately enforces the current authenticated writer's local ID
/// for credentials. Clients cannot choose an arbitrary resource namespace.
pub fn valid_settings_key(key: &str) -> bool {
    use base64::{Engine, engine::general_purpose::STANDARD};
    if matches!(key, "theme"|"names"|"textSize"|"lines"|"swipeLeft"|"swipeRight"|"pageOrder") {
        return true;
    }
    key.split_once('.').is_some_and(|(kind,id)| {
        matches!(kind,"refresh"|"folders"|"label"|"avatar")
            && id.len()==44 && STANDARD.decode(id).is_ok_and(|v|v.len()==32)
    })
}
pub fn valid_key(resource: MailResource, key: &str) -> bool {
    match resource {
        MailResource::Credentials=>valid_credential_key(key),
        MailResource::Settings=>valid_settings_key(key),
    }
}
fn plain(value: &[u8]) -> bool { (1..=PLAIN_MAX).contains(&value.len()) }
fn sealed(value: &[u8]) -> bool { (46..=SEALED_MAX).contains(&value.len()) && value.starts_with(b"CTRAP1") }
fn valid_value(resource: MailResource, value: &[u8]) -> bool {
    match resource { MailResource::Credentials => sealed(value), MailResource::Settings => value.len() <= PLAIN_MAX }
}
pub fn enrollment_opcode(control: &EnrollmentControlRequestV1) -> u8 {
    use EnrollmentControlRequestV1::*;
    match control {
        Capture{..}=>16, PrepareOwner{..}=>17, Pending{..}=>18, Offer{..}=>19,
        Accept{..}=>20, Status{..}=>21, Retire{..}=>22, LookupOperation{..}=>23,
        LookupReview{..}=>24, RecoverOperation{..}=>25, RecoverReview{..}=>26,
        RetireRecovered{..}=>27,
    }
}
/// Use the existing strict serde enrollment enum, not generic Request or
/// an open JSON map. Duplicate/unknown fields and mismatched op tags fail.
pub fn decode_enrollment(opcode:u8, input:&[u8]) -> Result<EnrollmentControlRequestV1,&'static str> {
    if !(16..=27).contains(&opcode) || input.is_empty() || input.len()>ENROLLMENT_MAX {
        return Err("Mail enrollment invalid");
    }
    let command:EnrollmentControlRequestV1=serde_json::from_slice(input).map_err(|_|"Mail enrollment invalid")?;
    if enrollment_opcode(&command)!=opcode { return Err("Mail enrollment opcode mismatch"); }
    use EnrollmentControlRequestV1::*;
    let valid = match &command {
        Capture{peer_device,..}=>canonical(peer_device,64),
        PrepareOwner{expected}|Pending{expected}|Status{expected,..}|Offer{expected,..}=>expected.app_id==APP,
        Accept{expected,proposal}=>expected.app_id==APP&&proposal.app_id==APP,
        Retire{receipt}=>receipt.admission.app_id==APP&&receipt.proposal.app_id==APP,
        LookupOperation{original,..}|RecoverOperation{original,..}=>original.app_id==APP,
        LookupReview{original,proposal}|RecoverReview{original,proposal}=>original.app_id==APP&&proposal.app_id==APP,
        RetireRecovered{receipt}=>receipt.proposal.app_id==APP,
    };
    if !valid { return Err("Mail enrollment app invalid"); }
    // Do not mint authority or synthesize an epoch: the provider validates
    // the original typed admission, operation IDs and role/peer/journal.
    Ok(command)
}
impl<'a> MailOperationRef<'a> {
    pub fn prepare(self) -> Result<ValidatedMailOperation<'a>, &'static str> {
        let ok=match self {
            Self::RegisterApp|Self::RegisterResource(_)|Self::Devices|Self::AppDataDevices=>true,
            Self::Get(r,key)=>valid_key(r,key),
            Self::Put(r,key,value)=>valid_key(r,key)&&valid_value(r,value),
            Self::Seal(value)=>plain(value),
            Self::Open(value)=>sealed(value),
            Self::Session(id)|Self::SessionPeer(id)=>text(id,SESSION_MAX),
            Self::SeedCredentials(key,value)=>valid_seed_key(key)&&sealed(value),
            Self::Enrollment{opcode,control}=>return decode_enrollment(opcode,control).map(|_|ValidatedMailOperation(self)),
        };
        if ok {Ok(ValidatedMailOperation(self))} else {Err("Mail operation invalid")}
    }
    /// Borrow credential bodies: no second full-frame allocation.
    pub fn write(self, output:&mut impl Write) -> Result<(), &'static str> {
        self.prepare()?.write(output)
    }
}
impl ValidatedMailOperation<'_> {
    pub fn write(self, output:&mut impl Write) -> Result<(), &'static str> {
        let (op,fields):(u8,[Option<&[u8]>;3])=match self.0 {
            MailOperationRef::RegisterApp=>(1,[None,None,None]),
            MailOperationRef::RegisterResource(r)=>(2,[Some(r.field()),None,None]),
            MailOperationRef::Get(r,k)=>(3,[Some(r.field()),Some(k.as_bytes()),None]),
            MailOperationRef::Put(r,k,v)=>(4,[Some(r.field()),Some(k.as_bytes()),Some(v)]),
            MailOperationRef::Seal(v)=>(5,[Some(v),None,None]),
            MailOperationRef::Open(v)=>(6,[Some(v),None,None]),
            MailOperationRef::Devices=>(7,[None,None,None]),
            MailOperationRef::AppDataDevices=>(8,[None,None,None]),
            MailOperationRef::Session(id)=>(9,[Some(id.as_bytes()),None,None]),
            MailOperationRef::SessionPeer(id)=>(10,[Some(id.as_bytes()),None,None]),
            MailOperationRef::SeedCredentials(key,value)=>(11,[Some(key.as_bytes()),Some(value),None]),
            MailOperationRef::Enrollment{opcode,control}=>(opcode,[Some(control),None,None]),
        };
        let length=1+fields.iter().flatten().map(|v|4+v.len()).sum::<usize>();
        if length>FRAME_MAX{return Err("Mail frame invalid");}
        let closed=|_|"Mail exchange closed";
        output.write_all(&(length as u32).to_be_bytes()).and_then(|_|output.write_all(&[op])).map_err(closed)?;
        for field in fields.into_iter().flatten(){
            output.write_all(&(field.len() as u32).to_be_bytes()).and_then(|_|output.write_all(field)).map_err(closed)?;
        }
        output.flush().map_err(closed)
    }
    pub fn max_reply_bytes(self) -> usize {
        match self.0 {
            MailOperationRef::RegisterApp|MailOperationRef::RegisterResource(_)|MailOperationRef::Put(..)|MailOperationRef::SeedCredentials(..)=>0,
            MailOperationRef::Get(MailResource::Credentials,_)|MailOperationRef::Seal(_)=>SEALED_MAX,
            MailOperationRef::Get(MailResource::Settings,_)|MailOperationRef::Open(_)=>PLAIN_MAX,
            _=>METADATA_MAX,
        }
    }
    /// Validate bounds appropriate to the exact requested operation.
    /// Full typed metadata/journal parsing remains in the specific consumer
    /// and provider; an unexpected receipt cannot become a successful write.
    pub fn validate_reply(self, reply:Reply) -> Reply {
        match (&self.0,&reply) {
            (_,Reply::Rejected|Reply::Unknown)=>reply,
            (MailOperationRef::RegisterApp|MailOperationRef::RegisterResource(_)|MailOperationRef::Put(..)|MailOperationRef::SeedCredentials(..),Reply::Applied)=>reply,
            (MailOperationRef::Get(..),Reply::Absent)=>reply,
            (MailOperationRef::Get(r,_),Reply::Value(value)) if valid_value(*r,value)=>reply,
            (MailOperationRef::Seal(_),Reply::Value(value)) if sealed(value)=>reply,
            (MailOperationRef::Open(_),Reply::Value(value)) if plain(value)=>reply,
            (MailOperationRef::Devices|MailOperationRef::AppDataDevices|MailOperationRef::Session(_)|MailOperationRef::SessionPeer(_)|MailOperationRef::Enrollment{..},
                Reply::Value(value)) if !value.is_empty()&&value.len()<=METADATA_MAX&&std::str::from_utf8(value).is_ok()=>reply,
            _=>Reply::Unknown,
        }
    }
}

fn field(input:&mut impl Read, maximum:usize) -> Result<Vec<u8>,&'static str> {
    let mut length=[0;4];
    input.read_exact(&mut length).map_err(|_|"Mail frame incomplete")?;
    let length=u32::from_be_bytes(length) as usize;
    if length>maximum{return Err("Mail field exceeds bound");}
    let mut bytes=vec![0;length];
    input.read_exact(&mut bytes).map_err(|_|"Mail frame incomplete")?;
    Ok(bytes)
}
fn string_field(input:&mut impl Read, maximum:usize)->Result<String,&'static str>{
    let s=String::from_utf8(field(input,maximum)?).map_err(|_|"Mail text invalid")?;
    if !text(&s,maximum){return Err("Mail text invalid");}
    Ok(s)
}
fn selector(input:&mut impl Read)->Result<MailResource,&'static str>{
    let value=field(input,1)?;
    let [byte]=value.as_slice() else{return Err("Mail selector invalid");};
    MailResource::from_selector(*byte)
}
pub fn read_operation(input:&mut impl Read)->Result<MailOperation,&'static str>{
    let mut length=[0;4];
    input.read_exact(&mut length).map_err(|_|"Mail frame incomplete")?;
    let length=u32::from_be_bytes(length) as usize;
    if length==0||length>FRAME_MAX{return Err("Mail frame exceeds bound");}
    let mut frame=(&mut *input).take(length as u64);
    let mut op=[0];
    frame.read_exact(&mut op).map_err(|_|"Mail operation incomplete")?;
    let request=match op[0] {
        1=>MailOperation::RegisterApp,
        2=>MailOperation::RegisterResource(selector(&mut frame)?),
        3|4=>{
            let r=selector(&mut frame)?;
            let key=string_field(&mut frame,KEY_MAX)?;
            if !valid_key(r,&key){return Err("Mail key invalid");}
            if op[0]==3{MailOperation::Get(r,key)}else{
                let value=field(&mut frame,if r==MailResource::Credentials{SEALED_MAX}else{PLAIN_MAX})?;
                if !valid_value(r,&value){return Err("Mail value invalid");}
                MailOperation::Put(r,key,value)
            }
        },
        5=>{let value=field(&mut frame,PLAIN_MAX)?;if !plain(&value){return Err("Mail plaintext invalid");}MailOperation::Seal(value)},
        6=>{let value=field(&mut frame,SEALED_MAX)?;if !sealed(&value){return Err("Mail ciphertext invalid");}MailOperation::Open(value)},
        7=>MailOperation::Devices,
        8=>MailOperation::AppDataDevices,
        9=>MailOperation::Session(string_field(&mut frame,SESSION_MAX)?),
        10=>MailOperation::SessionPeer(string_field(&mut frame,SESSION_MAX)?),
        11=>{
            let key=string_field(&mut frame,KEY_MAX)?;
            let value=field(&mut frame,SEALED_MAX)?;
            if !valid_seed_key(&key)||!sealed(&value){return Err("Mail credential seed invalid");}
            MailOperation::SeedCredentials(key,value)
        },
        opcode @ 16..=27=>MailOperation::Enrollment(decode_enrollment(opcode,&field(&mut frame,ENROLLMENT_MAX)?)?),
        _=>return Err("Mail operation invalid"),
    };
    if frame.limit()!=0{return Err("Mail trailing fields");}
    Ok(request)
}


#[cfg(test)]
mod tests {
    use super::*;
    fn bytes(hex:&str)->Vec<u8>{
        (0..hex.len()).step_by(2).map(|at|u8::from_str_radix(&hex[at..at+2],16).unwrap()).collect()
    }
    const VECTORS:[(&str,&str,bool);22]=[
        ("register_original_app", "01", true),
        ("register_credentials", "020000000101", true),
        ("register_settings", "020000000102", true),
        ("get_legacy_android_vault", "030000000101000000087661756c742d7631", true),
        ("get_legacy_desktop_vault", "030000000101000000107661756c742d6465736b746f702d7631", true),
        ("get_own_device_vault", "030000000101000000507661756c742d6465766963652d76323a62626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262", true),
        ("put_own_device_vault", "040000000101000000507661756c742d6465766963652d76323a626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262620000002f4354524150310000000000000000000000000000000000000000000000000000000000000000000000000000000001", true),
        ("get_setting", "030000000102000000057468656d65", true),
        ("put_setting", "040000000102000000057468656d650000000132", true),
        ("seal_credentials", "050000001c666978747572652d6e6f742d7265616c2d63726564656e7469616c73", true),
        ("open_invalid_cipher_shape", "060000002f4354524150310000000000000000000000000000000000000000000000000000000000000000000000000000000001", true),
        ("own_device_details", "07", true),
        ("app_data_device_details", "08", true),
        ("session", "090000000f666978747572652d73657373696f6e", true),
        ("session_peer", "0a0000000f666978747572652d73657373696f6e", true),
        ("capture", "10000000797b22636f6d6d616e64223a2263617074757265222c22706565725f646576696365223a2264646464646464646464646464646464646464646464646464646464646464646464646464646464646464646464646464646464646464646464646464646464222c22726f6c65223a22696e69746961746f72227d", true),
        ("reject_unknown_resource_selector", "020000000103", false),
        ("reject_selector_length", "02000000020102", false),
        ("reject_generic_operation", "10000000367b226f7065726174696f6e223a202272656769737465725f617070222c2022646973706c61795f6e616d65223a20224f74686572227d", false),
        ("reject_enrollment_op_mismatch", "10000000247b22636f6d6d616e64223a2022726574697265222c202272656365697074223a207b7d7d", false),
        ("reject_trailing_bytes", "0700", false),
        ("reject_noncanonical_credential_key", "04000000010100000009756e72656c617465640000002f4354524150310000000000000000000000000000000000000000000000000000000000000000000000000000000001", false),
    ];
    #[test]
    fn actual_mode11_provisional_vectors_decode_exactly_once(){
        for (name,body,valid) in VECTORS {
            let body=bytes(body);
            let mut frame=(body.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(&body);
            let mut input=frame.as_slice();
            let decoded=read_operation(&mut input);
            assert_eq!(decoded.is_ok(),valid,"{name}");
            if valid{assert!(input.is_empty(),"{name}");}
            // Only frame shape is admitted. A shape-correct CTRAP1 mock
            // must still fail provider authentication on actual OPEN.
        }
    }
    #[test]
    fn native_borrowed_encoder_matches_all_positive_frame_vectors(){
        use MailOperationRef as R;
        for (name,body,valid) in VECTORS {
            if !valid {continue;}
            let body=bytes(body);
            let mut frame=(body.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(&body);
            let decoded=read_operation(&mut frame.as_slice()).unwrap();
            let op=match &decoded {
                MailOperation::RegisterApp=>R::RegisterApp,
                MailOperation::RegisterResource(r)=>R::RegisterResource(*r),
                MailOperation::Get(r,k)=>R::Get(*r,k),
                MailOperation::Put(r,k,v)=>R::Put(*r,k,v),
                MailOperation::Seal(v)=>R::Seal(v),
                MailOperation::Open(v)=>R::Open(v),
                MailOperation::Devices=>R::Devices,
                MailOperation::AppDataDevices=>R::AppDataDevices,
                MailOperation::Session(id)=>R::Session(id),
                MailOperation::SessionPeer(id)=>R::SessionPeer(id),
                MailOperation::SeedCredentials(key,value)=>R::SeedCredentials(key,value),
                MailOperation::Enrollment(control)=>R::Enrollment{opcode:enrollment_opcode(control),control:&body[5..]},
            };
            let mut encoded=vec![];
            op.write(&mut encoded).unwrap();
            assert_eq!(encoded,frame,"{name}");
        }
    }
    #[test]
    fn typed_response_bound_and_status_are_never_forgiven(){
        let op=MailOperationRef::RegisterApp.prepare().unwrap();
        assert_eq!(op.max_reply_bytes(),0);
        assert_eq!(op.validate_reply(Reply::Value(vec![])),Reply::Unknown);
        assert_eq!(op.validate_reply(Reply::Applied),Reply::Applied);
        let op=MailOperationRef::Get(MailResource::Settings,"theme").prepare().unwrap();
        assert_eq!(op.max_reply_bytes(),PLAIN_MAX);
        assert_eq!(op.validate_reply(Reply::Value(vec![])),Reply::Value(vec![]));
        assert_eq!(op.validate_reply(Reply::Absent),Reply::Absent);
        assert_eq!(op.validate_reply(Reply::Applied),Reply::Unknown);
        let op=MailOperationRef::Get(MailResource::Credentials,"vault-v1").prepare().unwrap();
        assert_eq!(op.max_reply_bytes(),SEALED_MAX);
        assert_eq!(op.validate_reply(Reply::Value(b"not-cipher".to_vec())),Reply::Unknown);
        let op=MailOperationRef::Devices.prepare().unwrap();
        assert_eq!(op.max_reply_bytes(),METADATA_MAX);
        assert_eq!(op.validate_reply(Reply::Absent),Reply::Unknown);
        assert_eq!(op.validate_reply(Reply::Value(vec![255])),Reply::Unknown);
    }
    #[test]
    fn exact_enrollment_decode_denies_duplicate_fields_and_foreign_app(){
        for raw in [
            br#"{"command":"capture","peer_device":"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd","role":"initiator","role":"responder"}"#.as_slice(),
            br#"{"command":"capture","peer_device":"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd","role":"initiator","app_id":"foreign"}"#.as_slice(),
        ]{
            assert!(decode_enrollment(16,raw).is_err());
        }
        assert!(valid_settings_key(&format!("avatar.{}=","A".repeat(43))));
        assert!(!valid_settings_key(&format!("avatar.{}B=","A".repeat(42))));
    }
    #[test]
    fn reviewed_seed_is_exact_fixed_resource_and_bounded(){
        let local=format!("vault-device-v2:{}","b".repeat(64));
        let mut cipher=b"CTRAP1".to_vec();cipher.extend_from_slice(&[0;40]);
        let mut encoded=Vec::new();
        MailOperationRef::SeedCredentials(&local,&cipher).write(&mut encoded).unwrap();
        assert_eq!(encoded[4],11);
        assert_eq!(read_operation(&mut encoded.as_slice()).unwrap(),MailOperation::SeedCredentials(local.clone(),cipher.clone()));
        let op=MailOperationRef::SeedCredentials(&local,&cipher).prepare().unwrap();
        assert_eq!(op.max_reply_bytes(),0);
        assert_eq!(op.validate_reply(Reply::Applied),Reply::Applied);
        assert_eq!(op.validate_reply(Reply::Absent),Reply::Unknown);
        assert_eq!(op.validate_reply(Reply::Rejected),Reply::Rejected);
        for invalid in ["vault-v1","vault-device-v2:","vault-device-v2:bad"]{
            assert!(MailOperationRef::SeedCredentials(invalid,&cipher).prepare().is_err());
        }
        assert!(MailOperationRef::SeedCredentials(&local,b"not cipher").prepare().is_err());
    }

}
