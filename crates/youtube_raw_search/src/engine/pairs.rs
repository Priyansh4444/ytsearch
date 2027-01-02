//! Writes a pair index: where two common words are next to each other.
//!
//! The common words are numbered in byte order, and a pair is one number. The
//! Blood package `blood/pairs` finds the pairs of each text as records of 12
//! bytes and sorts them by pair. What does not fit in memory goes to sorted
//! runs, one file each. The runs are then read side by side, as many left words
//! at a time as fit in memory, sorted together and encoded in Blood.

use super::bigram::{BigramIndexWriter, BigramKey};
use super::builder::for_each_token;
use crate::{
    Error, Result,
    cache_io::{ColdReader, ColdWriter},
    format::widen,
};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

const RECORD_BYTES: usize = 12;
/// What Blood asks of an output for lists: this many bytes for each record, and
/// a few more in all.
const LIST_BYTES: usize = 16;
const LIST_SLACK: usize = 8;
/// Pair, bytes and lines of a list.
const SIZES: usize = 3;
/// Records held in memory: 48 MB, and 64 MB to sort and encode them.
const HELD_RECORDS: usize = 4 * 1024 * 1024;

unsafe extern "C" {
    fn ytsearch_pairs_index(
        words: *const u8,
        words_bytes: usize,
        ends: *const u32,
        ends_len: usize,
        table: *mut u32,
        table_len: usize,
    ) -> bool;
    fn ytsearch_pairs_scan(
        text: *const u8,
        text_bytes: usize,
        line: u32,
        words: *const u8,
        words_bytes: usize,
        ends: *const u32,
        ends_len: usize,
        table: *const u32,
        table_len: usize,
        records: *mut u8,
        records_bytes: usize,
        used: *mut u64,
    ) -> bool;
    fn ytsearch_pairs_sort(
        records: *mut u8,
        records_bytes: usize,
        spare: *mut u8,
        spare_bytes: usize,
    ) -> bool;
    fn ytsearch_pairs_encode(
        records: *mut u8,
        records_bytes: usize,
        universe: u32,
        lists: *mut u8,
        lists_bytes: usize,
        sizes: *mut u32,
        sizes_len: usize,
        pairs: *mut u64,
    ) -> bool;
}

#[cold]
fn corrupt(message: &str) -> Error {
    Error::Corrupt(message.to_string())
}

/// The words whose pairs an index has, and a table to find them in a text.
pub(super) struct CommonWords {
    bytes: Vec<u8>,
    ends: Vec<u32>,
    table: Vec<u32>,
    /// The number of each word in the lexicon.
    terms: Vec<u32>,
}

impl CommonWords {
    /// Takes lexicon numbers and words, both ascending.
    pub(super) fn new<'a>(words: impl Iterator<Item = (u32, &'a str)>) -> Result<Self> {
        let too_many = || Error::InvalidInput("too many common words for pairs".to_string());
        let (mut bytes, mut ends, mut terms) = (Vec::new(), Vec::new(), Vec::new());
        for (term, word) in words {
            bytes.extend_from_slice(word.as_bytes());
            ends.push(u32::try_from(bytes.len()).map_err(|_| too_many())?);
            terms.push(term);
        }
        // Two to four slots for a word: most words of a text are not common.
        let slots = ends.len().saturating_add(1).saturating_mul(2);
        let slots = slots.checked_next_power_of_two().ok_or_else(too_many)?;
        let mut table = vec![0; slots.saturating_mul(2)];
        // SAFETY: each pointer is valid for the length beside it, and `table` is
        // exclusive. Blood keeps no pointer, checks every index against those
        // lengths, and returns false if it traps. So do the calls below.
        let indexed = unsafe {
            ytsearch_pairs_index(
                bytes.as_ptr(),
                bytes.len(),
                ends.as_ptr(),
                ends.len(),
                table.as_mut_ptr(),
                table.len(),
            )
        };
        if !indexed {
            return Err(too_many());
        }
        Ok(Self {
            bytes,
            ends,
            table,
            terms,
        })
    }

    /// Writes the records of `text` to `records`, from byte `used` on.
    fn scan(&self, text: &str, line: u32, records: &mut [u8], used: &mut u64) -> Result<()> {
        // SAFETY: as in `new`; `records` and `used` are exclusive.
        let scanned = unsafe {
            ytsearch_pairs_scan(
                text.as_ptr(),
                text.len(),
                line,
                self.bytes.as_ptr(),
                self.bytes.len(),
                self.ends.as_ptr(),
                self.ends.len(),
                self.table.as_ptr(),
                self.table.len(),
                records.as_mut_ptr(),
                records.len(),
                used,
            )
        };
        scanned
            .then_some(())
            .ok_or_else(|| corrupt("a text could not be scanned for pairs"))
    }

    fn key(&self, pair: u32) -> Result<BigramKey> {
        let words = u32::try_from(self.terms.len()).unwrap_or(u32::MAX);
        let term = |word: Option<u32>| self.terms.get(widen(word?)).copied();
        let left = term(pair.checked_div(words));
        let right = term(pair.checked_rem(words));
        left.zip(right)
            .map(|(left, right)| BigramKey::new(left, right))
            .ok_or_else(|| corrupt("a pair has no words"))
    }
}

fn sort(records: &mut [u8], spare: &mut [u8]) -> Result<()> {
    // SAFETY: as in `CommonWords::new`; both are exclusive.
    let sorted = unsafe {
        ytsearch_pairs_sort(
            records.as_mut_ptr(),
            records.len(),
            spare.as_mut_ptr(),
            spare.len(),
        )
    };
    sorted
        .then_some(())
        .ok_or_else(|| corrupt("pairs could not be sorted"))
}

/// The bytes that hold the lists of `records`, whatever they are.
const fn list_bytes(records: &[u8]) -> usize {
    (records.len() / RECORD_BYTES)
        .saturating_mul(LIST_BYTES)
        .saturating_add(LIST_SLACK)
}

/// Hands over the pair, list and number of lines of every pair in sorted
/// records. `lists` needs `list_bytes`, and `sizes` `SIZES` for every pair.
fn encode(
    records: &mut [u8],
    universe: u32,
    lists: &mut [u8],
    sizes: &mut [u32],
    mut write: impl FnMut(u32, &[u8], u32) -> Result<()>,
) -> Result<()> {
    let mut pairs = 0;
    // SAFETY: as in `CommonWords::new`; all but `universe` are exclusive.
    let encoded = unsafe {
        ytsearch_pairs_encode(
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
    if !encoded {
        return Err(corrupt("pairs could not be encoded"));
    }
    let mut rest = &*lists;
    let pairs = usize::try_from(pairs).unwrap_or(usize::MAX);
    for &[pair, bytes, lines] in sizes.as_chunks::<SIZES>().0.iter().take(pairs) {
        let (list, after) = rest
            .split_at_checked(widen(bytes))
            .ok_or_else(|| corrupt("a pair list is longer than its buffer"))?;
        write(pair, list, lines)?;
        rest = after;
    }
    Ok(())
}

/// One list, for the tests of its format.
#[cfg(test)]
pub(super) fn encode_list(
    postings: &[super::bigram::BigramPosting],
    universe: u32,
) -> Result<Vec<u8>> {
    let mut records = Vec::new();
    for posting in postings {
        for number in [0, posting.document, posting.earliest_end_offset] {
            records.extend(number.to_le_bytes());
        }
    }
    let (mut lists, mut list) = (vec![0; list_bytes(&records)], Vec::new());
    encode(
        &mut records,
        universe,
        &mut lists,
        &mut [0; SIZES],
        |_, bytes, lines| {
            if widen(lines) != postings.len() {
                return Err(corrupt("a line is listed twice"));
            }
            list.extend_from_slice(bytes);
            Ok(())
        },
    )?;
    Ok(list)
}

/// Sorted records in a file, read from the front.
struct Run {
    path: PathBuf,
    /// For each common word, the bytes of the records it is the left word of.
    lefts: Vec<usize>,
}

/// Gathers the pairs of texts and writes them as one index.
pub(super) struct PairCollector<'a> {
    common: &'a CommonWords,
    directory: &'a Path,
    records: Vec<u8>,
    used: u64,
    spare: Vec<u8>,
    runs: Vec<Run>,
    /// The most bytes of records to hold, unless one left word has more.
    held: usize,
    /// The words of a text that is not ASCII, with a space after each.
    words: String,
}

impl<'a> PairCollector<'a> {
    /// Keeps its runs in `directory`, which must exist.
    pub(super) fn new(common: &'a CommonWords, directory: &'a Path) -> Self {
        Self::holding(common, directory, HELD_RECORDS)
    }

    fn holding(common: &'a CommonWords, directory: &'a Path, records: usize) -> Self {
        let held = records.saturating_mul(RECORD_BYTES);
        Self {
            common,
            directory,
            records: vec![0; held],
            used: 0,
            spare: Vec::new(),
            runs: Vec::new(),
            held,
            words: String::new(),
        }
    }

    /// Adds the pairs of a text. Lines must not descend.
    pub(super) fn add(&mut self, text: &str, line: u32) -> Result<()> {
        if text.is_ascii() {
            return self.scan(text, line);
        }
        // Blood does not know which other characters are letters, nor their
        // lower case.
        let mut words = std::mem::take(&mut self.words);
        words.clear();
        for_each_token(text, |word| {
            words.push_str(word);
            words.push(' ');
            Ok(())
        })?;
        self.scan(&words, line)?;
        self.words = words;
        Ok(())
    }

    fn scan(&mut self, text: &str, line: u32) -> Result<()> {
        // A pair needs a word more than the last one, and so two more bytes.
        let most = (text.len() / 2).saturating_mul(RECORD_BYTES);
        if self.records.len().saturating_sub(self.used()) < most {
            self.write_run()?;
            let length = self.records.len().max(most);
            self.records.resize(length, 0);
        }
        self.common
            .scan(text, line, &mut self.records, &mut self.used)
    }

    fn used(&self) -> usize {
        usize::try_from(self.used).unwrap_or(usize::MAX)
    }

    /// Sorts the records in memory and moves them to a file.
    fn write_run(&mut self) -> Result<()> {
        let used = self.used();
        let records = self.records.get_mut(..used).unwrap_or_default();
        if records.is_empty() {
            return Ok(());
        }
        grow(&mut self.spare, used);
        sort(records, &mut self.spare)?;

        let words = u32::try_from(self.common.terms.len()).unwrap_or(u32::MAX);
        let mut lefts = Vec::with_capacity(self.common.terms.len());
        let mut rest = records.as_chunks::<RECORD_BYTES>().0;
        for left in 1..=words {
            // The last word's pairs may end at the largest number of all.
            let end = u64::from(left).saturating_mul(words.into());
            let count = rest.partition_point(|record| u64::from(pair_of(record)) < end);
            lefts.push(count.saturating_mul(RECORD_BYTES));
            rest = rest.get(count..).unwrap_or_default();
        }

        let path = self.directory.join(format!("{}.bin", self.runs.len()));
        let mut file = ColdWriter::create(&path)?;
        file.write_all(records)?;
        file.finish()?;
        self.runs.push(Run { path, lefts });
        self.used = 0;
        Ok(())
    }

    /// Writes the index of all pairs to `path`. Lines are below `universe`.
    pub(super) fn finish(mut self, path: &Path, universe: u32) -> Result<()> {
        self.write_run()?;
        let words = self.common.terms.len();
        let mut output = BigramIndexWriter::create(path, universe, &self.common.terms)?;
        let mut inputs = Vec::with_capacity(self.runs.len());
        for run in &self.runs {
            inputs.push(ColdReader::open(&run.path)?);
        }
        let bytes_of = |left: usize| {
            let runs = self.runs.iter().filter_map(|run| run.lefts.get(left));
            runs.fold(0_usize, |total, bytes| total.saturating_add(*bytes))
        };
        let mut sizes = Vec::new();
        let mut left = 0;
        while left < words {
            // As many left words as fit, and always one.
            let first = left;
            let mut total = 0_usize;
            while left < words {
                let with_next = total.saturating_add(bytes_of(left));
                if left > first && with_next > self.held {
                    break;
                }
                total = with_next;
                left = left.saturating_add(1);
            }
            grow(&mut self.records, total);
            let records = self.records.get_mut(..total).unwrap_or_default();
            // Lines ascend from one run to the next, and sorting keeps that.
            let mut rest = &mut *records;
            for (run, input) in self.runs.iter().zip(&mut inputs) {
                let lefts = run.lefts.get(first..left).unwrap_or_default();
                let bytes = lefts.iter().sum();
                let (part, after) = rest
                    .split_at_mut_checked(bytes)
                    .ok_or_else(|| corrupt("pair runs are longer than their sum"))?;
                input.read_exact(part)?;
                rest = after;
            }
            grow(&mut self.spare, list_bytes(records));
            sort(records, &mut self.spare)?;

            let most_pairs = left.saturating_sub(first).saturating_mul(words);
            let most_pairs = most_pairs.min(total / RECORD_BYTES);
            sizes.resize(most_pairs.saturating_mul(SIZES).max(sizes.len()), 0);
            let universe = output.universe;
            encode(
                records,
                universe,
                &mut self.spare,
                &mut sizes,
                |pair, list, lines| output.append_list(self.common.key(pair)?, list, lines),
            )?;
        }
        output.finish()
    }
}

const fn pair_of(record: &[u8; RECORD_BYTES]) -> u32 {
    let [a, b, c, d, ..] = *record;
    u32::from_le_bytes([a, b, c, d])
}

fn grow(buffer: &mut Vec<u8>, length: usize) {
    if buffer.len() < length {
        // Nothing in it is needed, so do not copy it.
        *buffer = Vec::new();
        *buffer = vec![0; length];
    }
}

#[cfg(test)]
mod tests {
    use super::super::bigram::{BigramIndex, BigramPosting};
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    /// The words of a text by their definition, one character at a time.
    fn words(text: &str) -> Vec<String> {
        let runs = text.split(|character: char| !character.is_alphanumeric());
        let runs = runs.filter(|run| !run.is_empty());
        runs.map(|run| run.chars().flat_map(char::to_lowercase).collect())
            .collect()
    }

    /// Every pair with the first end in each line, as plain maps.
    fn expected(common: &[(u32, &str)], texts: &[String]) -> BTreeMap<(u32, u32), Vec<(u32, u32)>> {
        let term = |word: &String| {
            common
                .iter()
                .find(|(_, known)| known == word)
                .map(|(term, _)| *term)
        };
        let mut pairs = BTreeMap::<(u32, u32), Vec<(u32, u32)>>::new();
        for (line, text) in (0_u32..).zip(texts) {
            for (end, two) in (1_u32..).zip(words(text).windows(2)) {
                if let Some(pair) = term(&two[0]).zip(term(&two[1])) {
                    let lines = pairs.entry(pair).or_default();
                    if lines.last().is_none_or(|(last, _)| *last != line) {
                        lines.push((line, end));
                    }
                }
            }
        }
        pairs
    }

    fn texts() -> Vec<String> {
        let words = [
            "the",
            "The",
            "THE",
            "and",
            "it",
            "s",
            "1",
            "don",
            "Über",
            "über",
            "ÉTÉ",
            "été",
            "rare",
            "İt",
            "Kit",
            "x",
            "ſ",
            "你好",
            "the\u{301}",
        ];
        let gaps = [" ", " ", " ", ", ", "'", "’", "…", "--", "\n", ""];
        let mut state = 7_u64;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            usize::try_from(state >> 33)
                .unwrap()
                .checked_rem(bound)
                .unwrap()
        };
        let text = |count: usize, next: &mut dyn FnMut(usize) -> usize| {
            (0..count).fold(String::new(), |text, _| {
                text + words[next(words.len())] + gaps[next(gaps.len())]
            })
        };
        (0..600)
            .map(|line| {
                let count = if line == 77 { 900 } else { next(14) };
                text(count, &mut next)
            })
            .collect()
    }

    #[test]
    fn an_index_has_every_neighbour_whatever_fits_in_memory() {
        let common = [
            (3, "1"),
            (4, "and"),
            (9, "don"),
            (11, "i\u{307}t"),
            (12, "it"),
            (20, "kit"),
            (31, "s"),
            (32, "the"),
            (33, "the1"),
            (40, "été"),
            (41, "über"),
            (50, "你好"),
        ];
        let texts = texts();
        let expected = expected(&common, &texts);
        assert!(expected.len() > 100, "only {} pairs", expected.len());
        let words = CommonWords::new(common.into_iter()).unwrap();
        let universe = u32::try_from(texts.len()).unwrap();
        let mut files = Vec::new();
        for held in [1, 50, 1_000, 1 << 20] {
            let directory = tempdir().unwrap();
            let mut collector = PairCollector::holding(&words, directory.path(), held);
            for (line, text) in (0..).zip(&texts) {
                collector.add(text, line).unwrap();
            }
            assert_eq!(collector.runs.is_empty(), held == 1 << 20, "{held}");
            let path = directory.path().join("index");
            collector.finish(&path, universe).unwrap();
            let index = BigramIndex::open(&path).unwrap();
            for (left, _) in common {
                for (right, _) in common {
                    let found = index.lookup(BigramKey::new(left, right)).unwrap();
                    let lines = expected.get(&(left, right)).map_or(&[][..], Vec::as_slice);
                    let lines = lines.iter().map(|(document, end)| BigramPosting {
                        document: *document,
                        earliest_end_offset: *end,
                    });
                    assert_eq!(found, lines.collect::<Vec<_>>(), "{left} {right}");
                }
            }
            files.push(std::fs::read(path).unwrap());
        }
        assert!(files.windows(2).all(|two| two[0] == two[1]));
    }

    #[test]
    fn no_common_words_and_no_texts_give_an_empty_index() {
        for common in [&[][..], &[(0, "a")]] {
            let words = CommonWords::new(common.iter().copied()).unwrap();
            let directory = tempdir().unwrap();
            let mut collector = PairCollector::holding(&words, directory.path(), 4);
            collector.add("b b b b b b b b b b b b b b b", 0).unwrap();
            let path = directory.path().join("index");
            collector.finish(&path, 1).unwrap();
            let index = BigramIndex::open(&path).unwrap();
            assert_eq!(index.lookup(BigramKey::new(0, 0)).unwrap(), []);
        }
    }

    #[test]
    fn a_line_outside_the_index_is_an_error() {
        let words = CommonWords::new([(0, "a")].into_iter()).unwrap();
        let directory = tempdir().unwrap();
        let mut collector = PairCollector::holding(&words, directory.path(), 4);
        collector.add("a a", 5).unwrap();
        assert!(
            collector
                .finish(&directory.path().join("index"), 5)
                .is_err()
        );
    }
}
