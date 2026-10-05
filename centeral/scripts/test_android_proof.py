#!/usr/bin/env python3
"""No-device regressions for the physical qualification safety boundary."""
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("android_proof", Path(__file__).with_name("android-proof.py"))
proof = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(proof)


class FakeAndroid(proof.Android):
    def __init__(self, evidence, replies, identity=None):
        self.owner = "a" * 32
        self.serial = "test-device"
        self.evidence = evidence
        self.replies = list(replies)
        self.identity = identity
        self.uploads = []
        self.commands = []

    def build_guard(self):
        return {"source_sha256": "b" * 64, "apk_sha256": "c" * 64, "build_exit_code": 0}

    def private(self, args, data=None, allow_failure=False):
        return subprocess.CompletedProcess(args, 0, self.replies.pop(0), b"")

    def remote(self, args, data=None, mode="shell", allow_failure=False):
        return subprocess.CompletedProcess(args, 0, b"test\n", b"")

    def upload(self, name, data):
        self.uploads.append((name, data))

    def begin(self, command, extras=None):
        self.commands.append(command)
        return "d" * 32

    def finish(self, request_id, timeout=120):
        return self.identity


class SafetyTests(unittest.TestCase):
    def setUp(self):
        root = Path(".tmp/quality-20261006")
        root.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="harness-unit-", dir=root)
        self.addCleanup(self.temporary.cleanup)
        self.evidence = Path(self.temporary.name) / "evidence"
        self.public = "e" * 64
        self.owner = json.dumps({
            "owner": "a" * 32, "account_public_id": self.public,
            "purpose": "centeral-physical-quality",
        }).encode()

    def test_populated_unowned_installation_is_not_adopted(self):
        android = FakeAndroid(self.evidence, [b"MISSING", b"account.json\n"])
        with self.assertRaisesRegex(RuntimeError, "unowned"):
            android.prepare(self.public)
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, [])

    def test_foreign_owner_is_not_overwritten(self):
        android = FakeAndroid(self.evidence, [b'{"owner":"someone-else"}'])
        with self.assertRaisesRegex(RuntimeError, "another/unknown"):
            android.prepare(self.public)
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, [])

    def test_owned_marker_does_not_authorize_replacing_another_account(self):
        android = FakeAndroid(self.evidence, [self.owner],
                              {"authenticated": True, "public_id": "f" * 64})
        with self.assertRaisesRegex(RuntimeError, "refusing replacement"):
            android.prepare(self.public)
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, ["bootstrap"])

    def test_empty_fresh_installation_is_claimed_without_account_reset(self):
        android = FakeAndroid(self.evidence, [b"MISSING", b""], {"authenticated": False})
        result = android.prepare(self.public)
        self.assertTrue(result["fresh"])
        self.assertEqual(android.uploads, [(proof.OWNER_FILE, self.owner)])
        self.assertEqual(android.commands, ["bootstrap"])

    def test_owned_matching_account_can_be_reused_without_reset(self):
        android = FakeAndroid(self.evidence, [self.owner],
                              {"authenticated": True, "public_id": self.public})
        result = android.prepare(self.public)
        self.assertFalse(result["fresh"])
        self.assertEqual(android.uploads, [])
        self.assertEqual(android.commands, ["bootstrap"])

    def test_stale_completion_cannot_satisfy_current_command(self):
        self.evidence.mkdir()
        stale = json.dumps({"request_id": "0" * 32, "ok": True, "value": "{}"}).encode()
        current = json.dumps({"request_id": "d" * 32, "ok": True, "value": '{"ready":true}'}).encode()
        android = FakeAndroid(self.evidence, [stale, current])
        with patch.object(proof.time, "sleep"):
            result = proof.Android.finish(android, "d" * 32)
        self.assertEqual(result, {"ready": True})
        self.assertEqual(android.replies, [])
        self.assertTrue((self.evidence / ("d" * 32 + ".completed.json")).is_file())

    def test_correlated_failure_is_not_ignored(self):
        self.evidence.mkdir()
        failure = json.dumps({"request_id": "d" * 32, "ok": False, "error": "provider failed"}).encode()
        android = FakeAndroid(self.evidence, [failure])
        with self.assertRaisesRegex(RuntimeError, "provider failed"):
            proof.Android.finish(android, "d" * 32)

    def test_artifact_paths_reject_escape_and_symlink(self):
        with self.assertRaises(RuntimeError):
            proof.checked_path("../escape", True)
        with self.assertRaises(RuntimeError):
            proof.checked_path(Path.cwd(), True)
        link = Path(self.temporary.name) / "link"
        link.symlink_to("missing")
        with self.assertRaises(RuntimeError):
            proof.checked_path(link / "result.json", True)

    def test_reset_or_secret_export_commands_are_never_admitted(self):
        android = FakeAndroid(self.evidence, [])
        for command in ("logout", "restore-account", "create-account", "export-secret"):
            with self.assertRaisesRegex(RuntimeError, "allowlist"):
                proof.Android.begin(android, command)


if __name__ == "__main__":
    unittest.main()

