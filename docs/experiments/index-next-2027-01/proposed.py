#!/usr/bin/env python3
"""usage: proposed.py <index-dir> <touch.jsonl>: reads per search under the proposed range layout.

Proposed: the root is held whole; each word's postings, frequencies and
positions are one contiguous extent fetched whole (round trip 1); the text
blocks of the hits on the page follow (round trip 2). Today's numbers come
from touch.py; this combines the lexicon's extent sizes with the text blocks
touch.py saw. Also prints a latency estimate for both layouts.
"""
import json, math, mmap, re, struct, sys
index, touch = sys.argv[1], sys.argv[2]
ROUND_TRIP_MS = float(sys.argv[3]) if len(sys.argv) > 3 else 40.0   # assumed, per dependent request
MB_PER_SECOND = float(sys.argv[4]) if len(sys.argv) > 4 else 100.0  # assumed transfer rate
PARALLEL = 6                                                        # Workers: six connections at once
ROOT = {"lexicon.bin", "fuzzy.bin", "accelerators.bin", "plan-bounds.bin", "bigrams.title.bin"}
lex_file = open(f"{index}/lexicon.bin", "rb"); lex = mmap.mmap(lex_file.fileno(), 0, access=mmap.ACCESS_READ)
count = struct.unpack_from("<I", lex, 8)[0]; entries_start = 16 + (count + 1) * 8
pos_file = open(f"{index}/positions.bin", "rb"); pos = mmap.mmap(pos_file.fileno(), 0, access=mmap.ACCESS_READ)
def entry(i):
    start, end = struct.unpack_from("<QQ", lex, 16 + i * 8)
    raw = lex[entries_start + start:entries_start + end]
    length = struct.unpack_from("<H", raw, 0)[0]
    _, text_length, frequency, _, title_length, _ = struct.unpack_from("<QIIQII", raw, 2 + length)
    return raw[2:2 + length], text_length + title_length, frequency
def extent(term):
    low, high = 0, count
    while low < high:
        middle = (low + high) // 2
        candidate = entry(middle)
        if candidate[0] < term: low = middle + 1
        elif candidate[0] > term: high = middle
        else:
            a, _, c = struct.unpack_from("<III", pos, 16 + 2 * middle * 4)
            return candidate[1] + (c - a)
    return 0
def quantile(values, q):
    ordered = sorted(values); return ordered[min(len(ordered) - 1, int(len(ordered) * q))]
def show(name, values, unit=1.0, digits=0):
    print(f"  {name:44} p50={quantile(values, .5) / unit:9.{digits}f} p95={quantile(values, .95) / unit:9.{digits}f} max={max(values) / unit:9.{digits}f}")
records = [json.loads(line) for line in open(touch)]
groups = {"fixture": records[:330], "stopword": records[330:350], "phrase": records[350:], "all": records}
for name, group in groups.items():
    today_bytes, today_ranges, today_ms, new_bytes, new_ranges, new_ms = [], [], [], [], [], []
    for record in group:
        ranged = {f: v for f, v in record["files"].items() if f not in ROOT}
        b = sum(v[0] for v in ranged.values()) * 4096
        r = sum(v[2] for v in ranged.values())
        levels = 3  # lists, then per-line records, then text: each needs the one before
        today_bytes.append(b); today_ranges.append(r)
        today_ms.append((levels - 1 + math.ceil(r / PARALLEL)) * ROUND_TRIP_MS + b / 1e6 / MB_PER_SECOND * 1000)
        words = set(re.findall(r"[a-z0-9]+", record["q"].lower().replace("'", "")))
        lists = sum(extent(word.encode()) for word in words)
        blocks = record["files"].get("documents.blocks", [0, 0, 0])
        nb = lists + blocks[0] * 4096
        nr = len(words) + blocks[2]
        new_bytes.append(nb); new_ranges.append(nr)
        new_ms.append((math.ceil(len(words) / PARALLEL) + math.ceil(max(blocks[2], 1) / PARALLEL)) * ROUND_TRIP_MS + nb / 1e6 / MB_PER_SECOND * 1000)
    print(f"{name} n={len(group)}")
    show("today: MB in ranged files", today_bytes, 1e6, 2)
    show("today: range requests (merged within 64 KiB)", today_ranges)
    show("today: estimated cold ms, root cached", today_ms)
    show("proposed: MB (whole extents + text)", new_bytes, 1e6, 2)
    show("proposed: range requests", new_ranges)
    show("proposed: estimated cold ms, root cached", new_ms)
