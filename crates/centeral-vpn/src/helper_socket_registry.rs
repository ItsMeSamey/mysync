//! Private helper-side ownership ledger for one authenticated client lease.
//! The enclosing dispatcher must validate caller/lease/epoch before every call.
//! This module grants no authority and creates no listeners or routing policy.
#![forbid(unsafe_code)]

use crate::socket_mark::{MarkRestoration, TransportSocketMark};
use std::{collections::BTreeMap, io, os::fd::OwnedFd};

const MAX_OPERATIONS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Purpose {
    ProviderTransport,
    /// All references belong to the dedicated resolver. The caller must close
    /// its I/O and retained duplicate before requesting retirement.
    DisposableDns,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Receipt {
    Assigned,
    Failed {
        message: String,
        cleanup_pending: bool,
    },
    Restored(MarkRestoration),
    /// Assignment rejected before any mutation owner existed. This does not
    /// claim that an observed foreign or pre-existing mark was zero/restored.
    NoOwnedMutation,
    Retired,
}

struct Entry {
    identity: (u64, u64),
    purpose: Purpose,
    mark: Option<TransportSocketMark>,
    receipt: Receipt,
}

/// Retain this registry through channel loss and partial cleanup. A successful
/// response can be lost: a repeated sequence reconciles its exact original FD.
/// No ledger entry is evicted within a lease; exhaustion requires ordinary stop.
#[must_use = "retain until all exact socket owners are reconciled"]
pub struct SocketRegistry {
    uid: u32,
    mark: u32,
    next: u64,
    entries: BTreeMap<u64, Entry>,
}

impl SocketRegistry {
    /// Called only after the outer helper has authenticated its client lease.
    /// Numeric UID and mark are configuration, not evidence of authorization.
    pub(crate) fn new(uid: u32, mark: u32) -> io::Result<Self> {
        if uid == 0 || mark == 0 {
            return Err(invalid("Invalid socket registry configuration"));
        }
        Ok(Self {
            uid,
            mark,
            next: 1,
            entries: BTreeMap::new(),
        })
    }

    pub fn assign(
        &mut self,
        sequence: u64,
        purpose: Purpose,
        socket: OwnedFd,
    ) -> io::Result<Receipt> {
        let stat = rustix::fs::fstat(&socket)?;
        let identity = (stat.st_dev, stat.st_ino);
        if stat.st_uid != self.uid {
            return Err(invalid("Socket owner does not match authenticated lease"));
        }
        if let Some(entry) = self.entries.get(&sequence) {
            if entry.identity != identity || entry.purpose != purpose {
                return Err(invalid("Socket operation identity changed"));
            }
            // Drop this newly transferred duplicate; preserve the original owner.
            return Ok(entry.receipt.clone());
        }
        if sequence != self.next || self.entries.len() >= MAX_OPERATIONS {
            return Err(invalid(
                "Socket operation is out of order or ledger is full",
            ));
        }
        if self
            .entries
            .values()
            .any(|entry| entry.identity == identity)
        {
            return Err(invalid("Socket already belongs to this lease"));
        }
        let next = self
            .next
            .checked_add(1)
            .ok_or_else(|| invalid("Socket sequence exhausted"))?;
        let (mark, receipt) = match TransportSocketMark::assign(socket, self.uid, self.mark) {
            Ok(owner) => (Some(owner), Receipt::Assigned),
            Err(failure) => {
                let receipt = Receipt::Failed {
                    message: failure.error.to_string(),
                    cleanup_pending: failure.pending.is_some(),
                };
                (failure.pending, receipt)
            }
        };
        self.entries.insert(
            sequence,
            Entry {
                identity,
                purpose,
                mark,
                receipt: receipt.clone(),
            },
        );
        self.next = next;
        Ok(receipt)
    }

    pub fn status(&self, sequence: u64) -> io::Result<Receipt> {
        Ok(self.entry(sequence)?.receipt.clone())
    }

    pub fn verify(&self, sequence: u64) -> io::Result<()> {
        let entry = self.entry(sequence)?;
        if entry.receipt != Receipt::Assigned {
            return Err(invalid("Socket operation is not active"));
        }
        entry
            .mark
            .as_ref()
            .ok_or_else(|| invalid("Socket owner is absent"))?
            .verify_current()
    }

    /// The enclosing authority must prove its owned route policy is removed
    /// before allowing this operation. Errors retain the original mark owner.
    pub fn restore_transport(&mut self, sequence: u64) -> io::Result<Receipt> {
        let entry = self.entry_mut(sequence)?;
        if entry.purpose != Purpose::ProviderTransport {
            return Err(invalid("Disposable DNS sockets must never be unmarked"));
        }
        if matches!(
            entry.receipt,
            Receipt::Restored(_) | Receipt::NoOwnedMutation | Receipt::Retired
        ) {
            return Ok(entry.receipt.clone());
        }
        let restoration = match &mut entry.mark {
            Some(owner) => owner.restore()?,
            None => {
                entry.receipt = Receipt::NoOwnedMutation;
                return Ok(entry.receipt.clone());
            }
        };
        entry.mark.take();
        entry.receipt = Receipt::Restored(restoration);
        Ok(entry.receipt.clone())
    }

    /// The resolver first closes every local socket reference and has no I/O in
    /// flight. Dropping the helper's last duplicate leaves queued TCP traffic
    /// marked through kernel close; it must NOT reset the socket mark first.
    pub fn retire_dns(&mut self, sequence: u64) -> io::Result<Receipt> {
        let entry = self.entry_mut(sequence)?;
        if entry.purpose != Purpose::DisposableDns {
            return Err(invalid(
                "Shared Provider sockets require route removal and restoration",
            ));
        }
        if entry.receipt == Receipt::Retired {
            return Ok(Receipt::Retired);
        }
        entry.mark.take();
        entry.receipt = Receipt::Retired;
        Ok(Receipt::Retired)
    }

    /// Called only after the authenticated Provider runtime certifies that the
    /// actual socket Arc has no remaining I/O owners (including SocketSender),
    /// and the broker has closed every local readback/transfer duplicate. This
    /// is different from restoring a live socket after removing VPN routes.
    /// The exact helper-owned final duplicate closes with its mark unchanged.
    pub fn retire_transport(&mut self, sequence: u64) -> io::Result<Receipt> {
        let entry = self.entry_mut(sequence)?;
        if entry.purpose != Purpose::ProviderTransport {
            return Err(invalid(
                "DNS retirement requires its dedicated resolver closure contract",
            ));
        }
        if matches!(
            entry.receipt,
            Receipt::Restored(_) | Receipt::NoOwnedMutation
        ) {
            return Ok(entry.receipt.clone());
        }
        if entry.receipt == Receipt::Retired {
            return Ok(Receipt::Retired);
        }
        entry.mark.take();
        entry.receipt = Receipt::Retired;
        Ok(Receipt::Retired)
    }

    pub fn is_quiescent(&self) -> bool {
        self.entries.values().all(|entry| entry.mark.is_none())
    }

    fn entry(&self, sequence: u64) -> io::Result<&Entry> {
        self.entries
            .get(&sequence)
            .ok_or_else(|| invalid("Unknown socket operation"))
    }
    fn entry_mut(&mut self, sequence: u64) -> io::Result<&mut Entry> {
        self.entries
            .get_mut(&sequence)
            .ok_or_else(|| invalid("Unknown socket operation"))
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed_before_mutation(purpose: Purpose) -> SocketRegistry {
        let mut registry = SocketRegistry::new(1000, 71).unwrap();
        registry.entries.insert(
            1,
            Entry {
                identity: (1, 2),
                purpose,
                mark: None,
                receipt: Receipt::Failed {
                    message: "Existing nonzero mark".into(),
                    cleanup_pending: false,
                },
            },
        );
        registry
    }

    #[test]
    fn rejected_assignment_does_not_claim_foreign_mark_restoration() {
        let mut registry = failed_before_mutation(Purpose::ProviderTransport);
        assert_eq!(
            registry.restore_transport(1).unwrap(),
            Receipt::NoOwnedMutation
        );
        assert_eq!(
            registry.restore_transport(1).unwrap(),
            Receipt::NoOwnedMutation
        );
        assert!(registry.verify(1).is_err());
    }

    #[test]
    fn dns_retirement_cannot_call_shared_transport_unmark() {
        let mut registry = failed_before_mutation(Purpose::DisposableDns);
        assert!(registry.restore_transport(1).is_err());
        assert_eq!(registry.retire_dns(1).unwrap(), Receipt::Retired);
        assert_eq!(registry.retire_dns(1).unwrap(), Receipt::Retired);
    }

    #[test]
    fn shared_transport_cannot_use_disposable_close_receipt() {
        let mut registry = failed_before_mutation(Purpose::ProviderTransport);
        assert!(registry.retire_dns(1).is_err());
        assert!(matches!(
            registry.status(1).unwrap(),
            Receipt::Failed { .. }
        ));
    }
}
