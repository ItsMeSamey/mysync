//! Private adapter for the Provider's protected bootstrap DNS resolver.
//! This never enters the UDX publication gate or calls an OS resolver.
#![forbid(unsafe_code)]

use super::{
    dns_policy::DnsRoutingPolicy,
    protected_dns::{DnsStop, ProtectedDns, SocketProtector},
};
use libudx::{UnderlayProtection, UnderlayProtectionResult, UnderlayResolver};
use std::{future::Future, io, net::SocketAddr, pin::Pin, sync::Arc};
use tokio::sync::{Mutex, watch};

type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

struct Shared {
    resolver: Mutex<ProtectedDns>,
    stop: DnsStop,
    revoked: watch::Receiver<bool>,
}

/// The Provider supplies its authenticated helper-backed socket protector and
/// immutable discovered DNS policy and its revocation receiver. Construction performs no I/O.
#[derive(Clone)]
pub struct ProtectedResolverAdapter {
    shared: Arc<Shared>,
}

impl ProtectedResolverAdapter {
    /// Synchronous admission revocation; no socket release is claimed here.
    pub fn stop(&self) {
        self.shared.stop.stop();
    }

    /// Close disposable resolver sockets while still protected, and join its
    /// retained DNS-policy monitor before reporting a closed resolver.
    pub async fn shutdown(&self) -> io::Result<bool> {
        self.shared.stop.stop();
        self.shared.resolver.lock().await.shutdown().await
    }

    pub fn new(
        policy: DnsRoutingPolicy,
        protector: Arc<dyn SocketProtector>,
        policy_revoked: watch::Receiver<bool>,
    ) -> io::Result<Self> {
        let resolver = ProtectedDns::with_policy(policy, protector, policy_revoked)?;
        let stop = resolver.stop_handle();
        let revoked = resolver.revoked();
        Ok(Self {
            shared: Arc::new(Shared {
                resolver: Mutex::new(resolver),
                stop,
                revoked,
            }),
        })
    }
}

struct ResolverLifetime {
    shared: Arc<Shared>,
}

impl UnderlayProtection for ResolverLifetime {
    fn revoked(&self) -> watch::Receiver<bool> {
        self.shared.revoked.clone()
    }

    fn release(&mut self) -> Work<'_, io::Result<bool>> {
        // Wake an active DNS exchange before waiting for its serial owner. The
        // resolver retains any dispatched helper future through cancellation.
        self.shared.stop.stop();
        let shared = self.shared.clone();
        Box::pin(async move { shared.resolver.lock().await.shutdown().await })
    }
}

impl UnderlayResolver for ProtectedResolverAdapter {
    fn prepare(&self, epoch: u64) -> Work<'static, UnderlayProtectionResult> {
        let shared = self.shared.clone();
        Box::pin(async move {
            let result = shared.resolver.lock().await.prepare(epoch).await;
            let owner = Box::new(ResolverLifetime { shared });
            match result {
                Ok(()) => UnderlayProtectionResult::Ready(owner),
                // Even a failed preparation can own an entered helper operation.
                // The original runtime manager retains this exact shared owner.
                Err(error) => UnderlayProtectionResult::Failed {
                    error,
                    pending: Some(owner),
                },
            }
        })
    }

    fn resolve(
        &self,
        host: String,
        port: u16,
        epoch: u64,
    ) -> Work<'static, io::Result<Vec<SocketAddr>>> {
        let shared = self.shared.clone();
        Box::pin(async move {
            shared
                .resolver
                .lock()
                .await
                .resolve(&host, port, epoch)
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Compile witnesses cover the actual trait futures, including a held Tokio
    // mutex guard through protected socket preparation and cleanup.
    fn require_send<T: Send>(_: T) {}
    #[allow(dead_code)]
    fn resolver_trait_futures_are_send(
        adapter: &ProtectedResolverAdapter,
        owner: &mut ResolverLifetime,
    ) {
        require_send(adapter.prepare(7));
        require_send(adapter.resolve("bootstrap.example".into(), 49737, 7));
        require_send(owner.release());
    }
}
