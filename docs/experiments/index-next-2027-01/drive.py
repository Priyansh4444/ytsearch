#!/usr/bin/env python3
"""Replay reader requests over one keep-alive connection.

usage: drive.py <port> <requests.txt> <passes> <out.json> [label]
DRIVE_BUDGET=<seconds> ends a pass early and counts the rest as skipped.
Each pass replays every request once, in file order. Records client-side
milliseconds per request and a sha256 of the response with timing fields
removed, so two runs can be compared for parity.
"""
import hashlib, http.client, json, os, sys, time

TIMING = {"search_time_ms", "search_cutoff"}
# A thrashing reader is recorded as such, not waited out.
BUDGET_SECONDS = int(os.environ.get("DRIVE_BUDGET", "480"))

def canonical(value):
    if isinstance(value, list):
        return [canonical(item) for item in value]
    if isinstance(value, dict):
        return {key: canonical(value[key]) for key in sorted(value) if key not in TIMING}
    return value

def quantile(sorted_values, q):
    return sorted_values[min(len(sorted_values) - 1, int(len(sorted_values) * q))]

def main():
    port, requests_file, passes, out = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
    label = sys.argv[5] if len(sys.argv) > 5 else ""
    requests = [line.strip() for line in open(requests_file) if line.strip()]
    connection = http.client.HTTPConnection("::1", int(port), timeout=300)
    result = {"label": label, "requests": len(requests), "passes": []}
    hashes = []
    for index in range(passes):
        times, statuses = [], {}
        pass_started = time.perf_counter()
        for number, path in enumerate(requests):
            started = time.perf_counter()
            if started - pass_started > BUDGET_SECONDS:
                statuses["skipped_after_budget"] = len(requests) - number
                break
            try:
                connection.request("GET", path, headers={"x-raw-search-key": "perf-local"})
                response = connection.getresponse()
                body = response.read()
                status = response.status
            except Exception as error:  # a dead reader is a result, not a crash
                connection.close()
                connection = http.client.HTTPConnection("::1", int(port), timeout=300)
                body, status = repr(error).encode(), 0
            times.append((time.perf_counter() - started) * 1000)
            statuses[status] = statuses.get(status, 0) + 1
            if index == 0:
                try:
                    digest = json.dumps(canonical(json.loads(body)), sort_keys=True, separators=(",", ":"))
                except Exception:
                    digest = body.decode("utf8", "replace")
                hashes.append(f"{status} {hashlib.sha256(digest.encode()).hexdigest()}")
        ordered = sorted(times)
        slowest = sorted(range(len(times)), key=lambda i: -times[i])[:5]
        result["passes"].append({
            "p50": round(quantile(ordered, 0.5), 2), "p90": round(quantile(ordered, 0.9), 2),
            "p95": round(quantile(ordered, 0.95), 2), "p99": round(quantile(ordered, 0.99), 2),
            "max": round(ordered[-1], 2), "sum": round(sum(times), 0),
            "over_200ms": sum(1 for ms in times if ms > 200), "statuses": statuses,
            "slowest": [[round(times[i], 1), requests[i].split("q=")[1].split("&")[0] if "q=" in requests[i] else ""] for i in slowest],
            "times": [round(ms, 2) for ms in times],
        })
    result["hashes"] = hashes
    json.dump(result, open(out, "w"))
    for index, entry in enumerate(result["passes"]):
        print(f"{label} pass={index} n={len(requests)} p50={entry['p50']} p90={entry['p90']} p95={entry['p95']} "
              f"p99={entry['p99']} max={entry['max']} over200={entry['over_200ms']} sum={entry['sum']} "
              f"status={entry['statuses']} slowest={entry['slowest'][:3]}", flush=True)

main()
