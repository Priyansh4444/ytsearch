use super::document_store::{DocumentStoreWriter, Line, for_each_text};
use super::pairs::{pair_runs, write_pairs};
use super::record_runs::HELD_RECORDS;
use super::vocabulary::{Terms, Vocabulary};
use super::word_lists::{List, create_with_header, word_runs, write_word_lists};
use super::*;
use serde_json::Map;

#[cfg(test)]
thread_local! {
    static BIGRAM_DOCUMENT_MINIMUM: std::cell::Cell<u32> =
        const { std::cell::Cell::new(MIN_BIGRAM_TERM_DOCUMENTS) };
}

#[cfg(test)]
pub(super) fn set_bigram_document_minimum(minimum: u32) {
    BIGRAM_DOCUMENT_MINIMUM.set(minimum);
}

#[cfg(not(test))]
const fn bigram_document_minimum() -> u32 {
    MIN_BIGRAM_TERM_DOCUMENTS
}

#[cfg(test)]
fn bigram_document_minimum() -> u32 {
    BIGRAM_DOCUMENT_MINIMUM.get()
}

struct SpoolDirectory {
    path: PathBuf,
}

impl SpoolDirectory {
    fn create(path: PathBuf) -> Result<Self> {
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SpoolDirectory {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %error, "failed to clean build spool");
        }
    }
}

pub fn build_index(
    chunks_path: &Path,
    channels_path: &Path,
    index_path: &Path,
) -> Result<BuildReport> {
    let chunk_lines = BufReader::new(ColdReader::open(chunks_path)?)
        .lines()
        .map(|line| line.map_err(Error::from));
    let channels = read_json_lines(channels_path)?;
    build_index_from_lines(chunk_lines, channels, index_path)
}

/// Builds a publication candidate: a complete generation with accelerators.
pub(crate) fn build_publication_candidate<I>(
    chunk_lines: I,
    channels: Vec<Value>,
    index_path: &Path,
) -> Result<()>
where
    I: Iterator<Item = Result<String>>,
{
    build_index_from_lines(chunk_lines, channels, index_path)?;
    accelerate_generation(index_path)
}

pub(super) fn build_index_from_lines<I>(
    chunk_lines: I,
    channels: Vec<Value>,
    index_path: &Path,
) -> Result<BuildReport>
where
    I: Iterator<Item = Result<String>>,
{
    let started = Instant::now();
    if index_path.join(MANIFEST_FILE).exists() {
        return Err(Error::ExistingIndex(index_path.display().to_string()));
    }
    fs::create_dir_all(index_path)?;

    let mut document_store = DocumentStoreWriter::create(index_path)?;
    let mut vocabulary = Vocabulary::default();
    let mut videos = Vec::<VideoMeta>::new();
    let mut video_ids = HashMap::<String, u32>::new();
    let mut document_count = 0_u32;
    let mut last_document_start = Vec::<Option<u32>>::new();
    let mut total_tokens = 0_u64;

    for line in chunk_lines {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let fields: Map<String, Value> = serde_json::from_str(&line)?;
        let source = IndexDocument::deserialize(&fields)?;
        let published_at_timestamp = source.published_at_timestamp.or_else(|| {
            source
                .published_at
                .as_deref()
                .and_then(parse_rfc3339_timestamp)
        });
        let video = if let Some(video) = video_ids.get(&source.video_id) {
            let video = *video;
            let metadata = &mut videos[video as usize];
            metadata.view_count = metadata.view_count.max(source.view_count);
            metadata.like_count = metadata.like_count.max(source.like_count);
            metadata.comment_count = metadata.comment_count.max(source.comment_count);
            video
        } else {
            let video = videos.len() as u32;
            videos.push(VideoMeta {
                id: source.video_id.clone(),
                youtuber_id: source.youtuber_id.to_ascii_lowercase(),
                handle: source.youtuber_handle.to_ascii_lowercase(),
                title: source.title,
                published_at_timestamp: published_at_timestamp.unwrap_or_default(),
                view_count: source.view_count,
                like_count: source.like_count,
                comment_count: source.comment_count,
                documents: video_documents::VideoDocuments::default(),
            });
            last_document_start.push(None);
            video_ids.insert(source.video_id, video);
            video
        };

        let document = document_count;
        document_count = document_count.checked_add(1).ok_or_else(|| {
            Error::InvalidInput("corpus contains more than 4 billion documents".to_string())
        })?;
        let document_tokens = vocabulary.learn(&source.text, 1)?;
        total_tokens = total_tokens.saturating_add(u64::from(document_tokens));

        if let Some(previous_start) = last_document_start[video as usize]
            && source.t_start_ms < previous_start
        {
            return Err(Error::InvalidInput(format!(
                "video {} has out-of-order moments: {} follows {}",
                videos[video as usize].id, source.t_start_ms, previous_start
            )));
        }
        last_document_start[video as usize] = Some(source.t_start_ms);
        videos[video as usize].documents.push(document);
        document_store.push(Line {
            record: DocumentRecord {
                video,
                t_start_ms: source.t_start_ms,
            },
            tokens: document_tokens,
            text: source.text,
            fields,
            json: line,
        })?;
    }
    let block_count = document_store.finish()?;

    let mut channel_output = ColdWriter::create(&index_path.join(CHANNELS_FILE))?;
    serde_json::to_writer(&mut channel_output, &channels)?;
    channel_output.finish()?;
    let mut video_output = ColdWriter::create(&index_path.join(VIDEOS_FILE))?;
    serde_json::to_writer(&mut video_output, &videos)?;
    video_output.finish()?;
    let term_count = write_words(index_path, vocabulary, &videos, document_count)?;

    let average_document_tokens = if document_count == 0 {
        0.0
    } else {
        total_tokens as f32 / document_count as f32
    };
    let manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        documents: document_count,
        videos: videos.len() as u32,
        channels: channels.len() as u32,
        terms: term_count,
        blocks: block_count,
        average_document_tokens,
        max_view_count: videos
            .iter()
            .map(|video| video.view_count)
            .max()
            .unwrap_or(0),
        max_like_count: videos
            .iter()
            .map(|video| video.like_count)
            .max()
            .unwrap_or(0),
        max_comment_count: videos
            .iter()
            .map(|video| video.comment_count)
            .max()
            .unwrap_or(0),
        files: manifest_files(index_path, GENERATION_FILES.split_at(11).0)?,
    };
    let mut manifest_output = ColdWriter::create(&index_path.join(MANIFEST_FILE))?;
    serde_json::to_writer_pretty(&mut manifest_output, &manifest)?;
    manifest_output.finish()?;
    let payload_bytes = manifest
        .files
        .values()
        .try_fold(0_u64, |total, file| total.checked_add(file.bytes))
        .ok_or_else(|| Error::Corrupt("manifest file bytes overflow u64".to_string()))?;
    let index_bytes = payload_bytes
        .checked_add(fs::metadata(index_path.join(MANIFEST_FILE))?.len())
        .ok_or_else(|| Error::Corrupt("generation file bytes overflow u64".to_string()))?;
    Ok(BuildReport {
        documents: u64::from(document_count),
        videos: videos.len(),
        channels: channels.len(),
        terms: widen(term_count),
        index_bytes,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

pub fn slice_corpus(
    input_path: &Path,
    output_path: &Path,
    max_videos: usize,
) -> Result<SliceReport> {
    let mut videos = HashSet::new();
    for_each_corpus_line(input_path, |_, source| {
        videos.insert(source.video_id);
        Ok(())
    })?;
    let mut videos = videos.into_iter().collect::<Vec<_>>();
    videos.sort_unstable_by(|left, right| {
        stable_hash(left)
            .cmp(&stable_hash(right))
            .then_with(|| left.cmp(right))
    });
    videos.truncate(max_videos);
    let selected = videos.into_iter().collect::<HashSet<_>>();

    let mut output = ColdWriter::create(output_path)?;
    let mut documents = 0_u64;
    let mut bytes = 0_u64;
    for_each_corpus_line(input_path, |line, source| {
        if selected.contains(&source.video_id) {
            output.write_all(line.as_bytes())?;
            output.write_all(b"\n")?;
            documents += 1;
            bytes = bytes.saturating_add(line.len() as u64 + 1);
        }
        Ok(())
    })?;
    output.finish()?;
    Ok(SliceReport {
        documents,
        videos: selected.len(),
        bytes,
    })
}

/// Visits every non-blank line of a chunk corpus with its parsed document.
fn for_each_corpus_line(
    path: &Path,
    mut visit: impl FnMut(&str, IndexDocument) -> Result<()>,
) -> Result<()> {
    for line in BufReader::new(ColdReader::open(path)?).lines() {
        let line = line?;
        if !line.trim().is_empty() {
            visit(&line, serde_json::from_str(&line)?)?;
        }
    }
    Ok(())
}

/// Writes everything that is found by words, and returns how many there are.
fn write_words(
    index_path: &Path,
    mut vocabulary: Vocabulary,
    videos: &[VideoMeta],
    documents: u32,
) -> Result<u32> {
    // A word of a title counts for every line of its video.
    for video in videos {
        let lines = u32::try_from(video.documents.len()).unwrap_or(u32::MAX);
        vocabulary.learn(&video.title, lines)?;
    }
    let mut terms = vocabulary.number(bigram_document_minimum())?;
    let term_count = u32::try_from(terms.len()).unwrap_or(u32::MAX);
    let titles = u32::try_from(videos.len()).unwrap_or(u32::MAX);

    let spool = SpoolDirectory::create(index_path.join(SPOOL_DIRECTORY))?;
    let mut words = word_runs(spool.path(), term_count, HELD_RECORDS);
    let mut pairs = pair_runs(&terms, spool.path(), "title-pairs", HELD_RECORDS);
    for (video, line) in videos.iter().zip(0_u32..) {
        terms.scan(
            &video.title,
            line,
            IndexedField::Title,
            &mut words,
            &mut pairs,
        )?;
    }
    let path = index_path.join(bigram::TITLE_BIGRAM_FILE);
    write_pairs(pairs, &terms, &path, titles.max(1))?;

    let mut pairs = pair_runs(&terms, spool.path(), "text-pairs", HELD_RECORDS);
    for_each_text(index_path, |document, text| {
        terms.scan(text, document, IndexedField::Text, &mut words, &mut pairs)
    })?;
    let path = index_path.join(bigram::TEXT_BIGRAM_FILE);
    write_pairs(pairs, &terms, &path, documents.max(1))?;

    let lists = write_word_lists(words, index_path, term_count, documents, titles)?;
    drop(spool);
    let lists = lists.as_chunks::<2>().0;
    let fuzzy = terms.iter().zip(lists).zip(0_u32..);
    let fuzzy = fuzzy.map(|(((word, weight), [text, _]), term)| {
        // The rest of a word's weight is that of its titles.
        (term, word, text.lines, weight.saturating_sub(text.lines))
    });
    write_fuzzy_index(index_path, fuzzy)?;
    write_lexicon(index_path, &terms, lists)?;
    Ok(term_count)
}

fn write_lexicon(index_path: &Path, terms: &Terms, lists: &[[List; 2]]) -> Result<()> {
    let mut entry_bytes = Vec::new();
    let mut offsets = Vec::with_capacity(terms.len().saturating_add(1));
    for ((word, _), lists) in terms.iter().zip(lists) {
        offsets.push(entry_bytes.len());
        let length = u16::try_from(word.len())
            .map_err(|_| Error::InvalidInput("a term exceeds 65,535 bytes".to_string()))?;
        entry_bytes.extend_from_slice(&length.to_le_bytes());
        entry_bytes.extend_from_slice(word.as_bytes());
        for list in lists {
            entry_bytes.extend_from_slice(&list.offset.to_le_bytes());
            entry_bytes.extend_from_slice(&list.bytes.to_le_bytes());
            entry_bytes.extend_from_slice(&list.lines.to_le_bytes());
        }
    }
    offsets.push(entry_bytes.len());

    let count = u32::try_from(terms.len()).unwrap_or(u32::MAX);
    let mut output = create_with_header(&index_path.join(LEXICON_FILE), *LEXICON_MAGIC, count)?;
    for offset in offsets {
        let offset = u64::try_from(offset).unwrap_or(u64::MAX);
        output.write_all(&offset.to_le_bytes())?;
    }
    output.write_all(&entry_bytes)?;
    output.finish()?;
    Ok(())
}

/// Visits each lowercased alphanumeric run. One buffer serves every token,
/// so the walk itself allocates only when a token outgrows the longest so far.
pub(super) fn for_each_token(value: &str, mut visit: impl FnMut(&str) -> Result<()>) -> Result<()> {
    let mut token = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            token.push(character.to_ascii_lowercase());
        } else if character.is_alphanumeric() {
            token.extend(character.to_lowercase());
        } else if !token.is_empty() {
            visit(&token)?;
            token.clear();
        }
    }
    if !token.is_empty() {
        visit(&token)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn posting_write_leaves_no_temporary_payloads_in_the_generation() {
        let root = tempdir().unwrap();
        let chunks_path = root.path().join("chunks.jsonl");
        let channels_path = root.path().join("channels.jsonl");
        let index_path = root.path().join("index");
        fs::write(
            &chunks_path,
            concat!(
                r#"{"id":"a-1","video_id":"a","title":"Rust performance","text":"a compact inverted search index","youtuber_handle":"@one","t_start_ms":1000}"#,
                "\n",
                r#"{"id":"a-2","video_id":"a","title":"Rust performance","text":"memory mapped search is fast","youtuber_handle":"@one","t_start_ms":30000}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(&channels_path, "{\"id\":\"one\",\"handle\":\"@one\"}\n").unwrap();
        build_index(&chunks_path, &channels_path, &index_path).unwrap();
        let leftovers = fs::read_dir(&index_path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains("payload"))
            .collect::<Vec<_>>();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert!(index_path.join("postings.bin").exists());
        assert!(index_path.join("positions.bin").exists());
        assert!(index_path.join("positions.full.bin").exists());
    }

    #[test]
    fn spool_directories_clean_stale_and_failed_build_state() {
        let root = tempdir().unwrap();
        let path = root.path().join("spool");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("stale"), b"old").unwrap();
        {
            let spool = SpoolDirectory::create(path.clone()).unwrap();
            assert!(!spool.path().join("stale").exists());
            fs::write(spool.path().join("partial"), b"new").unwrap();
        }
        assert!(!path.exists());
    }
}
