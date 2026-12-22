//! Exact moment counts without reading a record per match.
//!
//! Matches of one video that start within `MOMENT_COALESCE_WINDOW_MS` of a
//! moment's first match belong to that moment. The builder rejects start
//! times that go backwards within a video, so the documents a moment can
//! absorb are a run whose length depends only on its first document. One
//! byte per document holds that length, and counting hops from moment to
//! moment over the match bitmap.

use super::broad_fast::DocumentBits;
use super::video_documents::VideoDocuments;
use super::{EngineInner, Error, MOMENT_COALESCE_WINDOW_MS, RawSearchEngine, Result};

/// The run is too long for a byte, or its video's IDs are not contiguous.
const UNPLANNED: u8 = u8::MAX;

/// For each document, how many documents from it on start within the window.
pub(super) struct MomentSpans(Vec<u8>);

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
        let mut starts = Vec::new();
        for video in &inner.videos {
            let VideoDocuments::Run(run) = &video.documents else {
                continue;
            };
            starts.clear();
            for document in run.clone() {
                starts.push(inner.metadata.search_document(document)?.t_start_ms);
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
        Ok(Self(spans))
    }

    fn get(&self, document: u32) -> Option<u32> {
        let span = *self.0.get(usize::try_from(document).ok()?)?;
        (span != UNPLANNED).then(|| u32::from(span))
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
    /// Moments among the documents of one video that are set in `matched`.
    pub(super) fn count_moments(
        &self,
        matched: &DocumentBits,
        documents: &VideoDocuments,
    ) -> Result<usize> {
        if let (VideoDocuments::Run(run), Some(spans)) = (documents, self.inner.moment_spans.get())
        {
            return self.count_run_moments(matched, run.clone(), spans);
        }
        self.count_recorded_moments(documents.iter().filter(|&id| matched.contains(id)))
    }

    fn count_run_moments(
        &self,
        matched: &DocumentBits,
        mut run: std::ops::Range<u32>,
        spans: &MomentSpans,
    ) -> Result<usize> {
        let mut moments = 0_usize;
        while let Some(first) = matched.first_in(run.clone()) {
            let Some(span) = spans.get(first) else {
                let rest = matched.ones_in(first..run.end);
                return Ok(moments.saturating_add(self.count_recorded_moments(rest)?));
            };
            moments = moments.saturating_add(1);
            run.start = first.saturating_add(span);
        }
        Ok(moments)
    }

    fn count_recorded_moments(&self, documents: impl Iterator<Item = u32>) -> Result<usize> {
        let mut counter = MomentCounter::default();
        for document in documents {
            counter.record(self.inner.metadata.search_document(document)?.t_start_ms);
        }
        Ok(counter.clusters)
    }
}
