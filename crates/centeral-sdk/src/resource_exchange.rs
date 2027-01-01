//! Shared local resource exchange codec (desktop ORE1, Android ORE2). Not a second peer protocol.
//! The platform derives the application descriptor; no client app id,
//! signer, grant or peer selector is accepted.
use std::io::{Read, Write};
use crate::conditional_kv::{MAX_KEY_BYTES, MAX_VALUE_BYTES};
use crate::protocol::ACCOUNT_ONLY_RESOURCE_ID_PREFIX;
const MAX_LABEL: usize=128;
const MAX_FRAME_BYTES:usize=MAX_VALUE_BYTES+MAX_KEY_BYTES+128+32;
pub const IDENTITY_ONLY:u8=0;
pub const REVIEWED_WRITER_EXCHANGE:u8=1;
pub const ORDINARY_OWN_DATA:u8=2;
pub const LOCAL_UNLOCKED_RESUME:u8=3;
pub const KEYBOARD_OFFER:u8=4;
// Reserved typed service modes; the authenticated server explicitly permits
// only the modes implemented by the selected actual platform descriptor.
pub const CONTROL_PORTABLE:u8=5;
pub const CONTROL_FILE_METADATA:u8=6;
pub const CONTROL_FILE_ACTOR:u8=7;
pub const FOLDER_REQUEST:u8=8;
pub const FOLDER_HOST:u8=9;
pub const REVIEWED_FOLDER:u8=10;
// Specialized verified BetterMail owner; no implicit descriptor admission.
pub const MAIL_OWNER:u8=11;
// App-owned opaque operation/catalog source. Server selects this mode only
// after its exact reviewed OS principal and current owner scope admission.
pub const APP_OWNED_OPERATIONS:u8=12;
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Identity {pub account:String,pub local_device:String}
fn exact_id(id:&str)->bool{id.len()==64&&id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
pub fn write_identity(output:&mut impl Write,account:&str,local:&str)->Result<(), &'static str>{
    if !exact_id(account)||!exact_id(local){return Err("Resource exchange identity invalid");}
    output.write_all(b"ORE1").and_then(|_|output.write_all(account.as_bytes())).and_then(|_|output.write_all(local.as_bytes())).and_then(|_|output.flush()).map_err(|_|"Resource exchange closed")
}
pub fn read_identity(input:&mut impl Read)->Result<Identity,&'static str>{
    let mut header=[0;132];
    input.read_exact(&mut header).map_err(|_|"Resource exchange identity incomplete")?;
    if &header[..4]!=b"ORE1"{return Err("Resource exchange unavailable");}
    let account=std::str::from_utf8(&header[4..68]).map_err(|_|"Resource exchange identity invalid")?;
    let local_device=std::str::from_utf8(&header[68..]).map_err(|_|"Resource exchange identity invalid")?;
    if !exact_id(account)||!exact_id(local_device){return Err("Resource exchange identity invalid");}
    Ok(Identity{account:account.into(),local_device:local_device.into()})
}
/// Android retains the actual mobile Provider epoch across fresh PFDs.
/// This is not the desktop core's internal 32-hex session-write generation.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct AndroidIdentity {pub account:String,pub local_device:String,pub provider_epoch:String}
pub fn write_android_identity(output:&mut impl Write,account:&str,local:&str,epoch:&str)->Result<(), &'static str>{
    if !exact_id(account)||!exact_id(local)||!exact_id(epoch){return Err("Resource exchange identity invalid");}
    output.write_all(b"ORE2").and_then(|_|output.write_all(account.as_bytes()))
        .and_then(|_|output.write_all(local.as_bytes())).and_then(|_|output.write_all(epoch.as_bytes()))
        .and_then(|_|output.flush()).map_err(|_|"Resource exchange closed")
}
pub fn read_android_identity(input:&mut impl Read)->Result<AndroidIdentity,&'static str>{
    let mut header=[0;196];
    input.read_exact(&mut header).map_err(|_|"Resource exchange identity incomplete")?;
    if &header[..4]!=b"ORE2"{return Err("Resource exchange unavailable");}
    let account=std::str::from_utf8(&header[4..68]).map_err(|_|"Resource exchange identity invalid")?;
    let local=std::str::from_utf8(&header[68..132]).map_err(|_|"Resource exchange identity invalid")?;
    let epoch=std::str::from_utf8(&header[132..]).map_err(|_|"Resource exchange identity invalid")?;
    if !exact_id(account)||!exact_id(local)||!exact_id(epoch){return Err("Resource exchange identity invalid");}
    Ok(AndroidIdentity{account:account.into(),local_device:local.into(),provider_epoch:epoch.into()})
}
/// Confirm the caller's previously captured expected account. Identity-only
/// close writes mode 0 and does not read any stored value.
pub fn write_confirmation(output:&mut impl Write,mode:u8,expected:Option<&str>)->Result<(),&'static str>{
    write_confirmation_fields(output,mode,expected,None)
}
pub fn write_android_confirmation(output:&mut impl Write,mode:u8,expected:Option<(&str,&str)>)->Result<(),&'static str>{
    match expected {
        None if mode==IDENTITY_ONLY=>write_confirmation_fields(output,mode,None,None),
        Some((account,epoch))if exact_id(epoch)=>write_confirmation_fields(output,mode,Some(account),Some(epoch)),
        _=>Err("Resource exchange confirmation invalid"),
    }
}
fn write_confirmation_fields(output:&mut impl Write,mode:u8,expected:Option<&str>,epoch:Option<&str>)->Result<(),&'static str>{
    match (mode,expected,epoch){
        (IDENTITY_ONLY,None,None)=>output.write_all(&[mode]).map_err(|_|"Resource exchange closed")?,
        (REVIEWED_WRITER_EXCHANGE|ORDINARY_OWN_DATA|LOCAL_UNLOCKED_RESUME|KEYBOARD_OFFER|CONTROL_PORTABLE|CONTROL_FILE_METADATA|CONTROL_FILE_ACTOR|FOLDER_REQUEST|FOLDER_HOST|REVIEWED_FOLDER|MAIL_OWNER|APP_OWNED_OPERATIONS,Some(account),epoch)if exact_id(account)=>{
            output.write_all(&[mode]).and_then(|_|output.write_all(account.as_bytes())).map_err(|_|"Resource exchange closed")?;
            if let Some(epoch)=epoch{output.write_all(epoch.as_bytes()).map_err(|_|"Resource exchange closed")?;}
        }
        _=>return Err("Resource exchange confirmation invalid"),
    }
    output.flush().map_err(|_|"Resource exchange closed")
}
pub fn read_confirmation(input:&mut impl Read,allowed:u8,account:&str)->Result<bool,&'static str>{
    Ok(read_confirmation_mode(input,&[allowed],account)?!=IDENTITY_ONLY)
}
/// Local-only resume shares the same identity/account prelude; the server
/// explicitly selects permitted modes from its OS-authenticated descriptor.
pub fn read_confirmation_mode(input:&mut impl Read,allowed:&[u8],account:&str)->Result<u8,&'static str>{
    read_confirmation_mode_checked(input,allowed,account,|_|Ok(()))
}
/// The platform actor retains the same read stream and can reject a retired
/// original owner after the mode byte, before waiting for account bytes.
/// The framing and declared mode rules are identical to the plain reader.
pub fn read_confirmation_checked<R:Read>(input:&mut R,allowed:u8,account:&str,check:impl FnMut(&mut R)->Result<(), &'static str>)->Result<bool,&'static str>{
    Ok(read_confirmation_mode_checked(input,&[allowed],account,check)?!=IDENTITY_ONLY)
}
pub fn read_confirmation_mode_checked<R:Read>(input:&mut R,allowed:&[u8],account:&str,mut check:impl FnMut(&mut R)->Result<(), &'static str>)->Result<u8,&'static str>{
    if allowed.is_empty()||allowed.iter().any(|mode|!matches!(*mode,REVIEWED_WRITER_EXCHANGE|ORDINARY_OWN_DATA|LOCAL_UNLOCKED_RESUME|KEYBOARD_OFFER|CONTROL_PORTABLE|CONTROL_FILE_METADATA|CONTROL_FILE_ACTOR|FOLDER_REQUEST|FOLDER_HOST|REVIEWED_FOLDER|MAIL_OWNER|APP_OWNED_OPERATIONS))||!exact_id(account){return Err("Resource exchange unavailable");}
    let mut mode=[0];
    input.read_exact(&mut mode).map_err(|_|"Resource exchange closed")?;
    check(input)?;
    if mode[0]==IDENTITY_ONLY{return Ok(IDENTITY_ONLY);}
    if !allowed.contains(&mode[0]){return Err("Resource exchange mode unavailable");}
    let mut confirmed=[0;64];
    input.read_exact(&mut confirmed).map_err(|_|"Resource exchange closed")?;
    check(input)?;
    if confirmed.as_slice()!=account.as_bytes(){return Err("Resource exchange account changed");}
    Ok(mode[0])
}
/// Android additionally pins the exact opaque mobile Provider epoch.
/// Original liveness is sampled before and after each identity boundary.
pub fn read_android_confirmation_mode_checked<R:Read>(input:&mut R,allowed:&[u8],account:&str,epoch:&str,mut check:impl FnMut(&mut R)->Result<(), &'static str>)->Result<u8,&'static str>{
    if !exact_id(epoch){return Err("Resource exchange unavailable");}
    let mode=read_confirmation_mode_checked(input,allowed,account,|original|check(original))?;
    if mode==IDENTITY_ONLY{return Ok(mode);}
    let mut confirmed=[0;64];
    input.read_exact(&mut confirmed).map_err(|_|"Resource exchange closed")?;
    check(input)?;
    if confirmed.as_slice()!=epoch.as_bytes(){return Err("Resource exchange owner changed");}
    Ok(mode)
}
/// One operation after the existing local identity prelude and exact
/// account confirmation. Ordinary mode has no peer selector or app-id field.
/// A resource short ID is confined to the internally captured namespace.
/// Payload bytes remain opaque, and lengths are checked before allocation.
#[derive(Debug, PartialEq, Eq)]
pub enum OwnDataOperation {
    Register {
        id: String,
        label: String,
    },
    Get {
        id: String,
        key: String,
    },
    Put {
        id: String,
        key: String,
        value: Vec<u8>,
    },
    Delete {
        id: String,
        key: String,
    },
    Seal {
        id: String,
        value: Vec<u8>,
    },
    Open {
        id: String,
        value: Vec<u8>,
    },
    Describe { id: String },
    Roster,
}

/// Borrowed synchronous view for the stable native client ABI. The exact
/// original value is written once directly, with no extra full-frame copy.
#[derive(Debug, Clone, Copy)]
pub enum OwnDataOperationRef<'a> {
    Register { id: &'a str, label: &'a str },
    Get { id: &'a str, key: &'a str },
    Put { id: &'a str, key: &'a str, value: &'a [u8] },
    Delete { id: &'a str, key: &'a str },
    Seal { id: &'a str, value: &'a [u8] },
    Open { id: &'a str, value: &'a [u8] },
    Describe { id: &'a str },
    Roster,
}

fn bytes(input: &mut impl Read, max: usize, nonempty: bool) -> Result<Vec<u8>, &'static str> {
    let mut raw = [0; 4];
    input
        .read_exact(&mut raw)
        .map_err(|_| "Own-data frame incomplete")?;
    let len = u32::from_be_bytes(raw) as usize;
    if len > max || (nonempty && len == 0) {
        return Err("Own-data frame exceeds bound");
    }
    let mut value = vec![0; len];
    input
        .read_exact(&mut value)
        .map_err(|_| "Own-data frame incomplete")?;
    Ok(value)
}
fn string(input: &mut impl Read, max: usize) -> Result<String, &'static str> {
    let value =
        String::from_utf8(bytes(input, max, true)?).map_err(|_| "Own-data field invalid")?;
    if value.chars().any(char::is_control) {
        return Err("Own-data field invalid");
    }
    Ok(value)
}
impl OwnDataOperation {
    pub fn decode(input: &mut impl Read) -> Result<Self, &'static str> {
        let mut op = [0];
        input
            .read_exact(&mut op)
            .map_err(|_| "Own-data frame incomplete")?;
        if op[0] == 7 { return Ok(Self::Roster); }
        if !(1..=8).contains(&op[0]) {
            return Err("Own-data operation unavailable");
        }
        let short = string(input, 128)?;
        if !short
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || short == "."
            || short == ".."
        {
            return Err("Own-data resource invalid");
        }
        let id = format!("{ACCOUNT_ONLY_RESOURCE_ID_PREFIX}{short}");
        Ok(match op[0] {
            1 => Self::Register {
                id,
                label: string(input, MAX_LABEL)?,
            },
            2 => Self::Get {
                id,
                key: string(input, MAX_KEY_BYTES)?,
            },
            3 => Self::Put {
                id,
                key: string(input, MAX_KEY_BYTES)?,
                value: bytes(input, MAX_VALUE_BYTES, false)?,
            },
            4 => Self::Delete {
                id,
                key: string(input, MAX_KEY_BYTES)?,
            },
            5 => Self::Seal {
                id,
                value: bytes(input, MAX_VALUE_BYTES, false)?,
            },
            6 => Self::Open {
                id,
                value: bytes(input, MAX_VALUE_BYTES, true)?,
            },
            8 => Self::Describe { id },
            _ => unreachable!(),
        })
    }
}


/// A checked short resource identifier confined to the server-derived namespace.
pub fn resource_id(short:&str)->Result<String,&'static str>{
    if short.is_empty()||short.len()>128||short=="."||short==".."||
        !short.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'.'|b'_'|b'-')){
        return Err("Own-data resource invalid");
    }
    Ok(format!("{ACCOUNT_ONLY_RESOURCE_ID_PREFIX}{short}"))
}
/// Read exactly one declared frame without buffering another whole value.
pub fn read_operation(input:&mut impl Read)->Result<OwnDataOperation,&'static str>{
    let mut length=[0;4];input.read_exact(&mut length).map_err(|_|"Own-data frame incomplete")?;
    let length=u32::from_be_bytes(length) as usize;
    if length==0||length>MAX_FRAME_BYTES{return Err("Own-data frame exceeds bound");}
    let mut bounded=(&mut *input).take(length as u64);
    let op=OwnDataOperation::decode(&mut bounded)?;
    if bounded.limit()!=0{return Err("Own-data trailing fields");}
    Ok(op)
}
impl OwnDataOperation{
    pub fn as_ref(&self)->OwnDataOperationRef<'_>{
        match self{
            Self::Register{id,label}=>OwnDataOperationRef::Register{id,label},
            Self::Get{id,key}=>OwnDataOperationRef::Get{id,key},
            Self::Put{id,key,value}=>OwnDataOperationRef::Put{id,key,value},
            Self::Delete{id,key}=>OwnDataOperationRef::Delete{id,key},
            Self::Seal{id,value}=>OwnDataOperationRef::Seal{id,value},
            Self::Open{id,value}=>OwnDataOperationRef::Open{id,value},
            Self::Describe{id}=>OwnDataOperationRef::Describe{id},
            Self::Roster=>OwnDataOperationRef::Roster,
        }
    }
    pub fn write(&self,output:&mut impl Write)->Result<(),&'static str>{
        self.as_ref().write(output)
    }
}
impl OwnDataOperationRef<'_>{
    /// Write the bounded original input without a duplicate frame allocation.
    /// A response lost after this point is not safe to replay.
    pub fn write(&self,output:&mut impl Write)->Result<(),&'static str>{
        let closed=|_|"Resource exchange closed";
        let (op,id,key,value)=match *self{
            Self::Register{id,label}=>(1,id,Some((label.as_bytes(),MAX_LABEL)),None),
            Self::Get{id,key}=>(2,id,Some((key.as_bytes(),MAX_KEY_BYTES)),None),
            Self::Put{id,key,value}=>(3,id,Some((key.as_bytes(),MAX_KEY_BYTES)),Some(value)),
            Self::Delete{id,key}=>(4,id,Some((key.as_bytes(),MAX_KEY_BYTES)),None),
            Self::Seal{id,value}=>(5,id,None,Some(value)),
            Self::Open{id,value}=>(6,id,None,Some(value)),
            Self::Describe{id}=>(8,id,None,None),
            Self::Roster=>{output.write_all(&1u32.to_be_bytes()).and_then(|_|output.write_all(&[7])).and_then(|_|output.flush()).map_err(closed)?;return Ok(());}
        };
        let short=id.strip_prefix(ACCOUNT_ONLY_RESOURCE_ID_PREFIX).ok_or("Own-data resource invalid")?;
        resource_id(short)?;
        if key.is_some_and(|(value,max)|value.is_empty()||value.len()>max||std::str::from_utf8(value).map_or(true,|s|s.chars().any(char::is_control)))||
            value.is_some_and(|value|value.len()>MAX_VALUE_BYTES||(op==6&&value.is_empty())){
            return Err("Own-data field invalid");
        }
        let mut length=1+4+short.len();
        if let Some((key,_))=key{length+=4+key.len();}
        if let Some(value)=value{length+=4+value.len();}
        output.write_all(&(length as u32).to_be_bytes()).map_err(closed)?;
        output.write_all(&[op]).map_err(closed)?;
        fn write_field(output:&mut impl Write,value:&[u8])->Result<(),&'static str>{
            output.write_all(&(value.len()as u32).to_be_bytes()).and_then(|_|output.write_all(value)).map_err(|_|"Resource exchange closed")
        }
        write_field(output,short.as_bytes())?;
        if let Some((key,_))=key{write_field(output,key)?;}
        if let Some(value)=value{write_field(output,value)?;}
        output.flush().map_err(closed)
    }
}
#[derive(Debug,PartialEq,Eq)]
pub enum Reply{Applied,Value(Vec<u8>),Absent,Rejected,Unknown}
pub fn write_reply(output:&mut impl Write,reply:&Reply)->Result<(),&'static str>{
    write_reply_bounded(output,reply,MAX_VALUE_BYTES)
}
/// A specialized typed operation may impose a smaller exact response cap.
/// The common global maximum remains a hard upper bound.
pub fn write_reply_bounded(output:&mut impl Write,reply:&Reply,max:usize)->Result<(),&'static str>{
    let closed=|_|"Resource exchange closed";
    match reply{
        Reply::Applied=>output.write_all(&[1]).map_err(closed)?,
        Reply::Absent=>output.write_all(&[3]).map_err(closed)?,
        Reply::Rejected=>output.write_all(&[0]).map_err(closed)?,
        Reply::Value(value)if value.len()<=max.min(MAX_VALUE_BYTES)=>{
            output.write_all(&[2]).map_err(closed)?;
            output.write_all(&(value.len()as u32).to_be_bytes()).map_err(closed)?;
            output.write_all(value).map_err(closed)?;
        }
        _=>return Err("Resource exchange receipt unknown"),
    }
    output.flush().map_err(closed)
}
pub fn read_reply(input:&mut impl Read)->Reply{
    read_reply_bounded(input,MAX_VALUE_BYTES)
}
/// Read the shared receipt without allocating a value beyond the exact
/// selected operation's bound, even if a provider sends a malicious length.
pub fn read_reply_bounded(input:&mut impl Read,max:usize)->Reply{
    let mut status=[0];
    if input.read_exact(&mut status).is_err(){return Reply::Unknown;}
    match status[0]{
        0=>Reply::Rejected,1=>Reply::Applied,3=>Reply::Absent,
        2=>match bytes(input,max.min(MAX_VALUE_BYTES),false){Ok(value)=>Reply::Value(value),Err(_)=>Reply::Unknown},
        _=>Reply::Unknown,
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn mail_mode_requires_explicit_admission_and_bounded_receipt(){
        let account="a".repeat(64);let epoch="b".repeat(64);
        let mut confirm=Vec::new();
        write_android_confirmation(&mut confirm,MAIL_OWNER,Some((&account,&epoch))).unwrap();
        assert_eq!(confirm.len(),129);
        assert_eq!(read_android_confirmation_mode_checked(&mut confirm.as_slice(),&[MAIL_OWNER],&account,&epoch,|_|Ok(())),Ok(MAIL_OWNER));
        assert!(read_android_confirmation_mode_checked(&mut confirm.as_slice(),&[ORDINARY_OWN_DATA],&account,&epoch,|_|Ok(())).is_err());
        let value=Reply::Value(vec![0xab;262144]);
        let mut encoded=Vec::new();write_reply_bounded(&mut encoded,&value,262144).unwrap();
        assert_eq!(read_reply_bounded(&mut encoded.as_slice(),262144),value);
        let mut bounded=encoded.as_slice();
        assert_eq!(read_reply_bounded(&mut bounded,262143),Reply::Unknown);
        assert_eq!(bounded.len(),262144); // reject length before payload allocation/read
        let mut denied=Vec::new();assert!(write_reply_bounded(&mut denied,&value,262143).is_err());assert!(denied.is_empty());
    }

    #[test]
    fn android_epoch_prelude_is_distinct_and_checked_before_effect(){
        let account="a".repeat(64);let local="b".repeat(64);let epoch="c".repeat(64);
        let mut header=vec![];write_android_identity(&mut header,&account,&local,&epoch).unwrap();
        assert_eq!(header.len(),196);assert_eq!(&header[..4],b"ORE2");
        assert_eq!(read_android_identity(&mut header.as_slice()).unwrap(),AndroidIdentity{account:account.clone(),local_device:local,provider_epoch:epoch.clone()});
        assert!(read_identity(&mut header.as_slice()).is_err());
        let mut confirm=vec![];write_android_confirmation(&mut confirm,ORDINARY_OWN_DATA,Some((&account,&epoch))).unwrap();
        assert_eq!(confirm.len(),129);
        assert_eq!(read_android_confirmation_mode_checked(&mut confirm.as_slice(),&[ORDINARY_OWN_DATA],&account,&epoch,|_|Ok(())),Ok(ORDINARY_OWN_DATA));
        assert_eq!(read_android_confirmation_mode_checked(&mut confirm.as_slice(),&[ORDINARY_OWN_DATA],&account,&"d".repeat(64),|_|Ok(())),Err("Resource exchange owner changed"));
        let mut short=&confirm[..65];let mut checks=0;
        assert_eq!(read_android_confirmation_mode_checked(&mut short,&[ORDINARY_OWN_DATA],&account,&epoch,|_|{checks+=1;if checks==2{Err("Original owner retired")}else{Ok(())}}),Err("Original owner retired"));
        assert_eq!(checks,2);assert!(short.is_empty());
        let mut close=vec![];write_android_confirmation(&mut close,IDENTITY_ONLY,None).unwrap();assert_eq!(close,[0]);
        assert_eq!(read_android_confirmation_mode_checked(&mut close.as_slice(),&[ORDINARY_OWN_DATA],&account,&epoch,|_|Ok(())),Ok(IDENTITY_ONLY));
        assert!(write_android_confirmation(&mut vec![],ORDINARY_OWN_DATA,None).is_err());
        assert!(write_android_confirmation(&mut vec![],IDENTITY_ONLY,Some((&account,&epoch))).is_err());
    }
    #[test]
    fn confirmation_retirement_precedes_expected_account_read(){
        let account="a".repeat(64);
        let mut input=&[REVIEWED_WRITER_EXCHANGE][..];
        let mut checks=0;
        let result=read_confirmation_checked(&mut input, REVIEWED_WRITER_EXCHANGE,&account,|stream|{
            checks+=1;assert!(stream.is_empty());Err("Original owner retired")
        });
        assert_eq!(result,Err("Original owner retired"));
        assert_eq!(checks,1);
    }
    #[test]
    fn shared_prelude_exact_legacy_and_ordinary_mode(){
        let account="a".repeat(64);let local="b".repeat(64);
        let mut header=Vec::new();write_identity(&mut header,&account,&local).unwrap();
        assert_eq!(header.len(),132);assert_eq!(&header[..4],b"ORE1");
        assert_eq!(read_identity(&mut header.as_slice()).unwrap(),Identity{account:account.clone(),local_device:local});
        for mode in [REVIEWED_WRITER_EXCHANGE,ORDINARY_OWN_DATA]{
            let mut confirmation=Vec::new();write_confirmation(&mut confirmation,mode,Some(&account)).unwrap();
            assert_eq!(confirmation.len(),65);assert_eq!(confirmation[0],mode);
            assert!(read_confirmation(&mut confirmation.as_slice(),mode,&account).unwrap());
            assert!(read_confirmation(&mut confirmation.as_slice(),mode,&"c".repeat(64)).is_err());
            assert!(read_confirmation(&mut confirmation.as_slice(),3-mode,&account).is_err());
        }
        let mut resume=Vec::new();write_confirmation(&mut resume,LOCAL_UNLOCKED_RESUME,Some(&account)).unwrap();
        assert_eq!(read_confirmation_mode(&mut resume.as_slice(),&[REVIEWED_WRITER_EXCHANGE,LOCAL_UNLOCKED_RESUME],&account).unwrap(),LOCAL_UNLOCKED_RESUME);
        assert!(read_confirmation(&mut resume.as_slice(),ORDINARY_OWN_DATA,&account).is_err());
        let mut close=Vec::new();write_confirmation(&mut close,IDENTITY_ONLY,None).unwrap();
        assert_eq!(close,[0]);assert!(!read_confirmation(&mut close.as_slice(),ORDINARY_OWN_DATA,&account).unwrap());
    }
    #[test]
    fn borrowed_encoder_exact_and_roster_has_no_resource_selector(){
        let id=resource_id("settings").unwrap();let value=vec![0x5a;MAX_VALUE_BYTES];
        let owned=OwnDataOperation::Put{id:id.clone(),key:"a".into(),value:value.clone()};
        let borrowed=OwnDataOperationRef::Put{id:&id,key:"a",value:&value};
        let mut a=Vec::new();let mut b=Vec::new();
        owned.write(&mut a).unwrap();borrowed.write(&mut b).unwrap();assert_eq!(a,b);
        assert_eq!(read_operation(&mut b.as_slice()).unwrap(),owned);
        let mut roster=Vec::new();OwnDataOperationRef::Roster.write(&mut roster).unwrap();
        assert_eq!(roster,[0,0,0,1,7]);
        assert_eq!(read_operation(&mut roster.as_slice()).unwrap(),OwnDataOperation::Roster);
        let describe = OwnDataOperation::Describe { id: resource_id("mycal-v1").unwrap() };
        let mut wire = Vec::new();
        describe.write(&mut wire).unwrap();
        assert_eq!(wire, b"\0\0\0\r\x08\0\0\0\x08mycal-v1");
        assert_eq!(read_operation(&mut wire.as_slice()).unwrap(), describe);
        wire[3] += 1;
        wire.push(0);
        assert!(read_operation(&mut wire.as_slice()).is_err());
        assert!(read_operation(&mut &[0,0,0,2,7,0][..]).is_err());
    }
    #[test]
    fn typed_operation_exact_bound_and_unknown_no_replay(){
        let id=resource_id("settings").unwrap();let value=vec![0xa5;MAX_VALUE_BYTES];
        let op=OwnDataOperation::Put{id:id.clone(),key:"one".into(),value:value.clone()};
        let mut wire=Vec::new();op.write(&mut wire).unwrap();
        assert_eq!(read_operation(&mut wire.as_slice()).unwrap(),op);
        wire[3]=wire[3].wrapping_add(1);wire.push(0);assert!(read_operation(&mut wire.as_slice()).is_err());
        let invalid=OwnDataOperation::Get{id:"foreign.app".into(),key:"one".into()};
        let mut empty=Vec::new();assert!(invalid.write(&mut empty).is_err()&&empty.is_empty());
        for reply in [Reply::Applied,Reply::Absent,Reply::Rejected,Reply::Value(value)]{
            let mut wire=Vec::new();write_reply(&mut wire,&reply).unwrap();assert_eq!(read_reply(&mut wire.as_slice()),reply);
        }
        assert_eq!(read_reply(&mut &[][..]),Reply::Unknown);
        assert_eq!(read_reply(&mut &[2,0,0,0,2,1][..]),Reply::Unknown);
    }
}
