//! The transcript lines a response is built from.
//!
//! The corpus gives a line as a JSON object of about 1 KB, but only about
//! 110 bytes of it are its own: the rest repeats the video's fields and the
//! text of the lines before and after. So the store keeps the first line of a
//! video whole (the *head*) and only the text and duration of those that
//! follow. The writer rebuilds every line exactly as a reader will and keeps
//! whole any line that does not come back equal, so no line an ingester can
//! produce is lost or changed; an unusual one only takes more room.
//!
//! `documents.blocks` is a header, a zstd dictionary trained on the first
//! blocks, and compressed blocks. `documents.meta` has a record per line, the
//! location of every block and, as a byte column, how many tokens each line has.
//! Scoring a posting needs only that count, and a count per byte keeps millions
//! of them in the processor's cache. A block is a varint length, that many bytes of
//! line headers, and the lines' bytes:
//!
//! - first, the distance from the block's first line back to its head;
//! - for a whole line, `0` and its JSON length;
//! - for any other, its text length plus one and its duration.
//!
//! Schemas 6 to 9 kept every line whole, and its byte range and token count in
//! its record.

use super::{
    DOCUMENTS_FILE, METADATA_FILE, RawSearchEngine,
    byte_column::{self, ByteColumnWriter},
};
use crate::{
    Error, Result,
    cache_io::{ColdReader, ColdWriter},
    format::{
        DOCUMENTS_MAGIC, HEADER_BYTES, METADATA_MAGIC, MappedFile, read_u32, read_u64, read_varint,
        widen, write_header, write_varint,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Arc,
};
use zstd::bulk::{Compressor, Decompressor};

const LEGACY_DOCUMENTS_MAGIC: &[u8; 8] = b"RAWDOC01";
const LEGACY_METADATA_MAGIC: &[u8; 8] = b"RAWMET02";
/// A record is a video and a start.
const RECORD_BYTES: usize = 8;
/// A legacy record is a block, offset and length, then a video, a token count
/// and a start.
const LEGACY_RECORD_BYTES: usize = 24;
const BLOCK_RECORD_BYTES: usize = 16;
const PREFIX_BYTES: usize = HEADER_BYTES + 8;

/// Small enough that a hit decodes in microseconds.
const LINES_PER_BLOCK: u32 = 16;
/// About 8 MB of text. A dictionary from the first blocks is within 2% of one
/// sampled from the whole corpus, and lets the store be written in one pass.
const TRAINING_BLOCKS: usize = 4_096;
const MAX_DICTIONARY_BYTES: usize = 112 * 1024;
/// Level 12 saves another 6% and takes three times as long.
const COMPRESSION_LEVEL: i32 = 6;
/// Uncompressed blocks kept for later requests. A hit still formats a page of
/// lines, and those lines sit in a few dozen blocks; holding them avoids
/// repeating the same zstd work on every search.
const DECODED_BLOCK_BUDGET_BYTES: usize = 32 * 1024 * 1024;

/// Ingestion gives a video's counts only on its first line.
const HEAD_ONLY_FIELDS: [&str; 3] = ["view_count", "like_count", "comment_count"];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct DocumentRecord {
    pub(super) video: u32,
    pub(super) t_start_ms: u32,
}

pub(super) struct DocumentTable {
    pub(super) file: MappedFile,
    pub(super) documents: usize,
    pub(super) blocks: usize,
    blocks_start: usize,
    tokens_start: usize,
    legacy: bool,
    lines_per_block: u32,
}

pub(super) struct DocumentStore {
    file: MappedFile,
    dictionary: Vec<u8>,
    /// Idle contexts, each with the dictionary loaded. A fresh one takes 0.4 ms,
    /// a tenth of a fast search, mostly in page faults.
    decompressors: std::sync::Mutex<Vec<Decompressor<'static>>>,
    decoded: std::sync::Mutex<DecodedBlocks>,
    legacy: bool,
}

/// FIFO of decompressed blocks, bounded by uncompressed bytes.
#[derive(Default)]
struct DecodedBlocks {
    blocks: HashMap<u32, Arc<[u8]>>,
    order: VecDeque<u32>,
    bytes: usize,
}

struct BlockRecord {
    offset: u64,
    compressed_length: u32,
    uncompressed_length: u32,
}

/// One request's decoded blocks and parsed video heads.
#[derive(Default)]
pub(super) struct BlockCache {
    blocks: HashMap<u32, Arc<[u8]>>,
    heads: HashMap<u32, Head>,
}

#[derive(Clone, Copy)]
enum StoredLine<'a> {
    /// The JSON object.
    Whole(&'a [u8]),
    /// What the line does not share with the whole line `head`.
    Derived {
        head: u32,
        text: &'a str,
        duration_ms: u32,
    },
}

/// The stored lines of a decoded block, in order.
struct BlockLines<'a> {
    headers: &'a [u8],
    cursor: usize,
    bodies: &'a [u8],
    document: u32,
    head: u32,
}

/// What a video's first line gives the lines after it.
struct Head {
    document: u32,
    sequence: u64,
    /// The `id` without the sequence number it ends in.
    id_prefix: String,
    /// Invariant fields, copied back after a hit takes `fields`.
    template: Map<String, Value>,
    fields: Map<String, Value>,
}

/// What a line does not share with its head.
struct OwnFields<'a> {
    text: &'a str,
    start_ms: u32,
    duration_ms: u32,
    previous_text: &'a str,
    next_text: Option<&'a str>,
}

impl Head {
    /// `None` when the lines after `fields` could not be named after it.
    fn new(document: u32, mut fields: Map<String, Value>) -> Option<Self> {
        let sequence = fields.get("sequence")?.as_u64()?;
        let id_prefix = fields
            .get("id")?
            .as_str()?
            .strip_suffix(&sequence.to_string())?
            .to_string();
        for field in HEAD_ONLY_FIELDS {
            fields.remove(field);
        }
        Some(Self {
            document,
            sequence,
            id_prefix,
            template: fields.clone(),
            fields,
        })
    }

    /// The line of `document`. Sets every field that varies, so nothing of a
    /// line read before from the same head remains.
    fn line(&mut self, document: u32, own: &OwnFields<'_>) -> Option<&Map<String, Value>> {
        if self.fields.is_empty() {
            self.fields = self.template.clone();
        }
        let distance = u64::from(document.checked_sub(self.document)?);
        let sequence = self.sequence.checked_add(distance)?;
        set_field(
            &mut self.fields,
            "id",
            format!("{}{sequence}", self.id_prefix).into(),
        );
        set_field(&mut self.fields, "sequence", sequence.into());
        set_field(&mut self.fields, "text", own.text.into());
        set_field(&mut self.fields, "t_start_ms", own.start_ms.into());
        set_field(
            &mut self.fields,
            "t_end_ms",
            u64::from(own.start_ms)
                .saturating_add(own.duration_ms.into())
                .into(),
        );
        set_field(&mut self.fields, "prev_text", own.previous_text.into());
        match own.next_text {
            Some(text) => set_field(&mut self.fields, "next_text", text.into()),
            None => {
                let _ = self.fields.remove("next_text");
            }
        }
        Some(&self.fields)
    }
}

impl<'a> BlockLines<'a> {
    fn new(block: &'a [u8], first_document: u32) -> Result<Self> {
        let mut cursor = 0;
        let header_bytes = widen(read_varint(block, &mut cursor, block.len())?);
        let (headers, bodies) = block
            .get(cursor..)
            .and_then(|lines| lines.split_at_checked(header_bytes))
            .ok_or_else(|| Error::Corrupt("document block header is truncated".to_string()))?;
        let mut cursor = 0;
        let distance = read_varint(headers, &mut cursor, headers.len())?;
        Ok(Self {
            headers,
            cursor,
            bodies,
            document: first_document,
            head: first_document
                .checked_sub(distance)
                .ok_or_else(|| Error::Corrupt("document head is out of bounds".to_string()))?,
        })
    }

    fn read(&mut self) -> Result<StoredLine<'a>> {
        let mut number = || read_varint(self.headers, &mut self.cursor, self.headers.len());
        let tag = number()?;
        let value = number()?;
        let length = widen(tag.checked_sub(1).unwrap_or(value));
        let (body, rest) = self
            .bodies
            .split_at_checked(length)
            .ok_or_else(|| Error::Corrupt("document extends beyond its block".to_string()))?;
        self.bodies = rest;
        if tag == 0 {
            self.head = self.document;
        }
        let document = self.document;
        self.document = document.saturating_add(1);
        if tag == 0 {
            return Ok(StoredLine::Whole(body));
        }
        if self.head >= document {
            return Err(Error::Corrupt("document has no head".to_string()));
        }
        Ok(StoredLine::Derived {
            head: self.head,
            text: std::str::from_utf8(body)
                .map_err(|_| Error::Corrupt("document text is not UTF-8".to_string()))?,
            duration_ms: value,
        })
    }
}

impl<'a> Iterator for BlockLines<'a> {
    type Item = Result<StoredLine<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        (self.cursor < self.headers.len()).then(|| self.read())
    }
}

/// The `text` of a whole line, borrowed where it has no escapes. Parses only
/// that field; an object the narrow parse rejects (a non-string or repeated
/// `text`) is read in full.
fn whole_text(line: &[u8]) -> Result<Cow<'_, str>> {
    #[derive(Deserialize)]
    struct TextField<'a> {
        #[serde(borrow, default)]
        text: Option<Cow<'a, str>>,
    }
    if let Ok(field) = serde_json::from_slice::<TextField<'_>>(line) {
        return Ok(field.text.unwrap_or_default());
    }
    let line: Value = serde_json::from_slice(line)?;
    let text = line.get("text").and_then(Value::as_str);
    Ok(Cow::Owned(text.unwrap_or_default().to_string()))
}

fn decompressor(dictionary: &[u8]) -> Result<Decompressor<'static>> {
    Ok(if dictionary.is_empty() {
        Decompressor::new()?
    } else {
        Decompressor::with_dictionary(dictionary)?
    })
}

/// The output is allocated once at its recorded size; a frame that decodes to
/// more than that fails here instead of growing it.
fn decompress(
    decompressor: &mut Decompressor<'static>,
    compressed: &[u8],
    uncompressed_length: u32,
) -> Result<Vec<u8>> {
    let mut block = Vec::with_capacity(widen(uncompressed_length));
    decompressor.decompress_to_buffer(compressed, &mut block)?;
    if block.len() != widen(uncompressed_length) {
        return Err(Error::Corrupt(
            "document block length does not match metadata".to_string(),
        ));
    }
    Ok(block)
}

#[cold]
#[inline(never)]
fn out_of_bounds(document: u32) -> Error {
    Error::Corrupt(format!("document {document} is out of bounds"))
}

impl DocumentTable {
    pub(super) fn open(path: &Path, legacy: bool) -> Result<Self> {
        let (magic, stride) = if legacy {
            (LEGACY_METADATA_MAGIC, LEGACY_RECORD_BYTES)
        } else {
            (METADATA_MAGIC, RECORD_BYTES)
        };
        let file = MappedFile::open(path, magic)?;
        let lines = read_u32(file.bytes(), 8)?;
        let documents = widen(lines);
        let blocks = widen(read_u32(file.bytes(), HEADER_BYTES)?);
        let lines_per_block = read_u32(file.bytes(), HEADER_BYTES + 4)?;
        let blocks_start = documents
            .checked_mul(stride)
            .and_then(|bytes| bytes.checked_add(PREFIX_BYTES))
            .ok_or_else(|| Error::Corrupt("document metadata overflows".to_string()))?;
        let tokens_start = blocks
            .checked_mul(BLOCK_RECORD_BYTES)
            .and_then(|bytes| bytes.checked_add(blocks_start))
            .ok_or_else(|| Error::Corrupt("block metadata length overflows".to_string()))?;
        let tokens = file.bytes().get(tokens_start..);
        if !tokens.is_some_and(|tokens| {
            if legacy {
                tokens.is_empty()
            } else {
                byte_column::holds(tokens, lines)
            }
        }) {
            return Err(Error::Corrupt(
                "metadata file has an invalid length".to_string(),
            ));
        }
        if !legacy && documents.div_ceil(widen(lines_per_block).max(1)) != blocks {
            return Err(Error::Corrupt(
                "document blocks do not cover the documents".to_string(),
            ));
        }
        Ok(Self {
            file,
            documents,
            blocks,
            blocks_start,
            tokens_start,
            legacy,
            lines_per_block: lines_per_block.max(1),
        })
    }

    /// The first `COUNT` numbers of a document's record.
    #[inline]
    fn record<const COUNT: usize>(&self, document: u32, stride: usize) -> Result<[u32; COUNT]> {
        let index = widen(document);
        if index >= self.documents {
            return Err(out_of_bounds(document));
        }
        // `open` checked that the table has this many records of this width, so
        // the offset cannot wrap; check the range once.
        let offset = index.wrapping_mul(stride).wrapping_add(PREFIX_BYTES);
        let numbers = self
            .file
            .bytes()
            .get(offset..)
            .and_then(|bytes| bytes.as_chunks::<4>().0.first_chunk::<COUNT>())
            .ok_or_else(|| out_of_bounds(document))?;
        Ok(numbers.map(u32::from_le_bytes))
    }

    #[inline]
    pub(super) fn document(&self, document: u32) -> Result<DocumentRecord> {
        let [video, t_start_ms] = if self.legacy {
            let [_, _, _, video, _, start] = self.record(document, LEGACY_RECORD_BYTES)?;
            [video, start]
        } else {
            self.record(document, RECORD_BYTES)?
        };
        Ok(DocumentRecord { video, t_start_ms })
    }

    #[inline]
    pub(super) fn document_tokens(&self, document: u32) -> Result<u32> {
        if self.legacy {
            let [_, _, _, _, tokens] = self.record(document, LEGACY_RECORD_BYTES)?;
            return Ok(tokens);
        }
        let tokens = self.file.bytes().get(self.tokens_start..);
        let documents = u32::try_from(self.documents).unwrap_or(u32::MAX);
        byte_column::get(tokens.unwrap_or_default(), documents, document)
    }

    fn block(&self, block: u32) -> Result<BlockRecord> {
        let index = widen(block);
        if index >= self.blocks {
            return Err(Error::Corrupt(format!("block {block} is out of bounds")));
        }
        let offset = index
            .saturating_mul(BLOCK_RECORD_BYTES)
            .saturating_add(self.blocks_start);
        Ok(BlockRecord {
            offset: read_u64(self.file.bytes(), offset)?,
            compressed_length: read_u32(self.file.bytes(), offset.saturating_add(8))?,
            uncompressed_length: read_u32(self.file.bytes(), offset.saturating_add(12))?,
        })
    }
}

impl DocumentStore {
    pub(super) fn open(path: &Path, legacy: bool) -> Result<Self> {
        let magic = if legacy {
            LEGACY_DOCUMENTS_MAGIC
        } else {
            DOCUMENTS_MAGIC
        };
        let file = MappedFile::open(path, magic)?;
        // Responses read a few blocks at scattered offsets.
        file.advise_random();
        let dictionary_bytes = if legacy {
            0
        } else {
            read_u32(file.bytes(), 8)?
        };
        let dictionary = file
            .bytes()
            .get(HEADER_BYTES..)
            .and_then(|bytes| bytes.get(..widen(dictionary_bytes)))
            .ok_or_else(|| Error::Corrupt("document dictionary is truncated".to_string()))?
            .to_vec();
        Ok(Self {
            file,
            dictionary,
            decompressors: std::sync::Mutex::default(),
            decoded: std::sync::Mutex::default(),
            legacy,
        })
    }

    fn shared_block(&self, block: u32) -> Option<Arc<[u8]>> {
        self.decoded
            .lock()
            .ok()
            .and_then(|decoded| decoded.blocks.get(&block).map(Arc::clone))
    }

    fn store_shared_block(&self, block: u32, bytes: &Arc<[u8]>) {
        let Ok(mut decoded) = self.decoded.lock() else {
            return;
        };
        if matches!(
            decoded.blocks.entry(block),
            std::collections::hash_map::Entry::Occupied(_)
        ) {
            return;
        }
        let added = bytes.len();
        if added > DECODED_BLOCK_BUDGET_BYTES {
            return;
        }
        while decoded.bytes.saturating_add(added) > DECODED_BLOCK_BUDGET_BYTES {
            let Some(oldest) = decoded.order.pop_front() else {
                break;
            };
            if let Some(previous) = decoded.blocks.remove(&oldest) {
                decoded.bytes = decoded.bytes.saturating_sub(previous.len());
            }
        }
        let inserted = match decoded.blocks.entry(block) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(Arc::clone(bytes));
                true
            }
        };
        if inserted {
            decoded.bytes = decoded.bytes.saturating_add(added);
            decoded.order.push_back(block);
        }
    }

    fn decode_block(&self, table: &DocumentTable, block: u32) -> Result<Arc<[u8]>> {
        let record = table.block(block)?;
        let compressed = usize::try_from(record.offset)
            .ok()
            .and_then(|start| self.file.bytes().get(start..))
            .and_then(|bytes| bytes.get(..widen(record.compressed_length)))
            .ok_or_else(|| Error::Corrupt("document block extends beyond file".to_string()))?;
        Ok(Arc::from(
            self.decode(compressed, record.uncompressed_length)?,
        ))
    }

    fn decode(&self, compressed: &[u8], uncompressed_length: u32) -> Result<Vec<u8>> {
        let idle = self
            .decompressors
            .lock()
            .ok()
            .and_then(|mut idle| idle.pop());
        let mut context = match idle {
            Some(context) => context,
            None => decompressor(&self.dictionary)?,
        };
        let block = decompress(&mut context, compressed, uncompressed_length)?;
        // Searches run at most a few at a time, so few contexts are ever made.
        if let Ok(mut idle) = self.decompressors.lock() {
            idle.push(context);
        }
        Ok(block)
    }

    fn block<'c>(
        &self,
        table: &DocumentTable,
        block: u32,
        cache: &'c mut BlockCache,
    ) -> Result<&'c [u8]> {
        if let std::collections::hash_map::Entry::Vacant(entry) = cache.blocks.entry(block) {
            let decoded = if let Some(shared) = self.shared_block(block) {
                shared
            } else {
                let decoded = self.decode_block(table, block)?;
                self.store_shared_block(block, &decoded);
                decoded
            };
            entry.insert(decoded);
        }
        cache
            .blocks
            .get(&block)
            .map(AsRef::as_ref)
            .ok_or_else(|| Error::Corrupt("document block cache lost a decoded block".to_string()))
    }

    fn line<'c>(
        &self,
        table: &DocumentTable,
        document: u32,
        cache: &'c mut BlockCache,
    ) -> Result<StoredLine<'c>> {
        if self.legacy {
            let [block, offset, length] = table.record(document, LEGACY_RECORD_BYTES)?;
            return self
                .block(table, block, cache)?
                .get(widen(offset)..)
                .and_then(|bytes| bytes.get(..widen(length)))
                .map(StoredLine::Whole)
                .ok_or_else(|| Error::Corrupt("document extends beyond its block".to_string()));
        }
        // `open` keeps `lines_per_block` above zero.
        let index = document.checked_rem(table.lines_per_block).unwrap_or(0);
        let block = document.checked_div(table.lines_per_block).unwrap_or(0);
        let block = self.block(table, block, cache)?;
        BlockLines::new(block, document.saturating_sub(index))?
            .nth(widen(index))
            .ok_or_else(|| Error::Corrupt("document is missing from its block".to_string()))?
    }
}

impl RawSearchEngine {
    pub(super) fn document_text<'c>(
        &self,
        document: u32,
        cache: &'c mut BlockCache,
    ) -> Result<Cow<'c, str>> {
        let inner = &self.inner;
        match inner.documents.line(&inner.metadata, document, cache)? {
            StoredLine::Whole(line) => whole_text(line),
            StoredLine::Derived { text, .. } => Ok(Cow::Borrowed(text)),
        }
    }

    /// The line as the corpus gave it, or one that parses to the same fields.
    pub(super) fn document_json(&self, document: u32, cache: &mut BlockCache) -> Result<String> {
        let inner = &self.inner;
        if let StoredLine::Whole(line) = inner.documents.line(&inner.metadata, document, cache)? {
            return String::from_utf8(line.to_vec())
                .map_err(|_| Error::Corrupt("document is not UTF-8".to_string()));
        }
        Ok(serde_json::to_string(
            &self.document_value(document, cache)?,
        )?)
    }

    pub(super) fn document_value(
        &self,
        document: u32,
        cache: &mut BlockCache,
    ) -> Result<Map<String, Value>> {
        let inner = &self.inner;
        let (head_id, text, duration_ms) =
            match inner.documents.line(&inner.metadata, document, cache)? {
                StoredLine::Whole(line) => return Ok(serde_json::from_slice(line)?),
                StoredLine::Derived {
                    head,
                    text,
                    duration_ms,
                } => (head, text.to_string(), duration_ms),
            };
        let corrupt = || Error::Corrupt("document does not follow from its head".to_string());
        let missing_head = matches!(
            cache.heads.entry(head_id),
            std::collections::hash_map::Entry::Vacant(_)
        );
        if missing_head {
            let StoredLine::Whole(line) = inner.documents.line(&inner.metadata, head_id, cache)?
            else {
                return Err(Error::Corrupt("document head is not whole".to_string()));
            };
            let parsed = Head::new(head_id, serde_json::from_slice(line)?).ok_or_else(corrupt)?;
            cache.heads.insert(head_id, parsed);
        }
        let record = inner.metadata.document(document)?;
        let previous_text = self
            .document_text(document.saturating_sub(1), cache)?
            .into_owned();
        let next = document.saturating_add(1);
        let next_text = if widen(next) < inner.metadata.documents
            && inner.metadata.document(next)?.video == record.video
        {
            Some(self.document_text(next, cache)?.into_owned())
        } else {
            None
        };
        let head = cache.heads.get_mut(&head_id).ok_or_else(corrupt)?;
        head.line(
            document,
            &OwnFields {
                text: &text,
                start_ms: record.t_start_ms,
                duration_ms,
                previous_text: &previous_text,
                next_text: next_text.as_deref(),
            },
        )
        .ok_or_else(corrupt)?;
        Ok(std::mem::take(&mut head.fields))
    }
}

fn set_field(fields: &mut Map<String, Value>, field: &str, value: Value) {
    if let Some(slot) = fields.get_mut(field) {
        *slot = value;
    } else {
        fields.insert(field.to_string(), value);
    }
}

/// Writes `documents.blocks` and `documents.meta` from lines in document order.
pub(super) struct DocumentStoreWriter {
    documents: ColdWriter,
    metadata: ColdWriter,
    tokens: ByteColumnWriter,
    compression: Compression,
    block: BlockBuilder,
    blocks: Vec<BlockRecord>,
    head: Option<(u32, Head)>,
    previous_text: String,
    /// Held back until the line after it is known.
    pending: Option<Line>,
}

/// A line of the corpus.
pub(super) struct Line {
    pub(super) record: DocumentRecord,
    pub(super) tokens: u32,
    pub(super) text: String,
    pub(super) fields: Map<String, Value>,
    pub(super) json: String,
}

enum Compression {
    /// The first blocks, kept to train the dictionary that compresses them.
    Training(Vec<Vec<u8>>),
    Ready(Compressor<'static>),
}

#[derive(Default)]
struct BlockBuilder {
    first_document: u32,
    lines: u32,
    headers: Vec<u8>,
    bodies: Vec<u8>,
}

impl BlockBuilder {
    const fn next_document(&self) -> u32 {
        self.first_document.saturating_add(self.lines)
    }

    fn push(&mut self, head: u32, tag: u32, value: u32, body: &[u8]) {
        if self.lines == 0 {
            write_varint(self.first_document.saturating_sub(head), &mut self.headers);
        }
        write_varint(tag, &mut self.headers);
        write_varint(value, &mut self.headers);
        self.bodies.extend_from_slice(body);
        self.lines = self.lines.saturating_add(1);
    }

    /// The finished block, leaving an empty one that follows it.
    fn take(&mut self) -> Result<Vec<u8>> {
        let mut block = Vec::new();
        write_varint(block_length(self.headers.len())?, &mut block);
        block.append(&mut self.headers);
        block.append(&mut self.bodies);
        self.first_document = self.next_document();
        self.lines = 0;
        Ok(block)
    }
}

fn block_length(bytes: usize) -> Result<u32> {
    u32::try_from(bytes).map_err(|_| Error::InvalidInput("a line exceeds 4 GiB".to_string()))
}

/// Small or uniform corpora cannot train one and are stored without it.
fn train_dictionary(blocks: &[Vec<u8>]) -> Vec<u8> {
    let bytes = blocks.iter().map(Vec::len).sum::<usize>();
    zstd::dict::from_samples(blocks, (bytes / 64).min(MAX_DICTIONARY_BYTES)).unwrap_or_default()
}

impl DocumentStoreWriter {
    pub(super) fn create(index_path: &Path) -> Result<Self> {
        let mut metadata = ColdWriter::create(&index_path.join(METADATA_FILE))?;
        // Filled in once the counts are known.
        metadata.write_all(&[0; PREFIX_BYTES])?;
        Ok(Self {
            documents: ColdWriter::create(&index_path.join(DOCUMENTS_FILE))?,
            metadata,
            tokens: ByteColumnWriter::default(),
            compression: Compression::Training(Vec::new()),
            block: BlockBuilder::default(),
            blocks: Vec::new(),
            head: None,
            previous_text: String::new(),
            pending: None,
        })
    }

    pub(super) fn push(&mut self, line: Line) -> Result<()> {
        if let Some(pending) = self.pending.take() {
            let next_text = (line.record.video == pending.record.video).then_some(&*line.text);
            self.append(pending, next_text)?;
        }
        self.pending = Some(line);
        Ok(())
    }

    fn append(&mut self, line: Line, next_text: Option<&str>) -> Result<()> {
        let DocumentRecord { video, t_start_ms } = line.record;
        for number in [video, t_start_ms] {
            self.metadata.write_all(&number.to_le_bytes())?;
        }
        self.tokens.push(line.tokens);
        let document = self.block.next_document();
        if let Some((head, duration_ms)) = self.derivation(document, &line, next_text) {
            let tag = block_length(line.text.len().saturating_add(1))?;
            self.block
                .push(head, tag, duration_ms, line.text.as_bytes());
        } else {
            let json = line.json.as_bytes();
            self.block
                .push(document, 0, block_length(json.len())?, json);
            self.head = Head::new(document, line.fields).map(|head| (video, head));
        }
        self.previous_text = line.text;
        if self.block.lines == LINES_PER_BLOCK {
            self.finish_block()?;
        }
        Ok(())
    }

    /// The head and duration a reader needs to rebuild `line`, if those and
    /// its neighbours give back exactly the same fields.
    fn derivation(
        &mut self,
        document: u32,
        line: &Line,
        next_text: Option<&str>,
    ) -> Option<(u32, u32)> {
        let (_, head) = self
            .head
            .as_mut()
            .filter(|(video, _)| *video == line.record.video)?;
        let start_ms = line.record.t_start_ms;
        let end_ms = line.fields.get("t_end_ms")?.as_u64()?;
        let duration_ms = u32::try_from(end_ms.checked_sub(u64::from(start_ms))?).ok()?;
        let rebuilt = head.line(
            document,
            &OwnFields {
                text: &line.text,
                start_ms,
                duration_ms,
                previous_text: &self.previous_text,
                next_text,
            },
        )?;
        (*rebuilt == line.fields).then_some((head.document, duration_ms))
    }

    fn finish_block(&mut self) -> Result<()> {
        let block = self.block.take()?;
        match &mut self.compression {
            Compression::Training(blocks) => {
                blocks.push(block);
                if blocks.len() == TRAINING_BLOCKS {
                    self.start_compression()?;
                }
                Ok(())
            }
            Compression::Ready(compressor) => {
                write_block(compressor, &block, &mut self.documents, &mut self.blocks)
            }
        }
    }

    /// Trains the dictionary and writes everything held back for it.
    fn start_compression(&mut self) -> Result<()> {
        let Compression::Training(blocks) = &mut self.compression else {
            return Ok(());
        };
        let blocks = std::mem::take(blocks);
        let dictionary = train_dictionary(&blocks);
        let mut header = Vec::with_capacity(HEADER_BYTES);
        write_header(
            &mut header,
            DOCUMENTS_MAGIC,
            block_length(dictionary.len())?,
        );
        self.documents.write_all(&header)?;
        self.documents.write_all(&dictionary)?;
        let mut compressor = if dictionary.is_empty() {
            Compressor::new(COMPRESSION_LEVEL)?
        } else {
            Compressor::with_dictionary(COMPRESSION_LEVEL, &dictionary)?
        };
        for block in &blocks {
            write_block(
                &mut compressor,
                block,
                &mut self.documents,
                &mut self.blocks,
            )?;
        }
        self.compression = Compression::Ready(compressor);
        Ok(())
    }

    /// Completes both files and returns the number of blocks.
    pub(super) fn finish(mut self) -> Result<u32> {
        if let Some(line) = self.pending.take() {
            self.append(line, None)?;
        }
        let documents = self.block.next_document();
        if self.block.lines > 0 {
            self.finish_block()?;
        }
        self.start_compression()?;
        self.documents.finish()?;
        for block in &self.blocks {
            self.metadata.write_all(&block.offset.to_le_bytes())?;
            self.metadata
                .write_all(&block.compressed_length.to_le_bytes())?;
            self.metadata
                .write_all(&block.uncompressed_length.to_le_bytes())?;
        }
        self.metadata
            .write_all(&std::mem::take(&mut self.tokens).finish())?;
        let blocks = block_length(self.blocks.len())?;
        let mut prefix = Vec::with_capacity(PREFIX_BYTES);
        write_header(&mut prefix, METADATA_MAGIC, documents);
        prefix.extend_from_slice(&blocks.to_le_bytes());
        prefix.extend_from_slice(&LINES_PER_BLOCK.to_le_bytes());
        self.metadata.seek(SeekFrom::Start(0))?;
        self.metadata.write_all(&prefix)?;
        self.metadata.finish()?;
        Ok(blocks)
    }
}

fn write_block(
    compressor: &mut Compressor<'static>,
    block: &[u8],
    output: &mut ColdWriter,
    blocks: &mut Vec<BlockRecord>,
) -> Result<()> {
    let compressed = compressor.compress(block)?;
    blocks.push(BlockRecord {
        offset: output.position(),
        compressed_length: block_length(compressed.len())?,
        uncompressed_length: block_length(block.len())?,
    });
    Ok(output.write_all(&compressed)?)
}

/// Visits the text of every line in order, reading the store sequentially and
/// without filling the page cache.
pub(super) fn for_each_text(
    index_path: &Path,
    mut visit: impl FnMut(u32, &str) -> Result<()>,
) -> Result<()> {
    let table = DocumentTable::open(&index_path.join(METADATA_FILE), false)?;
    let mut documents = BufReader::with_capacity(
        256 * 1024,
        ColdReader::open(&index_path.join(DOCUMENTS_FILE))?,
    );
    let mut header = [0; HEADER_BYTES];
    documents.read_exact(&mut header)?;
    let mut dictionary = vec![0; widen(read_u32(&header, 8)?)];
    documents.read_exact(&mut dictionary)?;
    let mut decompressor = decompressor(&dictionary)?;
    let mut compressed = Vec::new();
    let mut document = 0_u32;
    for block in 0..block_length(table.blocks)? {
        let record = table.block(block)?;
        compressed.resize(widen(record.compressed_length), 0);
        documents.read_exact(&mut compressed)?;
        let block = decompress(&mut decompressor, &compressed, record.uncompressed_length)?;
        for line in BlockLines::new(&block, document)? {
            match line? {
                StoredLine::Whole(line) => visit(document, &whole_text(line)?)?,
                StoredLine::Derived { text, .. } => visit(document, text)?,
            }
            document = document.saturating_add(1);
        }
    }
    if widen(document) != table.documents {
        return Err(Error::Corrupt(
            "document store does not hold every document".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Handwritten, so a mistake shared by the writer and the reader shows.
    /// Two lines in one block. Distinct bytes expose endian, field-order and
    /// stride mistakes.
    fn metadata(legacy: bool) -> Vec<u8> {
        const HEADER: &[u8] = &[2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
        const BLOCK: &[u8] = &[7, 0, 0, 0, 0, 0, 0, 1, 5, 0, 0, 0, 6, 0, 0, 0];
        if legacy {
            return [
                b"RAWMET02",
                HEADER,
                &[0; 4],
                // Block, offset, length, video, tokens and start of a line.
                &[0x04, 0x03, 0x02, 0x01, 0x40, 0x30, 0x20, 0x10],
                &[0x88, 0x77, 0x66, 0x55, 0xef, 0xcd, 0xab, 0x90],
                &[0x01, 0x00, 0x00, 0x80, 0xff, 0xff, 0xff, 0xff],
                &[9, 0, 0, 0, 10, 0, 0, 0, 11, 0, 0, 0],
                &[12, 0, 0, 0, 13, 0, 0, 0, 14, 0, 0, 0],
                BLOCK,
            ]
            .concat();
        }
        [
            b"RAWMET03",
            HEADER,
            &[16, 0, 0, 0], // lines per block
            &[0xef, 0xcd, 0xab, 0x90, 0xff, 0xff, 0xff, 0xff],
            &[12, 0, 0, 0, 14, 0, 0, 0],
            BLOCK,
            // Token counts. The first exceeds a byte.
            &[0xff, 13],
            &[0, 0, 0, 0, 0x01, 0x00, 0x00, 0x80],
        ]
        .concat()
    }

    #[test]
    fn metadata_decodes_literal_little_endian_records() {
        let root = TempDir::new().expect("temp dir");
        let path = root.path().join("metadata.bin");
        for legacy in [true, false] {
            fs::write(&path, metadata(legacy)).expect("write metadata");
            let table = DocumentTable::open(&path, legacy).expect("open metadata");
            let record = |video, t_start_ms| DocumentRecord { video, t_start_ms };
            assert_eq!(
                table.document(0).expect("first"),
                record(0x90ab_cdef, u32::MAX)
            );
            assert_eq!(table.document(1).expect("second"), record(12, 14));
            assert_eq!(table.document_tokens(0).expect("tokens"), 0x8000_0001);
            assert_eq!(table.document_tokens(1).expect("tokens"), 13);
            let block = table.block(0).expect("block");
            assert_eq!(
                (
                    block.offset,
                    block.compressed_length,
                    block.uncompressed_length
                ),
                (0x0100_0000_0000_0007, 5, 6)
            );
            for document in [2, u32::MAX] {
                assert!(matches!(
                    table.document(document),
                    Err(Error::Corrupt(message)) if message.contains("out of bounds")
                ));
                assert!(table.document_tokens(document).is_err());
            }
            assert!(DocumentTable::open(&path, !legacy).is_err());
        }
    }

    #[test]
    fn metadata_of_any_other_length_is_rejected() {
        let root = TempDir::new().expect("temp dir");
        let path = root.path().join("metadata.bin");
        for legacy in [true, false] {
            let mut bytes = metadata(legacy);
            for length in 0..bytes.len() {
                fs::write(&path, &bytes[..length]).expect("write truncated metadata");
                // A list of large counts can end early; reading one then fails.
                let read =
                    DocumentTable::open(&path, legacy).and_then(|table| table.document_tokens(0));
                assert!(read.is_err(), "accepted length {length}");
            }
            bytes.push(0);
            fs::write(&path, bytes).expect("write oversized metadata");
            assert!(DocumentTable::open(&path, legacy).is_err());
        }
        let mut uncovered = metadata(false);
        uncovered[20] = 1; // two documents need two blocks of one line
        fs::write(&path, uncovered).expect("write uncovered metadata");
        assert!(DocumentTable::open(&path, false).is_err());
    }

    #[test]
    fn a_literal_block_decodes() {
        // The head is two lines back. Then a line, a whole line, and its first.
        let block = b"\x07\x02\x04\x05\x00\x02\x03\x00the{}of";
        let lines = BlockLines::new(block, 32)
            .expect("block")
            .collect::<Result<Vec<_>>>()
            .expect("lines");
        assert!(matches!(
            lines[..],
            [
                StoredLine::Derived {
                    head: 30,
                    text: "the",
                    duration_ms: 5
                },
                StoredLine::Whole(b"{}"),
                StoredLine::Derived {
                    head: 33,
                    text: "of",
                    duration_ms: 0
                },
            ]
        ));
    }

    #[test]
    fn a_damaged_block_is_an_error_and_never_a_panic() {
        let block = b"\x07\x02\x04\x05\x00\x02\x03\x00the{}of";
        let read = |bytes: &[u8], document| {
            BlockLines::new(bytes, document)?.collect::<Result<Vec<_>>>()?;
            Ok::<_, Error>(())
        };
        for length in 0..block.len() {
            assert!(read(&block[..length], 32).is_err(), "accepted {length}");
        }
        assert!(read(block, 1).is_err(), "a head before the first document");
        assert!(read(b"\x03\x00\x02\x00a", 0).is_err(), "a line without one");
        for index in 0..block.len() {
            for byte in 0..=u8::MAX {
                let mut damaged = block.to_vec();
                damaged[index] = byte;
                let _ = read(&damaged, 32);
            }
        }
    }
}
