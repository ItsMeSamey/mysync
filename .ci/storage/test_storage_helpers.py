#!/usr/bin/env python3
"""Tiny negative fixtures only: no npm install, Cargo, app or native builds."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest

import storage_qualify as q


def suite_fixture():
    targets = [(package, package.replace("-", "_"), ["lib"]) for package in q.PACKAGES]
    targets += [(package, target, ["test"]) for package, target in q.REQUIRED_TESTS]
    lines, sections = [], []
    for index, (package, target, kind) in enumerate(targets):
        executable = "build/target/debug/deps/" + target + "-" + str(index)
        lines.append(json.dumps({"reason": "compiler-artifact", "package_id": "path+file:///fixture/" + package + "#" + package + "@1.0.0",
                                 "target": {"name": target, "kind": kind}, "profile": {"test": True}, "executable": executable}))
        tests = q.REQUIRED_TESTS.get((package, target), ())
        block = ["     Running " + target + " (" + executable + ")"]
        block += ["test " + test + " ... ok" for test in tests]
        block += ["test result: ok. " + str(len(tests)) + " passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"]
        sections += block
    for name in sorted(q.LIBRARIES):
        sections += ["   Doc-tests " + name,
                     "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"]
    return "\n".join(lines + sections) + "\n"


class CompletionTests(unittest.TestCase):
    def test_complete_graph(self):
        result = q.validate_suite_log(suite_fixture())
        self.assertEqual(len(result["required_tests_passed"]), 14)
        self.assertEqual(result["passed"], 14)
        self.assertEqual(len(result["test_executables"]), 10)

    def test_missing_actual_oracle_test(self):
        text = suite_fixture().replace("test hello_world ... ok\n", "")
        with self.assertRaisesRegex(RuntimeError, "exactly once"):
            q.validate_suite_log(text)

    def test_missing_target_completion(self):
        text = suite_fixture().replace("test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s", "")
        with self.assertRaises(RuntimeError):
            q.validate_suite_log(text)

    def test_no_filtered_or_measured_claim(self):
        for value in ("1 measured; 0 filtered out", "0 measured; 1 filtered out"):
            with self.subTest(value=value), self.assertRaisesRegex(RuntimeError, "measured, filtered"):
                q.validate_suite_log(suite_fixture().replace("0 measured; 0 filtered out", value, 1))

    def test_no_unexecuted_compiled_harness(self):
        extra = json.dumps({"reason": "compiler-artifact", "package_id": "path+file:///fixture/hypercore#hypercore@1",
                            "target": {"name": "extra", "kind": ["test"]}, "profile": {"test": True}, "executable": "build/extra"})
        with self.assertRaisesRegex(RuntimeError, "every selected"):
            q.validate_suite_log(extra + "\n" + suite_fixture())

    def test_rejects_criterion(self):
        with self.assertRaisesRegex(RuntimeError, "benchmark"):
            q.validate_suite_log(suite_fixture().replace('"kind": ["test"]', '"kind": ["bench"]', 1))

    def test_missing_doc_harness(self):
        text = suite_fixture().replace("   Doc-tests hyperbee", "   Doc-tests wrong_lib")
        with self.assertRaises(RuntimeError):
            q.validate_suite_log(text)

    def test_test_name_cannot_move_to_different_target(self):
        text = suite_fixture().replace("test hello_world ... ok\n", "")
        text = text.replace("test javascript_corestore_and_rust_are_bidirectionally_compatible ... ok",
                            "test hello_world ... ok\ntest javascript_corestore_and_rust_are_bidirectionally_compatible ... ok")
        with self.assertRaises(RuntimeError):
            q.validate_suite_log(text)


class FileGuards(unittest.TestCase):
    def setUp(self):
        parent = Path(__file__).parent / "test-fixtures"
        parent.mkdir(exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="guard-", dir=parent)
        self.root = Path(self.temporary.name).resolve()

    def tearDown(self):
        self.temporary.cleanup()

    def copy_fixture(self):
        name = "centeral/src/lib.rs"
        source = self.root / name
        source.parent.mkdir(parents=True)
        source.write_text("pub fn value() {}\n")
        manifest = {"files": [{"path": name, "bytes": source.stat().st_size, "sha256": q.sha_file(source)}], "auxiliary_files": []}
        (self.root / "source-snapshot.json").write_text(json.dumps(manifest))
        (self.root / ".snapshot-isolated").write_text("fixture\n")
        copy = self.root / "build/copy"
        copy.parent.mkdir()
        q.copy_source(self.root, copy)
        return copy

    def test_copy_accepts_only_known_generated_output(self):
        copy = self.copy_fixture()
        generated = copy / "centeral/crates/hyperbee/tests/common/js/data/basic"
        generated.mkdir(parents=True)
        (generated / "generated-db").write_bytes(b"fixture")
        q.verify_copy(self.root, copy)
        (copy / "unexpected.lock").write_text("oops")
        with self.assertRaisesRegex(RuntimeError, "unexpected generated"):
            q.verify_copy(self.root, copy)

    def test_copy_rejects_changed_original_even_under_allowance(self):
        copy = self.copy_fixture()
        (copy / "centeral/src/lib.rs").write_text("changed")
        with self.assertRaisesRegex(RuntimeError, "copied source differs"):
            q.verify_copy(self.root, copy)

    def test_copy_rejects_generated_directory_symlink(self):
        copy = self.copy_fixture()
        path = copy / "centeral/crates/hypercore/tests/js/node_modules"
        path.parent.mkdir(parents=True)
        path.symlink_to(self.root, target_is_directory=True)
        with self.assertRaisesRegex(RuntimeError, "symlink"):
            q.verify_copy(self.root, copy)

    def metadata_fixture(self):
        target = self.root / "build/target"
        output = target / "debug/build/rust-librocksdb-sys-fixture/out"
        output.mkdir(parents=True)
        (output / "librocksdb.a").write_bytes(b"static-archive-fixture")
        include = self.root / "build/cargo-home/registry/src/fixture/rocksdb/include"
        (include / "rocksdb").mkdir(parents=True)
        (include / "rocksdb/c.h").write_text("native-header-fixture")
        (output.parent / "output").write_text("cargo::metadata=root=" + str(output) + "\ncargo::metadata=include=" + str(include) + "\n")
        text = json.dumps({"reason": "build-script-executed", "package_id": "registry+https://example/#rust-librocksdb-sys@1", "out_dir": str(output)})
        return target, output, text

    def test_native_metadata_reuses_exact_archive(self):
        target, output, text = self.metadata_fixture()
        env, receipt = q.rocksdb_metadata(text, self.root, target)
        self.assertEqual(env["ROCKSDB_LIB_DIR"], str(output))
        self.assertEqual(env["ROCKSDB_STATIC"], "1")
        self.assertEqual(receipt["archive_sha256"], hashlib.sha256(b"static-archive-fixture").hexdigest())
        before = q.native_inventory(target)
        (output / "librocksdb.a").write_bytes(b"different")
        self.assertNotEqual(before, q.native_inventory(target))

    def test_native_metadata_rejects_ambiguous_builds(self):
        target, output, text = self.metadata_fixture()
        second = json.loads(text)
        second["out_dir"] = str(output.parent / "other")
        with self.assertRaisesRegex(RuntimeError, "exactly one"):
            q.rocksdb_metadata(text + "\n" + json.dumps(second), self.root, target)

    def test_native_metadata_rejects_missing_root(self):
        target, output, text = self.metadata_fixture()
        (output.parent / "output").write_text("cargo::metadata=include=unknown\n")
        with self.assertRaisesRegex(RuntimeError, "missing or ambiguous"):
            q.rocksdb_metadata(text, self.root, target)

    def test_makeflags_keeps_pinned_install_override(self):
        recipe = "JS_INSTALL := npm install\nprint:\n\t@printf '%s\\n' '$(JS_INSTALL)'\n"
        env = {**os.environ, "MAKEFLAGS": r"JS_INSTALL=npm\ ci\ --ignore-scripts\ --no-audit\ --no-fund"}
        result = subprocess.run(["make", "--no-print-directory", "-f", "-", "print"], input=recipe, text=True,
                                capture_output=True, env=env, cwd=self.root, timeout=10, check=True)
        self.assertEqual(result.stdout, "npm ci --ignore-scripts --no-audit --no-fund\n")

    def test_actual_hyperbee_makefile_query_can_confirm_current_data(self):
        relative = Path("crates/hyperbee/tests/common/js/Makefile")
        candidates = (Path.cwd() / relative, Path.cwd() / "candidate/centeral" / relative)
        source = next((path for path in candidates if path.is_file()), None)
        self.assertIsNotNone(source, "run fixture from repository root or hosted checkout parent")
        (self.root / "Makefile").write_bytes(source.read_bytes())
        now = time.time_ns()
        for name in ("package.json", "package-lock.json", "fixture.js"):
            path = self.root / name
            path.write_text("fixture input; no JavaScript is executed\n")
            os.utime(path, ns=(now - 20_000_000_000, now - 20_000_000_000))
        (self.root / "node_modules").mkdir()
        os.utime(self.root / "node_modules", ns=(now - 10_000_000_000, now - 10_000_000_000))
        (self.root / "data").mkdir()
        env = {**os.environ, "HYPERBEE_NODE": "fixture-node-not-executed",
               "MAKEFLAGS": r"JS_INSTALL=npm\ ci\ --ignore-scripts\ --no-audit\ --no-fund"}
        command = ["make", "--no-print-directory", "-q", "data"]
        current = subprocess.run(command, cwd=self.root, env=env, capture_output=True, timeout=10)
        self.assertEqual(current.returncode, 0, current.stderr)
        os.utime(self.root / "fixture.js", ns=(now + 1_000_000_000, now + 1_000_000_000))
        stale = subprocess.run(command, cwd=self.root, env=env, capture_output=True, timeout=10)
        self.assertEqual(stale.returncode, 1, stale.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
