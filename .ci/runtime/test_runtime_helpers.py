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
from cgroup_run import MEMORY, TASKS, read_limits, bad_events, outer
from runtime_common import run_command, sha_file, filesystem_space
from verify_runtime_snapshot import verify
from android_build import apk_signer_sha256


class ApkSignerReport(unittest.TestCase):
    CERTIFICATE = "8ff1e001c202e39a0c487c0c0545cc638c06a1b752408f22448e0d772c060e01"
    REPORT_37 = (
        "Verifies\n"
        "Verified using v2 scheme (APK Signature Scheme v2): true\n"
        "Number of signers: 1\n"
        "V2 Signer: certificate DN: CN=Centeral QA 20261006\n"
        "V2 Signer: certificate SHA-256 digest: " + CERTIFICATE + "\n"
        "V2 Signer: public key SHA-256 digest: " + "5c" * 32 + "\n"
    )

    def test_real_build_tools_37_report_and_legacy_numbered_report(self):
        self.assertEqual(apk_signer_sha256(self.REPORT_37), self.CERTIFICATE)
        legacy = self.REPORT_37.replace("V2 Signer:", "Signer #1")
        self.assertEqual(apk_signer_sha256(legacy), self.CERTIFICATE)

    def test_ambiguous_missing_or_malformed_signers_are_rejected(self):
        extra = "V2 Signer: certificate SHA-256 digest: " + self.CERTIFICATE + "\n"
        for report in (
            self.REPORT_37.replace("Number of signers: 1", "Number of signers: 2"),
            self.REPORT_37.replace("Number of signers: 1\n", ""),
            self.REPORT_37 + "Number of signers: 1\n",
            self.REPORT_37 + extra,
            self.REPORT_37 + extra.replace("V2 Signer:", "Unknown Signer:"),
            self.REPORT_37.replace("V2 Signer:", "Signer #2"),
            self.REPORT_37.replace(extra, ""),
            self.REPORT_37.replace(self.CERTIFICATE, self.CERTIFICATE[:-1]),
        ):
            with self.subTest(report=report), self.assertRaises(RuntimeError):
                apk_signer_sha256(report)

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

    def test_filesystem_headroom_is_retained_before_and_after_command(self):
        evidence = self.root / "build/evidence"
        with patch.dict(os.environ, QUALIFICATION_ROOT=str(self.root), QUALIFICATION_EVIDENCE=str(evidence)):
            record = run_command("synthetic-space", [sys.executable, "-c", "pass"], cwd=self.root)
        for key in ("filesystem_before", "filesystem_after"):
            self.assertEqual(record[key]["path"], ".")
            self.assertGreater(record[key]["total_bytes"], 0)
            self.assertGreaterEqual(record[key]["free_bytes"], 0)
            self.assertLessEqual(record[key]["free_bytes"], record[key]["total_bytes"])
        raw = json.loads((evidence / "synthetic-space.child-exit.json").read_text())
        self.assertEqual(raw["exit_code"], 0)
        self.assertIn("filesystem_before", raw)
        self.assertNotIn("filesystem_after", raw)

    def test_post_exit_space_failure_preserves_immediate_raw_status(self):
        evidence = self.root / "build/evidence"
        before = filesystem_space(self.root)
        calls = []
        def measurement(root):
            calls.append(root)
            if len(calls) == 1:
                return before
            raw = json.loads((evidence / "synthetic-space-error.child-exit.json").read_text())
            self.assertEqual(raw["exit_code"], 7)
            raise OSError("synthetic filesystem measurement failure")
        with patch.dict(os.environ, QUALIFICATION_ROOT=str(self.root), QUALIFICATION_EVIDENCE=str(evidence)), \
                patch("runtime_common.filesystem_space", side_effect=measurement):
            with self.assertRaises(RuntimeError):
                run_command("synthetic-space-error", [sys.executable, "-c", "raise SystemExit(7)"], cwd=self.root)
        final = json.loads((evidence / "synthetic-space-error.json").read_text())
        self.assertEqual(final["exit_code"], 7)
        self.assertIn("synthetic filesystem measurement failure", final["filesystem_after_error"])

    def test_prelaunch_space_failure_does_not_start_a_child(self):
        evidence = self.root / "build/evidence"
        with patch.dict(os.environ, QUALIFICATION_ROOT=str(self.root), QUALIFICATION_EVIDENCE=str(evidence)), \
                patch("runtime_common.filesystem_space", side_effect=OSError("missing filesystem")), \
                patch("runtime_common.subprocess.Popen") as launch:
            with self.assertRaises(RuntimeError):
                run_command("synthetic-space-before-error", ["must-not-launch"], cwd=self.root)
            launch.assert_not_called()
        raw = json.loads((evidence / "synthetic-space-before-error.child-exit.json").read_text())
        self.assertIsNone(raw["exit_code"])
        self.assertNotIn("child_pid", raw)

    def test_actual_cgroup_launch_exports_only_dev_test_debug_overrides(self):
        for platform in ("linux", "android"):
            launched = []
            def fake_run(argv, **kwargs):
                if argv[2] == "systemd-run":
                    launched.append(argv)
                    unit = next(x.removeprefix("--unit=") for x in argv if x.startswith("--unit="))
                    result = self.root / "build/evidence" / platform / "cgroup-result.json"
                    result.write_text(json.dumps({"unit": unit, "status": "success"}))
                return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")
            with self.subTest(platform=platform), patch.dict(os.environ, {
                    "GITHUB_ACTIONS": "true", "RUNNER_OS": "Linux", "GITHUB_WORKSPACE": str(self.root),
                    "PATH": os.defpath, "CARGO_PROFILE_DEV_DEBUG": "2", "CARGO_PROFILE_TEST_DEBUG": "2"}, clear=True), \
                    patch("cgroup_run.Path.cwd", return_value=self.root), \
                    patch("cgroup_run.subprocess.run", side_effect=fake_run):
                self.assertEqual(outer(platform), 0)
            self.assertEqual(len(launched), 1)
            profile_flags = [x for x in launched[0] if x.startswith("--setenv=CARGO_PROFILE_")]
            self.assertEqual(set(profile_flags), {"--setenv=CARGO_PROFILE_DEV_DEBUG=0",
                                                 "--setenv=CARGO_PROFILE_TEST_DEBUG=0"})

if __name__ == "__main__":
    unittest.main()

