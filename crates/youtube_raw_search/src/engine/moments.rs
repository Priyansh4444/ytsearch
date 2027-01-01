//! Exact moment counts without reading a record per match.
//!
//! Matches of one video that start within `MOMENT_COALESCE_WINDOW_MS` of a
//! moment's first match belong to that moment. The builder rejects start
//! times that go backwards within a video, so the documents a moment can
//! absorb are a run whose length depends only on its first document. One
//! byte per document holds that length, and counting hops from moment to
//! moment over the match bitmap. The count is written in Blood (`blood/moments`).

use super::broad_fast::DocumentBits;
use super::video_documents::VideoDocuments;
use super::{EngineInner, Error, MOMENT_COALESCE_WINDOW_MS, RawSearchEngine, Result, VideoMeta};

/// The run is too long for a byte, or its video's IDs are not contiguous.
const UNPLANNED: u8 = u8::MAX;

/// What Blood leaves for a video it cannot count from the spans.
const UNCOUNTED: u32 = u32::MAX;
/// Stands for a video whose IDs are not contiguous: it ends before it starts.
const NOT_A_RUN: [u32; 2] = [1, 0];

pub(super) struct MomentSpans {
    /// For each document, how many documents from it on start within the window.
    spans: Vec<u8>,
    /// For each video, its first document and the one after its last.
    runs: Vec<[u32; 2]>,
}

unsafe extern "C" {
    fn ytsearch_moments_count(
        matched: *const u8,
        matched_bytes: usize,
        text: *const u8,
        text_bytes: usize,
        spans: *const u8,
        documents: usize,
        runs: *const u32,
        run_numbers: usize,
        moments: *mut u32,
        videos: usize,
    ) -> bool;
}

impl MomentSpans {
    /// Plans the spans and sets them for later counts, which read start
    /// times from the metadata table until then.
    pub(super) fn plan_now(inner: &EngineInner) {
        match Self::plan(inner) {
            Ok(spans) => {
                let _ = inner.moment_spans.set(spans);
            }
            // Counts report the same corruption on the query path.
            Err(error) => tracing::warn!(%error, "raw moment span planning failed"),
        }
    }

    fn plan(inner: &EngineInner) -> Result<Self> {
        let documents = usize::try_from(inner.manifest.documents)
            .map_err(|_| Error::Corrupt("document count overflows".to_string()))?;
        let mut spans = vec![UNPLANNED; documents];
        let mut runs = Vec::with_capacity(inner.videos.len());
        let mut starts = Vec::new();
        for video in &inner.videos {
            let VideoDocuments::Run(run) = &video.documents else {
                runs.push(NOT_A_RUN);
                continue;
            };
            runs.push([run.start, run.end]);
            starts.clear();
            for document in run.clone() {
                starts.push(inner.metadata.document(document)?.t_start_ms);
            }
            let mut rest = starts.as_slice();
            let first = usize::try_from(run.start).unwrap_or(usize::MAX);
            for slot in spans.iter_mut().skip(first) {
                let Some((&start, after)) = rest.split_first() else {
                    break;
                };
                let span = rest.partition_point(|&next| within_moment(start, next));
                *slot = u8::try_from(span).unwrap_or(UNPLANNED);
                rest = after;
            }
        }
        Ok(Self { spans, runs })
    }

    /// Writes the visible moments of the videos from `first_video` on, or
    /// `UNCOUNTED`. `None` if the sets, spans and videos do not fit together.
    fn count(
        &self,
        matched: &DocumentBits,
        text: &DocumentBits,
        first_video: usize,
        moments: &mut [u32],
    ) -> Option<()> {
        let (matched, text) = (matched.words(), text.words());
        let words = self.spans.len().div_ceil(64);
        let videos = first_video..first_video.checked_add(moments.len())?;
        let runs = self.runs.get(videos)?.as_flattened();
        if matched.len() != words || text.len() != words {
            return None;
        }
        // SAFETY: every pointer is valid for the length beside it, in the units
        // Blood declares: bytes, except `runs` and `moments`, which are `u32`.
        // `moments` is exclusive. The callee keeps no pointer, checks every
        // index against those lengths, and returns false if it traps.
        let counted = unsafe {
            ytsearch_moments_count(
                matched.as_ptr().cast(),
                size_of_val(matched),
                text.as_ptr().cast(),
                size_of_val(text),
                self.spans.as_ptr(),
                self.spans.len(),
                runs.as_ptr(),
                runs.len(),
                moments.as_mut_ptr(),
                moments.len(),
            )
        };
        counted.then_some(())
    }
}

#[derive(Default)]
pub(super) struct MomentCounter {
    clusters: usize,
    cluster_start_ms: Option<u32>,
    #[cfg(debug_assertions)]
    last_start_ms: Option<u32>,
}

impl MomentCounter {
    pub(super) fn record(&mut self, start_ms: u32) {
        #[cfg(debug_assertions)]
        {
            debug_assert!(self.last_start_ms.is_none_or(|last| last <= start_ms));
            self.last_start_ms = Some(start_ms);
        }
        if self
            .cluster_start_ms
            .is_none_or(|cluster| !within_moment(cluster, start_ms))
        {
            self.clusters = self.clusters.saturating_add(1);
            self.cluster_start_ms = Some(start_ms);
        }
    }

    pub(super) fn visible(&self) -> usize {
        self.clusters.max(1)
    }
}

const fn within_moment(moment_start_ms: u32, start_ms: u32) -> bool {
    start_ms.saturating_sub(moment_start_ms) <= MOMENT_COALESCE_WINDOW_MS
}

impl RawSearchEngine {
    /// Writes how many moments each video from `first_video` on shows: 0 without
    /// a match in `matched`, and 1 if none of its matches is in `text`, the
    /// subset that matches by its words.
    pub(super) fn count_moments(
        &self,
        matched: &DocumentBits,
        text: &DocumentBits,
        first_video: usize,
        moments: &mut [u32],
    ) -> Result<()> {
        match self.inner.moment_spans.get() {
            Some(spans) => spans
                .count(matched, text, first_video, moments)
                .ok_or_else(|| Error::Corrupt("moment spans do not fit the index".to_string()))?,
            None => moments.fill(UNCOUNTED),
        }
        let videos = self.inner.videos.iter().skip(first_video);
        for (moments, video) in moments.iter_mut().zip(videos) {
            if *moments == UNCOUNTED {
                *moments = self.count_recorded_moments(matched, text, video)?;
            }
        }
        Ok(())
    }

    /// `count_moments` of one video, from the start time of every match.
    fn count_recorded_moments(
        &self,
        matched: &DocumentBits,
        text: &DocumentBits,
        video: &VideoMeta,
    ) -> Result<u32> {
        let documents = || video.documents.iter();
        if !documents().any(|document| matched.contains(document)) {
            return Ok(0);
        }
        let mut counter = MomentCounter::default();
        for document in documents().filter(|&document| text.contains(document)) {
            counter.record(self.inner.metadata.document(document)?.t_start_ms);
        }
        Ok(u32::try_from(counter.visible()).unwrap_or(u32::MAX))
    }
}
