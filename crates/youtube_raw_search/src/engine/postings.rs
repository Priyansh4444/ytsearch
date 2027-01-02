//! Posting lists: ascending IDs, each with how often the term occurs there and
//! the position of the first occurrence.
//!
//! A scan skips far more postings than it scores, so a list keeps what skipping
//! needs, the IDs, apart from what scoring needs. In order, it holds:
//!
//! - one byte, the width of a frequency: 1, or 4 if any exceeds 255;
//! - a bit per posting, set where the term occurs more than once (one posting
//!   in eight);
//! - the distance of every ID from the one before, as varints;
//! - the frequencies of the postings with a set bit, last posting first, so the
//!   frequency of any posting is found by counting bits from the front and
//!   entries from the back.
//!
//! `positions.bin` has a list's first positions, as a byte column.
//!
//! Schemas 6 to 9 wrote a distance and a frequency for every posting in turn,
//! and first positions as varints. Those have to be read in order.

use super::{EngineInner, IndexedField, TermEntry, byte_column, token_position_multiplier};
use crate::{
    Error, Result,
    format::{MappedFile, POSTINGS_MAGIC, read_varint, widen},
};
use std::path::Path;

const LEGACY_POSTINGS_MAGIC: &[u8; 8] = b"RAWPOS01";
const NARROW: u8 = 1;
const WIDE: u8 = 4;

pub(super) struct PostingFile {
    pub(super) file: MappedFile,
    legacy: bool,
}

#[derive(Clone, Copy)]
pub(super) struct PostingList<'a> {
    bytes: &'a [u8],
    first_positions: &'a [u8],
    /// How many postings there are, and what their IDs are below.
    pub(super) len: u32,
    universe: u32,
    layout: Layout,
}

#[derive(Clone, Copy, PartialEq)]
enum Layout {
    /// Schemas 6 to 9.
    Interleaved,
    Separate {
        frequency_bytes: usize,
    },
}

/// Where a cursor resumes: after `decoded` postings, the last of them `id`.
/// Lists are shorter than 4 GiB, so the offsets fit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Checkpoint {
    pub(super) id: u32,
    pub(super) decoded: u32,
    pub(super) posting_cursor: u32,
    pub(super) first_cursor: u32,
}

/// Reads a list in order. The only decoder: it checks that IDs ascend and stay
/// in bounds, and at the end that every stream holds what the lexicon says.
///
/// Nothing on the common path takes a reference to the cursor, so a loop over
/// one keeps it in registers. The `wrapping` operations there cannot wrap: they
/// count postings up to `len`, or move by a few bytes inside the list. They cost
/// one instruction, and a `saturating` one three.
#[derive(Clone, Copy)]
pub(super) struct PostingCursor<'a> {
    list: PostingList<'a>,
    decoded: u32,
    id: u32,
    cursor: usize,
    /// How many of the first `.0` postings have their bit set.
    repeated: (u32, u32),
    interleaved: Interleaved,
}

/// What can only be read in order, in a list of an older schema.
#[derive(Clone, Copy, Default)]
struct Interleaved {
    /// Frequency of the last posting read.
    frequency: u32,
    /// How many first positions were read, where the next one is, and the last.
    positions: u32,
    position_cursor: usize,
    position: u32,
}

/// An offset in a list, which is shorter than 4 GiB.
fn narrow(offset: usize) -> Result<u32> {
    u32::try_from(offset).map_err(|_| corrupt("posting list exceeds 4 GiB"))
}

#[cold]
fn corrupt(message: &str) -> Error {
    Error::Corrupt(message.to_string())
}

impl PostingFile {
    pub(super) fn open(path: &Path, legacy: bool) -> Result<Self> {
        let magic = if legacy {
            LEGACY_POSTINGS_MAGIC
        } else {
            POSTINGS_MAGIC
        };
        Ok(Self {
            file: MappedFile::open(path, magic)?,
            legacy,
        })
    }

    fn list<'a>(
        &'a self,
        offset: usize,
        length: usize,
        first_positions: &'a [u8],
        len: u32,
        universe: u32,
    ) -> Result<PostingList<'a>> {
        let bytes = offset
            .checked_add(length)
            .and_then(|end| self.file.bytes().get(offset..end))
            .ok_or_else(|| corrupt("postings range extends beyond file"))?;
        PostingList::new(bytes, first_positions, len, universe, self.legacy)
    }
}

impl EngineInner {
    pub(super) fn postings(
        &self,
        entry: TermEntry,
        field: IndexedField,
    ) -> Result<PostingList<'_>> {
        let first_positions = self.positions.range(entry.term, field)?;
        match field {
            IndexedField::Text => self.postings.list(
                entry.text_offset,
                entry.text_length,
                first_positions,
                entry.text_frequency,
                self.manifest.documents,
            ),
            IndexedField::Title => self.postings.list(
                entry.title_offset,
                entry.title_length,
                first_positions,
                entry.title_frequency,
                self.manifest.videos,
            ),
        }
    }
}

impl<'a> PostingList<'a> {
    pub(super) fn new(
        bytes: &'a [u8],
        first_positions: &'a [u8],
        len: u32,
        universe: u32,
        legacy: bool,
    ) -> Result<Self> {
        let layout = match bytes.first() {
            _ if legacy => Layout::Interleaved,
            None | Some(&(NARROW | WIDE)) => Layout::Separate {
                frequency_bytes: bytes.first().copied().unwrap_or(NARROW).into(),
            },
            Some(_) => return Err(corrupt("posting list has an unknown frequency width")),
        };
        if !legacy && !byte_column::holds(first_positions, len) {
            return Err(corrupt("first position count does not match lexicon"));
        }
        Ok(Self {
            bytes,
            first_positions,
            len,
            universe,
            layout,
        })
    }

    pub(super) fn cursor(self) -> PostingCursor<'a> {
        let distances = match self.layout {
            Layout::Separate { .. } if self.len > 0 => {
                widen(self.len.div_ceil(8)).saturating_add(1)
            }
            _ => 0,
        };
        PostingCursor {
            list: self,
            decoded: 0,
            id: 0,
            cursor: distances,
            repeated: (0, 0),
            interleaved: Interleaved::default(),
        }
    }

    /// Whether a cursor can be placed at `checkpoint`.
    pub(super) fn contains(&self, checkpoint: &Checkpoint) -> bool {
        widen(checkpoint.posting_cursor) <= self.bytes.len()
            && widen(checkpoint.first_cursor) <= self.first_positions.len()
    }

    /// The ID `distance` after `previous`, the last of `decoded` postings.
    #[inline]
    fn follow(&self, previous: u32, distance: u32, decoded: u32) -> Result<u32> {
        let id = u64::from(previous).wrapping_add(distance.into());
        if id >= u64::from(self.universe) || (distance == 0 && decoded > 0) {
            return Err(invalid_distance(distance));
        }
        Ok(u32::try_from(id).unwrap_or(self.universe))
    }

    /// The bits of `posting` and at least the 56 after it. Zero past the end.
    #[inline]
    fn repeated_bits(&self, posting: u32) -> u64 {
        let bytes = self.bytes.get(widen(posting / 8).wrapping_add(1)..);
        let word = bytes.and_then(<[u8]>::first_chunk).map_or_else(
            || last_bytes(bytes.unwrap_or_default()),
            |word| u64::from_le_bytes(*word),
        );
        word >> (posting % 8)
    }

    /// 1 if the term occurs more than once in `posting`, or 0.
    #[inline]
    fn is_repeated(&self, posting: u32) -> u32 {
        let flags = self.bytes.get(widen(posting / 8).wrapping_add(1));
        u32::from(flags.is_some_and(|flags| flags >> (posting % 8) & 1 == 1))
    }

    /// How many of the postings in `range` have their bit set.
    #[inline(never)]
    fn count_repeated(self, range: std::ops::Range<u32>) -> u32 {
        const STEP: u32 = 56;
        let (mut start, mut left) = (range.start, range.end.saturating_sub(range.start));
        let mut count = 0_u32;
        while left > STEP {
            let bits = self.repeated_bits(start) & (u64::MAX >> 8);
            count = count.wrapping_add(bits.count_ones());
            (start, left) = (start.wrapping_add(STEP), left.wrapping_sub(STEP));
        }
        let beyond = u64::BITS.wrapping_sub(left);
        let bits = self.repeated_bits(start).unbounded_shl(beyond);
        count.wrapping_add(bits.count_ones())
    }
}

#[cold]
fn invalid_distance(distance: u32) -> Error {
    corrupt(if distance == 0 {
        "posting identifiers must be strictly increasing"
    } else {
        "posting identifier is out of bounds"
    })
}

/// Up to seven bytes as a little-endian number.
#[cold]
#[inline(never)]
fn last_bytes(bytes: &[u8]) -> u64 {
    let bytes = bytes.iter().rev();
    bytes.fold(0, |word, byte| word << 8 | u64::from(*byte))
}

/// The varint at `cursor`, and where the next one starts. Takes the cursor by
/// value, unlike `read_varint`, to keep it out of memory.
#[inline]
fn varint(bytes: &[u8], cursor: usize) -> Result<(u32, usize)> {
    match bytes.get(cursor..) {
        Some([first @ 0..=0x7f, ..]) => Ok((u32::from(*first), cursor.wrapping_add(1))),
        Some([first, second @ 0..=0x7f, ..]) => Ok((
            u32::from(first & 0x7f) | (u32::from(*second) << 7),
            cursor.wrapping_add(2),
        )),
        _ => long_varint(bytes, cursor),
    }
}

#[inline(never)]
fn long_varint(bytes: &[u8], mut cursor: usize) -> Result<(u32, usize)> {
    let value = read_varint(bytes, &mut cursor, bytes.len())?;
    Ok((value, cursor))
}

impl PostingCursor<'_> {
    pub(super) const fn decoded(&self) -> u32 {
        self.decoded
    }

    /// The ID of the last posting read.
    pub(super) fn last(&self) -> Option<u32> {
        (self.decoded > 0).then_some(self.id)
    }

    #[inline]
    pub(super) fn next(&mut self) -> Result<Option<u32>> {
        let list = self.list;
        if list.layout == Layout::Interleaved {
            return self.advance_interleaved(0);
        }
        if self.decoded == list.len {
            return self.check_end();
        }
        let distance;
        (distance, self.cursor) = varint(list.bytes, self.cursor)?;
        self.id = list.follow(self.id, distance, self.decoded)?;
        self.decoded = self.decoded.wrapping_add(1);
        Ok(Some(self.id))
    }

    /// The next posting whose ID is at least `target`, or `None` once the list
    /// has ended and everything in it was checked.
    #[inline]
    pub(super) fn advance_to(&mut self, target: u32) -> Result<Option<u32>> {
        if self.list.layout == Layout::Interleaved {
            return self.advance_interleaved(target);
        }
        let list = self.list;
        let (mut decoded, mut id, mut cursor) = (self.decoded, self.id, self.cursor);
        while decoded < list.len {
            let distance;
            (distance, cursor) = varint(list.bytes, cursor)?;
            id = list.follow(id, distance, decoded)?;
            decoded = decoded.wrapping_add(1);
            if id >= target {
                (self.decoded, self.id, self.cursor) = (decoded, id, cursor);
                return Ok(Some(id));
            }
        }
        (self.decoded, self.id, self.cursor) = (decoded, id, cursor);
        self.check_end()
    }

    #[inline(never)]
    fn advance_interleaved(&mut self, target: u32) -> Result<Option<u32>> {
        let list = self.list;
        while self.decoded < list.len {
            let distance;
            (distance, self.cursor) = varint(list.bytes, self.cursor)?;
            (self.interleaved.frequency, self.cursor) = varint(list.bytes, self.cursor)?;
            self.id = list.follow(self.id, distance, self.decoded)?;
            self.decoded = self.decoded.wrapping_add(1);
            if self.id >= target {
                return Ok(Some(self.id));
            }
        }
        self.check_end()
    }

    /// How often the term occurs in the last posting read.
    #[inline]
    pub(super) fn frequency(&mut self) -> Result<u32> {
        let Layout::Separate { frequency_bytes } = self.list.layout else {
            return Ok(self.interleaved.frequency);
        };
        let index = self.decoded.saturating_sub(1);
        let (counted, before) = self.repeated;
        if counted != index {
            let since = if counted.wrapping_add(1) == index {
                self.list.is_repeated(counted)
            } else {
                self.list.count_repeated(counted..index)
            };
            self.repeated = (index, before.wrapping_add(since));
        }
        let repeated = self.list.is_repeated(index);
        let bytes = self.list.bytes;
        let from_end = widen(self.repeated.1)
            .wrapping_add(1)
            .wrapping_mul(frequency_bytes);
        let entry = bytes
            .len()
            .checked_sub(from_end)
            .and_then(|at| bytes.get(at..));
        let stored = match entry {
            Some([byte, ..]) if frequency_bytes == 1 => u32::from(*byte),
            Some(&[a, b, c, d, ..]) => u32::from_le_bytes([a, b, c, d]),
            _ => return Err(corrupt("posting frequencies are truncated")),
        };
        // Which postings repeat follows no pattern: select, do not branch.
        Ok((stored & repeated.wrapping_neg()) | (repeated ^ 1))
    }

    /// Where the term first occurs in the last posting read.
    #[inline]
    pub(super) fn first_position(&mut self) -> Result<u32> {
        if self.list.layout == Layout::Interleaved {
            self.interleaved = self.read_positions(self.decoded)?;
            return Ok(self.interleaved.position);
        }
        let index = self.decoded.saturating_sub(1);
        byte_column::get(self.list.first_positions, self.list.len, index)
    }

    #[inline]
    pub(super) fn position_multiplier(&mut self, enabled: bool) -> Result<f32> {
        let position = if enabled { self.first_position()? } else { 0 };
        Ok(token_position_multiplier(position, enabled))
    }

    /// The state after the first positions of the first `postings` were read.
    #[inline(never)]
    fn read_positions(self, postings: u32) -> Result<Interleaved> {
        let mut state = self.interleaved;
        while state.positions < postings {
            (state.position, state.position_cursor) =
                varint(self.list.first_positions, state.position_cursor)?;
            state.positions = state.positions.wrapping_add(1);
        }
        Ok(state)
    }

    pub(super) fn checkpoint(&mut self) -> Result<Checkpoint> {
        let first_cursor = if self.list.layout == Layout::Interleaved {
            self.interleaved = self.read_positions(self.decoded)?;
            narrow(self.interleaved.position_cursor)?
        } else {
            self.decoded
        };
        Ok(Checkpoint {
            id: self.id,
            decoded: self.decoded,
            posting_cursor: narrow(self.cursor)?,
            first_cursor,
        })
    }

    /// Reads up to the first posting whose ID is at least `target`, leaving it
    /// to be read next, and returns that place.
    pub(super) fn checkpoint_before(&mut self, target: u32) -> Result<Checkpoint> {
        loop {
            let before = *self;
            if self.next()?.is_none_or(|id| id >= target) {
                *self = before;
                return self.checkpoint();
            }
        }
    }

    /// Continues from `checkpoint` of the same list, unless already past it.
    #[inline]
    pub(super) fn resume(&mut self, checkpoint: &Checkpoint) -> bool {
        let ahead = checkpoint.decoded > self.decoded;
        if ahead {
            self.id = checkpoint.id;
            self.decoded = checkpoint.decoded;
            self.cursor = widen(checkpoint.posting_cursor);
            self.interleaved.positions = checkpoint.decoded;
            self.interleaved.position_cursor = widen(checkpoint.first_cursor);
        }
        ahead
    }

    /// The end of a list, if its streams end where the last posting does.
    #[inline(never)]
    fn check_end(self) -> Result<Option<u32>> {
        let list = self.list;
        let (counted, repeated) = self.repeated;
        let complete = match list.layout {
            Layout::Interleaved => {
                self.cursor == list.bytes.len()
                    && self.read_positions(list.len)?.position_cursor == list.first_positions.len()
            }
            Layout::Separate { frequency_bytes } => {
                let rest = list.count_repeated(counted..list.len);
                let frequencies = widen(repeated.saturating_add(rest));
                self.cursor
                    .saturating_add(frequencies.saturating_mul(frequency_bytes))
                    == list.bytes.len()
            }
        };
        if complete {
            Ok(None)
        } else {
            Err(corrupt("posting/position count does not match lexicon"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::write_varint;

    /// `(ID, frequency, first position)` of every posting.
    fn decode(list: PostingList<'_>) -> Result<Vec<(u32, u32, u32)>> {
        let mut cursor = list.cursor();
        let mut postings = Vec::new();
        while let Some(id) = cursor.next()? {
            postings.push((id, cursor.frequency()?, cursor.first_position()?));
        }
        Ok(postings)
    }

    /// Ascending `(ID, frequency)` postings, as the module describes them.
    fn encode_postings(postings: impl ExactSizeIterator<Item = (u32, u32)> + Clone) -> Vec<u8> {
        if postings.len() == 0 {
            return Vec::new();
        }
        let repeated = postings.clone().map(|(_, frequency)| frequency);
        let repeated = repeated.filter(|frequency| *frequency != 1);
        let wide = repeated.clone().any(|frequency| frequency > 0xff);
        let mut flags = vec![0_u8; postings.len().div_ceil(8)];
        let mut distances = Vec::with_capacity(postings.len());
        let mut previous = 0;
        for (index, (id, frequency)) in postings.enumerate() {
            if let Some(flags) = flags.get_mut(index / 8) {
                *flags |= u8::from(frequency != 1) << (index % 8);
            }
            write_varint(id.saturating_sub(previous), &mut distances);
            previous = id;
        }
        let mut encoded = vec![if wide { WIDE } else { NARROW }];
        encoded.append(&mut flags);
        encoded.append(&mut distances);
        for frequency in repeated.collect::<Vec<_>>().into_iter().rev() {
            let bytes = frequency.to_le_bytes();
            let width = if wide { bytes.len() } else { 1 };
            encoded.extend(bytes.into_iter().take(width));
        }
        encoded
    }

    /// The two streams of a list in the layout of schemas 6 to 9, or in today's.
    fn encode(postings: &[(u32, u32, u32)], legacy: bool) -> (Vec<u8>, Vec<u8>) {
        let pairs = postings.iter().map(|(id, frequency, _)| (*id, *frequency));
        let positions = postings.iter().map(|(_, _, position)| *position);
        if !legacy {
            return (encode_postings(pairs), byte_column::encode(positions));
        }
        let (mut bytes, mut position_bytes) = (Vec::new(), Vec::new());
        let mut previous = 0;
        for (id, frequency) in pairs {
            write_varint(id.saturating_sub(previous), &mut bytes);
            write_varint(frequency, &mut bytes);
            previous = id;
        }
        positions.for_each(|position| write_varint(position, &mut position_bytes));
        (bytes, position_bytes)
    }

    fn open(streams: &(Vec<u8>, Vec<u8>), len: u32, legacy: bool) -> Result<PostingList<'_>> {
        PostingList::new(&streams.0, &streams.1, len, u32::MAX, legacy)
    }

    /// Enough postings for several words of bits, with distances, frequencies
    /// and positions of every encoded length in reach of each other.
    fn sample(len: u32, largest_frequency: u32) -> Vec<(u32, u32, u32)> {
        let mut id = 0;
        let distances = [1_u32, 2, 127, 128, 300, 16_384, 1, 300, 2, 2];
        (0..len)
            .zip(distances.into_iter().cycle())
            .map(|(index, distance)| {
                id = distance.saturating_add(id);
                let frequency = match index % 11 {
                    3 => 2,
                    5 => largest_frequency,
                    7 | 8 => index % 200,
                    _ => 1,
                };
                let position = match index % 37 {
                    36 => 70_000,
                    33 => 254,
                    34 => 255,
                    35 => 256,
                    other => other,
                };
                (id, frequency, position)
            })
            .collect()
    }

    #[test]
    fn literal_bytes_decode_in_both_layouts() {
        // IDs 5, 6 (three times) and 306, first at positions 9, 0 and 300.
        let expected = [(5, 1, 9), (6, 3, 0), (306, 1, 300)];
        let positions = [0x09, 0x00, 0xff, 2, 0, 0, 0, 0x2c, 0x01, 0, 0];
        let legacy_positions = [0x09, 0x00, 0xac, 0x02];
        for (legacy, bytes, positions) in [
            (
                false,
                &[0x01, 0b010, 0x05, 0x01, 0xac, 0x02, 0x03][..],
                &positions[..],
            ),
            // The same frequency in four bytes.
            (
                false,
                &[0x04, 0b010, 0x05, 0x01, 0xac, 0x02, 0x03, 0, 0, 0][..],
                &positions[..],
            ),
            (
                true,
                &[0x05, 0x01, 0x01, 0x03, 0xac, 0x02, 0x01][..],
                &legacy_positions[..],
            ),
        ] {
            let list = PostingList::new(bytes, positions, 3, 307, legacy).expect("list");
            assert_eq!(decode(list).expect("decode"), expected);
            // The last ID is outside a smaller universe.
            let list = PostingList::new(bytes, positions, 3, 306, legacy).expect("list");
            assert!(decode(list).is_err());
        }
        assert_eq!(
            encode(&expected, false),
            (
                vec![0x01, 0b010, 0x05, 0x01, 0xac, 0x02, 0x03],
                positions.to_vec()
            )
        );
        assert_eq!(encode(&[], false), (Vec::new(), Vec::new()));
        let empty = PostingList::new(&[], &[], 0, 0, false).expect("list");
        assert_eq!(decode(empty).expect("decode"), []);
    }

    #[test]
    fn every_length_and_frequency_round_trips() {
        for len in [1, 7, 8, 9, 55, 56, 57, 64, 65, 500] {
            for largest_frequency in [1, 255, 256, u32::MAX] {
                let postings = sample(len, largest_frequency);
                for legacy in [false, true] {
                    let streams = encode(&postings, legacy);
                    let list = open(&streams, len, legacy).expect("list");
                    assert_eq!(decode(list).expect("decode"), postings);
                }
            }
        }
    }

    /// From any posting, any later one is reached by skipping and by resuming,
    /// and gives the same facts.
    #[test]
    fn skipping_and_resuming_agree_with_reading() {
        let postings = sample(150, 400);
        for legacy in [false, true] {
            let streams = encode(&postings, legacy);
            let list = open(&streams, 150, legacy).expect("list");
            for from in 0..149 {
                for to in from + 1..150 {
                    let expected @ (id, _, _) = postings[to];
                    let mut skipped = list.cursor();
                    skipped.advance_to(postings[from].0).expect("first");
                    skipped.frequency().expect("frequency");
                    let checkpoint = skipped.checkpoint_before(id).expect("checkpoint");
                    assert_eq!(widen(checkpoint.decoded), to);
                    assert_eq!(checkpoint.id, postings[to - 1].0);
                    let mut resumed = list.cursor();
                    assert!(resumed.resume(&checkpoint));
                    assert_eq!(resumed.checkpoint().expect("checkpoint"), checkpoint);
                    for cursor in [&mut skipped, &mut resumed] {
                        assert_eq!(cursor.next().expect("next"), Some(id));
                        for _ in 0..2 {
                            let frequency = cursor.frequency().expect("frequency");
                            let position = cursor.first_position().expect("position");
                            assert_eq!((id, frequency, position), expected);
                        }
                    }
                    assert!(!resumed.resume(&checkpoint), "resumed backwards");
                }
            }
        }
    }

    #[test]
    fn a_damaged_list_is_an_error_or_other_postings_and_never_a_panic() {
        let postings = sample(40, 300);
        for legacy in [false, true] {
            let (bytes, positions) = encode(&postings, legacy);
            let read = |bytes: &[u8], positions: &[u8], len| {
                PostingList::new(bytes, positions, len, 1_000_000, legacy).and_then(decode)
            };
            read(&bytes, &positions, 40).expect("intact");
            for length in 0..bytes.len() {
                assert!(read(&bytes[..length], &positions, 40).is_err());
            }
            for length in 0..positions.len() {
                assert!(read(&bytes, &positions[..length], 40).is_err());
            }
            assert!(read(&bytes, &positions, 39).is_err());
            assert!(read(&bytes, &positions, 41).is_err());
            assert!(read(&[&bytes[..], &[0]].concat(), &positions, 40).is_err());
            assert!(read(&bytes, &[&positions[..], &[0]].concat(), 40).is_err());
            for (stream, length) in [(0, bytes.len()), (1, positions.len())] {
                for index in 0..length {
                    for byte in 0..=u8::MAX {
                        let mut damaged = [bytes.clone(), positions.clone()];
                        damaged[stream][index] = byte;
                        let _ = read(&damaged[0], &damaged[1], 40);
                    }
                }
            }
        }
    }
}
