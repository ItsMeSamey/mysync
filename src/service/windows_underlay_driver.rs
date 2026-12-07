//! Windows Provider reservation retains only already-approved original resources.
use super::{
    CenteralService, runtime_retirement, vpn_authority::ServiceVpnAuthority,
    windows_underlay_ledger::WindowsUnderlay,
};
use crate::net::original_route::OriginalRoute;
use centeral_sdk::underlay::{LeaseBinding, PrepareUnderlay, WindowsUnderlayProviderIdentity};
use std::sync::Arc;
use tokio::sync::watch;

type Outcome<T> = Result<T, &'static str>;
pub(super) struct WindowsReservation {
    authority: Arc<ServiceVpnAuthority>,
    original: OriginalRoute,
    app: String,
    intent: PrepareUnderlay,
    binding: LeaseBinding,
    dns_io: tokio::sync::RwLock<()>,
    transition: tokio::sync::Mutex<()>,
    native_owner:
        std::sync::Mutex<Option<Arc<crate::net::original_route::OriginalReliableReservation>>>,
    original_protected: std::sync::atomic::AtomicBool,
    retired: watch::Receiver<bool>,
    revoked: watch::Sender<bool>,
}
impl WindowsReservation {
    pub(super) async fn enter_dns(&self) -> Outcome<tokio::sync::RwLockReadGuard<'_, ()>> {
        let guard = self.dns_io.read().await;
        self.check_current()?;
        Ok(guard)
    }
    pub(super) fn protection_current(&self) -> Outcome<()> {
        if !self
            .original_protected
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("original Windows transport protection is unverified");
        }
        self.check_current()
    }
    pub(super) fn matches_binding(&self, binding: &LeaseBinding) -> bool {
        self.binding == *binding
    }
    pub(super) fn loss(&self) -> watch::Receiver<bool> {
        self.revoked.subscribe()
    }
    pub(super) fn original_addresses(
        &self,
    ) -> Outcome<(std::net::SocketAddr, std::net::SocketAddr)> {
        self.check_current()?;
        let observed = self
            .original
            .current()
            .ok_or("original Windows route lost")?;
        Ok((observed.local_addr, observed.remote_addr))
    }
    pub(super) fn revoke(&self) {
        self.original_protected
            .store(false, std::sync::atomic::Ordering::Release);
        self.revoked.send_replace(true);
        if let Some(o) = self
            .native_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            o.revoke()
        }
    }
    pub(super) async fn revalidate(&self) -> Outcome<()> {
        self.authority
            .validate_windows(&self.app, &self.intent)
            .await?;
        self.check_current()
    }
    pub(super) fn check_current(&self) -> Outcome<()> {
        if *self.revoked.borrow()
            || *self.retired.borrow()
            || self.retired.has_changed().is_err()
            || self.original.current().is_none()
        {
            return Err("original Windows VPN reservation retired");
        }
        Ok(())
    }
    /// Enter only after the complete client transition owns its adapter and can
    /// restore routes. Capture cancellation ownership before the first option write.
    pub(super) async fn prepare_original_udp_and_dns(
        &self,
        resolver: Arc<dyn libudx::WindowsBootstrapResolver>,
    ) -> Outcome<()> {
        let _serial = self.transition.lock().await;
        self.revalidate().await?;
        if self
            .native_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err("original UDP preparation already entered");
        }
        let owner = Arc::new(
            self.original
                .reserve_reliable()
                .await
                .map_err(|_| "original UDP owner unavailable")?,
        );
        {
            let mut slot = self.native_owner.lock().unwrap_or_else(|e| e.into_inner());
            if *self.revoked.borrow() {
                return Err("original VPN reservation retired");
            }
            *slot = Some(owner.clone());
        }
        owner
            .prepare()
            .await
            .map_err(|_| "original UDP preparation incomplete")?;
        self.revalidate().await?;
        owner
            .attach_bootstrap_resolver(resolver)
            .await
            .map_err(|_| "original resolver attachment failed")?;
        self.check_current()?;
        self.original_protected
            .store(true, std::sync::atomic::Ordering::Release);
        self.check_current()
    }
    pub(super) async fn release_after_routes(&self) -> Outcome<bool> {
        // Cancel pending exchanges, then wait for their owned DNS sockets to drop.
        self.revoke();
        let _serial = self.transition.lock().await;
        {
            let _drained = self.dns_io.write().await;
        }
        let owner = self
            .native_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(owner) = owner {
            if !owner
                .release_after_routes()
                .await
                .map_err(|_| "original UDP restore unavailable")?
            {
                return Ok(false);
            }
            self.native_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        Ok(true)
    }
}
pub(super) async fn reserve(
    service: &CenteralService,
    app: &str,
    intent: &PrepareUnderlay,
    binding: &LeaseBinding,
) -> Outcome<Arc<WindowsReservation>> {
    let authority = service
        .vpn_authority
        .clone()
        .ok_or("Windows VPN authority unavailable")?;
    let (original, retired) = authority.windows_route(app, intent).await?;
    let reservation = Arc::new(WindowsReservation {
        authority,
        original,
        retired,
        app: app.to_owned(),
        intent: intent.clone(),
        binding: binding.clone(),
        dns_io: tokio::sync::RwLock::new(()),
        transition: tokio::sync::Mutex::new(()),
        native_owner: std::sync::Mutex::new(None),
        original_protected: Default::default(),
        revoked: watch::channel(false).0,
    });
    reservation.revalidate().await?;
    Ok(reservation)
}
pub(super) async fn initialize(
    service: &mut CenteralService,
) -> Result<Option<runtime_retirement::Cleanup>, String> {
    let Some(swarm) = service.network.clone() else {
        return Ok(None);
    };
    let account_id = service.state.lock().await.local_public_key.clone();
    if super::validate_public_key(&account_id).is_err() {
        return Ok(None);
    }
    let Ok(process) = centeral_vpn::windows_helper_attachment::current_process_stamp() else {
        return Ok(None);
    };
    let mut random = [0u8; 32];
    if getrandom::fill(&mut random).is_err() {
        return Ok(None);
    }
    let actor = Arc::new(WindowsUnderlay::new(WindowsUnderlayProviderIdentity {
        provider_instance_id: hex::encode(random),
        provider_generation: 1,
        account_id,
        process,
    }));
    let authority = ServiceVpnAuthority::new(
        service.state.clone(),
        swarm.clone(),
        service.peer_accounts.clone(),
    );
    authority.bind_owner(&actor).map_err(str::to_owned)?;
    service.vpn_authority = Some(authority);
    service.windows_underlay = Some(actor.clone());
    Ok(Some(Arc::new(move || {
        let actor = actor.clone();
        let swarm = swarm.clone();
        Box::pin(async move {
            let result = actor.shutdown().await;
            drop(swarm);
            result
        })
    })))
}
