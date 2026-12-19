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

def memory(pid, cgroup):
    proc = pathlib.Path("/proc") / str(pid)
    status = fields(proc / "status", {"VmRSS", "VmHWM", "RssAnon", "RssFile", "RssShmem"})
    if not status:
        raise SystemExit(f"Can't read memory for PID {pid}")
    rollup = fields(proc / "smaps_rollup", {"Pss", "Pss_Anon", "Pss_File", "Pss_Shmem"})
    keys = {"anon", "file", "kernel", "shmem", "slab", "file_mapped"}
    memory_stat = fields(cgroup / "memory.stat", keys, colon=False) if cgroup else {}
    values = {}
    for key in ("memory.current", "memory.peak", "memory.max"):
        value = read(cgroup / key).strip() if cgroup else ""
        if value:
            values[key] = int(value) if value.isdigit() else value
    return {"time_unix": time.time(), "pid": pid, "process_kib": status,
            "pss_kib": rollup or None, "cgroup_bytes": values or None,
            "cgroup_stat_bytes": memory_stat or None}

def detected_cgroup(pid):
    root = pathlib.Path("/sys/fs/cgroup")
    for line in read(pathlib.Path(f"/proc/{pid}/cgroup")).splitlines():
        if line.startswith("0::"):
            p = root / line[3:].lstrip("/")
            if (p / "memory.current").is_file():
                return p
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
