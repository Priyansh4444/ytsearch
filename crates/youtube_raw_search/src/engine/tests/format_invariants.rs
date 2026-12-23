//! Invariants that tie every generation-format consumer to one definition.
//! Each guards a failure seen in production: the reader advertising one
//! format while publishers built another, and file lists drifting apart.

use super::*;
use std::collections::BTreeSet;

fn names(files: &[&str]) -> BTreeSet<String> {
    files.iter().map(|name| name.to_string()).collect()
}

/// The schema number encoded in `raw-index-schema-<n>-v<m>`.
fn format_schema(format: &str) -> u8 {
    format
        .strip_prefix("raw-index-schema-")
        .and_then(|rest| rest.split('-').next())
        .and_then(|number| number.parse().ok())
        .expect("generation format names its schema")
}

#[test]
fn published_files_match_the_reader_schema_file_list() {
    assert_eq!(
        names(&GENERATION_FILES),
        names(&youtube_index_store::RAW_GENERATION_FILES),
        "publication must upload exactly the files the reader validates"
    );
}

#[test]
fn every_hot_file_belongs_to_every_readable_schema() {
    // Schema 6 has the shortest list, and every other list extends it.
    let files = names(GENERATION_FILES.split_at(9).0);
    for hot in HOT_MAPPED_FILES {
        assert!(files.contains(hot), "{hot} is missing from schema 6");
    }
}

#[test]
fn the_advertised_format_is_the_schema_publication_builds() {
    let root = TempDir::new().expect("temp dir");
    let index = root.path().join("candidate");
    let chunks = [
        json!({"id":"a-1","video_id":"a","title":"Rust performance","text":"a compact search index","youtuber_handle":"@one","t_start_ms":0,"t_end_ms":1000}),
        json!({"id":"b-1","video_id":"b","title":"Runtimes","text":"the search runtime","youtuber_handle":"@two","t_start_ms":0,"t_end_ms":1000}),
    ]
    .map(|chunk| Ok(chunk.to_string()));
    build_publication_candidate(chunks.into_iter(), Vec::new(), &index).expect("publication build");
    let engine = RawSearchEngine::open(&index).expect("open candidate");
    assert_eq!(
        engine.inner.manifest.schema_version,
        format_schema(crate::RAW_GENERATION_FORMAT),
        "RAW_GENERATION_FORMAT must name the schema publication builds"
    );
    assert_eq!(
        engine
            .inner
            .manifest
            .files
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>(),
        names(&youtube_index_store::RAW_GENERATION_FILES),
        "publication must upload exactly the files it builds"
    );
}
