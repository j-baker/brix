//! A fixed-size set of small numbers that can be searched from both ends.

use std::ops::Range;

pub(super) struct Bits(Box<[u64]>);

/// The words that `run` touches, with the bits it covers in each.
fn words(run: Range<usize>) -> impl DoubleEndedIterator<Item = (usize, u64)> {
    let indices = if run.is_empty() {
        0..0
    } else {
        run.start / 64..run.end.div_ceil(64)
    };
    indices.map(move |index| {
        let low = run.start.saturating_sub(index * 64);
        let high = (run.end - index * 64).min(64);
        (index, (u64::MAX >> (64 - (high - low))) << low)
    })
}

impl Bits {
    pub fn new(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)].into_boxed_slice())
    }

    pub fn set(&mut self, run: Range<usize>, value: bool) {
        for (index, mask) in words(run) {
            if value {
                self.0[index] |= mask;
            } else {
                self.0[index] &= !mask;
            }
        }
    }

    /// The bits of `mask` in one word that have this value.
    fn matches(&self, (index, mask): (usize, u64), value: bool) -> Option<(usize, u64)> {
        let word = if value { self.0[index] } else { !self.0[index] };
        let found = word & mask;
        (found != 0).then_some((index, found))
    }

    pub fn first(&self, within: Range<usize>, value: bool) -> Option<usize> {
        let (index, found) = words(within).find_map(|word| self.matches(word, value))?;
        Some(index * 64 + found.trailing_zeros() as usize)
    }

    pub fn last(&self, within: Range<usize>, value: bool) -> Option<usize> {
        let (index, found) = words(within)
            .rev()
            .find_map(|word| self.matches(word, value))?;
        Some(index * 64 + 63 - found.leading_zeros() as usize)
    }

    /// The first unbroken run of set bits.
    pub fn first_run(&self, within: Range<usize>) -> Option<Range<usize>> {
        let start = self.first(within.clone(), true)?;
        let end = self.first(start..within.end, false).unwrap_or(within.end);
        Some(start..end)
    }

    pub fn count(&self, within: Range<usize>) -> usize {
        words(within)
            .map(|(index, mask)| (self.0[index] & mask).count_ones() as usize)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every operation, for every run in three words, against a plain `Vec`.
    #[test]
    fn agrees_with_a_list_of_bools() {
        const LEN: usize = 3 * 64;
        for start in 0..=LEN {
            for end in start..=LEN {
                let mut bits = Bits::new(LEN);
                bits.set(start..end, true);
                let set: Vec<bool> = (0..LEN).map(|i| (start..end).contains(&i)).collect();
                for within in [0..LEN, 1..LEN - 1, 63..65, 64..128, 70..70] {
                    for value in [false, true] {
                        let mut found = within.clone().filter(|&i| set[i] == value);
                        assert_eq!(bits.first(within.clone(), value), found.clone().next());
                        assert_eq!(bits.last(within.clone(), value), found.next_back());
                    }
                }
                for within in [0..LEN, 1..LEN - 1, 63..65, 64..128, 70..70] {
                    let count = within.clone().filter(|&i| set[i]).count();
                    assert_eq!(bits.count(within), count);
                }
                let run = (start != end).then_some(start..end);
                assert_eq!(bits.first_run(0..LEN), run);
                bits.set(start..end, false);
                assert_eq!(bits.first(0..LEN, true), None);
            }
        }
    }
}
