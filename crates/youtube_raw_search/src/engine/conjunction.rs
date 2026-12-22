use super::*;

const ALWAYS_DOCUMENT_VALIDATE_TARGETS: usize = 128;
/// Postings in one schema-9 accelerator block. Seeking decodes at most one
/// block per target, so denser targets stay on the sequential scan.
const CHECKPOINT_SEEK_INTERVAL: u32 = 128;

#[cfg(test)]
pub(super) static TARGETED_TEXT_CHECKPOINT_QUERIES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
// Above the established direct boundary, decompress/tokenize a bounded target
// set only when it replaces a substantially larger posting scan. This protects
// sparse conjunctions while avoiding multi-million-entry scans for common
// terms after rare terms have already narrowed the candidate set.
const MAX_ADAPTIVE_DOCUMENT_VALIDATE_TARGETS: usize = 512;
const MIN_POSTING_TO_TARGET_RATIO: u64 = 512;
pub(super) const STREAMING_CONJUNCTION_MIN_DOCUMENTS: u64 = 100_000;
const _: () = assert!(MAX_FUZZY_TERMS_PER_DISTANCE * 2 < u64::BITS as usize);

pub(super) fn is_broad_plan_set(plans: &[TermPlan]) -> bool {
    plans.len() >= 2
        && plans
            .iter()
            .all(|plan| plan.estimated_documents >= STREAMING_CONJUNCTION_MIN_DOCUMENTS)
}

pub(super) struct TermAlternative {
    pub(super) term: String,
    pub(super) entry: TermEntry,
    pub(super) fields: QueryFields,
    pub(super) score_multiplier: f32,
}

pub(super) struct TermPlan {
    pub(super) alternatives: Vec<TermAlternative>,
    pub(super) estimated_documents: u64,
}

impl TermPlan {
    /// The exact-match bits any alternative of this plan can set.
    pub(super) fn exact_mask(&self) -> u8 {
        self.alternatives
            .iter()
            .fold(0, |mask, alternative| mask | alternative.fields.exact_mask)
    }
}

struct TextAlternativeCursor<'a> {
    engine: &'a RawSearchEngine,
    alternative: &'a TermAlternative,
    postings: &'a [u8],
    positions: Option<&'a [u8]>,
    posting_cursor: usize,
    position_cursor: usize,
    previous_document: u32,
    decoded: u32,
    current: Option<(u32, u32, u32)>,
    idf: f32,
    // Seek checkpoints, attached only for pruned schema-9 scans.
    skips: Option<Arc<[skips::SkipEntry]>>,
    // Every skip entry before this index precedes the last seek target.
    skip_floor: usize,
}

struct TitleVideoCursor<'a> {
    documents: &'a video_documents::VideoDocuments,
    document_index: usize,
    score: f32,
    exact_mask: u8,
}

struct TitlePlanCursor<'a> {
    videos: Vec<TitleVideoCursor<'a>>,
    pending: std::collections::BinaryHeap<std::cmp::Reverse<(u32, usize)>>,
}

pub(super) struct StreamingTermPlan<'a> {
    text: Vec<TextAlternativeCursor<'a>>,
    title: TitlePlanCursor<'a>,
    current_document: Option<u32>,
    active_text: u64,
}

#[derive(Clone, Copy, Default)]
struct TargetContribution {
    score: f32,
    exact_mask: u8,
    matched: bool,
    matches_text: bool,
}

impl RawSearchEngine {
    pub(super) fn exact_terms_are_broad(&self, terms: &[String]) -> Result<bool> {
        for term in terms {
            let Some(entry) = self.inner.lexicon.lookup(term)? else {
                return Ok(false);
            };
            if self.estimated_entry_documents(entry) < STREAMING_CONJUNCTION_MIN_DOCUMENTS {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn exact_prefix_conjunction(
        &self,
        terms: &[String],
        fields: QueryFields,
        prefix_last: bool,
        filter: Option<(&str, &str)>,
        block_cache: &mut BlockCache,
    ) -> Result<(Vec<DocMatch>, HighlightGroups)> {
        self.fuzzy_prefix_conjunction(terms, fields, prefix_last, 0, filter, block_cache)
    }

    pub(super) fn fuzzy_prefix_conjunction(
        &self,
        terms: &[String],
        fields: QueryFields,
        prefix_last: bool,
        maximum_distance: u8,
        filter: Option<(&str, &str)>,
        block_cache: &mut BlockCache,
    ) -> Result<(Vec<DocMatch>, HighlightGroups)> {
        let (mut plans, highlights) =
            self.conjunction_plans(terms, fields, prefix_last, maximum_distance)?;
        plans.sort_unstable_by_key(|plan| plan.estimated_documents);
        if is_broad_plan_set(&plans) {
            let mut matches = self.stream_plan_conjunction(&plans)?;
            self.retain_video_filter(&mut matches, filter)?;
            return Ok((matches, highlights));
        }
        let mut plans = plans.into_iter();
        let Some(first) = plans.next() else {
            return Ok((Vec::new(), highlights));
        };
        let mut matches = self.matches_for_plan(&first, None, block_cache)?;
        self.retain_video_filter(&mut matches, filter)?;
        let remaining = plans.collect::<Vec<_>>();
        for (index, plan) in remaining.iter().enumerate() {
            if prefer_document_validation(matches.len(), &remaining[index..]) {
                matches =
                    self.matches_for_plans_documents(&remaining[index..], &matches, block_cache)?;
                break;
            }
            let plan_matches = self.matches_for_plan(plan, Some(&matches), block_cache)?;
            matches = intersect_sorted(matches, plan_matches);
            if matches.is_empty() {
                break;
            }
        }
        Ok((matches, highlights))
    }

    pub(super) fn conjunction_plans(
        &self,
        terms: &[String],
        fields: QueryFields,
        prefix_last: bool,
        maximum_distance: u8,
    ) -> Result<(Vec<TermPlan>, HighlightGroups)> {
        let mut plans = Vec::with_capacity(terms.len());
        let mut highlights = terms
            .iter()
            .map(|term| vec![term.clone()])
            .collect::<HighlightGroups>();
        let last_index = terms.len().saturating_sub(1);

        for (index, term) in terms.iter().enumerate() {
            let exact_mask = term_exact_mask(index);
            let mut alternatives = Vec::with_capacity(if index == last_index { 5 } else { 1 });
            if let Some(entry) = self.inner.lexicon.lookup(term)? {
                alternatives.push(TermAlternative {
                    term: term.clone(),
                    entry,
                    fields: QueryFields {
                        exact_mask,
                        ..fields
                    },
                    score_multiplier: 1.0,
                });
            }

            let term_typo_distance = bounded_typo_distance(term);
            if (maximum_distance > 0 && term_typo_distance > 0)
                || (prefix_last && index == last_index)
            {
                for candidate in self.inner.fuzzy.candidates(
                    term,
                    maximum_distance.min(term_typo_distance),
                    MAX_FUZZY_TERMS_PER_DISTANCE,
                    prefix_last && index == last_index,
                    fields.text,
                    fields.title,
                )? {
                    let prefix_candidate =
                        candidate.distance == 0 && prefix_last && index == last_index;
                    let typo_candidate = candidate.distance > 0
                        && candidate.distance <= maximum_distance
                        && candidate.distance <= bounded_typo_distance(term);
                    if candidate.exact || (!prefix_candidate && !typo_candidate) {
                        continue;
                    }
                    let (candidate_term, entry) =
                        self.inner.lexicon.entry_at(candidate.term as usize)?;
                    alternatives.push(TermAlternative {
                        term: candidate_term.to_string(),
                        entry,
                        fields: QueryFields {
                            prioritize_position: false,
                            exact_mask: 0,
                            ..fields
                        },
                        score_multiplier: match candidate.distance {
                            0 => 0.9,
                            1 => 0.65,
                            _ => 0.4,
                        },
                    });
                    highlights[index].push(candidate_term.to_string());
                }
            }

            if alternatives.is_empty() {
                return Ok((Vec::new(), highlights));
            }
            let estimated_documents = alternatives
                .iter()
                .map(|alternative| {
                    self.estimated_entry_documents_for_fields(alternative.entry, alternative.fields)
                })
                .sum();
            plans.push(TermPlan {
                alternatives,
                estimated_documents,
            });
        }

        Ok((plans, highlights))
    }

    /// The IDF every cursor of `entry` scores with.
    pub(super) fn alternative_idf(&self, entry: TermEntry) -> f32 {
        let effective_frequency = self
            .estimated_entry_documents(entry)
            .min(u64::from(self.inner.manifest.documents));
        inverse_document_frequency(
            self.inner.manifest.documents,
            u32::try_from(effective_frequency)
                .unwrap_or(u32::MAX)
                .max(1),
        )
    }

    /// The title contribution of each video (with documents) whose title
    /// matches `alternative`, in title-posting order.
    pub(super) fn title_video_scores(
        &self,
        alternative: &TermAlternative,
    ) -> Result<Vec<(u32, f32)>> {
        let mut scores = Vec::new();
        let idf = self.alternative_idf(alternative.entry);
        let prioritize = alternative.fields.prioritize_position;
        self.visit_title_postings(alternative.entry, prioritize, |posting| {
            if !self.inner.videos[posting.video as usize]
                .documents
                .is_empty()
            {
                let score = posting.score(idf, prioritize) * alternative.score_multiplier;
                scores.push((posting.video, score));
            }
            Ok(())
        })?;
        Ok(scores)
    }

    /// Streams for `plans` whose text cursors seek through posting
    /// checkpoints, for scans that visit a sparse set of document ranges in
    /// ascending order.
    pub(super) fn seeking_streams<'a>(
        &'a self,
        plans: &'a [TermPlan],
    ) -> Result<Vec<StreamingTermPlan<'a>>> {
        let mut streams = Vec::with_capacity(plans.len());
        for plan in plans {
            let mut stream = StreamingTermPlan::new(self, plan)?;
            for cursor in &mut stream.text {
                let entry = cursor.alternative.entry;
                let positioned = skips::PositionedStreams {
                    postings: cursor.postings,
                    first_positions: self.inner.positions.range(entry.term, IndexedField::Text)?,
                    remaining_positions: self
                        .inner
                        .full_positions
                        .range(entry.term, IndexedField::Text)?,
                    expected: entry.text_frequency,
                };
                cursor.skips = self.inner.skips.get_or_build(
                    entry.term,
                    IndexedField::Text,
                    positioned,
                    self.inner.accelerators.as_ref(),
                );
            }
            streams.push(stream);
        }
        Ok(streams)
    }

    /// Visits the matches of `plans` (one plan or a conjunction) in
    /// `documents`, which must start at or after every earlier range visited
    /// with the same streams. Candidates equal those of the full scans.
    pub(super) fn visit_seeking_range<F>(
        &self,
        streams: &mut [StreamingTermPlan<'_>],
        documents: std::ops::Range<u32>,
        mut visit: F,
    ) -> Result<()>
    where
        F: FnMut(DocMatch, SearchDocumentRecord) -> Result<()>,
    {
        for stream in streams.iter_mut() {
            stream.seek(documents.start)?;
        }
        while let Some(target) =
            next_common_document(streams, documents.end, |stream, target| stream.seek(target))?
        {
            let record = self.inner.metadata.search_document(target)?;
            let length_norm = self.document_length_norm(record.tokens);
            visit(take_conjunction(streams, target, length_norm)?, record)?;
        }
        Ok(())
    }

    fn document_length_norm(&self, document_tokens: u32) -> f32 {
        bm25_length_norm(document_tokens, self.inner.manifest.average_document_tokens)
    }

    pub(super) fn stream_plan_conjunction(&self, plans: &[TermPlan]) -> Result<Vec<DocMatch>> {
        let mut matches = Vec::new();
        self.visit_plan_conjunction(plans, |candidate, _| {
            matches.push(candidate);
            Ok(())
        })?;
        Ok(matches)
    }

    #[cfg(test)]
    pub(super) fn visit_term_plan<F>(&self, plan: &TermPlan, visit: F) -> Result<()>
    where
        F: FnMut(DocMatch, SearchDocumentRecord) -> Result<()>,
    {
        self.visit_term_plan_range(plan, 0..self.inner.manifest.documents, visit)
    }

    /// Visits matches with document IDs in `documents`. Only a range that
    /// reaches the final document validates the complete posting lists; that
    /// range decodes every earlier posting while seeking to its start.
    pub(super) fn visit_term_plan_range<F>(
        &self,
        plan: &TermPlan,
        documents: std::ops::Range<u32>,
        visit: F,
    ) -> Result<()>
    where
        F: FnMut(DocMatch, SearchDocumentRecord) -> Result<()>,
    {
        let checkpoints = self.text_checkpoints_at(documents.start);
        self.visit_term_plan_from(plan, documents, checkpoints, visit)
    }

    pub(super) fn visit_term_plan_from<F>(
        &self,
        plan: &TermPlan,
        documents: std::ops::Range<u32>,
        checkpoints: Option<&HashMap<u32, partition::TextSeekCheckpoint>>,
        mut visit: F,
    ) -> Result<()>
    where
        F: FnMut(DocMatch, SearchDocumentRecord) -> Result<()>,
    {
        let mut stream = StreamingTermPlan::new(self, plan)?;
        if let Some(checkpoints) = checkpoints {
            stream.restore_checkpoints(checkpoints);
        }
        stream.advance_to(documents.start)?;
        while let Some(document) = stream.current_document() {
            if document >= documents.end {
                break;
            }
            let record = self.inner.metadata.search_document(document)?;
            let length_norm = self.document_length_norm(record.tokens);
            let candidate = stream.take_current(length_norm)?;
            visit(candidate, record)?;
        }
        if documents.end >= self.inner.manifest.documents {
            stream.finish()?;
        }
        Ok(())
    }

    pub(super) fn visit_plan_conjunction<F>(&self, plans: &[TermPlan], visit: F) -> Result<()>
    where
        F: FnMut(DocMatch, SearchDocumentRecord) -> Result<()>,
    {
        self.visit_plan_conjunction_range(plans, 0..self.inner.manifest.documents, visit)
    }

    /// Range-bounded conjunction with the same validation rule as
    /// `visit_term_plan_range`.
    pub(super) fn visit_plan_conjunction_range<F>(
        &self,
        plans: &[TermPlan],
        documents: std::ops::Range<u32>,
        visit: F,
    ) -> Result<()>
    where
        F: FnMut(DocMatch, SearchDocumentRecord) -> Result<()>,
    {
        let checkpoints = self.text_checkpoints_at(documents.start);
        self.visit_plan_conjunction_from(plans, documents, checkpoints, visit)
    }

    pub(super) fn visit_plan_conjunction_from<F>(
        &self,
        plans: &[TermPlan],
        documents: std::ops::Range<u32>,
        checkpoints: Option<&HashMap<u32, partition::TextSeekCheckpoint>>,
        mut visit: F,
    ) -> Result<()>
    where
        F: FnMut(DocMatch, SearchDocumentRecord) -> Result<()>,
    {
        if plans.len() < 2 {
            return Err(Error::Corrupt(
                "streaming conjunction requires at least two plans".to_string(),
            ));
        }
        let mut streams = plans
            .iter()
            .map(|plan| StreamingTermPlan::new(self, plan))
            .collect::<Result<Vec<_>>>()?;
        for stream in &mut streams {
            if let Some(checkpoints) = checkpoints {
                stream.restore_checkpoints(checkpoints);
            }
            stream.advance_to(documents.start)?;
        }
        while let Some(target) =
            next_common_document(&mut streams, documents.end, |stream, target| {
                stream.advance_to(target)
            })?
        {
            let record = self.inner.metadata.search_document(target)?;
            let length_norm = self.document_length_norm(record.tokens);
            visit(take_conjunction(&mut streams, target, length_norm)?, record)?;
        }

        if documents.end >= self.inner.manifest.documents {
            for stream in &mut streams {
                stream.finish()?;
            }
        }
        Ok(())
    }

    fn retain_video_filter(
        &self,
        matches: &mut Vec<DocMatch>,
        filter: Option<(&str, &str)>,
    ) -> Result<()> {
        let Some(filter) = filter else {
            return Ok(());
        };
        let mut retained = Vec::with_capacity(matches.len());
        for candidate in matches.drain(..) {
            let (_, video) = self.document_video(candidate.document())?;
            if video_matches_filter(video, Some(filter)) {
                retained.push(candidate);
            }
        }
        *matches = retained;
        Ok(())
    }

    pub(super) fn matches_for_plan(
        &self,
        plan: &TermPlan,
        targets: Option<&[DocMatch]>,
        block_cache: &mut BlockCache,
    ) -> Result<Vec<DocMatch>> {
        if let Some(targets) = targets
            && targets.len() <= ALWAYS_DOCUMENT_VALIDATE_TARGETS
        {
            return self.matches_for_plan_documents(plan, targets, block_cache);
        }
        let mut alternatives = Vec::with_capacity(plan.alternatives.len());
        for alternative in &plan.alternatives {
            let mut matches = if let Some(targets) = targets {
                self.matches_for_entry_targets(alternative.entry, alternative.fields, targets)?
            } else {
                self.matches_for_entry(alternative.entry, alternative.fields)?
            };
            for candidate in &mut matches {
                candidate.score *= alternative.score_multiplier;
            }
            alternatives.push(matches);
        }
        Ok(union_all(alternatives))
    }

    fn matches_for_plan_documents(
        &self,
        plan: &TermPlan,
        targets: &[DocMatch],
        block_cache: &mut BlockCache,
    ) -> Result<Vec<DocMatch>> {
        let mut matches = Vec::with_capacity(targets.len());
        let mut counts = TermCounts::new(std::slice::from_ref(plan));
        for target in targets {
            let document = target.document();
            let (record, video) = self.document_video(document)?;
            let text = self.document_text(document, block_cache)?;
            counts.count(text.as_deref().unwrap_or_default(), &video.title);
            let contribution = self.plan_document_contribution(plan, record, &counts);
            if contribution.matched {
                matches.push(DocMatch::with_exact_mask(
                    document,
                    contribution.score,
                    contribution.matches_text,
                    contribution.exact_mask,
                ));
            }
        }
        Ok(matches)
    }

    fn matches_for_plans_documents(
        &self,
        plans: &[TermPlan],
        targets: &[DocMatch],
        block_cache: &mut BlockCache,
    ) -> Result<Vec<DocMatch>> {
        let mut matches = Vec::with_capacity(targets.len());
        let mut counts = TermCounts::new(plans);
        'documents: for target in targets {
            let document = target.document();
            let (record, video) = self.document_video(document)?;
            let text = self.document_text(document, block_cache)?;
            counts.count(text.as_deref().unwrap_or_default(), &video.title);
            let mut combined = *target;

            for plan in plans {
                let contribution = self.plan_document_contribution(plan, record, &counts);
                if !contribution.matched {
                    continue 'documents;
                }
                combined.score += contribution.score;
                combined.set_matches_text(combined.matches_text() || contribution.matches_text);
                combined.set_exact_mask(combined.exact_mask() | contribution.exact_mask);
                combined.set_all_retained_exact(
                    combined.all_retained_exact() && contribution.exact_mask != 0,
                );
            }
            matches.push(combined);
        }
        Ok(matches)
    }

    fn plan_document_contribution(
        &self,
        plan: &TermPlan,
        record: DocumentRecord,
        counts: &TermCounts<'_>,
    ) -> TargetContribution {
        let mut contribution = TargetContribution::default();
        for alternative in &plan.alternatives {
            let idf = self.estimated_entry_idf(alternative.entry);
            if alternative.fields.text
                && let Some((frequency, first_position)) = counts.text(&alternative.term)
            {
                contribution.score += bm25(
                    frequency,
                    record.tokens,
                    self.inner.manifest.average_document_tokens,
                ) * idf
                    * TEXT_QUERY_WEIGHT
                    * token_position_multiplier(
                        first_position,
                        alternative.fields.prioritize_position,
                    )
                    * alternative.score_multiplier;
                contribution.exact_mask |= alternative.fields.exact_mask;
                contribution.matched = true;
                contribution.matches_text = true;
            }
            if alternative.fields.title
                && let Some((frequency, first_position)) = counts.title(&alternative.term)
            {
                contribution.score += idf
                    * TITLE_QUERY_WEIGHT
                    * (1.0 + (frequency as f32).ln())
                    * token_position_multiplier(
                        first_position,
                        alternative.fields.prioritize_position,
                    )
                    * alternative.score_multiplier;
                contribution.exact_mask |= alternative.fields.exact_mask;
                contribution.matched = true;
            }
        }
        contribution
    }

    pub(super) fn estimated_entry_documents(&self, entry: TermEntry) -> u64 {
        self.estimated_entry_documents_for_fields(
            entry,
            QueryFields {
                text: true,
                title: true,
                prioritize_position: false,
                exact_mask: 0,
            },
        )
    }

    fn estimated_entry_idf(&self, entry: TermEntry) -> f32 {
        let effective_frequency = self
            .estimated_entry_documents(entry)
            .min(u64::from(self.inner.manifest.documents));
        inverse_document_frequency(
            self.inner.manifest.documents,
            u32::try_from(effective_frequency)
                .unwrap_or(u32::MAX)
                .max(1),
        )
    }

    fn estimated_entry_documents_for_fields(&self, entry: TermEntry, fields: QueryFields) -> u64 {
        let average_documents_per_video = self.average_documents_per_video();
        let text_documents = fields.text.then_some(u64::from(entry.text_frequency));
        let title_documents = fields.title.then_some(u64::from(
            entry
                .title_frequency
                .saturating_mul(average_documents_per_video),
        ));
        text_documents
            .unwrap_or(0)
            .saturating_add(title_documents.unwrap_or(0))
    }

    pub(super) fn matches_for_entry_targets(
        &self,
        entry: TermEntry,
        fields: QueryFields,
        targets: &[DocMatch],
    ) -> Result<Vec<DocMatch>> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let idf = self.estimated_entry_idf(entry);
        let mut contributions = vec![TargetContribution::default(); targets.len()];
        if fields.text {
            self.decode_targeted_text(entry, fields, targets, idf, &mut contributions)?;
        }
        if fields.title {
            self.decode_targeted_titles(entry, fields, targets, idf, &mut contributions)?;
        }

        Ok(targets
            .iter()
            .zip(contributions)
            .filter_map(|(target, contribution)| {
                if !contribution.matched {
                    return None;
                }
                Some(DocMatch::with_exact_mask(
                    target.document(),
                    contribution.score,
                    contribution.matches_text,
                    contribution.exact_mask,
                ))
            })
            .collect())
    }

    /// Exact conjunction that keeps the same per-document scores as
    /// materializing every posting list. The smallest list is decoded in
    /// full; later terms are probed only at the surviving documents, and
    /// scores are added in the same order as `intersect_all_borrowed`.
    pub(super) fn exact_conjunction(
        &self,
        terms: &[String],
        fields: QueryFields,
    ) -> Result<Vec<DocMatch>> {
        let Some(first) = terms.first() else {
            return Ok(Vec::new());
        };
        if terms.len() == 1 {
            return self.matches_for_term(first, fields_for_term(fields, 0));
        }
        let mut entries = Vec::with_capacity(terms.len());
        for term in terms {
            let Some(entry) = self.inner.lexicon.lookup(term)? else {
                return Ok(Vec::new());
            };
            entries.push(entry);
        }
        let Some(smallest) = self.proven_smallest_term(&entries, fields)? else {
            return Ok(intersect_all_borrowed(
                &self.exact_term_matches(terms, fields)?,
            ));
        };
        let Some(smallest_term) = terms.get(smallest) else {
            return Err(Error::Corrupt(
                "conjunction term bounds are out of range".to_string(),
            ));
        };
        let mut matches =
            self.matches_for_term(smallest_term, fields_for_term(fields, smallest))?;
        for (index, _) in terms.iter().enumerate() {
            if index == smallest || matches.is_empty() {
                continue;
            }
            let Some(entry) = entries.get(index).copied() else {
                return Err(Error::Corrupt(
                    "conjunction term bounds are out of range".to_string(),
                ));
            };
            let hits =
                self.matches_for_entry_targets(entry, fields_for_term(fields, index), &matches)?;
            matches = intersect_sorted(matches, hits);
        }
        Ok(matches)
    }

    #[cfg(test)]
    pub(super) fn proven_conjunction_term(
        &self,
        terms: &[String],
        fields: QueryFields,
    ) -> Result<Option<usize>> {
        let mut entries = Vec::with_capacity(terms.len());
        for term in terms {
            let Some(entry) = self.inner.lexicon.lookup(term)? else {
                return Ok(None);
            };
            entries.push(entry);
        }
        self.proven_smallest_term(&entries, fields)
    }

    /// Index of the term whose match-list length is the minimum, when the
    /// bounds prove it. `None` means the caller must materialize every list.
    fn proven_smallest_term(
        &self,
        entries: &[TermEntry],
        fields: QueryFields,
    ) -> Result<Option<usize>> {
        if !fields.text {
            let mut bounds = Vec::with_capacity(entries.len());
            for entry in entries {
                let count = self.title_document_count(*entry)?;
                bounds.push(MatchBounds {
                    lower: count,
                    upper: count,
                });
            }
            return Ok(proven_smallest(&bounds));
        }
        let Some(candidate) = rarest_text_term(entries) else {
            return Ok(None);
        };
        let Some(entry) = entries.get(candidate).copied() else {
            return Ok(None);
        };
        let upper = self.term_match_upper(entry, fields)?;
        let proven_by_text = entries.iter().enumerate().all(|(index, other)| {
            if index == candidate {
                return true;
            }
            let text = u64::from(other.text_frequency);
            if index < candidate {
                upper < text
            } else {
                upper <= text
            }
        });
        if proven_by_text {
            return Ok(Some(candidate));
        }
        let mut bounds = Vec::with_capacity(entries.len());
        for entry in entries {
            bounds.push(self.term_match_bounds(*entry, fields)?);
        }
        Ok(proven_smallest(&bounds))
    }

    fn term_match_upper(&self, entry: TermEntry, fields: QueryFields) -> Result<u64> {
        Ok(self.term_match_bounds(entry, fields)?.upper)
    }

    fn term_match_bounds(&self, entry: TermEntry, fields: QueryFields) -> Result<MatchBounds> {
        let text = if fields.text {
            u64::from(entry.text_frequency)
        } else {
            0
        };
        let title = if fields.title {
            self.title_document_count(entry)?
        } else {
            0
        };
        Ok(MatchBounds {
            lower: text.max(title),
            upper: text
                .saturating_add(title)
                .min(u64::from(self.inner.manifest.documents)),
        })
    }

    /// Scores `targets` from resident posting checkpoints. Returns false when
    /// a forward scan is cheaper or checkpoints are not already loaded, so a
    /// cold list is never walked twice.
    fn score_targeted_text_from_checkpoints(
        &self,
        entry: TermEntry,
        fields: QueryFields,
        targets: &[DocMatch],
        idf: f32,
        contributions: &mut [TargetContribution],
    ) -> Result<bool> {
        let Some(skips) = self.resident_text_checkpoints(entry, targets.len())? else {
            return Ok(false);
        };
        let alternative = TermAlternative {
            term: String::new(),
            entry,
            fields,
            score_multiplier: 1.0,
        };
        let mut cursor = TextAlternativeCursor::new(self, &alternative)?;
        cursor.idf = idf;
        cursor.skips = Some(skips);
        #[cfg(test)]
        TARGETED_TEXT_CHECKPOINT_QUERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for (index, target) in targets.iter().enumerate() {
            let document = target.document();
            cursor.seek(document)?;
            let Some((found, _, _)) = cursor.current else {
                break;
            };
            if found != document {
                continue;
            }
            let Some(contribution) = contributions.get_mut(index) else {
                return Err(Error::Corrupt(
                    "targeted text contribution is missing".to_string(),
                ));
            };
            let record = self.inner.metadata.document(document)?;
            let Some(text_match) = cursor.contribution(self.document_length_norm(record.tokens))
            else {
                continue;
            };
            contribution.score = text_match.score;
            contribution.exact_mask = text_match.exact_mask();
            contribution.matched = true;
            contribution.matches_text = true;
        }
        Ok(true)
    }

    /// Checkpoints that can be used without scanning the posting list.
    fn resident_text_checkpoints(
        &self,
        entry: TermEntry,
        target_count: usize,
    ) -> Result<Option<Arc<[skips::SkipEntry]>>> {
        if entry.text_frequency < skips::SKIP_MIN_POSTINGS {
            return Ok(None);
        }
        let targets = u32::try_from(target_count).unwrap_or(u32::MAX);
        // Schema-9 blocks hold 128 postings. Seeking costs more than one
        // sequential pass once the targets are denser than that.
        if targets.saturating_mul(CHECKPOINT_SEEK_INTERVAL) >= entry.text_frequency {
            return Ok(None);
        }
        let resident = self
            .inner
            .accelerators
            .as_ref()
            .is_some_and(|accelerators| accelerators.contains(entry.term))
            || self.inner.skips.is_loaded(entry.term, IndexedField::Text);
        if !resident {
            return Ok(None);
        }
        let postings = self.postings_range(entry.text_offset, entry.text_length)?;
        let first_positions = self.inner.positions.range(entry.term, IndexedField::Text)?;
        let remaining = self
            .inner
            .full_positions
            .range(entry.term, IndexedField::Text)?;
        Ok(self.inner.skips.get_or_build(
            entry.term,
            IndexedField::Text,
            skips::PositionedStreams {
                postings,
                first_positions,
                remaining_positions: remaining,
                expected: entry.text_frequency,
            },
            self.inner.accelerators.as_ref(),
        ))
    }

    fn decode_targeted_text(
        &self,
        entry: TermEntry,
        fields: QueryFields,
        targets: &[DocMatch],
        idf: f32,
        contributions: &mut [TargetContribution],
    ) -> Result<()> {
        if self.score_targeted_text_from_checkpoints(entry, fields, targets, idf, contributions)? {
            return Ok(());
        }
        let bytes = self.postings_range(entry.text_offset, entry.text_length)?;
        let position_bytes = fields
            .prioritize_position
            .then(|| self.inner.positions.range(entry.term, IndexedField::Text))
            .transpose()?;
        let mut cursor = 0_usize;
        let mut position_cursor = 0_usize;
        let mut document = 0_u32;
        let mut postings = 0_u32;
        let mut target_index = 0_usize;
        while cursor < bytes.len() {
            document = document.saturating_add(read_varint(bytes, &mut cursor, bytes.len())?);
            let frequency = read_varint(bytes, &mut cursor, bytes.len())?;
            let first_position = position_bytes
                .map(|positions| read_varint(positions, &mut position_cursor, positions.len()))
                .transpose()?
                .unwrap_or_default();
            postings = postings.saturating_add(1);
            while targets
                .get(target_index)
                .is_some_and(|target| target.document() < document)
            {
                target_index += 1;
            }
            if targets.get(target_index).map(|target| target.document()) != Some(document) {
                continue;
            }
            let record = self.inner.metadata.document(document)?;
            let contribution = &mut contributions[target_index];
            contribution.score += bm25(
                frequency,
                record.tokens,
                self.inner.manifest.average_document_tokens,
            ) * idf
                * TEXT_QUERY_WEIGHT
                * token_position_multiplier(first_position, fields.prioritize_position);
            contribution.exact_mask |= fields.exact_mask;
            contribution.matched = true;
            contribution.matches_text = true;
        }
        if postings != entry.text_frequency
            || position_bytes.is_some_and(|positions| position_cursor != positions.len())
        {
            return Err(Error::Corrupt(
                "text posting/position count does not match lexicon".to_string(),
            ));
        }
        Ok(())
    }

    fn decode_targeted_titles(
        &self,
        entry: TermEntry,
        fields: QueryFields,
        targets: &[DocMatch],
        idf: f32,
        contributions: &mut [TargetContribution],
    ) -> Result<()> {
        self.visit_title_postings(entry, fields.prioritize_position, |posting| {
            let score = posting.score(idf, fields.prioritize_position);
            let contribute = |contribution: &mut TargetContribution| {
                contribution.score += score;
                contribution.exact_mask |= fields.exact_mask;
                contribution.matched = true;
            };
            match &self.video_meta(posting.video)?.documents {
                video_documents::VideoDocuments::Run(run) => {
                    let first = targets.partition_point(|target| target.document() < run.start);
                    targets
                        .iter()
                        .zip(contributions.iter_mut())
                        .skip(first)
                        .take_while(|(target, _)| target.document() < run.end)
                        .for_each(|(_, contribution)| contribute(contribution));
                }
                video_documents::VideoDocuments::List(list) => {
                    for document in list {
                        if let Ok(index) =
                            targets.binary_search_by_key(document, |target| target.document())
                            && let Some(contribution) = contributions.get_mut(index)
                        {
                            contribute(contribution);
                        }
                    }
                }
            }
            Ok(())
        })
    }
}

impl<'a> TextAlternativeCursor<'a> {
    fn current_document(&self) -> Option<u32> {
        self.current.map(|current| current.0)
    }

    fn new(engine: &'a RawSearchEngine, alternative: &'a TermAlternative) -> Result<Self> {
        let entry = alternative.entry;
        Ok(Self {
            engine,
            alternative,
            postings: engine.postings_range(entry.text_offset, entry.text_length)?,
            positions: alternative
                .fields
                .prioritize_position
                .then(|| engine.inner.positions.range(entry.term, IndexedField::Text))
                .transpose()?,
            posting_cursor: 0,
            position_cursor: 0,
            previous_document: 0,
            decoded: 0,
            current: None,
            idf: engine.alternative_idf(entry),
            skips: None,
            skip_floor: 0,
        })
    }

    fn advance_to(&mut self, target: u32) -> Result<()> {
        if self
            .current
            .is_some_and(|(document, _, _)| document >= target)
        {
            return Ok(());
        }
        self.current = None;
        // Decode in locals and store once on exit: updating `self` in the
        // loop kept every cursor in memory, because the loop's error paths
        // call the allocator.
        let postings = self.postings;
        let documents = self.engine.inner.manifest.documents;
        let frequency_limit = self.alternative.entry.text_frequency;
        let mut posting_cursor = self.posting_cursor;
        let mut position_cursor = self.position_cursor;
        let mut previous_document = self.previous_document;
        let mut decoded = self.decoded;
        let mut current = None;
        while posting_cursor < postings.len() {
            let delta = read_varint(postings, &mut posting_cursor, postings.len())?;
            if decoded > 0 && delta == 0 {
                return Err(Error::Corrupt(
                    "posting identifiers must be strictly increasing".to_string(),
                ));
            }
            let document = previous_document
                .checked_add(delta)
                .ok_or_else(|| Error::Corrupt("posting identifier overflows u32".to_string()))?;
            if document >= documents {
                return Err(Error::Corrupt(
                    "text posting document is out of bounds".to_string(),
                ));
            }
            let frequency = read_varint(postings, &mut posting_cursor, postings.len())?;
            let first_position = match self.positions {
                Some(positions) => read_varint(positions, &mut position_cursor, positions.len())?,
                None => 0,
            };
            previous_document = document;
            // Cannot overflow: each decoded posting is a distinct document
            // below `documents`.
            decoded += 1;
            if decoded > frequency_limit {
                return Err(Error::Corrupt(
                    "posting count exceeds the lexicon frequency".to_string(),
                ));
            }
            if document >= target {
                current = Some((document, frequency, first_position));
                break;
            }
        }
        self.posting_cursor = posting_cursor;
        self.position_cursor = position_cursor;
        self.previous_document = previous_document;
        self.decoded = decoded;
        if current.is_some() {
            self.current = current;
            return Ok(());
        }
        self.validate_complete()
    }

    /// Resumes a fresh cursor after the checkpoint's postings. The final
    /// partition still validates the complete count from the restored total.
    fn restore_checkpoint(&mut self, checkpoint: partition::TextSeekCheckpoint) {
        debug_assert_eq!(self.decoded, 0);
        let position_cursor = match (self.positions, checkpoint.position_cursor) {
            (None, _) => 0,
            (Some(_), Some(position_cursor)) => position_cursor,
            (Some(_), None) => return,
        };
        self.posting_cursor = checkpoint.posting_cursor;
        self.position_cursor = position_cursor;
        self.previous_document = checkpoint.previous_document;
        self.decoded = checkpoint.decoded;
        self.current = None;
    }

    /// `advance_to`, first jumping to the last checkpoint before `target`.
    fn seek(&mut self, target: u32) -> Result<()> {
        if self
            .current
            .is_some_and(|(document, _, _)| document >= target)
        {
            return Ok(());
        }
        if let Some(skips) = &self.skips {
            // Seek targets usually ascend, so search forward from the last
            // result instead of across the whole array; each probe of the
            // full binary search was a cache miss. A target behind the floor
            // falls back to the full search.
            let floor = match self.skip_floor.checked_sub(1).map(|index| skips[index]) {
                Some(entry) if entry.previous_id >= target => 0,
                _ => self.skip_floor,
            };
            let index = gallop_partition_point(skips, floor, |entry| entry.previous_id < target);
            self.skip_floor = index;
            if let Some(entry) = index.checked_sub(1).map(|index| skips[index])
                && entry.decoded > self.decoded
                && let (Ok(posting_cursor), Ok(first_cursor)) = (
                    usize::try_from(entry.posting_cursor),
                    usize::try_from(entry.first_cursor),
                )
            {
                self.posting_cursor = posting_cursor;
                if self.positions.is_some() {
                    self.position_cursor = first_cursor;
                }
                self.previous_document = entry.previous_id;
                self.decoded = entry.decoded;
                self.current = None;
            }
        }
        self.advance_to(target)
    }

    fn contribution(&self, length_norm: f32) -> Option<DocMatch> {
        let (document, frequency, first_position) = self.current?;
        let fields = self.alternative.fields;
        let score = bm25_with_length_norm(frequency, length_norm)
            * self.idf
            * TEXT_QUERY_WEIGHT
            * token_position_multiplier(first_position, fields.prioritize_position)
            * self.alternative.score_multiplier;
        Some(DocMatch::with_exact_mask(
            document,
            score,
            true,
            fields.exact_mask,
        ))
    }

    fn consume_current(&mut self) -> Result<()> {
        let Some((document, _, _)) = self.current else {
            return Ok(());
        };
        self.current = None;
        if let Some(next) = document.checked_add(1) {
            self.advance_to(next)
        } else {
            self.validate_complete()
        }
    }

    fn finish(&mut self) -> Result<()> {
        self.current = None;
        while self.posting_cursor < self.postings.len() {
            self.advance_to(self.previous_document.saturating_add(1))?;
            self.current = None;
        }
        self.validate_complete()
    }

    fn validate_complete(&self) -> Result<()> {
        if self.decoded != self.alternative.entry.text_frequency
            || self
                .positions
                .is_some_and(|positions| self.position_cursor != positions.len())
        {
            return Err(Error::Corrupt(
                "text posting/position count does not match lexicon".to_string(),
            ));
        }
        Ok(())
    }
}

impl<'a> StreamingTermPlan<'a> {
    fn new(engine: &'a RawSearchEngine, plan: &'a TermPlan) -> Result<Self> {
        let mut text = Vec::with_capacity(plan.alternatives.len());
        for alternative in &plan.alternatives {
            if alternative.fields.text {
                text.push(TextAlternativeCursor::new(engine, alternative)?);
            }
        }
        Ok(Self {
            text,
            title: TitlePlanCursor::new(engine, plan)?,
            current_document: None,
            active_text: 0,
        })
    }

    fn current_document(&self) -> Option<u32> {
        self.current_document
    }

    fn restore_checkpoints(&mut self, checkpoints: &HashMap<u32, partition::TextSeekCheckpoint>) {
        for cursor in &mut self.text {
            if let Some(checkpoint) = checkpoints.get(&cursor.alternative.entry.term) {
                cursor.restore_checkpoint(*checkpoint);
            }
        }
    }

    fn refresh_current_document(&mut self) {
        let mut current_document = self.title.current_document();
        let mut active_text = 0_u64;
        for (index, cursor) in self.text.iter().enumerate() {
            let Some(document) = cursor.current_document() else {
                continue;
            };
            match current_document {
                Some(current) if document > current => {}
                Some(current) if document == current => active_text |= 1_u64 << index,
                _ => {
                    current_document = Some(document);
                    active_text = 1_u64 << index;
                }
            }
        }
        self.current_document = current_document;
        self.active_text = active_text;
    }

    fn advance_to(&mut self, target: u32) -> Result<()> {
        if self
            .current_document
            .is_some_and(|document| document >= target)
        {
            return Ok(());
        }
        for cursor in &mut self.text {
            cursor.advance_to(target)?;
        }
        self.title.advance_to(target);
        self.refresh_current_document();
        Ok(())
    }

    fn seek(&mut self, target: u32) -> Result<()> {
        if self
            .current_document
            .is_some_and(|document| document >= target)
        {
            return Ok(());
        }
        for cursor in &mut self.text {
            cursor.seek(target)?;
        }
        self.title.advance_to(target);
        self.refresh_current_document();
        Ok(())
    }

    fn take_current(&mut self, length_norm: f32) -> Result<DocMatch> {
        let document = self
            .current_document
            .ok_or_else(|| Error::Corrupt("streaming plan has no current document".to_string()))?;
        let mut combined: Option<DocMatch> = None;
        let mut active_text = self.active_text;
        while active_text != 0 {
            let index = active_text.trailing_zeros() as usize;
            active_text &= active_text - 1;
            let cursor = &mut self.text[index];
            debug_assert_eq!(cursor.current_document(), Some(document));
            if let Some(contribution) = cursor.contribution(length_norm) {
                merge_plan_contribution(&mut combined, contribution);
            }
            cursor.consume_current()?;
        }
        if self.title.current_document() == Some(document) {
            let contribution = self.title.take_current()?;
            merge_plan_contribution(&mut combined, contribution);
        }
        self.refresh_current_document();
        combined.ok_or_else(|| Error::Corrupt("streaming plan contribution is empty".to_string()))
    }

    fn finish(&mut self) -> Result<()> {
        for cursor in &mut self.text {
            cursor.finish()?;
        }
        self.title.finish();
        self.current_document = None;
        self.active_text = 0;
        Ok(())
    }
}

impl TitleVideoCursor<'_> {
    /// Index of the first remaining document at or after `target`.
    fn first_at_or_after(&self, target: u32) -> usize {
        self.documents
            .first_at_or_after(self.document_index, target)
    }
}

impl<'a> TitlePlanCursor<'a> {
    fn new(engine: &'a RawSearchEngine, plan: &'a TermPlan) -> Result<Self> {
        let mut videos = Vec::new();
        for alternative in &plan.alternatives {
            if !alternative.fields.title {
                continue;
            }
            for (video, score) in engine.title_video_scores(alternative)? {
                videos.push(TitleVideoCursor {
                    documents: &engine.inner.videos[video as usize].documents,
                    document_index: 0,
                    score,
                    exact_mask: alternative.fields.exact_mask,
                });
            }
        }
        let pending = videos
            .iter()
            .enumerate()
            .filter_map(|(index, video)| Some(std::cmp::Reverse((video.documents.first()?, index))))
            .collect();
        Ok(Self { videos, pending })
    }

    fn current_document(&self) -> Option<u32> {
        self.pending.peek().map(|entry| entry.0.0)
    }

    // Advance the heap top in place: one video usually stays the minimum for
    // its whole document run, so PeekMut's early-exit sift beats pop + push.
    fn advance_to(&mut self, target: u32) {
        while let Some(mut top) = self.pending.peek_mut() {
            let std::cmp::Reverse((document, index)) = *top;
            if document >= target {
                break;
            }
            let video = &mut self.videos[index];
            video.document_index = video.first_at_or_after(target);
            match video.documents.get(video.document_index) {
                Some(next) => *top = std::cmp::Reverse((next, index)),
                None => {
                    std::collections::binary_heap::PeekMut::pop(top);
                }
            }
        }
    }

    fn take_current(&mut self) -> Result<DocMatch> {
        let document = self
            .current_document()
            .ok_or_else(|| Error::Corrupt("title plan has no current document".to_string()))?;
        let mut combined = None;
        while let Some(mut top) = self.pending.peek_mut() {
            let std::cmp::Reverse((current, index)) = *top;
            if current != document {
                break;
            }
            let video = &mut self.videos[index];
            merge_plan_contribution(
                &mut combined,
                DocMatch::with_exact_mask(document, video.score, false, video.exact_mask),
            );
            video.document_index += 1;
            match video.documents.get(video.document_index) {
                Some(next) => *top = std::cmp::Reverse((next, index)),
                None => {
                    std::collections::binary_heap::PeekMut::pop(top);
                }
            }
        }
        combined.ok_or_else(|| Error::Corrupt("title plan contribution is empty".to_string()))
    }

    fn finish(&mut self) {
        self.pending.clear();
    }
}

/// `entries.partition_point(pred)`, given that `pred` holds for every entry
/// before `start`. Doubles its step from `start`, so the cost is logarithmic
/// in the distance moved rather than in the slice length.
fn gallop_partition_point<T>(entries: &[T], start: usize, pred: impl Fn(&T) -> bool) -> usize {
    let mut low = start;
    let mut step = 1;
    while low + step <= entries.len() && pred(&entries[low + step - 1]) {
        low += step;
        step *= 2;
    }
    let high = (low + step).min(entries.len());
    low + entries[low..high].partition_point(pred)
}

fn merge_plan_contribution(combined: &mut Option<DocMatch>, contribution: DocMatch) {
    let Some(current) = combined else {
        *combined = Some(contribution);
        return;
    };
    current.score += contribution.score;
    current.set_matches_text(current.matches_text() || contribution.matches_text());
    current.set_exact_mask(current.exact_mask() | contribution.exact_mask());
    // Alternatives within one query term are a union: one exact alternative is
    // sufficient to preserve the term's exactness. Conjunction across distinct
    // term plans remains an AND in `combine_plan_matches` below.
    current
        .set_all_retained_exact(current.all_retained_exact() || contribution.all_retained_exact());
}

/// Moves `streams` forward until they share a document below `end` and returns
/// it, or `None` once any stream is exhausted or passes `end`. `step` moves one
/// stream to a target: `seek` uses skip lists, `advance_to` decodes in order.
fn next_common_document(
    streams: &mut [StreamingTermPlan<'_>],
    end: u32,
    mut step: impl FnMut(&mut StreamingTermPlan<'_>, u32) -> Result<()>,
) -> Result<Option<u32>> {
    loop {
        let mut target = 0;
        for stream in streams.iter() {
            let Some(document) = stream.current_document() else {
                return Ok(None);
            };
            target = target.max(document);
        }
        if target >= end {
            return Ok(None);
        }
        for stream in streams.iter_mut() {
            step(stream, target)?;
        }
        if streams
            .iter()
            .all(|stream| stream.current_document() == Some(target))
        {
            return Ok(Some(target));
        }
    }
}

/// Consumes every stream's match at `target` and combines them.
fn take_conjunction(
    streams: &mut [StreamingTermPlan<'_>],
    target: u32,
    length_norm: f32,
) -> Result<DocMatch> {
    let (first, rest) = streams
        .split_first_mut()
        .ok_or_else(|| Error::Corrupt("streaming conjunction is empty".to_string()))?;
    let mut combined = first.take_current(length_norm)?;
    for stream in rest {
        combined = combine_plan_matches(target, combined, stream.take_current(length_norm)?);
    }
    Ok(combined)
}

struct MatchBounds {
    lower: u64,
    upper: u64,
}

/// First index whose upper bound cannot exceed any other list's lower bound.
/// Ties keep the earlier index, matching `min_by_key` on the real lengths.
fn proven_smallest(bounds: &[MatchBounds]) -> Option<usize> {
    for (index, candidate) in bounds.iter().enumerate() {
        let proven = bounds.iter().enumerate().all(|(other, bound)| {
            if other == index {
                return true;
            }
            if other < index {
                candidate.upper < bound.lower
            } else {
                candidate.upper <= bound.lower
            }
        });
        if proven {
            return Some(index);
        }
    }
    None
}

fn rarest_text_term(entries: &[TermEntry]) -> Option<usize> {
    let mut best = entries.first().map(|entry| entry.text_frequency)?;
    let mut best_index = 0_usize;
    for (index, entry) in entries.iter().enumerate().skip(1) {
        if entry.text_frequency < best {
            best = entry.text_frequency;
            best_index = index;
        }
    }
    Some(best_index)
}

fn prefer_document_validation(targets: usize, remaining: &[TermPlan]) -> bool {
    if targets == 0 || remaining.is_empty() {
        return false;
    }
    if targets <= ALWAYS_DOCUMENT_VALIDATE_TARGETS {
        return true;
    }
    if targets > MAX_ADAPTIVE_DOCUMENT_VALIDATE_TARGETS {
        return false;
    }
    let estimated_postings = remaining.iter().fold(0_u64, |total, plan| {
        total.saturating_add(plan.estimated_documents)
    });
    let document_validation_cost = (targets as u64).saturating_mul(MIN_POSTING_TO_TARGET_RATIO);
    estimated_postings >= document_validation_cost
}

/// How often each term of a set of plans occurs in a moment's text and its
/// title, and at which token each first occurs. One pass over each string
/// compares its tokens with the terms in place, so no token is allocated
/// unless it has non-ASCII letters to lowercase.
struct TermCounts<'p> {
    terms: Vec<&'p str>,
    /// Frequency and first position per term, in the text and in the title.
    text: Vec<(u32, u32)>,
    title: Vec<(u32, u32)>,
}

impl<'p> TermCounts<'p> {
    fn new(plans: &'p [TermPlan]) -> Self {
        let mut terms: Vec<&str> = Vec::new();
        for alternative in plans.iter().flat_map(|plan| &plan.alternatives) {
            if !terms.contains(&alternative.term.as_str()) {
                terms.push(&alternative.term);
            }
        }
        let empty = vec![(0, 0); terms.len()];
        Self {
            terms,
            text: empty.clone(),
            title: empty,
        }
    }

    fn count(&mut self, text: &str, title: &str) {
        count_terms(text, &self.terms, &mut self.text);
        count_terms(title, &self.terms, &mut self.title);
    }

    fn text(&self, term: &str) -> Option<(u32, u32)> {
        Self::stats(&self.terms, &self.text, term)
    }

    fn title(&self, term: &str) -> Option<(u32, u32)> {
        Self::stats(&self.terms, &self.title, term)
    }

    fn stats(terms: &[&str], counts: &[(u32, u32)], term: &str) -> Option<(u32, u32)> {
        let index = terms.iter().position(|candidate| *candidate == term)?;
        counts
            .get(index)
            .copied()
            .filter(|&(frequency, _)| frequency > 0)
    }
}

/// Fills `counts[i]` with how often `terms[i]` occurs among the lowercased
/// alphanumeric runs of `value`, as `ordered_tokens` gives them, and the
/// index of its first occurrence.
fn count_terms(value: &str, terms: &[&str], counts: &mut [(u32, u32)]) {
    counts.fill((0, 0));
    let tokens = value
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty());
    for (position, token) in tokens.enumerate() {
        let lowered;
        let (token, ascii) = if token.is_ascii() {
            (token, true)
        } else {
            // Per character, as the index does: `str::to_lowercase` would
            // give a word-final sigma its final form.
            lowered = token
                .chars()
                .flat_map(char::to_lowercase)
                .collect::<String>();
            (lowered.as_str(), false)
        };
        for (term, count) in terms.iter().zip(counts.iter_mut()) {
            // Terms are lowercase, so an ASCII token equals one exactly when
            // it equals it ignoring ASCII case.
            let equal = if ascii {
                token.eq_ignore_ascii_case(term)
            } else {
                token == *term
            };
            if !equal {
                continue;
            }
            if count.0 == 0 {
                count.1 = u32::try_from(position).unwrap_or(u32::MAX);
            }
            count.0 = count.0.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod strategy_tests {
    use super::*;

    #[test]
    fn term_counts_match_counting_the_owned_tokens() {
        let terms = ["the", "cafe", "café", "σοφος", "x86", "istanbul"];
        for value in [
            "The THE the, then",
            "Café CAFÉ cafe",
            "ΣΟΦΟΣ σοφος",
            "x86 X86_64 x86",
            "İstanbul istanbul",
            "",
        ] {
            let mut counts = vec![(0, 0); terms.len()];
            count_terms(value, &terms, &mut counts);
            let tokens = ordered_tokens(value);
            for (term, &(frequency, first)) in terms.iter().zip(&counts) {
                let positions = tokens
                    .iter()
                    .enumerate()
                    .filter(|(_, token)| token == term)
                    .map(|(position, _)| u32::try_from(position).unwrap_or(u32::MAX))
                    .collect::<Vec<_>>();
                let expected_frequency = u32::try_from(positions.len()).unwrap_or(u32::MAX);
                assert_eq!(frequency, expected_frequency, "{value} {term}");
                if let Some(&expected_first) = positions.first() {
                    assert_eq!(first, expected_first, "{value} {term}");
                }
            }
        }
    }

    fn plan(estimated_documents: u64) -> TermPlan {
        TermPlan {
            alternatives: Vec::new(),
            estimated_documents,
        }
    }

    #[test]
    fn title_video_seek_matches_binary_search_for_contiguous_and_gapped_runs() {
        let lists: [&[u32]; 4] = [&[5, 6, 7, 8, 9], &[5, 6, 8, 9], &[0, 1, 2, 40], &[7]];
        for documents in lists {
            let compact = video_documents::VideoDocuments::from(documents.to_vec());
            for document_index in 0..=documents.len() {
                let cursor = TitleVideoCursor {
                    documents: &compact,
                    document_index,
                    score: 0.0,
                    exact_mask: 0,
                };
                for target in 0..=45 {
                    let expected = document_index
                        + documents[document_index..]
                            .partition_point(|document| *document < target);
                    assert_eq!(
                        cursor.first_at_or_after(target),
                        expected,
                        "{documents:?} from {document_index} to {target}"
                    );
                }
            }
        }
    }

    #[test]
    fn gallop_partition_point_matches_binary_search_from_every_valid_start() {
        let entries = [1_u32, 3, 3, 4, 9, 9, 9, 12, 20, 21, 40];
        for target in 0..=42 {
            let pred = |entry: &u32| *entry < target;
            let expected = entries.partition_point(pred);
            for start in 0..=expected {
                assert_eq!(
                    gallop_partition_point(&entries, start, pred),
                    expected,
                    "target {target} from start {start}"
                );
            }
        }
        assert_eq!(gallop_partition_point(&[] as &[u32], 0, |_| true), 0);
    }

    #[test]
    fn document_validation_strategy_is_bounded_and_scan_sensitive() {
        assert!(!prefer_document_validation(0, &[plan(u64::MAX)]));
        assert!(!prefer_document_validation(1, &[]));
        assert!(prefer_document_validation(
            ALWAYS_DOCUMENT_VALIDATE_TARGETS,
            &[plan(1)]
        ));

        let adaptive_targets = ALWAYS_DOCUMENT_VALIDATE_TARGETS + 1;
        let adaptive_boundary = adaptive_targets as u64 * MIN_POSTING_TO_TARGET_RATIO;
        assert!(!prefer_document_validation(
            adaptive_targets,
            &[plan(adaptive_boundary - 1)]
        ));
        assert!(prefer_document_validation(
            adaptive_targets,
            &[plan(adaptive_boundary)]
        ));
        assert!(prefer_document_validation(
            MAX_ADAPTIVE_DOCUMENT_VALIDATE_TARGETS,
            &[plan(u64::MAX)]
        ));
        assert!(!prefer_document_validation(
            MAX_ADAPTIVE_DOCUMENT_VALIDATE_TARGETS + 1,
            &[plan(u64::MAX)]
        ));
    }

    #[test]
    fn proven_smallest_matches_min_by_key_and_refuses_overlap() {
        let exact = |length| MatchBounds {
            lower: length,
            upper: length,
        };
        assert_eq!(proven_smallest(&[exact(0), exact(5)]), Some(0));
        assert_eq!(proven_smallest(&[exact(10), exact(4)]), Some(1));
        assert_eq!(proven_smallest(&[exact(4), exact(4), exact(9)]), Some(0));
        assert_eq!(
            proven_smallest(&[
                MatchBounds { lower: 5, upper: 9 },
                MatchBounds { lower: 6, upper: 8 },
            ]),
            None
        );
        assert_eq!(proven_smallest(&[exact(12), exact(3), exact(9)]), Some(1));
    }

    #[test]
    fn broad_streaming_strategy_accepts_three_common_terms() {
        let broad = STREAMING_CONJUNCTION_MIN_DOCUMENTS;
        assert!(is_broad_plan_set(&[plan(broad), plan(broad), plan(broad),]));
        assert!(!is_broad_plan_set(&[
            plan(broad),
            plan(broad - 1),
            plan(broad),
        ]));
    }
}
