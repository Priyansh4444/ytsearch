#!/usr/bin/env python3
"""usage: rootsize.py <index-dir>: bytes of the parts a range reader would keep whole."""
import os, struct, sys, zlib
index = sys.argv[1]
size = lambda name: os.path.getsize(f"{index}/{name}")
def head(name, n=64):
    return open(f"{index}/{name}", "rb").read(n)
documents = 9874203; blocks = 617138
bigram = head("bigrams.text.bin")
bigram_count = struct.unpack_from("<I", bigram, 12)[0]
bigram_table = struct.unpack_from("<Q", bigram, 16)[0]
terms = struct.unpack_from("<I", head("lexicon.bin"), 8)[0]
parts = {
    "lexicon.bin (terms and list extents)": size("lexicon.bin"),
    "fuzzy.bin": size("fuzzy.bin"),
    "accelerators.bin (block maxima)": size("accelerators.bin"),
    "plan-bounds.bin": size("plan-bounds.bin"),
    "bigrams.title.bin": size("bigrams.title.bin"),
    "videos.json": size("videos.json"),
    "channels.json": size("channels.json"),
    "positions.bin offset table": (2 * terms + 1) * 4,
    "positions.full.bin offset table": (2 * terms + 1) * 4,
    "bigrams.text.bin entry table and coverage": size("bigrams.text.bin") - bigram_table,
    "documents.meta block table (16 B a block)": blocks * 16,
    "documents.meta token column (1 B a line)": documents,
    "moment spans, derived (1 B a line)": documents,
}
total = sum(parts.values())
for name, value in parts.items():
    print(f"{value / 1e6:9.1f} MB  {name}")
print(f"{total / 1e6:9.1f} MB  total; bigram keys={bigram_count} terms={terms}")
print(f"{blocks * 8 + documents * 8:9.0f} B  = {(documents * 8) / 1e6:.1f} MB more if the per-line records (video, start) stay whole too")
for name in ("lexicon.bin", "fuzzy.bin", "accelerators.bin", "plan-bounds.bin", "videos.json"):
    data = open(f"{index}/{name}", "rb").read()
    print(f"  zlib-6 {name}: {len(data) / 1e6:.1f} -> {len(zlib.compress(data, 6)) / 1e6:.1f} MB")
