#!/usr/bin/env python3
"""Which index pages does one search read?

usage: touch.py <cgroup-dir> <port> <requests.txt> <index-dir> <out.jsonl>
The reader must run alone in <cgroup-dir> (cgroup v1 memory), started from a
dropped page cache, with the volume's readahead set to 0. Before each request
the cgroup's page cache is evicted; after it, mincore() tells which pages of
each index file the search brought back. Those pages are what a reader over
object storage would have to fetch. A run is a maximal stretch of touched
pages; "merged" joins runs less than 64 KiB apart, as one range request would.
"""
import ctypes, http.client, json, os, sys, time, urllib.parse

PAGE = 4096
MERGE_GAP_PAGES = 16
libc = ctypes.CDLL("libc.so.6", use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_char_p]

class Mapped:
    def __init__(self, path):
        self.name = os.path.basename(path)
        self.size = os.path.getsize(path)
        self.pages = (self.size + PAGE - 1) // PAGE
        descriptor = os.open(path, os.O_RDONLY)
        self.address = libc.mmap(None, self.size, 1, 1, descriptor, 0)  # PROT_READ, MAP_SHARED
        os.close(descriptor)
        if self.address in (None, ctypes.c_void_p(-1).value):
            raise OSError(ctypes.get_errno(), f"mmap {path}")
        self.vector = ctypes.create_string_buffer(self.pages)

    def resident(self):
        if libc.mincore(self.address, self.size, self.vector) != 0:
            raise OSError(ctypes.get_errno(), f"mincore {self.name}")
        return bytes(value & 1 for value in self.vector.raw)

def runs(touched):
    """(pages, runs, merged runs) of a 0/1 byte string."""
    pages = touched.count(1)
    if pages == 0:
        return 0, 0, 0
    count = merged = 0
    last = None
    index = touched.find(1)
    while index != -1:
        end = touched.find(0, index)
        if end == -1:
            end = len(touched)
        count += 1
        if last is None or index - last > MERGE_GAP_PAGES:
            merged += 1
        last = end
        index = touched.find(1, end)
    return pages, count, merged

def empty(cgroup):
    """Evicts the reader's file pages, mapped ones included, by lowering the
    cgroup's limit to just above its anonymous memory and lifting it again.
    `memory.force_empty` leaves mapped pages in place."""
    stat = dict(line.split() for line in open(os.path.join(cgroup, "memory.stat")))
    target = int(stat["rss"]) + 4 * 1024 * 1024
    limit = os.path.join(cgroup, "memory.limit_in_bytes")
    for attempt in range(8):
        try:
            open(limit, "w").write(str(target + attempt * 4 * 1024 * 1024))
            break
        except OSError:
            time.sleep(0.02)
    open(limit, "w").write("-1")

def main():
    cgroup, port, requests_file, index, out = sys.argv[1:6]
    files = [Mapped(os.path.join(index, name)) for name in sorted(os.listdir(index))
             if name.endswith((".bin", ".meta", ".blocks"))]
    requests = [line.strip() for line in open(requests_file) if line.strip()]
    connection = http.client.HTTPConnection("::1", int(port), timeout=600)
    with open(out, "w") as output:
        for number, path in enumerate(requests):
            empty(cgroup)
            before = {file.name: file.resident() for file in files}
            started = time.perf_counter()
            connection.request("GET", path, headers={"x-raw-search-key": "perf-local"})
            response = connection.getresponse()
            body = response.read()
            elapsed = (time.perf_counter() - started) * 1000
            record = {"n": number, "status": response.status, "ms": round(elapsed, 1), "files": {}, "residual_pages": 0}
            params = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(path).query))
            record["q"] = params.get("q", "")
            record["sort"] = params.get("sort_by", "")
            record["offset"] = params.get("offset", "0")
            try:
                record["found"] = json.loads(body).get("found")
            except Exception:
                record["found"] = None
            for file in files:
                after = file.resident()
                was = before[file.name]
                record["residual_pages"] += was.count(1)
                touched = bytes(1 if now and not then else 0 for now, then in zip(after, was))
                pages, count, merged = runs(touched)
                if pages:
                    record["files"][file.name] = [pages, count, merged]
            output.write(json.dumps(record) + "\n")
            output.flush()
    print("TOUCH_DONE", len(requests))

main()
