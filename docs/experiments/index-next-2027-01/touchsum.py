#!/usr/bin/env python3
"""usage: touchsum.py <touch.jsonl> [fixture-count stopword-count]: what one search reads, by class."""
import json, sys
records = [json.loads(line) for line in open(sys.argv[1])]
fixture = int(sys.argv[2]) if len(sys.argv) > 2 else 330
stopword = int(sys.argv[3]) if len(sys.argv) > 3 else 20
# Small files a reader would keep whole instead of fetching by range.
ROOT = {"lexicon.bin", "fuzzy.bin", "accelerators.bin", "plan-bounds.bin", "bigrams.title.bin"}
PAGE = 4096

def quantile(values, q):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * q))]

def row(name, values, unit=1.0, digits=0):
    if not values:
        return
    print(f"  {name:34} p50={quantile(values, 0.5) / unit:10.{digits}f} p95={quantile(values, 0.95) / unit:10.{digits}f} "
          f"max={max(values) / unit:10.{digits}f}")

classes = {"fixture": records[:fixture], "stopword": records[fixture:fixture + stopword],
           "phrase": records[fixture + stopword:], "all": records}
print(f"records={len(records)} residual_pages_max={max(record['residual_pages'] for record in records)} "
      f"non200={sum(1 for record in records if record['status'] != 200)}")
for name, group in classes.items():
    if not group:
        continue
    print(f"{name} n={len(group)}")
    total = [sum(v[0] for v in r["files"].values()) * PAGE for r in group]
    ranged = [sum(v[0] for f, v in r["files"].items() if f not in ROOT) * PAGE for r in group]
    root = [sum(v[0] for f, v in r["files"].items() if f in ROOT) * PAGE for r in group]
    runs = [sum(v[1] for f, v in r["files"].items() if f not in ROOT) for r in group]
    merged = [sum(v[2] for f, v in r["files"].items() if f not in ROOT) for r in group]
    files = [sum(1 for f in r["files"] if f not in ROOT) for r in group]
    row("MB read, all files", total, 1e6, 2)
    row("MB read, root files", root, 1e6, 2)
    row("MB read, ranged files", ranged, 1e6, 2)
    row("ranges, ranged files", runs)
    row("ranges merged within 64 KiB", merged)
    row("ranged files touched", files)
    row("cold ms on local NVMe, no readahead", [r["ms"] for r in group], 1, 0)
    names = sorted({f for r in group for f in r["files"]})
    for f in names:
        pages = [r["files"].get(f, [0, 0, 0])[0] * PAGE for r in group]
        merged_f = [r["files"].get(f, [0, 0, 0])[2] for r in group]
        print(f"    {f:22} MB p50={quantile(pages, .5) / 1e6:8.2f} p95={quantile(pages, .95) / 1e6:8.2f} max={max(pages) / 1e6:8.2f}"
              f"   merged ranges p50={quantile(merged_f, .5):6d} p95={quantile(merged_f, .95):6d} max={max(merged_f):6d}")
worst = sorted(records, key=lambda r: -sum(v[0] for v in r["files"].values()))[:6]
print("largest:")
for r in worst:
    print(f"  {sum(v[0] for v in r['files'].values()) * PAGE / 1e6:8.1f} MB  ranges={sum(v[2] for v in r['files'].values()):6d} found={r['found']} ms={r['ms']} q={r['q']!r} sort={r['sort']}")
