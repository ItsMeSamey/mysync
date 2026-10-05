#!/usr/bin/env python3
"""Tiny synthetic checks only; never builds, installs, or creates a cgroup."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from cgroup_run import MEMORY, TASKS, read_limits, bad_events
from runtime_common import run_command, sha_file
from verify_runtime_snapshot import verify

class RuntimeHelpers(unittest.TestCase):
    def setUp(self):
        parent = Path(os.environ.get("QUALIFICATION_TEST_TMP", "build/helper-selftests"))
        parent.mkdir(parents=True, exist_ok=True)
        temporary = tempfile.TemporaryDirectory(dir=parent)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def limits(self):
        values = {"memory.max": str(MEMORY), "memory.swap.max": "0",
                  "pids.max": str(TASKS), "cpu.max": "200000 100000"}
        for name, value in values.items():
            (self.root / name).write_text(value)
        return values

    def test_exact_kernel_limits_required(self):
        self.limits()
        self.assertEqual(read_limits(self.root)["pids.max"], 512)

    def test_unbounded_or_wrong_limits_fail_closed(self):
        for name, value in (("memory.max", "max"), ("memory.max", str(MEMORY + 1)),
                            ("memory.swap.max", "1"), ("pids.max", "513"),
                            ("cpu.max", "max 100000"), ("cpu.max", "300000 100000")):
            self.limits()
            (self.root / name).write_text(value)
            with self.subTest(name=name, value=value), self.assertRaises(RuntimeError):
                read_limits(self.root)

    def test_missing_accounting_fails_closed(self):
        self.limits()
        (self.root / "pids.max").unlink()
        with self.assertRaises(OSError):
            read_limits(self.root)

    def test_oom_and_task_denial_are_never_passes(self):
        before = {"memory.events": {"oom": 0}, "pids.events": {"max": 0}}
        after = {"memory.events": {"oom": 1}, "pids.events": {"max": 2}}
        self.assertEqual(bad_events(before, after), {"memory.events.oom": 1, "pids.events.max": 2})

    def snapshot(self):
        source = self.root / "centeral/Cargo.toml"
        source.parent.mkdir()
        source.write_text("exact source")
        manifest = {"files": [{"path": "centeral/Cargo.toml", "sha256": sha_file(source),
                                "bytes": source.stat().st_size}], "auxiliary_files": [], "projects": {}}
        (self.root / "source-snapshot.json").write_text(json.dumps(manifest))
        return source

    def test_generated_output_is_allowed_but_source_mutation_is_not(self):
        source = self.snapshot()
        fingerprint = verify(self.root)["manifest_sha256"]
        generated = self.root / "centeral/android/app/build/example"
        generated.parent.mkdir(parents=True)
        generated.write_text("generated")
        verify(self.root, fingerprint)
        source.write_text("changed source")
        with self.assertRaisesRegex(RuntimeError, "snapshot differs"):
            verify(self.root, fingerprint)

    def test_unknown_source_and_manifest_change_are_rejected(self):
        self.snapshot()
        fingerprint = verify(self.root)["manifest_sha256"]
        extra = self.root / "centeral/unreviewed.rs"
        extra.write_text("extra")
        with self.assertRaisesRegex(RuntimeError, "unreviewed"):
            verify(self.root, fingerprint)
        extra.unlink()
        with (self.root / "source-snapshot.json").open("a") as stream:
            stream.write(" ")
        with self.assertRaisesRegex(RuntimeError, "manifest changed"):
            verify(self.root, fingerprint)

    def test_source_symlinks_are_rejected(self):
        source = self.snapshot()
        source.unlink()
        source.symlink_to("../source-snapshot.json")
        with self.assertRaisesRegex(RuntimeError, "symlink"):
            verify(self.root)

    def test_raw_child_exit_is_retained_on_failure(self):
        evidence = self.root / "build/evidence"
        with patch.dict(os.environ, QUALIFICATION_ROOT=str(self.root), QUALIFICATION_EVIDENCE=str(evidence)):
            with self.assertRaises(RuntimeError):
                run_command("synthetic-exit", [sys.executable, "-c", "raise SystemExit(7)"], cwd=self.root)
        self.assertEqual(json.loads((evidence / "synthetic-exit.json").read_text())["exit_code"], 7)
        self.assertEqual(json.loads((evidence / "synthetic-exit.child-exit.json").read_text())["exit_code"], 7)

    def test_timeout_retains_actual_owned_child_signal(self):
        evidence = self.root / "build/evidence"
        with patch.dict(os.environ, QUALIFICATION_ROOT=str(self.root), QUALIFICATION_EVIDENCE=str(evidence)):
            with self.assertRaises(RuntimeError):
                run_command("synthetic-timeout", [sys.executable, "-c", "import time; time.sleep(60)"],
                            cwd=self.root, timeout=0.05)
        raw = json.loads((evidence / "synthetic-timeout.child-exit.json").read_text())
        self.assertEqual(raw["exit_code"], -9)
        self.assertTrue(raw["timed_out"])
        self.assertIn("TimeoutExpired", raw["error"])

    def test_log_hash_failure_cannot_hide_child_exit_or_produce_success(self):
        evidence = self.root / "build/evidence"
        with patch.dict(os.environ, QUALIFICATION_ROOT=str(self.root), QUALIFICATION_EVIDENCE=str(evidence)), \
                patch("runtime_common.sha_file", side_effect=OSError("synthetic log hash failure")):
            with self.assertRaises(RuntimeError):
                run_command("synthetic-hash-failure", [sys.executable, "-c", "raise SystemExit(7)"], cwd=self.root)
        raw = json.loads((evidence / "synthetic-hash-failure.child-exit.json").read_text())
        final = json.loads((evidence / "synthetic-hash-failure.json").read_text())
        self.assertEqual(raw["exit_code"], 7)
        self.assertEqual(final["exit_code"], 7)
        self.assertIn("synthetic log hash failure", final["log_hash_error"])

    def test_success_needs_actual_child_zero(self):
        evidence = self.root / "build/evidence"
        with patch.dict(os.environ, QUALIFICATION_ROOT=str(self.root), QUALIFICATION_EVIDENCE=str(evidence)):
            record = run_command("synthetic-success", [sys.executable, "-c", "print('tiny helper check')"], cwd=self.root)
        self.assertEqual(record["exit_code"], 0)
        self.assertEqual(record["log_sha256"], sha_file(evidence / "synthetic-success.log"))

if __name__ == "__main__":
    unittest.main()

