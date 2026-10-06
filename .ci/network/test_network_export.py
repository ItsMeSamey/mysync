import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import network_export as e

PINNED = {"source": {"manifest_sha256": "frozen"}, "worker": {"sha256": "0" * 64, "bytes": 3},
          "launcher_inputs": {"runtime_commit": "pinned"}, "launcher_input_sha256": "seal"}
ORIGIN = {"runtime_import": PINNED, "source": PINNED["source"]}


class ExportTests(unittest.TestCase):
    def setUp(self):
        # Owned local fixtures only; never use the host's /tmp or create namespaces.
        parent = Path.cwd() / ".tmp/network-export-helper-tests"
        parent.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(dir=parent)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.candidate = self.root / "candidate"
        self.candidate.mkdir()
        self.output = self.root / "output"
        self.output.mkdir(mode=0o700)
        self.uid, self.gid = os.getuid(), os.getgid()

    def source(self, name, raw):
        path = self.candidate / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(raw)
        return path

    def collect(self, files):
        with patch.object(e.network, "read_inputs", return_value=({"runtime_commit": "pinned"}, "seal")), \
                patch.object(e.network, "verify_source", return_value={"manifest_sha256": "frozen"}), \
                patch.object(e.public_resume, "read_origin", return_value=(ORIGIN, "origin-seal")), \
                patch.object(e, "prior_unit_state", return_value={"populated": 0}), \
                patch.object(e, "selected_files", return_value=iter(files)):
            return e.collect(self.candidate, self.output, self.uid, self.gid)

    def test_missing_anchor_and_file_are_explicitly_absent(self):
        self.assertIsNone(e.read_selected(self.root / "absent", "file", 10))
        self.assertIsNone(e.read_selected(self.root, "absent/file", 10))

    def test_symlink_file_and_ancestor_are_rejected(self):
        target = self.source("private/secret", b"secret")
        (self.candidate / "link").symlink_to(target)
        (self.candidate / "dirlink").symlink_to(target.parent, target_is_directory=True)
        for name in ("link", "dirlink/secret"):
            with self.assertRaises(OSError):
                e.read_selected(self.candidate, name, 100)

    def test_nonregular_and_oversized_sources_are_rejected(self):
        os.mkfifo(self.candidate / "pipe")
        with self.assertRaises(RuntimeError):
            e.read_selected(self.candidate, "pipe", 10)
        self.source("large", b"1234")
        with self.assertRaises(RuntimeError):
            e.read_selected(self.candidate, "large", 3)

    def test_relative_paths_reject_escape(self):
        for name in ("", "../secret", "/secret", "a/../b", "a//b", "a\\b"):
            with self.assertRaises(RuntimeError):
                e.relative(name)

    def test_copy_is_exclusive_and_source_permissions_unchanged(self):
        path = self.source("private/receipt", b"evidence")
        path.chmod(0o600)
        before = path.stat()
        raw = e.read_selected(self.candidate, "private/receipt", 100)
        e.write_owned(self.output, "nested/receipt", raw, self.uid, self.gid)
        self.assertEqual((self.output / "nested/receipt").read_bytes(), raw)
        self.assertEqual(stat.S_IMODE((self.output / "nested").stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE((self.output / "nested/receipt").stat().st_mode), 0o600)
        with self.assertRaises(FileExistsError):
            e.write_owned(self.output, "nested/receipt", b"replacement", self.uid, self.gid)
        after = path.stat()
        self.assertEqual((before.st_mode, before.st_uid, before.st_gid, before.st_ctime_ns),
                         (after.st_mode, after.st_uid, after.st_gid, after.st_ctime_ns))

    def test_existing_export_symlink_is_never_followed(self):
        (self.output / "escape").symlink_to(self.candidate, target_is_directory=True)
        with self.assertRaises(OSError):
            e.write_owned(self.output, "escape/file", b"bad", self.uid, self.gid)
        self.assertFalse((self.candidate / "file").exists())

    def test_selection_excludes_private_configuration_and_state(self):
        names = [row[1] for row in e.selected_files()]
        self.assertFalse(any(name in {"a.json", "b.json", "bootstrap1.json", "endpoint.json", "relay.log"} for name in names))
        self.assertFalse(any("data-" in name or "node_modules" in name or "private-proc" in name for name in names))
        self.assertIn("reused-public/artifact.zip", names)

    def test_active_or_populated_prior_unit_is_rejected(self):
        unit = "centeral-network-" + "a" * 32 + ".service"
        for state, populated in (("active", 0), ("deactivating", 0), ("failed", 1)):
            with self.assertRaises(RuntimeError):
                e.validate_quiescence(unit, {"ActiveState": state}, populated)
        e.validate_quiescence(unit, {"ActiveState": "failed"}, 0)
        with self.assertRaises(RuntimeError):
            e.validate_quiescence("unrelated.service", {"ActiveState": "inactive"}, 0)

    def test_garbage_collected_successful_unit_is_explicitly_inactive(self):
        unit = "centeral-network-" + "a" * 32 + ".service"
        self.source("build/network/hosted-network-cgroup-start.json", json.dumps({"unit": unit}).encode())
        observed = subprocess.CompletedProcess([], 1, "LoadState=not-found\nActiveState=inactive\nSubState=dead\nControlGroup=\n", "")
        with patch.object(e.subprocess, "run", return_value=observed):
            record = e.prior_unit_state(self.candidate)
        self.assertEqual(record["systemctl_exit_code"], 1)
        self.assertEqual(record["properties"]["ActiveState"], "inactive")

    def test_systemctl_error_without_exact_inactive_observation_is_rejected(self):
        unit = "centeral-network-" + "a" * 32 + ".service"
        self.source("build/network/hosted-network-cgroup-start.json", json.dumps({"unit": unit}).encode())
        with patch.object(e.subprocess, "run", return_value=subprocess.CompletedProcess([], 1, "", "not retained")):
            with self.assertRaises(RuntimeError):
                e.prior_unit_state(self.candidate)

    def test_timing_rejects_duplicates_and_nonfinite_or_private_fields(self):
        base = {"file_put_seconds": 1, "visibility_seconds_after_put": 2, "total_seconds": 3}
        e.validate_timing(json.dumps(base).encode())
        for raw in (b'{"file_put_seconds":"SECRET","file_put_seconds":1,"visibility_seconds_after_put":2,"total_seconds":3}',
                    json.dumps({**base, "token": "secret"}).encode(),
                    json.dumps({**base, "total_seconds": float("nan")}).encode(),
                    json.dumps({**base, "total_seconds": True}).encode(), b'[]'):
            with self.assertRaises(RuntimeError):
                e.validate_timing(raw)

    def test_guard_projection_retains_contamination_not_command_secret(self):
        raw = b'CONTAMINATED: host became busy during measurement\nBUSY pid=42 cpu=90.2 cmd=node --token=SECRET\n'
        self.source("build/network/matrix-routed.log", raw)
        receipt = {"classification": "host-contamination", "exit_code": 75, "log_sha256": e.digest(raw)}
        receipt_raw = json.dumps(receipt).encode()
        self.source("build/network/matrix-routed.json", receipt_raw)
        result = self.collect([("root", "matrix-routed.json", "matrix-routed.json", "original", 10000),
                               ("root", "matrix-routed.log", "matrix-routed.log.projection.json", "guard-projection", 10000)])
        self.assertEqual(result["status"], "success")
        self.assertFalse(result["qualification_success_claim"])
        self.assertEqual((self.output / "matrix-routed.json").read_bytes(), receipt_raw)
        projected = (self.output / "matrix-routed.log.projection.json").read_bytes()
        self.assertNotIn(b"SECRET", projected)
        self.assertIn(b"host-contamination", receipt_raw)
        self.assertEqual(result["files"][1]["source_sha256"], receipt["log_sha256"])

    def test_partial_failure_does_not_claim_success(self):
        self.source("build/network/worker", b"unverified")
        result = self.collect([("root", "worker", "worker", "verified-binary", 100),
                               ("root", "missing", "missing", "original", 100)])
        self.assertEqual(result["status"], "incomplete")
        self.assertFalse(result["qualification_success_claim"])
        self.assertEqual(result["missing"], ["missing"])
        self.assertFalse((self.output / "worker").exists())
        self.assertTrue((self.output / "export-manifest.json").exists())

    def test_binary_identity_mismatch_is_not_exported(self):
        self.source("build/network/import-receipt.json", json.dumps(PINNED).encode())
        self.source("build/network/worker", b"bad")
        result = self.collect([("root", "worker", "worker", "verified-binary", 100)])
        self.assertEqual(result["status"], "incomplete")
        self.assertFalse((self.output / "worker").exists())

    def test_projection_must_bind_both_original_and_exported_bytes(self):
        self.source("build/network/matrix-routed.log", b"raw")
        with patch.object(e.projection, "project_matrix_guard", return_value=(b"wrong", {"source_sha256": "bad"})):
            result = self.collect([("root", "matrix-routed.log", "guard.projection.json", "guard-projection", 100)])
        self.assertEqual(result["status"], "incomplete")
        self.assertFalse((self.output / "guard.projection.json").exists())

    def test_guard_original_receipt_hash_must_match(self):
        self.source("build/network/matrix-routed.log", b"QUIET\n")
        self.source("build/network/matrix-routed.json", b'{"log_sha256":"bad"}')
        result = self.collect([("root", "matrix-routed.log", "guard.projection.json", "guard-projection", 100)])
        self.assertEqual(result["status"], "incomplete")
        self.assertFalse((self.output / "guard.projection.json").exists())

    def test_aggregate_source_and_output_bounds(self):
        self.source("build/network/a", b"12")
        self.source("build/network/b", b"34")
        files = [("root", name, name, "original", 100) for name in ("a", "b")]
        with patch.object(e, "MAX_SOURCE_TOTAL", 3):
            result = self.collect(files)
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["exported_bytes"], 2)
        self.assertFalse((self.output / "b").exists())

    def test_runtime_import_and_reuse_must_match_sealed_origin(self):
        args = (PINNED["launcher_inputs"], "seal", PINNED["source"])
        e.validate_origins(*args, PINNED, None, ORIGIN)
        e.validate_origins(*args, None, None, ORIGIN)
        for imported, reuse in (({**PINNED, "archive_sha256": "unreviewed"}, None),
                                (PINNED, {"status": "success", "origin": ORIGIN, "tests_executed": 2}),
                                (PINNED, {"status": "success", "origin": {}, "tests_executed": 0})):
            with self.assertRaises(RuntimeError):
                e.validate_origins(*args, imported, reuse, ORIGIN)

    def test_missing_original_guard_binding_rejects_projection(self):
        self.source("build/network/matrix-routed.log", b"QUIET\n")
        result = self.collect([("root", "matrix-routed.log", "guard.projection.json", "guard-projection", 100)])
        self.assertEqual(result["status"], "incomplete")
        self.assertFalse((self.output / "guard.projection.json").exists())

    def test_aggregate_output_bound_rejects_only_excess_files(self):
        self.source("build/network/a", b"12")
        self.source("build/network/b", b"34")
        files = [("root", name, name, "original", 100) for name in ("a", "b")]
        with patch.object(e, "MAX_TOTAL", 3):
            result = self.collect(files)
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["exported_bytes"], 2)
        self.assertFalse((self.output / "b").exists())


if __name__ == "__main__":
    unittest.main()
