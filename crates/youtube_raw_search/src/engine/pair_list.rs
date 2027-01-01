//! The lines or titles in which one pair of common words is adjacent, each with
//! the position where the pair first ends.
//!
//! Schemas 7 to 10 wrote two varints per posting, so at least two bytes. An end
//! needs five bits, and an Elias-Fano list stores randomly spread IDs in about half
//! a bit each more than the least possible. With `low_bits` chosen so that about one ID falls
//! in each step of `2^low_bits`, a list holds:
//!
//! - one byte, `end_bits`: the width of an end position, chosen per list;
//! - the high part of every ID in unary: the set bit number `i` is at
//!   `i + (ID >> low_bits)`, so the clear bits count steps;
//! - a field per ID, `low_bits` of the ID and above them its end less one;
//! - the index and end (32 bits each) of every posting whose field has all end
//!   bits set, because its end does not fit.
//!
//! A search looks up the lines it already matched, in order. Counting the clear
//! bits of a word passes 64 bits of IDs that end before the next wanted line
//! without reading them, and the field of any posting is at a known place.

use super::bigram::BigramPosting;
use crate::{
    Error, Result,
    format::{read_u32, widen},
};

/// With `low_bits` below 32, a field and its bit offset fit 64 bits.
const MAX_END_BITS: u32 = 8;
const LISTED_BYTES: usize = 8;
const WORD_BYTES: usize = 8;

#[cold]
#[inline(never)]
fn corrupt(message: &str) -> Error {
    Error::Corrupt(message.to_string())
}

/// How many low bits of an ID are stored as they are.
fn low_bits(universe: u32, len: u32) -> u32 {
    universe
        .checked_div(len)
        .and_then(u32::checked_ilog2)
        .unwrap_or(0)
}

/// The bytes that hold `bits` bits.
fn bytes_for(bits: u64) -> Result<usize> {
    usize::try_from(bits.div_ceil(8)).map_err(|_| corrupt("pair list length overflows"))
}

const fn mask(bits: u32) -> u64 {
    !u64::MAX.unbounded_shl(bits)
}

/// The bytes from `offset` as a little-endian number, zero past the end.
#[inline]
fn word_at(bytes: &[u8], offset: usize) -> u64 {
    let bytes = bytes.get(offset..).unwrap_or_default();
    bytes
        .first_chunk::<WORD_BYTES>()
        .map_or_else(|| last_word(bytes), |word| u64::from_le_bytes(*word))
}

#[cold]
#[inline(never)]
fn last_word(bytes: &[u8]) -> u64 {
    let bytes = bytes.iter().rev();
    bytes.fold(0, |word, byte| word << 8 | u64::from(*byte))
}

/// One list, its parts located and measured.
#[derive(Clone, Copy)]
pub(super) struct PairList<'a> {
    high: &'a [u8],
    fields: &'a [u8],
    listed: &'a [u8],
    len: u32,
    universe: u32,
    low_bits: u32,
    end_bits: u32,
}

impl<'a> PairList<'a> {
    pub(super) fn new(bytes: &'a [u8], len: u32, universe: u32) -> Result<Self> {
        let (&end_bits, bytes) = bytes
            .split_first()
            .ok_or_else(|| corrupt("pair list is empty"))?;
        let end_bits = u32::from(end_bits);
        if end_bits > MAX_END_BITS || len == 0 || len > universe {
            return Err(corrupt("pair list has an invalid header"));
        }
        let low_bits = low_bits(universe, len);
        let high_bytes = bytes_for(high_bits(universe, len, low_bits))?;
        let field_bytes = bytes_for(field_bits(len, low_bits, end_bits))?;
        let split = bytes
            .split_at_checked(high_bytes)
            .and_then(|(high, rest)| Some((high, rest.split_at_checked(field_bytes)?)));
        let Some((high, (fields, listed))) = split else {
            return Err(corrupt("pair list is truncated"));
        };
        if !listed.len().is_multiple_of(LISTED_BYTES) {
            return Err(corrupt("pair list has a partial entry"));
        }
        Ok(Self {
            high,
            fields,
            listed,
            len,
            universe,
            low_bits,
            end_bits,
        })
    }

    /// The field of posting `index`: its end less one, above its low bits.
    #[inline]
    fn field(&self, index: u32) -> u64 {
        let width = self.low_bits.wrapping_add(self.end_bits);
        let bit = u64::from(index).wrapping_mul(width.into());
        // `bit / 8` is inside the list, whose length is a `usize`.
        let word = word_at(self.fields, usize::try_from(bit / 8).unwrap_or(usize::MAX));
        (word >> (bit % 8)) & mask(width)
    }

    fn end(&self, index: u32, field: u64) -> Result<u32> {
        let stored = field >> self.low_bits;
        if stored == mask(self.end_bits) {
            return self.listed_end(index);
        }
        Ok(u32::try_from(stored).unwrap_or(u32::MAX).saturating_add(1))
    }

    #[cold]
    #[inline(never)]
    fn listed_end(&self, index: u32) -> Result<u32> {
        let (entries, _) = self.listed.as_chunks::<LISTED_BYTES>();
        let number = |entry: &[u8; LISTED_BYTES], at| read_u32(entry, at).unwrap_or_default();
        entries
            .binary_search_by_key(&index, |entry| number(entry, 0))
            .ok()
            .and_then(|at| entries.get(at))
            .map(|entry| number(entry, 4))
            .filter(|end| *end > 0)
            .ok_or_else(|| corrupt("pair list is missing an end position"))
    }

    /// Calls `found` with the posting of every ID in `targets`, which ascend.
    pub(super) fn find(&self, targets: &[u32], mut found: impl FnMut(BigramPosting)) -> Result<()> {
        let mut targets = targets.iter().copied();
        let Some(mut target) = targets.next() else {
            return Ok(());
        };
        // Set and clear bits before `word`: postings, and steps of the high part.
        let (mut index, mut step) = (0_u32, 0_u32);
        for offset in (0..self.high.len()).step_by(WORD_BYTES) {
            let mut word = word_at(self.high, offset);
            let ones = word.count_ones();
            let next_step = step.wrapping_add(u64::BITS.wrapping_sub(ones));
            if next_step < target >> self.low_bits {
                (index, step) = (index.wrapping_add(ones), next_step);
                continue;
            }
            // A set bit at `place` is posting `index`; the bits before it that
            // are not postings are steps.
            let base = step.wrapping_add(index);
            while word != 0 {
                let high = base.wrapping_add(word.trailing_zeros()).wrapping_sub(index);
                word &= word.wrapping_sub(1);
                let posting = index;
                index = index.wrapping_add(1);
                if high < target >> self.low_bits {
                    continue;
                }
                let field = self.field(posting);
                let document = u64::from(high) << self.low_bits | field & mask(self.low_bits);
                while u64::from(target) < document {
                    match targets.next() {
                        Some(next) => target = next,
                        None => return Ok(()),
                    }
                }
                if u64::from(target) == document {
                    if posting >= self.len {
                        return Err(corrupt("pair list has too many postings"));
                    }
                    found(BigramPosting {
                        document: target,
                        earliest_end_offset: self.end(posting, field)?,
                    });
                }
            }
            step = next_step;
        }
        if index == self.len {
            Ok(())
        } else {
            Err(corrupt("pair list does not hold the postings it declares"))
        }
    }

    /// Every posting, checked to ascend inside the universe and to use every
    /// listed end. A search does not check this; comparing generations does.
    pub(super) fn postings(&self) -> Result<Vec<BigramPosting>> {
        let mut postings = Vec::new();
        let (mut previous, mut listed) = (None, 0_usize);
        for offset in (0..self.high.len()).step_by(WORD_BYTES) {
            let mut word = word_at(self.high, offset);
            let bit = u64::try_from(offset)
                .map_err(|_| corrupt("pair list length overflows"))?
                .saturating_mul(8);
            while word != 0 {
                let index = u32::try_from(postings.len())
                    .ok()
                    .filter(|index| *index < self.len)
                    .ok_or_else(|| corrupt("pair list has too many postings"))?;
                let high = bit
                    .saturating_add(word.trailing_zeros().into())
                    .saturating_sub(index.into());
                word &= word.wrapping_sub(1);
                let field = self.field(index);
                let document = high << self.low_bits | field & mask(self.low_bits);
                let document = u32::try_from(document)
                    .ok()
                    .filter(|document| *document < self.universe && previous < Some(*document))
                    .ok_or_else(|| corrupt("pair list identifiers do not ascend in bounds"))?;
                previous = Some(document);
                if field >> self.low_bits == mask(self.end_bits) {
                    listed = listed.saturating_add(LISTED_BYTES);
                }
                postings.push(BigramPosting {
                    document,
                    earliest_end_offset: self.end(index, field)?,
                });
            }
        }
        if postings.len() == widen(self.len) && listed == self.listed.len() {
            Ok(postings)
        } else {
            Err(corrupt("pair list does not hold the postings it declares"))
        }
    }
}

/// A set bit per posting and a clear bit per step that any ID can have.
fn high_bits(universe: u32, len: u32, low_bits: u32) -> u64 {
    u64::from(len).saturating_add(u64::from(universe.saturating_sub(1) >> low_bits))
}

fn field_bits(len: u32, low_bits: u32, end_bits: u32) -> u64 {
    u64::from(len).saturating_mul(low_bits.saturating_add(end_bits).into())
}

/// Whether an end is too large for `end_bits`.
fn is_listed(end: u32, end_bits: u32) -> bool {
    u64::from(end.saturating_sub(1)) >= mask(end_bits)
}

/// The width that makes the list shortest.
fn best_end_bits(postings: &[BigramPosting]) -> u32 {
    let size = |end_bits: u32| {
        let listed = postings
            .iter()
            .filter(|posting| is_listed(posting.earliest_end_offset, end_bits))
            .count();
        postings
            .len()
            .saturating_mul(widen(end_bits))
            .saturating_add(listed.saturating_mul(LISTED_BYTES * 8))
    };
    (0..=MAX_END_BITS)
        .min_by_key(|end_bits| size(*end_bits))
        .unwrap_or(MAX_END_BITS)
}

/// Encodes a list that `PairList::new` opens with the same `universe`. The
/// caller has checked that IDs ascend inside it and that no end is zero.
pub(super) fn encode(postings: &[BigramPosting], universe: u32) -> Result<Vec<u8>> {
    let len = u32::try_from(postings.len())
        .ok()
        .filter(|len| *len > 0)
        .ok_or_else(|| {
            Error::InvalidInput("a pair list needs 1 to 4 billion postings".to_string())
        })?;
    let (low_bits, end_bits) = (low_bits(universe, len), best_end_bits(postings));
    let mut high = BitWriter::with_bits(high_bits(universe, len, low_bits))?;
    let mut fields = BitWriter::with_bits(field_bits(len, low_bits, end_bits))?;
    let mut listed = Vec::new();
    let width = low_bits.saturating_add(end_bits);
    for (index, posting) in (0_u32..).zip(postings) {
        let step = u64::from(posting.document >> low_bits);
        high.write(step.saturating_add(index.into()), 1);
        let end = if is_listed(posting.earliest_end_offset, end_bits) {
            listed.extend_from_slice(&index.to_le_bytes());
            listed.extend_from_slice(&posting.earliest_end_offset.to_le_bytes());
            mask(end_bits)
        } else {
            posting.earliest_end_offset.saturating_sub(1).into()
        };
        let field = end << low_bits | u64::from(posting.document) & mask(low_bits);
        fields.write(u64::from(index).saturating_mul(width.into()), field);
    }
    let mut encoded = vec![u8::try_from(end_bits).unwrap_or(u8::MAX)];
    encoded.append(&mut high.bytes);
    encoded.append(&mut fields.bytes);
    encoded.append(&mut listed);
    Ok(encoded)
}

/// Zeroed bits of a known length, to set in any order.
struct BitWriter {
    bytes: Vec<u8>,
}

impl BitWriter {
    fn with_bits(bits: u64) -> Result<Self> {
        Ok(Self {
            bytes: vec![0; bytes_for(bits)?],
        })
    }

    /// Sets the bits of `number`, which has at most 57, from `bit` on.
    fn write(&mut self, bit: u64, number: u64) {
        let start = usize::try_from(bit / 8).unwrap_or(usize::MAX);
        let shifted = number << (bit % 8);
        let bytes = self.bytes.get_mut(start..).unwrap_or_default();
        for (byte, set) in bytes.iter_mut().zip(shifted.to_le_bytes()) {
            *byte |= set;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posting(document: u32, earliest_end_offset: u32) -> BigramPosting {
        BigramPosting {
            document,
            earliest_end_offset,
        }
    }

    fn numbers(seed: u64) -> impl FnMut(u32) -> u32 {
        let mut state = seed | 1;
        move |bound| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let number = u32::try_from(state >> 33).expect("31 bits");
            number.checked_rem(bound).expect("a bound")
        }
    }

    /// IDs at even distances, in clusters with long gaps, or all of them.
    fn sample(universe: u32, len: u32, clustered: bool, ends: u32) -> Vec<BigramPosting> {
        let mut next = numbers(u64::from(len) << 32 | u64::from(ends));
        let mut documents = std::collections::BTreeSet::new();
        while documents.len() < widen(len) {
            let start = next(universe);
            let run = if clustered { 40.min(len) } else { 1 };
            documents.extend((start..universe.min(start.saturating_add(run))).take(widen(run)));
        }
        let documents = documents.into_iter().take(widen(len));
        documents
            .map(|document| posting(document, next(ends).saturating_add(1)))
            .collect()
    }

    fn found(list: &PairList<'_>, targets: &[u32]) -> Result<Vec<BigramPosting>> {
        let mut postings = Vec::new();
        list.find(targets, |posting| postings.push(posting))?;
        Ok(postings)
    }

    #[test]
    fn a_small_list_has_the_documented_bytes() {
        // 16 IDs for 4 postings: two low bits, and ends of 1 to 3 in two more.
        let postings = [
            posting(0, 1),
            posting(5, 3),
            posting(6, 2),
            posting(15, 5_000),
        ];
        let encoded = encode(&postings, 16).expect("encode");
        // Steps 0, 1, 1 and 3, so bits 0, 2, 3 and 6 of 4 + 3.
        let high = 0b0100_1101;
        // Ends less one are 0, 2 and 1, and 3 for listed; low bits are 0 to 3.
        let fields = [0b1001_0000, 0b1111_0110];
        let mut expected = vec![2, high];
        expected.extend(fields);
        expected.extend([3, 0, 0, 0, 0x88, 0x13, 0, 0]);
        assert_eq!(encoded, expected);
    }

    #[test]
    fn every_shape_of_list_comes_back_whole_and_by_target() {
        for universe in [1, 2, 63, 64, 1_000, 70_000, 9_874_203, u32::MAX] {
            for len in [1, 2, 63, 64, 65, 500, 5_000] {
                if len > universe {
                    continue;
                }
                for (clustered, ends) in [(false, 12), (true, 12), (false, 1), (true, 90_000)] {
                    let postings = sample(universe, len, clustered, ends);
                    let encoded = encode(&postings, universe).expect("encode");
                    let list = PairList::new(&encoded, len, universe).expect("open");
                    let what = format!("{len} of {universe}, clustered {clustered}, ends {ends}");
                    assert_eq!(list.postings().expect("read"), postings, "{what}");

                    let all = postings.iter().map(|posting| posting.document);
                    let all = all.collect::<Vec<_>>();
                    let mut next = numbers(7);
                    for count in [1, 3, 40, 3_000] {
                        let mut targets = (0..count)
                            .map(|_| match next(3) {
                                0 => next(universe.min(1 << 30)),
                                1 => all[widen(next(len))],
                                _ => all[widen(next(len))].saturating_add(1).min(universe - 1),
                            })
                            .collect::<Vec<_>>();
                        targets.sort_unstable();
                        targets.dedup();
                        let expected = postings
                            .iter()
                            .filter(|posting| targets.contains(&posting.document))
                            .copied()
                            .collect::<Vec<_>>();
                        assert_eq!(found(&list, &targets).expect("find"), expected, "{what}");
                    }
                    assert_eq!(found(&list, &all).expect("find all"), postings, "{what}");
                    assert_eq!(found(&list, &[]).expect("find none"), []);
                }
            }
        }
    }

    #[test]
    fn a_dense_list_and_the_last_id_fit() {
        for universe in [1_u32, 8, 64, 129] {
            let postings = (0..universe).map(|id| posting(id, 1)).collect::<Vec<_>>();
            let encoded = encode(&postings, universe).expect("encode");
            let list = PairList::new(&encoded, universe, universe).expect("open");
            assert_eq!(list.postings().expect("read"), postings);
            assert_eq!(
                found(&list, &[universe - 1]).expect("last"),
                [posting(universe - 1, 1)]
            );
        }
    }

    /// A changed bit may give other postings, but never a panic, an ID out of
    /// bounds or postings out of order.
    #[test]
    fn damaged_lists_fail_or_stay_in_bounds() {
        let postings = sample(3_000, 200, true, 300);
        let encoded = encode(&postings, 3_000).expect("encode");
        let targets = (0..3_000).collect::<Vec<_>>();
        let mut noticed = 0;
        for at in 0..encoded.len() {
            for bit in 0..8 {
                let mut damaged = encoded.clone();
                damaged[at] ^= 1 << bit;
                let Ok(list) = PairList::new(&damaged, 200, 3_000) else {
                    noticed += 1;
                    continue;
                };
                match list.postings() {
                    Ok(read) => {
                        assert_ne!(read, postings, "byte {at} holds nothing");
                        assert!(read.is_sorted_by(|a, b| a.document < b.document));
                        assert!(read.iter().all(|posting| posting.document < 3_000));
                    }
                    Err(_) => noticed += 1,
                }
                let _ = found(&list, &targets);
            }
        }
        assert!(noticed > 200, "only {noticed} changes were noticed");
        for length in 0..encoded.len() {
            let list = PairList::new(&encoded[..length], 200, 3_000);
            assert!(
                list.and_then(|list| list.postings()).is_err(),
                "read a list cut to {length} bytes"
            );
        }
        assert!(PairList::new(&encoded, 0, 3_000).is_err());
        // One ID of five has two low bits. Step 1 and low bits 3 make it 7.
        let outside = PairList::new(&[0, 0b10, 0b11, 0, 0, 0, 0, 1, 0, 0, 0], 1, 5);
        assert!(outside.and_then(|list| list.postings()).is_err());
        let inside = PairList::new(&[0, 0b10, 0b00, 0, 0, 0, 0, 1, 0, 0, 0], 1, 5);
        let inside = inside.and_then(|list| list.postings()).expect("ID 4");
        assert_eq!(inside, [posting(4, 1)]);
        assert!(PairList::new(&encoded, 3_001, 3_000).is_err());
    }
}
