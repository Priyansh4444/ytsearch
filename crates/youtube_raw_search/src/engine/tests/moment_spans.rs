//! Hopping over planned spans counts the moments a walk over every match does.

use super::super::broad_fast::DocumentBits;
use super::*;

/// (video, start) in document order: a dense video whose first moment holds
/// more documents than a span byte, a sparse one, and two that interleave.
fn moment_corpus() -> Vec<(&'static str, u32)> {
    let dense = (0..30_000).step_by(50).map(|start| ("dense", start));
    let sparse = (0_u32..90).map(|index| ("sparse", index.pow(2).saturating_mul(37)));
    let mixed = ["left", "right"]
        .into_iter()
        .cycle()
        .zip((0..264_000).step_by(3_300));
    dense.chain(sparse).chain(mixed).collect()
}

fn moment_engine(corpus: &[(&str, u32)]) -> (TempDir, RawSearchEngine) {
    let root = TempDir::new().expect("temp dir");
    let chunks_path = root.path().join("chunks.jsonl");
    let channels_path = root.path().join("channels.jsonl");
    let mut chunks = File::create(&chunks_path).expect("chunks");
    for (index, (video, start)) in corpus.iter().enumerate() {
        let document = json!({
            "id": format!("{video}-{index}"), "video_id": video, "title": "title",
            "text": "word", "youtuber_handle": "@c", "t_start_ms": start,
            "t_end_ms": start, "published_at_timestamp": 1,
        });
        writeln!(chunks, "{document}").expect("write chunk");
    }
    File::create(&channels_path).expect("channels");
    let index = root.path().join("index");
    build_index(&chunks_path, &channels_path, &index).expect("build");
    // Not `open`: it plans spans in the background.
    let engine = RawSearchEngine::open_newly_built(&index).expect("open");
    (root, engine)
}

/// The definition, over plain start times: a match opens a moment unless it
/// starts at most 20 s after the open moment did.
fn moments_by_definition(starts: impl Iterator<Item = u32>) -> usize {
    let mut opened = Vec::<u32>::new();
    for start in starts {
        if opened
            .last()
            .is_none_or(|&open| start.saturating_sub(open) > 20_000)
        {
            opened.push(start);
        }
    }
    opened.len()
}

#[test]
fn planned_and_unplanned_counts_follow_the_definition() {
    let corpus = moment_corpus();
    let (_root, engine) = moment_engine(&corpus);
    let check = |engine: &RawSearchEngine| {
        let documents = u32::try_from(corpus.len()).expect("small corpus");
        let mut state = 7_u64;
        for keep_one_in in [1, 2, 5, 40, 1_000] {
            // One in three matches is in the title only.
            let mut matched = DocumentBits::new(documents);
            let mut text = DocumentBits::new(documents);
            for document in 0..documents {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                if (state >> 33).is_multiple_of(keep_one_in) {
                    matched.set(document);
                    if !(state >> 50).is_multiple_of(3) {
                        text.set(document);
                    }
                }
            }
            let of = |id: &str, bits: &DocumentBits| {
                let documents = (0_u32..).zip(&corpus);
                let of_video = documents.filter(|&(_, &(video, _))| video == id);
                let set = of_video.filter(|&(document, _)| bits.contains(document));
                moments_by_definition(set.map(|(_, &(_, start))| start))
            };
            let expected = engine.inner.videos.iter().map(|video| {
                let shown = of(&video.id, &text).max(1);
                let shown = if of(&video.id, &matched) == 0 {
                    0
                } else {
                    shown
                };
                u32::try_from(shown).expect("small corpus")
            });
            let expected = expected.collect::<Vec<_>>();
            for first_video in 0..expected.len() {
                let mut counted = vec![7; expected.len() - first_video];
                engine
                    .count_moments(&matched, &text, first_video, &mut counted)
                    .expect("count moments");
                assert_eq!(counted, expected[first_video..], "one in {keep_one_in}");
            }
        }
    };
    assert!(engine.inner.moment_spans.get().is_none());
    check(&engine);
    engine.warm();
    assert!(engine.inner.moment_spans.get().is_some());
    check(&engine);
}
