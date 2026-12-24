//! Document partitioning for broad grouped scans.
//!
//! The reader serves one backend search at a time, so a broad scan can use
//! every core: one partition per available CPU, up to `MAX_PARTITIONS`.
//! Adding vCPUs therefore shortens broad scans as the corpus grows.
//! Partitions split only where no video's
//! documents straddle the boundary: each video is grouped and moment-counted
//! by exactly one scan, in its original document order, which keeps responses
//! identical to a single scan.

use super::*;
use std::num::NonZeroUsize;

// Below this size thread setup outweighs the saved scan time.
const PARTITIONED_SCAN_MIN_DOCUMENTS: u64 = 1_000_000;
// Seek checkpoints remove each later partition's decode-only prefix, so
// equal document shares balance.
const MAX_PARTITIONS: usize = 8;
// Shorter posting lists are cheap to seek by decoding.
const SEEK_CHECKPOINT_MIN_POSTINGS: u32 = 20_000;

pub(super) struct DocumentPartition {
    /// Ascending starts of every partition after the first.
    pub(super) splits: Vec<u32>,
    /// Per split, keyed by term: where a text cursor resumes.
    pub(super) text_checkpoints: Vec<HashMap<u32, Checkpoint>>,
}

impl DocumentPartition {
    /// Plans the partitions and sets them for later scans. Seek checkpoints
    /// decode every long posting list up to each split, so this runs after
    /// `prefetch_hot_mappings`: on a cold volume it took 21-39 s.
    pub(super) fn plan_now(inner: &EngineInner) {
        let plan = Self::plan(inner).unwrap_or_else(|error| {
            // Scans validate the same posting streams and report corruption
            // on the query path.
            tracing::warn!(%error, "raw document partition planning failed");
            None
        });
        let _ = inner.partition.set(plan);
        moments::MomentSpans::plan_now(inner);
    }

    pub(super) fn parts() -> usize {
        std::thread::available_parallelism()
            .map_or(1, NonZeroUsize::get)
            .min(MAX_PARTITIONS)
    }

    fn worthwhile(documents: u32) -> bool {
        Self::parts() >= 2 && u64::from(documents) >= PARTITIONED_SCAN_MIN_DOCUMENTS
    }

    fn plan(inner: &EngineInner) -> Result<Option<Self>> {
        let documents = inner.manifest.documents;
        if !Self::worthwhile(documents) {
            return Ok(None);
        }
        let parts = Self::parts() as u64;
        let boundaries = video_disjoint_boundaries(&inner.videos);
        let mut splits = Vec::with_capacity(parts as usize - 1);
        for part in 1..parts {
            let target = u32::try_from(u64::from(documents) * part / parts)
                .map_err(|_| Error::Corrupt("partition target overflows".to_string()))?;
            if let Some(split) = nearest_boundary(&boundaries, documents, target)
                && splits.last().is_none_or(|last| *last < split)
            {
                splits.push(split);
            }
        }
        if splits.is_empty() {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let text_checkpoints = text_seek_checkpoints(inner, &splits, SEEK_CHECKPOINT_MIN_POSTINGS)?;
        tracing::info!(
            ?splits,
            checkpoints = text_checkpoints.first().map_or(0, HashMap::len),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "planned raw document partition"
        );
        Ok(Some(Self {
            splits,
            text_checkpoints,
        }))
    }
}

/// Document IDs `b` such that every video's documents lie entirely below `b`
/// or entirely at or above it. Most videos own one contiguous run, but source
/// order can interleave a few, so boundaries inside those spans are excluded.
pub(super) fn video_disjoint_boundaries(videos: &[VideoMeta]) -> Vec<u32> {
    let mut spans = videos
        .iter()
        .filter_map(|video| Some((video.documents.first()?, video.documents.last()?)))
        .collect::<Vec<_>>();
    spans.sort_unstable();
    let mut boundaries = Vec::new();
    let mut covered_through: Option<u32> = None;
    for (first, last) in spans {
        if covered_through.is_some_and(|end| first > end) {
            boundaries.push(first);
        }
        covered_through = Some(covered_through.map_or(last, |end| end.max(last)));
    }
    boundaries
}

fn nearest_boundary(boundaries: &[u32], documents: u32, target: u32) -> Option<u32> {
    let index = boundaries.partition_point(|boundary| *boundary < target);
    [index.checked_sub(1), Some(index)]
        .into_iter()
        .flatten()
        .filter_map(|index| boundaries.get(index).copied())
        .filter(|boundary| (1..documents).contains(boundary))
        .min_by_key(|boundary| boundary.abs_diff(target))
}

/// Where a cursor over each long text posting list stands before the first
/// posting at or after each of the ascending `splits`.
pub(super) fn text_seek_checkpoints(
    inner: &EngineInner,
    splits: &[u32],
    min_postings: u32,
) -> Result<Vec<HashMap<u32, Checkpoint>>> {
    let mut checkpoints = vec![HashMap::new(); splits.len()];
    for index in 0..inner.lexicon.count {
        let (_, entry) = inner.lexicon.entry_at(index)?;
        if entry.text_frequency < min_postings {
            continue;
        }
        let mut postings = inner.postings(entry, IndexedField::Text)?.cursor();
        for (split, checkpoints) in splits.iter().zip(&mut checkpoints) {
            checkpoints.insert(entry.term, postings.checkpoint_before(*split)?);
        }
    }
    Ok(checkpoints)
}

pub(super) fn merge_disjoint_groups(
    groups: &mut [Option<VideoMatches>],
    partition: Vec<Option<VideoMatches>>,
) -> Result<()> {
    if groups.len() != partition.len() {
        return Err(Error::Corrupt(
            "partitioned group slots do not match".to_string(),
        ));
    }
    for (slot, group) in groups.iter_mut().zip(partition) {
        let Some(group) = group else {
            continue;
        };
        if slot.replace(group).is_some() {
            return Err(Error::Corrupt(
                "a video's documents span two search partitions".to_string(),
            ));
        }
    }
    Ok(())
}

/// Runs `work` on every item at once, the first on this thread, and returns
/// the results in item order.
pub(super) fn in_parallel<I, T, F>(items: Vec<I>, work: F) -> Result<Vec<T>>
where
    I: Send,
    T: Send,
    F: Fn(I) -> Result<T> + Sync,
{
    let work = &work;
    std::thread::scope(|scope| {
        let mut items = items.into_iter();
        let first = items.next();
        let spawned = items
            .map(|item| scope.spawn(move || work(item)))
            .collect::<Vec<_>>();
        let first = first.map(work);
        first
            .into_iter()
            .chain(spawned.into_iter().map(|handle| {
                handle
                    .join()
                    .map_err(|_| Error::Corrupt("parallel search panicked".to_string()))?
            }))
            .collect()
    })
}

impl RawSearchEngine {
    /// Runs `scan` over the planned partitions, in parallel, and returns the
    /// results in document order. Without a plan, `scan` covers every document.
    pub(super) fn scan_document_partitions<T, F>(&self, scan: F) -> Result<Vec<T>>
    where
        T: Send,
        F: Fn(std::ops::Range<u32>) -> Result<T> + Sync,
    {
        let documents = self.inner.manifest.documents;
        let Some(partition) = self.inner.partition.get().and_then(Option::as_ref) else {
            return Ok(vec![scan(0..documents)?]);
        };
        let starts = std::iter::once(0).chain(partition.splits.iter().copied());
        let ends = partition
            .splits
            .iter()
            .copied()
            .chain(std::iter::once(documents));
        let ranges = starts
            .zip(ends)
            .map(|(start, end)| start..end)
            .collect::<Vec<_>>();
        in_parallel(ranges, scan)
    }

    /// Checkpoints that let a scan starting at `start` skip decoding.
    pub(super) fn text_checkpoints_at(&self, start: u32) -> Option<&HashMap<u32, Checkpoint>> {
        self.inner
            .partition
            .get()
            .and_then(Option::as_ref)
            .and_then(|partition| {
                let index = partition.splits.binary_search(&start).ok()?;
                partition.text_checkpoints.get(index)
            })
    }
}
