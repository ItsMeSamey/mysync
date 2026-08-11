use super::fixed::{FIXED_BITFIELD_BYTES_LENGTH, FixedBitfield};
use crate::{
    Store,
    common::{BitfieldUpdate, StoreInfo, StoreInfoInstruction, StoreInfoType},
};
use futures::future::Either;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    convert::TryInto,
    ops::Bound::{Excluded, Unbounded},
};

const DYNAMIC_BITFIELD_PAGE_SIZE: usize = 32768;
const PAGES_PER_SEGMENT: u64 = 64;
const WORDS_PER_PAGE: usize = FIXED_BITFIELD_BYTES_LENGTH / 4;
const WORDS_PER_SEGMENT: usize = WORDS_PER_PAGE * PAGES_PER_SEGMENT as usize;
const INITIAL_WORDS_PER_SEGMENT: usize = 1024;
const SEGMENT_GROWTH_FACTOR: usize = 4;

/// Dynamic sized bitfield, uses a map of `FixedBitfield` elements.
/// See:
/// https://github.com/hypercore-protocol/hypercore/blob/master/lib/bitfield.js
/// for reference.
#[derive(Debug)]
pub(crate) struct DynamicBitfield {
    store: Store,
    pages: BTreeMap<u64, RefCell<FixedBitfield>>,
    // JS keeps one growable Uint32Array per 2,097,152-bit segment. Segment 0
    // starts at 1,024 words and grows x4; later segments are allocated at their
    // full 65,536-word size. This allocation length is observable in `want()`.
    segment_words: BTreeMap<u64, usize>,
    unflushed: Vec<u64>,
}


#[inline]
fn grow_segment0_words(required: usize) -> usize {
    let mut target = INITIAL_WORDS_PER_SEGMENT;
    while target < required {
        target = target.saturating_mul(SEGMENT_GROWTH_FACTOR).min(WORDS_PER_SEGMENT);
        if target == WORDS_PER_SEGMENT { break; }
    }
    target
}

impl DynamicBitfield {
    pub(crate) fn open(info: Option<StoreInfo>) -> Either<StoreInfoInstruction, Self> {
        Self::open_for(Store::Bitfield, info)
    }

    pub(crate) fn open_for(
        store: Store,
        info: Option<StoreInfo>,
    ) -> Either<StoreInfoInstruction, Self> {
        match info {
            None => Either::Left(StoreInfoInstruction::new_size(store, 0)),
            Some(info) => {
                if info.info_type == StoreInfoType::Size {
                    let bitfield_store_length = info.length.unwrap();
                    // Read only multiples of 4 bytes.
                    let length = bitfield_store_length - (bitfield_store_length & 3);
                    return Either::Left(StoreInfoInstruction::new_content(
                        store.clone(),
                        0,
                        length,
                    ));
                }
                let data = info.data.expect("Did not receive bitfield store content");
                let resumed = data.len() >= 4;
                if resumed {
                    let mut pages = BTreeMap::new();
                    let mut data_index = 0;
                    while data_index < data.len() {
                        let parent_index: u64 = (data_index / FIXED_BITFIELD_BYTES_LENGTH) as u64;
                        pages.insert(
                            parent_index,
                            RefCell::new(FixedBitfield::from_data(data_index, &data)),
                        );
                        data_index += FIXED_BITFIELD_BYTES_LENGTH;
                    }
                    let mut segment_words = BTreeMap::new();
                    let words = data.len() / 4;
                    if words == 0 {
                        segment_words.insert(0, INITIAL_WORDS_PER_SEGMENT);
                    } else {
                        let segment_count = words.div_ceil(WORDS_PER_SEGMENT);
                        for segment in 0..segment_count {
                            let allocated = if segment == 0 {
                                let present = words.min(WORDS_PER_SEGMENT);
                                grow_segment0_words(present)
                            } else {
                                WORDS_PER_SEGMENT
                            };
                            segment_words.insert(segment as u64, allocated);
                        }
                    }
                    Either::Right(Self {
                        store,
                        pages,
                        segment_words,
                        unflushed: vec![],
                    })
                } else {
                    Either::Right(Self {
                        store,
                        pages: BTreeMap::new(),
                        segment_words: BTreeMap::from([(0, INITIAL_WORDS_PER_SEGMENT)]),
                        unflushed: vec![],
                    })
                }
            }
        }
    }

    /// Drop every bit and truncate the backing store.
    pub(crate) fn clear_all(&mut self) -> StoreInfo {
        self.pages.clear();
        self.segment_words.clear();
        self.segment_words.insert(0, INITIAL_WORDS_PER_SEGMENT);
        self.unflushed.clear();
        StoreInfo::new_truncate(self.store.clone(), 0)
    }

    /// Flushes pending changes, returns info slices to write to storage.
    pub(crate) fn flush(&mut self) -> Box<[StoreInfo]> {
        let mut infos_to_flush: Vec<StoreInfo> = Vec::with_capacity(self.unflushed.len());
        for unflushed_id in &self.unflushed {
            let mut p = self.pages.get_mut(unflushed_id).unwrap().borrow_mut();
            let data = p.to_bytes();
            infos_to_flush.push(StoreInfo::new_content(
                self.store.clone(),
                *unflushed_id * data.len() as u64,
                &data,
            ));
            p.dirty = false;
        }
        self.unflushed = vec![];
        infos_to_flush.into_boxed_slice()
    }

    /// Ensure the in-memory segment allocation matches what Hypercore JS would
    /// construct when opening a bitfield for a tree of `length` blocks.
    pub(crate) fn ensure_length(&mut self, length: u64) {
        if length == 0 {
            self.segment_words.entry(0).or_insert(INITIAL_WORDS_PER_SEGMENT);
            return;
        }

        let pages = length.div_ceil(DYNAMIC_BITFIELD_PAGE_SIZE as u64);
        let segment_count = pages.div_ceil(PAGES_PER_SEGMENT);
        for segment in 0..segment_count {
            let allocated = if segment == 0 {
                let first_segment_pages = pages.min(PAGES_PER_SEGMENT) as usize;
                grow_segment0_words(first_segment_pages.saturating_mul(WORDS_PER_PAGE))
            } else {
                WORDS_PER_SEGMENT
            };
            self.segment_words
                .entry(segment)
                .and_modify(|current| *current = (*current).max(allocated))
                .or_insert(allocated);
        }
    }

    /// Number of currently allocated 32-bit words in a JS-compatible segment.
    /// `None` means the segment does not exist and `Bitfield.want()` skips it.
    #[cfg(feature = "replication")]
    #[inline]
    pub(crate) fn segment_word_length(&self, segment: u64) -> Option<usize> {
        self.segment_words.get(&segment).copied()
    }

    fn ensure_page_segment(&mut self, page: u64) {
        let segment = page / PAGES_PER_SEGMENT;
        if segment == 0 {
            let page_in_segment = page as usize;
            let required = (page_in_segment + 1).saturating_mul(WORDS_PER_PAGE);
            let allocated = grow_segment0_words(required.min(WORDS_PER_SEGMENT));
            self.segment_words
                .entry(0)
                .and_modify(|current| *current = (*current).max(allocated))
                .or_insert(allocated);
        } else {
            self.segment_words.entry(segment).or_insert(WORDS_PER_SEGMENT);
        }
    }

    /// Return one 32-bit availability word. Missing sparse pages are zero.
    #[cfg(feature = "replication")]
    #[inline]
    pub(crate) fn word(&self, word_index: u64) -> u32 {
        const WORDS_PER_PAGE: u64 = (DYNAMIC_BITFIELD_PAGE_SIZE / 32) as u64;
        let page = word_index / WORDS_PER_PAGE;
        let offset = (word_index % WORDS_PER_PAGE) as usize;
        self.pages.get(&page).map_or(0, |p| p.borrow().word(offset))
    }

    pub(crate) fn get(&self, index: u64) -> bool {
        let j = index & (DYNAMIC_BITFIELD_PAGE_SIZE as u64 - 1);
        let i = (index - j) / DYNAMIC_BITFIELD_PAGE_SIZE as u64;

        if !self.pages.contains_key(&i) {
            false
        } else {
            let p = self.pages.get(&i).unwrap().borrow();
            p.get(j.try_into().expect("Index should have fit into u32"))
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set(&mut self, index: u64, value: bool) -> bool {
        let j = index & (DYNAMIC_BITFIELD_PAGE_SIZE as u64 - 1);
        let i = (index - j) / DYNAMIC_BITFIELD_PAGE_SIZE as u64;

        if !self.pages.contains_key(&i) {
            if value {
                self.ensure_page_segment(i);
                self.pages.insert(i, RefCell::new(FixedBitfield::new()));
            } else {
                // The page does not exist, but when setting false, that doesn't matter
                return false;
            }
        }

        let mut p = self.pages.get_mut(&i).unwrap().borrow_mut();
        let changed: bool = p.set(j.try_into().expect("Index should have fit into u32"), value);

        if changed && !p.dirty {
            p.dirty = true;
            self.unflushed.push(i);
        }
        changed
    }

    pub(crate) fn update(&mut self, bitfield_update: &BitfieldUpdate) {
        self.set_range(
            bitfield_update.start,
            bitfield_update.length,
            !bitfield_update.drop,
        )
    }

    pub(crate) fn set_range(&mut self, start: u64, length: u64, value: bool) {
        let mut offset = start & (DYNAMIC_BITFIELD_PAGE_SIZE as u64 - 1);
        let mut page = start / DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let mut remaining = length;

        while remaining > 0 {
            let chunk = remaining.min(DYNAMIC_BITFIELD_PAGE_SIZE as u64 - offset);

            if !self.pages.contains_key(&page) {
                if !value {
                    remaining -= chunk;
                    offset = 0;
                    page += 1;
                    continue;
                }
                self.ensure_page_segment(page);
                self.pages.insert(page, RefCell::new(FixedBitfield::new()));
            }

            let mut p = self.pages.get_mut(&page).expect("page was inserted").borrow_mut();
            let changed = p.set_range(offset as u32, chunk as u32, value);
            if changed && !p.dirty {
                p.dirty = true;
                self.unflushed.push(page);
            }

            remaining -= chunk;
            offset = 0;
            page += 1;
        }
    }

    /// Finds the first index of `value` at or after `position`.
    pub(crate) fn index_of(&self, value: bool, position: u64) -> Option<u64> {
        let page_bits = DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let first_page = position / page_bits;
        let first_index = (position % page_bits) as u32;

        if value {
            if let Some(page) = self.pages.get(&first_page)
                && let Some(index) = page.borrow().index_of(true, first_index)
            {
                return Some(first_page * page_bits + index as u64);
            }

            for (&page_index, page) in self.pages.range((Excluded(first_page), Unbounded)) {
                if let Some(index) = page.borrow().index_of(true, 0) {
                    return Some(page_index * page_bits + index as u64);
                }
            }
            return None;
        }

        match self.pages.get(&first_page) {
            None => return Some(position),
            Some(page) => {
                if let Some(index) = page.borrow().index_of(false, first_index) {
                    return Some(first_page * page_bits + index as u64);
                }
            }
        }

        let mut expected_page = first_page + 1;
        for (&page_index, page) in self.pages.range(expected_page..) {
            if page_index != expected_page {
                return Some(expected_page * page_bits);
            }
            if let Some(index) = page.borrow().index_of(false, 0) {
                return Some(page_index * page_bits + index as u64);
            }
            expected_page += 1;
        }
        Some(expected_page * page_bits)
    }

    /// Finds the last index of `value` at or before `position`.
    pub(crate) fn last_index_of(&self, value: bool, position: u64) -> Option<u64> {
        let page_bits = DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let first_page = position / page_bits;
        let first_index = (position % page_bits) as u32;

        if value {
            if let Some(page) = self.pages.get(&first_page)
                && let Some(index) = page.borrow().last_index_of(true, first_index)
            {
                return Some(first_page * page_bits + index as u64);
            }
            for (&page_index, page) in self.pages.range(..first_page).rev() {
                if let Some(index) = page
                    .borrow()
                    .last_index_of(true, DYNAMIC_BITFIELD_PAGE_SIZE as u32 - 1)
                {
                    return Some(page_index * page_bits + index as u64);
                }
            }
            return None;
        }

        match self.pages.get(&first_page) {
            None => return Some(position),
            Some(page) => {
                if let Some(index) = page.borrow().last_index_of(false, first_index) {
                    return Some(first_page * page_bits + index as u64);
                }
            }
        }

        if first_page == 0 {
            return None;
        }
        let mut expected_page = first_page - 1;
        for (&page_index, page) in self.pages.range(..first_page).rev() {
            if page_index != expected_page {
                return Some((expected_page + 1) * page_bits - 1);
            }
            if let Some(index) = page
                .borrow()
                .last_index_of(false, DYNAMIC_BITFIELD_PAGE_SIZE as u32 - 1)
            {
                return Some(page_index * page_bits + index as u64);
            }
            if expected_page == 0 {
                return None;
            }
            expected_page -= 1;
        }
        Some((expected_page + 1) * page_bits - 1)
    }

    /// Return true when every bit in `[start, end)` is set.
    pub(crate) fn has_range(&self, start: u64, end: u64) -> bool {
        start >= end || self.index_of(false, start).is_none_or(|index| index >= end)
    }

    /// Count locally available blocks in `[start, end)` without scanning absent pages.
    pub(crate) fn count(&self, start: u64, end: u64) -> u64 {
        if start >= end {
            return 0;
        }

        let page_bits = DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let first_page = start / page_bits;
        let last_page = (end - 1) / page_bits;
        let mut total = 0;

        for (&page_index, page) in self.pages.range(first_page..=last_page) {
            let page_start = page_index * page_bits;
            let lo = start.saturating_sub(page_start).min(page_bits);
            let hi = end.saturating_sub(page_start).min(page_bits);
            total += page.borrow().count(lo as u32, (hi - lo) as u32);
        }
        total
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_value_range(bitfield: &DynamicBitfield, start: u64, length: u64, value: bool) {
        for i in start..start + length {
            assert_eq!(bitfield.get(i), value);
        }
    }

    fn get_dynamic_bitfield() -> DynamicBitfield {
        match DynamicBitfield::open(Some(StoreInfo::new_content(Store::Bitfield, 0, &[]))) {
            Either::Left(_) => panic!("Could not open bitfield"),
            Either::Right(bitfield) => bitfield,
        }
    }

    #[test]
    fn bitfield_dynamic_get_and_set() {
        let mut bitfield = get_dynamic_bitfield();
        assert_value_range(&bitfield, 0, 9, false);
        assert_eq!(bitfield.index_of(true, 0), None);
        assert_eq!(bitfield.index_of(false, 0), Some(0));
        assert_eq!(bitfield.last_index_of(true, 9), None);
        assert_eq!(bitfield.last_index_of(false, 9), Some(9));
        assert_eq!(bitfield.index_of(true, 10000000), None);
        assert_eq!(bitfield.index_of(false, 10000000), Some(10000000));
        assert_eq!(bitfield.last_index_of(true, 10000000), None);
        assert_eq!(bitfield.last_index_of(false, 10000000), Some(10000000));

        bitfield.set(0, true);
        assert!(bitfield.get(0));
        assert_eq!(bitfield.index_of(true, 0), Some(0));
        assert_eq!(bitfield.index_of(false, 0), Some(1));
        assert_eq!(bitfield.last_index_of(true, 9), Some(0));
        assert_eq!(bitfield.last_index_of(false, 9), Some(9));
        assert_eq!(bitfield.last_index_of(true, 10000000), Some(0));
        assert_eq!(bitfield.last_index_of(false, 10000000), Some(10000000));

        assert_value_range(&bitfield, 1, 63, false);
        bitfield.set(31, true);
        assert!(bitfield.get(31));

        assert_value_range(&bitfield, 32, 32, false);
        assert!(!bitfield.get(32));
        bitfield.set(32, true);
        assert!(bitfield.get(32));
        assert_value_range(&bitfield, 33, 31, false);

        assert_value_range(&bitfield, 32760, 8, false);
        assert!(!bitfield.get(32767));
        bitfield.set(32767, true);
        assert!(bitfield.get(32767));
        assert_value_range(&bitfield, 32760, 7, false);

        // Now for over one fixed bitfield values
        bitfield.set(32768, true);
        assert_value_range(&bitfield, 32767, 2, true);
        assert_value_range(&bitfield, 32769, 9, false);

        bitfield.set(10000000, true);
        assert!(bitfield.get(10000000));
        assert_value_range(&bitfield, 9999990, 10, false);
        assert_value_range(&bitfield, 10000001, 9, false);
        assert_eq!(bitfield.index_of(false, 32767), Some(32769));
        assert_eq!(bitfield.index_of(true, 32769), Some(10000000));
        assert_eq!(bitfield.last_index_of(true, 9999999), Some(32768));
    }

    #[test]
    fn resumed_pages_are_aligned_to_4096_bytes() {
        let mut bitfield = get_dynamic_bitfield();
        bitfield.set(1, true);
        bitfield.set(DYNAMIC_BITFIELD_PAGE_SIZE as u64 + 7, true);
        bitfield.set(DYNAMIC_BITFIELD_PAGE_SIZE as u64 * 2 + 19, true);

        let infos = bitfield.flush();
        assert_eq!(infos.len(), 3);

        let mut data = vec![0u8; FIXED_BITFIELD_BYTES_LENGTH * 3];
        for info in infos.iter() {
            let offset = usize::try_from(info.index).unwrap();
            let bytes = info.data.as_ref().unwrap();
            data[offset..offset + bytes.len()].copy_from_slice(bytes);
        }

        let resumed = match DynamicBitfield::open(Some(StoreInfo::new_content(
            Store::Bitfield,
            0,
            &data,
        ))) {
            Either::Right(bitfield) => bitfield,
            Either::Left(_) => panic!("content should resume immediately"),
        };
        assert!(resumed.get(1));
        assert!(resumed.get(DYNAMIC_BITFIELD_PAGE_SIZE as u64 + 7));
        assert!(resumed.get(DYNAMIC_BITFIELD_PAGE_SIZE as u64 * 2 + 19));
        assert!(!resumed.get(DYNAMIC_BITFIELD_PAGE_SIZE as u64 + 8));
    }

    #[test]
    fn bitfield_dynamic_set_range() {
        let mut bitfield = get_dynamic_bitfield();
        bitfield.set_range(0, 2, true);
        assert_value_range(&bitfield, 0, 2, true);
        assert_value_range(&bitfield, 3, 61, false);

        bitfield.set_range(2, 3, true);
        assert_value_range(&bitfield, 0, 5, true);
        assert_value_range(&bitfield, 5, 59, false);

        bitfield.set_range(1, 3, false);
        assert!(bitfield.get(0));
        assert_value_range(&bitfield, 1, 3, false);
        assert_value_range(&bitfield, 4, 1, true);
        assert_value_range(&bitfield, 5, 59, false);

        bitfield.set_range(30, 30070, true);
        assert_value_range(&bitfield, 5, 25, false);
        assert_value_range(&bitfield, 30, 100, true);
        assert_value_range(&bitfield, 30050, 50, true);
        assert_value_range(&bitfield, 31000, 50, false);

        bitfield.set_range(32750, 18, true);
        assert_value_range(&bitfield, 32750, 18, true);

        bitfield.set_range(32765, 3, false);
        assert_value_range(&bitfield, 32750, 15, true);
        assert_value_range(&bitfield, 32765, 3, false);

        // Now for over one fixed bitfield values
        bitfield.set_range(32765, 15, true);
        assert_value_range(&bitfield, 32765, 15, true);
        assert_value_range(&bitfield, 32780, 9, false);
        bitfield.set_range(32766, 3, false);
        assert_value_range(&bitfield, 32766, 3, false);

        bitfield.set_range(10000000, 50, true);
        assert_value_range(&bitfield, 9999990, 9, false);
        assert_value_range(&bitfield, 10000050, 9, false);
        assert_eq!(bitfield.index_of(true, 32780), Some(10000000));
        bitfield.set_range(0, 32780, false);
        // Manufacture empty pages to test sorting
        bitfield.set(900000, true);
        bitfield.set(900000, false);
        bitfield.set(300000, true);
        bitfield.set(300000, false);
        bitfield.set(200000, true);
        bitfield.set(200000, false);
        bitfield.set(500000, true);
        bitfield.set(500000, false);
        bitfield.set(100000, true);
        bitfield.set(100000, false);
        bitfield.set(700000, true);
        bitfield.set(700000, false);
        assert_eq!(bitfield.index_of(true, 0), Some(10000000));
        assert_eq!(bitfield.last_index_of(true, 9999999), None);

        bitfield.set_range(10000010, 10, false);
        assert_value_range(&bitfield, 10000000, 10, true);
        assert_value_range(&bitfield, 10000010, 10, false);
        assert_value_range(&bitfield, 10000020, 30, true);
        assert_value_range(&bitfield, 10000050, 9, false);
    }
}
