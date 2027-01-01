#!/usr/bin/env python3
"""usage: mkextra.py <fixture.txt> <wide.txt> <out.txt>: fixture, then stopword-heavy, then quoted phrases."""
import sys, urllib.parse
fixture = [line.strip() for line in open(sys.argv[1]) if line.strip()]
wide = [line.strip() for line in open(sys.argv[2]) if line.strip()]
base = urllib.parse.urlsplit(fixture[0])
params = dict(urllib.parse.parse_qsl(base.query))
stopwords = ["the", "and the", "to the", "of the", "in the", "this is the", "you know", "i think", "it is",
             "what is the", "and to to", "a lot of", '"to the"', '"and the"', '"of the"', '"this is the"',
             '"you know"', '"i think that"', '"and to to"', '"a lot of"']
lines = list(fixture)
for query in stopwords:
    current = dict(params); current["q"] = query
    lines.append(base.path + "?" + urllib.parse.urlencode(current))
lines += [line for line in wide if "q=%22" in line]
open(sys.argv[3], "w").write("\n".join(lines) + "\n")
print(f"fixture={len(fixture)} stopword={len(stopwords)} phrase={len(lines) - len(fixture) - len(stopwords)}")
