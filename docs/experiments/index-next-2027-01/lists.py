#!/usr/bin/env python3
"""usage: lists.py <index-dir> <requests.txt>: bytes of the whole posting and position lists of each query's words.

What a reader would fetch if it took each word's lists whole, in one round
trip, instead of seeking inside them. Words are split the simple way (lower
case, letters and digits); typo and compound alternatives are not counted.
"""
import mmap, re, struct, sys, urllib.parse
index, requests_file = sys.argv[1], sys.argv[2]
lex_file = open(f"{index}/lexicon.bin", "rb")
lex = mmap.mmap(lex_file.fileno(), 0, access=mmap.ACCESS_READ)
count = struct.unpack_from("<I", lex, 8)[0]
entries_start = 16 + (count + 1) * 8
def entry(i):
    start, end = struct.unpack_from("<QQ", lex, 16 + i * 8)
    raw = lex[entries_start + start:entries_start + end]
    length = struct.unpack_from("<H", raw, 0)[0]
    term = raw[2:2 + length]
    text_offset, text_length, text_frequency, title_offset, title_length, title_frequency = struct.unpack_from("<QIIQII", raw, 2 + length)
    return term, text_length, text_frequency, title_length
def lookup(term):
    low, high = 0, count
    while low < high:
        middle = (low + high) // 2
        candidate = entry(middle)
        if candidate[0] < term: low = middle + 1
        elif candidate[0] > term: high = middle
        else: return middle, candidate
    return None
pos_file = open(f"{index}/positions.bin", "rb")
pos = mmap.mmap(pos_file.fileno(), 0, access=mmap.ACCESS_READ)
def positions_bytes(i):
    a, b, c = struct.unpack_from("<III", pos, 16 + 2 * i * 4)
    return c - a
rows = []
seen = set()
for line in open(requests_file):
    line = line.strip()
    if not line: continue
    query = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(line).query)).get("q", "")
    if query in seen: continue
    seen.add(query)
    words = re.findall(r"[a-z0-9]+", query.lower().replace("'", ""))
    postings = positions = 0
    largest = 0
    for word in set(words):
        found = lookup(word.encode())
        if not found: continue
        i, (_, text_length, frequency, title_length) = found
        postings += text_length + title_length
        positions += positions_bytes(i)
        largest = max(largest, frequency)
    rows.append((postings + positions, postings, positions, largest, query))
def quantile(values, q):
    ordered = sorted(values); return ordered[min(len(ordered) - 1, int(len(ordered) * q))]
total = [row[0] for row in rows]
print(f"unique queries={len(rows)} whole lists MB: p50={quantile(total, .5) / 1e6:.2f} p95={quantile(total, .95) / 1e6:.2f} max={max(total) / 1e6:.2f}")
for row in sorted(rows, reverse=True)[:8]:
    print(f"  {row[0] / 1e6:8.2f} MB (postings {row[1] / 1e6:.2f}, positions {row[2] / 1e6:.2f}) most frequent word in {row[3]} lines: {row[4]!r}")
