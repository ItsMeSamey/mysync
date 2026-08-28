pub(crate) const FIXED_BITFIELD_LENGTH: usize = 1024;
pub(crate) const FIXED_BITFIELD_BYTES_LENGTH: usize = FIXED_BITFIELD_LENGTH * 4;
pub(crate) const FIXED_BITFIELD_BITS_LENGTH: usize = FIXED_BITFIELD_BYTES_LENGTH * 8;
// u32 has 4 bytes and a byte has 8 bits
const FIXED_BITFIELD_BITS_PER_ELEM: u32 = 4 * 8;

/// Fixed size bitfield
/// see:
/// https://github.com/holepunchto/bits-to-bytes/blob/main/index.js
/// for implementations.
/// One 32,768-bit availability page. `DynamicBitfield` keeps pages sparse;
/// Hypercore JS additionally groups pages into in-memory search segments, which
/// does not change the persisted page representation.
#[derive(Debug, Clone)]
pub(crate) struct FixedBitfield {
    pub(crate) dirty: bool,
    bitfield: [u32; FIXED_BITFIELD_LENGTH],
}

impl FixedBitfield {
    pub(crate) fn new() -> Self {
        Self {
            dirty: false,
            bitfield: [0; FIXED_BITFIELD_LENGTH],
        }
    }

    pub(crate) fn from_data(data_index: usize, data: &[u8]) -> Self {
        let mut bitfield = [0; FIXED_BITFIELD_LENGTH];
        if data.len() >= data_index + 4 {
            let mut i = data_index;
            let limit = std::cmp::min(data_index + FIXED_BITFIELD_BYTES_LENGTH, data.len()) - 4;
            while i <= limit {
                let value: u32 = (data[i] as u32)
                    | ((data[i + 1] as u32) << 8)
                    | ((data[i + 2] as u32) << 16)
                    | ((data[i + 3] as u32) << 24);
                bitfield[(i - data_index) / 4] = value;
                i += 4;
            }
        }
        Self {
            dirty: false,
            bitfield,
        }
    }

    pub(crate) fn to_bytes(&self) -> Box<[u8]> {
        let mut data: [u8; FIXED_BITFIELD_BYTES_LENGTH] = [0; FIXED_BITFIELD_BYTES_LENGTH];
        let mut i = 0;
        for elem in self.bitfield {
            let bytes = &elem.to_le_bytes();
            data[i] = bytes[0];
            data[i + 1] = bytes[1];
            data[i + 2] = bytes[2];
            data[i + 3] = bytes[3];
            i += 4;
        }
        data.into()
    }

    #[cfg(feature = "replication")]
    #[inline]
    pub(crate) fn word(&self, index: usize) -> u32 {
        self.bitfield[index]
    }

    pub(crate) fn get(&self, index: u32) -> bool {
        if index >= FIXED_BITFIELD_BITS_LENGTH as u32 {
            return false;
        }
        let n = FIXED_BITFIELD_BITS_PER_ELEM;
        let offset = index & (n - 1);
        let i = ((index - offset) / n) as usize;
        self.bitfield[i] & (1 << offset) != 0
    }

    pub(crate) fn set(&mut self, index: u32, value: bool) -> bool {
        if index >= FIXED_BITFIELD_BITS_LENGTH as u32 {
            return false;
        }
        let n = FIXED_BITFIELD_BITS_PER_ELEM;
        let offset = index & (n - 1);
        let i = ((index - offset) / n) as usize;
        let mask = 1 << offset;

        if value {
            if (self.bitfield[i] & mask) != 0 {
                return false;
            }
        } else if (self.bitfield[i] & mask) == 0 {
            return false;
        }
        self.bitfield[i] ^= mask;
        true
    }

    pub(crate) fn set_range(&mut self, start: u32, length: u32, value: bool) -> bool {
        let Some(end) = start.checked_add(length) else {
            return false;
        };
        if start > FIXED_BITFIELD_BITS_LENGTH as u32 || end > FIXED_BITFIELD_BITS_LENGTH as u32 {
            return false;
        }
        let n = FIXED_BITFIELD_BITS_PER_ELEM;

        let mut remaining = i64::from(end) - i64::from(start);
        let mut offset = start & (n - 1);
        let mut i = ((start - offset) / n) as usize;

        let mut changed = false;

        while remaining > 0 {
            let base: u32 = 2;
            let power = std::cmp::min(remaining, i64::from(n - offset)) as u32;
            let mask_seed = if power == 32 {
                // Go directly to this maximum value as the below
                // calculation overflows as 1 is subtracted after
                // the power.
                u32::MAX
            } else {
                base.pow(power) - 1
            };
            let mask: u32 = mask_seed << offset;

            if value {
                if (self.bitfield[i] & mask) != mask {
                    self.bitfield[i] |= mask;
                    changed = true;
                }
            } else if (self.bitfield[i] & mask) != 0 {
                self.bitfield[i] &= !mask;
                changed = true;
            }

            remaining -= (n - offset) as i64;
            offset = 0;
            i += 1;
        }

        changed
    }

    /// Finds the first index of `value` at or after `position`.
    pub(crate) fn index_of(&self, value: bool, position: u32) -> Option<u32> {
        if position >= FIXED_BITFIELD_BITS_LENGTH as u32 {
            return None;
        }

        let mut word = (position / 32) as usize;
        let bit = position & 31;
        let mut candidate = if value {
            self.bitfield[word]
        } else {
            !self.bitfield[word]
        };
        candidate &= u32::MAX << bit;

        loop {
            if candidate != 0 {
                return Some(word as u32 * 32 + candidate.trailing_zeros());
            }
            word += 1;
            if word == FIXED_BITFIELD_LENGTH {
                return None;
            }
            candidate = if value {
                self.bitfield[word]
            } else {
                !self.bitfield[word]
            };
        }
    }

    /// Finds the last index of `value` at or before `position`.
    pub(crate) fn last_index_of(&self, value: bool, position: u32) -> Option<u32> {
        if FIXED_BITFIELD_BITS_LENGTH == 0 {
            return None;
        }

        let position = position.min(FIXED_BITFIELD_BITS_LENGTH as u32 - 1);
        let mut word = (position / 32) as usize;
        let bit = position & 31;
        let mut candidate = if value {
            self.bitfield[word]
        } else {
            !self.bitfield[word]
        };
        let mask = if bit == 31 {
            u32::MAX
        } else {
            (1u32 << (bit + 1)) - 1
        };
        candidate &= mask;

        loop {
            if candidate != 0 {
                return Some(word as u32 * 32 + (31 - candidate.leading_zeros()));
            }
            if word == 0 {
                return None;
            }
            word -= 1;
            candidate = if value {
                self.bitfield[word]
            } else {
                !self.bitfield[word]
            };
        }
    }

    /// Count set bits in `[start, start + length)`.
    pub(crate) fn count(&self, start: u32, length: u32) -> u64 {
        if length == 0 || start >= FIXED_BITFIELD_BITS_LENGTH as u32 {
            return 0;
        }
        let end = start
            .checked_add(length)
            .unwrap_or(u32::MAX)
            .min(FIXED_BITFIELD_BITS_LENGTH as u32);
        let mut word = (start / 32) as usize;
        let last_word = ((end - 1) / 32) as usize;
        let mut total = 0u64;

        while word <= last_word {
            let word_start = word as u32 * 32;
            let lo = start.saturating_sub(word_start).min(32);
            let hi = end.saturating_sub(word_start).min(32);
            let low_mask = if lo == 0 { u32::MAX } else { u32::MAX << lo };
            let high_mask = if hi == 32 { u32::MAX } else { (1u32 << hi) - 1 };
            total += (self.bitfield[word] & low_mask & high_mask).count_ones() as u64;
            word += 1;
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_value_range(bitfield: &FixedBitfield, start: u32, length: u32, value: bool) {
        for i in start..start + length {
            assert_eq!(bitfield.get(i), value);
        }
    }

    #[test]
    fn bitfield_fixed_get_and_set() {
        let mut bitfield = FixedBitfield::new();
        assert_value_range(&bitfield, 0, 9, false);
        assert_eq!(bitfield.index_of(true, 0), None);
        assert_eq!(bitfield.index_of(false, 0), Some(0));
        assert_eq!(bitfield.last_index_of(true, 9), None);
        assert_eq!(bitfield.last_index_of(false, 9), Some(9));

        bitfield.set(0, true);
        assert!(bitfield.get(0));
        assert_eq!(bitfield.index_of(true, 0), Some(0));
        assert_eq!(bitfield.index_of(false, 0), Some(1));
        assert_eq!(bitfield.last_index_of(true, 9), Some(0));
        assert_eq!(bitfield.last_index_of(false, 9), Some(9));
        assert_eq!(bitfield.last_index_of(false, 0), None);

        assert_value_range(&bitfield, 1, 63, false);
        bitfield.set(31, true);
        assert!(bitfield.get(31));
        assert_eq!(bitfield.index_of(true, 1), Some(31));
        assert_eq!(bitfield.index_of(false, 31), Some(32));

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
        assert_eq!(bitfield.index_of(true, 33), Some(32767));
        assert_eq!(bitfield.last_index_of(true, 9), Some(0));
        assert_eq!(bitfield.last_index_of(true, 32766), Some(32));
    }

    #[test]
    fn bitfield_fixed_set_range() {
        let mut bitfield = FixedBitfield::new();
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
        assert_eq!(bitfield.index_of(true, 20), Some(30));
        assert_eq!(bitfield.index_of(false, 30), Some(30100));
        assert_eq!(bitfield.last_index_of(true, 32000), Some(30099));
        assert_eq!(bitfield.last_index_of(false, 30099), Some(29));

        bitfield.set_range(32750, 18, true);
        assert_value_range(&bitfield, 32750, 18, true);

        bitfield.set_range(32765, 3, false);
        assert_value_range(&bitfield, 32750, 15, true);
        assert_value_range(&bitfield, 32765, 3, false);
    }
}
