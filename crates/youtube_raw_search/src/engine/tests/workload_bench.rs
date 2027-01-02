//! Ignored release-mode timings for the search hot path.
//!
//! ```sh
//! scripts/perf/hot-paths.sh
//! ```
#![allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::print_stdout
)]

use super::*;
use crate::format::write_varint;
use std::io::Write;
use std::time::Instant;

const VIDEOS: usize = 2_000;
const CHUNKS_PER_VIDEO: usize = 50;
const RARE_WORDS: u64 = 4_000;

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        self.0
    }
}

fn report(name: &str, elapsed_ms: u128, iters: u32, checksum: u64) {
    let unit_ns = elapsed_ms
        .saturating_mul(1_000_000)
        .checked_div(u128::from(iters.max(1)))
        .unwrap_or(0);
    println!(
        "BENCH name={name} elapsed_ms={elapsed_ms} iters={iters} unit_ns={unit_ns} checksum={checksum}"
    );
}

fn grouped(query: &str) -> SearchParams {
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

fn write_corpus(chunks_path: &std::path::Path) {
    let mut chunks = std::fs::File::create(chunks_path).expect("chunks");
    let mut rng = Lcg(0x517C_C1B7_2722_0A95);
    for video in 0..VIDEOS {
        let rare = format!("w{video:04}");
        let views = u64::try_from(video)
            .unwrap_or(0)
            .saturating_mul(17)
            .saturating_add(1_000);
        for chunk in 0..CHUNKS_PER_VIDEO {
            let extra =
                usize::try_from(rng.next().checked_rem(RARE_WORDS).unwrap_or(0)).unwrap_or(0);
            let text = format!("the this rust compiler {rare} token{extra}");
            let start_ms = u32::try_from(chunk).unwrap_or(0).saturating_mul(5_000);
            let document = json!({
                "id": format!("v{video}-{chunk}"),
                "video_id": format!("v{video}"),
                "title": format!("the rust {rare}"),
                "text": text,
                "youtuber_handle": format!("@creator{}", video % 40),
                "youtuber_name": "Creator",
                "t_start_ms": start_ms,
                "t_end_ms": start_ms.saturating_add(4_000),
                "published_at_timestamp": i64::try_from(video).unwrap_or(0).saturating_add(1_700_000_000),
                "view_count": views,
                "like_count": views / 20,
                "comment_count": views / 100,
            });
            writeln!(chunks, "{document}").expect("write chunk");
        }
    }
}

fn touch_response(value: &serde_json::Value) -> u64 {
    let found = value
        .get("found")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let groups = u64::try_from(
        value
            .get("grouped_hits")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len),
    )
    .unwrap_or(0);
    let snippet = u64::try_from(
        value
            .pointer("/grouped_hits/0/hits/0/highlights/0/snippet")
            .and_then(serde_json::Value::as_str)
            .map_or(0, str::len),
    )
    .unwrap_or(0);
    found.wrapping_add(groups).wrapping_add(snippet)
}

#[test]
#[ignore = "release timing harness; run scripts/perf/hot-paths.sh"]
fn workload_varint_decode() {
    let mut encoded = Vec::new();
    let mut values = Vec::with_capacity(100_000);
    let mut state = 0x9E37_79B9_u32;
    for _ in 0..100_000 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let value = match state % 20 {
            0..=14 => state % 120,
            15..=17 => 200 + state % 20_000,
            _ => 40_000 + state % 2_000_000,
        };
        values.push(value);
        write_varint(value, &mut encoded);
    }
    let mut checksum = 0_u64;
    let started = Instant::now();
    let iters = 40;
    for _ in 0..iters {
        let mut cursor = 0_usize;
        for expected in &values {
            let decoded = read_varint(std::hint::black_box(&encoded), &mut cursor, encoded.len())
                .expect("varint");
            checksum = checksum.wrapping_add(u64::from(decoded ^ expected));
        }
        assert_eq!(cursor, encoded.len());
    }
    report(
        "varint_decode",
        started.elapsed().as_millis(),
        iters,
        std::hint::black_box(checksum),
    );
}

#[test]
#[ignore = "release timing harness; run scripts/perf/hot-paths.sh"]
fn workload_highlighted_snippets() {
    let text = "The Rust compiler maps memory and search performance onto a compact index. \
                This transcript keeps going so the snippet window has real words around the \
                match, including CSS which I think is dead now and a few HTML <tags> & quotes.";
    let terms = ordered_tokens("rust compiler memory search css which");
    let mut checksum = 0_u64;
    let started = Instant::now();
    let iters = 2_000;
    for _ in 0..iters {
        let snippet =
            highlighted_snippet(std::hint::black_box(text), &terms, 360).expect("snippet");
        checksum = checksum.wrapping_add(u64::try_from(snippet.len()).unwrap_or(0));
        std::hint::black_box(snippet);
    }
    report(
        "highlighted_snippet",
        started.elapsed().as_millis(),
        iters,
        checksum,
    );
}

#[test]
#[ignore = "release timing harness; run scripts/perf/hot-paths.sh"]
fn workload_index_build_and_search() {
    let root = tempfile::TempDir::new().expect("temp");
    let chunks_path = root.path().join("chunks.jsonl");
    let channels_path = root.path().join("channels.jsonl");
    let index_path = root.path().join("index");
    write_corpus(&chunks_path);
    std::fs::write(
        &channels_path,
        "{\"id\":\"creator\",\"name\":\"Creator\",\"handle\":\"@creator0\"}\n",
    )
    .expect("channels");

    let started = Instant::now();
    let report_build = build_index(&chunks_path, &channels_path, &index_path).expect("build");
    let build_ms = started.elapsed().as_millis();
    println!(
        "BENCH name=index_build elapsed_ms={build_ms} iters=1 unit_ns={} checksum={} documents={}",
        build_ms.saturating_mul(1_000_000),
        report_build.documents,
        report_build.documents,
    );

    let started = Instant::now();
    accelerate_generation(&index_path).expect("accelerate");
    let accelerate_ms = started.elapsed().as_millis();
    println!(
        "BENCH name=index_accelerate elapsed_ms={accelerate_ms} iters=1 unit_ns={} checksum=0",
        accelerate_ms.saturating_mul(1_000_000),
    );

    let engine = RawSearchEngine::open(&index_path).expect("open");
    let queries = [
        ("search_common_the", "the", 8_u32),
        ("search_conjunction_the_this", "the this", 8),
        ("search_rare_term", "w0010", 30),
        ("search_phrase", "\"rust compiler\"", 10),
        ("search_typo", "russt", 10),
    ];
    for (name, query, iters) in queries {
        let params = grouped(query);
        if name == "search_phrase" {
            set_phrase_bigram_fast_path(false);
            let positions = engine.search(&params).expect("position phrase");
            set_phrase_bigram_fast_path(true);
            let bigrams = engine.search(&params).expect("bigram phrase");
            assert_eq!(
                bigrams, positions,
                "quoted bigram phrase diverged from positions"
            );
            set_phrase_bigram_fast_path(false);
            let mut checksum = 0_u64;
            let started = Instant::now();
            for _ in 0..iters {
                let response = engine
                    .search(std::hint::black_box(&params))
                    .expect("position search");
                checksum = checksum.wrapping_add(touch_response(&response));
            }
            report(
                "search_phrase_positions",
                started.elapsed().as_millis(),
                iters,
                checksum,
            );
            set_phrase_bigram_fast_path(true);
        }
        let warmup = engine.search(&params).expect("warmup");
        assert!(warmup.get("found").is_some(), "{name} missing found");
        let mut checksum = 0_u64;
        let started = Instant::now();
        for _ in 0..iters {
            let response = engine
                .search(std::hint::black_box(&params))
                .expect("search");
            checksum = checksum.wrapping_add(touch_response(&response));
        }
        report(name, started.elapsed().as_millis(), iters, checksum);
    }
}
