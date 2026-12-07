use tokio::sync::oneshot::{Receiver, error::TryRecvError};

/// A live sender remains authoritative until it publishes. A lost sender may
/// only be recovered from the terminal state of that same retained worker.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn observed_completion<T>(
    receiver: &mut Receiver<T>,
    original_worker: impl FnOnce() -> Option<T>,
) -> Option<T> {
    match receiver.try_recv() {
        Ok(value) => Some(value),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Closed) => original_worker(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[test]
    fn live_worker_blocks_retirement_until_its_actual_report() {
        let (worker, mut receipt) = oneshot::channel();
        assert_eq!(
            observed_completion(&mut receipt, || panic!("worker still live")),
            None
        );
        worker.send(17).unwrap();
        assert_eq!(
            observed_completion(&mut receipt, || panic!("receipt available")),
            Some(17)
        );
    }

    #[test]
    fn lost_completion_retains_debt_until_original_worker_settles() {
        let (worker, mut receipt) = oneshot::channel::<usize>();
        drop(worker);
        assert_eq!(observed_completion(&mut receipt, || None), None);
        assert_eq!(observed_completion(&mut receipt, || Some(19)), Some(19));
    }
}

#[derive(Clone)]
pub(super) struct Attempt<T>(std::sync::Arc<std::sync::OnceLock<T>>);
impl<T> Default for Attempt<T> {
    fn default() -> Self {
        Self(std::sync::Arc::new(std::sync::OnceLock::new()))
    }
}
impl<T: Clone> Attempt<T> {
    pub(super) fn same_attempt(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
    pub(super) fn observed(&self) -> Option<T> {
        self.0.get().cloned()
    }
    pub(super) fn publish(
        &self,
        notification: tokio::sync::oneshot::Sender<T>,
        report: T,
    ) -> Result<(), T> {
        self.0.set(report.clone())?;
        notification.send(report)
    }
}

#[cfg(test)]
mod attempt_tests {
    use super::*;
    #[test]
    fn replacement_cannot_settle_lost_receipt_for_original_attempt() {
        let first = Attempt::default();
        let replacement = Attempt::default();
        assert!(first.same_attempt(&first.clone()));
        assert!(!first.same_attempt(&replacement));
        let (first_writer, mut first_read) = tokio::sync::oneshot::channel::<u32>();
        drop(first_writer);
        let (replacement_writer, replacement_read) = tokio::sync::oneshot::channel();
        drop(replacement_read);
        assert_eq!(replacement.publish(replacement_writer, 12), Err(12));
        assert_eq!(replacement.observed(), Some(12));
        assert_eq!(
            observed_completion(&mut first_read, || first.observed()),
            None
        );
    }
}
