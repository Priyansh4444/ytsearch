use super::super::conjunction::TARGETED_TEXT_CHECKPOINT_QUERIES;
use super::*;
use std::sync::atomic::Ordering;

struct CorpusShape {
    videos: u32,
    per_video: u32,
    /// Documents whose text contains design, manual, and works.
    design_docs: u32,
    /// Leading design documents where those words are adjacent.
    adjacent_design_docs: u32,
    manual_docs: u32,
    alpha_docs: u32,
    beta_start: u32,
    beta_docs: u32,
    /// Videos starting at 10 whose titles contain alpha, forcing title expansion.
    alpha_title_videos: u32,
}

fn write_corpus(chunks: &Path, shape: &CorpusShape) {
    let mut file = File::create(chunks).expect("chunks");
    let beta_end = shape.beta_start.saturating_add(shape.beta_docs);
    let alpha_title_end = 10_u32.saturating_add(shape.alpha_title_videos);
    let mut doc = 0_u32;
    for video in 0..shape.videos {
        let title = if video == 0 {
            "the lecture".to_string()
        } else if video >= 10 && video < alpha_title_end {
            "alpha weekly".to_string()
        } else {
            format!("notes {video}")
        };
        for seq in 0..shape.per_video {
            let mut text = String::from("the commonword holds a sentence");
            if doc < shape.adjacent_design_docs {
                text.push_str(" design manual works");
            } else if doc < shape.design_docs {
                text.push_str(" design extra manual works");
            } else if doc < shape.manual_docs {
                text.push_str(" manual");
            }
            if doc < shape.alpha_docs {
                text.push_str(" alpha");
            }
            if doc >= shape.beta_start && doc < beta_end {
                text.push_str(" beta");
            }
            writeln!(
                file,
                "{}",
                json!({
                    "id": format!("d-{doc}"),
                    "video_id": format!("v-{video}"),
                    "title": title,
                    "text": text,
                    "youtuber_id": "channel",
                    "youtuber_handle": "@bench",
                    "youtuber_name": "Bench",
                    "t_start_ms": seq.saturating_mul(1_000),
                    "published_at_timestamp": i64::from(video),
                    "view_count": u64::from(video).saturating_add(1),
                })
            )
            .expect("write chunk");
            doc = doc.saturating_add(1);
        }
    }
}

fn build_corpus(root: &Path, shape: &CorpusShape) -> PathBuf {
    let chunks = root.join("chunks.jsonl");
    let channels = root.join("channels.jsonl");
    let index = root.join("index");
    write_corpus(&chunks, shape);
    File::create(&channels).expect("channels");
    build_index(&chunks, &channels, &index).expect("build index");
    index
}

fn parity_shape() -> CorpusShape {
    CorpusShape {
        videos: 45,
        per_video: 100,
        design_docs: 20,
        adjacent_design_docs: 10,
        manual_docs: 400,
        alpha_docs: 2_000,
        beta_start: 2_000,
        beta_docs: 2_000,
        alpha_title_videos: 20,
    }
}

fn search_params(query: &str) -> SearchParams {
    SearchParams {
        q: query.to_string(),
        query_by: Some("text,title".to_string()),
        group_by: Some("video_id".to_string()),
        group_limit: Some(3),
        limit: Some(10),
        offset: Some(0),
        ..SearchParams::default()
    }
}

fn assert_matches_materialized(engine: &RawSearchEngine, params: &SearchParams) {
    let parsed = parse_query(&params.q).expect("parse");
    let fields = query_fields(
        params.query_by.as_deref(),
        params.prioritize_token_position.unwrap_or(true),
    )
    .expect("fields");
    let excluded = engine
        .excluded_documents(&parsed.excluded_terms, &parsed.excluded_phrases, fields)
        .expect("excluded");
    let lists = engine
        .exact_term_matches(&parsed.terms, fields)
        .expect("materialized lists");
    let matches = intersect_all_borrowed(&lists);
    let materialized = engine
        .complete_quoted(params, parsed, fields, &excluded, matches)
        .expect("materialized quoted");
    let streamed = engine.search(params).expect("streamed quoted");
    assert_eq!(streamed, materialized, "query {}", params.q);
}

fn materialized_excluded_phrase(
    engine: &RawSearchEngine,
    phrase: &[String],
    fields: QueryFields,
) -> Vec<u32> {
    let mut terms = Vec::new();
    for term in phrase {
        if terms.iter().any(|seen| seen == term) {
            continue;
        }
        terms.push(term.clone());
    }
    let mut lists = Vec::new();
    for term in &terms {
        lists.push(
            engine
                .matches_for_term(
                    term,
                    QueryFields {
                        exact_mask: 0,
                        ..fields
                    },
                )
                .expect("excluded term"),
        );
    }
    let candidates = intersect_all_borrowed(&lists);
    if candidates.is_empty() {
        return Vec::new();
    }
    let targets = engine.position_targets(&candidates).expect("targets");
    let phrase_matches = engine
        .phrase_field_matches(phrase, fields, &targets, 0)
        .expect("phrase");
    engine
        .retain_position_phrase_matches(candidates, &phrase_matches)
        .expect("retain")
        .into_iter()
        .map(DocMatch::document)
        .collect()
}

#[test]
fn quoted_conjunction_matches_materialized_lists_with_and_without_checkpoints() {
    let root = TempDir::new().expect("temp dir");
    let index = build_corpus(root.path(), &parity_shape());
    {
        let engine = RawSearchEngine::open(&index).expect("open schema 7");
        check_quoted_parity(&engine, false);
    }
    accelerate_generation(&index).expect("schema 9");
    let engine = RawSearchEngine::open(&index).expect("open schema 9");
    check_quoted_parity(&engine, true);
}

fn check_quoted_parity(engine: &RawSearchEngine, checkpoints: bool) {
    let fields = query_fields(Some("text,title"), true).expect("fields");
    let parsed = parse_query("\"the design manual works\"").expect("parse");
    let proven = engine
        .proven_conjunction_term(&parsed.terms, fields)
        .expect("proof")
        .expect("design is provably smallest");
    assert_eq!(parsed.terms.get(proven).map(String::as_str), Some("design"));

    let alpha = parse_query("\"alpha beta\"").expect("parse alpha");
    assert!(
        engine
            .proven_conjunction_term(&alpha.terms, fields)
            .expect("alpha proof")
            .is_none(),
        "overlapping title expansion must keep the materialized fallback"
    );

    // Search before the materialized phrase walk. That walk builds in-memory
    // checkpoints, which would hide the cold schema-7 linear scan.
    let quoted = search_params("\"the design manual works\"");
    TARGETED_TEXT_CHECKPOINT_QUERIES.store(0, Ordering::Relaxed);
    let cold = engine.search(&quoted).expect("cold quoted search");
    let checkpoint_queries = TARGETED_TEXT_CHECKPOINT_QUERIES.load(Ordering::Relaxed);
    if checkpoints {
        assert!(
            checkpoint_queries > 0,
            "schema 9 should seek resident checkpoints"
        );
    } else {
        assert_eq!(checkpoint_queries, 0);
    }
    assert_matches_materialized(engine, &quoted);
    assert_eq!(engine.search(&quoted).expect("repeat quoted search"), cold);

    let mut slop = search_params("\"design manual\"");
    slop.phrase_slop = Some(1);
    assert_matches_materialized(engine, &slop);
    assert_matches_materialized(engine, &search_params("the \"design manual\""));
    assert_matches_materialized(engine, &search_params("\"alpha beta\""));
    let mut title_only = search_params("\"the design\"");
    title_only.query_by = Some("title".to_string());
    assert_matches_materialized(engine, &title_only);
    assert_matches_materialized(engine, &search_params("manual -\"design manual\""));

    let excluded = parse_query("manual -\"design manual\"").expect("excluded parse");
    let phrase = excluded.excluded_phrases.first().expect("excluded phrase");
    assert_eq!(
        engine
            .excluded_phrase_documents(phrase, fields)
            .expect("streamed excluded"),
        materialized_excluded_phrase(engine, phrase, fields)
    );

    let targets = engine
        .matches_for_term("design", fields_for_term(fields, 1))
        .expect("design");
    let entry = engine
        .inner
        .lexicon
        .lookup("the")
        .expect("lookup")
        .expect("the");
    let scored_fields = fields_for_term(fields, 0);
    let full = engine
        .matches_for_term("the", scored_fields)
        .expect("full the");
    let targeted = engine
        .matches_for_entry_targets(entry, scored_fields, &targets)
        .expect("targeted the");
    let full_by_document = full
        .iter()
        .map(|candidate| (candidate.document(), *candidate))
        .collect::<HashMap<_, _>>();
    assert_eq!(targeted.len(), targets.len());
    for candidate in targeted {
        let expected = full_by_document
            .get(&candidate.document())
            .expect("design document contains the");
        assert_eq!(candidate.score.to_bits(), expected.score.to_bits());
        assert_eq!(candidate.matches_text(), expected.matches_text());
        assert_eq!(candidate.exact_mask(), expected.exact_mask());
        assert_eq!(
            candidate.all_retained_exact(),
            expected.all_retained_exact()
        );
    }
}

// The allocation benchmark uses glibc counters and Linux /proc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod benchmark {
    use super::*;
    use std::time::Instant;

    fn docmatch_bytes(lists: &[Vec<DocMatch>]) -> usize {
        lists.iter().fold(0_usize, |total, list| {
            total.saturating_add(list.capacity().saturating_mul(size_of::<DocMatch>()))
        })
    }

    fn rss_kb() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        status
            .lines()
            .find_map(|line| {
                let rest = line.strip_prefix("VmRSS:")?;
                rest.split_whitespace().next()?.parse().ok()
            })
            .unwrap_or(0)
    }

    #[repr(C)]
    struct Mallinfo2 {
        arena: usize,
        ordblks: usize,
        smblks: usize,
        hblks: usize,
        hblkhd: usize,
        usmblks: usize,
        fsmblks: usize,
        uordblks: usize,
        fordblks: usize,
        keepcost: usize,
    }

    unsafe extern "C" {
        fn mallinfo2() -> Mallinfo2;
        fn malloc_trim(pad: usize) -> i32;
    }

    fn heap_bytes() -> usize {
        // SAFETY: mallinfo2 reads allocator counters and does not dereference caller memory.
        let info = unsafe { mallinfo2() };
        info.uordblks.saturating_add(info.hblkhd)
    }

    fn trim_heap() {
        // SAFETY: malloc_trim releases free allocator arenas; pad 0 keeps none.
        unsafe {
            malloc_trim(0);
        }
    }

    /// Heap and RSS retained by `value` after `make` returns. The value stays
    /// alive through the read, so a search shorter than a sample interval cannot
    /// hide its posting lists.
    fn retained<T>(make: impl FnOnce() -> T) -> (T, u64, usize) {
        trim_heap();
        let rss_base = rss_kb();
        let heap_base = heap_bytes();
        let value = make();
        (
            value,
            rss_kb().saturating_sub(rss_base),
            heap_bytes().saturating_sub(heap_base),
        )
    }

    fn materialized_quoted(engine: &RawSearchEngine, params: &SearchParams) -> Value {
        let parsed = parse_query(&params.q).expect("parse");
        let fields = query_fields(
            params.query_by.as_deref(),
            params.prioritize_token_position.unwrap_or(true),
        )
        .expect("fields");
        let excluded = engine
            .excluded_documents(&parsed.excluded_terms, &parsed.excluded_phrases, fields)
            .expect("excluded");
        let lists = engine
            .exact_term_matches(&parsed.terms, fields)
            .expect("lists");
        let matches = intersect_all_borrowed(&lists);
        let rendered = engine
            .complete_quoted(params, parsed, fields, &excluded, matches)
            .expect("render");
        // Keep the posting lists alive until rendering finishes, as the old
        // search_quoted binding did.
        std::hint::black_box(&lists);
        rendered
    }

    #[test]
    #[ignore = "release-mode latency and allocation comparison for quoted conjunction"]
    fn quoted_posting_bench() {
        let root = TempDir::new().expect("temp dir");
        let shape = CorpusShape {
            videos: 200,
            per_video: 200,
            design_docs: 100,
            adjacent_design_docs: 50,
            manual_docs: 4_000,
            alpha_docs: 15_000,
            beta_start: 15_000,
            beta_docs: 15_000,
            alpha_title_videos: 0,
        };
        let index = build_corpus(root.path(), &shape);
        accelerate_generation(&index).expect("schema 9");
        let engine = RawSearchEngine::open(&index).expect("open");
        let queries = [
            "\"the design manual\"",
            "\"the design manual works\"",
            "\"the design manual\"",
        ];
        let mut slop = search_params(queries[2]);
        slop.phrase_slop = Some(2);
        let requests = [search_params(queries[0]), search_params(queries[1]), slop];
        for params in &requests {
            measure_quoted_query(&engine, params);
        }
        measure_jsonl_parse(&root.path().join("chunks.jsonl"));
    }

    fn measure_quoted_query(engine: &RawSearchEngine, params: &SearchParams) {
        let streamed = engine.search(params).expect("stream");
        let materialized = materialized_quoted(engine, params);
        assert_eq!(streamed, materialized, "bench parity {}", params.q);
        let checksum = blake3::hash(streamed.to_string().as_bytes());
        let parsed = parse_query(&params.q).expect("parse");
        let fields = query_fields(Some("text,title"), true).expect("fields");
        let (materialized_bytes, materialized_rss, materialized_heap) = {
            let (held, rss, heap) = retained(|| {
                let lists = engine
                    .exact_term_matches(&parsed.terms, fields)
                    .expect("lists");
                let matches = intersect_all_borrowed(&lists);
                (lists, matches)
            });
            let bytes = docmatch_bytes(&held.0);
            std::hint::black_box(held);
            (bytes, rss, heap)
        };
        let (streamed_bytes, streamed_rss, streamed_heap) = {
            let (matches, rss, heap) = retained(|| {
                engine
                    .exact_conjunction(&parsed.terms, fields)
                    .expect("conjunction")
            });
            let bytes = matches.capacity().saturating_mul(size_of::<DocMatch>());
            std::hint::black_box(matches);
            (bytes, rss, heap)
        };
        println!(
            "query {:?} checksum {} docs {} materialized_posting_bytes {} streamed_result_bytes {}",
            params.q,
            checksum.to_hex(),
            engine.inner.manifest.documents,
            materialized_bytes,
            streamed_bytes,
        );
        println!(
            "  retained materialized rss_kb {materialized_rss} heap_bytes {materialized_heap} | streamed rss_kb {streamed_rss} heap_bytes {streamed_heap}",
        );
        let iterations = 8_u32;
        let cold_materialized = Instant::now();
        std::hint::black_box(materialized_quoted(engine, params));
        let cold_materialized = cold_materialized.elapsed();
        let cold_streamed = Instant::now();
        std::hint::black_box(engine.search(params).expect("search"));
        let cold_streamed = cold_streamed.elapsed();
        for _ in 0..2_u32 {
            std::hint::black_box(materialized_quoted(engine, params));
            std::hint::black_box(engine.search(params).expect("search"));
        }
        let warm_materialized = Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(materialized_quoted(engine, params));
        }
        let warm_materialized = warm_materialized.elapsed();
        let warm_streamed = Instant::now();
        for _ in 0..iterations {
            std::hint::black_box(engine.search(params).expect("search"));
        }
        let warm_streamed = warm_streamed.elapsed();
        println!(
            "  cold materialized {} us streamed {} us | warm x{iterations} materialized {} us streamed {} us",
            cold_materialized.as_micros(),
            cold_streamed.as_micros(),
            warm_materialized.as_micros(),
            warm_streamed.as_micros(),
        );
    }

    fn measure_jsonl_parse(chunks: &Path) {
        let sample = std::fs::read_to_string(chunks).expect("reread chunks");
        let lines: Vec<&str> = sample.lines().take(4_000).collect();
        let owned_started = Instant::now();
        for line in &lines {
            let document: IndexDocument = serde_json::from_str(line).expect("owned");
            std::hint::black_box(document.text.len());
        }
        let owned = owned_started.elapsed();
        let borrowed_started = Instant::now();
        for line in &lines {
            let document: BorrowedDocument<'_> = serde_json::from_str(line).expect("borrowed");
            std::hint::black_box(document.text.len());
        }
        let borrowed = borrowed_started.elapsed();
        println!(
            "jsonl parse {} lines owned {} us borrowed {} us",
            lines.len(),
            owned.as_micros(),
            borrowed.as_micros(),
        );
    }

    #[derive(Deserialize)]
    struct BorrowedDocument<'a> {
        #[serde(borrow)]
        text: std::borrow::Cow<'a, str>,
    }
}
