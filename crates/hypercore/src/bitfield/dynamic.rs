use super::fixed::{FIXED_BITFIELD_BYTES_LENGTH, FixedBitfield};
use crate::{
    HypercoreError, Store,
    common::{BitfieldUpdate, StoreInfo, StoreInfoInstruction, StoreInfoType},
};
use futures::future::Either;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fmt::Debug,
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

const DYNAMIC_BITFIELD_PAGE_SIZE: usize = 32768;
const PAGES_PER_SEGMENT: u64 = 64;
const WORDS_PER_PAGE: usize = FIXED_BITFIELD_BYTES_LENGTH / 4;
const WORDS_PER_SEGMENT: usize = WORDS_PER_PAGE * PAGES_PER_SEGMENT as usize;
const INITIAL_WORDS_PER_SEGMENT: usize = 1024;
const SEGMENT_GROWTH_FACTOR: usize = 4;
// Provider-backed pages are a read cache. Dirty pages are authoritative and
// are never evicted, but clean point/scan reads must not make a long-lived
// Corestore handle retain an unbounded availability namespace.
const PROVIDER_CLEAN_PAGE_CACHE_MAX: usize = 256;

pub(crate) type BitfieldPageVisitor<'a> = dyn FnMut(u64, &[u8]) -> Result<(), HypercoreError> + 'a;

/// Dynamic sized bitfield, uses a map of `FixedBitfield` elements.
/// See:
/// https://github.com/hypercore-protocol/hypercore/blob/master/lib/bitfield.js
/// for reference.
pub(crate) trait BitfieldPageProvider: Debug + Send + Sync {
    fn load_page(&self, page: u64) -> Result<Option<Vec<u8>>, HypercoreError>;
    fn load_all_pages(&self) -> Result<Vec<(u64, Vec<u8>)>, HypercoreError>;

    fn for_each_page(&self, visitor: &mut BitfieldPageVisitor<'_>) -> Result<(), HypercoreError> {
        for (page, data) in self.load_all_pages()? {
            visitor(page, &data)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DynamicBitfield {
    store: Store,
    pages: RefCell<BTreeMap<u64, FixedBitfield>>,
    provider: Option<Arc<dyn BitfieldPageProvider>>,
    provider_cleared: Cell<bool>,
    provider_fully_loaded: Cell<bool>,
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
        target = target
            .checked_mul(SEGMENT_GROWTH_FACTOR)
            .unwrap_or(WORDS_PER_SEGMENT)
            .min(WORDS_PER_SEGMENT);
        if target == WORDS_PER_SEGMENT {
            break;
        }
    }
    target
}

impl DynamicBitfield {
    pub(crate) fn open(
        info: Option<StoreInfo>,
    ) -> Result<Either<StoreInfoInstruction, Self>, HypercoreError> {
        Self::open_for(Store::Bitfield, info)
    }

    pub(crate) fn open_for(
        store: Store,
        info: Option<StoreInfo>,
    ) -> Result<Either<StoreInfoInstruction, Self>, HypercoreError> {
        match info {
            None => Ok(Either::Left(StoreInfoInstruction::new_size(store, 0))),
            Some(info) => {
                if info.info_type == StoreInfoType::Size {
                    let bitfield_store_length =
                        info.length.ok_or_else(|| HypercoreError::CorruptStorage {
                            store: store.clone(),
                            context: Some("bitfield size read returned no length".into()),
                        })?;
                    // Read only multiples of 4 bytes.
                    let length = bitfield_store_length - (bitfield_store_length & 3);
                    return Ok(Either::Left(StoreInfoInstruction::new_content(
                        store.clone(),
                        0,
                        length,
                    )));
                }
                let data = info.data.ok_or_else(|| HypercoreError::CorruptStorage {
                    store: store.clone(),
                    context: Some("bitfield content read returned no data".into()),
                })?;
                let resumed = data.len() >= 4;
                if resumed {
                    let mut pages = BTreeMap::new();
                    let mut data_index = 0;
                    while data_index < data.len() {
                        let parent_index: u64 = (data_index / FIXED_BITFIELD_BYTES_LENGTH) as u64;
                        pages.insert(parent_index, FixedBitfield::from_data(data_index, &data));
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
                    Ok(Either::Right(Self {
                        store,
                        pages: RefCell::new(pages),
                        provider: None,
                        provider_cleared: Cell::new(false),
                        provider_fully_loaded: Cell::new(true),
                        segment_words,
                        unflushed: vec![],
                    }))
                } else {
                    Ok(Either::Right(Self {
                        store,
                        pages: RefCell::new(BTreeMap::new()),
                        provider: None,
                        provider_cleared: Cell::new(false),
                        provider_fully_loaded: Cell::new(true),
                        segment_words: BTreeMap::from([(0, INITIAL_WORDS_PER_SEGMENT)]),
                        unflushed: vec![],
                    }))
                }
            }
        }
    }

    /// Open a sparse logical bitfield. No persisted page is read until a query
    /// actually touches it. This is the Corestore path and mirrors
    /// HypercoreStorage's keyed page reads instead of materialising a dense
    /// RandomAccess byte image during open.
    pub(crate) fn with_provider(store: Store, provider: Arc<dyn BitfieldPageProvider>) -> Self {
        Self {
            store,
            pages: RefCell::new(BTreeMap::new()),
            provider: Some(provider),
            provider_cleared: Cell::new(false),
            provider_fully_loaded: Cell::new(false),
            segment_words: BTreeMap::from([(0, INITIAL_WORDS_PER_SEGMENT)]),
            unflushed: Vec::new(),
        }
    }

    fn ensure_page_loaded(&self, page: u64) -> Result<(), HypercoreError> {
        if self.pages.borrow().contains_key(&page) || self.provider_cleared.get() {
            return Ok(());
        }
        let Some(provider) = self.provider.as_ref() else {
            return Ok(());
        };
        if let Some(data) = provider.load_page(page)? {
            if data.len() != FIXED_BITFIELD_BYTES_LENGTH {
                return Err(HypercoreError::CorruptStorage {
                    store: self.store.clone(),
                    context: Some(format!("Bitfield page {page} has {} bytes", data.len())),
                });
            }
            self.pages
                .borrow_mut()
                .insert(page, FixedBitfield::from_data(0, &data));
        }
        Ok(())
    }

    fn trim_provider_cache(&self, protected: Option<u64>) {
        if self.provider.is_none() || self.provider_cleared.get() {
            return;
        }
        let mut pages = self.pages.borrow_mut();
        let clean = pages.values().filter(|page| !page.dirty).count();
        if clean <= PROVIDER_CLEAN_PAGE_CACHE_MAX {
            return;
        }
        let target_remove = clean - PROVIDER_CLEAN_PAGE_CACHE_MAX;
        let mut remove = target_remove;
        pages.retain(|&index, page| {
            if remove != 0 && Some(index) != protected && !page.dirty {
                remove -= 1;
                false
            } else {
                true
            }
        });
        if remove != target_remove {
            // Evicting any provider page means a later whole-bitfield scan must
            // consult the backing store again rather than assuming the map is complete.
            self.provider_fully_loaded.set(false);
        }
    }

    fn ensure_all_loaded(&self) -> Result<(), HypercoreError> {
        if self.provider_fully_loaded.get() || self.provider_cleared.get() {
            return Ok(());
        }
        let Some(provider) = self.provider.as_ref() else {
            self.provider_fully_loaded.set(true);
            return Ok(());
        };
        let mut pages = self.pages.borrow_mut();
        provider.for_each_page(&mut |page, data| {
            if data.len() != FIXED_BITFIELD_BYTES_LENGTH {
                return Err(HypercoreError::CorruptStorage {
                    store: self.store.clone(),
                    context: Some(format!("Bitfield page {page} has {} bytes", data.len())),
                });
            }
            pages
                .entry(page)
                .or_insert_with(|| FixedBitfield::from_data(0, data));
            Ok(())
        })?;
        drop(pages);
        self.provider_fully_loaded.set(true);
        Ok(())
    }

    /// Drop every bit and truncate the backing store.
    pub(crate) fn clear_all(&mut self) -> StoreInfo {
        self.pages.borrow_mut().clear();
        self.provider_cleared.set(true);
        self.provider_fully_loaded.set(true);
        self.segment_words.clear();
        self.segment_words.insert(0, INITIAL_WORDS_PER_SEGMENT);
        self.unflushed.clear();
        StoreInfo::new_truncate(self.store.clone(), 0)
    }

    /// Snapshot only the dirty-page queue consumed by `flush`.
    ///
    /// The bitfield pages themselves are not mutated by flushing other than
    /// clearing their dirty flags, so cloning the complete sparse page map for
    /// I/O rollback can retain/copy hundreds of megabytes unnecessarily.
    pub(crate) fn flush_checkpoint(&self) -> Vec<u64> {
        self.unflushed.clone()
    }

    /// Restore a failed flush without cloning or replacing the page map.
    pub(crate) fn restore_flush_checkpoint(&mut self, unflushed: Vec<u64>) {
        {
            let mut pages = self.pages.borrow_mut();
            for page in &unflushed {
                if let Some(page) = pages.get_mut(page) {
                    page.dirty = true;
                }
            }
        }
        self.unflushed = unflushed;
    }

    /// Flushes pending changes, returns info slices to write to storage.
    pub(crate) fn flush(&mut self) -> Box<[StoreInfo]> {
        let mut infos_to_flush: Vec<StoreInfo> = Vec::with_capacity(self.unflushed.len());
        for unflushed_id in &self.unflushed {
            let mut pages = self.pages.borrow_mut();
            let Some(p) = pages.get_mut(unflushed_id) else {
                continue;
            };
            let data = p.to_bytes();
            infos_to_flush.push(StoreInfo::new_content_owned(
                self.store.clone(),
                *unflushed_id * data.len() as u64,
                data,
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
            self.segment_words
                .entry(0)
                .or_insert(INITIAL_WORDS_PER_SEGMENT);
            return;
        }

        let pages = length.div_ceil(DYNAMIC_BITFIELD_PAGE_SIZE as u64);
        let segment_count = pages.div_ceil(PAGES_PER_SEGMENT);
        for segment in 0..segment_count {
            let allocated = if segment == 0 {
                let first_segment_pages = pages.min(PAGES_PER_SEGMENT) as usize;
                grow_segment0_words(first_segment_pages * WORDS_PER_PAGE)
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
            let required = (page_in_segment + 1) * WORDS_PER_PAGE;
            let allocated = grow_segment0_words(required.min(WORDS_PER_SEGMENT));
            self.segment_words
                .entry(0)
                .and_modify(|current| *current = (*current).max(allocated))
                .or_insert(allocated);
        } else {
            self.segment_words
                .entry(segment)
                .or_insert(WORDS_PER_SEGMENT);
        }
    }

    /// Return one 32-bit availability word. Missing sparse pages are zero.
    #[cfg(feature = "replication")]
    #[inline]
    pub(crate) fn word(&self, word_index: u64) -> Result<u32, HypercoreError> {
        const WORDS_PER_PAGE: u64 = (DYNAMIC_BITFIELD_PAGE_SIZE / 32) as u64;
        let page = word_index / WORDS_PER_PAGE;
        let offset = (word_index % WORDS_PER_PAGE) as usize;
        self.ensure_page_loaded(page)?;
        let value = self.pages.borrow().get(&page).map_or(0, |p| p.word(offset));
        self.trim_provider_cache(Some(page));
        Ok(value)
    }

    pub(crate) fn get(&self, index: u64) -> Result<bool, HypercoreError> {
        let j = index & (DYNAMIC_BITFIELD_PAGE_SIZE as u64 - 1);
        let i = (index - j) / DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        self.ensure_page_loaded(i)?;
        let value = self.pages.borrow().get(&i).is_some_and(|p| p.get(j as u32));
        self.trim_provider_cache(Some(i));
        Ok(value)
    }

    pub(crate) fn set(&mut self, index: u64, value: bool) -> Result<bool, HypercoreError> {
        let j = index & (DYNAMIC_BITFIELD_PAGE_SIZE as u64 - 1);
        let i = (index - j) / DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        self.ensure_page_loaded(i)?;
        if !self.pages.borrow().contains_key(&i) {
            if value {
                self.ensure_page_segment(i);
                self.pages.borrow_mut().insert(i, FixedBitfield::new());
            } else {
                return Ok(false);
            }
        }
        let mut pages = self.pages.borrow_mut();
        let p = pages
            .get_mut(&i)
            .ok_or_else(|| HypercoreError::CorruptStorage {
                store: self.store.clone(),
                context: Some(format!("bitfield page {i} disappeared during update")),
            })?;
        let changed = p.set(j as u32, value);

        if changed && !p.dirty {
            p.dirty = true;
            self.unflushed.push(i);
        }
        drop(pages);
        self.trim_provider_cache(Some(i));
        Ok(changed)
    }

    pub(crate) fn update(
        &mut self,
        bitfield_update: &BitfieldUpdate,
    ) -> Result<(), HypercoreError> {
        self.set_range(
            bitfield_update.start,
            bitfield_update.length,
            !bitfield_update.drop,
        )
    }

    pub(crate) fn set_range(
        &mut self,
        start: u64,
        length: u64,
        value: bool,
    ) -> Result<(), HypercoreError> {
        if length > 0 && start.checked_add(length - 1).is_none() {
            return Err(HypercoreError::BadArgument {
                context: "bitfield range exceeds u64 index space".into(),
            });
        }
        let mut offset = start & (DYNAMIC_BITFIELD_PAGE_SIZE as u64 - 1);
        let mut page = start / DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let mut remaining = length;

        while remaining > 0 {
            let chunk = remaining.min(DYNAMIC_BITFIELD_PAGE_SIZE as u64 - offset);
            self.ensure_page_loaded(page)?;
            if !self.pages.borrow().contains_key(&page) {
                if !value {
                    remaining -= chunk;
                    offset = 0;
                    page += 1;
                    continue;
                }
                self.ensure_page_segment(page);
                self.pages.borrow_mut().insert(page, FixedBitfield::new());
            }
            let mut pages = self.pages.borrow_mut();
            let p = pages
                .get_mut(&page)
                .ok_or_else(|| HypercoreError::CorruptStorage {
                    store: self.store.clone(),
                    context: Some(format!(
                        "bitfield page {page} disappeared during range update"
                    )),
                })?;
            let changed = p.set_range(offset as u32, chunk as u32, value);
            if changed && !p.dirty {
                p.dirty = true;
                self.unflushed.push(page);
            }

            drop(pages);
            remaining -= chunk;
            offset = 0;
            page += 1;
            self.trim_provider_cache(None);
        }
        Ok(())
    }

    /// Finds the first index of `value` at or after `position`.
    pub(crate) fn index_of(
        &self,
        value: bool,
        position: u64,
    ) -> Result<Option<u64>, HypercoreError> {
        let result = self.index_of_untrimmed(value, position);
        self.trim_provider_cache(None);
        result
    }

    fn index_of_untrimmed(
        &self,
        value: bool,
        position: u64,
    ) -> Result<Option<u64>, HypercoreError> {
        self.ensure_all_loaded()?;
        let page_bits = DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let first_page = position / page_bits;
        let first_index = (position % page_bits) as u32;
        let pages = self.pages.borrow();

        if value {
            if let Some(page) = pages.get(&first_page)
                && let Some(index) = page.index_of(true, first_index)
            {
                return Ok(Some(first_page * page_bits + index as u64));
            }

            for (&page_index, page) in pages.range((Excluded(first_page), Unbounded)) {
                if let Some(index) = page.index_of(true, 0) {
                    return Ok(Some(page_index * page_bits + index as u64));
                }
            }
            return Ok(None);
        }

        match pages.get(&first_page) {
            None => return Ok(Some(position)),
            Some(page) => {
                if let Some(index) = page.index_of(false, first_index) {
                    return Ok(Some(first_page * page_bits + index as u64));
                }
            }
        }

        let mut expected_page = first_page + 1;
        for (&page_index, page) in pages.range(expected_page..) {
            if page_index != expected_page {
                return Ok(expected_page.checked_mul(page_bits));
            }
            if let Some(index) = page.index_of(false, 0) {
                return Ok(Some(page_index * page_bits + index as u64));
            }
            expected_page += 1;
        }
        Ok(expected_page.checked_mul(page_bits))
    }

    /// Finds the last index of `value` at or before `position`.
    pub(crate) fn last_index_of(
        &self,
        value: bool,
        position: u64,
    ) -> Result<Option<u64>, HypercoreError> {
        let result = self.last_index_of_untrimmed(value, position);
        self.trim_provider_cache(None);
        result
    }

    fn last_index_of_untrimmed(
        &self,
        value: bool,
        position: u64,
    ) -> Result<Option<u64>, HypercoreError> {
        self.ensure_all_loaded()?;
        let page_bits = DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let first_page = position / page_bits;
        let first_index = (position % page_bits) as u32;
        let pages = self.pages.borrow();

        if value {
            if let Some(page) = pages.get(&first_page)
                && let Some(index) = page.last_index_of(true, first_index)
            {
                return Ok(Some(first_page * page_bits + index as u64));
            }
            for (&page_index, page) in pages.range(..first_page).rev() {
                if let Some(index) = page.last_index_of(true, DYNAMIC_BITFIELD_PAGE_SIZE as u32 - 1)
                {
                    return Ok(Some(page_index * page_bits + index as u64));
                }
            }
            return Ok(None);
        }

        match pages.get(&first_page) {
            None => return Ok(Some(position)),
            Some(page) => {
                if let Some(index) = page.last_index_of(false, first_index) {
                    return Ok(Some(first_page * page_bits + index as u64));
                }
            }
        }

        if first_page == 0 {
            return Ok(None);
        }
        let mut expected_page = first_page - 1;
        for (&page_index, page) in pages.range(..first_page).rev() {
            if page_index != expected_page {
                return Ok(Some((expected_page + 1) * page_bits - 1));
            }
            if let Some(index) = page.last_index_of(false, DYNAMIC_BITFIELD_PAGE_SIZE as u32 - 1) {
                return Ok(Some(page_index * page_bits + index as u64));
            }
            if expected_page == 0 {
                return Ok(None);
            }
            expected_page -= 1;
        }
        Ok(Some((expected_page + 1) * page_bits - 1))
    }

    /// Return true when every bit in `[start, end)` is set.
    pub(crate) fn has_range(&self, start: u64, end: u64) -> Result<bool, HypercoreError> {
        Ok(start >= end
            || self
                .index_of(false, start)?
                .is_none_or(|index| index >= end))
    }

    /// Count locally available blocks in `[start, end)` without scanning absent pages.
    pub(crate) fn count(&self, start: u64, end: u64) -> Result<u64, HypercoreError> {
        let result = self.count_untrimmed(start, end);
        self.trim_provider_cache(None);
        result
    }

    fn count_untrimmed(&self, start: u64, end: u64) -> Result<u64, HypercoreError> {
        if start >= end {
            return Ok(0);
        }
        self.ensure_all_loaded()?;

        let page_bits = DYNAMIC_BITFIELD_PAGE_SIZE as u64;
        let first_page = start / page_bits;
        let last_page = (end - 1) / page_bits;
        let mut total = 0;

        for (&page_index, page) in self.pages.borrow().range(first_page..=last_page) {
            let page_start = page_index * page_bits;
            let lo = start.saturating_sub(page_start).min(page_bits);
            let hi = end.saturating_sub(page_start).min(page_bits);
            total += page.count(lo as u32, (hi - lo) as u32);
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_value_range(bitfield: &DynamicBitfield, start: u64, length: u64, value: bool) {
        for i in start..start + length {
            assert_eq!(bitfield.get(i).unwrap(), value);
        }
    }

    fn get_dynamic_bitfield() -> DynamicBitfield {
        match DynamicBitfield::open(Some(StoreInfo::new_content(Store::Bitfield, 0, &[]))).unwrap()
        {
            Either::Left(_) => panic!("Could not open bitfield"),
            Either::Right(bitfield) => bitfield,
        }
    }

    #[derive(Debug)]
    struct TestPageProvider {
        pages: BTreeMap<u64, Vec<u8>>,
    }

    impl BitfieldPageProvider for TestPageProvider {
        fn load_page(&self, page: u64) -> Result<Option<Vec<u8>>, HypercoreError> {
            Ok(self.pages.get(&page).cloned())
        }

        fn load_all_pages(&self) -> Result<Vec<(u64, Vec<u8>)>, HypercoreError> {
            Ok(self
                .pages
                .iter()
                .map(|(&page, data)| (page, data.clone()))
                .collect())
        }
    }

    #[test]
    fn provider_read_cache_is_bounded_without_evicting_dirty_pages() {
        let mut pages = BTreeMap::new();
        for page in 0..(PROVIDER_CLEAN_PAGE_CACHE_MAX as u64 + 80) {
            let mut data = vec![0; FIXED_BITFIELD_BYTES_LENGTH];
            data[0] = 1;
            pages.insert(page, data);
        }
        let provider = Arc::new(TestPageProvider { pages });
        let mut bitfield = DynamicBitfield::with_provider(Store::Bitfield, provider);

        for page in 0..(PROVIDER_CLEAN_PAGE_CACHE_MAX as u64 + 80) {
            assert!(
                bitfield
                    .get(page * DYNAMIC_BITFIELD_PAGE_SIZE as u64)
                    .unwrap()
            );
        }
        assert!(bitfield.pages.borrow().len() <= PROVIDER_CLEAN_PAGE_CACHE_MAX);

        let dirty_page = PROVIDER_CLEAN_PAGE_CACHE_MAX as u64 + 79;
        assert!(
            bitfield
                .set(dirty_page * DYNAMIC_BITFIELD_PAGE_SIZE as u64 + 1, true)
                .unwrap()
        );
        for page in 0..(PROVIDER_CLEAN_PAGE_CACHE_MAX as u64 + 80) {
            let _ = bitfield
                .get(page * DYNAMIC_BITFIELD_PAGE_SIZE as u64)
                .unwrap();
        }
        let cached = bitfield.pages.borrow();
        assert!(cached.get(&dirty_page).is_some_and(|page| page.dirty));
        assert!(
            cached.values().filter(|page| !page.dirty).count() <= PROVIDER_CLEAN_PAGE_CACHE_MAX
        );
    }

    #[test]
    fn flush_checkpoint_restores_dirty_pages_for_retry() {
        let mut bitfield = get_dynamic_bitfield();
        bitfield.set(7, true).unwrap();
        let checkpoint = bitfield.flush_checkpoint();
        let first = bitfield.flush();
        assert_eq!(first.len(), 1);
        assert!(bitfield.unflushed.is_empty());

        bitfield.restore_flush_checkpoint(checkpoint);
        let retry = bitfield.flush();
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].index, first[0].index);
        assert_eq!(retry[0].data.as_deref(), first[0].data.as_deref());
    }

    #[test]
    fn bitfield_dynamic_get_and_set() {
        let mut bitfield = get_dynamic_bitfield();
        assert_value_range(&bitfield, 0, 9, false);
        assert_eq!(bitfield.index_of(true, 0).unwrap(), None);
        assert_eq!(bitfield.index_of(false, 0).unwrap(), Some(0));
        assert_eq!(bitfield.last_index_of(true, 9).unwrap(), None);
        assert_eq!(bitfield.last_index_of(false, 9).unwrap(), Some(9));
        assert_eq!(bitfield.index_of(true, 10000000).unwrap(), None);
        assert_eq!(bitfield.index_of(false, 10000000).unwrap(), Some(10000000));
        assert_eq!(bitfield.last_index_of(true, 10000000).unwrap(), None);
        assert_eq!(
            bitfield.last_index_of(false, 10000000).unwrap(),
            Some(10000000)
        );

        bitfield.set(0, true).unwrap();
        assert!(bitfield.get(0).unwrap());
        assert_eq!(bitfield.index_of(true, 0).unwrap(), Some(0));
        assert_eq!(bitfield.index_of(false, 0).unwrap(), Some(1));
        assert_eq!(bitfield.last_index_of(true, 9).unwrap(), Some(0));
        assert_eq!(bitfield.last_index_of(false, 9).unwrap(), Some(9));
        assert_eq!(bitfield.last_index_of(true, 10000000).unwrap(), Some(0));
        assert_eq!(
            bitfield.last_index_of(false, 10000000).unwrap(),
            Some(10000000)
        );

        assert_value_range(&bitfield, 1, 63, false);
        bitfield.set(31, true).unwrap();
        assert!(bitfield.get(31).unwrap());

        assert_value_range(&bitfield, 32, 32, false);
        assert!(!bitfield.get(32).unwrap());
        bitfield.set(32, true).unwrap();
        assert!(bitfield.get(32).unwrap());
        assert_value_range(&bitfield, 33, 31, false);

        assert_value_range(&bitfield, 32760, 8, false);
        assert!(!bitfield.get(32767).unwrap());
        bitfield.set(32767, true).unwrap();
        assert!(bitfield.get(32767).unwrap());
        assert_value_range(&bitfield, 32760, 7, false);

        // Now for over one fixed bitfield values
        bitfield.set(32768, true).unwrap();
        assert_value_range(&bitfield, 32767, 2, true);
        assert_value_range(&bitfield, 32769, 9, false);

        bitfield.set(10000000, true).unwrap();
        assert!(bitfield.get(10000000).unwrap());
        assert_value_range(&bitfield, 9999990, 10, false);
        assert_value_range(&bitfield, 10000001, 9, false);
        assert_eq!(bitfield.index_of(false, 32767).unwrap(), Some(32769));
        assert_eq!(bitfield.index_of(true, 32769).unwrap(), Some(10000000));
        assert_eq!(bitfield.last_index_of(true, 9999999).unwrap(), Some(32768));
    }

    #[test]
    fn range_past_u64_max_is_rejected() {
        let mut bitfield = get_dynamic_bitfield();
        assert!(bitfield.set_range(u64::MAX, 2, true).is_err());
    }

    #[test]
    fn corrupt_store_info_is_rejected() {
        let missing_size = StoreInfo {
            store: Store::Bitfield,
            info_type: StoreInfoType::Size,
            index: 0,
            length: None,
            data: None,
            miss: false,
        };
        assert!(DynamicBitfield::open(Some(missing_size)).is_err());

        let missing_data = StoreInfo {
            store: Store::Bitfield,
            info_type: StoreInfoType::Content,
            index: 0,
            length: None,
            data: None,
            miss: false,
        };
        assert!(DynamicBitfield::open(Some(missing_data)).is_err());
    }

    #[test]
    fn next_clear_bit_after_u64_max_does_not_overflow() {
        let mut bitfield = get_dynamic_bitfield();
        assert!(bitfield.set(u64::MAX, true).unwrap());
        assert_eq!(bitfield.index_of(false, u64::MAX).unwrap(), None);
        assert_eq!(bitfield.index_of(true, u64::MAX).unwrap(), Some(u64::MAX));
    }

    #[test]
    fn resumed_pages_are_aligned_to_4096_bytes() {
        let mut bitfield = get_dynamic_bitfield();
        bitfield.set(1, true).unwrap();
        bitfield
            .set(DYNAMIC_BITFIELD_PAGE_SIZE as u64 + 7, true)
            .unwrap();
        bitfield
            .set(DYNAMIC_BITFIELD_PAGE_SIZE as u64 * 2 + 19, true)
            .unwrap();

        let infos = bitfield.flush();
        assert_eq!(infos.len(), 3);

        let mut data = vec![0u8; FIXED_BITFIELD_BYTES_LENGTH * 3];
        for info in infos.iter() {
            let offset = usize::try_from(info.index).unwrap();
            let bytes = info.data.as_ref().unwrap();
            data[offset..offset + bytes.len()].copy_from_slice(bytes);
        }

        let resumed =
            match DynamicBitfield::open(Some(StoreInfo::new_content(Store::Bitfield, 0, &data)))
                .unwrap()
            {
                Either::Right(bitfield) => bitfield,
                Either::Left(_) => panic!("content should resume immediately"),
            };
        assert!(resumed.get(1).unwrap());
        assert!(resumed.get(DYNAMIC_BITFIELD_PAGE_SIZE as u64 + 7).unwrap());
        assert!(
            resumed
                .get(DYNAMIC_BITFIELD_PAGE_SIZE as u64 * 2 + 19)
                .unwrap()
        );
        assert!(!resumed.get(DYNAMIC_BITFIELD_PAGE_SIZE as u64 + 8).unwrap());
    }

    #[test]
    fn bitfield_dynamic_set_range() {
        let mut bitfield = get_dynamic_bitfield();
        bitfield.set_range(0, 2, true).unwrap();
        assert_value_range(&bitfield, 0, 2, true);
        assert_value_range(&bitfield, 3, 61, false);

        bitfield.set_range(2, 3, true).unwrap();
        assert_value_range(&bitfield, 0, 5, true);
        assert_value_range(&bitfield, 5, 59, false);

        bitfield.set_range(1, 3, false).unwrap();
        assert!(bitfield.get(0).unwrap());
        assert_value_range(&bitfield, 1, 3, false);
        assert_value_range(&bitfield, 4, 1, true);
        assert_value_range(&bitfield, 5, 59, false);

        bitfield.set_range(30, 30070, true).unwrap();
        assert_value_range(&bitfield, 5, 25, false);
        assert_value_range(&bitfield, 30, 100, true);
        assert_value_range(&bitfield, 30050, 50, true);
        assert_value_range(&bitfield, 31000, 50, false);

        bitfield.set_range(32750, 18, true).unwrap();
        assert_value_range(&bitfield, 32750, 18, true);

        bitfield.set_range(32765, 3, false).unwrap();
        assert_value_range(&bitfield, 32750, 15, true);
        assert_value_range(&bitfield, 32765, 3, false);

        // Now for over one fixed bitfield values
        bitfield.set_range(32765, 15, true).unwrap();
        assert_value_range(&bitfield, 32765, 15, true);
        assert_value_range(&bitfield, 32780, 9, false);
        bitfield.set_range(32766, 3, false).unwrap();
        assert_value_range(&bitfield, 32766, 3, false);

        bitfield.set_range(10000000, 50, true).unwrap();
        assert_value_range(&bitfield, 9999990, 9, false);
        assert_value_range(&bitfield, 10000050, 9, false);
        assert_eq!(bitfield.index_of(true, 32780).unwrap(), Some(10000000));
        bitfield.set_range(0, 32780, false).unwrap();
        // Manufacture empty pages to test sorting
        bitfield.set(900000, true).unwrap();
        bitfield.set(900000, false).unwrap();
        bitfield.set(300000, true).unwrap();
        bitfield.set(300000, false).unwrap();
        bitfield.set(200000, true).unwrap();
        bitfield.set(200000, false).unwrap();
        bitfield.set(500000, true).unwrap();
        bitfield.set(500000, false).unwrap();
        bitfield.set(100000, true).unwrap();
        bitfield.set(100000, false).unwrap();
        bitfield.set(700000, true).unwrap();
        bitfield.set(700000, false).unwrap();
        assert_eq!(bitfield.index_of(true, 0).unwrap(), Some(10000000));
        assert_eq!(bitfield.last_index_of(true, 9999999).unwrap(), None);

        bitfield.set_range(10000010, 10, false).unwrap();
        assert_value_range(&bitfield, 10000000, 10, true);
        assert_value_range(&bitfield, 10000010, 10, false);
        assert_value_range(&bitfield, 10000020, 30, true);
        assert_value_range(&bitfield, 10000050, 9, false);
    }
}
