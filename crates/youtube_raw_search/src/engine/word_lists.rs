//! Writes where every word of the lexicon is: `postings.bin`, `positions.bin`
//! and `positions.full.bin`. Blood encodes the lists; see `blood/index`.

use super::blood_index::{
    FIRST_BYTES, POSTING_BYTES, POSTING_SIZES, RECORD_BYTES, REST_BYTES, WordLists, encode_postings,
};
use super::record_runs::{RecordRuns, grow};
use super::{FULL_POSITIONS_FILE, POSITIONS_FILE, POSTINGS_FILE};
use crate::{
    Error, Result,
    cache_io::ColdWriter,
    format::{
        FULL_POSITIONS_MAGIC, HEADER_BYTES, POSITIONS_MAGIC, POSTINGS_MAGIC, widen, write_header,
    },
};
use std::{
    io::{Seek, SeekFrom, Write},
    path::Path,
};

/// A word has a list for its lines and one for its titles.
const FIELDS: u32 = 2;
/// Keys whose records are always read back together. Common words are often
/// neighbours, like "the" and "then", so more of them take more memory. Each run
/// keeps a number for every group.
const GROUP_KEYS: u32 = 64;

/// Where a list is in `postings.bin`.
#[derive(Clone, Copy)]
pub(super) struct List {
    pub(super) offset: u64,
    pub(super) bytes: u32,
    pub(super) lines: u32,
}

/// Where `Terms::scan` adds the words of texts. There are `terms` of them.
pub(super) fn word_runs(directory: &Path, terms: u32, held_records: usize) -> RecordRuns<'_> {
    let groups = terms.saturating_mul(FIELDS).div_ceil(GROUP_KEYS);
    RecordRuns::new(directory, "words", GROUP_KEYS, groups, held_records)
}

/// Writes the lists of all words and returns where they are: for each word the
/// one of its lines and the one of its titles.
pub(super) fn write_word_lists(
    words: RecordRuns<'_>,
    index_path: &Path,
    terms: u32,
    lines: u32,
    titles: u32,
) -> Result<Vec<List>> {
    let mut writer = Writer::create(index_path, terms)?;
    let (mut firsts, mut rests, mut sizes) = (Vec::new(), Vec::new(), Vec::new());
    words.for_each_batch(|records, most_keys, postings| {
        let count = records.len() / RECORD_BYTES;
        grow(postings, count.saturating_mul(POSTING_BYTES));
        grow(&mut firsts, count.saturating_mul(FIRST_BYTES));
        grow(&mut rests, count.saturating_mul(REST_BYTES));
        sizes.resize(most_keys.saturating_mul(POSTING_SIZES).max(sizes.len()), 0);
        let lists = WordLists {
            postings,
            firsts: &mut firsts,
            rests: &mut rests,
            sizes: &mut sizes,
        };
        let keys = encode_postings(records, lines, titles, lists)?;
        let sizes = sizes.as_chunks::<POSTING_SIZES>().0;
        let sizes = sizes.get(..keys).unwrap_or_default();
        writer.append(sizes, postings, &firsts, &rests)
    })?;
    writer.finish()
}

struct Writer {
    postings: ColdWriter,
    firsts: PositionsFile,
    rests: PositionsFile,
    lists: Vec<List>,
    /// Every word has both lists, if only empty ones.
    keys: usize,
}

impl Writer {
    fn create(index_path: &Path, terms: u32) -> Result<Self> {
        let keys = widen(terms).saturating_mul(widen(FIELDS));
        let positions =
            |file: &str, magic| PositionsFile::create(&index_path.join(file), magic, terms, keys);
        Ok(Self {
            postings: create_with_header(&index_path.join(POSTINGS_FILE), *POSTINGS_MAGIC, terms)?,
            firsts: positions(POSITIONS_FILE, *POSITIONS_MAGIC)?,
            rests: positions(FULL_POSITIONS_FILE, *FULL_POSITIONS_MAGIC)?,
            lists: Vec::with_capacity(keys),
            keys,
        })
    }

    /// Adds lists that follow each other in each of the three streams.
    fn append(
        &mut self,
        sizes: &[[u32; POSTING_SIZES]],
        postings: &[u8],
        firsts: &[u8],
        rests: &[u8],
    ) -> Result<()> {
        let start = self.postings.position();
        let mut offset = start;
        for &[key, bytes, first_bytes, rest_bytes, lines] in sizes {
            self.skip_to(widen(key), offset);
            self.push(List {
                offset,
                bytes,
                lines,
            });
            self.firsts.extend(first_bytes)?;
            self.rests.extend(rest_bytes)?;
            offset = offset.saturating_add(bytes.into());
        }
        let length = offset.saturating_sub(start);
        write_start(&mut self.postings, postings, length)?;
        self.firsts.write(firsts)?;
        self.rests.write(rests)
    }

    /// Gives the keys before `key` that have no records an empty list.
    fn skip_to(&mut self, key: usize, offset: u64) {
        while self.lists.len() < key {
            self.push(List {
                offset,
                bytes: 0,
                lines: 0,
            });
        }
    }

    fn push(&mut self, list: List) {
        self.lists.push(list);
        self.firsts.offsets.push(self.firsts.next);
        self.rests.offsets.push(self.rests.next);
    }

    fn finish(mut self) -> Result<Vec<List>> {
        self.skip_to(self.keys, self.postings.position());
        if self.lists.len() != self.keys {
            return Err(Error::Corrupt("a word list has no word".to_string()));
        }
        self.postings.finish()?;
        self.firsts.finish()?;
        self.rests.finish()?;
        Ok(self.lists)
    }
}

/// Positions of all lists. Where each starts comes first, and is known last.
struct PositionsFile {
    output: ColdWriter,
    offsets: Vec<u32>,
    /// Where the next list starts, and how much of that is written.
    next: u32,
    written: u32,
}

impl PositionsFile {
    fn create(path: &Path, magic: [u8; 8], terms: u32, keys: usize) -> Result<Self> {
        let mut output = create_with_header(path, magic, terms)?;
        let offsets = keys.saturating_add(1);
        output.write_all(&vec![0; offsets.saturating_mul(size_of::<u32>())])?;
        Ok(Self {
            output,
            offsets: Vec::with_capacity(offsets),
            next: 0,
            written: 0,
        })
    }

    fn extend(&mut self, bytes: u32) -> Result<()> {
        let next = self.next.checked_add(bytes);
        self.next =
            next.ok_or_else(|| Error::InvalidInput("positions exceed 4 GiB".to_string()))?;
        Ok(())
    }

    fn write(&mut self, positions: &[u8]) -> Result<()> {
        let length = self.next.saturating_sub(self.written);
        write_start(&mut self.output, positions, length.into())?;
        self.written = self.next;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.offsets.push(self.next);
        let table = u64::try_from(HEADER_BYTES).unwrap_or(u64::MAX);
        self.output.seek(SeekFrom::Start(table))?;
        for offset in self.offsets {
            self.output.write_all(&offset.to_le_bytes())?;
        }
        Ok(self.output.finish()?)
    }
}

/// Writes the first `length` of `bytes`.
fn write_start(output: &mut ColdWriter, bytes: &[u8], length: u64) -> Result<()> {
    let length = usize::try_from(length).unwrap_or(usize::MAX);
    let bytes = bytes.get(..length);
    let bytes = bytes.ok_or_else(|| Error::Corrupt("lists exceed their buffer".to_string()))?;
    Ok(output.write_all(bytes)?)
}

/// Creates `path` and writes the standard index header to it.
pub(super) fn create_with_header(path: &Path, magic: [u8; 8], count: u32) -> Result<ColdWriter> {
    let mut output = ColdWriter::create(path)?;
    let mut header = Vec::with_capacity(HEADER_BYTES);
    write_header(&mut header, &magic, count);
    output.write_all(&header)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::super::IndexedField;
    use super::super::pairs::pair_runs;
    use super::super::postings::PostingList;
    use super::super::vocabulary::{
        Vocabulary,
        tests::{texts, words},
    };
    use super::*;
    use crate::positions::PositionCursor;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    /// Lines and the positions in each.
    type Places = BTreeMap<u32, Vec<u32>>;

    fn expected(texts: &[String]) -> BTreeMap<String, Places> {
        let mut places = BTreeMap::<String, Places>::new();
        for (line, text) in (0..).zip(texts) {
            for (position, word) in (0..).zip(words(text)) {
                let lines = places.entry(word).or_default();
                lines.entry(line).or_default().push(position);
            }
        }
        places
    }

    /// The bytes of list `key` of a file of positions.
    fn positions(file: &[u8], key: usize, keys: usize) -> &[u8] {
        let (offsets, _) = file[HEADER_BYTES..].as_chunks::<4>();
        let start = HEADER_BYTES.strict_add(keys.strict_add(1).strict_mul(4));
        let offset = |key: usize| start.strict_add(widen(u32::from_le_bytes(offsets[key])));
        assert_eq!(offset(keys), file.len());
        &file[offset(key)..offset(key.strict_add(1))]
    }

    #[test]
    fn lists_have_every_place_of_a_word_whatever_fits_in_memory() {
        let texts = texts();
        let (lines, titles) = texts.split_at(500);
        let mut vocabulary = Vocabulary::default();
        for text in &texts {
            vocabulary.learn(text, 1).unwrap();
        }
        let mut terms = vocabulary.number(u32::MAX).unwrap();
        let count = u32::try_from(terms.len()).unwrap();
        let expected = [expected(lines), expected(titles)];
        let (line_count, title_count) = (500, 100);
        // So the smallest runs are read in several batches.
        assert!(count * FIELDS > 4 * GROUP_KEYS, "only {count} words");
        let mut files = Vec::new();
        for held in [1, 50, 1_000, 1 << 20] {
            let directory = tempdir().unwrap();
            let mut runs = word_runs(directory.path(), count, held);
            let mut pairs = pair_runs(&terms, directory.path(), "pairs", 1);
            for (texts, field) in [(titles, IndexedField::Title), (lines, IndexedField::Text)] {
                for (line, text) in (0..).zip(texts) {
                    terms
                        .scan(text, line, field, &mut runs, &mut pairs)
                        .unwrap();
                }
            }
            assert_eq!(runs.run_count() == 0, held == 1 << 20, "{held}");
            let lists =
                write_word_lists(runs, directory.path(), count, line_count, title_count).unwrap();
            let read = |name: &str| std::fs::read(directory.path().join(name)).unwrap();
            let streams = [POSTINGS_FILE, POSITIONS_FILE, FULL_POSITIONS_FILE].map(read);
            assert_eq!(lists.len(), terms.len() * 2);
            for (key, list) in lists.iter().enumerate() {
                let (word, _) = terms.iter().nth(key / 2).unwrap();
                let places = expected[key % 2].get(word).cloned().unwrap_or_default();
                let start = usize::try_from(list.offset).unwrap();
                let postings = &streams[0][start..start + widen(list.bytes)];
                let firsts = positions(&streams[1], key, lists.len());
                let universe = [line_count, title_count][key % 2];
                let postings =
                    PostingList::new(postings, firsts, list.lines, universe, false).unwrap();
                let mut postings = postings.cursor();
                let mut rests = PositionCursor::new(positions(&streams[2], key, lists.len()));
                let (mut found, mut line_positions) = (Places::new(), Vec::new());
                while let Some(line) = postings.next().unwrap() {
                    let first = postings.first_position().unwrap();
                    let frequency = postings.frequency().unwrap();
                    rests
                        .read_into(first, frequency, &mut line_positions)
                        .unwrap();
                    found.insert(line, line_positions.clone());
                }
                rests.finish().unwrap();
                assert_eq!(found, places, "{word} {}", key % 2);
            }
            files.push(streams);
        }
        assert!(files.windows(2).all(|two| two[0] == two[1]));
    }

    #[test]
    fn an_index_without_words_has_empty_files() {
        let directory = tempdir().unwrap();
        let runs = word_runs(directory.path(), 0, 4);
        let lists = write_word_lists(runs, directory.path(), 0, 0, 0).unwrap();
        assert!(lists.is_empty());
        for (file, bytes) in [
            (POSTINGS_FILE, 16),
            (POSITIONS_FILE, 20),
            (FULL_POSITIONS_FILE, 20),
        ] {
            let length = std::fs::metadata(directory.path().join(file))
                .unwrap()
                .len();
            assert_eq!(length, bytes, "{file}");
        }
    }
}
