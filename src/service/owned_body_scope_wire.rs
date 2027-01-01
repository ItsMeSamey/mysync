//! Scope metadata payloads for held COBD1 tags15/16. Caller supplies
//! independently admitted peer generation and reviewed account/app owner.
use centeral_sdk::{owned_body::{BodyScope,Id},protocol::{validate_app_id,validate_resource_id,OWNED_OPERATION_RESOURCE_ID_PREFIX}};
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) struct ScopeKey<'a>{
    pub app:&'a str,pub resource:&'a str,
}
impl ScopeKey<'_>{
    fn valid(self)->bool{
        validate_app_id(self.app)&&validate_resource_id(self.resource)&&self.app.len()<=1024&&self.resource.len()<=1024
            &&self.resource.starts_with(OWNED_OPERATION_RESOURCE_ID_PREFIX)&&self.resource.len()>OWNED_OPERATION_RESOURCE_ID_PREFIX.len()
    }
    fn width(self)->usize{4+self.app.len()+self.resource.len()}
    fn encode(self,out:&mut Vec<u8>){
        out.extend_from_slice(&(self.app.len() as u16).to_be_bytes());out.extend_from_slice(&(self.resource.len() as u16).to_be_bytes());
        out.extend_from_slice(self.app.as_bytes());out.extend_from_slice(self.resource.as_bytes());
    }
    fn decode(raw:&[u8])->Result<(ScopeKey<'_>,&[u8]),&'static str>{
        if raw.len()<4{return Err("owned-body-scope-key");}
        let a=u16::from_be_bytes(exact(&raw[..2])?) as usize;
        let r=u16::from_be_bytes(exact(&raw[2..4])?) as usize;
        if a==0||r==0||a>1024||r>1024||raw.len()<4+a+r{return Err("owned-body-scope-key");}
        let key=ScopeKey{app:std::str::from_utf8(&raw[4..4+a]).map_err(|_|"owned-body-scope-key")?,
            resource:std::str::from_utf8(&raw[4+a..4+a+r]).map_err(|_|"owned-body-scope-key")?};
        if !key.valid(){return Err("owned-body-scope-key");}Ok((key,&raw[4+a+r..]))
    }
}
fn exact<const N:usize>(raw:&[u8])->Result<[u8;N],&'static str>{raw.try_into().map_err(|_|"owned-body-scope-width")}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]pub(super) enum ScopeFrame<'a>{
    Claim{key:ScopeKey<'a>,scope:BodyScope,predecessor:Id,retired:bool},
    Query{key:ScopeKey<'a>},
}
impl<'a> ScopeFrame<'a>{
    fn key(self)->ScopeKey<'a>{match self{Self::Claim{key,..}|Self::Query{key}=>key}}
    pub(super) fn tag(self)->u8{match self{Self::Claim{..}=>15,Self::Query{..}=>16}}
    pub(super) fn may_be_unsolicited(self)->bool{matches!(self,Self::Claim{..})}
    pub(super) fn width(self)->Result<usize,&'static str>{
        let key=self.key();if !key.valid(){return Err("owned-body-scope-key");}
        if let Self::Claim{scope,..}=self{if !scope.valid(){return Err("owned-body-scope");}}
        Ok(key.width()+if matches!(self,Self::Claim{..}){97}else{0})
    }
    pub(super) fn encode(self,out:&mut Vec<u8>)->Result<(),&'static str>{
        self.width()?;
        self.key().encode(out);
        if let Self::Claim{scope,predecessor,retired,..}=self{
            out.extend_from_slice(&scope.account);out.extend_from_slice(&scope.resource_incarnation);
            out.extend_from_slice(&predecessor);out.push(u8::from(retired));
        }
        Ok(())
    }
}
pub(super) fn decode(tag:u8,raw:&[u8])->Result<ScopeFrame<'_>,&'static str>{
    let (key,rest)=ScopeKey::decode(raw)?;
    match tag{
        15=>{let rest=exact::<97>(rest)?;let scope=BodyScope::decode(&rest[..64])?;
            let predecessor=exact(&rest[64..96])?;
            let retired=match rest[96]{0=>false,1=>true,_=>return Err("owned-body-scope-state")};
            Ok(ScopeFrame::Claim{key,scope,predecessor,retired})},
        16=>{if !rest.is_empty(){return Err("owned-body-scope-width");}Ok(ScopeFrame::Query{key})},
        _=>Err("owned-body-scope-tag"),
    }
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn canonical_scope_key_claim_and_query_borrow_fields(){
        let key=ScopeKey{app:"synthetic.owner",resource:"account-only-v1:mysync-owned-operations-v1:operations"};
        let scope=BodyScope{account:[1;32],resource_incarnation:[2;32]};
        for frame in [ScopeFrame::Claim{key,scope,predecessor:[0;32],retired:false},
                      ScopeFrame::Claim{key,scope,predecessor:[3;32],retired:true},
                      ScopeFrame::Query{key}]{
            let mut bytes=Vec::new();frame.encode(&mut bytes).unwrap();assert_eq!(bytes.len(),frame.width().unwrap());
            let decoded=decode(frame.tag(),&bytes).unwrap();assert_eq!(decoded,frame);
            assert_eq!(decoded.key().app.as_ptr(),bytes[4..].as_ptr());
            bytes.push(0);assert!(decode(frame.tag(),&bytes).is_err());
        }
        assert!(!ScopeFrame::Query{key}.may_be_unsolicited());
        let mut bytes=Vec::new();ScopeFrame::Claim{key,scope,predecessor:[0;32],retired:false}.encode(&mut bytes).unwrap();
        *bytes.last_mut().unwrap()=2;assert!(decode(15,&bytes).is_err());
        bytes[4]=255;assert!(decode(15,&bytes).is_err());
        assert!(ScopeFrame::Query{key:ScopeKey{resource:"ordinary",..key}}.width().is_err());
    }
}
