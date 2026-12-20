#!/bin/sh
# Release timings for transcript parsing, tokenization, indexing, and search.
# Ignored tests only; they do not run as part of `cargo test`.
set -eu

cd "$(dirname "$0")/../.."

echo "hot-paths: youtube_ytdlp captions"
cargo test -p youtube_ytdlp --release --lib -- --ignored workload_caption_parse --nocapture

echo "hot-paths: youtube_ingest chunker"
cargo test -p youtube_ingest --release --lib -- --ignored workload_chunk_transcript --nocapture

echo "hot-paths: youtube_raw_search tokenize, varint, snippets, index"
cargo test -p youtube_raw_search --release --lib -- --ignored workload_ --nocapture
