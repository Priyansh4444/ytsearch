use crate::{
    Error, Result,
    cache_io::{ColdReader, ColdWriter},
    channel_ids_equal,
    format::{
        BLOCK_RECORD_BYTES, DOCUMENT_RECORD_BYTES, DOCUMENTS_MAGIC, FULL_POSITIONS_MAGIC,
        HEADER_BYTES, LEXICON_MAGIC, METADATA_MAGIC, MappedFile, POSITION_SPOOL_MAGIC,
        POSITIONS_MAGIC, POSTINGS_MAGIC, read_u16, read_u32, read_u64, read_varint, write_header,
        write_varint,
    },
    fuzzy::{FUZZY_FILE, FuzzyCandidate, FuzzyIndex, write_index as write_fuzzy_index},
    positions::{PositionCursor, write_remaining_positions},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use smallvec::SmallVec;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use youtube_index_store::ChannelDocument;
use youtube_search_service::{BackendError, SearchBackend, SearchParams};
use youtube_time::parse_rfc3339_timestamp;

const MANIFEST_FILE: &str = "manifest.json";
const CHANNELS_FILE: &str = "channels.json";
const VIDEOS_FILE: &str = "videos.json";
const LEXICON_FILE: &str = "lexicon.bin";
const POSTINGS_FILE: &str = "postings.bin";
const POSITIONS_FILE: &str = "positions.bin";
const FULL_POSITIONS_FILE: &str = "positions.full.bin";
const POSITION_SPOOL_FILE: &str = ".positions.spool";
const POSTING_SPOOL_DIRECTORY: &str = ".postings.spool";
const BIGRAM_SPOOL_DIRECTORY: &str = ".bigrams.spool";
const POSTING_SHARDS: usize = 256;
// Every spool shard above its limit is re-partitioned by one more key byte,
// which costs a full read and write of that shard. Builds run on their own
// Machines, whose volumes are bandwidth-capped, so these limits trade memory
// for fewer passes: on the full corpus (2026-10-08) raising them from 32 MiB
// and 3 MiB halved build writes with byte-identical output, and peak RSS rose
// from 350 MB to 530 MB.
const MAX_POSTING_SHARD_BYTES: u64 = 256 * 1024 * 1024;
// Pair records have substantially more decoded map overhead than unigram
// records, hence the smaller limit. A single pair can exceed it at corpus
// scale; those leaves are coalesced and encoded through a constant-memory
// stream.
const MAX_BIGRAM_SHARD_BYTES: u64 = 64 * 1024 * 1024;
const MIN_BIGRAM_TERM_DOCUMENTS: u32 = 50_000;

// Tests compare the position scan with the bigram phrase path. Production
// search always uses the bigram path when a covered pair proves adjacency.
#[cfg(test)]
thread_local! {
    static PHRASE_BIGRAM_FAST_PATH: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

#[cfg(test)]
fn set_phrase_bigram_fast_path(enabled: bool) {
    PHRASE_BIGRAM_FAST_PATH.set(enabled);
}

#[cfg(not(test))]
const fn phrase_bigram_fast_path_enabled() -> bool {
    true
}

#[cfg(test)]
fn phrase_bigram_fast_path_enabled() -> bool {
    PHRASE_BIGRAM_FAST_PATH.get()
}
const DOCUMENT_RECORD_SPOOL_FILE: &str = ".documents.meta.spool";
const DOCUMENTS_FILE: &str = "documents.blocks";
const METADATA_FILE: &str = "documents.meta";
// A result reads one moment, but decompresses its whole block. Sixteen keeps
// that waste small (blocks of 64 took 30% of benchmark search time) for a
// documents file about 1.17 times as large. Readers take any block size.
const DOCUMENTS_PER_BLOCK: usize = 16;
const MOMENT_COALESCE_WINDOW_MS: u32 = 20_000;
/// Hits returned per video group when a search does not set `group_limit`.
const DEFAULT_GROUP_LIMIT: u8 = 5;

/// Hits to return per video group: the requested limit, at least one.
fn hits_per_group(params: &SearchParams) -> usize {
    usize::from(params.group_limit.unwrap_or(DEFAULT_GROUP_LIMIT).max(1))
}
const METADATA_PREFIX_BYTES: usize = HEADER_BYTES + 8;
const TYPO_RESULT_THRESHOLD: usize = 5;
const DROP_RESULT_THRESHOLD: usize = 1;
const MAX_TOKEN_DROP_CANDIDATES: usize = 20;
/// A term in at least 1 in this many documents is a common word, but never one
/// in fewer than `COMMON_TERM_MIN_DOCUMENTS`: in a small index every word is
/// "common" by share, which says nothing about filler.
const COMMON_TERM_DOCUMENT_SHARE: u32 = 100;
const COMMON_TERM_MIN_DOCUMENTS: u32 = 1_000;
const MAX_FUZZY_TERMS_PER_DISTANCE: usize = 4;
const MIN_ONE_TYPO_BYTES: usize = 4;
const MIN_TWO_TYPO_BYTES: usize = 7;
const ENGAGEMENT_RELEVANCE_BOOST: f32 = 0.20;
const VIEW_WEIGHT: f32 = 0.50;
const LIKE_WEIGHT: f32 = 0.35;
const COMMENT_WEIGHT: f32 = 0.15;
const MAX_QUERY_BYTES: usize = 512;
const MAX_FILTER_VALUE_BYTES: usize = 256;
const MAX_PAGE_SIZE: u8 = 250;
const ACTIVE_INCLUDE_FIELDS: &str = "id,video_id,title,text,prev_text,next_text,youtuber_handle,youtuber_name,thumbnail,published_at,duration,t_start_ms,t_end_ms";
const TEXT_QUERY_WEIGHT: f32 = 4.0;
const TITLE_QUERY_WEIGHT: f32 = 6.0;
const POSITION_SCORE_BOOST: f32 = 0.15;
const PROXIMITY_SCORE_BOOST: f32 = 0.20;
const PROXIMITY_POSITION_BOOST: f32 = 0.05;
const ORDERED_PHRASE_MULTIPLIER: f32 = 1.25;
const MAX_PROXIMITY_TOKENS: usize = 10;
const MAX_DIRECT_POSITION_TARGETS: usize = 128;
// Relevance refinement must not turn a broad conjunction into several complete
// positional posting scans. Coverage and BM25 remain exact above this ceiling.
const MAX_EXACT_PROXIMITY_MATCHES: usize = 50_000;
const MAX_PHRASE_TOKENS: usize = 32;
const MAX_PHRASE_SLOP: u8 = 8;
// Schema 9 is schema 7 plus build-time accelerators that change no response,
// and schema 7 is schema 6 plus the bigram sidecars.
const GENERATION_FILES_SCHEMA_6: &[&str] = GENERATION_FILES_SCHEMA_9.split_at(9).0;
const GENERATION_FILES_SCHEMA_7: &[&str] = GENERATION_FILES_SCHEMA_9.split_at(11).0;
const GENERATION_FILES_SCHEMA_9: [&str; 14] = [
    CHANNELS_FILE,
    VIDEOS_FILE,
    LEXICON_FILE,
    POSTINGS_FILE,
    POSITIONS_FILE,
    FULL_POSITIONS_FILE,
    DOCUMENTS_FILE,
    METADATA_FILE,
    FUZZY_FILE,
    bigram::TEXT_BIGRAM_FILE,
    bigram::TITLE_BIGRAM_FILE,
    accelerators::ACCELERATORS_FILE,
    accelerators::BITMAPS_FILE,
    plan_bounds::PLAN_BOUNDS_FILE,
];

#[derive(Clone, Debug, Serialize)]
pub struct BuildReport {
    documents: u64,
    videos: usize,
    channels: usize,
    terms: usize,
    index_bytes: u64,
    elapsed_ms: u128,
}

#[derive(Clone, Debug, Serialize)]
pub struct SliceReport {
    documents: u64,
    videos: usize,
    bytes: u64,
}

#[derive(Deserialize)]
struct IndexDocument {
    video_id: String,
    #[serde(default)]
    youtuber_id: String,
    title: String,
    text: String,
    youtuber_handle: String,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    published_at_timestamp: Option<i64>,
    #[serde(default)]
    view_count: u64,
    #[serde(default)]
    like_count: u64,
    #[serde(default)]
    comment_count: u64,
    #[serde(default)]
    t_start_ms: u32,
}

#[derive(Clone, Deserialize, Serialize)]
struct VideoMeta {
    id: String,
    #[serde(default)]
    youtuber_id: String,
    handle: String,
    title: String,
    published_at_timestamp: i64,
    #[serde(default)]
    view_count: u64,
    #[serde(default)]
    like_count: u64,
    #[serde(default)]
    comment_count: u64,
    documents: video_documents::VideoDocuments,
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    schema_version: u8,
    documents: u32,
    videos: u32,
    channels: u32,
    terms: u32,
    blocks: u32,
    average_document_tokens: f32,
    max_view_count: u64,
    max_like_count: u64,
    max_comment_count: u64,
    #[serde(default)]
    files: BTreeMap<String, ManifestFile>,
}

#[derive(Deserialize, Serialize)]
struct ManifestFile {
    bytes: u64,
    blake3: String,
}

#[derive(Clone, Copy)]
enum ManifestValidation {
    Full,
    VerifiedByBuilder,
}

mod accelerators;
mod bigram;
mod broad_fast;
mod builder;
mod conjunction;
mod partition;
mod plan_bounds;
mod query_support;
mod single_token;
mod skips;
mod storage;
/// A JSON object that takes ownership of its values. `json!` copies every
/// interpolated `Value` through `to_value`, which deep-copied each hit's
/// document, and every hit again inside its group.
fn json_object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

#[cfg(test)]
mod tests;
mod video_documents;

pub use accelerators::accelerate_generation;
#[cfg(test)]
use builder::BuildPosting;
pub(crate) use builder::build_publication_candidate;
pub use builder::{build_index, slice_corpus};
use query_support::*;
#[cfg(test)]
use single_token::{
    MAX_COMPACT_SPLIT_POSTING_WORK, MAX_COMPACT_SPLIT_PROXIMITY_MATCHES, SplitWorkBudget,
    compact_split_proximity_is_bounded,
};
pub(crate) use storage::WarmEngine;

#[derive(Clone, Copy)]
struct DocumentRecord {
    block: u32,
    offset: u32,
    length: u32,
    video: u32,
    tokens: u32,
    t_start_ms: u32,
}

#[derive(Clone, Copy)]
struct SearchDocumentRecord {
    video: u32,
    tokens: u32,
    t_start_ms: u32,
}

#[derive(Clone, Copy)]
struct BlockRecord {
    offset: u64,
    compressed_length: u32,
    uncompressed_length: u32,
}

struct LexiconBuildEntry {
    term: String,
    text_offset: u64,
    text_length: u32,
    text_frequency: u32,
    title_offset: u64,
    title_length: u32,
    title_frequency: u32,
    fuzzy_title_frequency: u32,
}

#[derive(Clone)]
pub struct RawSearchEngine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    manifest: Manifest,
    videos: Vec<VideoMeta>,
    channels: Vec<Value>,
    lexicon: Lexicon,
    fuzzy: FuzzyIndex,
    postings: MappedFile,
    positions: PositionIndex,
    full_positions: PositionIndex,
    text_bigrams: Option<bigram::BigramIndex>,
    title_bigrams: Option<bigram::BigramIndex>,
    // Schema 9 only.
    accelerators: Option<accelerators::Accelerators>,
    bitmaps: Option<accelerators::Bitmaps>,
    plan_bounds: Option<plan_bounds::PlanBounds>,
    documents: MappedFile,
    metadata: DocumentTable,
    // Planned on a background thread after open; scans run as one range
    // until it is set.
    partition: std::sync::OnceLock<Option<partition::DocumentPartition>>,
    skips: skips::SkipDirectory,
    index_bytes: u64,
}

struct Lexicon {
    file: MappedFile,
    count: usize,
    entries_start: usize,
}

#[derive(Clone, Copy)]
struct TermEntry {
    term: u32,
    text_offset: usize,
    text_length: usize,
    text_frequency: u32,
    title_offset: usize,
    title_length: usize,
    title_frequency: u32,
}

struct PositionIndex {
    file: MappedFile,
    terms: usize,
    data_start: usize,
}

struct PositionedPostingCursor<'a> {
    postings: &'a [u8],
    posting_cursor: usize,
    first_positions: &'a [u8],
    first_cursor: usize,
    remaining_positions: PositionCursor<'a>,
    previous_id: u32,
    decoded: u32,
    expected: u32,
    skips: Option<Arc<[skips::SkipEntry]>>,
}

struct PhraseCursor<'a> {
    postings: PositionedPostingCursor<'a>,
    id: Option<u32>,
    positions: Vec<u32>,
}

struct ParsedQuery {
    terms: Vec<String>,
    // Unquoted tokens in query order, duplicates kept. `terms` is the distinct
    // set used for matching; ordered-phrase evidence needs the real sequence,
    // or "the end of the world" would be judged as "the end of world".
    sequence: Vec<String>,
    phrases: Vec<Vec<String>>,
    excluded_terms: Vec<String>,
    excluded_phrases: Vec<Vec<String>>,
}

#[derive(Default)]
struct QueryParser {
    seen: HashSet<String>,
    excluded_seen: HashSet<String>,
    terms: Vec<String>,
    sequence: Vec<String>,
    phrases: Vec<Vec<String>>,
    excluded_terms: Vec<String>,
    excluded_phrases: Vec<Vec<String>>,
}

struct PhraseFieldMatches {
    documents: Vec<u32>,
    videos: Vec<u32>,
}

/// Minimum covering windows keyed by document or video ID, in ID order.
type PositionWindows = Vec<(u32, PositionalWindow)>;

struct PositionTargets {
    documents: Vec<u32>,
    videos: Vec<u32>,
}

#[derive(Clone, Copy)]
struct SearchConstraints<'a> {
    filter: Option<(&'a str, &'a str)>,
    excluded_documents: &'a [u32],
}

struct InitialConjunction {
    matches: Vec<DocMatch>,
    highlights: HighlightGroups,
}

type HighlightGroups = Vec<Vec<String>>;

struct CandidateSearch<'a> {
    constraints: SearchConstraints<'a>,
    sequence: &'a [String],
    initial: Option<InitialConjunction>,
    skip_exact: bool,
}

enum BroadGroupedSearch {
    Complete(Value),
    Exact(InitialConjunction),
    Sparse(Value),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BroadGroupedDisposition {
    PreserveExact,
    SparseFallback,
    Complete,
}

enum FullQueryResolution {
    Candidate(InitialConjunction),
    Fallback(Value),
    TokenDrop,
}

fn broad_grouped_disposition(documents: usize, found: usize) -> BroadGroupedDisposition {
    if documents <= MAX_EXACT_PROXIMITY_MATCHES {
        BroadGroupedDisposition::PreserveExact
    } else if found < TYPO_RESULT_THRESHOLD {
        BroadGroupedDisposition::SparseFallback
    } else {
        BroadGroupedDisposition::Complete
    }
}

fn resolve_full_query(
    candidate: Option<(Vec<DocMatch>, HighlightGroups)>,
    fallback: Option<Value>,
) -> FullQueryResolution {
    match candidate {
        Some((matches, highlights)) => FullQueryResolution::Candidate(InitialConjunction {
            matches,
            highlights,
        }),
        None if fallback.is_some() => FullQueryResolution::Fallback(fallback.expect("checked")),
        None => FullQueryResolution::TokenDrop,
    }
}

#[derive(Clone, Copy)]
struct PositionalWindow {
    displacement: u32,
    max_offset: u32,
}

struct DocumentTable {
    file: MappedFile,
    documents: usize,
    blocks: usize,
    blocks_start: usize,
}

#[derive(Clone, Copy)]
struct DocMatch {
    document: u32,
    score: f32,
    flags: u8,
}

struct VideoMatches {
    video: u32,
    score: f32,
    exact_tokens: u8,
    exact_mask: u8,
    ordered_phrase: bool,
    moments: MomentCounter,
    documents: SmallVec<[DocMatch; 3]>,
}

#[derive(Clone, Copy)]
struct TitlePosting {
    video: u32,
    frequency: u32,
    first_position: u32,
}

impl TitlePosting {
    /// The title contribution, computed only for postings a caller keeps.
    fn score(self, idf: f32, prioritize_position: bool) -> f32 {
        idf * TITLE_QUERY_WEIGHT
            * (1.0 + (self.frequency as f32).ln())
            * token_position_multiplier(self.first_position, prioritize_position)
    }
}

#[derive(Clone, Copy, Default)]
struct RelevanceRank {
    score: f32,
    exact_tokens: u8,
    exact_mask: u8,
    ordered_phrase: bool,
}

#[derive(Default)]
struct MomentCounter {
    clusters: usize,
    cluster_start_ms: Option<u32>,
    #[cfg(debug_assertions)]
    last_start_ms: Option<u32>,
}

impl MomentCounter {
    fn record(&mut self, start_ms: u32) {
        #[cfg(debug_assertions)]
        {
            debug_assert!(self.last_start_ms.is_none_or(|last| last <= start_ms));
            self.last_start_ms = Some(start_ms);
        }
        if self
            .cluster_start_ms
            .is_none_or(|cluster| start_ms.saturating_sub(cluster) > MOMENT_COALESCE_WINDOW_MS)
        {
            self.clusters += 1;
            self.cluster_start_ms = Some(start_ms);
        }
    }

    fn visible(&self) -> usize {
        self.clusters.max(1)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(u8)]
pub(super) enum IndexedField {
    Text = 0,
    Title = 1,
}

impl IndexedField {
    const fn archive_index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy)]
struct QueryFields {
    text: bool,
    title: bool,
    prioritize_position: bool,
    exact_mask: u8,
}

#[derive(Default)]
struct BlockCache {
    blocks: HashMap<u32, Vec<u8>>,
    /// One zstd context for every block this request decodes. A fresh
    /// context per block costs a ~96 KiB allocation, and the streaming
    /// decoder adds two 128 KiB buffers and a growing output on top.
    decompressor: Option<zstd::bulk::Decompressor<'static>>,
}

impl SearchBackend for RawSearchEngine {
    fn name(&self) -> &'static str {
        "raw-inverted-index"
    }

    fn search(&self, params: &SearchParams) -> std::result::Result<Value, BackendError> {
        RawSearchEngine::search(self, params).map_err(|error| match error {
            Error::InvalidInput(message) => BackendError::InvalidInput(message),
            error => BackendError::Internal(error.to_string()),
        })
    }

    fn search_channels(&self, params: &SearchParams) -> std::result::Result<Value, BackendError> {
        RawSearchEngine::search_channels(self, params).map_err(|error| match error {
            Error::InvalidInput(message) => BackendError::InvalidInput(message),
            error => BackendError::Internal(error.to_string()),
        })
    }

    fn documents(&self) -> u64 {
        u64::from(self.inner.manifest.documents)
    }

    fn index_bytes(&self) -> u64 {
        self.inner.index_bytes
    }
}

impl RawSearchEngine {
    pub(crate) fn document_count(&self) -> u64 {
        u64::from(self.inner.manifest.documents)
    }

    pub(crate) fn index_size(&self) -> u64 {
        self.inner.index_bytes
    }

    pub(crate) fn video_chunk_count(&self, video_id: &str) -> u64 {
        self.inner
            .videos
            .iter()
            .find(|video| video.id == video_id)
            .map_or(0, |video| video.documents.len() as u64)
    }

    pub(crate) fn indexed_video_ids(&self, channel_id: &str) -> Vec<String> {
        let mut video_ids = self
            .video_chunk_counts(channel_id)
            .into_iter()
            .map(|(video_id, _)| video_id)
            .collect::<Vec<_>>();
        video_ids.sort_unstable();
        video_ids
    }

    pub(crate) fn video_chunk_counts(&self, channel_id: &str) -> Vec<(String, u64)> {
        self.inner
            .videos
            .iter()
            .filter(|video| video.belongs_to(channel_id))
            .map(|video| (video.id.clone(), video.documents.len() as u64))
            .collect()
    }

    pub(crate) fn channel_document(&self, channel_id: &str) -> Result<Option<ChannelDocument>> {
        self.inner
            .channels
            .iter()
            .find(|channel| channel.get("id").and_then(Value::as_str) == Some(channel_id))
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(Error::Json)
    }

    pub(crate) fn channel_documents(&self) -> Result<Vec<ChannelDocument>> {
        let mut channels = self
            .inner
            .channels
            .iter()
            .cloned()
            .map(serde_json::from_value)
            .collect::<std::result::Result<Vec<ChannelDocument>, _>>()
            .map_err(Error::Json)?;
        channels.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        Ok(channels)
    }

    pub(crate) fn search(&self, params: &SearchParams) -> Result<Value> {
        validate_search_params(params)?;
        let parsed = parse_query(&params.q)?;
        if params.phrase_slop.is_some() && parsed.phrases.is_empty() {
            return Err(Error::InvalidInput(
                "phrase_slop requires at least one quoted phrase".to_string(),
            ));
        }
        let fields = query_fields(
            params.query_by.as_deref(),
            params.prioritize_token_position.unwrap_or(true),
        )?;
        let filter = parse_filter(params.filter_by.as_deref())?;
        let excluded_documents =
            self.excluded_documents(&parsed.excluded_terms, &parsed.excluded_phrases, fields)?;
        let constraints = SearchConstraints {
            filter,
            excluded_documents: &excluded_documents,
        };
        if params.q.trim() == "*" || parsed.terms.is_empty() {
            return self.search_all(params, &excluded_documents);
        }
        if !parsed.phrases.is_empty() {
            return self.search_quoted(params, parsed, fields, &excluded_documents);
        }
        let terms = parsed.terms;
        let sequence = parsed.sequence;

        if terms.len() == 1 {
            if filter.is_none()
                && excluded_documents.is_empty()
                && let Some(response) =
                    self.try_stream_broad_single_grouped(params, &terms[0], fields)?
            {
                return Ok(response);
            }
            return self.search_single_token(params, &terms[0], fields, &excluded_documents);
        }

        // Most successful multi-token searches should never materialize the
        // posting list for a high-frequency token. Start with the rarest token
        // and decode later terms only for surviving document identifiers.
        let mut block_cache = BlockCache::default();
        let broad_grouped = if filter.is_none()
            && excluded_documents.is_empty()
            && self.exact_terms_are_broad(&terms)?
        {
            self.try_stream_broad_grouped(params, &terms, fields, &mut block_cache)?
        } else {
            None
        };
        if let Some(BroadGroupedSearch::Complete(response)) = broad_grouped {
            return Ok(response);
        }
        let skip_exact = matches!(broad_grouped, Some(BroadGroupedSearch::Sparse(_)));
        let (mut fast_matches, fast_highlights, broad_sparse_fallback) = match broad_grouped {
            Some(BroadGroupedSearch::Exact(initial)) => (initial.matches, initial.highlights, None),
            Some(BroadGroupedSearch::Sparse(fallback)) => (Vec::new(), Vec::new(), Some(fallback)),
            Some(BroadGroupedSearch::Complete(_)) => unreachable!("returned above"),
            None => {
                let (matches, highlights) =
                    self.exact_prefix_conjunction(&terms, fields, true, filter, &mut block_cache)?;
                (matches, highlights, None)
            }
        };
        retain_not_excluded(&mut fast_matches, &excluded_documents);
        let fast_enough = !skip_exact
            && self.reaches_result_threshold(params, &fast_matches, TYPO_RESULT_THRESHOLD)?;
        if fast_enough {
            self.apply_exact_proximity(
                &terms,
                &sequence,
                fields,
                &mut fast_matches,
                &mut block_cache,
            )?;
            return self.format_matches(params, &fast_highlights, fast_matches, &mut block_cache);
        }

        // The last-token prefix is part of the ordinary query even when the
        // exact conjunction already clears the typo threshold. Typos
        // remain threshold-gated inside this bounded candidate progression.
        // Every expansion remains conjunctive: a document must match one
        // alternative for every retained query token.
        let full_query_candidate = self.best_conjunctive_candidate(
            params,
            &terms,
            fields,
            true,
            CandidateSearch {
                constraints,
                sequence: &sequence,
                initial: Some(InitialConjunction {
                    matches: fast_matches,
                    highlights: fast_highlights,
                }),
                skip_exact,
            },
            &mut block_cache,
        )?;
        match resolve_full_query(full_query_candidate, broad_sparse_fallback) {
            FullQueryResolution::Candidate(candidate) => {
                return self.format_matches(
                    params,
                    &candidate.highlights,
                    candidate.matches,
                    &mut block_cache,
                );
            }
            FullQueryResolution::Fallback(fallback) => return Ok(fallback),
            FullQueryResolution::TokenDrop => {}
        }

        // Drop tokens in retention order, keeping the rest in query order:
        // "why he dropped prisma" falls back to "prisma", never to "why he
        // dropped". Then try retained suffixes, where prefix search remains
        // useful. Bound both ladders so adversarial long queries cannot multiply
        // fuzzy work without limit.
        let retention_order = self.terms_retention_order(&terms)?;
        for retained in (1..terms.len()).rev().take(MAX_TOKEN_DROP_CANDIDATES) {
            let mut kept = retention_order[..retained].to_vec();
            kept.sort_unstable();
            let kept: Vec<String> = kept.into_iter().map(|index| terms[index].clone()).collect();
            if let Some((matches, highlights)) = self.best_conjunctive_candidate(
                params,
                &kept,
                fields,
                false,
                CandidateSearch {
                    constraints,
                    sequence: &kept,
                    initial: None,
                    skip_exact: false,
                },
                &mut block_cache,
            )? {
                return self.format_matches(params, &highlights, matches, &mut block_cache);
            }
        }
        for dropped in 1..terms.len().min(MAX_TOKEN_DROP_CANDIDATES + 1) {
            if let Some((matches, highlights)) = self.best_conjunctive_candidate(
                params,
                &terms[dropped..],
                fields,
                true,
                CandidateSearch {
                    constraints,
                    sequence: &terms[dropped..],
                    initial: None,
                    skip_exact: false,
                },
                &mut block_cache,
            )? {
                return self.format_matches(params, &highlights, matches, &mut block_cache);
            }
        }

        self.format_conjunctive(params, terms, Vec::new())
    }

    fn search_quoted(
        &self,
        params: &SearchParams,
        parsed: ParsedQuery,
        fields: QueryFields,
        excluded_documents: &[u32],
    ) -> Result<Value> {
        let matches = self.exact_conjunction(&parsed.terms, fields)?;
        self.complete_quoted(params, parsed, fields, excluded_documents, matches)
    }

    /// Phrase-filters `matches` and renders them. Shared by the streaming
    /// conjunction and the materialized parity check.
    fn complete_quoted(
        &self,
        params: &SearchParams,
        parsed: ParsedQuery,
        fields: QueryFields,
        excluded_documents: &[u32],
        mut matches: Vec<DocMatch>,
    ) -> Result<Value> {
        retain_not_excluded(&mut matches, excluded_documents);
        let phrase_slop = params.phrase_slop.unwrap_or(0);
        for phrase in &parsed.phrases {
            let targets = self.position_targets(&matches)?;
            let phrase_matches =
                self.phrase_field_matches(phrase, fields, &targets, phrase_slop)?;
            matches = self.retain_position_phrase_matches(matches, &phrase_matches)?;
        }
        self.format_conjunctive(params, parsed.terms, matches)
    }

    fn retain_position_phrase_matches(
        &self,
        matches: Vec<DocMatch>,
        phrase_matches: &PhraseFieldMatches,
    ) -> Result<Vec<DocMatch>> {
        let mut retained = Vec::with_capacity(matches.len());
        for candidate in matches {
            let text_phrase = candidate.matches_text()
                && phrase_matches
                    .documents
                    .binary_search(&candidate.document())
                    .is_ok();
            let record = self.inner.metadata.document(candidate.document())?;
            let title_phrase = phrase_matches.videos.binary_search(&record.video).is_ok();
            if text_phrase || title_phrase {
                retained.push(candidate);
            }
        }
        Ok(retained)
    }

    fn phrase_field_matches(
        &self,
        phrase: &[String],
        fields: QueryFields,
        targets: &PositionTargets,
        slop: u8,
    ) -> Result<PhraseFieldMatches> {
        Ok(PhraseFieldMatches {
            documents: if fields.text {
                self.phrase_ids_for_field(phrase, IndexedField::Text, &targets.documents, slop)?
            } else {
                Vec::new()
            },
            videos: if fields.title {
                self.phrase_ids_for_field(phrase, IndexedField::Title, &targets.videos, slop)?
            } else {
                Vec::new()
            },
        })
    }

    fn phrase_ids_for_field(
        &self,
        phrase: &[String],
        field: IndexedField,
        targets: &[u32],
        slop: u8,
    ) -> Result<Vec<u32>> {
        if slop == 0
            && phrase.len() == 2
            && phrase_bigram_fast_path_enabled()
            && let Some(ids) = self.exact_bigram_phrase_ids(phrase, field, targets)?
        {
            return Ok(ids);
        }
        self.evaluate_positions_for_field(phrase, field, targets, |target, cursors| {
            ordered_phrase_positions_match(cursors, slop).then_some(target)
        })
    }

    /// Document or video ids where `phrase` is an exact adjacent pair.
    ///
    /// `None` means the sidecar does not cover the pair, so the caller must
    /// read positions. `Some` is authoritative, including an empty vec when a
    /// covered pair has no adjacent hits.
    fn exact_bigram_phrase_ids(
        &self,
        phrase: &[String],
        field: IndexedField,
        targets: &[u32],
    ) -> Result<Option<Vec<u32>>> {
        if targets.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let index = match field {
            IndexedField::Text => self.inner.text_bigrams.as_ref(),
            IndexedField::Title => self.inner.title_bigrams.as_ref(),
        };
        let Some(index) = index else {
            return Ok(None);
        };
        let Some(left_term) = phrase.first() else {
            return Ok(None);
        };
        let Some(right_term) = phrase.get(1) else {
            return Ok(None);
        };
        let Some(left) = self.inner.lexicon.lookup(left_term)? else {
            return Ok(None);
        };
        let Some(right) = self.inner.lexicon.lookup(right_term)? else {
            return Ok(None);
        };
        let key = bigram::BigramKey::new(left.term, right.term);
        if !index.covers(key)? {
            return Ok(None);
        }
        let mut postings = Vec::new();
        index.lookup_targets_into(key, targets, &mut postings)?;
        let mut ids = Vec::with_capacity(postings.len());
        for posting in postings {
            ids.push(posting.document);
        }
        Ok(Some(ids))
    }

    fn position_windows_for_field(
        &self,
        terms: &[String],
        field: IndexedField,
        targets: &[u32],
    ) -> Result<Vec<(u32, PositionalWindow)>> {
        self.evaluate_positions_for_field(terms, field, targets, |target, cursors| {
            minimum_position_window_slices(cursors).map(|window| (target, window))
        })
    }

    /// Proximity windows over `terms` and exact ordered-phrase IDs over
    /// `sequence` from one walk of the position streams. `term_slots[i]` is
    /// the index in `sequence` of `terms[i]`.
    fn windows_and_phrases_for_field(
        &self,
        sequence: &[String],
        term_slots: &[usize],
        field: IndexedField,
        targets: &[u32],
    ) -> Result<(PositionWindows, Vec<u32>)> {
        let evaluated =
            self.evaluate_positions_for_field(sequence, field, targets, |target, positions| {
                let term_positions = term_slots
                    .iter()
                    .map(|&slot| positions[slot])
                    .collect::<SmallVec<[&[u32]; MAX_PROXIMITY_TOKENS]>>();
                let window = minimum_position_window_slices(&term_positions);
                let ordered = ordered_phrase_positions_match(positions, 0);
                Some((target, window, ordered))
            })?;
        let windows = evaluated
            .iter()
            .filter_map(|&(target, window, _)| window.map(|window| (target, window)))
            .collect();
        let phrases = evaluated
            .iter()
            .filter_map(|&(target, _, ordered)| ordered.then_some(target))
            .collect();
        Ok((windows, phrases))
    }

    fn position_targets(&self, matches: &[DocMatch]) -> Result<PositionTargets> {
        let mut documents = Vec::with_capacity(matches.len());
        let mut videos = Vec::with_capacity(matches.len());
        for candidate in matches {
            if candidate.matches_text() {
                documents.push(candidate.document());
            }
            videos.push(self.inner.metadata.document(candidate.document())?.video);
        }
        documents.sort_unstable();
        documents.dedup();
        videos.sort_unstable();
        videos.dedup();
        Ok(PositionTargets { documents, videos })
    }

    /// Applies proximity over the distinct `terms` and ordered-phrase evidence
    /// over `sequence`, the query's tokens in order with duplicates.
    fn apply_exact_proximity(
        &self,
        terms: &[String],
        sequence: &[String],
        fields: QueryFields,
        matches: &mut [DocMatch],
        cache: &mut BlockCache,
    ) -> Result<()> {
        if terms.len() < 2 || matches.is_empty() || !exact_proximity_is_bounded(matches.len()) {
            return Ok(());
        }
        if matches.len() <= MAX_DIRECT_POSITION_TARGETS {
            return self
                .apply_exact_proximity_from_documents(terms, sequence, fields, matches, cache);
        }
        // The bigram sidecar proves adjacency of exactly two distinct tokens.
        if sequence == terms && self.try_apply_exact_bigram(terms, fields, matches)? {
            // Schema 7 makes exact adjacency and its earliest offset authoritative for
            // large two-token result sets. Non-adjacent candidates retain their BM25
            // score instead of faulting the complete positional streams back into RAM.
            return Ok(());
        }
        self.apply_exact_proximity_from_postings(terms, sequence, fields, matches)
    }

    fn try_apply_exact_bigram(
        &self,
        terms: &[String],
        fields: QueryFields,
        matches: &mut [DocMatch],
    ) -> Result<bool> {
        if terms.len() != 2 {
            return Ok(false);
        }
        let (Some(text_index), Some(title_index)) =
            (&self.inner.text_bigrams, &self.inner.title_bigrams)
        else {
            return Ok(false);
        };
        let Some(left) = self.inner.lexicon.lookup(&terms[0])? else {
            return Ok(false);
        };
        let Some(right) = self.inner.lexicon.lookup(&terms[1])? else {
            return Ok(false);
        };
        let key = bigram::BigramKey::new(left.term, right.term);
        // The sidecar records the complete eligible-term set independently of
        // observed pairs. For a covered pair, a missing key is therefore proof
        // of no exact adjacency, not a reason to switch ranking algorithms.
        if !text_index.covers(key)? || !title_index.covers(key)? {
            return Ok(false);
        }
        let targets = self.position_targets(matches)?;
        let mut text = Vec::new();
        let mut title = Vec::new();
        if fields.text && !targets.documents.is_empty() {
            text_index.lookup_targets_into(key, &targets.documents, &mut text)?;
        }
        if fields.title && !targets.videos.is_empty() {
            title_index.lookup_targets_into(key, &targets.videos, &mut title)?;
        }
        apply_bigram_proximity(
            matches,
            &self.inner.metadata,
            &text,
            &title,
            fields.prioritize_position,
        )?;
        Ok(true)
    }

    fn apply_exact_proximity_from_postings(
        &self,
        terms: &[String],
        sequence: &[String],
        fields: QueryFields,
        matches: &mut [DocMatch],
    ) -> Result<()> {
        let terms = &terms[..terms.len().min(MAX_PROXIMITY_TOKENS)];
        let sequence = &sequence[..sequence.len().min(MAX_PROXIMITY_TOKENS)];
        let targets = self.position_targets(matches)?;
        let (text_windows, title_windows, ordered_phrases) =
            match sequence_slots_for_terms(terms, sequence) {
                // One walk per field serves both proximity and phrase evidence.
                Some(term_slots) => {
                    let (text_windows, text_phrases) = if fields.text {
                        self.windows_and_phrases_for_field(
                            sequence,
                            &term_slots,
                            IndexedField::Text,
                            &targets.documents,
                        )?
                    } else {
                        (Vec::new(), Vec::new())
                    };
                    let (title_windows, title_phrases) = if fields.title {
                        self.windows_and_phrases_for_field(
                            sequence,
                            &term_slots,
                            IndexedField::Title,
                            &targets.videos,
                        )?
                    } else {
                        (Vec::new(), Vec::new())
                    };
                    let phrases = PhraseFieldMatches {
                        documents: text_phrases,
                        videos: title_phrases,
                    };
                    (text_windows, title_windows, phrases)
                }
                None => (
                    if fields.text {
                        self.position_windows_for_field(
                            terms,
                            IndexedField::Text,
                            &targets.documents,
                        )?
                    } else {
                        Vec::new()
                    },
                    if fields.title {
                        self.position_windows_for_field(
                            terms,
                            IndexedField::Title,
                            &targets.videos,
                        )?
                    } else {
                        Vec::new()
                    },
                    self.phrase_field_matches(sequence, fields, &targets, 0)?,
                ),
            };
        for candidate in matches {
            let text_window = candidate
                .matches_text()
                .then(|| positional_window(&text_windows, candidate.document()))
                .flatten();
            let record = self.inner.metadata.document(candidate.document())?;
            let title_window = positional_window(&title_windows, record.video);
            let ordered = ordered_phrases
                .documents
                .binary_search(&candidate.document())
                .is_ok()
                || ordered_phrases.videos.binary_search(&record.video).is_ok();
            apply_proximity_score(
                candidate,
                text_window,
                title_window,
                terms.len(),
                fields.prioritize_position,
                ordered,
            );
        }
        Ok(())
    }

    fn apply_exact_proximity_from_documents(
        &self,
        terms: &[String],
        sequence: &[String],
        fields: QueryFields,
        matches: &mut [DocMatch],
        cache: &mut BlockCache,
    ) -> Result<()> {
        let terms = &terms[..terms.len().min(MAX_PROXIMITY_TOKENS)];
        let sequence = &sequence[..sequence.len().min(MAX_PROXIMITY_TOKENS)];
        for candidate in matches {
            let (_, video) = self.document_video(candidate.document())?;
            let document = self.document_value(candidate.document(), cache)?;
            let text_summary = if fields.text && candidate.matches_text() {
                document
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|value| positional_summary(value, terms, sequence))
            } else {
                None
            };
            let title_summary = fields
                .title
                .then(|| positional_summary(&video.title, terms, sequence));
            let ordered = text_summary.is_some_and(|summary| summary.ordered)
                || title_summary.is_some_and(|summary| summary.ordered);
            apply_proximity_score(
                candidate,
                text_summary.and_then(|summary| summary.window),
                title_summary.and_then(|summary| summary.window),
                terms.len(),
                fields.prioritize_position,
                ordered,
            );
        }
        Ok(())
    }

    fn evaluate_positions_for_field<T, F>(
        &self,
        terms: &[String],
        field: IndexedField,
        targets: &[u32],
        mut evaluate: F,
    ) -> Result<Vec<T>>
    where
        F: FnMut(u32, &[&[u32]]) -> Option<T>,
    {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let full_positions = &self.inner.full_positions;
        // One cursor per distinct token: a phrase that repeats "the" must not
        // walk that token's complete position stream twice.
        let mut cursors = Vec::with_capacity(terms.len());
        let mut cursor_terms: Vec<&str> = Vec::with_capacity(terms.len());
        let mut slots = Vec::with_capacity(terms.len());
        for term in terms {
            if let Some(slot) = cursor_terms.iter().position(|seen| *seen == term.as_str()) {
                slots.push(slot);
                continue;
            }
            slots.push(cursors.len());
            cursor_terms.push(term);
            let Some(entry) = self.inner.lexicon.lookup(term)? else {
                return Ok(Vec::new());
            };
            let (offset, length, frequency) = match field {
                IndexedField::Text => (entry.text_offset, entry.text_length, entry.text_frequency),
                IndexedField::Title => (
                    entry.title_offset,
                    entry.title_length,
                    entry.title_frequency,
                ),
            };
            if frequency == 0 {
                return Ok(Vec::new());
            }
            let streams = skips::PositionedStreams {
                postings: self.postings_range(offset, length)?,
                first_positions: self.inner.positions.range(entry.term, field)?,
                remaining_positions: full_positions.range(entry.term, field)?,
                expected: frequency,
            };
            let skips = self.inner.skips.get_or_build(
                entry.term,
                field,
                streams,
                self.inner.accelerators.as_ref(),
            );
            cursors.push(PhraseCursor {
                postings: PositionedPostingCursor::new(
                    streams.postings,
                    streams.first_positions,
                    streams.remaining_positions,
                    frequency,
                    skips,
                ),
                id: None,
                positions: Vec::new(),
            });
        }
        let mut output = Vec::new();
        for &target in targets {
            for cursor in &mut cursors {
                if cursor.id.is_none_or(|id| id < target) {
                    cursor.advance_to(target)?;
                }
                if cursor.id.is_none() {
                    return Ok(output);
                }
            }
            if cursors.iter().any(|cursor| cursor.id != Some(target)) {
                continue;
            }
            let positions = slots
                .iter()
                .map(|&slot| cursors[slot].positions.as_slice())
                .collect::<SmallVec<[&[u32]; MAX_PROXIMITY_TOKENS]>>();
            if let Some(value) = evaluate(target, &positions) {
                output.push(value);
            }
        }
        Ok(output)
    }

    fn best_conjunctive_candidate(
        &self,
        params: &SearchParams,
        terms: &[String],
        fields: QueryFields,
        prefix_last: bool,
        mut search: CandidateSearch<'_>,
        block_cache: &mut BlockCache,
    ) -> Result<Option<(Vec<DocMatch>, HighlightGroups)>> {
        let maximum_distance = terms
            .iter()
            .map(|term| bounded_typo_distance(term))
            .max()
            .unwrap_or(0);
        let first_distance = u8::from(search.skip_exact);
        if first_distance > maximum_distance {
            return Ok(None);
        }
        for typo_distance in first_distance..=maximum_distance {
            let (mut matches, highlight_terms) = if typo_distance == 0 {
                match search.initial.take() {
                    Some(initial) => (initial.matches, initial.highlights),
                    None => {
                        self.fuzzy_prefix_conjunction(
                            terms,
                            fields,
                            prefix_last,
                            0,
                            search.constraints.filter,
                            block_cache,
                        )
                    }?,
                }
            } else {
                self.fuzzy_prefix_conjunction(
                    terms,
                    fields,
                    prefix_last,
                    typo_distance,
                    search.constraints.filter,
                    block_cache,
                )?
            };
            retain_not_excluded(&mut matches, search.constraints.excluded_documents);
            let enough = self.reaches_result_threshold(params, &matches, TYPO_RESULT_THRESHOLD)?;
            if enough {
                self.apply_exact_proximity(
                    terms,
                    search.sequence,
                    fields,
                    &mut matches,
                    block_cache,
                )?;
                return Ok(Some((matches, highlight_terms)));
            }
            if typo_distance == maximum_distance {
                let has_complete_exact_match = matches
                    .iter()
                    .any(|candidate| candidate.all_retained_exact());
                let has_sparse_result =
                    self.reaches_result_threshold(params, &matches, DROP_RESULT_THRESHOLD)?;
                return if has_complete_exact_match && has_sparse_result {
                    self.apply_exact_proximity(
                        terms,
                        search.sequence,
                        fields,
                        &mut matches,
                        block_cache,
                    )?;
                    Ok(Some((matches, highlight_terms)))
                } else {
                    Ok(None)
                };
            }
        }
        Ok(None)
    }

    fn exact_term_matches(
        &self,
        terms: &[String],
        fields: QueryFields,
    ) -> Result<Vec<Vec<DocMatch>>> {
        let mut term_matches = Vec::with_capacity(terms.len());
        for (index, term) in terms.iter().enumerate() {
            term_matches.push(self.matches_for_term(term, fields_for_term(fields, index))?);
        }
        Ok(term_matches)
    }

    fn excluded_documents(
        &self,
        terms: &[String],
        phrases: &[Vec<String>],
        fields: QueryFields,
    ) -> Result<Vec<u32>> {
        let mut excluded = if terms.is_empty() {
            Vec::new()
        } else {
            let mut lists = Vec::with_capacity(terms.len());
            for term in terms {
                lists.push(self.matches_for_term(
                    term,
                    QueryFields {
                        prioritize_position: false,
                        exact_mask: 0,
                        ..fields
                    },
                )?);
            }
            union_all(lists)
                .into_iter()
                .map(DocMatch::document)
                .collect()
        };
        for phrase in phrases {
            excluded = union_sorted_ids(excluded, self.excluded_phrase_documents(phrase, fields)?);
        }
        Ok(excluded)
    }

    fn excluded_phrase_documents(
        &self,
        phrase: &[String],
        fields: QueryFields,
    ) -> Result<Vec<u32>> {
        let mut terms = Vec::with_capacity(phrase.len());
        for term in phrase {
            if terms.iter().any(|seen| seen == term) {
                continue;
            }
            terms.push(term.clone());
        }
        // Document identity does not depend on the exact-match bit. Streaming
        // the distinct terms avoids materializing each excluded posting list.
        let candidates = self.exact_conjunction(&terms, fields)?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let targets = self.position_targets(&candidates)?;
        let phrase_matches = self.phrase_field_matches(phrase, fields, &targets, 0)?;
        Ok(self
            .retain_position_phrase_matches(candidates, &phrase_matches)?
            .into_iter()
            .map(DocMatch::document)
            .collect())
    }

    fn format_conjunctive(
        &self,
        params: &SearchParams,
        highlight_terms: Vec<String>,
        matches: Vec<DocMatch>,
    ) -> Result<Value> {
        let mut cache = BlockCache::default();
        let highlight_groups = highlight_terms
            .into_iter()
            .map(|term| vec![term])
            .collect::<HighlightGroups>();
        self.format_matches(params, &highlight_groups, matches, &mut cache)
    }

    fn matches_for_term(&self, term: &str, fields: QueryFields) -> Result<Vec<DocMatch>> {
        let Some(entry) = self.inner.lexicon.lookup(term)? else {
            return Ok(Vec::new());
        };
        self.matches_for_entry(entry, fields)
    }

    fn average_documents_per_video(&self) -> u32 {
        let manifest = &self.inner.manifest;
        manifest.documents.checked_div(manifest.videos).unwrap_or(0)
    }

    /// Documents a term is worth matching in: text documents plus the title
    /// frequency spread over a video's documents, capped at the corpus size.
    fn effective_frequency(&self, entry: TermEntry) -> u32 {
        entry
            .text_frequency
            .saturating_add(
                entry
                    .title_frequency
                    .saturating_mul(self.average_documents_per_video()),
            )
            .min(self.inner.manifest.documents)
    }

    /// The order in which a failed query keeps terms: the first `n` positions
    /// are the `n` terms to retain.
    ///
    /// A query with a common word ("why", "does", "think") is a question, and
    /// its topic word is often last, so it keeps the rarest terms and drops the
    /// most common first; dropping from the right would discard the topic and
    /// keep the filler. A term the lexicon does not know (a typo, or a word no
    /// transcript says) is dropped before any other: no exact match can contain
    /// it, so keeping it would stop every smaller query from being an exact
    /// conjunction. Ties keep query order.
    ///
    /// A query of only uncommon words keeps its leading terms. Its words rarely
    /// share one chunk, and the rarest ones least, so keeping the rarest would
    /// stop at one incidental word.
    fn terms_retention_order(&self, terms: &[String]) -> Result<Vec<usize>> {
        let mut frequencies = Vec::with_capacity(terms.len());
        let mut has_common_term = false;
        // Common words are common in what people say; a word in many titles is
        // not filler, so only transcript frequency decides.
        let common_floor = (self.inner.manifest.documents / COMMON_TERM_DOCUMENT_SHARE)
            .max(COMMON_TERM_MIN_DOCUMENTS);
        for term in terms {
            frequencies.push(match self.inner.lexicon.lookup(term)? {
                Some(entry) => {
                    has_common_term |= entry.text_frequency >= common_floor;
                    self.effective_frequency(entry)
                }
                None => u32::MAX,
            });
        }
        let mut order: Vec<usize> = (0..terms.len()).collect();
        if has_common_term {
            order.sort_by_key(|&index| (frequencies[index], index));
        }
        Ok(order)
    }

    fn matches_for_entry(&self, entry: TermEntry, fields: QueryFields) -> Result<Vec<DocMatch>> {
        let effective_frequency = self.effective_frequency(entry);
        let idf =
            inverse_document_frequency(self.inner.manifest.documents, effective_frequency.max(1));
        let text = if fields.text {
            self.decode_text_postings(entry, idf, fields.prioritize_position, fields.exact_mask)?
        } else {
            Vec::new()
        };
        let title = if fields.title {
            self.decode_title_postings(entry, idf, fields.prioritize_position, fields.exact_mask)?
        } else {
            Vec::new()
        };
        Ok(union_sorted(text, title))
    }

    fn decode_text_postings(
        &self,
        entry: TermEntry,
        idf: f32,
        prioritize_position: bool,
        exact_mask: u8,
    ) -> Result<Vec<DocMatch>> {
        let bytes = self.postings_range(entry.text_offset, entry.text_length)?;
        let position_bytes = prioritize_position
            .then(|| self.inner.positions.range(entry.term, IndexedField::Text))
            .transpose()?;
        let mut matches = Vec::with_capacity(entry.text_frequency as usize);
        let mut cursor = 0_usize;
        let mut position_cursor = 0_usize;
        let mut document = 0_u32;
        while cursor < bytes.len() {
            document = document.saturating_add(read_varint(bytes, &mut cursor, bytes.len())?);
            let frequency = read_varint(bytes, &mut cursor, bytes.len())?;
            let first_position = position_bytes
                .map(|positions| read_varint(positions, &mut position_cursor, positions.len()))
                .transpose()?
                .unwrap_or_default();
            let document_tokens = self.inner.metadata.document_tokens(document)?;
            let score = bm25(
                frequency,
                document_tokens,
                self.inner.manifest.average_document_tokens,
            ) * idf
                * TEXT_QUERY_WEIGHT
                * token_position_multiplier(first_position, prioritize_position);
            matches.push(DocMatch::with_exact_mask(document, score, true, exact_mask));
        }
        if matches.len() != entry.text_frequency as usize
            || position_bytes.is_some_and(|positions| position_cursor != positions.len())
        {
            return Err(Error::Corrupt(
                "text posting/position count does not match lexicon".to_string(),
            ));
        }
        Ok(matches)
    }

    fn decode_title_postings(
        &self,
        entry: TermEntry,
        idf: f32,
        prioritize_position: bool,
        exact_mask: u8,
    ) -> Result<Vec<DocMatch>> {
        let mut matches = Vec::with_capacity(
            entry
                .title_frequency
                .saturating_mul(self.average_documents_per_video()) as usize,
        );
        self.visit_title_postings(entry, prioritize_position, |posting| {
            let score = posting.score(idf, prioritize_position);
            for document in self.video_meta(posting.video)?.documents.iter() {
                matches.push(DocMatch::with_exact_mask(
                    document, score, false, exact_mask,
                ));
            }
            Ok(())
        })?;
        matches.sort_unstable_by_key(|candidate| candidate.document());
        Ok(matches)
    }

    /// Visits each title posting of `entry`, then checks the posting and
    /// position counts against the lexicon. Visited videos are in bounds.
    fn visit_title_postings(
        &self,
        entry: TermEntry,
        prioritize_position: bool,
        mut visit: impl FnMut(TitlePosting) -> Result<()>,
    ) -> Result<()> {
        let bytes = self.postings_range(entry.title_offset, entry.title_length)?;
        let position_bytes = prioritize_position
            .then(|| self.inner.positions.range(entry.term, IndexedField::Title))
            .transpose()?;
        let (mut cursor, mut position_cursor) = (0_usize, 0_usize);
        let (mut video, mut postings) = (0_u32, 0_u32);
        while cursor < bytes.len() {
            video = video.saturating_add(read_varint(bytes, &mut cursor, bytes.len())?);
            let frequency = read_varint(bytes, &mut cursor, bytes.len())?;
            let first_position = position_bytes
                .map(|positions| read_varint(positions, &mut position_cursor, positions.len()))
                .transpose()?
                .unwrap_or_default();
            if video as usize >= self.inner.videos.len() {
                return Err(Error::Corrupt(
                    "title posting video is out of bounds".to_string(),
                ));
            }
            visit(TitlePosting {
                video,
                frequency,
                first_position,
            })?;
            postings = postings.saturating_add(1);
        }
        if postings != entry.title_frequency
            || position_bytes.is_some_and(|positions| position_cursor != positions.len())
        {
            return Err(Error::Corrupt(
                "title posting/position count does not match lexicon".to_string(),
            ));
        }
        Ok(())
    }

    /// Documents whose video title contains `entry`. Title postings name
    /// videos; each video contributes its whole document run.
    fn title_document_count(&self, entry: TermEntry) -> Result<u64> {
        let mut documents = 0_u64;
        self.visit_title_postings(entry, false, |posting| {
            let video_index = usize::try_from(posting.video)
                .map_err(|_| Error::Corrupt("title posting video is out of bounds".to_string()))?;
            let video = self.inner.videos.get(video_index).ok_or_else(|| {
                Error::Corrupt("title posting video is out of bounds".to_string())
            })?;
            let count = u64::try_from(video.documents.len()).unwrap_or(u64::MAX);
            documents = documents.saturating_add(count);
            Ok(())
        })?;
        Ok(documents)
    }

    fn postings_range(&self, offset: usize, length: usize) -> Result<&[u8]> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| Error::Corrupt("postings range overflows".to_string()))?;
        self.inner
            .postings
            .bytes()
            .get(offset..end)
            .ok_or_else(|| Error::Corrupt("postings range extends beyond file".to_string()))
    }

    fn fuzzy_alternatives(
        &self,
        term: &str,
        fields: QueryFields,
        maximum_distance: u8,
        exact_distance: Option<u8>,
        prefix_only: bool,
    ) -> Result<(Vec<DocMatch>, Vec<String>)> {
        let mut alternatives = Vec::new();
        let mut highlight_terms = Vec::new();
        let candidates = self.inner.fuzzy.candidates(
            term,
            maximum_distance,
            MAX_FUZZY_TERMS_PER_DISTANCE,
            true,
            fields.text,
            fields.title,
        )?;
        for FuzzyCandidate {
            term: term_id,
            distance,
            exact,
        } in candidates
        {
            if exact
                || (prefix_only && distance != 0)
                || (!prefix_only && exact_distance.is_some_and(|expected| distance != expected))
            {
                continue;
            }
            let (candidate, entry) = self.inner.lexicon.entry_at(term_id as usize)?;
            // Edit distance already supplies the fallback's relevance demotion.
            // Avoid decoding a second posting stream for every fuzzy candidate.
            let mut matches = self.matches_for_entry(
                entry,
                QueryFields {
                    prioritize_position: false,
                    exact_mask: 0,
                    ..fields
                },
            )?;
            let score_multiplier = match distance {
                0 => 0.9,
                1 => 0.65,
                _ => 0.4,
            };
            for matched in &mut matches {
                matched.score *= score_multiplier;
            }
            alternatives.push(matches);
            highlight_terms.push(candidate.to_string());
        }
        Ok((union_all(alternatives), highlight_terms))
    }

    fn try_stream_broad_grouped(
        &self,
        params: &SearchParams,
        terms: &[String],
        fields: QueryFields,
        cache: &mut BlockCache,
    ) -> Result<Option<BroadGroupedSearch>> {
        if params.group_by.as_deref() != Some("video_id") || terms.len() < 2 {
            return Ok(None);
        }
        let (mut plans, highlights) = self.conjunction_plans(terms, fields, true, 0)?;
        plans.sort_unstable_by_key(|plan| plan.estimated_documents);
        if !conjunction::is_broad_plan_set(&plans) {
            return Ok(None);
        }

        let hits_per_group = hits_per_group(params);
        let full_exact_mask = plans.iter().fold(0, |mask, plan| mask | plan.exact_mask());
        // Schema 9 answers a complete broad search without scoring every
        // match; the other dispositions keep the scan below.
        if let Some(order) = broad_fast::accelerated_group_order(params.sort_by.as_deref())
            && let Some(analysis) = self.analyze_broad_plans(&plans, order)?
            && matches!(
                broad_grouped_disposition(analysis.totals.documents, analysis.totals.found),
                BroadGroupedDisposition::Complete
            )
            && let Some(response) = self.accelerated_broad_page(
                params,
                &plans,
                &analysis,
                order,
                &highlights,
                hits_per_group,
                full_exact_mask,
                cache,
            )?
        {
            return Ok(Some(BroadGroupedSearch::Complete(response)));
        }
        let partitions = self.scan_document_partitions(|range| {
            let mut groups = self.empty_group_slots();
            let mut documents = 0_usize;
            let mut exact_matches = Vec::new();
            self.visit_plan_conjunction_range(&plans, range, |candidate, record| {
                documents = documents.saturating_add(1);
                if documents <= MAX_EXACT_PROXIMITY_MATCHES {
                    exact_matches.push(candidate);
                } else if documents == MAX_EXACT_PROXIMITY_MATCHES + 1 {
                    exact_matches.clear();
                    exact_matches.shrink_to_fit();
                }
                self.record_group_match_values(
                    &mut groups,
                    candidate,
                    record.video,
                    record.t_start_ms,
                    hits_per_group,
                    Some(full_exact_mask),
                )
            })?;
            Ok((groups, documents, exact_matches))
        })?;
        let mut groups = self.empty_group_slots();
        let mut documents = 0_usize;
        let mut exact_matches = Vec::new();
        for (partition_groups, partition_documents, partition_matches) in partitions {
            partition::merge_disjoint_groups(&mut groups, partition_groups)?;
            documents = documents.saturating_add(partition_documents);
            if documents <= MAX_EXACT_PROXIMITY_MATCHES {
                exact_matches.extend(partition_matches);
            } else {
                exact_matches = Vec::new();
            }
        }
        let found = groups.iter().flatten().count();
        match broad_grouped_disposition(documents, found) {
            BroadGroupedDisposition::PreserveExact => {
                return Ok(Some(BroadGroupedSearch::Exact(InitialConjunction {
                    matches: exact_matches,
                    highlights,
                })));
            }
            BroadGroupedDisposition::SparseFallback => {
                return self
                    .format_group_slots(params, &highlights, groups, cache)
                    .map(BroadGroupedSearch::Sparse)
                    .map(Some);
            }
            BroadGroupedDisposition::Complete => {}
        }
        self.format_group_slots(params, &highlights, groups, cache)
            .map(BroadGroupedSearch::Complete)
            .map(Some)
    }

    fn try_stream_broad_single_grouped(
        &self,
        params: &SearchParams,
        term: &str,
        fields: QueryFields,
    ) -> Result<Option<Value>> {
        if params.group_by.as_deref() != Some("video_id") {
            return Ok(None);
        }
        let terms = [term.to_string()];
        let (plans, highlights) = self.conjunction_plans(&terms, fields, true, 0)?;
        let [plan] = plans.as_slice() else {
            return Ok(None);
        };
        if plan.estimated_documents < conjunction::STREAMING_CONJUNCTION_MIN_DOCUMENTS {
            return Ok(None);
        }

        let hits_per_group = hits_per_group(params);
        let dominant_exact_mask = plan.exact_mask();
        if let Some(order) = broad_fast::accelerated_group_order(params.sort_by.as_deref())
            && let Some(analysis) = self.analyze_broad_plans(&plans, order)?
        {
            if analysis.totals.found < TYPO_RESULT_THRESHOLD {
                return Ok(None);
            }
            let mut cache = BlockCache::default();
            if let Some(response) = self.accelerated_broad_page(
                params,
                &plans,
                &analysis,
                order,
                &highlights,
                hits_per_group,
                dominant_exact_mask,
                &mut cache,
            )? {
                return Ok(Some(response));
            }
        }
        let partitions = self.scan_document_partitions(|range| {
            let mut groups = self.empty_group_slots();
            self.visit_term_plan_range(plan, range, |candidate, record| {
                self.record_group_match_values(
                    &mut groups,
                    candidate,
                    record.video,
                    record.t_start_ms,
                    hits_per_group,
                    Some(dominant_exact_mask),
                )
            })?;
            Ok(groups)
        })?;
        let mut groups = self.empty_group_slots();
        for partition_groups in partitions {
            partition::merge_disjoint_groups(&mut groups, partition_groups)?;
        }
        if groups.iter().flatten().count() < TYPO_RESULT_THRESHOLD {
            return Ok(None);
        }

        let mut cache = BlockCache::default();
        self.format_group_slots(params, &highlights, groups, &mut cache)
            .map(Some)
    }

    fn empty_group_slots(&self) -> Vec<Option<VideoMatches>> {
        let mut groups = Vec::new();
        groups.resize_with(self.inner.videos.len(), || None);
        groups
    }

    fn record_group_match_values(
        &self,
        groups: &mut [Option<VideoMatches>],
        candidate: DocMatch,
        video: u32,
        t_start_ms: u32,
        hits_per_group: usize,
        dominant_exact_mask: Option<u8>,
    ) -> Result<()> {
        let slot = groups
            .get_mut(video as usize)
            .ok_or_else(|| Error::Corrupt("document video is out of bounds".to_string()))?;
        let group = slot.get_or_insert_with(|| VideoMatches {
            video,
            score: candidate.score,
            exact_tokens: candidate.exact_tokens(),
            exact_mask: candidate.exact_mask(),
            ordered_phrase: candidate.ordered_phrase(),
            moments: MomentCounter::default(),
            documents: SmallVec::new(),
        });
        if candidate.matches_text() {
            group.moments.record(t_start_ms);
        }
        if dominant_exact_mask.is_some_and(|mask| {
            candidate.exact_mask() != mask
                && group.exact_mask == mask
                && group.documents.len() == hits_per_group
                && group
                    .documents
                    .last()
                    .is_some_and(|document| document.exact_mask() == mask)
        }) {
            return Ok(());
        }
        let candidate_rank = (
            candidate.exact_tokens(),
            candidate.exact_mask(),
            candidate.ordered_phrase(),
            candidate.score,
        );
        let group_rank = (
            group.exact_tokens,
            group.exact_mask,
            group.ordered_phrase,
            group.score,
        );
        if candidate_rank.0 > group_rank.0
            || (candidate_rank.0 == group_rank.0 && candidate_rank.1 > group_rank.1)
            || (candidate_rank.0 == group_rank.0
                && candidate_rank.1 == group_rank.1
                && candidate_rank.2
                && !group_rank.2)
            || (candidate_rank.0 == group_rank.0
                && candidate_rank.1 == group_rank.1
                && candidate_rank.2 == group_rank.2
                && candidate_rank.3 > group_rank.3)
        {
            group.exact_tokens = candidate_rank.0;
            group.exact_mask = candidate_rank.1;
            group.ordered_phrase = candidate_rank.2;
            group.score = candidate_rank.3;
        }
        retain_best_document(&mut group.documents, candidate, hits_per_group);
        Ok(())
    }

    fn format_group_slots(
        &self,
        params: &SearchParams,
        highlight_groups: &[Vec<String>],
        groups: Vec<Option<VideoMatches>>,
        cache: &mut BlockCache,
    ) -> Result<Value> {
        let found = groups.iter().flatten().count();
        let total_moments = groups
            .iter()
            .flatten()
            .map(visible_group_moments)
            .sum::<usize>();
        let mut groups = groups.into_iter().flatten().collect::<Vec<_>>();
        let (offset, limit) = result_window(params);
        self.sort_group_window(
            &mut groups,
            params.sort_by.as_deref(),
            offset.saturating_add(limit),
        );
        let page = groups.into_iter().skip(offset).take(limit).collect();
        self.format_group_page(found, total_moments, page, highlight_groups, cache)
    }

    /// Formats one page of groups, already in response order.
    fn format_group_page(
        &self,
        found: usize,
        total_moments: usize,
        page: Vec<VideoMatches>,
        highlight_groups: &[Vec<String>],
        cache: &mut BlockCache,
    ) -> Result<Value> {
        let mut grouped_hits = Vec::with_capacity(page.len());
        for mut group in page {
            let group_found = visible_group_moments(&group);
            group.documents.sort_unstable_by(descending_doc_score);
            let video_id = self.inner.videos[group.video as usize].id.clone();
            let mut hits = Vec::with_capacity(group.documents.len());
            for document in group.documents {
                hits.push(self.hit_value(document.document(), highlight_groups, cache)?);
            }
            grouped_hits.push(json_object([
                ("group_key", json!([video_id])),
                ("found", json!(group_found)),
                ("hits", Value::Array(hits)),
            ]));
        }
        Ok(json_object([
            ("found", json!(found)),
            ("total_moments", json!(total_moments)),
            ("out_of", json!(self.inner.manifest.documents)),
            ("grouped_hits", Value::Array(grouped_hits)),
        ]))
    }

    fn format_matches(
        &self,
        params: &SearchParams,
        highlight_groups: &[Vec<String>],
        matches: Vec<DocMatch>,
        cache: &mut BlockCache,
    ) -> Result<Value> {
        if params.group_by.as_deref() != Some("video_id") {
            return self.format_ungrouped(params, highlight_groups, matches, cache);
        }

        let hits_per_group = hits_per_group(params);
        let filter = parse_filter(params.filter_by.as_deref())?;
        // Video identifiers are dense generation-local integers. A direct slot
        // table avoids hashing every matching transcript chunk on broad queries.
        let mut groups = self.empty_group_slots();
        for candidate in matches {
            let (record, video) = self.document_video(candidate.document())?;
            if !video_matches_filter(video, filter) {
                continue;
            }
            self.record_group_match_values(
                &mut groups,
                candidate,
                record.video,
                record.t_start_ms,
                hits_per_group,
                None,
            )?;
        }
        self.format_group_slots(params, highlight_groups, groups, cache)
    }

    fn format_ungrouped(
        &self,
        params: &SearchParams,
        highlight_groups: &[Vec<String>],
        matches: Vec<DocMatch>,
        cache: &mut BlockCache,
    ) -> Result<Value> {
        let filter = parse_filter(params.filter_by.as_deref())?;
        let mut filtered = Vec::with_capacity(matches.len());
        let mut moment_counts = HashMap::<u32, MomentCounter>::new();
        for candidate in matches {
            let (record, video) = self.document_video(candidate.document())?;
            if video_matches_filter(video, filter) {
                if candidate.matches_text() {
                    moment_counts
                        .entry(record.video)
                        .or_default()
                        .record(record.t_start_ms);
                } else {
                    moment_counts.entry(record.video).or_default();
                }
                filtered.push(candidate);
            }
        }
        let total_moments = moment_counts
            .values()
            .map(MomentCounter::visible)
            .sum::<usize>();
        let mut matches = filtered;
        matches.sort_unstable_by(|left, right| {
            let left_video = self.video_for_document(left.document());
            let right_video = self.video_for_document(right.document());
            match (left_video, right_video) {
                (Some(left_video), Some(right_video)) => compare_video_sort(
                    left_video,
                    RelevanceRank {
                        score: left.score,
                        exact_tokens: left.exact_tokens(),
                        exact_mask: left.exact_mask(),
                        ordered_phrase: left.ordered_phrase(),
                    },
                    right_video,
                    RelevanceRank {
                        score: right.score,
                        exact_tokens: right.exact_tokens(),
                        exact_mask: right.exact_mask(),
                        ordered_phrase: right.ordered_phrase(),
                    },
                    params.sort_by.as_deref(),
                    &self.inner.manifest,
                )
                .then_with(|| left.document().cmp(&right.document())),
                _ => left.document().cmp(&right.document()),
            }
        });
        let found = matches.len();
        let (offset, limit) = result_window(params);
        let mut hits = Vec::with_capacity(limit.min(matches.len()));
        for candidate in matches.into_iter().skip(offset).take(limit) {
            hits.push(self.hit_value(candidate.document(), highlight_groups, cache)?);
        }
        Ok(json_object([
            ("found", json!(found)),
            ("total_moments", json!(total_moments)),
            ("out_of", json!(self.inner.manifest.documents)),
            ("hits", Value::Array(hits)),
        ]))
    }

    fn sort_group_window(
        &self,
        groups: &mut [VideoMatches],
        sort_by: Option<&str>,
        required: usize,
    ) {
        let compare = |left: &VideoMatches, right: &VideoMatches| {
            let left_video = &self.inner.videos[left.video as usize];
            let right_video = &self.inner.videos[right.video as usize];
            compare_video_sort(
                left_video,
                RelevanceRank {
                    score: left.score,
                    exact_tokens: left.exact_tokens,
                    exact_mask: left.exact_mask,
                    ordered_phrase: left.ordered_phrase,
                },
                right_video,
                RelevanceRank {
                    score: right.score,
                    exact_tokens: right.exact_tokens,
                    exact_mask: right.exact_mask,
                    ordered_phrase: right.ordered_phrase,
                },
                sort_by,
                &self.inner.manifest,
            )
        };
        let required = required.min(groups.len());
        if required == 0 {
            return;
        }
        if required < groups.len() {
            groups.select_nth_unstable_by(required, &compare);
        }
        groups[..required].sort_unstable_by(compare);
    }

    fn search_all(&self, params: &SearchParams, excluded_documents: &[u32]) -> Result<Value> {
        let filter = parse_filter(params.filter_by.as_deref())?;
        let (offset, limit) = result_window(params);
        let mut cache = BlockCache::default();
        if params.group_by.as_deref() == Some("video_id") {
            let mut videos =
                self.inner
                    .videos
                    .iter()
                    .enumerate()
                    .filter(|(_, video)| {
                        video_matches_filter(video, filter)
                            && video.documents.iter().any(|document| {
                                excluded_documents.binary_search(&document).is_err()
                            })
                    })
                    .map(|(index, _)| index as u32)
                    .collect::<Vec<_>>();
            videos.sort_unstable_by(|left, right| {
                let left = &self.inner.videos[*left as usize];
                let right = &self.inner.videos[*right as usize];
                compare_video_sort(
                    left,
                    RelevanceRank::default(),
                    right,
                    RelevanceRank::default(),
                    params
                        .sort_by
                        .as_deref()
                        .or(Some("published_at_timestamp:desc")),
                    &self.inner.manifest,
                )
            });
            let found = videos.len();
            let hits_per_group = hits_per_group(params);
            let mut grouped_hits = Vec::with_capacity(limit.min(videos.len()));
            for video_id in videos.into_iter().skip(offset).take(limit) {
                let video = &self.inner.videos[video_id as usize];
                let mut hits = Vec::with_capacity(hits_per_group);
                for document in video
                    .documents
                    .iter()
                    .filter(|document| excluded_documents.binary_search(document).is_err())
                    .take(hits_per_group)
                {
                    hits.push(self.hit_value(document, &[], &mut cache)?);
                }
                grouped_hits.push(json_object([
                    ("group_key", json!([video.id])),
                    ("found", json!(1)),
                    ("hits", Value::Array(hits)),
                ]));
            }
            return Ok(json_object([
                ("found", json!(found)),
                ("total_moments", json!(found)),
                ("out_of", json!(self.inner.manifest.documents)),
                ("grouped_hits", Value::Array(grouped_hits)),
            ]));
        }

        let mut documents = (0..self.inner.manifest.documents)
            .filter(|document| {
                excluded_documents.binary_search(document).is_err()
                    && self
                        .video_for_document(*document)
                        .is_some_and(|video| video_matches_filter(video, filter))
            })
            .collect::<Vec<_>>();
        documents.sort_unstable_by(|left, right| {
            let left_video = self.video_for_document(*left);
            let right_video = self.video_for_document(*right);
            match (left_video, right_video) {
                (Some(left_video), Some(right_video)) => compare_video_sort(
                    left_video,
                    RelevanceRank::default(),
                    right_video,
                    RelevanceRank::default(),
                    params
                        .sort_by
                        .as_deref()
                        .or(Some("published_at_timestamp:desc")),
                    &self.inner.manifest,
                )
                .then_with(|| left.cmp(right)),
                _ => left.cmp(right),
            }
        });
        let found = documents.len();
        let mut hits = Vec::with_capacity(limit.min(documents.len()));
        for document in documents.into_iter().skip(offset).take(limit) {
            hits.push(self.hit_value(document, &[], &mut cache)?);
        }
        Ok(json_object([
            ("found", json!(found)),
            ("total_moments", json!(found)),
            ("out_of", json!(self.inner.manifest.documents)),
            ("hits", Value::Array(hits)),
        ]))
    }

    /// Returns a document's metadata record and the video it belongs to.
    #[inline]
    /// A video's metadata; an ID outside the video table is corruption.
    fn video_meta(&self, video: u32) -> Result<&VideoMeta> {
        usize::try_from(video)
            .ok()
            .and_then(|video| self.inner.videos.get(video))
            .ok_or_else(|| Error::Corrupt("video ID is outside the video table".to_string()))
    }

    fn document_video(&self, document: u32) -> Result<(DocumentRecord, &VideoMeta)> {
        let record = self.inner.metadata.document(document)?;
        let video = self
            .inner
            .videos
            .get(record.video as usize)
            .ok_or_else(|| Error::Corrupt("document video is out of bounds".to_string()))?;
        Ok((record, video))
    }

    fn video_for_document(&self, document: u32) -> Option<&VideoMeta> {
        self.inner
            .metadata
            .document(document)
            .ok()
            .and_then(|record| self.inner.videos.get(record.video as usize))
    }

    fn hit_value(
        &self,
        document: u32,
        highlight_groups: &[Vec<String>],
        cache: &mut BlockCache,
    ) -> Result<Value> {
        let mut source = self.document_value(document, cache)?;
        if let Some(video) = self.video_for_document(document)
            && let Some(object) = source.as_object_mut()
        {
            object.insert("view_count".to_string(), json!(video.view_count));
            object.insert("like_count".to_string(), json!(video.like_count));
            object.insert("comment_count".to_string(), json!(video.comment_count));
        }
        let mut highlights = Vec::with_capacity(2);
        if let Some(text) = source.get("text").and_then(Value::as_str)
            && let Some(snippet) =
                highlighted_snippet(text, &matched_highlight_terms(text, highlight_groups), 360)
        {
            highlights.push(json!({ "field": "text", "snippet": snippet }));
        }
        if let Some(title) = source.get("title").and_then(Value::as_str)
            && let Some(snippet) = highlighted_snippet(
                title,
                &matched_highlight_terms(title, highlight_groups),
                180,
            )
        {
            highlights.push(json!({ "field": "title", "snippet": snippet }));
        }
        Ok(json_object([
            ("document", source),
            ("highlights", Value::Array(highlights)),
        ]))
    }

    fn document_value(&self, document: u32, cache: &mut BlockCache) -> Result<Value> {
        Ok(serde_json::from_slice(
            self.document_bytes(document, cache)?,
        )?)
    }

    /// A moment's `text`, borrowed from its decoded block where it has no
    /// escapes. Parses only that field; a document the narrow parse rejects
    /// (a non-string or repeated `text`) is read in full as before.
    fn document_text<'c>(
        &self,
        document: u32,
        cache: &'c mut BlockCache,
    ) -> Result<Option<std::borrow::Cow<'c, str>>> {
        #[derive(Deserialize)]
        struct TextField<'a> {
            #[serde(borrow, default)]
            text: Option<std::borrow::Cow<'a, str>>,
        }
        let bytes = self.document_bytes(document, cache)?;
        if let Ok(field) = serde_json::from_slice::<TextField<'_>>(bytes) {
            return Ok(field.text);
        }
        let value: Value = serde_json::from_slice(bytes)?;
        Ok(value
            .get("text")
            .and_then(Value::as_str)
            .map(|text| std::borrow::Cow::Owned(text.to_string())))
    }

    fn document_bytes<'c>(&self, document: u32, cache: &'c mut BlockCache) -> Result<&'c [u8]> {
        let record = self.inner.metadata.document(document)?;
        if let std::collections::hash_map::Entry::Vacant(entry) = cache.blocks.entry(record.block) {
            let block = self.inner.metadata.block(record.block)?;
            let start = block.offset as usize;
            let end = start
                .checked_add(block.compressed_length as usize)
                .ok_or_else(|| Error::Corrupt("document block range overflows".to_string()))?;
            let compressed = self
                .inner
                .documents
                .bytes()
                .get(start..end)
                .ok_or_else(|| Error::Corrupt("document block extends beyond file".to_string()))?;
            let decompressor = match &mut cache.decompressor {
                Some(decompressor) => decompressor,
                slot => slot.insert(zstd::bulk::Decompressor::new()?),
            };
            // The output is allocated once at its recorded size; a frame that
            // decodes to more than that fails here instead of growing it.
            let uncompressed_length = usize::try_from(block.uncompressed_length)
                .map_err(|_| Error::Corrupt("document block is too large".to_string()))?;
            let mut decoded = Vec::with_capacity(uncompressed_length);
            decompressor.decompress_to_buffer(compressed, &mut decoded)?;
            if decoded.len() != uncompressed_length {
                return Err(Error::Corrupt(
                    "document block length does not match metadata".to_string(),
                ));
            }
            entry.insert(decoded);
        }
        let block = &cache.blocks[&record.block];
        let start = record.offset as usize;
        let end = start
            .checked_add(record.length as usize)
            .ok_or_else(|| Error::Corrupt("document range overflows".to_string()))?;
        block
            .get(start..end)
            .ok_or_else(|| Error::Corrupt("document extends beyond decoded block".to_string()))
    }

    pub(crate) fn search_channels(&self, params: &SearchParams) -> Result<Value> {
        validate_channel_search_params(params)?;
        let query = params.q.trim().to_ascii_lowercase();
        let mut channels = self
            .inner
            .channels
            .iter()
            .filter(|channel| {
                query == "*"
                    || ["name", "handle"].iter().any(|field| {
                        channel
                            .get(field)
                            .and_then(Value::as_str)
                            .is_some_and(|value| value.to_ascii_lowercase().contains(&query))
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        channels.sort_by(|left, right| {
            left.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(right.get("name").and_then(Value::as_str).unwrap_or(""))
        });
        let found = channels.len();
        let (offset, limit) = result_window(params);
        let hits = channels
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|document| json!({ "document": document }))
            .collect::<Vec<_>>();
        Ok(json!({ "found": found, "out_of": found, "hits": hits }))
    }
}

const fn exact_proximity_is_bounded(matches: usize) -> bool {
    matches <= MAX_EXACT_PROXIMITY_MATCHES
}

impl VideoMeta {
    fn belongs_to(&self, channel_id: &str) -> bool {
        channel_ids_equal(&self.youtuber_id, channel_id)
            || (self.youtuber_id.is_empty()
                && self
                    .handle
                    .trim_start_matches('@')
                    .eq_ignore_ascii_case(channel_id))
    }
}
