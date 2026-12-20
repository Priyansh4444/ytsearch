use super::{
    File, RawSearchEngine, TempDir, Write, build_index, first_video, grouped_query,
    phrase_group_ids, write_phrase_bigram_chunk,
};

fn compound_engine(literals: usize, phrases: usize) -> (TempDir, RawSearchEngine) {
    let root = TempDir::new().expect("temp dir");
    let chunks_path = root.path().join("chunks.jsonl");
    let channels_path = root.path().join("channels.jsonl");
    let index_path = root.path().join("index");
    let mut chunks = File::create(&chunks_path).expect("chunks");
    for index in 0..literals {
        write_phrase_bigram_chunk(
            &mut chunks,
            &format!("literal-{index}"),
            "Compiler",
            "a blackhole optimization",
        );
    }
    for index in 0..phrases {
        write_phrase_bigram_chunk(
            &mut chunks,
            &format!("phrase-{index}"),
            "A black hole",
            "the black hole near a second black hole",
        );
    }
    // One extra moment must not turn nine videos into ten votes for the split.
    writeln!(
        chunks,
        "{}",
        super::json!({
            "video_id": "phrase-0",
            "title": "A black hole",
            "text": "inside a black hole",
            "youtuber_handle": "@one",
            "t_start_ms": 30_000,
        })
    )
    .expect("extra moment");
    for (id, text) in [
        ("reversed", "hole black"),
        ("gapped", "black and white hole"),
        ("typo", "blackhome"),
    ] {
        write_phrase_bigram_chunk(&mut chunks, id, "Other", text);
    }
    File::create(&channels_path).expect("channels");
    build_index(&chunks_path, &channels_path, &index_path).expect("build");
    let engine = RawSearchEngine::open(&index_path).expect("open");
    (root, engine)
}

#[test]
fn five_literals_still_recover_the_compound_ranked_for_its_typos() {
    let (_root, engine) = compound_engine(5, 12);
    let ids = |query| phrase_group_ids(&engine, query, "text,title", None);
    let exact = ids("blackhole");
    assert_eq!(ids("\"blackhole\"").len(), 5);
    assert_eq!(exact.len(), 17);
    assert_eq!(
        exact.iter().filter(|id| id.starts_with("literal-")).count(),
        5
    );
    assert_eq!(
        exact.iter().filter(|id| id.starts_with("phrase-")).count(),
        12
    );

    let lead = exact.first().expect("compact lead");
    for typo in ["blackhloe", "blakhole", "blackhle"] {
        let corrected = ids(typo);
        assert!(corrected.iter().take(3).any(|id| id == lead), "{typo}");
        let overlap = corrected
            .iter()
            .take(10)
            .filter(|id| exact.iter().take(10).any(|other| other == *id))
            .count();
        assert!(overlap >= 8, "{typo} shared {overlap} results");
    }

    let mut query = grouped_query("blackhole");
    query.limit = Some(1);
    let first_page = engine.search(&query).expect("compact page");
    assert_eq!(first_video(&first_page), lead);
    assert_eq!(first_page["found"], 17);
    query.filter_by = Some("youtuber_handle:=@one".to_string());
    assert_eq!(engine.search(&query).expect("scoped")["found"], 5);
}

#[test]
fn compact_recovery_requires_a_full_page_of_adjacent_videos_and_a_short_literal_page() {
    for (literals, phrases, expected) in [(5, 9, 5), (9, 10, 19), (10, 12, 10)] {
        let (_root, engine) = compound_engine(literals, phrases);
        let response = engine.search(&grouped_query("blackhole")).expect("compact");
        assert_eq!(
            response["found"], expected,
            "{literals} literals and {phrases} pairs"
        );
    }
}
