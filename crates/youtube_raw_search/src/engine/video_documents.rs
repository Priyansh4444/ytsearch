//! A video's document IDs, kept as bounds when they form one run.
//!
//! The builder gives each moment the next document ID in source order, so a
//! video whose moments arrive together owns one contiguous run of IDs. That
//! is nearly every video, and storing the run as its bounds instead of a
//! list drops four bytes per document from the resident video table. A video
//! whose moments interleave with another's keeps its list. Both forms
//! serialize as the same JSON array, so the on-disk format is unchanged.

use serde::de::{SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::ops::Range;

/// A video's document IDs in ascending order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum VideoDocuments {
    /// Every ID in the range, ascending.
    Run(Range<u32>),
    /// IDs that are not one contiguous run.
    List(Vec<u32>),
}

impl Default for VideoDocuments {
    fn default() -> Self {
        Self::Run(0..0)
    }
}

impl VideoDocuments {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Run(run) => run.len(),
            Self::List(list) => list.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn first(&self) -> Option<u32> {
        match self {
            Self::Run(run) => (!run.is_empty()).then_some(run.start),
            Self::List(list) => list.first().copied(),
        }
    }

    pub(super) fn last(&self) -> Option<u32> {
        match self {
            Self::Run(run) => run.end.checked_sub(1).filter(|_| !run.is_empty()),
            Self::List(list) => list.last().copied(),
        }
    }

    pub(super) fn get(&self, index: usize) -> Option<u32> {
        match self {
            Self::Run(run) => u32::try_from(index)
                .ok()
                .and_then(|index| run.start.checked_add(index))
                .filter(|document| *document < run.end),
            Self::List(list) => list.get(index).copied(),
        }
    }

    /// Index of the first document at or after `target`, counting from
    /// `from`. A run answers by arithmetic; a list by binary search.
    pub(super) fn first_at_or_after(&self, from: usize, target: u32) -> usize {
        match self {
            Self::Run(run) => usize::try_from(target.saturating_sub(run.start))
                .unwrap_or(usize::MAX)
                .max(from)
                .min(run.len()),
            Self::List(list) => {
                let remaining = list.get(from..).unwrap_or_default();
                from.saturating_add(remaining.partition_point(|document| *document < target))
            }
        }
    }

    pub(super) fn iter(&self) -> Iter<'_> {
        match self {
            Self::Run(run) => Iter::Run(run.clone()),
            Self::List(list) => Iter::List(list.iter()),
        }
    }

    /// Appends the maximal contiguous runs, in order.
    pub(super) fn extend_runs(&self, runs: &mut Vec<Range<u32>>) {
        match self {
            Self::Run(run) => {
                if !run.is_empty() {
                    runs.push(run.clone());
                }
            }
            Self::List(list) => {
                let mut current: Option<Range<u32>> = None;
                for &document in list {
                    match &mut current {
                        Some(run) if run.end == document => {
                            if let Some(end) = document.checked_add(1) {
                                run.end = end;
                                continue;
                            }
                        }
                        _ => {}
                    }
                    runs.extend(current.take());
                    current = document.checked_add(1).map(|end| document..end);
                }
                runs.extend(current);
            }
        }
    }

    pub(super) fn is_strictly_increasing(&self) -> bool {
        match self {
            Self::Run(_) => true,
            Self::List(list) => list.is_sorted_by(|left, right| left < right),
        }
    }

    /// Adds the next document. Stays a run while each ID follows the last.
    pub(super) fn push(&mut self, document: u32) {
        let next = document.checked_add(1);
        match (&mut *self, next) {
            (Self::Run(run), Some(next)) if Range::is_empty(run) => *run = document..next,
            (Self::Run(run), Some(next)) if run.end == document => run.end = next,
            (Self::Run(run), _) => {
                let mut list = Vec::with_capacity(run.len().saturating_add(1));
                list.extend(run.clone());
                list.push(document);
                *self = Self::List(list);
            }
            (Self::List(list), _) => list.push(document),
        }
    }

    fn shrink_to_fit(&mut self) {
        if let Self::List(list) = self {
            list.shrink_to_fit();
        }
    }
}

impl From<Vec<u32>> for VideoDocuments {
    fn from(documents: Vec<u32>) -> Self {
        let mut compact = Self::default();
        for document in documents {
            compact.push(document);
        }
        compact.shrink_to_fit();
        compact
    }
}

pub(super) enum Iter<'a> {
    Run(Range<u32>),
    List(std::slice::Iter<'a, u32>),
}

impl Iterator for Iter<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        match self {
            Self::Run(run) => run.next(),
            Self::List(list) => list.next().copied(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Run(run) => run.size_hint(),
            Self::List(list) => list.size_hint(),
        }
    }
}

impl ExactSizeIterator for Iter<'_> {}

impl Serialize for VideoDocuments {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.len()))?;
        for document in self.iter() {
            sequence.serialize_element(&document)?;
        }
        sequence.end()
    }
}

impl<'de> Deserialize<'de> for VideoDocuments {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DocumentsVisitor;

        impl<'de> Visitor<'de> for DocumentsVisitor {
            type Value = VideoDocuments;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a list of document IDs")
            }

            // Builds the compact form while reading, so a run never
            // materializes as a list, even briefly.
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut documents = VideoDocuments::default();
                while let Some(document) = sequence.next_element::<u32>()? {
                    documents.push(document);
                }
                documents.shrink_to_fit();
                Ok(documents)
            }
        }

        deserializer.deserialize_seq(DocumentsVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::VideoDocuments;

    fn round_trip(documents: &[u32]) -> VideoDocuments {
        let json = serde_json::to_string(documents).expect("serialize");
        let compact: VideoDocuments = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(serde_json::to_string(&compact).expect("serialize"), json);
        assert_eq!(compact.iter().collect::<Vec<_>>(), documents);
        assert_eq!(compact.len(), documents.len());
        assert_eq!(compact.first(), documents.first().copied());
        assert_eq!(compact.last(), documents.last().copied());
        for index in 0..=documents.len() {
            assert_eq!(compact.get(index), documents.get(index).copied());
        }
        assert_eq!(compact, VideoDocuments::from(documents.to_vec()));
        compact
    }

    #[test]
    fn contiguous_ids_are_stored_as_a_run() {
        assert_eq!(round_trip(&[]), VideoDocuments::Run(0..0));
        assert_eq!(round_trip(&[7]), VideoDocuments::Run(7..8));
        assert_eq!(round_trip(&[7, 8, 9]), VideoDocuments::Run(7..10));
        assert_eq!(
            round_trip(&[u32::MAX - 1, u32::MAX]),
            VideoDocuments::List(vec![u32::MAX - 1, u32::MAX])
        );
    }

    #[test]
    fn gaps_and_disorder_keep_the_list() {
        assert_eq!(
            round_trip(&[3, 4, 9, 10, 11]),
            VideoDocuments::List(vec![3, 4, 9, 10, 11])
        );
        assert!(round_trip(&[3, 4, 9]).is_strictly_increasing());
        assert!(!round_trip(&[5, 6, 3]).is_strictly_increasing());
        assert!(!round_trip(&[5, 5]).is_strictly_increasing());
        assert!(round_trip(&[5, 6]).is_strictly_increasing());
    }

    #[test]
    fn runs_and_seeks_match_the_list() {
        for documents in [
            vec![],
            vec![4],
            vec![4, 5, 6, 7],
            vec![1, 2, 5, 6, 7, 9, 12, 13],
        ] {
            let compact = VideoDocuments::from(documents.clone());
            let mut runs = Vec::new();
            compact.extend_runs(&mut runs);
            assert_eq!(runs.into_iter().flatten().collect::<Vec<_>>(), documents);
            for from in 0..=documents.len() {
                for target in 0..16 {
                    let expected =
                        from + documents[from..].partition_point(|document| *document < target);
                    assert_eq!(
                        compact.first_at_or_after(from, target),
                        expected,
                        "{documents:?} from={from} target={target}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_run_is_smaller_than_the_list_it_replaces() {
        assert!(std::mem::size_of::<VideoDocuments>() <= std::mem::size_of::<Vec<u32>>());
    }
}
