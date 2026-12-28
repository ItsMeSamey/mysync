//! Bounded concurrent exact-original native stop slots. UI stop is a scalar
//! bounds check and generation-tagged atomic CAS only: no pointer, Arc leak,
//! runtime lock, Binder, filesystem access or callback.
use std::sync::atomic::{AtomicU64, Ordering};

const SLOTS: usize = 64;
const STATE_MASK: u64 = 3;
const FREE: u64 = 0;
const ACTIVE: u64 = 1;
const STOPPED: u64 = 2;
const MAX_GENERATION: u64 = u64::MAX >> 2;
static WORDS: [AtomicU64; SLOTS] = [const { AtomicU64::new(FREE) }; SLOTS];

fn active(generation: u64) -> u64 {
    (generation << 2) | ACTIVE
}
fn stopped(generation: u64) -> u64 {
    (generation << 2) | STOPPED
}
fn free(generation: u64) -> u64 {
    (generation << 2) | FREE
}

fn allocate_word(word: &AtomicU64) -> Option<u64> {
    let current = word.load(Ordering::Acquire);
    if current & STATE_MASK != FREE {
        return None;
    }
    let previous = current >> 2;
    if previous >= MAX_GENERATION {
        return None;
    }
    let generation = previous + 1;
    word.compare_exchange(
        current,
        active(generation),
        Ordering::AcqRel,
        Ordering::Acquire,
    )
    .ok()
    .map(|_| generation)
}
fn request_stop_word(word: &AtomicU64, generation: u64) -> bool {
    if generation == 0 || generation > MAX_GENERATION {
        return false;
    }
    match word.compare_exchange(
        active(generation),
        stopped(generation),
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => true,
        Err(actual) => actual == stopped(generation),
    }
}
fn release_word(word: &AtomicU64, generation: u64) -> bool {
    word.compare_exchange(
        stopped(generation),
        free(generation),
        Ordering::AcqRel,
        Ordering::Acquire,
    )
    .is_ok()
}

/// Opaque scalar exact original stop handle; not a grant/route/owner
/// constructor. JNI only receives its parts from actual retained worker actor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AndroidUploadStopHandle {
    slot: u32,
    generation: u64,
}
impl AndroidUploadStopHandle {
    pub fn parts(&self) -> (u32, u64) {
        (self.slot, self.generation)
    }
}
pub(super) struct StopSlot(AndroidUploadStopHandle);
impl StopSlot {
    pub(super) fn allocate() -> Option<Self> {
        for _ in 0..2 {
            for (slot, word) in WORDS.iter().enumerate() {
                if let Some(generation) = allocate_word(word) {
                    return Some(Self(AndroidUploadStopHandle {
                        slot: slot as u32,
                        generation,
                    }));
                }
            }
        }
        None
    }
    pub(super) fn handle(&self) -> AndroidUploadStopHandle {
        self.0
    }
    /// Mismatch/free is stopped for an old owner, never equivalent to a
    /// replacement's active slot.
    pub(super) fn is_stopped(&self) -> bool {
        WORDS[self.0.slot as usize].load(Ordering::Acquire) != active(self.0.generation)
    }
    pub(super) fn request_stop(&self) {
        let _ = request_android_upload_stop(self.0.slot, self.0.generation);
    }
    /// Only actual original gate close may release. No destructor or stale
    /// handle can release a successor generation. No wrap or lifetime limit.
    pub(super) fn release_after_close(&self) {
        let _ = release_word(&WORDS[self.0.slot as usize], self.0.generation);
    }
}

/// Scalar worker-allocated stop handle only. Generation tags are correlation,
/// not authorization; stale or malformed parts never stop a replacement.
pub fn request_android_upload_stop(slot: u32, generation: u64) -> bool {
    let Some(word) = WORDS.get(slot as usize) else {
        return false;
    };
    request_stop_word(word, generation)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_same_slot_generation_aba_and_nonwrapping_exhaustion() {
        let word = AtomicU64::new(FREE);
        let old = allocate_word(&word).unwrap();
        assert!(request_stop_word(&word, old));
        assert!(release_word(&word, old));
        let new = allocate_word(&word).unwrap();
        assert_eq!(new, old + 1);
        assert!(!request_stop_word(&word, old));
        assert!(!release_word(&word, old));
        assert_eq!(word.load(Ordering::Acquire), active(new));
        assert!(request_stop_word(&word, new));
        assert!(release_word(&word, new));
        let exhausted = AtomicU64::new(free(MAX_GENERATION));
        assert!(allocate_word(&exhausted).is_none());
    }
    #[test]
    fn stale_original_handle_cannot_stop_recycled_slot_and_more_than_64_cycles() {
        // Hold the same original slot through a real close sequence, then
        // repeatedly recycle. Parallel tests may occupy other slots.
        let mut prior: Option<AndroidUploadStopHandle> = None;
        for _ in 0..128 {
            let actual = StopSlot::allocate().expect("bounded concurrent owned slot");
            let handle = actual.handle();
            if let Some(old) = prior {
                assert!(!request_android_upload_stop(old.slot, old.generation));
                assert!(!actual.is_stopped());
            }
            actual.request_stop();
            assert!(actual.is_stopped());
            actual.release_after_close();
            assert!(actual.is_stopped());
            prior = Some(handle);
        }
    }

    #[test]
    fn exact_concurrent_stop_never_hits_successor() {
        let original = StopSlot::allocate().expect("owned original slot");
        let handle = original.handle();
        // Parallel exact requests both target the same original generation.
        std::thread::scope(|scope| {
            let one = scope.spawn(|| request_android_upload_stop(handle.slot, handle.generation));
            let two = scope.spawn(|| request_android_upload_stop(handle.slot, handle.generation));
            assert!(one.join().unwrap());
            assert!(two.join().unwrap());
        });
        assert!(original.is_stopped());
        original.release_after_close();
        let fresh = StopSlot::allocate().expect("owned replacement");
        assert!(!request_android_upload_stop(handle.slot, handle.generation));
        original.release_after_close();
        assert!(!fresh.is_stopped());
        fresh.request_stop();
        fresh.release_after_close();
    }
}
