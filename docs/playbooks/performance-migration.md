# ytsearch: performance experiment and migration gates

Baseline source: [390bcb4](https://github.com/Priyansh4444/ytsearch/commit/390bcb465fd3660f5aee58730ef7ea9fa20e49cf). This is an experiment plan, not a Fly production measurement.

## What to take from Rattle

[Anthropic's Rattle](https://github.com/anthropics/rattle) aims for 10× faster **debug compilation** than Rust. Its self-hosted release optimizer is described as competitive with LLVM O3, not 10× faster than it. A specialized AVX-512 routine is not an across-the-board compiler or memory win. Keep Rust and its scalar fallback. Optimize data layout and the hot loop that a profile identifies, not the compiler by default.

## Measure and rank the first experiments

1. **Sidecar first.** The repo's [historical capacity notes](https://github.com/Priyansh4444/ytsearch/blob/390bcb465fd3660f5aee58730ef7ea9fa20e49cf/docs/capacity.md) attribute about 0.9 GB of 1.3 GB process memory to the hybrid sidecar. Removing only that component would leave roughly 0.4 GB, about a 3.25× reduction in that historical metric, not 10×. Compare colocated hybrid, keyword-only, and a hybrid sidecar that starts only when needed (or is isolated). Measure total fleet memory and hybrid cold-start time, not just the reader.
2. **Concurrency next.** The historical keyword profile shows roughly 154/218/273 MB peak anonymous memory at 1/2/4 concurrency. Re-run those exact levels on the same image/corpus and use a separate run for hybrid. Sample PSS and cgroup anon/file metrics, not summed RSS across mmap readers. Record cold and warm p50/p95/p99, throughput, CPU per query, memory peak, file cache and OOMs. Retain query results long enough to compare ranking, timestamps, filters and pagination; use a fixed non-sensitive fixture.
3. **SIMD after profiling.** Inspect the actual release ELF offline using the supplied sampler's binary mode; inspect guest CPU flags separately on the approved Fly guest or an equivalent canary. A vector instruction in an ELF doesn't prove live execution, and the Dot VM's flags don't describe Fly. Benchmark the dominant postings/intersection/decoding kernel in scalar and runtime-selected AVX2 variants once you have a winning microbenchmark with exact parity. Use a portable image and fall back to scalar. Evaluate AVX-512 only where the guest exposes it and it wins end to end. Do not build the general image with host-native CPU flags.

Use fresh cgroups for comparable peak resets. Sample the reader and sidecar independently with `ytsearch-profile --pid PID --samples 30`, and use `ytsearch-profile --binary PATH --symbol SYMBOL` for offline inspection of a named symbol (or omit the symbol for inventory). `scripts/check-blood.sh` builds it at `target/blood/ytsearch-profile`. The helper doesn't generate load or start machines. It was smoke-tested on a system ELF and an ordinary local process, not the product binary. A missing cgroup/pss field means unavailable, not zero. The sampler identifies the cgroup version and preserves raw kernel counter names: cgroup v1 `memory.memsw.*` is combined memory plus swap, not swap alone; v2 `memory.swap.*` is separate. The `cgroup_peak_bytes` field is null if the kernel peak is missing, zero, or lower than the current usage. Use a time-series sampled maximum separately when the kernel peak is unavailable; do not describe it as a kernel high-water mark. Compare deltas of the available OOM/event counters rather than assuming an absent counter is zero.

Initial gates: exact lexical outputs on the golden corpus; no worsening of the existing production latency/throughput budget; lower total memory at equal load. Report measured ratios against the baseline. Do not promise 10× total RAM before identifying a baseline component large enough to shrink.

## Migration state machine

**No migration for SIMD, concurrency, or moving the sidecar.** Keep the HTTP contract and current storage bytes. The [reader already accepts v6/v7/v9](https://github.com/Priyansh4444/ytsearch/blob/390bcb465fd3660f5aee58730ef7ea9fa20e49cf/crates/youtube_raw_search/src/engine/storage.rs#L387-L489). Give an incompatible compact on-disk representation a new version only if the measurements justify it.

| State | Advance only if | On failure |
|---|---|---|
| Baseline | Active v9 generation ID, manifest/checksum, and WAL watermark recorded | Investigate the baseline first |
| Dual reader | Reader and publication validation accept old and new formats; staging boots both | Keep v9 active; revert reader if needed |
| Candidate built | Independently built immutable generation from a recorded WAL watermark; checksum and coverage validated | Discard only the candidate |
| Shadow | Exact lexical contract and required parity pass on fixed inputs; latency, memory and fallback gates pass | Reject candidate, keep v9 |
| Canary | Small traffic slice passes measured thresholds and catch-up is verified | Route canary back to v9 |
| Active | Atomic manifest/reader switch succeeds; preserve old generation and replay watermark | Restore v9 pointer; replay only post-watermark updates as required |
| Retired | Rollback window closes; routine restore has been exercised and no older readers remain | Keep old generation and replay data |

Keep a single authoritative write path with idempotent WAL replay. Don't write independently to two logical datasets. Keep old files and required WAL under retention during the rollback window; a valid old pointer alone does not protect against losing writes.
