//! Privileged helper primitive for an explicitly handed-off transport socket.
//! This is not a Provider coverage proof and must not enable routes by itself.
#![forbid(unsafe_code)]

use socket2::{Domain, Protocol, SockRef, Type};
use std::io;
use std::os::fd::OwnedFd;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MarkRestoration {
    Restored,
    AlreadyOriginal,
    /// A later owner changed the mark. Preserve that change and report it in the lease receipt.
    ReplacedByAnotherOwner {
        observed: u32,
    },
}

#[derive(Debug)]
#[must_use = "a failed mark operation can still own a changed socket; retain and restore it"]
pub struct MarkFailure {
    pub error: io::Error,
    pub pending: Option<TransportSocketMark>,
}

#[derive(Debug)]
#[must_use = "retain the exact socket until routing is closed and its mark is reconciled"]
pub struct TransportSocketMark {
    socket: OwnedFd,
    original: u32,
    assigned: u32,
    restoration_receipt: Option<MarkRestoration>,
    device: u64,
    inode: u64,
}

impl TransportSocketMark {
    /// Called only by the already-authorized helper after authenticated SCM_RIGHTS admission.
    /// The caller must separately establish that this is an exclusively owned Provider transport
    /// socket and that every current/future Provider socket participates in the same lifecycle.
    /// Existing nonzero marks are rejected rather than borrowing another route policy.
    pub fn assign(socket: OwnedFd, expected_uid: u32, assigned: u32) -> Result<Self, MarkFailure> {
        let validate = || -> io::Result<(u64, u64, u32)> {
            if expected_uid == 0 || assigned == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid transport mark lease",
                ));
            }
            let stat = rustix::fs::fstat(&socket)?;
            if stat.st_uid != expected_uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Transport socket owner mismatch",
                ));
            }
            let sock = SockRef::from(&socket);
            let domain = sock.domain()?;
            let kind = sock.r#type()?;
            let protocol = sock.protocol()?;
            if !matches!(domain, Domain::IPV4 | Domain::IPV6)
                || !((kind == Type::DGRAM && protocol == Some(Protocol::UDP))
                    || (kind == Type::STREAM && protocol == Some(Protocol::TCP)))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Only owned IP transport sockets can be excluded",
                ));
            }
            let original = sock.mark()?;
            if original != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Transport socket already has a routing mark",
                ));
            }
            Ok((stat.st_dev, stat.st_ino, original))
        };
        let (device, inode, original) = validate().map_err(|error| MarkFailure {
            error,
            pending: None,
        })?;
        let lease = Self {
            socket,
            original,
            assigned,
            restoration_receipt: None,
            device,
            inode,
        };
        // Retain ownership even if the setter or readback fails; do not infer no mutation from an
        // error after dispatch, and never replay it against a newly received descriptor.
        if let Err(error) = SockRef::from(&lease.socket).set_mark(assigned) {
            return Err(MarkFailure {
                error,
                pending: Some(lease),
            });
        }
        match SockRef::from(&lease.socket).mark() {
            Ok(mark) if mark == assigned => Ok(lease),
            Ok(_) => Err(MarkFailure {
                error: io::Error::other("Transport mark changed during admission"),
                pending: Some(lease),
            }),
            Err(error) => Err(MarkFailure {
                error,
                pending: Some(lease),
            }),
        }
    }

    pub fn socket_identity(&self) -> (u64, u64) {
        (self.device, self.inode)
    }

    /// This checks one socket only. It does not establish full transport coverage or route safety.
    pub fn verify_current(&self) -> io::Result<()> {
        if self.restoration_receipt.is_some()
            || SockRef::from(&self.socket).mark()? != self.assigned
        {
            return Err(io::Error::other(
                "Owned transport exclusion is no longer active",
            ));
        }
        Ok(())
    }

    /// Invoke only after the owned VPN routing policy is removed. No foreign mark is overwritten.
    /// Any error retains this exact FD and owner for another ordinary reconciliation attempt.
    pub fn restore(&mut self) -> io::Result<MarkRestoration> {
        if let Some(receipt) = self.restoration_receipt {
            return Ok(receipt);
        }
        let sock = SockRef::from(&self.socket);
        let observed = sock.mark()?;
        let decision = restoration(observed, self.original, self.assigned);
        match decision {
            MarkRestoration::Restored => {
                sock.set_mark(self.original)?;
                let current = sock.mark()?;
                if current != self.original {
                    return Err(io::Error::other(
                        "Transport mark restoration readback changed",
                    ));
                }
            }
            MarkRestoration::AlreadyOriginal | MarkRestoration::ReplacedByAnotherOwner { .. } => {}
        }
        self.restoration_receipt = Some(decision);
        Ok(decision)
    }

    pub fn is_restored(&self) -> bool {
        self.restoration_receipt.is_some()
    }
}

fn restoration(observed: u32, original: u32, assigned: u32) -> MarkRestoration {
    if observed == original {
        MarkRestoration::AlreadyOriginal
    } else if observed == assigned {
        MarkRestoration::Restored
    } else {
        MarkRestoration::ReplacedByAnotherOwner { observed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restoration_preserves_later_owner_policy() {
        assert_eq!(
            restoration(9, 0, 7),
            MarkRestoration::ReplacedByAnotherOwner { observed: 9 }
        );
        assert_eq!(restoration(0, 0, 7), MarkRestoration::AlreadyOriginal);
        assert_eq!(restoration(7, 0, 7), MarkRestoration::Restored);
    }
}
