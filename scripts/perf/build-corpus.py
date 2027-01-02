#!/usr/bin/env python3
"""Write a synthetic chunk corpus for index-build benchmarks.

The default is 4,000 videos of 80 moments: 320,000 JSON lines, about 336 MB.
Each line carries the ingest fields the builder reads, including neighbour
text, so document-store compression sees a realistic record.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

WORDS = [
    "the",
    "and",
    "for",
    "with",
    "from",
    "this",
    "that",
    "have",
    "rust",
    "compiler",
    "memory",
    "index",
    "search",
    "posting",
    "token",
    "chunk",
    "video",
    "query",
    "cache",
    "build",
    "shard",
    "spool",
    "phrase",
    "title",
    "moment",
    "window",
    "buffer",
    "record",
    "offset",
    "length",
]


def token(video: int, chunk: int, slot: int) -> str:
    if slot % 7 == 0:
        return WORDS[(video + chunk + slot) % len(WORDS)]
    return f"term{(video * 17 + chunk * 13 + slot * 3) % 8000}"


def text_for(video: int, chunk: int) -> str:
    return " ".join(token(video, chunk, slot) for slot in range(24))


def title_for(video: int) -> str:
    return " ".join(token(video, 0, slot) for slot in range(8))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--videos", type=int, default=4000)
    parser.add_argument("--chunks", type=int, default=80)
    parser.add_argument("--channels", type=int, default=40)
    args = parser.parse_args()
    if args.videos < 1 or args.chunks < 1 or args.channels < 1:
        raise SystemExit("videos, chunks and channels must be positive")

    args.directory.mkdir(parents=True, exist_ok=True)
    chunks_path = args.directory / "chunks.jsonl"
    channels_path = args.directory / "channels.jsonl"

    with channels_path.open("w", encoding="utf-8") as channels:
        for channel in range(args.channels):
            channels.write(
                json.dumps(
                    {
                        "id": f"creator{channel:02d}",
                        "name": f"Creator {channel:02d}",
                        "handle": f"@creator{channel:02d}",
                    },
                    separators=(",", ":"),
                )
                + "\n"
            )

    with chunks_path.open("w", encoding="utf-8") as chunks:
        for video in range(args.videos):
            channel = video % args.channels
            title = title_for(video)
            texts = [text_for(video, chunk) for chunk in range(args.chunks)]
            for sequence, text in enumerate(texts):
                record = {
                    "id": f"vid{video:05d}_{sequence}",
                    "youtuber_id": f"creator{channel:02d}",
                    "youtuber_handle": f"@creator{channel:02d}",
                    "youtuber_name": f"Creator {channel:02d}",
                    "channel_id": f"UC{video:022d}",
                    "video_id": f"vid{video:05d}",
                    "title": title,
                    "text": text,
                    "sequence": sequence,
                    "duration": args.chunks * 10_000,
                    "t_start_ms": sequence * 10_000,
                    "t_end_ms": sequence * 10_000 + 9_500,
                    "thumbnail": f"https://example.com/vid{video:05d}.jpg",
                    "upload_date": "20260101",
                    "published_at": "2026-01-01T00:00:00Z",
                    "published_at_timestamp": 1_700_000_000 + video,
                    "uploader_id": f"@creator{channel:02d}",
                    "view_count": 1000 + video,
                    "like_count": 50,
                    "comment_count": 12,
                }
                if sequence > 0:
                    record["prev_text"] = texts[sequence - 1]
                if sequence + 1 < args.chunks:
                    record["next_text"] = texts[sequence + 1]
                chunks.write(json.dumps(record, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    main()
