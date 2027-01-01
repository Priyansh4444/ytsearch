//! Moves a generation to the current schema, and proves nothing changed.
//!
//! Publication always rebuilds from the corpus, so production never needs this
//! to migrate. It exists to check a schema before it ships: a generation holds
//! its own corpus, so one built by an older release can be built again and the
//! two compared fact by fact. It also converts an index whose corpus is gone.

use super::{
    BlockCache, DOCUMENTS_FILE, GENERATION_FILES, IndexedField, LEXICON_FILE, METADATA_FILE,
    Manifest, POSITIONS_FILE, POSTINGS_FILE, PostingList, RawSearchEngine, TermEntry, VIDEOS_FILE,
    accelerators, bigram, builder, partition, skips::build_skip_entries,
};
use crate::{Error, Result};
use serde::Serialize;
use std::path::Path;

/// Files whose encoding depends on the schema. All others must be identical.
const REENCODED_FILES: [&str; 9] = [
    VIDEOS_FILE,
    LEXICON_FILE,
    POSTINGS_FILE,
    POSITIONS_FILE,
    DOCUMENTS_FILE,
    METADATA_FILE,
    accelerators::ACCELERATORS_FILE,
    bigram::TEXT_BIGRAM_FILE,
    bigram::TITLE_BIGRAM_FILE,
];
/// Bounds the decoded blocks held at once.
const DOCUMENTS_PER_CACHE: u32 = 4_096;

#[derive(Debug, Serialize)]
pub struct ReencodeReport {
    documents: u32,
    terms: u32,
    postings: u64,
    source_schema: u8,
    source_bytes: u64,
    schema: u8,
    bytes: u64,
}

/// Builds the corpus of `source` into `output` and compares the two.
///
/// # Errors
///
/// Fails if `source` does not open, `output` cannot be built, or the two differ.
pub fn reencode_generation(source: &Path, output: &Path) -> Result<ReencodeReport> {
    let source = RawSearchEngine::open(source)?;
    let config = accelerators::AcceleratorConfig::PRODUCTION;
    let (output, postings) = reencode(&source, output, config)?;
    Ok(ReencodeReport {
        documents: output.inner.manifest.documents,
        terms: output.inner.manifest.terms,
        postings,
        source_schema: source.inner.manifest.schema_version,
        source_bytes: source.inner.index_bytes,
        schema: output.inner.manifest.schema_version,
        bytes: output.inner.index_bytes,
    })
}

/// Returns the new generation and the number of postings compared. `config`
/// must be what the source's accelerators were built with.
pub(super) fn reencode(
    source: &RawSearchEngine,
    output: &Path,
    config: accelerators::AcceleratorConfig,
) -> Result<(RawSearchEngine, u64)> {
    let mut cache = BlockCache::default();
    let lines = (0..source.inner.manifest.documents).map(|document| {
        if document.is_multiple_of(DOCUMENTS_PER_CACHE) {
            cache = BlockCache::default();
        }
        source.document_json(document, &mut cache)
    });
    builder::build_index_from_lines(lines, source.inner.channels.clone(), output)?;
    if source.inner.manifest.is_accelerated() {
        accelerators::add_accelerators(output, config)?;
    }
    let output = RawSearchEngine::open(output)?;
    let postings = same_generation(source, &output)?;
    Ok((output, postings))
}

fn same<T: PartialEq>(left: &T, right: &T, what: impl FnOnce() -> String) -> Result<()> {
    if left == right {
        Ok(())
    } else {
        Err(Error::Corrupt(format!("generations differ in {}", what())))
    }
}

/// Fails at the first fact two generations do not share. Returns the number of
/// postings compared.
pub(super) fn same_generation(left: &RawSearchEngine, right: &RawSearchEngine) -> Result<u64> {
    let (a, b) = (&left.inner, &right.inner);
    same(&a.manifest.facts(), &b.manifest.facts(), || {
        "their manifests".to_string()
    })?;
    for name in GENERATION_FILES {
        if !REENCODED_FILES.contains(&name) {
            let digest =
                |manifest: &Manifest| manifest.files.get(name).map(|file| file.blake3.clone());
            same(&digest(&a.manifest), &digest(&b.manifest), || {
                name.to_string()
            })?;
        }
    }
    for (index, (a, b)) in a.videos.iter().zip(&b.videos).enumerate() {
        same(a, b, || format!("video {index}"))?;
    }
    let mut postings = 0_u64;
    for index in 0..a.lexicon.count {
        let (term, a) = a.lexicon.entry_at(index)?;
        let (other, b) = b.lexicon.entry_at(index)?;
        same(&term, &other, || format!("term {index}"))?;
        for field in [IndexedField::Text, IndexedField::Title] {
            let compared = same_postings(
                left.inner.postings(a, field)?,
                right.inner.postings(b, field)?,
                || format!("the {field:?} postings of {term:?}"),
            )?;
            postings = compared.saturating_add(postings);
        }
        same(&left.checked_bounds(a)?, &right.checked_bounds(b)?, || {
            format!("the accelerators of {term:?}")
        })?;
    }
    for (a, b) in [
        (&a.text_bigrams, &b.text_bigrams),
        (&a.title_bigrams, &b.title_bigrams),
    ] {
        match (a, b) {
            (Some(a), Some(b)) => a.same_facts(b)?,
            (None, None) => {}
            _ => {
                return Err(Error::Corrupt(
                    "only one generation has bigrams".to_string(),
                ));
            }
        }
    }
    same_documents(left, right)?;
    Ok(postings)
}

fn same_postings(
    left: PostingList<'_>,
    right: PostingList<'_>,
    what: impl Fn() -> String,
) -> Result<u64> {
    let (mut a, mut b) = (left.cursor(), right.cursor());
    loop {
        let id = a.next()?;
        same(&id, &b.next()?, &what)?;
        if id.is_none() {
            return Ok(u64::from(a.decoded()));
        }
        same(
            &(a.frequency()?, a.first_position()?),
            &(b.frequency()?, b.first_position()?),
            &what,
        )?;
    }
}

/// Compares every document's record and response fields, on every core.
fn same_documents(left: &RawSearchEngine, right: &RawSearchEngine) -> Result<()> {
    let documents = left.inner.manifest.documents;
    let next = std::sync::atomic::AtomicU32::new(0);
    let compare = || -> Result<()> {
        loop {
            let start = next.fetch_add(DOCUMENTS_PER_CACHE, std::sync::atomic::Ordering::Relaxed);
            if start >= documents {
                return Ok(());
            }
            let (mut left_cache, mut right_cache) = (BlockCache::default(), BlockCache::default());
            for document in start..documents.min(start.saturating_add(DOCUMENTS_PER_CACHE)) {
                same(
                    &(
                        left.inner.metadata.document(document)?,
                        left.inner.metadata.document_tokens(document)?,
                        left.document_value(document, &mut left_cache)?,
                    ),
                    &(
                        right.inner.metadata.document(document)?,
                        right.inner.metadata.document_tokens(document)?,
                        right.document_value(document, &mut right_cache)?,
                    ),
                    || format!("document {document}"),
                )?;
            }
        }
    };
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..partition::DocumentPartition::parts() {
            workers.push(scope.spawn(compare));
        }
        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .unwrap_or_else(|_| Err(Error::Corrupt("comparing documents panicked".to_string())))
        })
    })
}

impl Manifest {
    fn facts(&self) -> impl PartialEq + use<> {
        (
            [self.documents, self.videos, self.channels, self.terms],
            [
                self.max_view_count,
                self.max_like_count,
                self.max_comment_count,
            ],
            self.average_document_tokens.to_bits(),
            self.is_accelerated(),
        )
    }
}

impl RawSearchEngine {
    /// A term's block bounds, once its seek checkpoints are known to be where
    /// its own postings put them.
    fn checked_bounds(&self, entry: TermEntry) -> Result<Option<Vec<accelerators::BlockBound>>> {
        let Some(accelerators) = &self.inner.accelerators else {
            return Ok(None);
        };
        let streams = self.inner.positioned_streams(entry, IndexedField::Text)?;
        if let Some(stored) = accelerators.checkpoints(entry.term, streams)? {
            let mut expected = build_skip_entries(streams, accelerators.block_postings)?;
            expected.retain(|checkpoint| checkpoint.postings.decoded < entry.text_frequency);
            same(&&*stored, &&*expected, || {
                format!("the checkpoints of term {}", entry.term)
            })?;
        }
        accelerators.blocks(entry.term)
    }
}
