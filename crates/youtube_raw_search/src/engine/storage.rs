use super::*;

impl Lexicon {
    fn open(path: &Path) -> Result<Self> {
        let file = MappedFile::open(path, LEXICON_MAGIC)?;
        let count = read_u32(file.bytes(), 8)? as usize;
        let version = read_u32(file.bytes(), 12)?;
        if version != 1 {
            return Err(Error::Corrupt(format!(
                "unsupported lexicon version {version}"
            )));
        }
        let offsets_bytes = (count + 1)
            .checked_mul(8)
            .ok_or_else(|| Error::Corrupt("lexicon offset table overflows".to_string()))?;
        let entries_start = HEADER_BYTES
            .checked_add(offsets_bytes)
            .ok_or_else(|| Error::Corrupt("lexicon header overflows".to_string()))?;
        if entries_start > file.bytes().len() {
            return Err(Error::Corrupt(
                "lexicon offset table is truncated".to_string(),
            ));
        }
        let last = read_u64(file.bytes(), HEADER_BYTES + count * 8)? as usize;
        if entries_start.saturating_add(last) != file.bytes().len() {
            return Err(Error::Corrupt(
                "lexicon entry boundary is invalid".to_string(),
            ));
        }
        Ok(Self {
            file,
            count,
            entries_start,
        })
    }

    pub(super) fn lookup(&self, term: &str) -> Result<Option<TermEntry>> {
        let mut low = 0_usize;
        let mut high = self.count;
        while low < high {
            let middle = low + (high - low) / 2;
            let (candidate, entry) = self.entry_at(middle)?;
            match candidate.as_bytes().cmp(term.as_bytes()) {
                Ordering::Less => low = middle + 1,
                Ordering::Greater => high = middle,
                Ordering::Equal => return Ok(Some(entry)),
            }
        }
        Ok(None)
    }

    pub(super) fn entry_at(&self, index: usize) -> Result<(&str, TermEntry)> {
        if index >= self.count {
            return Err(Error::Corrupt("lexicon entry is out of bounds".to_string()));
        }
        let relative = read_u64(self.file.bytes(), HEADER_BYTES + index * 8)? as usize;
        let next = read_u64(self.file.bytes(), HEADER_BYTES + (index + 1) * 8)? as usize;
        let start = self.entries_start.saturating_add(relative);
        let end = self.entries_start.saturating_add(next);
        let entry = self
            .file
            .bytes()
            .get(start..end)
            .ok_or_else(|| Error::Corrupt("lexicon entry extends beyond file".to_string()))?;
        let term_length = read_u16(entry, 0)? as usize;
        let fields = 2 + term_length;
        if fields + 32 != entry.len() {
            return Err(Error::Corrupt(
                "lexicon entry has an invalid length".to_string(),
            ));
        }
        let term = std::str::from_utf8(&entry[2..fields])
            .map_err(|_| Error::Corrupt("lexicon term is not UTF-8".to_string()))?;
        Ok((
            term,
            TermEntry {
                term: index as u32,
                text_offset: read_u64(entry, fields)? as usize,
                text_length: read_u32(entry, fields + 8)? as usize,
                text_frequency: read_u32(entry, fields + 12)?,
                title_offset: read_u64(entry, fields + 16)? as usize,
                title_length: read_u32(entry, fields + 24)? as usize,
                title_frequency: read_u32(entry, fields + 28)?,
            },
        ))
    }
}

const LEGACY_POSITIONS_MAGIC: &[u8; 8] = b"RAWLOC01";

impl PositionIndex {
    fn open(path: &Path, magic: &[u8; 8], expected_terms: usize) -> Result<Self> {
        let file = MappedFile::open(path, magic)?;
        let terms = read_u32(file.bytes(), 8)? as usize;
        if terms != expected_terms {
            return Err(Error::Corrupt(
                "position term count does not match lexicon".to_string(),
            ));
        }
        let offsets = terms
            .checked_mul(2)
            .and_then(|count| count.checked_add(1))
            .ok_or_else(|| Error::Corrupt("position offset count overflows".to_string()))?;
        let table_bytes = offsets
            .checked_mul(4)
            .ok_or_else(|| Error::Corrupt("position offset table overflows".to_string()))?;
        let data_start = HEADER_BYTES
            .checked_add(table_bytes)
            .ok_or_else(|| Error::Corrupt("position data offset overflows".to_string()))?;
        if data_start > file.bytes().len() {
            return Err(Error::Corrupt(
                "position offset table is truncated".to_string(),
            ));
        }
        let mut previous = 0_u32;
        for index in 0..offsets {
            let offset = read_u32(file.bytes(), HEADER_BYTES + index * 4)?;
            if offset < previous {
                return Err(Error::Corrupt(
                    "position offsets are not monotonic".to_string(),
                ));
            }
            previous = offset;
        }
        if data_start.saturating_add(previous as usize) != file.bytes().len() {
            return Err(Error::Corrupt(
                "position data boundary is invalid".to_string(),
            ));
        }
        Ok(Self {
            file,
            terms,
            data_start,
        })
    }

    pub(super) fn range(&self, term: u32, field: IndexedField) -> Result<&[u8]> {
        if term as usize >= self.terms {
            return Err(Error::Corrupt(
                "position term is outside the lexicon".to_string(),
            ));
        }
        let index = term as usize * 2 + field.archive_index();
        let start = read_u32(self.file.bytes(), HEADER_BYTES + index * 4)? as usize;
        let end = read_u32(self.file.bytes(), HEADER_BYTES + (index + 1) * 4)? as usize;
        self.file
            .bytes()
            .get(self.data_start + start..self.data_start + end)
            .ok_or_else(|| Error::Corrupt("position range extends beyond file".to_string()))
    }
}

impl<'a> PositionedPostingCursor<'a> {
    pub(super) fn new(
        streams: skips::PositionedStreams<'a>,
        skips: Option<Arc<[skips::SkipEntry]>>,
    ) -> Self {
        Self {
            postings: streams.postings.cursor(),
            remaining_positions: PositionCursor::new(streams.remaining_positions),
            skips,
        }
    }

    pub(super) fn skip_entry(&mut self) -> Result<skips::SkipEntry> {
        Ok(skips::SkipEntry {
            postings: self.postings.checkpoint()?,
            remaining_cursor: u32::try_from(self.remaining_positions.offset())
                .map_err(|_| Error::Corrupt("position stream offset exceeds u32".to_string()))?,
        })
    }

    /// Jumps to the last checkpoint whose postings all precede `target`.
    fn seek_before(&mut self, target: u32) {
        if let Some(skips) = &self.skips
            && let Some(entry) = skips
                .partition_point(|entry| entry.postings.id < target)
                .checked_sub(1)
                .and_then(|index| skips.get(index))
            && self.postings.resume(&entry.postings)
        {
            self.remaining_positions.seek(widen(entry.remaining_cursor));
        }
    }

    pub(super) fn next_at_least(
        &mut self,
        target: u32,
        positions: &mut Vec<u32>,
    ) -> Result<Option<u32>> {
        // Phrase and proximity walks usually land before the next checkpoint.
        // `seek_before` would binary-search the skip table and then fail to
        // resume, because this cursor is already past that checkpoint. One
        // load of the next checkpoint is enough to see that the target is
        // still inside the current interval; walking then finds it. A target
        // past that checkpoint still seeks. Backward targets keep the
        // previous path: `resume` cannot rewind.
        if !self.target_is_before_next_checkpoint(target) {
            self.seek_before(target);
        }
        while let Some(id) = self.postings.next()? {
            let frequency = self.postings.frequency()?;
            if id >= target {
                let first_position = self.postings.first_position()?;
                self.remaining_positions
                    .read_into(first_position, frequency, positions)?;
                return Ok(Some(id));
            }
            self.remaining_positions.skip(frequency)?;
        }
        self.remaining_positions.finish()?;
        positions.clear();
        Ok(None)
    }

    /// `true` when walking forward will reach `target` before the next skip
    /// checkpoint, so a skip-table search cannot help.
    fn target_is_before_next_checkpoint(&self, target: u32) -> bool {
        let Some(current) = self.postings.last() else {
            return false;
        };
        if current >= target {
            return false;
        }
        let Some(skips) = self.skips.as_deref() else {
            return true;
        };
        let Some(interval) = skips.first().map(|entry| entry.postings.decoded) else {
            return true;
        };
        let Some(next) = self.postings.decoded().checked_div(interval) else {
            return false;
        };
        skips
            .get(widen(next))
            .is_none_or(|entry| entry.postings.id >= target)
    }
}

impl PhraseCursor<'_> {
    pub(super) fn advance_to(&mut self, target: u32) -> Result<()> {
        self.id = self.postings.next_at_least(target, &mut self.positions)?;
        Ok(())
    }
}

impl RawSearchEngine {
    pub fn open(index_path: &Path) -> Result<Self> {
        Self::open_with_validation(index_path, ManifestValidation::Full)
    }

    pub(super) fn open_newly_built(index_path: &Path) -> Result<Self> {
        Self::open_with_validation(index_path, ManifestValidation::VerifiedByBuilder)
    }

    pub(crate) fn open_verified_transfer(index_path: &Path) -> Result<Self> {
        Self::open_with_validation(index_path, ManifestValidation::VerifiedByBuilder)
    }

    fn open_with_validation(index_path: &Path, validation: ManifestValidation) -> Result<Self> {
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(index_path.join(MANIFEST_FILE))?)?;
        let legacy = manifest.is_legacy();
        if matches!(validation, ManifestValidation::VerifiedByBuilder) && legacy {
            return Err(Error::Corrupt(format!(
                "newly built index does not use schema version {SCHEMA_VERSION}"
            )));
        }
        // Builder-verified opens still check the complete file list and all
        // byte lengths. Only the redundant content reads and BLAKE3 work
        // are skipped.
        validate_manifest_files(index_path, &manifest, validation)?;
        let metadata_started = std::time::Instant::now();
        tracing::info!(
            schema_version = manifest.schema_version,
            "opening raw generation metadata and indexes"
        );
        // serde_json parses a slice about twice as fast as a reader, which it
        // pulls one byte at a time. The bytes are freed right after parsing.
        let videos: Vec<VideoMeta> =
            serde_json::from_slice(&fs::read(index_path.join(VIDEOS_FILE))?)?;
        // Scans treat a video whose span equals its length as one contiguous
        // run, which holds only if its documents ascend strictly.
        if !videos
            .iter()
            .all(|video| video.documents.is_strictly_increasing())
        {
            return Err(Error::Corrupt(
                "video documents must be strictly increasing".to_string(),
            ));
        }
        let channels: Vec<Value> =
            serde_json::from_slice(&fs::read(index_path.join(CHANNELS_FILE))?)?;
        let lexicon = Lexicon::open(&index_path.join(LEXICON_FILE))?;
        let fuzzy = FuzzyIndex::open(index_path, lexicon.count)?;
        let postings = PostingFile::open(&index_path.join(POSTINGS_FILE), legacy)?;
        let positions = PositionIndex::open(
            &index_path.join(POSITIONS_FILE),
            if legacy {
                LEGACY_POSITIONS_MAGIC
            } else {
                POSITIONS_MAGIC
            },
            lexicon.count,
        )?;
        let full_positions = PositionIndex::open(
            &index_path.join(FULL_POSITIONS_FILE),
            FULL_POSITIONS_MAGIC,
            lexicon.count,
        )?;
        let documents = DocumentStore::open(&index_path.join(DOCUMENTS_FILE), legacy)?;
        let metadata = DocumentTable::open(&index_path.join(METADATA_FILE), legacy)?;
        let (text_bigrams, title_bigrams) = if manifest.schema_version >= 7 {
            let text = bigram::BigramIndex::open(&index_path.join(bigram::TEXT_BIGRAM_FILE))?;
            let title = bigram::BigramIndex::open(&index_path.join(bigram::TITLE_BIGRAM_FILE))?;
            text.validate_term_universe(lexicon.count)?;
            title.validate_term_universe(lexicon.count)?;
            if text.universe() != manifest.documents.max(1)
                || title.universe() != manifest.videos.max(1)
            {
                return Err(Error::Corrupt(
                    "ordered-bigram universes do not match the manifest".to_string(),
                ));
            }
            if !text.has_same_coverage(&title) {
                return Err(Error::Corrupt(
                    "ordered-bigram field coverage does not match".to_string(),
                ));
            }
            (Some(text), Some(title))
        } else {
            (None, None)
        };
        let (accelerators, bitmaps, plan_bounds) = if manifest.is_accelerated() {
            (
                Some(accelerators::Accelerators::open(
                    &index_path.join(accelerators::ACCELERATORS_FILE),
                    lexicon.count,
                )?),
                Some(accelerators::Bitmaps::open(
                    &index_path.join(accelerators::BITMAPS_FILE),
                    lexicon.count,
                    manifest.documents,
                    manifest.videos,
                )?),
                Some(plan_bounds::PlanBounds::open(
                    &index_path.join(plan_bounds::PLAN_BOUNDS_FILE),
                    lexicon.count,
                    manifest.documents,
                )?),
            )
        } else {
            (None, None, None)
        };
        tracing::info!(
            elapsed_ms = metadata_started.elapsed().as_millis() as u64,
            "opened raw generation metadata and indexes"
        );
        let counts_match = manifest.documents as usize == metadata.documents
            && manifest.blocks as usize == metadata.blocks
            && manifest.videos as usize == videos.len()
            && manifest.channels as usize == channels.len()
            && manifest.terms as usize == lexicon.count;
        if !counts_match {
            return Err(Error::Corrupt(
                "manifest counts do not match index files".to_string(),
            ));
        }
        let engine = Self {
            inner: Arc::new(EngineInner {
                manifest,
                videos,
                channels,
                lexicon,
                fuzzy,
                postings,
                positions,
                full_positions,
                text_bigrams,
                title_bigrams,
                accelerators,
                bitmaps,
                plan_bounds,
                documents,
                metadata,
                partition: std::sync::OnceLock::new(),
                moment_spans: std::sync::OnceLock::new(),
                skips: skips::SkipDirectory::default(),
                index_bytes: directory_size(index_path)?,
            }),
        };
        // A startup open has just checksummed and cached the scanned files,
        // so warming is cheap and serving need not wait. A publication open
        // is warmed by the publisher before activation instead.
        if matches!(validation, ManifestValidation::Full) {
            warm_in_background(&engine.inner);
        }
        Ok(engine)
    }

    /// Reads a generation's scanned files into memory and plans its scan
    /// partitions. Publication runs this (via `warm_within`) before activation: a published
    /// generation arrives as new, cold files, and swapping to it first made
    /// the next searches fault from the volume (a 32 s `fire` on the canary)
    /// while the previous, warm generation could still have served them.
    pub(crate) fn warm(&self) {
        let started = std::time::Instant::now();
        prefetch_hot_mappings(&self.inner);
        partition::DocumentPartition::plan_now(&self.inner);
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "warmed raw generation"
        );
    }
}

/// Reserve half the publisher's request timeout for opening the generation,
/// reaping any in-flight warm-up work and completing the swap.
const ACTIVATION_WARM_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(youtube_index_store::ACTIVATION_REQUEST_TIMEOUT.as_secs() / 2);

/// An engine whose scan partitions and recent request working set were warmed
/// before it serves (or all core mappings when no query history exists). `ReloadableEngine::replace` accepts only
/// this, so no activation path can swap in a cold generation.
pub struct WarmEngine(RawSearchEngine);

impl WarmEngine {
    pub(crate) fn into_engine(self) -> RawSearchEngine {
        self.0
    }
}

impl RawSearchEngine {
    /// Replays the previous generation's successful requests before activation.
    /// If warming fails or exceeds its budget, no `WarmEngine` is returned and
    /// the previous generation keeps serving.
    pub(crate) fn warmed_for_activation(
        self,
        recent_searches: &[SearchParams],
    ) -> Result<WarmEngine> {
        self.warm_within(ACTIVATION_WARM_BUDGET, recent_searches)?;
        Ok(WarmEngine(self))
    }

    fn warm_within(
        &self,
        budget: std::time::Duration,
        recent_searches: &[SearchParams],
    ) -> Result<()> {
        let (done, finished) = std::sync::mpsc::channel();
        let engine = self.clone();
        let deadline = std::time::Instant::now()
            .checked_add(budget)
            .ok_or_else(|| {
                Error::InvalidInput("activation warm-up budget overflows the clock".into())
            })?;
        let recent_searches = recent_searches.to_vec();
        let started = std::time::Instant::now();
        let queries = recent_searches.len();
        let warming = std::thread::Builder::new()
            .name("raw-warm".to_string())
            .spawn(move || {
                let result = (|| -> Result<()> {
                    if recent_searches.is_empty() {
                        prefetch_hot_mappings_until(&engine.inner, deadline)?;
                        partition::DocumentPartition::plan_now(&engine.inner);
                        Ok(())
                    } else {
                        // Plan scans, then fault only the pages needed by actual
                        // recent requests, including accelerators and snippets.
                        // Full-file prefetch would duplicate unused fallback pages
                        // beside the still-serving generation during activation.
                        partition::DocumentPartition::plan_now(&engine.inner);
                        recent_searches.iter().try_for_each(|query| {
                            check_warm_deadline(deadline)?;
                            engine.search(query).map(|_| ())
                        })
                    }
                })();
                let result = result.and_then(|()| check_warm_deadline(deadline));
                let _ = done.send(result);
            })
            .map_err(Error::Io)?;
        let result = finished.recv_timeout(budget).map_err(|error| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("raw generation warm-up did not finish: {error}"),
            ))
        });
        // A native search/partition scan cannot be interrupted midway. Even
        // when the work deadline expires, reap that one operation before
        // releasing publication ownership, so retries cannot overlap warmers.
        warming
            .join()
            .map_err(|_| Error::Io(std::io::Error::other("raw generation warmer panicked")))?;
        result??;
        tracing::info!(
            queries,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "completed raw activation working-set warm-up"
        );
        Ok(())
    }
}

fn check_warm_deadline(deadline: std::time::Instant) -> Result<()> {
    if std::time::Instant::now() >= deadline {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "raw generation warm-up exceeded its budget",
        )));
    }
    Ok(())
}

fn prefetch_hot_mappings_until(inner: &EngineInner, deadline: std::time::Instant) -> Result<()> {
    let files = [
        &inner.lexicon.file,
        &inner.fuzzy.file,
        &inner.postings.file,
        &inner.positions.file,
        &inner.full_positions.file,
        &inner.metadata.file,
    ];
    for file in files {
        for page in file.bytes().chunks(4096) {
            check_warm_deadline(deadline)?;
            if let Some(byte) = page.first() {
                std::hint::black_box(*byte);
            }
        }
    }
    Ok(())
}

/// Warms a generation opened at startup without holding the health check.
/// The thread starts from a weak reference, so a generation retired before it
/// runs is not pinned. Until planning finishes, scans run as one exact range.
fn warm_in_background(inner: &Arc<EngineInner>) {
    let inner = Arc::downgrade(inner);
    let spawned = std::thread::Builder::new()
        .name("raw-warm".to_string())
        .spawn(move || {
            if let Some(inner) = inner.upgrade() {
                RawSearchEngine { inner }.warm();
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "raw generation warm-up did not start");
    }
}

fn prefetch_hot_mappings(inner: &EngineInner) {
    let started = std::time::Instant::now();
    let files = [
        &inner.lexicon.file,
        &inner.fuzzy.file,
        &inner.postings.file,
        &inner.positions.file,
        &inner.full_positions.file,
        &inner.metadata.file,
    ];
    for file in files {
        file.prefetch();
    }
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "prefetched raw generation mappings"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn expired_warmup_fails_and_reaps_its_engine_reference() {
        let root = TempDir::new().unwrap();
        let chunks = root.path().join("chunks.jsonl");
        let channels = root.path().join("channels.jsonl");
        fs::write(&chunks, "").unwrap();
        fs::write(&channels, "").unwrap();
        let index = root.path().join("index");
        crate::build_index(&chunks, &channels, &index).unwrap();
        let engine = RawSearchEngine::open_verified_transfer(&index).unwrap();
        assert_eq!(Arc::strong_count(&engine.inner), 1);
        assert!(engine.warm_within(std::time::Duration::ZERO, &[]).is_err());
        assert_eq!(
            Arc::strong_count(&engine.inner),
            1,
            "failed warmer retained a retired generation"
        );
    }
}
