#!/usr/bin/env python3
"""Derive a wider query set from the text of real hits.

usage: genqueries.py <port> <fixture-requests.txt> <count> <out.txt>
Replays the fixture, collects transcript text from its hits, and writes
<count> requests whose queries are random 1-4 word spans of that text:
70% relevance page 1, 10% newest, 10% page 2, 10% quoted phrase. Seeded.
"""
import http.client, json, random, re, sys, urllib.parse

port, fixture, count, out = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
requests = [line.strip() for line in open(fixture) if line.strip()]
connection = http.client.HTTPConnection("::1", int(port), timeout=300)
texts = set()
def collect(value):
    if isinstance(value, dict):
        for key, item in value.items():
            if key in ("text", "prev_text", "next_text") and isinstance(item, str):
                texts.add(item)
            else:
                collect(item)
    elif isinstance(value, list):
        for item in value:
            collect(item)
for path in requests:
    connection.request("GET", path, headers={"x-raw-search-key": "perf-local"})
    response = connection.getresponse()
    body = response.read()
    if response.status == 200:
        collect(json.loads(body))
texts = sorted(texts)
random.seed(20270101)
base = urllib.parse.urlsplit(requests[0])
params = dict(urllib.parse.parse_qsl(base.query))
lines = []
while len(lines) < count:
    words = re.findall(r"[A-Za-z0-9']+", random.choice(texts))
    if len(words) < 6:
        continue
    kind = random.random()
    length = random.choice([1, 2, 2, 3, 3, 4])
    start = random.randrange(0, len(words) - length)
    query = " ".join(words[start:start + length]).lower()
    current = dict(params)
    if kind < 0.7:
        pass
    elif kind < 0.8:
        current["sort_by"] = "published_at_timestamp:desc"
    elif kind < 0.9:
        current["offset"] = "20"
    else:
        length = random.choice([2, 3, 4, 5])
        start = random.randrange(0, len(words) - length)
        query = '"' + " ".join(words[start:start + length]).lower() + '"'
    current["q"] = query
    lines.append(base.path + "?" + urllib.parse.urlencode(current))
open(out, "w").write("\n".join(lines) + "\n")
print(f"texts={len(texts)} wrote={len(lines)}")
