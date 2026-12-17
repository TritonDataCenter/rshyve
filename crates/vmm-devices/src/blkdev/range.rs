// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

/// A disk extent with a representable exclusive end in bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ByteRange {
    offset: u64,
    end: u64,
}

impl ByteRange {
    pub fn new(offset: u64, len: u64) -> Option<Self> {
        Some(Self {
            offset,
            end: offset.checked_add(len)?,
        })
    }

    /// Convert guest block units after checking the device's published limit.
    pub fn from_blocks(
        first: u64,
        count: u64,
        block_bytes: u64,
        total_blocks: u64,
    ) -> Option<Self> {
        if block_bytes == 0 || first.checked_add(count)? > total_blocks {
            return None;
        }
        Self::new(
            first.checked_mul(block_bytes)?,
            count.checked_mul(block_bytes)?,
        )
    }

    pub fn offset(self) -> u64 {
        self.offset
    }
    pub fn end(self) -> u64 {
        self.end
    }
    pub fn len(self) -> u64 {
        self.end - self.offset
    }
    pub fn is_empty(self) -> bool {
        self.end == self.offset
    }

    pub fn is_aligned(self, alignment: u64) -> bool {
        self.offset.is_multiple_of(alignment)
            && self.end.is_multiple_of(alignment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_ranges_end_at_capacity_without_rounding() {
        let r = ByteRange::from_blocks(3, 2, 4096, 5).unwrap();
        assert_eq!((r.offset(), r.len(), r.end()), (12288, 8192, 20480));
        assert!(r.is_aligned(4096));
        assert!(!r.is_aligned(8192));
        assert!(ByteRange::from_blocks(5, 0, 512, 5).unwrap().is_empty());
        assert!(ByteRange::from_blocks(5, 1, 512, 5).is_none());
        assert!(ByteRange::from_blocks(6, 0, 512, 5).is_none());
    }

    #[test]
    fn invalid_units_and_overflow_never_make_a_range() {
        let max = u64::MAX;
        for (first, count, unit) in [
            (0, 1, 0),
            (max, 1, 1),
            (max, 0, 2),
            (0, max, 2),
            (max / 512, 1, 512),
        ] {
            assert!(ByteRange::from_blocks(first, count, unit, max).is_none());
        }
    }
}
