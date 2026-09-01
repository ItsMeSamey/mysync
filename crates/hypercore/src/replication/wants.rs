//! Local Hypercore want subscriptions.
//!
//! Hypercore's want protocol batches block-interest by aligned bit ranges. The
//! default mode uses the historical 2,097,152-bit batches; the `SMALL_WANTS`
//! feature flag switches new local want sets to 4,096-bit batches.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::messages::WireWant;

/// Public feature bit accepted by [`enable`], matching Hypercore JS `SMALL_WANTS`.
pub const SMALL_WANTS: u32 = 1;

static SMALL_WANTS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable Hypercore process-global feature flags for subsequently created want trackers.
///
/// Pinned Hypercore 11.35.2 currently defines only [`SMALL_WANTS`]. Passing a
/// value without that bit restores the historical compatibility batch width.
pub fn enable(flag: u32) {
    SMALL_WANTS_ENABLED.store(flag & SMALL_WANTS != 0, Ordering::Release);
}

pub(crate) fn default_small_wants() -> bool {
    SMALL_WANTS_ENABLED.load(Ordering::Acquire)
}

const COMPAT_BATCH_BITS: u64 = 65_536 * 4 * 8;
const SMALL_BATCH_BITS: u64 = 128 * 4 * 8;
const MAX_LOCAL_WANTS: usize = 512;

/// Wire-level subscription changes produced by a local want operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WantDelta {
    /// New range that should be advertised to the remote peer.
    pub want: Option<WireWant>,
    /// Previously retained range that should be withdrawn from the remote peer.
    pub unwant: Option<WireWant>,
}

#[derive(Debug, Clone)]
struct LocalWant {
    handles: HashSet<u64>,
}

#[derive(Debug, Clone)]
struct LocalAnyWant {
    start: u64,
    length: u64,
    handles: HashSet<u64>,
}

/// Per-peer local want subscriptions, equivalent to Hypercore JS `LocalWants`.
#[derive(Debug, Clone)]
pub struct LocalWants {
    batch_bits: u64,
    destroyed: bool,
    wants: HashMap<u64, LocalWant>,
    free: VecDeque<u64>,
    any: Vec<LocalAnyWant>,
}

impl LocalWants {
    /// Construct a local want set. `small_wants` corresponds to Hypercore's
    /// `SMALL_WANTS` feature flag.
    pub fn new(small_wants: bool) -> Self {
        Self {
            batch_bits: if small_wants {
                SMALL_BATCH_BITS
            } else {
                COMPAT_BATCH_BITS
            },
            destroyed: false,
            wants: HashMap::new(),
            free: VecDeque::new(),
            any: Vec::new(),
        }
    }

    /// The aligned batch width, in blocks/bits, used for this peer.
    pub const fn batch_bits(&self) -> u64 {
        self.batch_bits
    }

    /// Subscribe `handle` to the batch containing `index`.
    pub fn add(&mut self, index: u64, handle: u64) -> WantDelta {
        self.add_batch(index / self.batch_bits, handle)
    }

    /// Subscribe to an aligned batch number.
    pub fn add_batch(&mut self, batch: u64, handle: u64) -> WantDelta {
        if self.destroyed {
            return WantDelta::default();
        }

        if let Some(want) = self.wants.get_mut(&batch) {
            want.handles.insert(handle);
            return WantDelta::default();
        }

        if let Some(index) = self.free.iter().position(|&free| free == batch) {
            self.free.remove(index);
            self.wants.insert(
                batch,
                LocalWant {
                    handles: HashSet::from([handle]),
                },
            );
            return WantDelta::default();
        }

        let unwant = if self.wants.len() + self.free.len() == MAX_LOCAL_WANTS {
            if self.free.is_empty() {
                return WantDelta::default();
            }
            self.take_free_unwant()
        } else {
            None
        };

        self.wants.insert(
            batch,
            LocalWant {
                handles: HashSet::from([handle]),
            },
        );
        WantDelta {
            want: Some(WireWant {
                start: batch.saturating_mul(self.batch_bits),
                length: self.batch_bits,
                any: false,
            }),
            unwant,
        }
    }

    /// Remove `handle` from the batch containing `index`. Returns true when JS
    /// would immediately ask the caller to update the peer after freeing a
    /// batch while at the 512-batch cap.
    pub fn remove(&mut self, index: u64, handle: u64) -> bool {
        self.remove_batch(index / self.batch_bits, handle)
    }

    /// Remove `handle` from one aligned batch.
    pub fn remove_batch(&mut self, batch: u64, handle: u64) -> bool {
        if self.destroyed {
            return false;
        }
        let Some(want) = self.wants.get_mut(&batch) else {
            return false;
        };
        want.handles.remove(&handle);
        if !want.handles.is_empty() {
            return false;
        }
        self.wants.remove(&batch);
        self.free.push_back(batch);
        self.free.len() == 1 && self.wants.len() == MAX_LOCAL_WANTS - 1
    }

    /// Subscribe to any available block in a range. Hypercore's compatibility
    /// mode rounds these requests to the historical batch width and sends
    /// `any=false`; small-wants mode preserves the range and sends `any=true`.
    pub fn add_any_range(
        &mut self,
        mut start: u64,
        mut length: u64,
        handle: u64,
    ) -> Option<WireWant> {
        if self.destroyed {
            return None;
        }
        let small = self.batch_bits == SMALL_BATCH_BITS;
        (start, length) = self.normalize_any_range(start, length);

        if let Some(want) = self
            .any
            .iter_mut()
            .find(|w| w.start == start && w.length == length)
        {
            want.handles.insert(handle);
            return None;
        }

        self.any.push(LocalAnyWant {
            start,
            length,
            handles: HashSet::from([handle]),
        });
        Some(WireWant {
            start,
            length,
            any: small,
        })
    }

    /// Remove `handle` from an any-block range and return an unwant when the last handle leaves.
    pub fn remove_any_range(&mut self, start: u64, length: u64, handle: u64) -> Option<WireWant> {
        let (start, length) = self.normalize_any_range(start, length);
        let index = self
            .any
            .iter()
            .position(|w| w.start == start && w.length == length)?;
        self.any[index].handles.remove(&handle);
        if !self.any[index].handles.is_empty() {
            return None;
        }
        self.any.swap_remove(index);
        Some(WireWant {
            start,
            length,
            any: self.batch_bits == SMALL_BATCH_BITS,
        })
    }

    /// Remove any-range subscriptions for `handle` whose *stored* coordinates
    /// differ from the caller's raw span. Hypercore 11.35.2 compares these
    /// before COMPAT normalization, so a non-aligned span can intentionally
    /// churn Unwant/Want frames on a later scheduler pass.
    pub fn remove_other_any_ranges(
        &mut self,
        start: u64,
        length: u64,
        handle: u64,
    ) -> Vec<WireWant> {
        let stale = self
            .any
            .iter()
            .filter(|want| {
                want.handles.contains(&handle) && (want.start != start || want.length != length)
            })
            .map(|want| (want.start, want.length))
            .collect::<Vec<_>>();
        stale
            .into_iter()
            .filter_map(|(want_start, want_length)| {
                self.remove_any_range(want_start, want_length, handle)
            })
            .collect()
    }

    fn normalize_any_range(&self, mut start: u64, mut length: u64) -> (u64, u64) {
        if self.batch_bits == SMALL_BATCH_BITS {
            return (start, length);
        }
        let r = start & (self.batch_bits - 1);
        start -= r;
        length = length.saturating_add(r);
        let tail = length & (self.batch_bits - 1);
        if tail != 0 {
            length = length.saturating_sub(tail).saturating_add(self.batch_bits);
        }
        (start, length)
    }

    /// Drop all subscriptions. Subsequent additions are ignored.
    pub fn destroy(&mut self) {
        if self.destroyed {
            return;
        }
        self.destroyed = true;
        self.wants.clear();
    }

    /// Whether this want set has been destroyed.
    pub const fn destroyed(&self) -> bool {
        self.destroyed
    }

    fn take_free_unwant(&mut self) -> Option<WireWant> {
        let batch = self.free.pop_front()?;
        Some(WireWant {
            start: batch.saturating_mul(self.batch_bits),
            length: self.batch_bits,
            any: false,
        })
    }
}

impl Default for LocalWants {
    fn default() -> Self {
        Self::new(default_small_wants())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_compat_and_small_batch_widths() {
        assert_eq!(LocalWants::new(false).batch_bits(), 2_097_152);
        assert_eq!(LocalWants::new(true).batch_bits(), 4_096);
    }

    #[test]
    fn deduplicates_handles_and_reuses_free_batches_without_rewanting() {
        let mut wants = LocalWants::default();
        let first = wants.add(123, 1);
        assert_eq!(
            first.want,
            Some(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })
        );
        assert_eq!(wants.add(456, 2), WantDelta::default());
        assert!(!wants.remove(123, 1));
        assert!(!wants.remove(123, 2));
        assert_eq!(wants.add(456, 3), WantDelta::default());
    }

    #[test]
    fn compat_any_ranges_round_to_batches() {
        let mut wants = LocalWants::default();
        assert_eq!(
            wants.add_any_range(100, 100, 7),
            Some(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })
        );
        assert!(wants.add_any_range(100, 100, 8).is_none());
        assert!(wants.remove_any_range(0, 2_097_152, 7).is_none());
        assert_eq!(
            wants.remove_any_range(0, 2_097_152, 8),
            Some(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })
        );
    }

    #[test]
    fn compat_any_range_recheck_preserves_js_normalization_churn() {
        let mut wants = LocalWants::default();
        assert_eq!(
            wants.add_any_range(100, 100, 7),
            Some(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })
        );
        assert_eq!(
            wants.remove_other_any_ranges(100, 100, 7),
            vec![WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            }]
        );
        assert_eq!(
            wants.add_any_range(100, 100, 7),
            Some(WireWant {
                start: 0,
                length: 2_097_152,
                any: false
            })
        );
    }

    #[test]
    fn compat_any_range_rounding_does_not_overflow() {
        let mut wants = LocalWants::default();
        let want = wants.add_any_range(1, u64::MAX, 1).unwrap();
        assert_eq!(want.start, 0);
        assert_eq!(want.length, u64::MAX);
        assert!(!want.any);
    }

    #[test]
    fn small_any_ranges_are_not_rounded() {
        let mut wants = LocalWants::new(true);
        assert_eq!(
            wants.add_any_range(100, 100, 1),
            Some(WireWant {
                start: 100,
                length: 100,
                any: true
            })
        );
    }

    #[test]
    fn any_ranges_can_be_removed_after_destroy_like_js() {
        let mut wants = LocalWants::new(true);
        assert!(wants.add_any_range(10, 20, 8).is_some());
        wants.destroy();
        assert_eq!(
            wants.remove_any_range(10, 20, 8),
            Some(WireWant {
                start: 10,
                length: 20,
                any: true
            })
        );
        assert!(wants.add_any_range(10, 20, 8).is_none());
    }

    #[test]
    fn evicts_oldest_freed_batch_like_javascript_set_order() {
        let mut wants = LocalWants::new(true);
        for batch in 0..MAX_LOCAL_WANTS as u64 {
            assert!(wants.add_batch(batch, batch).want.is_some());
        }
        assert!(wants.remove_batch(10, 10));
        assert!(!wants.remove_batch(20, 20));
        let delta = wants.add_batch(MAX_LOCAL_WANTS as u64, 999);
        assert_eq!(
            delta.unwant,
            Some(WireWant {
                start: 10 * SMALL_BATCH_BITS,
                length: SMALL_BATCH_BITS,
                any: false
            })
        );
    }
}
