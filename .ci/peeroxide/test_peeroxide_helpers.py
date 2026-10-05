#!/usr/bin/env python3
"""No network/build/process launches: fail-closed receipt and parser fixtures."""
import json
from pathlib import Path
import tempfile
import unittest

import peeroxide_cgroup as group
import peeroxide_qualify as lane


def suite_fixture():
    targets = [(name, ["lib"]) for name in ("libudx", "peeroxide_dht", "peeroxide")]
    targets += [(name, ["test"]) for name in ("secret_stream_interop", "hyperswarm_interop", "protomux_interop")]
    lines = []
    for name, kind in targets:
        lines.append(json.dumps({"reason": "compiler-artifact", "profile": {"test": True},
                                "executable": "build/target/debug/deps/" + name + "-abc",
                                "target": {"name": name, "kind": kind}, "package_id": name}))
    for name, kind in targets:
        lines.append("     Running tests/" + name + ".rs (build/target/debug/deps/" + name + "-abc)")
        required = lane.REQUIRED_TESTS.get(name, ())
        if name == "protomux_interop":
            required = ("rust_initiator_node_responder",)
        lines += ["test " + test + " ... ok" for test in required]
        lines.append("test result: ok. " + str(len(required)) + " passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s")
    for name in ("libudx", "peeroxide_dht", "peeroxide"):
        lines += ["   Doc-tests " + name, "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"]
    return "\n".join(lines) + "\n"


class CompletionTests(unittest.TestCase):
    def test_complete_workspace_with_duplicate_name_in_other_target(self):
        result = lane.validate_suite_log(suite_fixture())
        self.assertEqual(result["summaries"], 9)
        self.assertEqual(len(result["test_executables"]), 6)
        self.assertEqual(len(result["required_tests_passed"]), 4)

    def test_secretstream_target_cannot_borrow_protomux_success(self):
        fixture = suite_fixture().replace("test rust_initiator_node_responder ... ok", "test rust_initiator_node_responder ... ignored", 1)
        with self.assertRaisesRegex(RuntimeError, "required test"):
            lane.validate_suite_log(fixture)

    def test_missing_regression_fails(self):
        fixture = suite_fixture().replace("test secret_stream::tests::oversized_udx_write_preserves_cipher_state ... ok", "")
        with self.assertRaisesRegex(RuntimeError, "required test"):
            lane.validate_suite_log(fixture)

    def test_filtered_suite_fails(self):
        with self.assertRaisesRegex(RuntimeError, "filtered"):
            lane.validate_suite_log(suite_fixture().replace("0 filtered out", "1 filtered out", 1))

    def test_missing_doctest_completion_fails(self):
        fixture = suite_fixture().rsplit("test result: ok.", 1)[0]
        with self.assertRaises(RuntimeError):
            lane.validate_suite_log(fixture)

    def test_no_result_fails(self):
        with self.assertRaises(RuntimeError):
            lane.validate_suite_log("running 400 tests\n")

    def test_unrun_compiled_target_fails(self):
        fixture = suite_fixture().replace("     Running tests/libudx.rs", "Unrun tests/libudx.rs")
        with self.assertRaises(RuntimeError):
            lane.validate_suite_log(fixture)

    def test_failure_summary_is_never_success(self):
        with self.assertRaisesRegex(RuntimeError, "failed Rust"):
            lane.validate_suite_log(suite_fixture() + "test result: FAILED.\n")


class LimitTests(unittest.TestCase):
    def setUp(self):
        temporary_root = Path(__file__).parent / ".tmp"
        temporary_root.mkdir(exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(dir=temporary_root)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for name, value in {"memory.max": str(6 * 1024**3), "memory.swap.max": "0",
                            "pids.max": "512", "cpu.max": "200000 100000"}.items():
            (self.root / name).write_text(value)

    def test_exact_limits_pass(self):
        self.assertEqual(group.read_limits(self.root)["pids.max"], 512)

    def test_unbounded_memory_refused(self):
        (self.root / "memory.max").write_text("max")
        with self.assertRaises(RuntimeError):
            group.read_limits(self.root)

    def test_malformed_cpu_refused(self):
        (self.root / "cpu.max").write_text("max 100000")
        with self.assertRaises(RuntimeError):
            group.read_limits(self.root)

    def test_swap_refused(self):
        (self.root / "memory.swap.max").write_text("1")
        with self.assertRaises(RuntimeError):
            group.read_limits(self.root)

    def test_oom_and_task_denials_fail(self):
        before = {"memory.events": {"oom": 0}, "pids.events": {"max": 0}}
        after = {"memory.events": {"oom": 1}, "pids.events": {"max": 2}}
        self.assertEqual(group.bad_events(before, after), {"memory.events.oom": 1, "pids.events.max": 2})


if __name__ == "__main__":
    unittest.main(verbosity=2)
