use super::*;

// Size of the first page evaluated for compound and typo agreement. Keep
// recovery independent of the offset and limit requested by a client.
const COMPOUND_VIDEO_THRESHOLD: usize = 10;
const MAX_FUZZY_SPLIT_TERMS: usize = 8;
// Two-character components are overwhelmingly common abbreviations/particles
// (`react` -> `re act`, `fire` -> `fi re`) rather than omitted separators.
// Requiring three characters per side retains useful recoveries such as
// `blackhole` -> `black hole` while bounding both noise and posting work.
const MIN_SPLIT_TERM_CHARS: usize = 3;
const MIN_FUZZY_SPLIT_COMPONENT_CHARS: usize = 3;
const MAX_SPLIT_ALTERNATIVES: usize = 8;
const SPLIT_SCORE_BONUS: f32 = 8.0;
// Added to a corrected split whose components appear as an adjacent phrase.
const SPLIT_PHRASE_BONUS: f32 = 8.0;

// Compact missing-separator recovery is optional ranking, not a recall gate.
// Avoid a second full positional sweep when both split terms are common.
pub(super) const MAX_COMPACT_SPLIT_PROXIMITY_MATCHES: usize = 50_000;
// Also avoid decoding and intersecting enormous component posting lists. Common
// word joins are better handled as an unmatched whole token than as an
// unbounded missing-separator fallback.
pub(super) const MAX_COMPACT_SPLIT_POSTING_WORK: u64 = 1_000_000;

struct SplitComponent {
    entry: TermEntry,
    posting_work: u64,
    highlight: String,
    fuzzy: bool,
}

pub(super) struct SplitWorkBudget {
    pub(super) remaining: u64,
    pub(super) exceeded: bool,
}

impl SplitWorkBudget {
    pub(super) const fn new() -> Self {
        Self {
            remaining: MAX_COMPACT_SPLIT_POSTING_WORK,
            exceeded: false,
        }
    }

    pub(super) fn charge(&mut self, work: u64) -> bool {
        if work > self.remaining {
            self.exceeded = true;
            return false;
        }
        self.remaining -= work;
        true
    }
}

struct ExactSplitMatches {
    matches: Vec<DocMatch>,
    highlights: Vec<String>,
    proximity_terms: Option<[String; 2]>,
    work_exceeded: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OrderedSplitRank {
    BelowLiteral,
    QueryEquivalent,
}

impl RawSearchEngine {
    pub(super) fn search_single_token(
        &self,
        params: &SearchParams,
        term: &str,
        fields: QueryFields,
        excluded_documents: &[u32],
    ) -> Result<Value> {
        let exact = self.matches_for_term(term, fields)?;
        // A common literal token is stronger evidence than an accidental
        // separator split such as `convex` -> `con vex`. Sparse compounds such
        // as `createeffect` and `blackhole` still treat an adjacent split as
        // equivalent intent.
        let ordered_split_rank =
            if self.reaches_unfiltered_video_threshold(&exact, TYPO_RESULT_THRESHOLD)? {
                OrderedSplitRank::BelowLiteral
            } else {
                OrderedSplitRank::QueryEquivalent
            };
        let mut cache = BlockCache::default();
        let mut matches = exact;
        retain_not_excluded(&mut matches, excluded_documents);
        let mut highlight_group = vec![term.to_string()];

        // Prefix matching is part of the ordinary candidate set, not a
        // typo fallback. Always merge it before applying the typo threshold so
        // five exact hits do not hide `exploit` -> `exploiting` matches.
        let (prefix, prefix_terms) = self.fuzzy_alternatives(term, fields, 0, None, true)?;
        matches = union_sorted(matches, prefix);
        retain_not_excluded(&mut matches, excluded_documents);
        highlight_group.extend(prefix_terms);
        let maximum_distance = bounded_typo_distance(term);
        if maximum_distance == 0 {
            return self.format_matches(params, &[highlight_group], matches, &mut cache);
        }
        if self.reaches_result_threshold(params, &matches, TYPO_RESULT_THRESHOLD)? {
            // Five ordinary results stop fuzzy expansion. A short global page
            // can still admit a well-supported exact phrase like `black hole`.
            if params.group_by.as_deref() == Some("video_id")
                && params.filter_by.is_none()
                && term.chars().count() >= 2 * MIN_SPLIT_TERM_CHARS
                && !self.reaches_unfiltered_video_threshold(&matches, COMPOUND_VIDEO_THRESHOLD)?
                && let Some((adjacent, terms)) =
                    self.supported_compound(term, fields, excluded_documents, &mut cache)?
            {
                matches = union_sorted(matches, adjacent);
                highlight_group.extend(terms);
            }
            return self.format_matches(params, &[highlight_group], matches, &mut cache);
        }

        let mut split_work = SplitWorkBudget::new();
        let split = self.split_term_matches(term, fields, &mut split_work)?;
        let has_exact_split = !split.matches.is_empty();
        matches = union_sorted(matches, split.matches);
        retain_not_excluded(&mut matches, excluded_documents);
        highlight_group.extend(split.highlights);
        if has_exact_split
            && self.reaches_result_threshold(params, &matches, TYPO_RESULT_THRESHOLD)?
        {
            self.apply_compact_split_proximity(
                split.proximity_terms.as_ref(),
                fields,
                ordered_split_rank,
                &mut matches,
                &mut cache,
            )?;
            return self.format_matches(params, &[highlight_group], matches, &mut cache);
        }

        // Treat a missing separator plus one corrected component as a more
        // specific hypothesis than an unrelated whole-token typo. The path is
        // still guarded by lexicon membership, one exact component, one
        // distance-one component, and a same-document intersection.
        if !has_exact_split && !split.work_exceeded {
            let (fuzzy_split, fuzzy_split_terms) =
                self.fuzzy_split_term_matches(term, fields, &mut split_work)?;
            matches = union_sorted(matches, fuzzy_split);
            retain_not_excluded(&mut matches, excluded_documents);
            highlight_group.extend(fuzzy_split_terms);
            if self.reaches_result_threshold(params, &matches, TYPO_RESULT_THRESHOLD)? {
                return self.format_matches(params, &[highlight_group], matches, &mut cache);
            }
        }
        for distance in 1..=maximum_distance {
            let (fuzzy, fuzzy_terms) =
                self.fuzzy_alternatives(term, fields, distance, Some(distance), false)?;
            highlight_group.extend(fuzzy_terms);
            matches = union_sorted(matches, fuzzy);
            retain_not_excluded(&mut matches, excluded_documents);
            if distance == maximum_distance
                || self.reaches_result_threshold(params, &matches, TYPO_RESULT_THRESHOLD)?
            {
                break;
            }
        }
        self.apply_compact_split_proximity(
            split.proximity_terms.as_ref(),
            fields,
            ordered_split_rank,
            &mut matches,
            &mut cache,
        )?;
        self.format_matches(params, &[highlight_group], matches, &mut cache)
    }

    pub(super) fn reaches_result_threshold(
        &self,
        params: &SearchParams,
        matches: &[DocMatch],
        threshold: usize,
    ) -> Result<bool> {
        let filter = parse_filter(params.filter_by.as_deref())?;
        // Grouped results count each video once.
        let mut videos = (params.group_by.as_deref() == Some("video_id"))
            .then(|| HashSet::with_capacity(threshold));
        let mut found = 0_usize;
        for candidate in matches {
            let (record, video) = self.document_video(candidate.document())?;
            if video_matches_filter(video, filter) {
                found += usize::from(
                    videos
                        .as_mut()
                        .is_none_or(|videos| videos.insert(record.video)),
                );
                if found >= threshold {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn reaches_unfiltered_video_threshold(
        &self,
        matches: &[DocMatch],
        threshold: usize,
    ) -> Result<bool> {
        let mut videos = HashSet::with_capacity(threshold);
        for candidate in matches {
            videos.insert(
                self.inner
                    .metadata
                    .search_document(candidate.document())?
                    .video,
            );
            if videos.len() >= threshold {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn supported_compound(
        &self,
        term: &str,
        fields: QueryFields,
        excluded_documents: &[u32],
        cache: &mut BlockCache,
    ) -> Result<Option<(Vec<DocMatch>, [String; 2])>> {
        let mut split = self.split_term_matches(term, fields, &mut SplitWorkBudget::new())?;
        let Some(terms) = split.proximity_terms else {
            return Ok(None);
        };
        retain_not_excluded(&mut split.matches, excluded_documents);
        if split.work_exceeded || split.matches.len() < COMPOUND_VIDEO_THRESHOLD {
            return Ok(None);
        }
        self.apply_compact_split_proximity(
            Some(&terms),
            fields,
            OrderedSplitRank::QueryEquivalent,
            &mut split.matches,
            cache,
        )?;
        split.matches.retain(|candidate| candidate.ordered_phrase());
        Ok(self
            .reaches_unfiltered_video_threshold(&split.matches, COMPOUND_VIDEO_THRESHOLD)?
            .then_some((split.matches, terms)))
    }

    fn split_term_matches(
        &self,
        term: &str,
        fields: QueryFields,
        work: &mut SplitWorkBudget,
    ) -> Result<ExactSplitMatches> {
        let mut alternatives = Vec::new();
        let mut highlight_terms = Vec::new();
        let mut proximity_terms = None;
        let mut proximity_ambiguous = false;

        for (left, right) in split_points(term, MIN_SPLIT_TERM_CHARS) {
            let left_candidates = self.exact_split_components(left, fields)?;
            let right_candidates = self.exact_split_components(right, fields)?;
            'pairs: for left_candidate in &left_candidates {
                for right_candidate in &right_candidates {
                    let Some(mut matches) =
                        self.split_pair_matches(left_candidate, right_candidate, fields, work)?
                    else {
                        continue;
                    };
                    if left_candidate.highlight == left && right_candidate.highlight == right {
                        if proximity_terms.is_some() {
                            proximity_ambiguous = true;
                        } else {
                            proximity_terms = Some([left.to_string(), right.to_string()]);
                        }
                    }
                    for candidate in &mut matches {
                        // The components are exact terms, but they are not an
                        // exact match for the user's original token. Preserve
                        // their recall without allowing `con + vex` to outrank
                        // the literal `convex` token on the exactness tier.
                        candidate.set_exact_mask(0);
                        candidate.score += SPLIT_SCORE_BONUS;
                    }
                    alternatives.push(matches);
                    highlight_terms.push(left_candidate.highlight.clone());
                    highlight_terms.push(right_candidate.highlight.clone());
                    if alternatives.len() == MAX_SPLIT_ALTERNATIVES {
                        break 'pairs;
                    }
                }
            }
            if alternatives.len() == MAX_SPLIT_ALTERNATIVES {
                break;
            }
        }

        Ok(ExactSplitMatches {
            matches: union_all(alternatives),
            highlights: highlight_terms,
            proximity_terms: if proximity_ambiguous {
                None
            } else {
                proximity_terms
            },
            work_exceeded: work.exceeded,
        })
    }

    fn exact_split_components(
        &self,
        term: &str,
        fields: QueryFields,
    ) -> Result<Vec<SplitComponent>> {
        let mut alternatives = Vec::with_capacity(2);
        if let Some(entry) = self.inner.lexicon.lookup(term)? {
            alternatives.push(SplitComponent {
                entry,
                posting_work: self.split_component_posting_work(entry, fields)?,
                highlight: term.to_string(),
                fuzzy: false,
            });
        }
        if term.len() >= 3 && !term.ends_with('s') {
            let plural = format!("{term}s");
            if let Some(entry) = self.inner.lexicon.lookup(&plural)? {
                alternatives.push(SplitComponent {
                    entry,
                    posting_work: self.split_component_posting_work(entry, fields)?,
                    highlight: plural,
                    fuzzy: false,
                });
            }
        }
        Ok(alternatives)
    }

    fn fuzzy_split_term_matches(
        &self,
        term: &str,
        fields: QueryFields,
        work: &mut SplitWorkBudget,
    ) -> Result<(Vec<DocMatch>, Vec<String>)> {
        let mut loose_alternatives = Vec::new();
        let mut loose_highlight_terms = Vec::new();
        let mut phrase_alternatives = Vec::new();
        let mut phrase_highlight_terms = Vec::new();

        'splits: for (left, right) in split_points(term, MIN_FUZZY_SPLIT_COMPONENT_CHARS) {
            let left = self.split_component_candidates(left, fields)?;
            let right = self.split_component_candidates(right, fields)?;
            for left_candidate in &left {
                for right_candidate in &right {
                    if left_candidate.fuzzy == right_candidate.fuzzy {
                        continue;
                    }
                    let Some(mut matches) =
                        self.split_pair_matches(left_candidate, right_candidate, fields, work)?
                    else {
                        continue;
                    };
                    for candidate in &mut matches {
                        // Preserve the corrected two-term query's relative field/term
                        // weights. A smaller base bonus avoids over-rewarding the
                        // correction; adjacent phrase evidence is handled separately.
                        // This keeps `blak + hole` and `black + hloe` from ranking the
                        // same corrected intent differently.
                        candidate.score += SPLIT_SCORE_BONUS * 0.5;
                        candidate.set_exact_mask(0);
                    }
                    let mut phrase_matches = matches.clone();
                    self.retain_adjacent_split_matches(
                        &mut phrase_matches,
                        left_candidate,
                        right_candidate,
                    )?;
                    if !phrase_matches.is_empty() {
                        phrase_alternatives.push(phrase_matches);
                        phrase_highlight_terms.push(left_candidate.highlight.clone());
                        phrase_highlight_terms.push(right_candidate.highlight.clone());
                    }
                    loose_alternatives.push(matches);
                    loose_highlight_terms.push(left_candidate.highlight.clone());
                    loose_highlight_terms.push(right_candidate.highlight.clone());
                    if loose_alternatives.len() == MAX_SPLIT_ALTERNATIVES {
                        break 'splits;
                    }
                }
            }
        }
        if phrase_alternatives.is_empty() {
            Ok((union_all(loose_alternatives), loose_highlight_terms))
        } else {
            Ok((union_all(phrase_alternatives), phrase_highlight_terms))
        }
    }

    /// Keeps the pair's matches whose title or text holds the two components
    /// as adjacent tokens, and adds the phrase bonus. This is the adjacency
    /// that ranks the spaced query and the exact compact split, read from the
    /// bigram sidecar, or from the position streams when the sidecar does not
    /// cover the pair, instead of decoding every candidate's stored document.
    fn retain_adjacent_split_matches(
        &self,
        matches: &mut Vec<DocMatch>,
        left: &SplitComponent,
        right: &SplitComponent,
    ) -> Result<()> {
        let mut documents = Vec::with_capacity(matches.len());
        let mut videos = Vec::with_capacity(matches.len());
        for candidate in matches.iter() {
            documents.push(candidate.document());
            videos.push(self.inner.metadata.document(candidate.document())?.video);
        }
        documents.sort_unstable();
        documents.dedup();
        videos.sort_unstable();
        videos.dedup();
        let (text, title) = self.adjacent_pair_targets(left, right, &documents, &videos)?;
        let mut retained = Vec::with_capacity(matches.len());
        for mut candidate in matches.drain(..) {
            let text_matches = text.binary_search(&candidate.document()).is_ok();
            let video = self.inner.metadata.document(candidate.document())?.video;
            if text_matches || title.binary_search(&video).is_ok() {
                candidate.score += SPLIT_PHRASE_BONUS;
                candidate.set_matches_text(text_matches);
                retained.push(candidate);
            }
        }
        *matches = retained;
        Ok(())
    }

    /// Sorted text documents and title videos, among `documents` and `videos`,
    /// in which `left` is immediately followed by `right`.
    fn adjacent_pair_targets(
        &self,
        left: &SplitComponent,
        right: &SplitComponent,
        documents: &[u32],
        videos: &[u32],
    ) -> Result<(Vec<u32>, Vec<u32>)> {
        let key = bigram::BigramKey::new(left.entry.term, right.entry.term);
        // The sidecar indexes pairs of distinct terms; a covered pair with no
        // entry has no adjacency, as in `try_apply_exact_bigram`.
        if left.entry.term != right.entry.term
            && let (Some(text_index), Some(title_index)) =
                (&self.inner.text_bigrams, &self.inner.title_bigrams)
            && text_index.covers(key)?
            && title_index.covers(key)?
        {
            let mut postings = Vec::new();
            text_index.lookup_targets_into(key, documents, &mut postings)?;
            let mut text = postings
                .iter()
                .map(|posting| posting.document)
                .collect::<Vec<_>>();
            title_index.lookup_targets_into(key, videos, &mut postings)?;
            let mut title = postings
                .iter()
                .map(|posting| posting.document)
                .collect::<Vec<_>>();
            text.sort_unstable();
            title.sort_unstable();
            return Ok((text, title));
        }
        let phrase = [left.highlight.clone(), right.highlight.clone()];
        let mut text = self.phrase_ids_for_field(&phrase, IndexedField::Text, documents, 0)?;
        let mut title = self.phrase_ids_for_field(&phrase, IndexedField::Title, videos, 0)?;
        text.sort_unstable();
        title.sort_unstable();
        Ok((text, title))
    }

    /// Intersects the postings of one split pair, charging its work to `work`.
    /// `None` means the budget refused the pair or the components never co-occur.
    fn split_pair_matches(
        &self,
        left: &SplitComponent,
        right: &SplitComponent,
        fields: QueryFields,
        work: &mut SplitWorkBudget,
    ) -> Result<Option<Vec<DocMatch>>> {
        if !work.charge(left.posting_work.saturating_add(right.posting_work)) {
            return Ok(None);
        }
        // Score the shorter list in full and the longer one only where the two
        // can meet. Adding two scores gives the same sum in either order.
        let (shorter, longer) = if left.posting_work <= right.posting_work {
            (left.entry, right.entry)
        } else {
            (right.entry, left.entry)
        };
        let matches = self.matches_for_entry(shorter, fields)?;
        let hits = self.matches_for_entry_targets(longer, fields, &matches)?;
        let matches = intersect_sorted(matches, hits);
        Ok((!matches.is_empty()).then_some(matches))
    }

    fn split_component_candidates(
        &self,
        term: &str,
        fields: QueryFields,
    ) -> Result<Vec<SplitComponent>> {
        let mut output = self.exact_split_components(term, fields)?;
        if term.len() < MIN_FUZZY_SPLIT_COMPONENT_CHARS {
            return Ok(output);
        }

        let candidates = self.inner.fuzzy.candidates(
            term,
            1,
            MAX_FUZZY_SPLIT_TERMS,
            false,
            fields.text,
            fields.title,
        )?;
        output.reserve(candidates.len());
        for candidate in candidates {
            if candidate.exact || candidate.distance != 1 {
                continue;
            }
            let (candidate_term, _) = self.inner.lexicon.entry_at(candidate.term as usize)?;
            // A compact-token split already hypothesizes a missing separator. Avoid also
            // deleting characters from a component: `blackhle` -> `black he` is much
            // broader than the intended insertion correction `black hole`.
            if candidate_term.len() < term.len() {
                continue;
            }
            let candidates = self.exact_split_components(
                candidate_term,
                QueryFields {
                    prioritize_position: false,
                    ..fields
                },
            )?;
            output.extend(candidates.into_iter().map(|mut candidate| {
                candidate.fuzzy = true;
                candidate
            }));
        }
        Ok(output)
    }

    fn split_component_posting_work(&self, entry: TermEntry, fields: QueryFields) -> Result<u64> {
        let text = if fields.text {
            u64::from(entry.text_frequency)
        } else {
            0
        };
        let title = if fields.title {
            self.title_expanded_document_work(entry)?
        } else {
            0
        };
        Ok(text.saturating_add(title))
    }

    fn title_expanded_document_work(&self, entry: TermEntry) -> Result<u64> {
        let mut documents = 0_u64;
        self.visit_title_postings(entry, false, |posting| {
            let video = &self.inner.videos[posting.video as usize];
            documents = documents.saturating_add(video.documents.len() as u64);
            Ok(())
        })?;
        Ok(documents)
    }

    fn apply_compact_split_proximity(
        &self,
        terms: Option<&[String; 2]>,
        fields: QueryFields,
        rank: OrderedSplitRank,
        matches: &mut [DocMatch],
        cache: &mut BlockCache,
    ) -> Result<()> {
        if let Some(terms) = terms
            && compact_split_proximity_is_bounded(matches.len())
        {
            self.apply_exact_proximity(terms, terms, fields, matches, cache)?;
            if rank == OrderedSplitRank::QueryEquivalent {
                for candidate in matches {
                    if candidate.ordered_phrase() && candidate.exact_mask() == 0 {
                        candidate.set_exact_mask(fields.exact_mask);
                        candidate.set_all_retained_exact(true);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Every way to cut `term` into two non-empty halves of at least `min_chars`
/// characters each, shortest left half first.
fn split_points(term: &str, min_chars: usize) -> impl Iterator<Item = (&str, &str)> {
    let characters = term.chars().count();
    term.char_indices()
        .enumerate()
        .skip(min_chars.max(1))
        .take_while(move |(index, _)| characters - index >= min_chars)
        .map(|(_, (byte, _))| term.split_at(byte))
}

pub(super) const fn compact_split_proximity_is_bounded(matches: usize) -> bool {
    matches <= MAX_COMPACT_SPLIT_PROXIMITY_MATCHES
}
