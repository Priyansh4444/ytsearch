#!/usr/bin/env python3
"""Synthetic cgroup accounting tests; no live services or kernel changes."""
import importlib.util
import pathlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "ytsearch_profile", pathlib.Path(__file__).with_name("ytsearch-profile.py")
)
profile = importlib.util.module_from_spec(spec)
spec.loader.exec_module(profile)


class CgroupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name)
        self.proc = self.root / "proc"
        self.cg = self.root / "cgroup"
        self.pid = 42

    def put(self, path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def process(self, membership, mountinfo=""):
        directory = self.proc / str(self.pid)
        self.put(directory / "cgroup", membership)
        self.put(directory / "status", "VmRSS: 123 kB\nVmHWM: 145 kB\nVmSwap: 6 kB\n")
        self.put(directory / "smaps_rollup", "Pss: 55 kB\nSwapPss: 2 kB\n")
        self.put(self.proc / "self" / "mountinfo", mountinfo)

    def sample(self):
        group = profile.detected_cgroup(self.pid, self.proc, self.cg)
        return group, profile.memory(self.pid, group, self.proc)

    def test_v2_and_swap(self):
        group = self.cg / "app"
        self.put(group / "memory.current", "1000\n")
        self.put(group / "memory.peak", "1400\n")
        self.put(group / "memory.max", "max\n")
        self.put(group / "memory.swap.current", "200\n")
        self.put(group / "memory.stat", "anon 600\nfile 300\n")
        self.put(group / "memory.events", "oom 2\noom_kill 1\n")
        self.process("0::/app\n")
        discovered, result = self.sample()
        self.assertEqual(discovered, group)
        self.assertEqual(result["cgroup_version"], 2)
        self.assertEqual(result["cgroup_bytes"]["memory.swap.current"], 200)
        self.assertEqual(result["cgroup_bytes"]["memory.max"], "max")
        self.assertEqual(result["cgroup_peak_bytes"], 1400)
        self.assertEqual(result["cgroup_stat_bytes"], {"anon": 600, "file": 300})
        self.assertEqual(result["cgroup_events"], {"oom": 2, "oom_kill": 1})
        self.assertEqual(result["process_kib"]["VmSwap"], 6)
        self.assertEqual(result["pss_kib"]["SwapPss"], 2)

    def test_v1_delegated_mount_and_unavailable_peak(self):
        mount = self.root / "memory mount"
        group = mount / "worker"
        escaped = str(mount).replace(" ", r"\040")
        self.process(
            "0::/unrelated\n5:memory:/tenant/worker\n",
            f"10 1 0:7 /tenant {escaped} rw - cgroup cgroup rw,memory\n",
        )
        self.put(group / "memory.usage_in_bytes", "3000\n")
        self.put(group / "memory.max_usage_in_bytes", "0\n")
        self.put(group / "memory.memsw.usage_in_bytes", "4500\n")
        self.put(group / "memory.stat", "rss 100\ncache 200\ntotal_rss 1900\ntotal_swap 500\n")
        self.put(group / "memory.failcnt", "8\n")
        self.put(group / "memory.oom_control", "under_oom 0\noom_kill 1\n")
        discovered, result = self.sample()
        self.assertEqual(discovered, group)
        self.assertEqual(result["cgroup_version"], 1)
        self.assertEqual(result["cgroup_bytes"]["memory.memsw.usage_in_bytes"], 4500)
        self.assertEqual(result["cgroup_bytes"]["memory.max_usage_in_bytes"], 0)
        self.assertIsNone(result["cgroup_peak_bytes"])
        self.assertEqual(result["cgroup_stat_bytes"]["total_swap"], 500)
        self.assertEqual(result["cgroup_stat_bytes"]["total_rss"], 1900)
        self.assertNotIn("anon", result["cgroup_stat_bytes"])
        self.assertEqual(result["cgroup_events"], {"under_oom": 0, "oom_kill": 1, "failcnt": 8})

    def test_v1_conventional_mount_and_valid_peak(self):
        group = self.cg / "memory" / "job"
        self.process("7:memory:/job\n")
        self.put(group / "memory.usage_in_bytes", "500\n")
        self.put(group / "memory.max_usage_in_bytes", "700\n")
        discovered, result = self.sample()
        self.assertEqual(discovered, group)
        self.assertEqual(result["cgroup_peak_bytes"], 700)
        self.assertNotIn("memory.memsw.usage_in_bytes", result["cgroup_bytes"])

    def test_no_matching_memory_mount(self):
        self.process("1:cpu:/job\n0::/missing\n")
        self.put(self.cg / "memory.current", "123\n")
        discovered, result = self.sample()
        self.assertIsNone(discovered)
        self.assertIsNone(result["cgroup_version"])
        self.assertIsNone(result["cgroup_peak_bytes"])
        self.assertIsNone(result["cgroup_bytes"])

    def test_v2_nonzero_peak_below_current_is_not_usable(self):
        group = self.cg / "app"
        self.process("0::/app\n")
        self.put(group / "memory.current", "1000\n")
        self.put(group / "memory.peak", "500\n")
        _, result = self.sample()
        self.assertIsNone(result["cgroup_peak_bytes"])
        self.assertEqual(result["cgroup_bytes"]["memory.peak"], 500)


if __name__ == "__main__":
    unittest.main()
