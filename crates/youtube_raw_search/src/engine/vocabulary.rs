//! The words of a generation: first learned from its texts, then numbered in
//! byte order, which is their number in the lexicon.

use super::blood_index::{self, KnownWords, Learned};
use super::builder::for_each_token;
use super::{IndexedField, record_runs::RecordRuns};
use crate::{Error, Result, format::widen};

/// Not among the common words.
const NOT_COMMON: u32 = u32::MAX;
/// Blood numbers the words of a pair in 32 bits together.
const MOST_COMMON: usize = 65_535;

#[cold]
fn too_many() -> Error {
    Error::InvalidInput("an index has too many words".to_string())
}

/// A table for this many words: two to four slots for each, two numbers a slot.
fn table_for(words: usize) -> Result<Vec<u32>> {
    let slots = words.saturating_add(1).saturating_mul(2);
    let slots = slots.checked_next_power_of_two().ok_or_else(too_many)?;
    Ok(vec![0; slots.saturating_mul(2)])
}

/// Texts as Blood takes them. It does not know which characters above ASCII are
/// letters, nor their lower case, so a text with any is replaced by its words,
/// with a space after each.
#[derive(Default)]
struct PlainText {
    words: String,
}

impl PlainText {
    fn of<'a>(&'a mut self, text: &'a str) -> Result<&'a str> {
        if text.is_ascii() {
            return Ok(text);
        }
        self.words.clear();
        for_each_token(text, |word| {
            self.words.push_str(word);
            self.words.push(' ');
            Ok(())
        })?;
        Ok(&self.words)
    }
}

/// Words in the order they were first seen.
#[derive(Default)]
pub(super) struct Vocabulary {
    words: Vec<u8>,
    ends: Vec<u32>,
    table: Vec<u32>,
    marks: Vec<u32>,
    weights: Vec<u32>,
    count: u64,
    /// Texts so far. Each marks its words with its number, from 1 on, so that
    /// it adds its weight to a word once.
    texts: u32,
    plain: PlainText,
}

impl Vocabulary {
    /// Learns the words of a text and adds `weight` to each of them once.
    /// Returns how many words the text has.
    pub(super) fn learn(&mut self, text: &str, weight: u32) -> Result<u32> {
        let mark = self.texts.checked_add(1).ok_or_else(too_many)?;
        self.texts = mark;
        let mut plain = std::mem::take(&mut self.plain);
        let text = plain.of(text)?;
        self.make_room(text.len())?;
        let learned = Learned {
            words: &mut self.words,
            ends: &mut self.ends,
            table: &mut self.table,
            marks: &mut self.marks,
            weights: &mut self.weights,
            count: &mut self.count,
        };
        let tokens = blood_index::learn(learned, text, mark, weight)?;
        self.plain = plain;
        Ok(tokens)
    }

    fn count(&self) -> usize {
        usize::try_from(self.count).unwrap_or(usize::MAX)
    }

    fn used(&self) -> usize {
        let last = self.count().checked_sub(1);
        last.and_then(|last| self.ends.get(last))
            .map_or(0, |end| widen(*end))
    }

    /// Room for the words of a text this long, if all are new.
    fn make_room(&mut self, text_bytes: usize) -> Result<()> {
        let bytes = self.used().saturating_add(text_bytes);
        if self.words.len() < bytes {
            let length = bytes.saturating_mul(2).min(widen(u32::MAX));
            self.words.resize(length.max(bytes), 0);
        }
        let words = self.count().saturating_add(text_bytes / 2);
        let words = words.saturating_add(1);
        if self.ends.len() < words {
            let length = words.saturating_mul(2);
            for numbers in [&mut self.ends, &mut self.marks, &mut self.weights] {
                numbers.resize(length, 0);
            }
            self.table = table_for(length)?;
            let ends = self.ends.get(..self.count()).unwrap_or_default();
            let words = self.words.get(..self.used()).unwrap_or_default();
            blood_index::number(words, ends, &mut self.table)?;
        }
        Ok(())
    }

    /// Numbers the words in byte order. Those that weigh more than
    /// `common_above` are the common ones, whose pairs an index has.
    pub(super) fn number(self, common_above: u32) -> Result<Terms> {
        let count = self.count();
        let words = self.ends.iter().zip(&self.weights).take(count);
        let mut start = 0;
        let mut sorted = Vec::with_capacity(count);
        for (end, weight) in words {
            let end = widen(*end);
            let word = self.words.get(start..end).unwrap_or_default();
            sorted.push((word, *weight));
            start = end;
        }
        sorted.sort_unstable();

        let mut terms = Terms {
            words: Vec::with_capacity(start),
            ends: Vec::with_capacity(count),
            table: table_for(count)?,
            weights: Vec::with_capacity(count),
            common: Vec::with_capacity(count),
            common_ids: Vec::new(),
            plain: self.plain,
        };
        for ((word, weight), term) in sorted.into_iter().zip(0_u32..) {
            terms.words.extend_from_slice(word);
            let end = u32::try_from(terms.words.len()).map_err(|_| too_many())?;
            terms.ends.push(end);
            terms.weights.push(weight);
            let mut common = NOT_COMMON;
            if weight > common_above {
                common = u32::try_from(terms.common_ids.len()).unwrap_or(NOT_COMMON);
                terms.common_ids.push(term);
            }
            terms.common.push(common);
        }
        if terms.common_ids.len() > MOST_COMMON {
            return Err(Error::InvalidInput(
                "too many common words for pairs".to_string(),
            ));
        }
        blood_index::number(&terms.words, &terms.ends, &mut terms.table)?;
        Ok(terms)
    }
}

/// The words of the lexicon, and a table to find them in a text.
pub(super) struct Terms {
    words: Vec<u8>,
    ends: Vec<u32>,
    table: Vec<u32>,
    weights: Vec<u32>,
    /// The number of each word among the common ones.
    common: Vec<u32>,
    /// The common words as lexicon numbers.
    common_ids: Vec<u32>,
    plain: PlainText,
}

impl Terms {
    pub(super) const fn len(&self) -> usize {
        self.ends.len()
    }

    /// Every word and its weight.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, u32)> {
        let starts = std::iter::once(0).chain(self.ends.iter().copied());
        let bounds = starts.zip(&self.ends).zip(&self.weights);
        bounds.map(|((start, end), weight)| {
            let word = self.words.get(widen(start)..widen(*end));
            // They are whole words of a text, and so UTF-8.
            let word = std::str::from_utf8(word.unwrap_or_default());
            (word.unwrap_or_default(), *weight)
        })
    }

    pub(super) fn common_terms(&self) -> &[u32] {
        &self.common_ids
    }

    /// Adds a record for every word of a text, and for every pair of common ones.
    pub(super) fn scan(
        &mut self,
        text: &str,
        line: u32,
        field: IndexedField,
        words: &mut RecordRuns<'_>,
        pairs: &mut RecordRuns<'_>,
    ) -> Result<()> {
        let text = self.plain.of(text)?;
        let known = KnownWords {
            bytes: &self.words,
            ends: &self.ends,
            table: &self.table,
            common: &self.common,
            common_count: u32::try_from(self.common_ids.len()).unwrap_or(u32::MAX),
        };
        // A word needs a letter, and a pair one more word than the last.
        let most = text.len() / 2;
        let words = words.room(most.saturating_add(1))?;
        blood_index::scan(
            known,
            text,
            line,
            u32::from(field == IndexedField::Title),
            words,
            pairs.room(most)?,
        )
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// The words of a text by their definition, one character at a time.
    pub(in crate::engine) fn words(text: &str) -> Vec<String> {
        let runs = text.split(|character: char| !character.is_alphanumeric());
        let runs = runs.filter(|run| !run.is_empty());
        runs.map(|run| run.chars().flat_map(char::to_lowercase).collect())
            .collect()
    }

    pub(in crate::engine) fn texts() -> Vec<String> {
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
    fn words_are_numbered_in_byte_order_and_weigh_what_their_texts_do() {
        let texts = texts();
        let (lines, titles) = texts.split_at(500);
        let mut vocabulary = Vocabulary::default();
        let mut expected = BTreeMap::<String, u32>::new();
        for (texts, weight) in [(lines, 1), (titles, 7)] {
            for text in texts {
                let tokens = vocabulary.learn(text, weight).unwrap();
                let words = words(text);
                assert_eq!(widen(tokens), words.len(), "{text}");
                let distinct = BTreeSet::from_iter(words);
                for word in distinct {
                    *expected.entry(word).or_default() += weight;
                }
            }
        }
        let common_above = 200;
        let terms = vocabulary.number(common_above).unwrap();
        let found = terms
            .iter()
            .map(|(word, weight)| (word.to_string(), weight));
        assert_eq!(
            found.collect::<Vec<_>>(),
            expected.clone().into_iter().collect::<Vec<_>>()
        );
        let common = (0..)
            .zip(expected.values())
            .filter(|(_, weight)| **weight > common_above);
        let common = common.map(|(term, _)| term).collect::<Vec<_>>();
        assert!(!common.is_empty() && common.len() < terms.len());
        assert_eq!(terms.common_terms(), common);
    }

    #[test]
    fn a_text_longer_than_all_before_makes_room() {
        let mut vocabulary = Vocabulary::default();
        vocabulary.learn("first", 1).unwrap();
        let long = (0..50_000).map(|word| ["w", &word.to_string(), " "].concat());
        let long = long.collect::<String>();
        assert_eq!(vocabulary.learn(&long, 1).unwrap(), 50_000);
        assert_eq!(vocabulary.learn("w49999 first", 1).unwrap(), 2);
        let terms = vocabulary.number(1).unwrap();
        assert_eq!(terms.len(), 50_001);
        let common = terms
            .iter()
            .filter(|(_, weight)| *weight == 2)
            .map(|(word, _)| word);
        assert_eq!(common.collect::<Vec<_>>(), ["first", "w49999"]);
    }

    #[test]
    fn no_texts_have_no_words() {
        let terms = Vocabulary::default().number(0).unwrap();
        assert_eq!((terms.len(), terms.iter().count()), (0, 0));
    }
}
