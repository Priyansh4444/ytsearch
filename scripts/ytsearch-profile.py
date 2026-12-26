#!/usr/bin/env python3
"""Read-only memory sampler and offline ELF inspector. Linux, Python 3, binutils."""
import argparse
import collections
import json
import pathlib
import re
import subprocess
import time

def read(path):
    try:
        return path.read_text()
    except OSError:
        return ""

def fields(path, keys, colon=True):
    values = {}
    for line in read(path).splitlines():
        parts = line.replace(":", " ", 1).split() if colon else line.split()
        if len(parts) >= 2 and parts[0] in keys and parts[1].isdigit():
            values[parts[0]] = int(parts[1])
    return values

V2_COUNTERS = (
    "memory.current", "memory.peak", "memory.max",
    "memory.swap.current", "memory.swap.peak", "memory.swap.max",
    "memory.zswap.current", "memory.zswap.max",
)
V1_COUNTERS = (
    "memory.usage_in_bytes", "memory.max_usage_in_bytes", "memory.limit_in_bytes",
    "memory.memsw.usage_in_bytes", "memory.memsw.max_usage_in_bytes",
    "memory.memsw.limit_in_bytes",
)
V2_STAT = {"anon", "file", "kernel", "shmem", "slab", "file_mapped"}
# V1 rss/cache and total_* counters have different semantics from v2 anon/file.
# Keep the original kernel names. memsw counters are memory + swap, not swap.
V1_STAT = {
    "rss", "cache", "swap", "mapped_file", "shmem",
    "total_rss", "total_cache", "total_swap", "total_mapped_file", "total_shmem",
}

def cgroup_version(group):
    if group is None:
        return None
    if (group / "memory.current").is_file():
        return 2
    if (group / "memory.usage_in_bytes").is_file():
        return 1
    return None

def cgroup_memory(group):
    version = cgroup_version(group)
    if version is None:
        return None, None, None, None, None
    counters = V2_COUNTERS if version == 2 else V1_COUNTERS
    values = {}
    for key in counters:
        value = read(group / key).strip()
        if value:
            values[key] = int(value) if value.isdigit() else value
    stats = fields(group / "memory.stat", V2_STAT if version == 2 else V1_STAT, colon=False)
    current_key, peak_key = (
        ("memory.current", "memory.peak") if version == 2
        else ("memory.usage_in_bytes", "memory.max_usage_in_bytes")
    )
    current, peak = values.get(current_key), values.get(peak_key)
    # Some v1 guests report zero for max_usage_in_bytes despite live allocations.
    # Do not present sampled usage as an observed kernel high-water mark.
    usable_peak = (
        peak if isinstance(current, int) and isinstance(peak, int)
        and peak > 0 and peak >= current else None
    )
    if version == 2:
        events = fields(group / "memory.events", {"low", "high", "max", "oom", "oom_kill", "oom_group_kill"}, colon=False)
    else:
        events = fields(group / "memory.oom_control", {"oom_kill_disable", "under_oom", "oom_kill"}, colon=False)
        failcnt = read(group / "memory.failcnt").strip()
        if failcnt.isdigit():
            events["failcnt"] = int(failcnt)
    return version, values or None, stats or None, usable_peak, events or None

def memory(pid, cgroup, proc_root=pathlib.Path("/proc")):
    proc = proc_root / str(pid)
    status = fields(proc / "status", {"VmRSS", "VmHWM", "RssAnon", "RssFile", "RssShmem", "VmSwap"})
    if not status:
        raise SystemExit(f"Can't read memory for PID {pid}")
    rollup = fields(proc / "smaps_rollup", {"Pss", "Pss_Anon", "Pss_File", "Pss_Shmem", "Swap", "SwapPss"})
    version, values, stats, peak, events = cgroup_memory(cgroup)
    return {"time_unix": time.time(), "pid": pid, "process_kib": status,
            "pss_kib": rollup or None, "cgroup_version": version,
            "cgroup_bytes": values, "cgroup_stat_bytes": stats,
            "cgroup_peak_bytes": peak, "cgroup_events": events}

def unescape_mount_path(value):
    return re.sub(r"\\([0-7]{3})", lambda match: chr(int(match.group(1), 8)), value)

def detected_cgroup(pid, proc_root=pathlib.Path("/proc"), root=pathlib.Path("/sys/fs/cgroup")):
    memberships = []
    for line in read(proc_root / str(pid) / "cgroup").splitlines():
        parts = line.split(":", 2)
        if len(parts) != 3:
            continue
        hierarchy, controllers, path = parts
        version = 2 if hierarchy == "0" and not controllers else (
            1 if "memory" in controllers.split(",") else None
        )
        member = pathlib.PurePosixPath(path)
        if version and member.is_absolute() and ".." not in member.parts:
            memberships.append((version, member))

    # Mountinfo is from the sampler's namespace; its mount root can be a
    # delegated subtree rather than the hierarchy root.
    mounts = []
    for line in read(proc_root / "self" / "mountinfo").splitlines():
        before, sep, after = line.partition(" - ")
        left, right = before.split(), after.split()
        if not sep or len(left) < 5 or len(right) < 3:
            continue
        version = 2 if right[0] == "cgroup2" else (
            1 if right[0] == "cgroup" and "memory" in right[2].split(",") else None
        )
        if version:
            mounts.append((version, pathlib.PurePosixPath(unescape_mount_path(left[3])),
                           pathlib.Path(unescape_mount_path(left[4]))))
    for version, member in memberships:
        for mount_version, mount_root, mount_point in mounts:
            if mount_version != version:
                continue
            try:
                relative = member.relative_to(mount_root)
            except ValueError:
                continue
            candidate = mount_point / relative
            if cgroup_version(candidate) == version:
                return candidate
        # Conventional mounts also cover a restricted/missing mountinfo file.
        candidate = (root if version == 2 else root / "memory") / member.relative_to("/")
        if cgroup_version(candidate) == version:
            return candidate
    return None

def inspect(binary, symbol):
    binary = binary.resolve(strict=True)
    elf = subprocess.run(["readelf", "-hW", str(binary)], check=True, text=True, capture_output=True)
    notes = subprocess.run(["readelf", "-nW", str(binary)], check=True, text=True, capture_output=True)
    objdump = ["objdump", f"--disassemble={symbol}" if symbol else "-d",
               "--no-show-raw-insn", str(binary)]
    registers = collections.Counter()
    instruction_count = 0
    with subprocess.Popen(objdump, stdout=subprocess.PIPE, text=True) as process:
        for line in process.stdout:
            if re.match(r"^\s*[0-9a-f]+:\s+\S+", line):
                instruction_count += 1
                # Binutils defaults to AT&T syntax on x86. Ignore comments and symbols.
                instruction = re.sub(r"<[^>]*>", "", line.split("#", 1)[0])
                registers.update(set(re.findall(r"%(xmm|ymm|zmm)\d+\b", instruction)))
        if process.wait() != 0:
            raise SystemExit("objdump failed")
    if not instruction_count:
        raise SystemExit("No instructions found; the binary may be stripped or the symbol may not match.")
    return {"elf_header": elf.stdout, "elf_notes": notes.stdout, "elf_bytes": binary.stat().st_size,
            "instructions": instruction_count, "x86_vector_register_instructions": dict(registers),
            "symbol": symbol, "warning": "Register counts show code presence, not runtime dispatch or speed."}

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--pid", type=int)
    mode.add_argument("--binary", type=pathlib.Path)
    parser.add_argument("--symbol")
    parser.add_argument("--cgroup", type=pathlib.Path)
    parser.add_argument("--samples", type=int, default=1)
    parser.add_argument("--interval", type=float, default=1)
    args = parser.parse_args()
    if args.samples < 1 or args.interval <= 0 or (args.pid is not None and args.pid < 1):
        parser.error("PID, samples and interval must be positive")
    if args.binary:
        print(json.dumps(inspect(args.binary, args.symbol), indent=2))
        return
    group = args.cgroup or detected_cgroup(args.pid)
    for index in range(args.samples):
        if index:
            time.sleep(args.interval)
        print(json.dumps(memory(args.pid, group)), flush=True)

if __name__ == "__main__":
    main()
