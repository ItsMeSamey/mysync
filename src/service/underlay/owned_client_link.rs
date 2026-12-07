//! One retained authenticated helper link registration, including late stop replies.
#![forbid(unsafe_code)]

use super::{
    helper_broker::BrokerTransport,
    helper_pump::HelperPump,
    underlay_dns_discovery::{DnsPolicyLease, OwnedLinkRegistration},
    underlay_wire::{AllocatedPolicy, ControlPacket, LeaseBinding},
};
use std::io;
use tokio::task::JoinHandle;

/// Join cancellation leaves the exact task in place. Panic is an unknown result,
/// not proof that a registration or its physical observation never happened.
struct RetainedJob<T> {
    task: Option<JoinHandle<io::Result<T>>>,
    outcome: Option<io::Result<T>>,
    unknown: bool,
}
impl<T> RetainedJob<T> {
    async fn join(&mut self) -> Result<(), &'static str> {
        if let Some(task) = self.task.as_mut() {
            let result = task.await;
            self.task = None;
            match result {
                Ok(outcome) => self.outcome = Some(outcome),
                Err(_) => self.unknown = true,
            }
        }
        if self.unknown {
            Err("Owned link registration outcome is unknown")
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct RequestIdentity {
    binding: LeaseBinding,
    policy: AllocatedPolicy,
    ifindex: u32,
    name: String,
}

#[derive(Default)]
pub(crate) struct OwnedClientLinkOperation {
    identity: Option<RequestIdentity>,
    job: Option<RetainedJob<OwnedLinkRegistration>>,
    registration: Option<OwnedLinkRegistration>,
    pending_reply: bool,
    rejected: bool,
    acceptance: AcceptanceHistory,
}

#[derive(Default)]
struct AcceptanceHistory {
    accepted_ever: bool,
}
impl AcceptanceHistory {
    fn enqueue(&mut self, enqueue: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        // HelperPump encodes then uses synchronous mpsc::try_send: Err proves
        // this frame was not queued. There is no await/cancellation gap between
        // successful queue admission and recording possible later delivery.
        enqueue()?;
        self.accepted_ever = true;
        Ok(())
    }

    fn can_release(&self, helper_dns_closed: bool) -> bool {
        !self.accepted_ever || helper_dns_closed
    }
}

impl OwnedClientLinkOperation {
    /// No await: a task is either retained here or never started. Repeated exact
    /// requests only require another reply, never another discovery mutation.
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &mut self,
        expected_binding: &LeaseBinding,
        expected_policy: Option<AllocatedPolicy>,
        binding: LeaseBinding,
        policy: AllocatedPolicy,
        ifindex: u32,
        name: String,
        lease: DnsPolicyLease,
        allow_registration: bool,
    ) -> Result<(), &'static str> {
        if &binding != expected_binding
            || !binding.is_valid()
            || expected_policy != Some(policy)
            || ifindex == 0
            || name.is_empty()
            || name.len() > 15
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
        {
            return Err("Owned link request does not match the authenticated helper");
        }
        let identity = RequestIdentity {
            binding,
            policy,
            ifindex,
            name,
        };
        if let Some(original) = &self.identity {
            if original != &identity {
                return Err("Owned link request changed its original identity");
            }
            self.pending_reply = true;
            return Ok(());
        }
        self.identity = Some(identity.clone());
        self.pending_reply = true;
        if !allow_registration || !lease.is_current() {
            self.rejected = true;
            return Ok(());
        }
        self.job = Some(RetainedJob {
            task: Some(tokio::spawn(async move {
                lease
                    .register_owned_link(identity.ifindex, &identity.name)
                    .await
            })),
            outcome: None,
            unknown: false,
        });
        Ok(())
    }

    pub fn is_pending(&self) -> bool {
        self.pending_reply
            || self
                .job
                .as_ref()
                .is_some_and(|job| job.task.is_some() || job.unknown)
    }

    pub fn has_ownership(&self) -> bool {
        self.registration.is_some()
            || self.job.as_ref().is_some_and(|job| {
                job.task.is_some() || job.unknown || job.outcome.as_ref().is_some_and(Result::is_ok)
            })
    }

    /// `true` means this invocation's reply/cleanup work is settled. An accepted
    /// registration remains owned until a later cleanup call independently releases
    /// it. Channel enqueue is not a wire-delivery or helper-cleanup receipt.
    /// `helper_dns_closed` must come from the original authenticated broker's
    /// terminal CleanupStatus while the Driver is stopping, never local emptiness.
    pub async fn settle(
        &mut self,
        cleanup: bool,
        helper_dns_closed: bool,
        is_live: impl Fn() -> bool,
        pump: &HelperPump,
    ) -> Result<bool, &'static str> {
        if let Some(job) = self.job.as_mut() {
            job.join().await?;
            // Consume the result without another await; cancellation cannot lose
            // the registration between physical completion and retained ownership.
            if let Some(outcome) = job.outcome.take() {
                match outcome {
                    Ok(registration) => self.registration = Some(registration),
                    // register_owned_link has no fallible/awaiting step after its
                    // exclusion insertion. A returned Err therefore owns no exclusion.
                    Err(_) => self.rejected = true,
                }
            }
        }
        let Some(identity) = &self.identity else {
            return Ok(true);
        };
        let accepted = !cleanup
            && !self.rejected
            && is_live()
            && self
                .registration
                .as_ref()
                .is_some_and(OwnedLinkRegistration::is_current);
        if accepted {
            if self.pending_reply {
                self.acceptance
                    .enqueue(|| {
                        pump.enqueue_control(ControlPacket::OwnedClientLinkAccepted {
                            binding: identity.binding.clone(),
                            policy: identity.policy,
                            ifindex: identity.ifindex,
                            name: identity.name.clone(),
                        })
                    })
                    .map_err(|_| "Could not queue owned link acceptance")?;
                self.pending_reply = false;
            }
            return Ok(true);
        }
        self.rejected = true;
        // An enqueued ACK can be processed after today's empty-DNS observation.
        // Only the original helper's authenticated terminal DNS-close receipt
        // makes release safe after successful ACK queue admission. A never-ACKed request
        // still uses its independently verified empty-DNS release before Rejected.
        if self.registration.is_some() && !self.acceptance.can_release(helper_dns_closed) {
            return Ok(false);
        }
        if let Some(registration) = self.registration.as_mut() {
            match registration.release_after_dns_closed().await {
                Ok(true) => self.registration = None,
                Ok(false) => return Ok(false),
                Err(_) => return Err("Owned link DNS cleanup is unconfirmed"),
            }
        }
        // This follows the actual registration release, including the case where
        // stop arrived during a registration query. Never infer release from EOF.
        if self.pending_reply {
            pump.enqueue_control(ControlPacket::OwnedClientLinkRejected {
                binding: identity.binding.clone(),
                policy: identity.policy,
                ifindex: identity.ifindex,
                name: identity.name.clone(),
            })
            .map_err(|_| "Could not queue owned link rejection")?;
            self.pending_reply = false;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use tokio::sync::oneshot;

    #[test]
    fn full_queue_does_not_claim_acceptance_but_later_failure_keeps_prior_ack() {
        let (queue, mut receive) = tokio::sync::mpsc::channel(1);
        queue.try_send("unrelated control").unwrap();
        let mut history = AcceptanceHistory::default();
        let enqueue = || queue.try_send("Accepted").map_err(io::Error::other);
        assert!(history.enqueue(enqueue).is_err());
        assert!(history.can_release(false)); // Rejected can break the never-ACKed hold.
        assert_eq!(receive.try_recv().unwrap(), "unrelated control");
        assert!(receive.try_recv().is_err()); // Failed admission delivered no ACK.
        history.enqueue(enqueue).unwrap();
        assert!(!history.can_release(false));
        assert!(history.enqueue(enqueue).is_err()); // Full again after the first ACK.
        assert!(!history.can_release(false));
        assert!(history.can_release(true));
        assert_eq!(receive.try_recv().unwrap(), "Accepted");
        assert!(!history.can_release(false)); // Delivery does not prove DNS closure.
    }

    #[tokio::test]
    async fn canceled_join_keeps_task_and_completion_value() {
        let (release, released) = oneshot::channel();
        let mut job = RetainedJob {
            task: Some(tokio::spawn(async move {
                released
                    .await
                    .map_err(|_| io::Error::other("test owner dropped"))?;
                Ok(42u8)
            })),
            outcome: None,
            unknown: false,
        };
        {
            let mut joining = Box::pin(job.join());
            assert!(
                std::future::poll_fn(|context| std::task::Poll::Ready(
                    joining.as_mut().poll(context)
                ))
                .await
                .is_pending()
            );
        }
        assert!(job.task.is_some());
        release.send(()).unwrap();
        job.join().await.unwrap();
        assert!(job.task.is_none());
        assert_eq!(job.outcome.as_ref().unwrap().as_ref().unwrap(), &42);
        job.join().await.unwrap();
        assert_eq!(job.outcome.unwrap().unwrap(), 42);
    }

    #[tokio::test]
    async fn worker_panic_is_retained_as_unknown_not_clean_rejection() {
        let mut job: RetainedJob<()> = RetainedJob {
            task: Some(tokio::spawn(async { panic!("owned test worker failure") })),
            outcome: None,
            unknown: false,
        };
        assert!(job.join().await.is_err());
        assert!(job.unknown);
        assert!(job.outcome.is_none());
        assert!(job.task.is_none());
        assert!(job.join().await.is_err());
    }
}
