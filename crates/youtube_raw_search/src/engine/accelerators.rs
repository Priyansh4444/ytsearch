//! Build-time accelerators.
//!
//! Two sidecars that change nothing a search returns; they only let the engine
//! skip work.
//!
//! `accelerators.bin` holds, for each long transcript posting list, one
//! entry per block of `block_postings` postings: the block's last document,
//! the block's maximum document-dependent score factor (BM25 term-frequency
//! and length part times the first-position multiplier), and the cursor
//! state after the block. Seeks jump through the states; block-priority
//! ranking bounds scores with the maxima.
//!
//! `bitmaps.bin` holds dense transcript bitmaps for the highest-DF terms
//! within a byte budget, and title bitmaps over videos for common title
//! terms, so exact totals do not decode the broadest posting lists.

use super::skips::{PositionedStreams, SkipEntry, build_skip_entries};
use super::*;

pub(super) const ACCELERATORS_FILE: &str = "accelerators.bin";
pub(super) const BITMAPS_FILE: &str = "bitmaps.bin";
const ACCELERATORS_MAGIC: &[u8; 8] = b"RAWACC01";
const BITMAPS_MAGIC: &[u8; 8] = b"RAWBMP01";
const ACCELERATOR_PARAMETER_BYTES: usize = 8;
const ACCELERATOR_DIRECTORY_BYTES: usize = 24;
const BLOCK_BYTES: usize = 8;
const CHECKPOINT_BYTES: usize = 20;
const BITMAP_UNIVERSE_BYTES: usize = 8;
const BITMAP_DIRECTORY_BYTES: usize = 16;

#[derive(Clone, Copy, Debug)]
pub(super) struct AcceleratorConfig {
    /// Lists shorter than this get no entry; they are cheap to decode.
    pub(super) min_postings: u32,
    pub(super) block_postings: u32,
    pub(super) text_bitmap_budget_bytes: usize,
    /// Title terms on at least this many per mille of videos get a bitmap.
    pub(super) title_bitmap_min_per_mille: u64,
    pub(super) plan_bounds: super::plan_bounds::PlanBoundConfig,
}

impl AcceleratorConfig {
    pub(super) const PRODUCTION: Self = Self {
        min_postings: 4_096,
        block_postings: 128,
        text_bitmap_budget_bytes: 64 * 1024 * 1024,
        title_bitmap_min_per_mille: 1,
        plan_bounds: super::plan_bounds::PlanBoundConfig {
            window_documents: 512,
            min_documents: super::conjunction::STREAMING_CONJUNCTION_MIN_DOCUMENTS,
        },
    };
}

/// One posting block: its last document and its maximum score factor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct BlockBound {
    pub(super) last_document: u32,
    pub(super) max_factor: f32,
}

/// The document-dependent part of a transcript contribution. A contribution
/// is this times the term's IDF, the field weight, and the alternative
/// multiplier; the position multiplier is included at its enabled value,
/// which is at least the disabled value of one.
pub(super) fn score_factor(
    frequency: u32,
    document_tokens: u32,
    average_tokens: f32,
    first_position: u32,
) -> f32 {
    bm25_with_length_norm(frequency, bm25_length_norm(document_tokens, average_tokens))
        * token_position_multiplier(first_position, true)
}

/// Adds the accelerators to a generation built without them, with production
/// thresholds.
pub fn accelerate_generation(index_path: &Path) -> Result<()> {
    add_accelerators(index_path, AcceleratorConfig::PRODUCTION)
}

/// Adds the sidecars and rewrites the manifest. Every other file is left as
/// is, so the generation answers exactly as it did before.
pub(super) fn add_accelerators(index_path: &Path, config: AcceleratorConfig) -> Result<()> {
    let manifest_path = index_path.join(MANIFEST_FILE);
    let mut manifest: Manifest =
        serde_json::from_reader(BufReader::new(File::open(&manifest_path)?))?;
    if manifest.is_accelerated() {
        return Err(Error::InvalidInput(
            "the generation already has accelerators".to_string(),
        ));
    }
    let engine = RawSearchEngine::open_newly_built(index_path)?;
    write_accelerators(&engine, index_path, config)?;
    super::plan_bounds::write_plan_bounds(&engine, index_path, config.plan_bounds)?;
    drop(engine);
    manifest.files.append(&mut manifest_files(
        index_path,
        &[
            ACCELERATORS_FILE,
            BITMAPS_FILE,
            super::plan_bounds::PLAN_BOUNDS_FILE,
        ],
    )?);
    // Replace the manifest atomically: a crash leaves the one without
    // accelerators, which still validates (it ignores unlisted files).
    let staged = index_path.join(format!("{MANIFEST_FILE}.staged"));
    let mut output = ColdWriter::create(&staged)?;
    serde_json::to_writer_pretty(&mut output, &manifest)?;
    output.finish()?;
    fs::rename(&staged, &manifest_path)?;
    File::open(index_path)?.sync_all()?;
    Ok(())
}

fn write_accelerators(
    engine: &RawSearchEngine,
    index_path: &Path,
    config: AcceleratorConfig,
) -> Result<()> {
    let inner = &engine.inner;
    let mut entries = Vec::new();
    for index in 0..inner.lexicon.count {
        let (_, entry) = inner.lexicon.entry_at(index)?;
        if entry.text_frequency >= config.min_postings.max(1) {
            entries.push(entry);
        }
    }
    entries.sort_unstable_by_key(|entry| entry.term);

    let mut directory = Vec::with_capacity(entries.len() * ACCELERATOR_DIRECTORY_BYTES);
    let mut payload = Vec::new();
    let payload_start =
        HEADER_BYTES + ACCELERATOR_PARAMETER_BYTES + entries.len() * ACCELERATOR_DIRECTORY_BYTES;
    for entry in &entries {
        let streams = inner.positioned_streams(*entry, IndexedField::Text)?;
        let blocks = block_bounds(engine, streams.postings, config.block_postings)?;
        let checkpoints = build_skip_entries(streams, config.block_postings)?
            .into_iter()
            .filter(|checkpoint| checkpoint.postings.decoded < entry.text_frequency)
            .collect::<Vec<_>>();
        if checkpoints.len() + 1 != blocks.len() {
            return Err(Error::Corrupt(
                "accelerator checkpoints do not match posting blocks".to_string(),
            ));
        }
        let offset = u64::try_from(payload_start + payload.len())
            .map_err(|_| Error::Corrupt("accelerator offset overflows".to_string()))?;
        directory.extend_from_slice(&entry.term.to_le_bytes());
        directory.extend_from_slice(&u32_len(blocks.len())?.to_le_bytes());
        directory.extend_from_slice(&entry.text_frequency.to_le_bytes());
        directory.extend_from_slice(&0_u32.to_le_bytes());
        directory.extend_from_slice(&offset.to_le_bytes());
        for block in &blocks {
            payload.extend_from_slice(&block.last_document.to_le_bytes());
            payload.extend_from_slice(&block.max_factor.to_le_bytes());
        }
        for checkpoint in &checkpoints {
            for value in [
                checkpoint.postings.id,
                checkpoint.postings.decoded,
                checkpoint.postings.posting_cursor,
                checkpoint.postings.first_cursor,
                checkpoint.remaining_cursor,
            ] {
                payload.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    let mut output = Vec::with_capacity(payload_start + payload.len());
    write_header(&mut output, ACCELERATORS_MAGIC, u32_len(entries.len())?);
    output.extend_from_slice(&config.block_postings.to_le_bytes());
    output.extend_from_slice(&config.min_postings.to_le_bytes());
    output.extend_from_slice(&directory);
    output.extend_from_slice(&payload);
    let mut file = ColdWriter::create(&index_path.join(ACCELERATORS_FILE))?;
    file.write_all(&output)?;
    file.finish()?;

    write_bitmaps(engine, index_path, config)
}

fn write_bitmaps(
    engine: &RawSearchEngine,
    index_path: &Path,
    config: AcceleratorConfig,
) -> Result<()> {
    let inner = &engine.inner;
    let documents = inner.manifest.documents;
    let videos = u32_len(inner.videos.len())?;
    let text_bytes = (documents as usize).div_ceil(64) * 8;
    let mut text_terms = Vec::new();
    let mut title_terms = Vec::new();
    for index in 0..inner.lexicon.count {
        let (_, entry) = inner.lexicon.entry_at(index)?;
        if entry.text_frequency > 0 {
            text_terms.push(entry);
        }
        if entry.title_frequency > 0
            && u64::from(entry.title_frequency) * 1_000
                >= u64::from(videos) * config.title_bitmap_min_per_mille
        {
            title_terms.push(entry);
        }
    }
    text_terms.sort_unstable_by(|left, right| {
        right
            .text_frequency
            .cmp(&left.text_frequency)
            .then(left.term.cmp(&right.term))
    });
    text_terms.truncate(
        config
            .text_bitmap_budget_bytes
            .checked_div(text_bytes)
            .unwrap_or(0),
    );

    let mut selected = text_terms
        .iter()
        .map(|entry| (*entry, IndexedField::Text))
        .chain(
            title_terms
                .iter()
                .map(|entry| (*entry, IndexedField::Title)),
        )
        .collect::<Vec<_>>();
    selected.sort_unstable_by_key(|(entry, field)| (entry.term, *field as u8));

    let payload_start =
        HEADER_BYTES + BITMAP_UNIVERSE_BYTES + selected.len() * BITMAP_DIRECTORY_BYTES;
    let mut directory = Vec::with_capacity(selected.len() * BITMAP_DIRECTORY_BYTES);
    let mut payload = Vec::new();
    for (entry, field) in selected {
        let universe = match field {
            IndexedField::Text => documents,
            IndexedField::Title => videos,
        };
        let mut words = vec![0_u64; (universe as usize).div_ceil(64)];
        let mut postings = engine.inner.postings(entry, field)?.cursor();
        while let Some(id) = postings.next()? {
            words[(id / 64) as usize] |= 1 << (id % 64);
        }
        let position = u64::try_from(payload_start + payload.len())
            .map_err(|_| Error::Corrupt("bitmap offset overflows".to_string()))?;
        directory.extend_from_slice(&entry.term.to_le_bytes());
        directory.push(field as u8);
        directory.extend_from_slice(&[0; 3]);
        directory.extend_from_slice(&position.to_le_bytes());
        for word in words {
            payload.extend_from_slice(&word.to_le_bytes());
        }
    }
    let mut output = Vec::with_capacity(payload_start + payload.len());
    write_header(
        &mut output,
        BITMAPS_MAGIC,
        u32_len(directory.len() / BITMAP_DIRECTORY_BYTES)?,
    );
    output.extend_from_slice(&documents.to_le_bytes());
    output.extend_from_slice(&videos.to_le_bytes());
    output.extend_from_slice(&directory);
    output.extend_from_slice(&payload);
    let mut file = ColdWriter::create(&index_path.join(BITMAPS_FILE))?;
    file.write_all(&output)?;
    Ok(file.finish()?)
}

fn u32_len(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::Corrupt("accelerator value exceeds u32".to_string()))
}

/// Decodes one list and records each block's last document and maximum
/// score factor, with the same validation as the posting cursors.
fn block_bounds(
    engine: &RawSearchEngine,
    postings: PostingList<'_>,
    block_postings: u32,
) -> Result<Vec<BlockBound>> {
    let average = engine.inner.manifest.average_document_tokens;
    let mut blocks = Vec::new();
    let mut current: Option<BlockBound> = None;
    let mut postings = postings.cursor();
    while let Some(document) = postings.next()? {
        let tokens = engine.inner.metadata.document_tokens(document)?;
        let factor = score_factor(
            postings.frequency()?,
            tokens,
            average,
            postings.first_position()?,
        );
        let block = current.get_or_insert(BlockBound {
            last_document: document,
            max_factor: factor,
        });
        block.last_document = document;
        block.max_factor = block.max_factor.max(factor);
        if postings.decoded().is_multiple_of(block_postings) {
            blocks.extend(current.take());
        }
    }
    blocks.extend(current.take());
    Ok(blocks)
}

/// Validated view of `accelerators.bin`.
pub(super) struct Accelerators {
    file: MappedFile,
    pub(super) block_postings: u32,
    /// Sorted by term: (term, blocks, postings, payload offset).
    directory: Vec<(u32, u32, u32, usize)>,
}

impl Accelerators {
    pub(super) fn open(path: &Path, terms: usize) -> Result<Self> {
        let file = MappedFile::open(path, ACCELERATORS_MAGIC)?;
        let bytes = file.bytes();
        let count = read_u32(bytes, 8)? as usize;
        let block_postings = read_u32(bytes, HEADER_BYTES)?;
        if block_postings == 0 {
            return Err(Error::Corrupt("accelerator block size is zero".to_string()));
        }
        let mut directory: Vec<(u32, u32, u32, usize)> = Vec::with_capacity(count);
        let mut end =
            HEADER_BYTES + ACCELERATOR_PARAMETER_BYTES + count * ACCELERATOR_DIRECTORY_BYTES;
        for index in 0..count {
            let at =
                HEADER_BYTES + ACCELERATOR_PARAMETER_BYTES + index * ACCELERATOR_DIRECTORY_BYTES;
            let term = read_u32(bytes, at)?;
            let blocks = read_u32(bytes, at + 4)?;
            let postings = read_u32(bytes, at + 8)?;
            let offset = usize::try_from(read_u64(bytes, at + 16)?)
                .map_err(|_| Error::Corrupt("accelerator offset overflows".to_string()))?;
            let expected_blocks = postings.div_ceil(block_postings);
            if term as usize >= terms
                || directory
                    .last()
                    .is_some_and(|(previous, ..)| *previous >= term)
                || blocks != expected_blocks
                || offset != end
            {
                return Err(Error::Corrupt(
                    "accelerator directory is invalid".to_string(),
                ));
            }
            end = offset
                + blocks as usize * BLOCK_BYTES
                + (blocks as usize).saturating_sub(1) * CHECKPOINT_BYTES;
            directory.push((term, blocks, postings, offset));
        }
        if end != bytes.len() {
            return Err(Error::Corrupt(
                "accelerator file has an invalid length".to_string(),
            ));
        }
        Ok(Self {
            file,
            block_postings,
            directory,
        })
    }

    pub(super) fn contains(&self, term: u32) -> bool {
        self.entry(term).is_some()
    }

    fn entry(&self, term: u32) -> Option<(u32, u32, usize)> {
        let index = self
            .directory
            .binary_search_by_key(&term, |(term, ..)| *term)
            .ok()?;
        let (_, blocks, postings, offset) = self.directory[index];
        Some((blocks, postings, offset))
    }

    /// Block bounds of one term, or `None` for a short list. Documents must
    /// increase strictly; a violation is corruption.
    pub(super) fn blocks(&self, term: u32) -> Result<Option<Vec<BlockBound>>> {
        let Some((blocks, _, offset)) = self.entry(term) else {
            return Ok(None);
        };
        let bytes = self.file.bytes();
        let mut bounds = Vec::with_capacity(blocks as usize);
        for index in 0..blocks as usize {
            let at = offset + index * BLOCK_BYTES;
            let bound = BlockBound {
                last_document: read_u32(bytes, at)?,
                max_factor: f32::from_bits(read_u32(bytes, at + 4)?),
            };
            if bounds
                .last()
                .is_some_and(|previous: &BlockBound| previous.last_document >= bound.last_document)
                || !bound.max_factor.is_finite()
            {
                return Err(Error::Corrupt(
                    "accelerator block bounds are invalid".to_string(),
                ));
            }
            bounds.push(bound);
        }
        Ok(Some(bounds))
    }

    /// Seek checkpoints after every full block, validated against the
    /// term's streams so a cursor never resumes outside them.
    pub(super) fn checkpoints(
        &self,
        term: u32,
        streams: PositionedStreams<'_>,
    ) -> Result<Option<Arc<[SkipEntry]>>> {
        let Some((blocks, postings, offset)) = self.entry(term) else {
            return Ok(None);
        };
        if postings != streams.postings.len {
            return Err(Error::Corrupt(
                "accelerator posting count does not match lexicon".to_string(),
            ));
        }
        let bytes = self.file.bytes();
        let start = offset + blocks as usize * BLOCK_BYTES;
        let mut entries: Vec<SkipEntry> = Vec::with_capacity((blocks as usize).saturating_sub(1));
        for index in 0..(blocks as usize).saturating_sub(1) {
            let at = start + index * CHECKPOINT_BYTES;
            let mut fields = [0_u32; 5];
            let mut field_at = at;
            for field in &mut fields {
                *field = read_u32(bytes, field_at)?;
                field_at = field_at.saturating_add(4);
            }
            let [id, decoded, posting_cursor, first_cursor, remaining_cursor] = fields;
            let entry = SkipEntry {
                postings: Checkpoint {
                    id,
                    decoded,
                    posting_cursor,
                    first_cursor,
                },
                remaining_cursor,
            };
            let expected_decoded = (index as u32 + 1) * self.block_postings;
            let monotonic = entries.last().is_none_or(|previous| {
                previous.postings.id < id
                    && previous.postings.posting_cursor < posting_cursor
                    && previous.postings.first_cursor < first_cursor
                    && previous.remaining_cursor <= remaining_cursor
            });
            if decoded != expected_decoded
                || !monotonic
                || !streams.postings.contains(&entry.postings)
                || widen(remaining_cursor) > streams.remaining_positions.len()
            {
                return Err(Error::Corrupt(
                    "accelerator checkpoints are invalid".to_string(),
                ));
            }
            entries.push(entry);
        }
        Ok(Some(entries.into()))
    }
}

/// Validated view of `bitmaps.bin`.
pub(super) struct Bitmaps {
    file: MappedFile,
    /// Sorted by (term, field): payload offset.
    directory: Vec<((u32, u8), usize)>,
    documents: u32,
    videos: u32,
}

impl Bitmaps {
    pub(super) fn open(path: &Path, terms: usize, documents: u32, videos: u32) -> Result<Self> {
        let file = MappedFile::open(path, BITMAPS_MAGIC)?;
        let bytes = file.bytes();
        let count = read_u32(bytes, 8)? as usize;
        if read_u32(bytes, HEADER_BYTES)? != documents
            || read_u32(bytes, HEADER_BYTES + 4)? != videos
        {
            return Err(Error::Corrupt(
                "bitmap universes do not match the generation".to_string(),
            ));
        }
        let mut directory: Vec<((u32, u8), usize)> = Vec::with_capacity(count);
        let mut end = HEADER_BYTES + BITMAP_UNIVERSE_BYTES + count * BITMAP_DIRECTORY_BYTES;
        for index in 0..count {
            let at = HEADER_BYTES + BITMAP_UNIVERSE_BYTES + index * BITMAP_DIRECTORY_BYTES;
            let term = read_u32(bytes, at)?;
            let field = bytes[at + 4];
            let offset = usize::try_from(read_u64(bytes, at + 8)?)
                .map_err(|_| Error::Corrupt("bitmap offset overflows".to_string()))?;
            let universe = match field {
                0 => documents,
                1 => videos,
                _ => return Err(Error::Corrupt("bitmap field is invalid".to_string())),
            };
            if term as usize >= terms
                || directory
                    .last()
                    .is_some_and(|(previous, _)| *previous >= (term, field))
                || offset != end
            {
                return Err(Error::Corrupt("bitmap directory is invalid".to_string()));
            }
            end = offset + (universe as usize).div_ceil(64) * 8;
            directory.push(((term, field), offset));
        }
        if end != bytes.len() {
            return Err(Error::Corrupt(
                "bitmap file has an invalid length".to_string(),
            ));
        }
        Ok(Self {
            file,
            directory,
            documents,
            videos,
        })
    }

    /// The term's bitmap words for `field`, if one was materialized.
    pub(super) fn words(
        &self,
        term: u32,
        field: IndexedField,
    ) -> Option<impl Iterator<Item = u64> + '_> {
        let index = self
            .directory
            .binary_search_by_key(&(term, field as u8), |(key, _)| *key)
            .ok()?;
        let offset = self.directory[index].1;
        let universe = match field {
            IndexedField::Text => self.documents,
            IndexedField::Title => self.videos,
        };
        let words = (universe as usize).div_ceil(64);
        let bytes = &self.file.bytes()[offset..offset + words * 8];
        Some(
            bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|chunk| u64::from_le_bytes(*chunk)),
        )
    }
}
