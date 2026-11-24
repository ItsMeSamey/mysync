//! Retained helper DNS owner, sharing the original mesh host journal and TUN lifecycle.
use super::{
    dns_codec::{NameAnswer, NameTarget},
    dns_server::{Query, Reply, Server},
};
use crate::{
    resolved::{DnsState, mesh::MeshLease},
    route_executor::allocation::mesh::MeshRouteLease,
};
use std::{collections::BTreeMap, sync::Arc};
use tokio::time::{Duration, Instant};
use tun_rs::AsyncDevice;
type Result<T> = std::result::Result<T, String>;
const WAIT: Duration = Duration::from_secs(2);
#[must_use]
pub(crate) struct Owner {
    server: Server,
    lease: Option<MeshLease>,
    device: Option<Arc<AsyncDevice>>,
    pending: BTreeMap<u64, (Instant, Query)>,
    next: u64,
    stopped: bool,
    closed: bool,
    aliases: bool,
}

impl Owner {
    /// Return and publish this owner before any lease creation or asynchronous work.
    pub(crate) fn bind(account: [u8; 32], aliases: bool) -> Result<Self> {
        Ok(Self {
            server: Server::bind(account).map_err(|e| e.to_string())?,
            lease: None,
            device: None,
            pending: BTreeMap::new(),
            next: 0,
            stopped: false,
            closed: false,
            aliases,
        })
    }
    pub(crate) async fn configure(
        &mut self,
        routes: &MeshRouteLease,
        device: Arc<AsyncDevice>,
        account: [u8; 32],
    ) -> Result<()> {
        if self.lease.is_some() || self.device.is_some() || self.stopped {
            return Err("original mesh DNS operation already owned".into());
        }
        self.device = Some(device.clone());
        self.lease = Some(MeshLease::new(device, account, self.server.endpoint())?);
        let lease = self.lease.as_mut().unwrap();
        lease.prepare().await.map_err(|e| e.reason)?;
        routes
            .record_dns("mesh-dns-intent", lease.journal())
            .await?;
        lease.start()?;
        let result = lease.wait().await.map_err(|e| e.reason);
        let recorded = routes.record_dns("mesh-dns-result", lease.journal()).await;
        result.and(recorded)
    }
    pub(crate) async fn next(&mut self) -> Option<Query> {
        self.server.next().await
    }
    pub(crate) fn admit(&mut self, query: Query) -> Result<Option<(u64, NameTarget)>> {
        self.pending
            .retain(|_, (until, query)| *until > Instant::now() && !query.answer.is_closed());
        if self.stopped || self.pending.len() >= 16 {
            let _ = query.answer.send(Reply::new(NameAnswer::Unavailable, None));
            return Ok(None);
        }
        if !self.aliases && matches!(query.target, NameTarget::Alias(_)) {
            let _ = query.answer.send(Reply::new(NameAnswer::NotFound, None));
            return Ok(None);
        }
        self.next = self
            .next
            .checked_add(1)
            .ok_or("mesh DNS query sequence exhausted")?;
        let target = query.target.clone();
        self.pending
            .insert(self.next, (Instant::now() + WAIT, query));
        Ok(Some((self.next, target)))
    }
    pub(crate) fn queried(&self, id: u64) -> Option<&NameTarget> {
        self.pending
            .get(&id)
            .filter(|(deadline, query)| {
                !self.stopped && *deadline > Instant::now() && !query.answer.is_closed()
            })
            .map(|(_, query)| &query.target)
    }
    pub(crate) fn complete(&mut self, id: u64, answer: Reply) {
        if let Some((until, query)) = self.pending.remove(&id) {
            let answer = if self.stopped || until <= Instant::now() {
                Reply::new(NameAnswer::Unavailable, None)
            } else {
                answer
            };
            let _ = query.answer.send(answer);
        }
    }
    pub(crate) fn retire_device(&mut self, device: [u8; 32]) {
        let ids: Vec<_> = self
            .pending
            .iter()
            // An unresolved alias has no trusted selected device yet. Any peer
            // retirement invalidates it rather than retaining a possibly stale choice.
            .filter(|(_, (_, q))| match &q.target {
                NameTarget::Device(queried) => *queried == device,
                NameTarget::Alias(_) => true,
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.complete(id, Reply::new(NameAnswer::Unavailable, None));
        }
    }
    pub(crate) fn stop(&mut self) {
        self.stopped = true;
        self.server.refuse();
        for (_, (_, query)) in std::mem::take(&mut self.pending) {
            let _ = query.answer.send(Reply::new(NameAnswer::Unavailable, None));
        }
    }
    pub(crate) async fn validate(&self) -> Result<()> {
        if self.stopped {
            return Err("mesh DNS stopped".into());
        }
        self.lease
            .as_ref()
            .ok_or("mesh DNS lease absent")?
            .validate()
            .await
    }
    pub(crate) async fn close(&mut self, routes: &MeshRouteLease) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.stop();
        if let Some(lease) = self.lease.as_mut() {
            if lease.pending() {
                let _ = lease.wait().await;
            }
            if !lease.closed() {
                if *lease.state() == DnsState::Ambiguous {
                    return Err(
                        "original mesh DNS outcome unknown; lease and sockets retained".into(),
                    );
                }
                routes
                    .record_dns("mesh-dns-restore-intent", lease.journal())
                    .await?;
                lease.start_revert()?;
                let result = lease.wait().await.map_err(|e| e.reason);
                let recorded = routes
                    .record_dns("mesh-dns-restore-result", lease.journal())
                    .await;
                result.and(recorded)?;
            }
        }
        // Restore confirmed; now stop/join the exact IO worker before sockets are released.
        self.server.join().await?;
        routes
            .record_dns(
                "mesh-dns-closed",
                serde_json::json!({"endpoint":self.server.endpoint().to_string()}),
            )
            .await?;
        self.lease.take();
        self.device.take();
        self.closed = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn aliases_require_opt_in_and_retirement_settles_only_original_pending_queries() {
        let mut owner = Owner::bind([1; 32], false).expect("owned loopback DNS fixture");
        let exercise = tokio::time::timeout(Duration::from_secs(5), async {
            fn require(ok: bool, reason: &str) -> Result<()> {
                if ok { Ok(()) } else { Err(reason.into()) }
            }
            let (send, receive) = oneshot::channel();
            require(
                owner
                    .admit(Query {
                        target: NameTarget::Alias("laptop".into()),
                        answer: send,
                    })?
                    .is_none(),
                "unrequested alias escaped",
            )?;
            require(
                receive.await.map_err(|_| "alias reply missing")?.checked() == NameAnswer::NotFound,
                "unrequested alias reply",
            )?;
            require(owner.pending.is_empty(), "unrequested alias retained")?;

            owner.aliases = true;
            let (send, alias) = oneshot::channel();
            let (alias_id, target) = owner
                .admit(Query {
                    target: NameTarget::Alias("laptop".into()),
                    answer: send,
                })?
                .ok_or("alias admission missing")?;
            require(
                target == NameTarget::Alias("laptop".into()),
                "wrong admitted alias",
            )?;
            let (send, canonical) = oneshot::channel();
            let (device_id, _) = owner
                .admit(Query {
                    target: NameTarget::Device([2; 32]),
                    answer: send,
                })?
                .ok_or("canonical admission missing")?;
            owner.retire_device([3; 32]);
            require(
                owner.queried(alias_id).is_none(),
                "retired alias still queryable",
            )?;
            require(
                alias
                    .await
                    .map_err(|_| "retired alias reply missing")?
                    .checked()
                    == NameAnswer::Unavailable,
                "retired alias remained available",
            )?;
            require(
                owner.queried(device_id) == Some(&NameTarget::Device([2; 32])),
                "unrelated canonical query retired",
            )?;
            // A late alias response cannot complete an unrelated canonical query.
            owner.complete(alias_id, Reply::new(NameAnswer::NotFound, None));
            require(
                owner.queried(device_id).is_some(),
                "late alias reply consumed another query",
            )?;
            owner.stop();
            require(
                canonical
                    .await
                    .map_err(|_| "stopped canonical reply missing")?
                    .checked()
                    == NameAnswer::Unavailable,
                "stopped canonical query available",
            )?;
            require(owner.pending.is_empty(), "Stop retained pending query")?;
            let (send, late) = oneshot::channel();
            require(
                owner
                    .admit(Query {
                        target: NameTarget::Alias("laptop".into()),
                        answer: send,
                    })?
                    .is_none(),
                "query admitted after Stop",
            )?;
            require(
                late.await.map_err(|_| "late refusal missing")?.checked()
                    == NameAnswer::Unavailable,
                "query not refused after Stop",
            )?;
            Ok::<(), String>(())
        })
        .await;
        // No native lease was configured. Retain the exact loopback owner on a
        // failed join, just as the existing DNS server fixture does.
        let closed = tokio::time::timeout(Duration::from_secs(5), owner.server.join()).await;
        if !matches!(closed, Ok(Ok(()))) {
            std::mem::forget(owner);
            panic!("original alias DNS owner unresolved: {closed:?}; exercise: {exercise:?}");
        }
        assert!(
            matches!(exercise, Ok(Ok(()))),
            "alias DNS exercise failed: {exercise:?}"
        );
    }
}
