#!/usr/bin/env python3
"""usage: parity.py <a/drive.json> <b/drive.json> : compares per-request response hashes."""
import json, sys
a, b = (json.load(open(path)) for path in sys.argv[1:3])
pairs = list(zip(a["hashes"], b["hashes"]))
differ = [index for index, (left, right) in enumerate(pairs) if left != right]
print(f"parity: {a['label']} vs {b['label']} requests={len(pairs)} mismatches={len(differ)} first={differ[:10]}")
