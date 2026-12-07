//! Private Provider adapters; one authenticated HelperBroker owns all channel I/O.
//! Include beside helper_broker/underlay_wire, with protected_dns in the same private module.
//! Requires libudx's root reexports and its close-only UnderlayProtection::retire.
#![forbid(unsafe_code)]

use super::helper_broker::{HelperBroker, ProtectionOperation};
use super::protected_dns::{
    Protection as DnsProtection, ProtectionResult as DnsProtectionResult,
    SocketProtector as DnsSocketProtector,
};
use super::underlay_wire::SocketPurpose;
use libudx::{UnderlayProtection, UnderlayProtectionResult, UnderlayProtector};
use std::{future::Future, io, os::fd::OwnedFd, pin::Pin, sync::Arc, time::Duration};
use tokio::sync::watch;

type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The Driver retains this adapter and broker through actual joined cleanup. A
/// request epoch is only checked against the already-authenticated broker binding;
/// it never authorizes a new helper, account, socket channel or replacement lease.
#[derive(Clone)]
pub(crate) struct BrokerAdapters {
    broker: Arc<HelperBroker>,
    receipt_timeout: Duration,
}

impl BrokerAdapters {
    pub(crate) fn new(broker: Arc<HelperBroker>, receipt_timeout: Duration) -> io::Result<Self> {
        validate_timeout(receipt_timeout)?;
        Ok(Self {
            broker,
            receipt_timeout,
        })
    }

    #[cfg(test)]
    pub(crate) fn epoch(&self) -> u64 {
        self.broker.binding().underlay_epoch
    }
}

impl UnderlayProtector for BrokerAdapters {
    fn protect(&self, socket: OwnedFd, epoch: u64) -> Work<'static, UnderlayProtectionResult> {
        let broker = self.broker.clone();
        let receipt_timeout = self.receipt_timeout;
        Box::pin(async move {
            match begin(
                broker,
                SocketPurpose::ProviderTransport,
                socket,
                epoch,
                receipt_timeout,
            )
            .await
            {
                Attempt::NotDispatched(error) => UnderlayProtectionResult::Failed {
                    error,
                    pending: None,
                },
                Attempt::Owned { owner, result } => {
                    let owner: Box<dyn UnderlayProtection> = Box::new(TransportOwner { owner });
                    match result {
                        Ok(()) => UnderlayProtectionResult::Ready(owner),
                        Err(error) => UnderlayProtectionResult::Failed {
                            error,
                            pending: Some(owner),
                        },
                    }
                }
            }
        })
    }
}

impl DnsSocketProtector for BrokerAdapters {
    fn protect_dns_socket(
        &self,
        socket: OwnedFd,
        epoch: u64,
    ) -> Work<'static, DnsProtectionResult> {
        let broker = self.broker.clone();
        let receipt_timeout = self.receipt_timeout;
        Box::pin(async move {
            match begin(
                broker,
                SocketPurpose::DisposableDns,
                socket,
                epoch,
                receipt_timeout,
            )
            .await
            {
                Attempt::NotDispatched(error) => DnsProtectionResult::Failed {
                    error,
                    pending: None,
                },
                Attempt::Owned { owner, result } => {
                    let owner: Box<dyn DnsProtection> = Box::new(DnsOwner { owner });
                    match result {
                        Ok(()) => DnsProtectionResult::Ready(owner),
                        Err(error) => DnsProtectionResult::Failed {
                            error,
                            pending: Some(owner),
                        },
                    }
                }
            }
        })
    }
}

enum Attempt {
    NotDispatched(io::Error),
    Owned {
        owner: OperationOwner,
        result: io::Result<()>,
    },
}

async fn begin(
    broker: Arc<HelperBroker>,
    purpose: SocketPurpose,
    socket: OwnedFd,
    epoch: u64,
    receipt_timeout: Duration,
) -> Attempt {
    if let Err(error) = validate_epoch(broker.binding().underlay_epoch, epoch) {
        return Attempt::NotDispatched(error);
    }
    let revoked = broker.revoked();
    if *revoked.borrow() || revoked.has_changed().is_err() {
        return Attempt::NotDispatched(failure("helper broker is revoked"));
    }
    // protect retains the exact operation in its ledger BEFORE enqueue. In the
    // broker API an enqueue/dispatch uncertainty returns Ok(operation), already
    // revoked/CleanupPending; Err is reserved for checks before ledger dispatch.
    let operation = match broker.protect(purpose, socket) {
        Ok(operation) => operation,
        Err(error) => return Attempt::NotDispatched(error),
    };
    let owner = OperationOwner {
        broker,
        operation,
        receipt_timeout,
        cleanup: None,
        complete: false,
    };
    // The broker checks SO_MARK on its original same-kernel-socket duplicate.
    // An ACK alone, enqueue success or the submitted metadata is never readiness.
    let result = receipt(receipt_timeout, owner.operation.wait_protected()).await;
    Attempt::Owned { owner, result }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cleanup {
    DnsRetire,
    TransportRetire,
    TransportRelease,
}

/// No additional FD is duplicated here: broker and runtime/resolver already own
/// their exact references. The broker ledger also survives cancelled API waiters;
/// libudx/DNS retain the returned applying future until it resolves to this owner.
struct OperationOwner {
    broker: Arc<HelperBroker>,
    operation: ProtectionOperation,
    receipt_timeout: Duration,
    cleanup: Option<Cleanup>,
    complete: bool,
}

impl OperationOwner {
    fn revoked(&self) -> watch::Receiver<bool> {
        self.broker.revoked()
    }

    async fn finish(&mut self, requested: Cleanup) -> io::Result<bool> {
        let purpose = self.operation.metadata().purpose;
        match (purpose, requested) {
            (SocketPurpose::DisposableDns, Cleanup::DnsRetire)
            | (
                SocketPurpose::ProviderTransport,
                Cleanup::TransportRetire | Cleanup::TransportRelease,
            ) => {}
            _ => {
                return Err(failure(
                    "cleanup purpose differs from the retained descriptor",
                ));
            }
        }
        let selected = select_cleanup(self.cleanup, requested)?;
        self.cleanup = Some(selected);
        if self.complete {
            return Ok(true);
        }
        // Selection is persistent before any enqueue/await. Cancellation, timeout
        // or a queue error cannot change this operation into another cleanup mode.
        // Cleanup deliberately does not reject broker revocation: Stop/loss closes
        // admission, but actual receipt reconciliation must remain possible.
        match selected {
            Cleanup::DnsRetire => {
                receipt(self.receipt_timeout, self.operation.retire_dns()).await?;
            }
            Cleanup::TransportRetire => {
                receipt(self.receipt_timeout, self.operation.retire_transport()).await?;
            }
            Cleanup::TransportRelease => {
                receipt(self.receipt_timeout, self.operation.release_transport()).await?;
            }
        }
        self.complete = true;
        Ok(true)
    }
}

struct TransportOwner {
    owner: OperationOwner,
}
impl UnderlayProtection for TransportOwner {
    fn revoked(&self) -> watch::Receiver<bool> {
        self.owner.revoked()
    }

    fn release(&mut self) -> Work<'_, io::Result<bool>> {
        // The Driver must already have requested Stop and obtained actual route/
        // DNS closure. Broker validates that receipt AND original SO_MARK==0.
        // A prior close-only retirement is resumed, never changed to restoration.
        Box::pin(self.owner.finish(Cleanup::TransportRelease))
    }

    fn retire(&mut self) -> Work<'_, io::Result<bool>> {
        // libudx supplies the retired-Arc ownership proof and joins its monitor.
        // No runtime worker can still use this socket. Broker/helper duplicates
        // close while marked, so outstanding TCP retransmissions keep their mark.
        Box::pin(self.owner.finish(Cleanup::TransportRetire))
    }
}

struct DnsOwner {
    owner: OperationOwner,
}
impl DnsProtection for DnsOwner {
    fn revoked(&self) -> watch::Receiver<bool> {
        self.owner.revoked()
    }

    fn retire(&mut self) -> Work<'_, io::Result<bool>> {
        // ProtectedDns first drops query I/O and its retained duplicate and joins
        // its monitor. This call never restores/clears a disposable DNS mark.
        // Broker drops its duplicate before requesting the helper's marked close.
        Box::pin(self.owner.finish(Cleanup::DnsRetire))
    }
}

fn select_cleanup(previous: Option<Cleanup>, requested: Cleanup) -> io::Result<Cleanup> {
    match previous {
        None => Ok(requested),
        Some(previous) if previous == requested => Ok(previous),
        // A timed-out retired operation remains Ready in libudx. Full policy
        // cleanup invokes release on it; continue its original close-only request
        // so that cleanup can converge without attempting mark restoration.
        Some(Cleanup::TransportRetire) if requested == Cleanup::TransportRelease => {
            Ok(Cleanup::TransportRetire)
        }
        _ => Err(failure("retained descriptor cleanup mode cannot change")),
    }
}

fn validate_epoch(original: u64, requested: u64) -> io::Result<()> {
    if original == 0 || requested != original {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "underlay epoch differs from authenticated broker",
        ))
    } else {
        Ok(())
    }
}

fn validate_timeout(timeout: Duration) -> io::Result<()> {
    if !(Duration::from_secs(1)..=Duration::from_secs(30)).contains(&timeout) {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "helper receipt timeout must be between one and thirty seconds",
        ))
    } else {
        Ok(())
    }
}

async fn receipt<T>(timeout: Duration, wait: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(timeout, wait).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "helper receipt is unresolved; retain exact operation",
        )
    })?
}

fn failure(message: &'static str) -> io::Error {
    io::Error::other(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_release_resumes_existing_close_only_retirement() {
        assert_eq!(
            select_cleanup(Some(Cleanup::TransportRetire), Cleanup::TransportRelease).unwrap(),
            Cleanup::TransportRetire
        );
        assert_eq!(
            select_cleanup(Some(Cleanup::TransportRetire), Cleanup::TransportRetire).unwrap(),
            Cleanup::TransportRetire
        );
    }

    #[test]
    fn restoration_and_dns_cleanup_cannot_switch_modes() {
        assert!(select_cleanup(Some(Cleanup::TransportRelease), Cleanup::TransportRetire).is_err());
        assert!(select_cleanup(Some(Cleanup::DnsRetire), Cleanup::TransportRelease).is_err());
        assert!(select_cleanup(Some(Cleanup::TransportRetire), Cleanup::DnsRetire).is_err());
        assert_eq!(
            select_cleanup(Some(Cleanup::DnsRetire), Cleanup::DnsRetire).unwrap(),
            Cleanup::DnsRetire
        );
    }

    #[test]
    fn only_original_nonzero_epoch_is_accepted() {
        assert!(validate_epoch(7, 7).is_ok());
        assert!(validate_epoch(7, 8).is_err());
        assert!(validate_epoch(0, 0).is_err());
    }

    #[test]
    fn receipt_wait_bounds_are_explicit() {
        assert!(validate_timeout(Duration::ZERO).is_err());
        assert!(validate_timeout(Duration::from_secs(31)).is_err());
        assert!(validate_timeout(Duration::from_secs(1)).is_ok());
        assert!(validate_timeout(Duration::from_secs(30)).is_ok());
    }

    fn require_send<T: Send>(_: T) {}
    fn require_adapter<T: UnderlayProtector + DnsSocketProtector + Send + Sync>() {}
    fn require_transport<T: UnderlayProtection + Send + Sync>() {}
    fn require_dns<T: DnsProtection + Send + Sync>() {}

    #[test]
    fn concrete_adapter_and_owner_types_implement_required_traits() {
        require_adapter::<BrokerAdapters>();
        require_transport::<TransportOwner>();
        require_dns::<DnsOwner>();
    }

    #[allow(dead_code)]
    fn concrete_futures_are_send(
        adapter: &BrokerAdapters,
        transport: &mut TransportOwner,
        dns: &mut DnsOwner,
        first: OwnedFd,
        second: OwnedFd,
    ) {
        require_send(UnderlayProtector::protect(adapter, first, adapter.epoch()));
        require_send(DnsSocketProtector::protect_dns_socket(
            adapter,
            second,
            adapter.epoch(),
        ));
        require_send(transport.release());
        require_send(transport.retire());
        require_send(dns.retire());
    }
}
