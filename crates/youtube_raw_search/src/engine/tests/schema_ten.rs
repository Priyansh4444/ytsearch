//! Schemas 10 and 11 hold what schemas 6 to 9 held. The fixture is a generation
//! that the last schema-9 builder wrote, so the old encodings are its bytes and
//! not this code's idea of them. Schema 10 is schema 11 with the bigram sidecars
//! of schema 9.

use super::accelerators::TEST_CONFIG;
use super::*;
use crate::engine::reencode::{reencode, same_generation};

/// The fixture as schema 9, or reduced to the files of an older schema, whose
/// encodings are the same.
fn legacy_generation(schema: u8) -> (TempDir, RawSearchEngine) {
    let root = TempDir::new().expect("temp dir");
    let index = root.path().join("legacy");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema-9");
    fs::create_dir(&index).expect("index directory");
    for name in GENERATION_FILES.iter().chain([&MANIFEST_FILE]) {
        fs::copy(fixture.join(name), index.join(name)).expect("copy fixture file");
    }
    let files = match schema {
        6 => 9,
        7 => 11,
        _ => 14,
    };
    let manifest_path = index.join(MANIFEST_FILE);
    let mut manifest: Manifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest.schema_version = schema;
    manifest.files = manifest_files(&index, GENERATION_FILES.split_at(files).0).unwrap();
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let engine = RawSearchEngine::open(&index).expect("open legacy generation");
    (root, engine)
}

fn queries() -> Vec<SearchParams> {
    let mut queries = Vec::new();
    for query in [
        "the",
        "the end",
        "\"the end\"",
        "\"of the\" fire",
        "react problem",
        "café",
        "東京 world",
        "wor",
        "servr",
        "the -react",
        "tabs quotes",
    ] {
        for group_by in [Some("video_id".to_string()), None] {
            for sort_by in [None, Some("published_at_timestamp:desc".to_string())] {
                for page in [1, 2] {
                    queries.push(SearchParams {
                        group_by: group_by.clone(),
                        sort_by: sort_by.clone(),
                        page: Some(page),
                        per_page: Some(5),
                        offset: None,
                        limit: None,
                        ..grouped_query(query)
                    });
                }
            }
        }
        queries.push(SearchParams {
            filter_by: Some("youtuber_handle:=@creator2".to_string()),
            ..grouped_query(query)
        });
    }
    queries
}

fn reencoded(source: &RawSearchEngine, root: &TempDir) -> RawSearchEngine {
    builder::set_bigram_document_minimum(8);
    let output = root.path().join("reencoded");
    let (engine, postings) = reencode(source, &output, TEST_CONFIG).expect("reencode");
    builder::set_bigram_document_minimum(MIN_BIGRAM_TERM_DOCUMENTS);
    assert!(postings > 4_000, "compared {postings} postings");
    engine
}

fn lines(engine: &RawSearchEngine) -> Vec<Value> {
    let mut cache = BlockCache::default();
    (0..engine.inner.manifest.documents)
        .map(|document| {
            let line = engine.document_json(document, &mut cache).expect("line");
            serde_json::from_str(&line).expect("line JSON")
        })
        .collect()
}

#[test]
fn a_schema_nine_generation_reencodes_to_the_same_facts_and_answers() {
    let (root, legacy) = legacy_generation(9);
    let current = reencoded(&legacy, &root);
    assert_eq!(current.inner.manifest.schema_version, SCHEMA_VERSION);
    assert_eq!(lines(&legacy), lines(&current));
    for params in queries() {
        assert_eq!(
            legacy.search(&params).expect("schema 9 search"),
            current.search(&params).expect("current search"),
            "the current schema changed the answer to {params:?}"
        );
    }
    // The point of it all.
    let size = |engine: &RawSearchEngine, name: &str| engine.inner.manifest.files[name].bytes;
    for name in [POSTINGS_FILE, METADATA_FILE, VIDEOS_FILE, DOCUMENTS_FILE] {
        assert!(
            size(&current, name) * 10 < size(&legacy, name) * 8,
            "{name} is {} bytes, was {}",
            size(&current, name),
            size(&legacy, name)
        );
    }
}

#[test]
fn every_older_schema_still_opens_and_answers() {
    let (_root, nine) = legacy_generation(9);
    let (_root, seven) = legacy_generation(7);
    let (_root, six) = legacy_generation(6);
    assert!(seven.inner.text_bigrams.is_some() && seven.inner.accelerators.is_none());
    assert!(six.inner.text_bigrams.is_none() && six.inner.accelerators.is_none());
    for params in queries() {
        let expected = nine.search(&params).expect("schema 9 search");
        assert_eq!(
            seven.search(&params).expect("schema 7 search"),
            expected,
            "schema 7 differs from schema 9 for {params:?}"
        );
        // Without bigrams, near-equal lines of a video may rank differently.
        assert_eq!(
            six.search(&params).expect("schema 6 search")["found"],
            expected["found"],
            "schema 6 finds something else for {params:?}"
        );
    }
}

/// The generation that the last schema-10 builder made of the same corpus.
fn schema_ten_generation(legacy: &RawSearchEngine, root: &TempDir) -> RawSearchEngine {
    drop(reencoded(legacy, root));
    let index = root.path().join("schema-10");
    fs::create_dir(&index).unwrap();
    for name in GENERATION_FILES.iter().chain([&MANIFEST_FILE]) {
        let sidecar = [bigram::TEXT_BIGRAM_FILE, bigram::TITLE_BIGRAM_FILE].contains(name);
        let generation = if sidecar { "legacy" } else { "reencoded" };
        fs::copy(root.path().join(generation).join(name), index.join(name)).unwrap();
    }
    let manifest_path = index.join(MANIFEST_FILE);
    let mut manifest: Manifest =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest.schema_version = 10;
    manifest.files = manifest_files(&index, &GENERATION_FILES).unwrap();
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(
        RawSearchEngine::open_newly_built(&index).is_err(),
        "a builder's schema-10 generation was accepted"
    );
    RawSearchEngine::open(&index).expect("open schema 10")
}

#[test]
fn a_schema_ten_generation_opens_and_answers_as_schema_eleven() {
    let (root, legacy) = legacy_generation(9);
    let ten = schema_ten_generation(&legacy, &root);
    let eleven = RawSearchEngine::open(&root.path().join("reencoded")).unwrap();
    same_generation(&ten, &eleven).expect("the same facts");

    let term = |term| eleven.inner.lexicon.lookup(term).unwrap().unwrap().term;
    let pair = bigram::BigramKey::new(term("the"), term("end"));
    for engine in [&ten, &eleven] {
        let pairs = engine.inner.text_bigrams.as_ref().unwrap();
        assert!(pairs.covers(pair).unwrap() && !pairs.lookup(pair).unwrap().is_empty());
    }
    for params in queries() {
        assert_eq!(
            ten.search(&params).expect("schema 10 search"),
            eleven.search(&params).expect("schema 11 search"),
            "schema 11 changed the answer to {params:?}"
        );
    }
}

#[test]
fn a_file_of_the_other_encoding_is_rejected() {
    let (root, legacy) = legacy_generation(9);
    drop(reencoded(&legacy, &root));
    for name in [POSTINGS_FILE, DOCUMENTS_FILE, METADATA_FILE] {
        for (generation, other) in [("legacy", "reencoded"), ("reencoded", "legacy")] {
            let mixed = root.path().join("mixed");
            fs::create_dir(&mixed).unwrap();
            for file in GENERATION_FILES.iter().chain([&MANIFEST_FILE]) {
                fs::copy(root.path().join(generation).join(file), mixed.join(file)).unwrap();
            }
            fs::copy(root.path().join(other).join(name), mixed.join(name)).unwrap();
            let manifest_path = mixed.join(MANIFEST_FILE);
            let mut manifest: Manifest =
                serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
            manifest.files = manifest_files(&mixed, &GENERATION_FILES).unwrap();
            fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            assert!(
                matches!(
                    RawSearchEngine::open(&mixed),
                    Err(Error::Corrupt(message)) if message.contains("wrong magic")
                ),
                "{generation} opened with the {other} {name}"
            );
            fs::remove_dir_all(&mixed).unwrap();
        }
    }
}

fn build(lines: &[Value], root: &TempDir, name: &str) -> RawSearchEngine {
    let index = root.path().join(name);
    let lines = lines.iter().map(|line| Ok(line.to_string()));
    builder::build_index_from_lines(lines, Vec::new(), &index).expect("build");
    RawSearchEngine::open(&index).expect("open")
}

type Change = fn(&mut Value);

/// A comparison that cannot fail would make the proof worthless.
#[test]
fn the_comparison_finds_every_kind_of_changed_fact() {
    let (root, legacy) = legacy_generation(7);
    let original = lines(&legacy);
    let base = build(&original, &root, "base");
    let changes: [(&str, Change); 8] = [
        ("text", |line| line["text"] = json!("the end of the world")),
        ("case", |line| {
            line["text"] = json!(line["text"].as_str().unwrap().to_uppercase());
        }),
        ("title", |line| line["title"] = json!("Another title")),
        ("start", |line| {
            line["t_start_ms"] = json!(line["t_start_ms"].as_u64().unwrap() + 1);
        }),
        ("end", |line| {
            line["t_end_ms"] = json!(line["t_end_ms"].as_u64().unwrap() + 1);
        }),
        ("neighbour", |line| line["prev_text"] = json!("changed")),
        ("extra field", |line| line["note"] = json!(1)),
        ("creator", |line| line["youtuber_handle"] = json!("@other")),
    ];
    for (change, apply) in changes {
        let mut lines = original.clone();
        // The first line of a video, so that its title and creator count.
        let first = lines
            .iter()
            .position(|line| line["id"] == "vid_05-abc_0")
            .expect("first line");
        apply(&mut lines[first]);
        let rebuilt = build(&lines, &root, change);
        assert!(
            same_generation(&base, &rebuilt).is_err(),
            "a changed {change} went unnoticed"
        );
        fs::remove_dir_all(root.path().join(change)).unwrap();
    }
    same_generation(&base, &build(&original, &root, "again")).expect("equal corpora");
}

/// Any line that the builder accepts comes back with the same fields.
#[test]
fn arbitrary_lines_survive_the_store() {
    let (root, legacy) = legacy_generation(7);
    let ordinary = lines(&legacy);
    let mut state = 0x9e37_79b9_u64;
    let mut next = |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(state >> 33).expect("31 bits") % bound
    };
    let values = [
        json!(null),
        json!(""),
        json!(0),
        json!(-1),
        json!(1.5),
        json!(u64::MAX),
        json!(true),
        json!(["the", 1]),
        json!({"nested": {"text": "the"}}),
        json!("\u{0}\t\"\\\u{2028}😀"),
        json!("vid_07"),
        json!("vid_18446744073709551615"),
    ];
    let fields = [
        "id",
        "sequence",
        "prev_text",
        "next_text",
        "t_end_ms",
        "duration",
        "channel_id",
        "note",
    ];
    for round in 0..60 {
        // Sizes around a block, then whole videos.
        let count = if round < 20 { round } else { 20 + next(200) };
        let start = next(ordinary.len() - count);
        let mut lines = ordinary[start..start + count].to_vec();
        for line in &mut lines {
            if next(4) == 0 {
                let field = fields[next(fields.len())];
                let object = line.as_object_mut().expect("line object");
                if next(3) == 0 {
                    object.remove(field);
                } else {
                    object.insert(field.to_string(), values[next(values.len())].clone());
                }
            }
        }
        let name = format!("round-{round}");
        let engine = build(&lines, &root, &name);
        let mut cache = BlockCache::default();
        for (document, line) in (0_u32..).zip(&lines) {
            let stored = engine
                .document_value(document, &mut cache)
                .expect("stored line");
            assert_eq!(
                &Value::Object(stored),
                line,
                "round {round}, line {document}"
            );
            assert_eq!(
                engine.document_text(document, &mut cache).unwrap(),
                line["text"].as_str().unwrap()
            );
        }
        drop(engine);
        fs::remove_dir_all(root.path().join(name)).unwrap();
    }
}
