// SPDX-License-Identifier: GPL-3.0-only
//! One bounded volatile lane per reviewed operation. A record is retained
//! until the recipient confirms its cache transaction.
const LIMIT: usize = 65536;
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Stage {
    Opening,
    Pending,
    Ready,
}
#[derive(Clone)]
pub(super) struct Lane {
    pub(super) stage: Stage,
    pub(super) committed: u64,
    pub(super) pending: Option<Vec<u8>>,
}
impl Lane {
    pub(super) fn new(initiator: bool) -> Self {
        Self {
            stage: if initiator {
                Stage::Opening
            } else {
                Stage::Pending
            },
            committed: 0,
            pending: None,
        }
    }
    pub(super) fn accept(&mut self, local: bool) -> Result<(), ()> {
        match (self.stage, local) {
            (Stage::Opening, false) | (Stage::Pending, true) => {
                self.stage = Stage::Ready;
                Ok(())
            }
            _ => Err(()),
        }
    }
    pub(super) fn record(&mut self, sequence: u64, bytes: &[u8], local: bool) -> Result<(), ()> {
        if self.stage != Stage::Ready
            || self.committed.checked_add(1) != Some(sequence)
            || bytes.is_empty()
            || bytes.len() > LIMIT
        {
            return Err(());
        }
        match self.pending.as_deref() {
            None => {
                self.pending = Some(bytes.to_vec());
                Ok(())
            }
            Some(saved) if !local && saved == bytes => Ok(()),
            Some(_) => Err(()),
        }
    }
    pub(super) fn acknowledge(&mut self, sequence: u64) -> Result<(), ()> {
        if self.stage != Stage::Ready
            || self.committed.checked_add(1) != Some(sequence)
            || self.pending.is_none()
        {
            return Err(());
        }
        self.committed = sequence;
        self.pending = None;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_decisions_required() {
        for initiator in [false, true] {
            let mut lane = Lane::new(initiator);
            assert!(lane.record(1, b"x", false).is_err());
            assert!(lane.accept(initiator).is_err());
            lane.accept(!initiator).unwrap();
            assert!(lane.accept(!initiator).is_err());
            assert!(lane.acknowledge(1).is_err());
        }
    }
    #[test]
    fn ack_is_ordered_and_exact() {
        let mut lane = Lane::new(true);
        lane.accept(false).unwrap();
        for seq in [0, 2, u64::MAX] {
            assert!(lane.record(seq, b"x", false).is_err());
        }
        assert!(lane.record(1, &[], false).is_err());
        assert!(lane.record(1, &vec![0; LIMIT + 1], false).is_err());
        lane.record(1, b"first", true).unwrap();
        assert!(lane.record(1, b"first", true).is_err());
        assert!(lane.record(1, b"different", true).is_err());
        assert_eq!(lane.pending.as_deref(), Some(b"first".as_slice()));
        lane.record(1, b"first", false).unwrap();
        assert!(lane.record(1, b"different", false).is_err());
        assert!(lane.record(2, b"second", false).is_err());
        assert!(lane.acknowledge(2).is_err());
        lane.acknowledge(1).unwrap();
        assert!(lane.acknowledge(1).is_err());
        assert!(lane.record(1, b"first", false).is_err());
        lane.record(2, b"second", false).unwrap();
        lane.acknowledge(2).unwrap();
        lane.committed = u64::MAX;
        assert!(lane.record(0, b"wrap", false).is_err());
    }
}
