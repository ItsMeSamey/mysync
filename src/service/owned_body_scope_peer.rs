//! Pure causal scope reconciliation after negotiated enrolled same-account
//! peer admission and stable reviewed app/resource membership. No direct
//! public constructor or mutation/retirement authority.
use super::{ResourceKey,owned_body_scope::incarnation};
use centeral_sdk::owned_body::{BodyScope,Id};
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct Claim {
    pub scope:BodyScope,
    pub predecessor:Id,
    pub retired:bool,
}
impl Claim{
    pub(super) fn valid(self,account:Id,key:&ResourceKey)->bool{
        self.scope.valid()&&self.scope.account==account
            &&self.scope.resource_incarnation==incarnation(account,key,self.predecessor)
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Decision{
    // A verified new active metadata scope, no body ownership/deletion.
    Register,
    // Exact current metadata duplicate; no new journal/revision/wake.
    Unchanged,
    // Proven old incarnation, not an authorization to revive or retire it.
    Stale,
    // Exact current incarnation request for retirement. Requires original
    // owner-approved retirement and terminal work proof before actual removal.
    NeedRetirementProof,
    // New local replica lacks exact causal predecessor. Account roster/frozen
    // authoritative scope proof required; never arbitrary winner or overwrite.
    NeedBootstrapProof,
    // Distinct live incarnation or contradictory predecessor. Preserve both
    // app-owned histories and current registered metadata for explicit review.
    Conflict,
    Invalid,
}
pub(super) fn reconcile(account:Id,key:&ResourceKey,current:Option<Claim>,incoming:Claim)->Decision{
    use Decision::*;
    if !incoming.valid(account,key)||current.is_some_and(|c|!c.valid(account,key)){return Invalid;}
    let Some(local)=current else{
        return if incoming.retired||incoming.predecessor!=[0;32]{NeedBootstrapProof}else{Register};
    };
    if local==incoming{return Unchanged;}
    let l=local.scope.resource_incarnation;let r=incoming.scope.resource_incarnation;
    if l==r{
        if local.predecessor!=incoming.predecessor{return Conflict;}
        return if local.retired {Stale} else if incoming.retired {NeedRetirementProof}else{Conflict};
    }
    if local.predecessor==r {
        // Delayed old marker may not revive or retire the new incarnation.
        return Stale;
    }
    if local.retired&&!incoming.retired&&incoming.predecessor==l{return Register;}
    // A peer's next incarnation cannot replace a still-live local predecessor
    // or skip previously unseen retirement generations.
    Conflict
}
#[cfg(test)]mod tests{
    use super::*;
    #[test]fn exact_generation_reconcile_never_arbitrarily_replaces_active_scope(){
        use Decision::*;
        let account=[1;32];let key=ResourceKey{app_id:"synthetic.owner".into(),resource_id:"account-only-v1:mysync-owned-operations-v1:operations".into()};
        let unknown=|previous,retired|Claim{scope:BodyScope{account,resource_incarnation:incarnation(account,&key,previous)},predecessor:previous,retired};
        let genesis=unknown([0;32],false);let retired=Claim{retired:true,..genesis};
        let next=unknown(genesis.scope.resource_incarnation,false);let nextret=Claim{retired:true,..next};
        let disjoint=unknown([3;32],false);
        assert_eq!(reconcile(account,&key,None,genesis),Register);
        assert_eq!(reconcile(account,&key,Some(genesis),genesis),Unchanged);
        assert_eq!(reconcile(account,&key,None,next),NeedBootstrapProof);
        assert_eq!(reconcile(account,&key,None,retired),NeedBootstrapProof);
        assert_eq!(reconcile(account,&key,Some(genesis),retired),NeedRetirementProof);
        assert_eq!(reconcile(account,&key,Some(genesis),next),Conflict);
        assert_eq!(reconcile(account,&key,Some(retired),genesis),Stale);
        assert_eq!(reconcile(account,&key,Some(retired),retired),Unchanged);
        assert_eq!(reconcile(account,&key,Some(retired),next),Register);
        assert_eq!(reconcile(account,&key,Some(next),retired),Stale);
        assert_eq!(reconcile(account,&key,Some(next),nextret),NeedRetirementProof);
        assert_eq!(reconcile(account,&key,Some(next),disjoint),Conflict);
        assert_eq!(reconcile(account,&key,Some(next),Claim{scope:BodyScope{account:[9;32],..next.scope},..next}),Invalid);
        assert_eq!(reconcile(account,&key,Some(next),Claim{predecessor:[7;32],..next}),Invalid);
    }
}
