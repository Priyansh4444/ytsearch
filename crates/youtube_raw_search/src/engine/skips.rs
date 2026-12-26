//! Lazily built seek checkpoints for long positional posting lists.
//!
//! Phrase and proximity verification walks every query token's posting,
//! first-position, and remaining-position streams to reach a sparse set of
//! target documents. For a word such as "the" that decodes millions of
//! postings to verify a few thousand targets. A checkpoint records the three
//! stream offsets after every `SKIP_INTERVAL` postings, so a seek decodes at
//! most one interval. Checkpoints are built on first use of a term/field,
//! with the same validation as a full walk, and bounded by a byte budget.
//! An accelerated generation stores transcript checkpoints in `accelerators.bin`;
//! they are validated against the term's streams and used instead.

use super::*;
use std::sync::{Mutex, OnceLock};

const SKIP_INTERVAL: u32 = 64;
// Shorter lists are cheap to walk; a checkpoint would not pay for itself.
pub(super) const SKIP_MIN_POSTINGS: u32 = 4_096;
const SKIP_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// Where every stream of a list resumes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SkipEntry {
    pub(super) postings: Checkpoint,
    pub(super) remaining_cursor: u32,
}

const _: () = assert!(std::mem::size_of::<SkipEntry>() == 20);

type SkipSlot = Arc<OnceLock<Option<Arc<[SkipEntry]>>>>;

#[derive(Default)]
pub(super) struct SkipDirectory {
    slots: Mutex<HashMap<(u32, IndexedField), SkipSlot>>,
    bytes: std::sync::atomic::AtomicUsize,
}

impl SkipDirectory {
    /// `true` when this term's checkpoints are already resident.
    pub(super) fn is_loaded(&self, term: u32, field: IndexedField) -> bool {
        let Ok(slots) = self.slots.lock() else {
            return false;
        };
        slots
            .get(&(term, field))
            .and_then(|slot| slot.get())
            .and_then(|ready| ready.as_ref())
            .is_some()
    }

    /// Checkpoints for one term/field, built once per generation. `None`
    /// means walk without them: the list is short, the budget is spent, or
    /// the build failed (the walk then reports the same corruption).
    pub(super) fn get_or_build(
        &self,
        term: u32,
        field: IndexedField,
        streams: PositionedStreams<'_>,
        sidecar: Option<&super::accelerators::Accelerators>,
    ) -> Option<Arc<[SkipEntry]>> {
        let sidecar =
            sidecar.filter(|sidecar| field == IndexedField::Text && sidecar.contains(term));
        if sidecar.is_none() && streams.postings.len < SKIP_MIN_POSTINGS {
            return None;
        }
        let slot = {
            let mut slots = self.slots.lock().ok()?;
            Arc::clone(slots.entry((term, field)).or_default())
        };
        slot.get_or_init(|| {
            let estimate = widen(streams.postings.len / SKIP_INTERVAL)
                .saturating_mul(std::mem::size_of::<SkipEntry>());
            let reserved = self
                .bytes
                .fetch_add(estimate, std::sync::atomic::Ordering::Relaxed);
            let release = || {
                self.bytes
                    .fetch_sub(estimate, std::sync::atomic::Ordering::Relaxed);
            };
            if reserved.saturating_add(estimate) > SKIP_BUDGET_BYTES {
                release();
                return None;
            }
            if let Some(sidecar) = sidecar {
                match sidecar.checkpoints(term, streams) {
                    Ok(Some(entries)) => return Some(entries),
                    Ok(None) => {}
                    Err(error) => {
                        release();
                        tracing::warn!(%error, term, "raw accelerator checkpoints rejected");
                        return None;
                    }
                }
            }
            match build_skip_entries(streams, SKIP_INTERVAL) {
                Ok(entries) => Some(entries.into()),
                Err(error) => {
                    release();
                    tracing::warn!(%error, term, "raw posting skip build failed");
                    None
                }
            }
        })
        .clone()
    }
}

#[derive(Clone, Copy)]
pub(super) struct PositionedStreams<'a> {
    pub(super) postings: PostingList<'a>,
    pub(super) remaining_positions: &'a [u8],
}

impl EngineInner {
    pub(super) fn positioned_streams(
        &self,
        entry: TermEntry,
        field: IndexedField,
    ) -> Result<PositionedStreams<'_>> {
        Ok(PositionedStreams {
            postings: self.postings(entry, field)?,
            remaining_positions: self.full_positions.range(entry.term, field)?,
        })
    }
}

/// Partition point from `start`, doubling the probe distance. `start` must
/// itself satisfy `pred`, or be zero; a later false probe ends the gallop.
pub(super) fn gallop_partition_point<T>(
    entries: &[T],
    start: usize,
    pred: impl Fn(&T) -> bool,
) -> usize {
    let mut low = start.min(entries.len());
    let mut step = 1_usize;
    while let Some(probe) = low.checked_add(step).and_then(|end| end.checked_sub(1)) {
        let Some(entry) = entries.get(probe) else {
            break;
        };
        if !pred(entry) {
            break;
        }
        low = low.saturating_add(step);
        step = step.saturating_mul(2);
    }
    let high = low.saturating_add(step).min(entries.len());
    entries.get(low..high).map_or(entries.len(), |window| {
        low.saturating_add(window.partition_point(pred))
    })
}

/// Decodes a complete list with `PositionedPostingCursor`'s validation and
/// records its state every `interval` postings.
pub(super) fn build_skip_entries(
    streams: PositionedStreams<'_>,
    interval: u32,
) -> Result<Vec<SkipEntry>> {
    let mut cursor = PositionedPostingCursor::new(streams, None);
    let mut entries = Vec::with_capacity(widen(
        streams
            .postings
            .len
            .checked_div(interval)
            .unwrap_or_default(),
    ));
    let mut scratch = Vec::new();
    let mut target = 0;
    loop {
        let decoded = cursor.postings.decoded();
        if decoded > 0 && decoded.is_multiple_of(interval) {
            entries.push(cursor.skip_entry()?);
        }
        let Some(id) = cursor.next_at_least(target, &mut scratch)? else {
            return Ok(entries);
        };
        target = id
            .checked_add(1)
            .ok_or_else(|| Error::Corrupt("posting identifier overflows u32".to_string()))?;
    }
}
