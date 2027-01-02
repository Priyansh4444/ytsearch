//! The calls into `blood/index`, which builds the word and pair lists.
//!
//! Every pointer below is valid for the length beside it, and those to `mut`
//! are exclusive. Blood keeps no pointer, checks every index against those
//! lengths, and returns false if it traps or cannot use what it is given.

use crate::{Error, Result};

/// Key, line and position, each a 32-bit little-endian number.
pub(super) const RECORD_BYTES: usize = 12;
/// What a pair list, and the lists of a word, take for each record at most.
pub(super) const PAIR_BYTES: usize = 16;
pub(super) const PAIR_SLACK: usize = 8;
pub(super) const POSTING_BYTES: usize = 11;
pub(super) const FIRST_BYTES: usize = 9;
pub(super) const REST_BYTES: usize = 5;
/// Key, bytes and lines of a pair list.
pub(super) const PAIR_SIZES: usize = 3;
/// Key, bytes of postings, first and other positions, and lines of a word list.
pub(super) const POSTING_SIZES: usize = 5;

unsafe extern "C" {
    fn ytsearch_index_learn(
        text: *const u8,
        text_bytes: usize,
        mark: u32,
        weight: u32,
        words: *mut u8,
        words_bytes: usize,
        ends: *mut u32,
        ends_len: usize,
        table: *mut u32,
        table_len: usize,
        marks: *mut u32,
        marks_len: usize,
        weights: *mut u32,
        weights_len: usize,
        count: *mut u64,
        tokens: *mut u32,
    ) -> bool;
    fn ytsearch_index_number(
        words: *const u8,
        words_bytes: usize,
        ends: *const u32,
        ends_len: usize,
        table: *mut u32,
        table_len: usize,
    ) -> bool;
    fn ytsearch_index_scan(
        text: *const u8,
        text_bytes: usize,
        line: u32,
        field: u32,
        words: *const u8,
        words_bytes: usize,
        ends: *const u32,
        ends_len: usize,
        table: *const u32,
        table_len: usize,
        common: *const u32,
        common_len: usize,
        common_words: u32,
        records: *mut u8,
        records_bytes: usize,
        used: *mut u64,
        pairs: *mut u8,
        pairs_bytes: usize,
        pairs_used: *mut u64,
    ) -> bool;
    fn ytsearch_index_sort(
        records: *mut u8,
        records_bytes: usize,
        spare: *mut u8,
        spare_bytes: usize,
    ) -> bool;
    fn ytsearch_index_pairs(
        records: *mut u8,
        records_bytes: usize,
        universe: u32,
        lists: *mut u8,
        lists_bytes: usize,
        sizes: *mut u32,
        sizes_len: usize,
        pairs: *mut u64,
    ) -> bool;
    fn ytsearch_index_postings(
        records: *const u8,
        records_bytes: usize,
        lines: u32,
        titles: u32,
        postings: *mut u8,
        postings_bytes: usize,
        firsts: *mut u8,
        firsts_bytes: usize,
        rests: *mut u8,
        rests_bytes: usize,
        sizes: *mut u32,
        sizes_len: usize,
        lists: *mut u64,
    ) -> bool;
}

fn done(done: bool, what: &str) -> Result<()> {
    done.then_some(())
        .ok_or_else(|| Error::Corrupt(format!("{what} failed")))
}

/// Words that are being learned, and what each of them weighs.
pub(super) struct Learned<'a> {
    pub(super) words: &'a mut [u8],
    pub(super) ends: &'a mut [u32],
    pub(super) table: &'a mut [u32],
    pub(super) marks: &'a mut [u32],
    pub(super) weights: &'a mut [u32],
    pub(super) count: &'a mut u64,
}

/// Learns the words of a text and returns how many it has.
pub(super) fn learn(learned: Learned<'_>, text: &str, mark: u32, weight: u32) -> Result<u32> {
    let Learned {
        words,
        ends,
        table,
        marks,
        weights,
        count,
    } = learned;
    let mut tokens = 0;
    // SAFETY: see the module.
    let learning = unsafe {
        ytsearch_index_learn(
            text.as_ptr(),
            text.len(),
            mark,
            weight,
            words.as_mut_ptr(),
            words.len(),
            ends.as_mut_ptr(),
            ends.len(),
            table.as_mut_ptr(),
            table.len(),
            marks.as_mut_ptr(),
            marks.len(),
            weights.as_mut_ptr(),
            weights.len(),
            count,
            &raw mut tokens,
        )
    };
    done(learning, "learning the words of a text")?;
    Ok(tokens)
}

/// Fills a table to find these words.
pub(super) fn number(words: &[u8], ends: &[u32], table: &mut [u32]) -> Result<()> {
    // SAFETY: see the module.
    let numbered = unsafe {
        ytsearch_index_number(
            words.as_ptr(),
            words.len(),
            ends.as_ptr(),
            ends.len(),
            table.as_mut_ptr(),
            table.len(),
        )
    };
    done(numbered, "numbering words")
}

/// The words of an index as `scan` finds them.
#[derive(Clone, Copy)]
pub(super) struct KnownWords<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) ends: &'a [u32],
    pub(super) table: &'a [u32],
    pub(super) common: &'a [u32],
    pub(super) common_count: u32,
}

/// Records, and how many of their bytes are used.
pub(super) type Room<'a> = (&'a mut [u8], &'a mut u64);

/// Writes the records of a text.
pub(super) fn scan(
    words: KnownWords<'_>,
    text: &str,
    line: u32,
    field: u32,
    (records, used): Room<'_>,
    (pairs, pairs_used): Room<'_>,
) -> Result<()> {
    // SAFETY: see the module.
    let scanned = unsafe {
        ytsearch_index_scan(
            text.as_ptr(),
            text.len(),
            line,
            field,
            words.bytes.as_ptr(),
            words.bytes.len(),
            words.ends.as_ptr(),
            words.ends.len(),
            words.table.as_ptr(),
            words.table.len(),
            words.common.as_ptr(),
            words.common.len(),
            words.common_count,
            records.as_mut_ptr(),
            records.len(),
            used,
            pairs.as_mut_ptr(),
            pairs.len(),
            pairs_used,
        )
    };
    done(scanned, "scanning a text")
}

/// Sorts records by key, in order within a key. `spare` is at least as long.
pub(super) fn sort(records: &mut [u8], spare: &mut [u8]) -> Result<()> {
    // SAFETY: see the module.
    let sorted = unsafe {
        ytsearch_index_sort(
            records.as_mut_ptr(),
            records.len(),
            spare.as_mut_ptr(),
            spare.len(),
        )
    };
    done(sorted, "sorting records")
}

/// Encodes the list of every pair and returns how many there are.
pub(super) fn encode_pairs(
    records: &mut [u8],
    universe: u32,
    lists: &mut [u8],
    sizes: &mut [u32],
) -> Result<usize> {
    let mut pairs = 0;
    // SAFETY: see the module.
    let encoded = unsafe {
        ytsearch_index_pairs(
            records.as_mut_ptr(),
            records.len(),
            universe,
            lists.as_mut_ptr(),
            lists.len(),
            sizes.as_mut_ptr(),
            sizes.len(),
            &raw mut pairs,
        )
    };
    done(encoded, "encoding pairs")?;
    Ok(usize::try_from(pairs).unwrap_or(usize::MAX))
}

/// Where the lists of words go: postings, first positions and the others.
pub(super) struct WordLists<'a> {
    pub(super) postings: &'a mut [u8],
    pub(super) firsts: &'a mut [u8],
    pub(super) rests: &'a mut [u8],
    pub(super) sizes: &'a mut [u32],
}

/// Encodes the lists of every key and returns how many keys there are.
pub(super) fn encode_postings(
    records: &[u8],
    lines: u32,
    titles: u32,
    lists: WordLists<'_>,
) -> Result<usize> {
    let WordLists {
        postings,
        firsts,
        rests,
        sizes,
    } = lists;
    let mut keys = 0;
    // SAFETY: see the module.
    let encoded = unsafe {
        ytsearch_index_postings(
            records.as_ptr(),
            records.len(),
            lines,
            titles,
            postings.as_mut_ptr(),
            postings.len(),
            firsts.as_mut_ptr(),
            firsts.len(),
            rests.as_mut_ptr(),
            rests.len(),
            sizes.as_mut_ptr(),
            sizes.len(),
            &raw mut keys,
        )
    };
    done(encoded, "encoding postings")?;
    Ok(usize::try_from(keys).unwrap_or(usize::MAX))
}
