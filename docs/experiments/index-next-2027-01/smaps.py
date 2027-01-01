#!/usr/bin/env python3
"""Per-mapping resident and referenced kilobytes for a process, grouped by file."""
import collections, re, sys
totals = collections.defaultdict(lambda: collections.Counter())
name = None
for line in open(f"/proc/{sys.argv[1]}/smaps"):
    header = re.match(r"^[0-9a-f]+-[0-9a-f]+ \S+ \S+ \S+ \S+\s*(.*)$", line)
    if header:
        name = header.group(1).strip() or "[anon]"
        if not name.startswith("/data"):
            name = "[heap+anon]" if name in ("[anon]", "[heap]") else "[binary+libs+stack]"
        else:
            name = name.rsplit("/", 1)[-1]
        continue
    field = re.match(r"^(Size|Rss|Pss|Referenced|Anonymous):\s+(\d+) kB", line)
    if field:
        totals[name][field.group(1)] += int(field.group(2))
print(f"{'mapping':28} {'size_mb':>9} {'rss_mb':>9} {'referenced_mb':>14} {'anon_mb':>9}")
for name, values in sorted(totals.items(), key=lambda item: -item[1]["Size"]):
    print(f"{name:28} {values['Size']/1024:9.1f} {values['Rss']/1024:9.1f} {values['Referenced']/1024:14.1f} {values['Anonymous']/1024:9.1f}")
