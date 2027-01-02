//! Writes a pair index: where two common words are next to each other.
//!
//! The common words are numbered in byte order, and a pair is one number. Blood
//! finds the pairs of a text and encodes the lists; see `blood/index`.

use super::bigram::{BigramIndexWriter, BigramKey};
use super::blood_index::{PAIR_BYTES, PAIR_SIZES, PAIR_SLACK, RECORD_BYTES, encode_pairs};
use super::record_runs::{RecordRuns, grow};
use super::vocabulary::Terms;
use crate::{Error, Result, format::widen};
use std::path::Path;

#[cold]
fn corrupt(message: &str) -> Error {
    Error::Corrupt(message.to_string())
}

/// Where `Terms::scan` adds the pairs of texts.
pub(super) fn pair_runs<'a>(
    terms: &Terms,
    directory: &'a Path,
    name: &'static str,
    held_records: usize,
) -> RecordRuns<'a> {
    // The pairs with the same left word are read back together.
    let words = u32::try_from(terms.common_terms().len()).unwrap_or(u32::MAX);
    RecordRuns::new(directory, name, words, words, held_records)
}

/// Writes the index of all pairs to `path`. Lines are below `universe`.
pub(super) fn write_pairs(
    pairs: RecordRuns<'_>,
    terms: &Terms,
    path: &Path,
    universe: u32,
) -> Result<()> {
    let common = terms.common_terms();
    let words = u32::try_from(common.len()).unwrap_or(u32::MAX);
    let key = |pair: u32| {
        let term = |word: Option<u32>| common.get(widen(word?)).copied();
        let left = term(pair.checked_div(words));
        let right = term(pair.checked_rem(words));
        left.zip(right)
            .map(|(left, right)| BigramKey::new(left, right))
            .ok_or_else(|| corrupt("a pair has no words"))
    };
    let mut output = BigramIndexWriter::create(path, universe, common)?;
    let mut sizes = Vec::new();
    let universe = output.universe;
    pairs.for_each_batch(|records, most_pairs, lists| {
        encode(
            records,
            universe,
            most_pairs,
            lists,
            &mut sizes,
            |pair, list, lines| output.append_list(key(pair)?, list, lines),
        )
    })?;
    output.finish()
}

/// Hands over the pair, list and number of lines of every pair in sorted
/// records, which are `most_pairs` or fewer.
fn encode(
    records: &mut [u8],
    universe: u32,
    most_pairs: usize,
    lists: &mut Vec<u8>,
    sizes: &mut Vec<u32>,
    mut write: impl FnMut(u32, &[u8], u32) -> Result<()>,
) -> Result<()> {
    let most_bytes = (records.len() / RECORD_BYTES).saturating_mul(PAIR_BYTES);
    grow(lists, most_bytes.saturating_add(PAIR_SLACK));
    sizes.resize(most_pairs.saturating_mul(PAIR_SIZES).max(sizes.len()), 0);
    let pairs = encode_pairs(records, universe, lists, sizes)?;
    let mut rest = &**lists;
    for &[pair, bytes, lines] in sizes.as_chunks::<PAIR_SIZES>().0.iter().take(pairs) {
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
    let mut list = Vec::new();
    let write = |_, bytes: &[u8], lines| {
        if widen(lines) != postings.len() {
            return Err(corrupt("a line is listed twice"));
        }
        list.extend_from_slice(bytes);
        Ok(())
    };
    encode(
        &mut records,
        universe,
        1,
        &mut Vec::new(),
        &mut Vec::new(),
        write,
    )?;
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::super::IndexedField;
    use super::super::bigram::{BigramIndex, BigramPosting};
    use super::super::vocabulary::{
        Vocabulary,
        tests::{texts, words},
    };
    use super::super::word_lists::{word_runs, write_word_lists};
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    /// Every pair of these words, with its first end in each line.
    fn expected(
        common: &[String],
        texts: &[String],
    ) -> BTreeMap<(String, String), Vec<(u32, u32)>> {
        let mut pairs = BTreeMap::<_, Vec<(u32, u32)>>::new();
        for (line, text) in (0_u32..).zip(texts) {
            for (end, two) in (1_u32..).zip(words(text).windows(2)) {
                if two.iter().all(|word| common.contains(word)) {
                    let pair = (two[0].clone(), two[1].clone());
                    let lines = pairs.entry(pair).or_default();
                    if lines.last().is_none_or(|(last, _)| *last != line) {
                        lines.push((line, end));
                    }
                }
            }
        }
        pairs
    }

    fn terms(texts: &[String], common_above: u32) -> Terms {
        let mut vocabulary = Vocabulary::default();
        for text in texts {
            vocabulary.learn(text, 1).unwrap();
        }
        vocabulary.number(common_above).unwrap()
    }

    #[test]
    fn an_index_has_every_neighbour_whatever_fits_in_memory() {
        let texts = texts();
        let mut terms = terms(&texts, 150);
        let lexicon = terms.iter().map(|(word, _)| word.to_string());
        let lexicon = lexicon.collect::<Vec<_>>();
        let common = terms.common_terms().to_vec();
        let words_of = |term: &u32| lexicon[widen(*term)].clone();
        let common_words = common.iter().map(words_of).collect::<Vec<_>>();
        assert!(
            (4..lexicon.len()).contains(&common.len()),
            "{common_words:?}"
        );
        let expected = expected(&common_words, &texts);
        let universe = u32::try_from(texts.len()).unwrap();
        let mut files = Vec::new();
        for held in [1, 50, 1_000, 1 << 20] {
            let directory = tempdir().unwrap();
            let mut all = word_runs(directory.path(), universe, held);
            let mut pairs = pair_runs(&terms, directory.path(), "pairs", held);
            for (line, text) in (0..).zip(&texts) {
                terms
                    .scan(text, line, IndexedField::Text, &mut all, &mut pairs)
                    .unwrap();
            }
            assert_eq!(pairs.run_count() == 0, held == 1 << 20, "{held}");
            let path = directory.path().join("index");
            write_pairs(pairs, &terms, &path, universe).unwrap();
            let index = BigramIndex::open(&path).unwrap();
            let mut found_pairs = 0;
            for left in &common {
                for right in &common {
                    let found = index.lookup(BigramKey::new(*left, *right)).unwrap();
                    let lines = expected.get(&(words_of(left), words_of(right)));
                    let lines = lines.into_iter().flatten();
                    let lines = lines.map(|(document, end)| BigramPosting {
                        document: *document,
                        earliest_end_offset: *end,
                    });
                    assert_eq!(found, lines.collect::<Vec<_>>(), "{left} {right}");
                    found_pairs += usize::from(!found.is_empty());
                }
            }
            assert_eq!(found_pairs, expected.len());
            files.push(std::fs::read(path).unwrap());
        }
        assert!(files.windows(2).all(|two| two[0] == two[1]));
    }

    #[test]
    fn an_index_without_common_words_is_empty() {
        let texts = ["b b b b".to_string()];
        let mut terms = terms(&texts, 1);
        let directory = tempdir().unwrap();
        let mut all = word_runs(directory.path(), 1, 4);
        let mut pairs = pair_runs(&terms, directory.path(), "pairs", 1);
        terms
            .scan(&texts[0], 0, IndexedField::Text, &mut all, &mut pairs)
            .unwrap();
        let path = directory.path().join("index");
        write_pairs(pairs, &terms, &path, 1).unwrap();
        let index = BigramIndex::open(&path).unwrap();
        assert_eq!(index.lookup(BigramKey::new(0, 0)).unwrap(), []);
    }

    #[test]
    fn a_line_outside_the_index_is_an_error() {
        let texts = ["a a".to_string()];
        let mut terms = terms(&texts, 0);
        let directory = tempdir().unwrap();
        let mut all = word_runs(directory.path(), 1, 4);
        let mut pairs = pair_runs(&terms, directory.path(), "pairs", 4);
        terms
            .scan(&texts[0], 5, IndexedField::Text, &mut all, &mut pairs)
            .unwrap();
        let path = directory.path().join("index");
        assert!(write_pairs(pairs, &terms, &path, 5).is_err());
        assert!(write_word_lists(all, directory.path(), 1, 5, 5).is_err());
    }
}
