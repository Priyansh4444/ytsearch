//! The typo-tolerant term trie (`fuzzy.bin`). Building, checking and walking
//! its node records is done in Blood (`blood/fuzzy`); this module owns the file.

use crate::{
    Error, Result,
    cache_io::ColdWriter,
    format::{FUZZY_MAGIC, HEADER_BYTES, MappedFile, read_u32, write_header},
};
use std::{io::Write, path::Path};

pub const FUZZY_FILE: &str = "fuzzy.bin";

const NODE_BYTES: usize = 20;
const MAX_QUERY_BYTES: usize = 64;

unsafe extern "C" {
    fn ytsearch_fuzzy_build(
        packed: *const u8,
        packed_len: usize,
        out: *mut u8,
        out_len: usize,
        nodes: *mut u32,
    ) -> i32;
    fn ytsearch_fuzzy_validate(records: *const u8, records_len: usize, expected_terms: u64) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn ytsearch_fuzzy_candidates(
        records: *const u8,
        records_len: usize,
        query: *const u8,
        query_len: usize,
        maximum_distance: u8,
        maximum_per_distance: u64,
        flags: u8,
        terms: *mut u32,
        terms_len: usize,
        distances: *mut u8,
        distances_len: usize,
        exact: *mut u8,
        exact_len: usize,
    ) -> i64;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FuzzyCandidate {
    pub term: u32,
    pub distance: u8,
    pub exact: bool,
}

pub struct FuzzyIndex {
    pub(crate) file: MappedFile,
}

/// The message for a fault code from `blood/fuzzy` (`Fault.code`).
fn fault(code: i64) -> Error {
    Error::Corrupt(
        match code {
            1 => "fuzzy terms must be strictly sorted",
            2 => "fuzzy trie children are not sorted",
            3 => "fuzzy trie exceeds u32 nodes",
            4 => "fuzzy trie node exceeds u16 children",
            5 => "fuzzy terms are malformed",
            6 => "fuzzy index has an invalid node boundary",
            7 => "fuzzy trie child does not follow its parent",
            8 => "fuzzy parent count overflows",
            9 => "fuzzy trie children are not strictly sorted",
            10 => "fuzzy trie terminal is outside the lexicon",
            11 => "fuzzy trie contains a duplicate terminal",
            12 => "fuzzy trie is not a complete tree",
            13 => "fuzzy trie node is out of bounds",
            14 => "fuzzy node has children without an offset",
            15 => "fuzzy child range overflows",
            16 => "fuzzy child range extends beyond the index",
            17 => "fuzzy output buffer is too small",
            _ => "fuzzy trie failed",
        }
        .to_string(),
    )
}

fn overflow() -> Error {
    Error::Corrupt("fuzzy index length overflows".to_string())
}

pub fn write_index<'a, I>(path: &Path, terms: I) -> Result<()>
where
    I: IntoIterator<Item = (u32, &'a str, u32, u32)>,
{
    let mut packed = Vec::new();
    let mut term_bytes = 0_usize;
    for (term_id, term, text_frequency, title_frequency) in terms {
        let length = u32::try_from(term.len()).map_err(|_| fault(5))?;
        packed.extend_from_slice(&term_id.to_le_bytes());
        packed.extend_from_slice(&text_frequency.to_le_bytes());
        packed.extend_from_slice(&title_frequency.to_le_bytes());
        packed.extend_from_slice(&length.to_le_bytes());
        packed.extend_from_slice(term.as_bytes());
        term_bytes = term_bytes.checked_add(term.len()).ok_or_else(overflow)?;
    }
    // One node per term byte is the most a trie can need, plus the root.
    let capacity = term_bytes
        .checked_add(1)
        .and_then(|nodes| nodes.checked_mul(NODE_BYTES))
        .ok_or_else(overflow)?;
    let mut records = vec![0_u8; capacity];
    let mut node_count = 0_u32;
    // SAFETY: both buffers are valid for their lengths, `records` and
    // `node_count` are exclusive, and the callee keeps no pointer. A trap
    // inside Blood returns a nonzero code.
    let code = unsafe {
        ytsearch_fuzzy_build(
            packed.as_ptr(),
            packed.len(),
            records.as_mut_ptr(),
            records.len(),
            &raw mut node_count,
        )
    };
    if code != 0 {
        return Err(fault(i64::from(code)));
    }
    let used = usize::try_from(node_count)
        .ok()
        .and_then(|nodes| nodes.checked_mul(NODE_BYTES))
        .ok_or_else(overflow)?;
    records.truncate(used);

    let mut output = ColdWriter::create(&path.join(FUZZY_FILE))?;
    let mut header = Vec::with_capacity(HEADER_BYTES);
    write_header(&mut header, FUZZY_MAGIC, node_count);
    output.write_all(&header)?;
    output.write_all(&records)?;
    output.finish()?;
    Ok(())
}

impl FuzzyIndex {
    pub fn open(path: &Path, expected_terms: usize) -> Result<Self> {
        let file = MappedFile::open(&path.join(FUZZY_FILE), FUZZY_MAGIC)?;
        let nodes = usize::try_from(read_u32(file.bytes(), 8)?).map_err(|_| overflow())?;
        let records_bytes = nodes.checked_mul(NODE_BYTES).ok_or_else(overflow)?;
        let expected_bytes = HEADER_BYTES
            .checked_add(records_bytes)
            .ok_or_else(|| Error::Corrupt("fuzzy index boundary overflows".to_string()))?;
        if nodes == 0 || expected_bytes != file.bytes().len() {
            return Err(fault(6));
        }
        let index = Self { file };
        let records = index.records();
        let expected = u64::try_from(expected_terms).map_err(|_| overflow())?;
        // SAFETY: `records` is readable for its length and not kept.
        let code = unsafe { ytsearch_fuzzy_validate(records.as_ptr(), records.len(), expected) };
        if code != 0 {
            return Err(fault(i64::from(code)));
        }
        Ok(index)
    }

    fn records(&self) -> &[u8] {
        self.file.bytes().get(HEADER_BYTES..).unwrap_or_default()
    }

    pub fn candidates(
        &self,
        query: &str,
        maximum_distance: u8,
        maximum_per_distance: usize,
        prefix: bool,
        search_text: bool,
        search_title: bool,
    ) -> Result<Vec<FuzzyCandidate>> {
        if query.is_empty()
            || query.len() > MAX_QUERY_BYTES
            || maximum_per_distance == 0
            || maximum_distance > 2
        {
            return Ok(Vec::new());
        }
        let room = maximum_per_distance
            .checked_mul(usize::from(maximum_distance) + 1)
            .ok_or_else(overflow)?;
        let per = u64::try_from(maximum_per_distance).map_err(|_| overflow())?;
        let flags = u8::from(prefix) | (u8::from(search_text) << 1) | (u8::from(search_title) << 2);
        let mut terms = vec![0_u32; room];
        let mut distances = vec![0_u8; room];
        let mut exact = vec![0_u8; room];
        let records = self.records();
        // SAFETY: every buffer is valid for its length, the output columns are
        // exclusive and disjoint, and the callee keeps no pointer. A trap
        // inside Blood returns a negative count.
        let written = unsafe {
            ytsearch_fuzzy_candidates(
                records.as_ptr(),
                records.len(),
                query.as_ptr(),
                query.len(),
                maximum_distance,
                per,
                flags,
                terms.as_mut_ptr(),
                terms.len(),
                distances.as_mut_ptr(),
                distances.len(),
                exact.as_mut_ptr(),
                exact.len(),
            )
        };
        let count = usize::try_from(written).map_err(|_| fault(written.saturating_neg()))?;
        Ok(terms
            .into_iter()
            .zip(distances)
            .zip(exact)
            .take(count)
            .map(|((term, distance), exact)| FuzzyCandidate {
                term,
                distance,
                exact: exact != 0,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::OpenOptions,
        io::{Seek, SeekFrom},
    };
    use tempfile::TempDir;

    fn fixture() -> (TempDir, FuzzyIndex) {
        let root = TempDir::new().expect("temp dir");
        write_index(
            root.path(),
            [
                (0, "black", 20, 0),
                (1, "blackhole", 8, 1),
                (2, "blackout", 30, 0),
                (3, "quantum", 50, 2),
                (4, "relative", 5, 0),
                (5, "relativity", 40, 3),
            ],
        )
        .expect("write fuzzy index");
        let index = FuzzyIndex::open(root.path(), 6).expect("open fuzzy index");
        (root, index)
    }

    #[test]
    fn prefix_and_damerau_candidates_are_frequency_ranked() {
        let (_root, index) = fixture();
        let prefix = index
            .candidates("black", 0, 4, true, true, true)
            .expect("prefix candidates");
        assert_eq!(
            prefix.iter().map(|value| value.term).collect::<Vec<_>>(),
            vec![0, 2, 1]
        );
        assert!(prefix[0].exact);

        let transposed = index
            .candidates("blackhloe", 1, 4, false, true, true)
            .expect("transposed candidate");
        assert!(
            transposed
                .iter()
                .any(|value| value.term == 1 && value.distance == 1)
        );
    }

    #[test]
    fn two_edit_candidates_respect_the_distance_gate() {
        let (_root, index) = fixture();
        assert!(
            index
                .candidates("relativtyy", 1, 4, false, true, true)
                .expect("one edit")
                .is_empty()
        );
        assert!(
            index
                .candidates("relativtyy", 2, 4, false, true, true)
                .expect("two edits")
                .iter()
                .any(|value| value.term == 5 && value.distance == 2)
        );
    }

    #[test]
    fn cyclic_or_overlapping_child_ranges_are_rejected() {
        let (root, index) = fixture();
        drop(index);
        let mut file = OpenOptions::new()
            .write(true)
            .open(root.path().join(FUZZY_FILE))
            .expect("fuzzy file");
        file.seek(SeekFrom::Start((HEADER_BYTES + 4) as u64))
            .expect("seek root child");
        file.write_all(&0_u32.to_le_bytes())
            .expect("write cyclic child");
        assert!(matches!(
            FuzzyIndex::open(root.path(), 6),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn trie_matches_a_reference_damerau_distance_on_small_words() {
        let root = TempDir::new().expect("temp dir");
        let mut words = Vec::new();
        for length in 1..=3 {
            generate_words(&mut words, String::new(), length);
        }
        words.sort_unstable();
        write_index(
            root.path(),
            words
                .iter()
                .enumerate()
                .map(|(index, word)| (index as u32, word.as_str(), 1, 0)),
        )
        .expect("write fuzzy index");
        let index = FuzzyIndex::open(root.path(), words.len()).expect("open fuzzy index");

        for query in &words {
            let actual = index
                .candidates(query, 2, words.len(), false, true, false)
                .expect("candidates")
                .into_iter()
                .map(|candidate| (candidate.term as usize, candidate.distance))
                .collect::<std::collections::HashMap<_, _>>();
            for (term, word) in words.iter().enumerate() {
                let distance = reference_osa_distance(query.as_bytes(), word.as_bytes());
                assert_eq!(
                    actual.get(&term).copied(),
                    (distance <= 2).then_some(distance),
                    "query={query} term={word}"
                );
            }
        }

        let prefix = index
            .candidates("ab", 0, words.len(), true, true, false)
            .expect("prefix candidates")
            .into_iter()
            .map(|candidate| candidate.term as usize)
            .collect::<std::collections::HashSet<_>>();
        let expected = words
            .iter()
            .enumerate()
            .filter_map(|(index, word)| word.starts_with("ab").then_some(index))
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(prefix, expected);
    }

    fn generate_words(output: &mut Vec<String>, prefix: String, remaining: usize) {
        if remaining == 0 {
            output.push(prefix);
            return;
        }
        for character in ['a', 'b', 'c'] {
            let mut next = prefix.clone();
            next.push(character);
            generate_words(output, next, remaining - 1);
        }
    }

    fn reference_osa_distance(left: &[u8], right: &[u8]) -> u8 {
        let mut rows = vec![vec![0_u8; right.len() + 1]; left.len() + 1];
        for (index, row) in rows.iter_mut().enumerate() {
            row[0] = index as u8;
        }
        for (column, value) in rows[0].iter_mut().enumerate() {
            *value = column as u8;
        }
        for row in 1..=left.len() {
            for column in 1..=right.len() {
                let substitution = rows[row - 1][column - 1]
                    .saturating_add(u8::from(left[row - 1] != right[column - 1]));
                rows[row][column] = rows[row - 1][column]
                    .saturating_add(1)
                    .min(rows[row][column - 1].saturating_add(1))
                    .min(substitution);
                if row > 1
                    && column > 1
                    && left[row - 1] == right[column - 2]
                    && left[row - 2] == right[column - 1]
                {
                    rows[row][column] =
                        rows[row][column].min(rows[row - 2][column - 2].saturating_add(1));
                }
            }
        }
        rows[left.len()][right.len()]
    }
}
